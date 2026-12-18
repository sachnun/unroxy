mod account;
mod ossh;
mod session;
mod socks;

pub use account::{Account, all as accounts, group_by_region};

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use lru::LruCache;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Semaphore;

use session::{Session, Timeouts};

pub trait Connection: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Connection for T {}

#[cfg(test)]
const READY_TIMEOUT: Duration = Duration::from_secs(300);
const MANAGER_INTERVAL: Duration = Duration::from_secs(1);
const PICK_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_RETRY: Duration = Duration::from_millis(20);
const MAX_CONCURRENT_HANDSHAKES: usize = 8;
static HANDSHAKES: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES)));
const EXIT_CACHE_ENTRIES: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ssh: {0}")]
    Core(String),
    #[error("ssh socket: {0}")]
    Socket(#[from] std::io::Error),
    #[error("ssh tunnel not ready")]
    Timeout,
    #[error("ssh authentication rejected")]
    Auth,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub region: String,
    pub pool_size: u32,
    pub client_platform: String,
    pub sponsor_id: String,
    pub propagation_channel_id: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            region: String::new(),
            pool_size: 1,
            client_platform: "Windows".to_string(),
            sponsor_id: "FFFFFFFFFFFFFFFF".to_string(),
            propagation_channel_id: "FFFFFFFFFFFFFFFF".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Exit {
    pub ip: String,
    pub region: String,
    pub protocol: String,
}

#[derive(Default)]
struct HostSticky {
    current: Option<Arc<Session>>,
    banned: HashMap<String, Instant>,
}

struct Inner {
    region: String,
    target_pool: usize,
    socks_port: AtomicU16,
    sticky_socks_port: AtomicU16,
    sessions: RwLock<Vec<Arc<Session>>>,
    exits: RwLock<LruCache<String, Exit>>,
    host_sticky: RwLock<LruCache<String, HostSticky>>,
    accounts: Vec<Arc<Account>>,
    account_not_before: Vec<AtomicU64>,
    account_failures: Vec<AtomicU64>,
    rotate: AtomicUsize,
    terminate_pending: AtomicUsize,
    connecting: AtomicUsize,
    generation: AtomicU64,
    timeouts: Timeouts,
    sponsor_id: String,
    propagation_channel_id: String,
    client_platform: String,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Inner {
    fn open_sessions(&self) -> Vec<Arc<Session>> {
        self.sessions
            .read()
            .expect("sessions lock")
            .iter()
            .filter(|session| !session.closed())
            .cloned()
            .collect()
    }

    async fn pick_session(&self) -> Option<Arc<Session>> {
        let deadline = tokio::time::Instant::now() + PICK_TIMEOUT;
        loop {
            let open = self.open_sessions();
            if !open.is_empty() {
                let index = self.rotate.fetch_add(1, Ordering::Relaxed) % open.len();
                return Some(Arc::clone(&open[index]));
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn pick_sticky_session(&self, host: &str) -> Option<Arc<Session>> {
        let deadline = tokio::time::Instant::now() + PICK_TIMEOUT;
        loop {
            let open = self.open_sessions();
            if !open.is_empty() {
                let key = host.to_lowercase();
                let now = Instant::now();
                let mut sticky = self.host_sticky.write().expect("sticky lock");
                if sticky.get(&key).is_none() {
                    sticky.put(key.clone(), HostSticky::default());
                }
                let entry = sticky.get_mut(&key).expect("sticky entry");
                entry.banned.retain(|_, expiry| *expiry > now);
                if let Some(current) = entry.current.as_ref()
                    && !current.closed()
                    && open.iter().any(|session| Arc::ptr_eq(session, current))
                    && !entry.banned.contains_key(&current.ip)
                {
                    return Some(Arc::clone(current));
                }
                let start = self.rotate.fetch_add(1, Ordering::Relaxed) % open.len();
                let chosen = open
                    .iter()
                    .cycle()
                    .skip(start)
                    .take(open.len())
                    .find(|session| !entry.banned.contains_key(&session.ip))
                    .cloned();
                if let Some(session) = chosen {
                    entry.current = Some(Arc::clone(&session));
                    return Some(session);
                }
                return None;
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn rotate_sticky(&self, host: &str) -> bool {
        let key = host.to_lowercase();
        let now = Instant::now();
        let mut sticky = self.host_sticky.write().expect("sticky lock");
        if sticky.get(&key).is_none() {
            sticky.put(key.clone(), HostSticky::default());
        }
        let entry = sticky.get_mut(&key).expect("sticky entry");
        if let Some(current) = entry.current.take() {
            entry
                .banned
                .insert(current.ip.clone(), now + crate::config::STICKY_COOLDOWN);
        }
        entry.banned.retain(|_, expiry| *expiry > now);
        self.open_sessions()
            .iter()
            .any(|session| !entry.banned.contains_key(&session.ip))
    }

    fn record_exit(&self, host: &str, session: &Session) {
        let exit = Exit {
            ip: session.ip.clone(),
            region: self.region.clone(),
            protocol: session.protocol.to_string(),
        };
        self.exits
            .write()
            .expect("exits lock")
            .put(host.to_lowercase(), exit);
    }

    fn live(&self) -> usize {
        self.sessions.read().expect("sessions lock").len()
    }

    fn ready(&self) -> usize {
        self.sessions
            .read()
            .expect("sessions lock")
            .iter()
            .filter(|session| !session.closed())
            .count()
    }
}

pub struct Tunnel {
    inner: Arc<Inner>,
}

impl Tunnel {
    pub fn start(config: &Config) -> Result<Self, Error> {
        Self::start_with(config, account::parse(account::all(), &config.region))
    }

    pub fn start_with(config: &Config, accounts: Vec<Account>) -> Result<Self, Error> {
        let accounts: Vec<Arc<Account>> = accounts.into_iter().map(Arc::new).collect();
        let account_count = accounts.len();

        let (socks_port, socks_listener) = bind_listener()?;
        let (sticky_socks_port, sticky_socks_listener) = bind_listener()?;

        let inner = Arc::new(Inner {
            region: config.region.clone(),
            target_pool: config.pool_size.max(1) as usize,
            socks_port: AtomicU16::new(socks_port),
            sticky_socks_port: AtomicU16::new(sticky_socks_port),
            sessions: RwLock::new(Vec::new()),
            exits: RwLock::new(LruCache::new(exit_cache_capacity())),
            host_sticky: RwLock::new(LruCache::new(exit_cache_capacity())),
            accounts,
            account_not_before: (0..account_count).map(|_| AtomicU64::new(0)).collect(),
            account_failures: (0..account_count).map(|_| AtomicU64::new(0)).collect(),
            rotate: AtomicUsize::new(0),
            terminate_pending: AtomicUsize::new(0),
            connecting: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            timeouts: Timeouts {
                connect: Duration::from_secs(10),
                handshake: Duration::from_secs(20),
                auth: Duration::from_secs(15),
            },
            sponsor_id: config.sponsor_id.clone(),
            propagation_channel_id: config.propagation_channel_id.clone(),
            client_platform: config.client_platform.clone(),
            tasks: Mutex::new(Vec::new()),
        });

        let manager = tokio::spawn(manage(Arc::clone(&inner)));
        inner.tasks.lock().expect("tasks lock").extend([
            tokio::spawn(socks::serve(socks_listener, Arc::clone(&inner), false)),
            tokio::spawn(socks::serve(
                sticky_socks_listener,
                Arc::clone(&inner),
                true,
            )),
            manager,
        ]);

        Ok(Self { inner })
    }

    #[cfg(test)]
    pub fn stub(region: &str, target_pool: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(Inner {
                region: region.to_string(),
                target_pool,
                socks_port: AtomicU16::new(0),
                sticky_socks_port: AtomicU16::new(0),
                sessions: RwLock::new(Vec::new()),
                exits: RwLock::new(LruCache::new(exit_cache_capacity())),
                host_sticky: RwLock::new(LruCache::new(exit_cache_capacity())),
                accounts: Vec::new(),
                account_not_before: Vec::new(),
                account_failures: Vec::new(),
                rotate: AtomicUsize::new(0),
                terminate_pending: AtomicUsize::new(0),
                connecting: AtomicUsize::new(0),
                generation: AtomicU64::new(0),
                timeouts: Timeouts {
                    connect: Duration::from_secs(10),
                    handshake: Duration::from_secs(20),
                    auth: Duration::from_secs(15),
                },
                sponsor_id: String::new(),
                propagation_channel_id: String::new(),
                client_platform: String::new(),
                tasks: Mutex::new(Vec::new()),
            }),
        })
    }

    pub async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn Connection>, Error> {
        let session = self.inner.pick_session().await.ok_or(Error::Timeout)?;
        let channel = session.dial(host, port).await?;
        self.inner.record_exit(host, &session);
        Ok(Box::new(channel))
    }

    pub fn target_pool(&self) -> usize {
        self.inner.target_pool
    }

    pub fn active_tunnels(&self) -> usize {
        self.inner.ready()
    }

    pub fn is_ready(&self) -> bool {
        self.active_tunnels() > 0
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Relaxed)
    }

    pub fn socks_addr(&self) -> String {
        format!(
            "127.0.0.1:{}",
            self.inner.socks_port.load(Ordering::Relaxed)
        )
    }

    pub fn proxy_url(&self) -> String {
        format!("socks5h://{}", self.socks_addr())
    }

    pub fn sticky_proxy_url(&self) -> Option<String> {
        let port = self.inner.sticky_socks_port.load(Ordering::Relaxed);
        if port == 0 {
            return None;
        }
        Some(format!("socks5h://127.0.0.1:{port}"))
    }

    pub fn sticky_rotate(&self, host: &str) -> bool {
        self.inner.rotate_sticky(host)
    }

    pub fn terminate(&self, count: usize) {
        self.inner
            .terminate_pending
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn exit_for(&self, host: &str) -> Exit {
        self.inner
            .exits
            .read()
            .expect("exits lock")
            .peek(&host.to_lowercase())
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub async fn wait_ready(&self) -> Result<(), Error> {
        let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        while !self.is_ready() {
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok(())
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        for task in self.inner.tasks.lock().expect("tasks lock").drain(..) {
            task.abort();
        }
    }
}

fn exit_cache_capacity() -> NonZeroUsize {
    NonZeroUsize::new(EXIT_CACHE_ENTRIES).expect("non-zero cache capacity")
}

fn bind_listener() -> Result<(u16, tokio::net::TcpListener), std::io::Error> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((port, tokio::net::TcpListener::from_std(listener)?))
}

async fn manage(inner: Arc<Inner>) {
    loop {
        tokio::time::sleep(MANAGER_INTERVAL).await;
        reap(&inner).await;

        let retire = inner.terminate_pending.swap(0, Ordering::Relaxed);
        let mut retired = 0;
        for _ in 0..retire {
            let session = inner.sessions.write().expect("sessions lock").pop();
            if let Some(session) = session {
                session.close().await;
                retired += 1;
            }
        }
        if retired > 0 {
            inner.generation.fetch_add(1, Ordering::Relaxed);
        }

        if inner.accounts.is_empty() {
            continue;
        }
        loop {
            let need = inner
                .target_pool
                .saturating_sub(inner.live() + inner.connecting.load(Ordering::Relaxed));
            if need == 0 {
                break;
            }
            let now = now_millis();
            let Some(index) = pick_account(&inner, now) else {
                break;
            };
            let Ok(permit) = Arc::clone(&HANDSHAKES).try_acquire_owned() else {
                tokio::time::sleep(HANDSHAKE_RETRY).await;
                continue;
            };
            let account = Arc::clone(&inner.accounts[index]);
            inner.connecting.fetch_add(1, Ordering::Relaxed);
            let inner = Arc::clone(&inner);
            tokio::spawn(async move {
                let connected = Session::connect(
                    &account,
                    &inner.timeouts,
                    &inner.sponsor_id,
                    &inner.propagation_channel_id,
                    &inner.client_platform,
                )
                .await;
                match connected {
                    Ok(session) => {
                        inner.account_failures[index].store(0, Ordering::Relaxed);
                        inner.account_not_before[index].store(0, Ordering::Relaxed);
                        inner.sessions.write().expect("sessions lock").push(session);
                    }
                    Err(_) => {
                        let failures =
                            inner.account_failures[index].fetch_add(1, Ordering::Relaxed) + 1;
                        let backoff = (1000u64 << failures.min(6)).min(300_000);
                        inner.account_not_before[index]
                            .store(now_millis() + backoff, Ordering::Relaxed);
                    }
                }
                drop(permit);
                inner.connecting.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }
}

fn pick_account(inner: &Inner, now: u64) -> Option<usize> {
    let len = inner.accounts.len();
    for _ in 0..len {
        let index = inner.rotate.fetch_add(1, Ordering::Relaxed) % len;
        if inner.account_not_before[index].load(Ordering::Relaxed) <= now {
            return Some(index);
        }
    }
    None
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

async fn reap(inner: &Inner) {
    let snapshot: Vec<Arc<Session>> = inner.sessions.read().expect("sessions lock").clone();
    let mut dead = Vec::new();
    for session in &snapshot {
        if session.closed() {
            dead.push(Arc::clone(session));
        }
    }
    if dead.is_empty() {
        return;
    }
    inner
        .sessions
        .write()
        .expect("sessions lock")
        .retain(|session| !dead.iter().any(|dead| Arc::ptr_eq(dead, session)));
    inner.generation.fetch_add(1, Ordering::Relaxed);
}
