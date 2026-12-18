use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use http::Method;
use lru::LruCache;
use wreq::redirect;

use crate::proxy::pool::Protocol;
use crate::proxy::{Candidate, ProxyPool};

const MAX_ATTEMPTS: usize = 6;
const POOL_MAX_IDLE: usize = 16;
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const READY_TIMEOUT: Duration = Duration::from_secs(40);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct CachedClient {
    generation: u64,
    client: wreq::Client,
}

type ClientKey = (Arc<str>, bool);
type ClientCache = HashMap<ClientKey, CachedClient>;

static CLIENTS: LazyLock<Mutex<ClientCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no upstream proxies available")]
    NoUpstream,
    #[error("upstream request failed: {0}")]
    Request(#[from] wreq::Error),
}

pub struct RotatingTransport {
    pool: Arc<ProxyPool>,
    protocol: Option<Protocol>,
    sticky: Mutex<LruCache<String, Arc<str>>>,
    cooldown: Mutex<LruCache<String, HashMap<Arc<str>, Instant>>>,
}

impl RotatingTransport {
    pub fn new(pool: Arc<ProxyPool>, protocol: Option<Protocol>) -> Arc<Self> {
        let capacity =
            NonZeroUsize::new(crate::config::EXIT_CACHE_ENTRIES).expect("non-zero cache capacity");
        Arc::new(Self {
            pool,
            protocol,
            sticky: Mutex::new(LruCache::new(capacity)),
            cooldown: Mutex::new(LruCache::new(capacity)),
        })
    }

    fn client(&self, candidate: &Candidate, sticky: bool) -> Result<wreq::Client, Error> {
        let generation = candidate.tunnel.generation();
        let cache_key = (Arc::clone(&candidate.key), sticky);
        let mut clients = CLIENTS.lock().expect("client cache");
        if let Some(cached) = clients.get(&cache_key)
            && cached.generation == generation
        {
            return Ok(cached.client.clone());
        }
        let proxy_url = if sticky {
            candidate
                .tunnel
                .sticky_proxy_url()
                .or_else(|| candidate.tunnel.proxy_url())
        } else {
            candidate.tunnel.proxy_url()
        }
        .ok_or(Error::NoUpstream)?;
        let proxy = wreq::Proxy::all(proxy_url)?;
        let client = wreq::Client::builder()
            .emulation(crate::emulation::next())
            .proxy(proxy)
            .redirect(redirect::Policy::none())
            .pool_max_idle_per_host(POOL_MAX_IDLE)
            .pool_idle_timeout(Some(POOL_IDLE_TIMEOUT))
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        clients.insert(
            cache_key,
            CachedClient {
                generation,
                client: client.clone(),
            },
        );
        Ok(client)
    }

    fn evict(&self, key: &str) {
        CLIENTS
            .lock()
            .expect("client cache")
            .retain(|(cached, _), _| &**cached != key);
    }

    fn pinned(&self, host: &str) -> Option<Arc<str>> {
        self.sticky.lock().expect("sticky lock").get(host).cloned()
    }

    fn pin(&self, host: &str, key: &Arc<str>) {
        self.sticky
            .lock()
            .expect("sticky lock")
            .put(host.to_string(), Arc::clone(key));
    }

    fn unpin(&self, host: &str, key: &str) {
        let mut sticky = self.sticky.lock().expect("sticky lock");
        if sticky.peek(host).is_some_and(|pinned| &**pinned == key) {
            sticky.pop(host);
        }
    }

    fn ban(&self, host: &str, key: &Arc<str>, cooldown: Duration) {
        let until = Instant::now() + cooldown;
        let mut cooldown = self.cooldown.lock().expect("cooldown lock");
        if let Some(entries) = cooldown.get_mut(host) {
            entries.insert(Arc::clone(key), until);
        } else {
            let mut entries = HashMap::new();
            entries.insert(Arc::clone(key), until);
            cooldown.put(host.to_string(), entries);
        }
    }

    fn banned(&self, host: &str, key: &str) -> bool {
        let now = Instant::now();
        let mut cooldown = self.cooldown.lock().expect("cooldown lock");
        let Some(entries) = cooldown.get_mut(host) else {
            return false;
        };
        entries.retain(|_, until| *until > now);
        let banned = entries.keys().any(|entry| &**entry == key);
        let empty = entries.is_empty();
        if empty {
            cooldown.pop(host);
        }
        banned
    }

    fn lookup(&self, target_host: &str, key: &str) -> Option<Candidate> {
        self.pool.lookup(self.protocol, target_host, key)
    }

