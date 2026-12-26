//! Bounded HTTPS pool sharding, optionally selected by per-origin load.
//!
//! Clients stay worker-local: registered connections never move between reactors.
//! An adaptive origin activates only the prepared shards needed by its outstanding
//! requests. A shard is a connection-pool budget, NOT a hard socket limit: reqwest
//! still owns H1 connection counts, H2 SETTINGS and reconnects.
use crate::{Error, Result, config::Config};
use futures_util::Stream;
use std::{
    collections::HashMap,
    ops::Deref,
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

#[derive(PartialEq, Eq)]
struct Key {
    connect_timeout_secs: u64,
    proxy: crate::config::UpstreamProxy,
    ca_pem: Option<Vec<u8>>,
    shards: usize,
    max_connecting: usize,
    adaptive_max: Option<usize>,
    target_requests: usize,
}

pub(super) struct ClientPool {
    key: Key,
    clients: Vec<reqwest::Client>,
    next: AtomicUsize,
    origins: Mutex<HashMap<String, Weak<OriginPool>>>,
}

/// Shared by all routes for the same origin in this worker/transport generation.
/// This map is resolved during preparation, not by a request-path lock or lookup.
pub(super) struct OriginPool {
    active: AtomicUsize,
    outstanding: Box<[AtomicUsize]>,
    target: usize,
}

/// Counts the entire upstream exchange, including a deferred tail drain. No
/// per-event updates, detached wait queue, or billing-request retries are added.
pub(super) struct PoolLease {
    origin: Arc<OriginPool>,
    index: usize,
}
impl Drop for PoolLease {
    fn drop(&mut self) {
        self.origin.outstanding[self.index].fetch_sub(1, Ordering::Relaxed);
    }
}
impl OriginPool {
    fn reserve(self: &Arc<Self>) -> PoolLease {
        loop {
            let active = self.active.load(Ordering::Acquire);
            // Prefer the lower index on ties: a low-load request reuses the warm
            // primary instead of waking every formerly expanded pool.
            let (mut index, mut least) = (0, usize::MAX);
            for i in 0..active {
                let load = self.outstanding[i].load(Ordering::Relaxed);
                if load < least {
                    index = i;
                    least = load;
                    if load == 0 {
                        break;
                    }
                }
            }
            if least >= self.target && active < self.outstanding.len() {
                if self
                    .active
                    .compare_exchange(active, active + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    continue;
                }
                index = active;
            }
            self.outstanding[index].fetch_add(1, Ordering::Relaxed);
            return PoolLease {
                origin: self.clone(),
                index,
            };
        }
    }
}

impl ClientPool {
    pub(super) fn ca_pem(&self) -> &[u8] {
        self.key.ca_pem.as_deref().unwrap_or_default()
    }

    pub(super) fn prepare(config: &Config, previous: Option<&Arc<Self>>) -> Result<Arc<Self>> {
        config.validate_pool()?;
        // Read trust material at preparation, never in the request path. Comparing
        // content (not just its filename) makes same-path CA rotation take effect.
        let key = Key {
            connect_timeout_secs: config.connect_timeout_secs,
            proxy: config.upstream_proxy.clone(),
            ca_pem: config
                .upstream_ca_file
                .as_ref()
                .map(std::fs::read)
                .transpose()?,
            shards: config.upstream_pool_shards,
            max_connecting: config.upstream_max_connecting,
            adaptive_max: config.upstream_pool_max_shards,
            target_requests: config.upstream_pool_target_requests,
        };
        if let Some(old) = previous.filter(|old| old.key == key) {
            return Ok(old.clone());
        }
        let certificates = if let Some(pem) = &key.ca_pem {
            let certificates = reqwest::Certificate::from_pem_bundle(pem).map_err(Error::http)?;
            if certificates.is_empty() {
                return Err(Error::Config("upstream CA bundle is empty".into()));
            }
            certificates
        } else {
            Vec::new()
        };
        let proxies = key.proxy.proxies()?;
        // All shards share an establishment limit, distinct from the expansion
        // budget and from the existing global/route/origin request admission.
        let limit = tower::limit::concurrency::GlobalConcurrencyLimitLayer::new(key.max_connecting);
        // Prepare TLS configuration once. Unused Clients establish no connection;
        // activation in reserve() never reads files or builds a Client on a worker.
        let clients = (0..key.adaptive_max.unwrap_or(key.shards))
            .map(|_| {
                let mut builder = reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(key.connect_timeout_secs))
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy()
                    .pool_idle_timeout(Duration::from_secs(90))
                    .tcp_nodelay(true)
                    .connector_layer(limit.clone());
                for proxy in &proxies {
                    builder = builder.proxy(proxy.clone());
                }
                for certificate in &certificates {
                    builder = builder.add_root_certificate(certificate.clone());
                }
                // Preserve TLS/hostname verification, ALPN, peer SETTINGS, H2 flow
                // control and reqwest's normal safety limits. Never replay a POST.
                builder.build().map_err(Error::http)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Arc::new(Self {
            key,
            clients,
            next: AtomicUsize::new(0),
            origins: Mutex::new(HashMap::new()),
        }))
    }

    pub(super) fn origin(&self, url: &reqwest::Url) -> Option<Arc<OriginPool>> {
        if self.key.adaptive_max.is_none() || url.scheme() != "https" {
            return None;
        }
        let key = url.origin().ascii_serialization();
        let mut origins = self.origins.lock().expect("origin pools poisoned");
        if let Some(origin) = origins.get(&key).and_then(Weak::upgrade) {
            return Some(origin);
        }
        origins.retain(|_, origin| origin.strong_count() != 0);
        let origin = Arc::new(OriginPool {
            active: AtomicUsize::new(self.key.shards),
            outstanding: (0..self.clients.len())
                .map(|_| AtomicUsize::new(0))
                .collect(),
            target: self.key.target_requests,
        });
        origins.insert(key, Arc::downgrade(&origin));
        Some(origin)
    }

    pub(super) fn select(
        &self,
        url: &reqwest::Url,
        origin: Option<&Arc<OriginPool>>,
    ) -> (&reqwest::Client, Option<PoolLease>) {
        if let Some(origin) = origin {
            let lease = origin.reserve();
            (&self.clients[lease.index], Some(lease))
        } else {
            (self.client(url), None)
        }
    }

    fn client(&self, url: &reqwest::Url) -> &reqwest::Client {
        // Fixed/default and HTTP behavior stays unchanged. In particular, the
        // default singleton path adds no selection atomics, queue or allocation.
        let index = if self.key.shards == 1 || url.scheme() != "https" {
            0
        } else {
            self.next.fetch_add(1, Ordering::Relaxed) % self.key.shards
        };
        &self.clients[index]
    }
}

/// A body-owned lease, not merely a send-future or response-header lease.
/// EOF/error, cancellation, validation rejection and drain timeout all release it.
pub(super) struct UpstreamResponse {
    response: reqwest::Response,
    pub(super) observer: Option<Box<dyn crate::plugin::InferenceObserver>>,
    lease: Option<PoolLease>,
    #[cfg(feature = "otel")]
    otel: Option<crate::telemetry::otel::Attempt>,
}
impl UpstreamResponse {
    pub(super) fn new(response: reqwest::Response, lease: Option<PoolLease>) -> Self {
        Self {
            response,
            observer: None,
            lease,
            #[cfg(feature = "otel")]
            otel: None,
        }
    }
    #[cfg(feature = "otel")]
    pub(super) fn with_observation(
        mut self,
        otel: Option<crate::telemetry::otel::Attempt>,
    ) -> Self {
        if let Some(o) = &otel {
            o.headers(self.response.status().as_u16());
        }
        self.otel = otel;
        self
    }
    pub(super) fn bytes_stream(
        self,
    ) -> impl Stream<Item = std::result::Result<bytes::Bytes, reqwest::Error>> + Send + Unpin {
        let stream = LeasedStream {
            inner: self.response.bytes_stream(),
            lease: self.lease,
        };
        #[cfg(feature = "otel")]
        let stream = ObservedStream {
            inner: stream,
            otel: self.otel,
        };
        let mut observer = self.observer;
        futures_util::StreamExt::inspect(stream, move |chunk| {
            if let (Some(observe), Ok(data)) = (&mut observer, chunk) {
                observe.chunk(data);
            }
        })
    }
}
impl Deref for UpstreamResponse {
    type Target = reqwest::Response;
    fn deref(&self) -> &Self::Target {
        &self.response
    }
}
struct LeasedStream<S> {
    inner: S,
    lease: Option<PoolLease>,
}
impl<S: Stream<Item = std::result::Result<T, E>> + Unpin, T, E> Stream for LeasedStream<S> {
    type Item = std::result::Result<T, E>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let next = Pin::new(&mut this.inner).poll_next(cx);
        if matches!(&next, Poll::Ready(None | Some(Err(_)))) {
            this.lease.take();
        }
        next
    }
}
#[cfg(feature = "otel")]
struct ObservedStream<S> {
    inner: S,
    otel: Option<crate::telemetry::otel::Attempt>,
}
#[cfg(feature = "otel")]
impl<S> Drop for ObservedStream<S> {
    fn drop(&mut self) {
        if let Some(o) = &self.otel {
            o.end(false);
        }
    }
}
#[cfg(feature = "otel")]
impl<S: Stream<Item = std::result::Result<bytes::Bytes, reqwest::Error>> + Unpin> Stream
    for ObservedStream<S>
{
    type Item = std::result::Result<bytes::Bytes, reqwest::Error>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let next = Pin::new(&mut this.inner).poll_next(cx);
        if let Some(o) = &this.otel {
            match &next {
                Poll::Ready(Some(Ok(bytes))) => o.bytes(bytes),
                Poll::Ready(None) => o.end(true),
                Poll::Ready(Some(Err(_))) => o.end(false),
                _ => {}
            }
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn adaptive() -> Arc<ClientPool> {
        ClientPool::prepare(
            &Config {
                upstream_pool_max_shards: Some(3),
                upstream_pool_target_requests: 2,
                ..Config::default()
            },
            None,
        )
        .unwrap()
    }

    #[test]
    fn adaptive_is_bounded_load_aware_and_origin_isolated() {
        let pool = adaptive();
        let a = reqwest::Url::parse("https://localhost/a").unwrap();
        let b = reqwest::Url::parse("https://other.example/b").unwrap();
        let origin = pool.origin(&a).unwrap();
        assert!(Arc::ptr_eq(
            &origin,
            &pool
                .origin(&reqwest::Url::parse("https://localhost:443/b").unwrap())
                .unwrap()
        ));
        assert!(!Arc::ptr_eq(&origin, &pool.origin(&b).unwrap()));
        assert!(
            pool.origin(&reqwest::Url::parse("http://localhost/a").unwrap())
                .is_none()
        );
        let mut leases = Vec::new();
        for expected in [0, 0, 1, 1, 2, 2] {
            let (_, lease) = pool.select(&a, Some(&origin));
            let lease = lease.unwrap();
            assert_eq!(lease.index, expected);
            leases.push(lease);
        }
        assert_eq!(origin.active.load(Ordering::Relaxed), 3);
        for _ in 0..20 {
            leases.push(origin.reserve());
        }
        assert_eq!(origin.active.load(Ordering::Relaxed), 3);
        assert_eq!(pool.origin(&b).unwrap().active.load(Ordering::Relaxed), 1);
        // Empty only shard 1: it must be chosen, not a round-robin busy shard.
        leases.retain(|lease| lease.index != 1);
        assert_eq!(origin.reserve().index, 1);
        drop(leases);
        assert!(
            origin
                .outstanding
                .iter()
                .all(|n| n.load(Ordering::Relaxed) == 0)
        );
        assert_eq!(origin.reserve().index, 0);
    }

    #[test]
    fn adaptive_config_roundtrip_and_reload_preserve_only_compatible_loads() {
        let config = Config {
            upstream_pool_max_shards: Some(3),
            upstream_pool_target_requests: 2,
            ..Config::default()
        };
        let policy: crate::GatewayConfig = config.clone().into();
        let roundtrip = policy.legacy(&crate::AuthPolicy::HostManaged);
        assert_eq!(roundtrip.upstream_pool_max_shards, Some(3));
        assert_eq!(roundtrip.upstream_pool_target_requests, 2);
        let pool = ClientPool::prepare(&config, None).unwrap();
        let url = reqwest::Url::parse("https://localhost/a").unwrap();
        let origin = pool.origin(&url).unwrap();
        let _leases = (0..5).map(|_| origin.reserve()).collect::<Vec<_>>();
        let mut next = config.clone();
        next.heartbeat_secs += 1;
        let compatible = ClientPool::prepare(&next, Some(&pool)).unwrap();
        assert!(Arc::ptr_eq(&pool, &compatible));
        assert!(Arc::ptr_eq(&origin, &compatible.origin(&url).unwrap()));
        assert_eq!(
            compatible
                .origin(&url)
                .unwrap()
                .active
                .load(Ordering::Relaxed),
            3
        );
        next.upstream_pool_target_requests += 1;
        assert!(!Arc::ptr_eq(
            &pool,
            &ClientPool::prepare(&next, Some(&pool)).unwrap()
        ));
        next = config.clone();
        next.upstream_pool_max_shards = Some(4);
        assert!(!Arc::ptr_eq(
            &pool,
            &ClientPool::prepare(&next, Some(&pool)).unwrap()
        ));
        for max in [0, 17, usize::MAX] {
            next = config.clone();
            next.upstream_pool_max_shards = Some(max);
            assert!(ClientPool::prepare(&next, None).is_err());
        }
        next = config.clone();
        next.upstream_pool_shards = 4;
        assert!(ClientPool::prepare(&next, None).is_err());
        for target in [0, 65537, usize::MAX] {
            next = config.clone();
            next.upstream_pool_target_requests = target;
            assert!(ClientPool::prepare(&next, None).is_err());
        }
    }

    #[test]
    fn concurrent_expansion_stays_within_ceiling_and_releases_every_lease() {
        let pool = adaptive();
        let origin = pool
            .origin(&reqwest::Url::parse("https://localhost").unwrap())
            .unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let origin = origin.clone();
                scope.spawn(move || {
                    for _ in 0..1000 {
                        let leases = (0..8).map(|_| origin.reserve()).collect::<Vec<_>>();
                        assert!(origin.active.load(Ordering::Acquire) <= 3);
                        drop(leases);
                    }
                });
            }
        });
        assert!(
            origin
                .outstanding
                .iter()
                .all(|n| n.load(Ordering::Relaxed) == 0)
        );
    }

    #[tokio::test]
    async fn response_lease_survives_data_and_releases_on_eof_error_or_cancel() {
        use futures_util::StreamExt;
        let pool = adaptive();
        let origin = pool
            .origin(&reqwest::Url::parse("https://localhost").unwrap())
            .unwrap();
        let mut body = LeasedStream {
            inner: futures_util::stream::iter([Ok::<u8, ()>(1)]),
            lease: Some(origin.reserve()),
        };
        assert_eq!(body.next().await, Some(Ok(1)));
        assert_eq!(origin.outstanding[0].load(Ordering::Relaxed), 1);
        assert_eq!(body.next().await, None);
        assert_eq!(origin.outstanding[0].load(Ordering::Relaxed), 0);
        let mut body = LeasedStream {
            inner: futures_util::stream::iter([Err::<u8, ()>(())]),
            lease: Some(origin.reserve()),
        };
        assert_eq!(body.next().await, Some(Err(())));
        assert_eq!(origin.outstanding[0].load(Ordering::Relaxed), 0);
        drop(body);
        let body = LeasedStream {
            inner: futures_util::stream::pending::<Result<u8>>(),
            lease: Some(origin.reserve()),
        };
        assert_eq!(origin.outstanding[0].load(Ordering::Relaxed), 1);
        drop(body);
        assert_eq!(origin.outstanding[0].load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn tail_drain_holds_lease_until_timeout_not_just_protocol_done() {
        let pool = adaptive();
        let origin = pool
            .origin(&reqwest::Url::parse("https://localhost").unwrap())
            .unwrap();
        let resources = crate::native::resources(&Config::default());
        let body = LeasedStream {
            inner: futures_util::stream::pending::<std::result::Result<bytes::Bytes, reqwest::Error>>(
            ),
            lease: Some(origin.reserve()),
        };
        super::super::upstream::recycle(&resources, body, http::Version::HTTP_2, 20, 100);
        assert_eq!(origin.outstanding[0].load(Ordering::Relaxed), 1);
        tokio::time::timeout(Duration::from_secs(2), async {
            while origin.outstanding[0].load(Ordering::Relaxed) != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn sharding_is_bounded_opt_in_and_http_keeps_the_original_pool() {
        let mut config = Config::default();
        let default = ClientPool::prepare(&config, None).unwrap();
        assert_eq!(default.clients.len(), 1);
        config.upstream_pool_shards = 4;
        let pool = ClientPool::prepare(&config, None).unwrap();
        let https = reqwest::Url::parse("https://localhost/").unwrap();
        let http = reqwest::Url::parse("http://localhost/").unwrap();
        for index in 0..32 {
            assert!(std::ptr::eq(pool.client(&https), &pool.clients[index % 4]));
            assert!(std::ptr::eq(pool.client(&http), &pool.clients[0]));
        }
        for invalid in [0, 17, usize::MAX] {
            config.upstream_pool_shards = invalid;
            assert!(ClientPool::prepare(&config, None).is_err());
        }
    }

    #[test]
    fn proxy_reload_replaces_pools_and_redacts_credentials() {
        let mut config = Config::default();
        let direct = ClientPool::prepare(&config, None).unwrap();
        config.upstream_proxy.https = Some("http://user:private@127.0.0.1:3128".into());
        assert!(!format!("{:?}", config.upstream_proxy).contains("private"));
        let proxied = ClientPool::prepare(&config, Some(&direct)).unwrap();
        assert!(!Arc::ptr_eq(&direct, &proxied));
        let same = ClientPool::prepare(&config, Some(&proxied)).unwrap();
        assert!(Arc::ptr_eq(&same, &proxied));
        config.upstream_proxy.no_proxy = "localhost".into();
        let bypass = ClientPool::prepare(&config, Some(&proxied)).unwrap();
        assert!(!Arc::ptr_eq(&bypass, &proxied));
        config.upstream_proxy.http = Some("invalid://private".into());
        let error = ClientPool::prepare(&config, None).err().unwrap();
        assert!(!error.to_string().contains("private"));
    }

    #[test]
    fn compatible_reload_reuses_all_shards_but_transport_changes_replace_them() {
        let mut config = Config {
            upstream_pool_shards: 4,
            ..Config::default()
        };
        let pool = ClientPool::prepare(&config, None).unwrap();
        config.heartbeat_secs += 1;
        assert!(Arc::ptr_eq(
            &pool,
            &ClientPool::prepare(&config, Some(&pool)).unwrap()
        ));
        config.connect_timeout_secs += 1;
        let changed = ClientPool::prepare(&config, Some(&pool)).unwrap();
        assert!(!Arc::ptr_eq(&pool, &changed));
        config.upstream_pool_shards = 2;
        let resized = ClientPool::prepare(&config, Some(&changed)).unwrap();
        assert!(!Arc::ptr_eq(&changed, &resized));
        assert_eq!(resized.clients.len(), 2);
        config.upstream_max_connecting += 1;
        assert!(!Arc::ptr_eq(
            &resized,
            &ClientPool::prepare(&config, Some(&resized)).unwrap()
        ));
        for invalid in [0, 257, usize::MAX] {
            config.upstream_max_connecting = invalid;
            assert!(ClientPool::prepare(&config, None).is_err());
        }
    }

    #[tokio::test]
    async fn connector_limit_is_shared_by_shards_and_cancellation_releases_permits() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url =
            reqwest::Url::parse(&format!("https://{}/", listener.local_addr().unwrap())).unwrap();
        let config = Config {
            upstream_pool_shards: 4,
            upstream_max_connecting: 2,
            ..Config::default()
        };
        let pool = ClientPool::prepare(&config, None).unwrap();
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let request = pool.client(&url).get(url.clone());
            jobs.spawn(async move { request.send().await });
        }
        // Accept TCP but deliberately never complete TLS. Four shards must share
        // two permits, instead of independently starting four handshakes.
        let mut sockets = Vec::new();
        for _ in 0..2 {
            sockets.push(
                tokio::time::timeout(Duration::from_secs(2), listener.accept())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        jobs.abort_all();
        while jobs.join_next().await.is_some() {}
        for _ in 0..2 {
            let request = pool.client(&url).get(url.clone());
            jobs.spawn(async move { request.send().await });
        }
        for _ in 0..2 {
            sockets.push(
                tokio::time::timeout(Duration::from_secs(2), listener.accept())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        jobs.abort_all();
        while jobs.join_next().await.is_some() {}
    }

    #[tokio::test]
    async fn connector_permit_is_not_held_for_an_active_response_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url =
            reqwest::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let config = Config {
            upstream_max_connecting: 1,
            ..Config::default()
        };
        let pool = ClientPool::prepare(&config, None).unwrap();
        let server = tokio::spawn(async move {
            let mut sockets = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 4096];
                let mut used = 0;
                while !buffer[..used].ends_with(b"\r\n\r\n") {
                    assert!(used < buffer.len());
                    let read = socket.read(&mut buffer[used..]).await.unwrap();
                    assert!(read > 0);
                    used += read;
                }
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
                    .await
                    .unwrap();
                sockets.push(socket);
            }
            sockets
        });
        let first = pool.client(&url).get(url.clone()).send().await.unwrap();
        let second =
            tokio::time::timeout(Duration::from_secs(2), pool.client(&url).get(url).send())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(first.status(), 200);
        assert_eq!(second.status(), 200);
        let _sockets = server.await.unwrap();
    }

    #[test]
    fn ca_changes_at_the_same_path_replace_transport_and_invalid_trust_fails_closed() {
        let directory = std::env::temp_dir().join(format!(
            "restai-ca-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let file = directory.join("ca.pem");
        let pem = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/https-ca.pem"
        ));
        std::fs::write(&file, pem).unwrap();
        let config = Config {
            upstream_ca_file: Some(file.clone()),
            ..Config::default()
        };
        let pool = ClientPool::prepare(&config, None).unwrap();
        assert!(Arc::ptr_eq(
            &pool,
            &ClientPool::prepare(&config, Some(&pool)).unwrap()
        ));
        // A valid, changed PEM bundle must be reloaded even at the same filename.
        let mut changed = pem.to_vec();
        changed.extend_from_slice(b"\n");
        std::fs::write(&file, changed).unwrap();
        assert!(!Arc::ptr_eq(
            &pool,
            &ClientPool::prepare(&config, Some(&pool)).unwrap()
        ));
        std::fs::write(&file, b"not a certificate").unwrap();
        assert!(ClientPool::prepare(&config, Some(&pool)).is_err());
        std::fs::remove_file(&file).unwrap();
        assert!(ClientPool::prepare(&config, Some(&pool)).is_err());
        std::fs::remove_dir(&directory).unwrap();
    }
}
