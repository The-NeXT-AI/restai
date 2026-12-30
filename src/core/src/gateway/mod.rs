//! Standalone HTTP listener shell; request execution lives in gateway-runtime.
mod transport;
use crate::{Error, Result, config::Config, plugin::Registry};
use bytes::Bytes;
use http::{Request, Response, header};
use http_body_util::combinators::UnsyncBoxBody;
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use restai_gateway_runtime::native::{self, PreparedGateway, WireBody, full};
pub use restai_gateway_runtime::state;
use std::{convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet, time::timeout};
use tokio_util::sync::CancellationToken;
pub type Body<D = Bytes> = UnsyncBoxBody<D, Error>;
pub(crate) struct Resources {
    connections: Arc<Semaphore>,
    shared: Arc<native::Resources>,
    pub(crate) reload: tokio::sync::Mutex<()>,
}
impl Resources {
    pub(crate) fn new(config: &Config) -> Arc<Self> {
        Arc::new(Self {
            connections: Arc::new(Semaphore::new(config.max_connections)),
            shared: native::resources(config),
            reload: tokio::sync::Mutex::new(()),
        })
    }
    pub(crate) fn portal(&self) -> Option<Arc<restai_gateway_runtime::portal::Portal>> {
        self.shared.portal()
    }
}
pub struct Gateway {
    config: Config,
    engine: Arc<PreparedGateway>,
    pub(crate) resources: Arc<Resources>,
}
pub(crate) type GatewaySnapshots = Arc<arc_swap::ArcSwap<Vec<Arc<Gateway>>>>;
pub(crate) type AcceptedConnection = (
    std::net::TcpStream,
    SocketAddr,
    tokio::sync::OwnedSemaphorePermit,
);
enum Connections {
    Listener(TcpListener),
    Dispatched {
        address: SocketAddr,
        receiver: tokio::sync::mpsc::Receiver<AcceptedConnection>,
    },
}
impl Connections {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match self {
            Self::Listener(listener) => listener.local_addr(),
            Self::Dispatched { address, .. } => Ok(*address),
        }
    }
    async fn accept(
        &mut self,
    ) -> std::io::Result<(
        tokio::net::TcpStream,
        SocketAddr,
        Option<tokio::sync::OwnedSemaphorePermit>,
    )> {
        match self {
            Self::Listener(listener) => listener
                .accept()
                .await
                .map(|(socket, peer)| (socket, peer, None)),
            Self::Dispatched { receiver, .. } => {
                let (socket, peer, permit) = receiver.recv().await.ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "connection dispatcher stopped",
                    )
                })?;
                // The acceptor deregistered this socket before handing it off.
                // Only its destination worker registers and drives HTTP I/O.
                Ok((tokio::net::TcpStream::from_std(socket)?, peer, Some(permit)))
            }
        }
    }
}
#[derive(Clone)]
enum GatewaySource {
    Fixed(Arc<Gateway>),
    Reloading {
        snapshots: GatewaySnapshots,
        worker: usize,
    },
}
impl GatewaySource {
    fn current(&self) -> Arc<Gateway> {
        match self {
            Self::Fixed(gateway) => gateway.clone(),
            Self::Reloading { snapshots, worker } => snapshots.load()[*worker].clone(),
        }
    }
}
impl Gateway {
    pub fn new(config: Config, registry: Registry) -> Result<Arc<Self>> {
        config.validate(&registry)?;
        let resources = Resources::new(&config);
        let gateway = Self::prepare(config, registry, resources, None)?;
        gateway.commit_prepared_state();
        Ok(gateway)
    }
    pub(crate) fn prepare(
        config: Config,
        registry: Registry,
        resources: Arc<Resources>,
        previous: Option<&Self>,
    ) -> Result<Arc<Self>> {
        let engine = native::prepare_candidate(
            config.clone(),
            registry,
            resources.shared.clone(),
            previous.map(|old| old.engine.as_ref()),
        )?;
        Ok(Arc::new(Self {
            config,
            engine,
            resources,
        }))
    }
    pub(crate) fn commit_prepared_state(&self) {
        self.engine.commit_prepared_state();
        crate::logging::set_error_logs(self.engine.logs());
    }
    pub(crate) async fn flush_telemetry(&self) {
        let _ = self
            .engine
            .flush_telemetry(self.engine.telemetry_shutdown_timeout())
            .await;
    }
    pub fn metrics(&self) -> String {
        self.engine.metrics()
    }
    pub fn ready(&self) -> bool {
        self.engine.ready()
    }
    pub fn deployment_status(&self) -> Vec<restai_gateway_runtime::routing::DeploymentStatus> {
        self.engine.deployment_status()
    }
    pub fn accounting_status(&self) -> Option<restai_gateway_runtime::access::AccountingStatus> {
        self.engine.accounting_status()
    }
    pub(crate) async fn flush_accounting(&self) -> Result<()> {
        self.resources.shared.stop_accounting();
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.shutdown_timeout_secs);
        loop {
            match self.accounting_status() {
                None => return Ok(()),
                Some(s) if s.pending == 0 && s.healthy && s.closed => return Ok(()),
                Some(s) if !s.healthy => {
                    return Err(Error::Config(
                        "accounting writer failed; funds require reconciliation".into(),
                    ));
                }
                _ => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Timeout("accounting drain"));
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    pub(crate) fn reserve_connection(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.resources.connections.clone().try_acquire_owned().ok()
    }
    pub(crate) fn federation_tls_addr(&self) -> Option<SocketAddr> {
        self.engine.federation_tls_addr()
    }

    pub(crate) async fn serve_federation_tls(
        listener: TcpListener,
        current: impl Fn() -> Arc<Self>,
    ) -> Result<()> {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "federation TLS task failed");
                    }
                }
                accepted = listener.accept() => {
                    let (socket, peer) = accepted?;
                    let gateway = current();
                    let Some(permit) = gateway.reserve_connection() else { continue };
                    let engine = gateway.engine.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        if let Err(error) = engine.accept_federation_tls(socket).await {
                            tracing::debug!(%peer, status=?error.status(), "federation TLS registration rejected");
                        }
                    });
                }
            }
        }
    }
    pub fn config(&self) -> &Config {
        &self.config
    }
    pub async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        stop: CancellationToken,
    ) -> Result<()> {
        if let Some(addr) = self.federation_tls_addr() {
            let tls = TcpListener::bind(addr).await?;
            return tokio::select! {
                result = Self::serve_federation_tls(tls, || self.clone()) => result,
                result = Self::serve_source(GatewaySource::Fixed(self.clone()), Connections::Listener(listener), stop) => result,
            };
        }
        Self::serve_source(
            GatewaySource::Fixed(self),
            Connections::Listener(listener),
            stop,
        )
        .await
    }
    pub(crate) async fn serve_reloading(
        snapshots: GatewaySnapshots,
        worker: usize,
        listener: TcpListener,
        stop: CancellationToken,
    ) -> Result<()> {
        Self::serve_source(
            GatewaySource::Reloading { snapshots, worker },
            Connections::Listener(listener),
            stop,
        )
        .await
    }
    pub(crate) async fn serve_dispatched(
        snapshots: GatewaySnapshots,
        worker: usize,
        address: SocketAddr,
        receiver: tokio::sync::mpsc::Receiver<AcceptedConnection>,
        stop: CancellationToken,
    ) -> Result<()> {
        Self::serve_source(
            GatewaySource::Reloading { snapshots, worker },
            Connections::Dispatched { address, receiver },
            stop,
        )
        .await
    }
    async fn serve_source(
        source: GatewaySource,
        mut listener: Connections,
        stop: CancellationToken,
    ) -> Result<()> {
        let gateway = source.current();
        gateway.config.validate_listener(listener.local_addr()?)?;
        gateway.engine.start_federation();
        drop(gateway);
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "connection task failed");
                    }
                }
                accepted = listener.accept() => {
                    let (socket, peer, permit) = accepted?;
                    let gateway = source.current();
                    let Some(permit) = permit.or_else(|| gateway.reserve_connection()) else {
                        drop(socket);
                        continue;
                    };
                    socket.set_nodelay(true)?;
                    let header_timeout = gateway.config.header_timeout_secs;
                    let write_timeout = gateway.config.downstream_write_timeout_secs;
                    // Transport settings belong to the connection. Request snapshots
                    // are acquired separately, including on existing keep-alive sockets.
                    drop(gateway);
                    let source = source.clone();
                    let shutdown = stop.clone();
                    tasks.spawn(async move {
                        let connection_permit = Arc::new(permit);
                        let _permit = connection_permit.clone();
                        let websocket_shutdown = shutdown.clone();
                        let service = service_fn(move |mut req: Request<Incoming>| {
                            req.extensions_mut().insert(restai_gateway_runtime::access::TransportPeer(peer));
                            req.extensions_mut().insert(restai_gateway_runtime::websocket::Shutdown(websocket_shutdown.clone()));
                            req.extensions_mut().insert(restai_gateway_runtime::websocket::ConnectionLease(connection_permit.clone()));
                            source.current().handle(req)
                        });
                        let mut builder = hyper::server::conn::http1::Builder::new();
                        builder.timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(header_timeout));
                        let connection = builder.serve_connection(
                            TokioIo::new(transport::TimedIo::new(socket, Duration::from_secs(write_timeout))),
                            service,
                        ).with_upgrades();
                        tokio::pin!(connection);
                        tokio::select! {
                            result = &mut connection => {
                                if let Err(error) = result {
                                    tracing::debug!(%peer, %error, "connection closed");
                                }
                            }
                            _ = shutdown.cancelled() => {
                                connection.as_mut().graceful_shutdown();
                                let _ = connection.await;
                            }
                        }
                    });
                }
            }
        }
        let grace = source.current().config.shutdown_timeout_secs;
        let drain = async {
            while tasks.join_next().await.is_some() {}
            source
                .current()
                .resources
                .shared
                .drain_request_tasks()
                .await;
        };
        if timeout(Duration::from_secs(grace), drain).await.is_err() {
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        }
        Ok(())
    }
    async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
    ) -> std::result::Result<Response<WireBody>, Infallible> {
        let path = request.uri().path();
        if matches!(path, "/healthz" | "/readyz")
            || self.config.observability.metrics_path.as_deref() == Some(path)
        {
            let log = self.engine.begin_request(&request);
            let response = self.handle_local(request).await?;
            return Ok(match log {
                Some(log) => log.response(response),
                None => response,
            });
        }
        self.engine.clone().handle(request, None).await
    }
    async fn handle_local(
        self: Arc<Self>,
        request: Request<Incoming>,
    ) -> std::result::Result<Response<WireBody>, Infallible> {
        if request.uri().path() == "/healthz" {
            return Ok(Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .body(full(Bytes::from_static(b"{\"status\":\"ok\"}")))
                .expect("static response"));
        }
        if request.uri().path() == "/readyz" {
            return Ok(Response::builder()
                .status(if self.ready() { 200 } else { 503 })
                .header(header::CONTENT_TYPE, "application/json")
                .body(full(Bytes::from_static(if self.ready() {
                    b"{\"ready\":true}"
                } else {
                    b"{\"ready\":false}"
                })))
                .expect("static readiness"));
        }
        if self.config.observability.metrics_path.as_deref() == Some(request.uri().path()) {
            if request.method() != http::Method::GET {
                return Ok(Response::builder()
                    .status(405)
                    .header(header::ALLOW, "GET")
                    .body(full(Bytes::new()))
                    .expect("static method"));
            }
            if !self.engine.metrics_authorized(request.headers()) {
                return Ok(Response::builder()
                    .status(401)
                    .header(header::WWW_AUTHENTICATE, "Bearer")
                    .body(full(Bytes::new()))
                    .expect("metrics auth"));
            }
            return Ok(Response::builder()
                .header(
                    header::CONTENT_TYPE,
                    "text/plain; version=0.0.4; charset=utf-8",
                )
                .body(full(Bytes::from(self.metrics())))
                .expect("metrics response"));
        }
        self.engine.clone().handle(request, None).await
    }
}

#[cfg(all(test, feature = "protocol-openai"))]
mod listener_tests {
    use super::*;
    #[tokio::test]
    async fn supplied_public_listener_cannot_bypass_configured_loopback_auth_guard() {
        let config = Config {
            routes: vec![crate::config::Route {
                path: "/chat".into(),
                client_protocol: "openai".into(),
                upstream_protocol: "openai".into(),
                upstream_url: "http://127.0.0.1:1".into(),
                upstream_model: None,
                api_key_env: None,
                byok: false,
                stream: None,
                filters: Vec::new(),
                portal_models: false,
            }],
            ..Config::default()
        };
        let gateway = Gateway::new(config, Registry::builtins()).unwrap();
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let error = gateway
            .serve(listener, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("allow_unauthenticated"));
    }
}