    pub async fn request(
        &self,
        request: http::Request<wreq::Body>,
    ) -> Result<(Candidate, wreq::Response), Error> {
        self.request_with(request, false).await
    }

    pub async fn request_sticky(
        &self,
        request: http::Request<wreq::Body>,
    ) -> Result<(Candidate, wreq::Response), Error> {
        self.request_with(request, true).await
    }

    async fn request_with(
        &self,
        request: http::Request<wreq::Body>,
        sticky: bool,
    ) -> Result<(Candidate, wreq::Response), Error> {
        let target_host = request.uri().host().unwrap_or_default().to_lowercase();
        let method = request.method().clone();
        let uri = request.uri().to_string();
        let headers = request.headers().clone();
        let retryable = matches!(method, Method::GET | Method::HEAD);
        let attempts = if retryable { MAX_ATTEMPTS } else { 1 };
        let mut body = Some(request.into_body());
        let mut tried: Vec<Arc<str>> = Vec::new();
        let mut last: Option<Error> = None;
        let mut last_response: Option<(Candidate, wreq::Response)> = None;

        for _ in 0..attempts {
            let candidate = match self.ready_candidate(&target_host, &tried, sticky).await {
                Ok(candidate) => candidate,
                Err(err) => {
                    if let Some(response) = last_response {
                        return Ok(response);
                    }
                    return Err(last.unwrap_or(err));
                }
            };
            let client = match self.client(&candidate, sticky) {
                Ok(client) => client,
                Err(err) => {
                    last = Some(err);
                    continue;
                }
            };
            let payload = body.take().unwrap_or_else(|| wreq::Body::from(""));
            match self
                .send(
                    &client,
                    method.clone(),
                    &uri,
                    headers.clone(),
                    payload,
                    &target_host,
                )
                .await
            {
                Ok(response) => {
                    if sticky && response.status() == http::StatusCode::TOO_MANY_REQUESTS {
                        let cooldown = retry_after(&response);
                        let rotated = candidate.tunnel.sticky_rotate(&target_host);
                        self.evict(&candidate.key);
                        if rotated {
                            self.pin(&target_host, &candidate.key);
                            tracing::debug!(
                                "sticky {} rate limited, rotating session",
                                candidate.key
                            );
                            if retryable {
                                last_response = Some((candidate, response));
                                continue;
                            }
                            return Ok((candidate, response));
                        }
                        self.unpin(&target_host, &candidate.key);
                        self.ban(&target_host, &candidate.key, cooldown);
                        tracing::debug!("sticky {} rate limited, rotating exit", candidate.key);
                        if retryable {
                            tried.push(Arc::clone(&candidate.key));
                            last_response = Some((candidate, response));
                            continue;
                        }
                        return Ok((candidate, response));
                    }
                    return Ok((candidate, response));
                }
                Err(err) => {
                    tracing::debug!(
                        "upstream {} failed ({err}), rotating to another exit",
                        candidate.key
                    );
                    self.evict(&candidate.key);
                    if sticky {
                        self.unpin(&target_host, &candidate.key);
                    }
                    tried.push(Arc::clone(&candidate.key));
                    last = Some(err);
                }
            }
        }

        if let Some(response) = last_response {
            return Ok(response);
        }
        Err(last.unwrap_or(Error::NoUpstream))
    }

    async fn send(
        &self,
        client: &wreq::Client,
        method: Method,
        uri: &str,
        headers: http::HeaderMap,
        body: wreq::Body,
        target_host: &str,
    ) -> Result<wreq::Response, Error> {
        client
            .request(method, uri.to_string())
            .headers(headers)
            .group(wreq::Group::new(target_host.to_string()))
            .body(body)
            .send()
            .await
            .map_err(Error::Request)
    }

    async fn ready_candidate(
        &self,
        target_host: &str,
        skip: &[Arc<str>],
        sticky: bool,
    ) -> Result<Candidate, Error> {
        let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::NoUpstream);
            }
            if sticky && let Some(key) = self.pinned(target_host) {
                if !skip.contains(&key)
                    && !self.banned(target_host, &key)
                    && let Some(candidate) = self.lookup(target_host, &key)
                    && candidate.is_ready()
                {
                    return Ok(candidate);
                }
                self.unpin(target_host, &key);
            }
            let candidates = match self.protocol {
                Some(protocol) => self.pool.candidates_for(protocol, target_host),
                None => self.pool.candidates(target_host),
            };
            if candidates.is_empty() {
                return Err(Error::NoUpstream);
            }
            let eligible: Vec<Candidate> = candidates
                .iter()
                .filter(|candidate| {
                    !skip.contains(&candidate.key)
                        && !(sticky && self.banned(target_host, &candidate.key))
                })
                .cloned()
                .collect();
            if eligible.is_empty() && sticky {
                return Err(Error::NoUpstream);
            }
            let pool = if eligible.is_empty() {
                candidates
            } else {
                eligible
            };
            if let Some(ready) = pool.iter().find(|candidate| candidate.is_ready()) {
                if sticky {
                    self.pin(target_host, &ready.key);
                }
                return Ok(ready.clone());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

fn retry_after(response: &wreq::Response) -> Duration {
    response
        .headers()
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(crate::config::STICKY_COOLDOWN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::{Exit, PoolProxy, Tunnel};
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct ProxyTunnel {
        url: String,
    }

    impl Tunnel for ProxyTunnel {
        fn target_pool(&self) -> usize {
            1
        }

        fn active_tunnels(&self) -> usize {
            1
        }

        fn is_ready(&self) -> bool {
            true
        }

        fn generation(&self) -> u64 {
            0
        }

        fn proxy_url(&self) -> Option<String> {
            Some(self.url.clone())
        }

        fn dial<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
        ) -> BoxFuture<'a, Result<Box<dyn crate::proxy::Connection>, String>> {
            Box::pin(async { Err("stub".to_string()) })
        }

        fn exit_for(&self, _host: &str) -> Exit {
            Exit::default()
        }
    }

    struct RotatingTunnel {
        url: String,
        sticky_url: Mutex<String>,
        rotations: AtomicUsize,
    }

    impl Tunnel for RotatingTunnel {
        fn target_pool(&self) -> usize {
            1
        }

        fn active_tunnels(&self) -> usize {
            1
        }

        fn is_ready(&self) -> bool {
            true
        }

        fn generation(&self) -> u64 {
            0
        }

        fn proxy_url(&self) -> Option<String> {
            Some(self.url.clone())
        }

        fn sticky_proxy_url(&self) -> Option<String> {
            Some(self.sticky_url.lock().expect("sticky url").clone())
        }

        fn sticky_rotate(&self, _host: &str) -> bool {
            self.rotations.fetch_add(1, Ordering::Relaxed);
            *self.sticky_url.lock().expect("sticky url") = self.url.clone();
            true
        }

        fn dial<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
        ) -> BoxFuture<'a, Result<Box<dyn crate::proxy::Connection>, String>> {
            Box::pin(async { Err("stub".to_string()) })
        }

        fn exit_for(&self, _host: &str) -> Exit {
            Exit::default()
        }
    }

    async fn proxy_server(status: u16, hits: Arc<AtomicUsize>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let address = listener.local_addr().expect("proxy address");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hits = Arc::clone(&hits);
                tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    let mut seen = Vec::new();
                    loop {
                        let Ok(read) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        seen.extend_from_slice(&buffer[..read]);
                        if seen.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    hits.fetch_add(1, Ordering::Relaxed);
                    let (reason, extra, body) = if status == 429 {
                        ("Too Many Requests", "Retry-After: 60\r\n", "limited")
                    } else {
                        ("OK", "", "ok")
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{address}")
    }

    fn pool_with(keys: &[&str]) -> Arc<ProxyPool> {
        ProxyPool::new(
            keys.iter()
                .map(|key| PoolProxy {
                    key: (*key).into(),
                    tunnel: crate::ssh::Tunnel::stub(key, 1) as Arc<dyn Tunnel>,
                    priority: 0,
                    protocol: Protocol::Ssh,
                })
                .collect(),
        )
    }

    fn request(uri: &str) -> http::Request<wreq::Body> {
        http::Request::builder()
            .uri(uri)
            .body(wreq::Body::from(""))
            .expect("request")
    }

    #[tokio::test]
    async fn empty_pool_fails_fast() {
        let transport = RotatingTransport::new(pool_with(&[]), None);
        assert!(matches!(
            transport.request(request("http://example.com/")).await,
            Err(Error::NoUpstream)
        ));
    }

    #[tokio::test]
    async fn sticky_requests_keep_same_candidate() {
        let hits_a = Arc::new(AtomicUsize::new(0));
        let hits_b = Arc::new(AtomicUsize::new(0));
        let url_a = proxy_server(200, Arc::clone(&hits_a)).await;
        let url_b = proxy_server(200, Arc::clone(&hits_b)).await;
        let key_a: Arc<str> = format!("sticky-same-a-{url_a}").into();
        let key_b: Arc<str> = format!("sticky-same-b-{url_b}").into();
        let pool = ProxyPool::new(vec![
            PoolProxy {
                key: Arc::clone(&key_a),
                tunnel: Arc::new(ProxyTunnel { url: url_a }),
                priority: 0,
                protocol: Protocol::Ssh,
            },
            PoolProxy {
                key: Arc::clone(&key_b),
                tunnel: Arc::new(ProxyTunnel { url: url_b }),
                priority: 0,
                protocol: Protocol::Ssh,
            },
        ]);
        let transport = RotatingTransport::new(pool, None);
        let mut chosen = None;
        for _ in 0..3 {
            let (candidate, response) = transport
                .request_sticky(request("http://sticky.example.test/"))
                .await
                .expect("sticky request");
            assert_eq!(response.status(), 200);
            if let Some(previous) = &chosen {
                assert_eq!(previous, &candidate.key);
            } else {
                chosen = Some(candidate.key);
            }
        }
        let a = hits_a.load(Ordering::Relaxed);
        let b = hits_b.load(Ordering::Relaxed);
        assert_eq!(a + b, 3);
        assert!(a == 3 || b == 3, "requests split across exits: {a}/{b}");
    }

    #[tokio::test]
    async fn sticky_rate_limit_rotates_exit() {
        let hits_limited = Arc::new(AtomicUsize::new(0));
        let hits_ok = Arc::new(AtomicUsize::new(0));
        let url_limited = proxy_server(429, Arc::clone(&hits_limited)).await;
        let url_ok = proxy_server(200, Arc::clone(&hits_ok)).await;
        let key_limited: Arc<str> = format!("sticky-limit-limited-{url_limited}").into();
        let key_ok: Arc<str> = format!("sticky-limit-ok-{url_ok}").into();
        let pool = ProxyPool::new(vec![
            PoolProxy {
                key: Arc::clone(&key_limited),
                tunnel: Arc::new(ProxyTunnel { url: url_limited }),
                priority: 0,
                protocol: Protocol::Ssh,
            },
            PoolProxy {
                key: Arc::clone(&key_ok),
                tunnel: Arc::new(ProxyTunnel { url: url_ok }),
                priority: 1,
                protocol: Protocol::Ssh,
            },
        ]);
        let transport = RotatingTransport::new(pool, None);
        let (candidate, response) = transport
            .request_sticky(request("http://limited.example.test/"))
            .await
            .expect("sticky request");
        assert_eq!(response.status(), 200);
        assert_eq!(&*candidate.key, &*key_ok);
        assert_eq!(hits_limited.load(Ordering::Relaxed), 1);
        assert_eq!(hits_ok.load(Ordering::Relaxed), 1);

        let (candidate, response) = transport
            .request_sticky(request("http://limited.example.test/"))
            .await
            .expect("sticky request");
        assert_eq!(response.status(), 200);
        assert_eq!(&*candidate.key, &*key_ok);
        assert_eq!(hits_limited.load(Ordering::Relaxed), 1);
        assert_eq!(hits_ok.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn sticky_rotates_session_within_candidate() {
        let hits_limited = Arc::new(AtomicUsize::new(0));
        let hits_ok = Arc::new(AtomicUsize::new(0));
        let url_limited = proxy_server(429, Arc::clone(&hits_limited)).await;
        let url_ok = proxy_server(200, Arc::clone(&hits_ok)).await;
        let key: Arc<str> = format!("sticky-session-{url_limited}").into();
        let tunnel = Arc::new(RotatingTunnel {
            url: url_ok,
            sticky_url: Mutex::new(url_limited),
            rotations: AtomicUsize::new(0),
        });
        let pool = ProxyPool::new(vec![PoolProxy {
            key: Arc::clone(&key),
            tunnel: Arc::clone(&tunnel) as Arc<dyn Tunnel>,
            priority: 0,
            protocol: Protocol::Ssh,
        }]);
        let transport = RotatingTransport::new(pool, None);
        let (candidate, response) = transport
            .request_sticky(request("http://session.example.test/"))
            .await
            .expect("sticky request");
        assert_eq!(response.status(), 200);
        assert_eq!(&*candidate.key, &*key);
        assert_eq!(tunnel.rotations.load(Ordering::Relaxed), 1);
        assert_eq!(hits_limited.load(Ordering::Relaxed), 1);
        assert_eq!(hits_ok.load(Ordering::Relaxed), 1);

        let (_, response) = transport
            .request_sticky(request("http://session.example.test/"))
            .await
            .expect("sticky request");
        assert_eq!(response.status(), 200);
        assert_eq!(hits_limited.load(Ordering::Relaxed), 1);
        assert_eq!(hits_ok.load(Ordering::Relaxed), 2);
    }
}
