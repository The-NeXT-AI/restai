//! The edge initiates TLS or WSS but serves HTTP/2; only the center can open streams.
#[path = "federation_responses.rs"]
mod responses;
#[path = "federation_tls.rs"]
mod tls;

use super::{PreparedGateway, WireBody, bearer, full, proxy::Proxy, wire};
use crate::{Error, Result};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, header};
use hyper::{client::conn::http2 as client, server::conn::http2 as server, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::{
    convert::Infallible,
    fmt::Write as _,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, duplex},
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    connect_async_tls_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        protocol::{Role, WebSocketConfig},
    },
};
use tokio_util::sync::CancellationToken;

const PROTOCOL: &str = "restai-federation-h2-v1";
pub(super) const NODE: &str = "x-restai-node";
const SLOT: &str = "x-restai-tunnel-slot";
const SESSION: &str = "x-restai-tunnel-session";
const FRAME: usize = 16 * 1024;
const STREAM_WINDOW: u32 = 64 * 1024;
const CONNECTION_WINDOW: u32 = 1024 * 1024;
const HEADER_BYTES: u32 = 32 * 1024;
const IDLE: Duration = Duration::from_secs(15);
const DEAD: Duration = Duration::from_secs(10);
const HANDSHAKE: Duration = Duration::from_secs(5);

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(FRAME)
        .write_buffer_size(0)
        .max_write_buffer_size(3 * FRAME)
        .max_message_size(Some(FRAME))
        .max_frame_size(Some(FRAME))
}

// Read/write independently. Each direction has fixed-size buffers; HTTP/2
// handles per-stream backpressure and multiplexing, not the WSS read loop.
async fn bridge<S: AsyncRead + AsyncWrite + Unpin>(ws: WebSocketStream<S>, io: DuplexStream) {
    let (mut tx, mut rx) = ws.split();
    let (mut read, mut write) = tokio::io::split(io);
    let outbound = async {
        let mut buf = vec![0; FRAME];
        while let Ok(n @ 1..) = read.read(&mut buf).await {
            if tx
                .send(Message::Binary(Bytes::copy_from_slice(&buf[..n])))
                .await
                .is_err()
            {
                break;
            }
        }
    };
    let inbound = async {
        while let Some(Ok(message)) = rx.next().await {
            match message {
                Message::Binary(bytes) if !bytes.is_empty() => {
                    if write.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Message::Ping(_) | Message::Pong(_) => continue,
                _ => break,
            }
        }
    };
    tokio::select! { _ = inbound => {}, _ = outbound => {} }
}

#[derive(Clone, Copy, Debug)]
enum Slot {
    Control,
    Data(usize),
}
impl Slot {
    fn parse(raw: &str) -> Option<Self> {
        if raw == "control" {
            return Some(Self::Control);
        }
        let &[digit @ b'0'..=b'7'] = raw.as_bytes() else {
            return None;
        };
        Some(Self::Data((digit - b'0') as usize))
    }
    fn control(self) -> bool {
        matches!(self, Self::Control)
    }
}

struct Channel {
    epoch: u64,
    stop: CancellationToken,
    sender: OnceLock<client::SendRequest<reqwest::Body>>,
    permits: Arc<Semaphore>,
}
impl Channel {
    fn ready(&self) -> Option<&client::SendRequest<reqwest::Body>> {
        self.sender
            .get()
            .filter(|s| !self.stop.is_cancelled() && !s.is_closed())
    }
}
struct Pool {
    session: String,
    control: Option<Arc<Channel>>,
    data: Vec<Option<Arc<Channel>>>,
    epoch: u64,
    next: usize,
    ws_connections: usize,
}
pub(crate) struct CenterPeer {
    node: String,
    token: [u8; 32],
    streams: usize,
    pool: Mutex<Pool>,
    stop: CancellationToken,
    pub(super) changed: Notify,
}

/// A non-cloneable stream reservation. The same slot is used for sending and
/// its permit follows the response body through cancellation or EOF.
pub(super) struct StreamSlot {
    sender: client::SendRequest<reqwest::Body>,
    permit: OwnedSemaphorePermit,
    channel: Arc<Channel>,
}

impl StreamSlot {
    pub(super) async fn send(
        self,
        request: reqwest::Request,
        dispatched: impl FnOnce() -> Result<()>,
    ) -> Result<reqwest::Response> {
        let Self {
            mut sender,
            permit,
            channel,
        } = self;
        let request = Request::try_from(request).map_err(Error::http)?;
        sender.ready().await.map_err(|_| offline())?;
        if channel.ready().is_none() {
            return Err(offline());
        }
        dispatched()?;
        let response = sender.send_request(request).await.map_err(Error::http)?;
        Ok(response
            .map(|inner| {
                reqwest::Body::wrap(LeasedBody {
                    inner,
                    _permit: permit,
                })
            })
            .into())
    }
}
impl CenterPeer {
    pub(super) fn new(node: &str, token: [u8; 32], config: &wire::ReversePeerConfig) -> Self {
        Self {
            node: node.to_owned(),
            token,
            streams: config.streams_per_connection,
            pool: Mutex::new(Pool {
                session: String::new(),
                control: None,
                data: vec![None; config.data_connections],
                epoch: 0,
                next: 0,
                ws_connections: 0,
            }),
            stop: CancellationToken::new(),
            changed: Notify::new(),
        }
    }
    pub(super) fn retire(&self) {
        self.stop.cancel();
    }
    pub(super) fn retired(&self) -> bool {
        self.stop.is_cancelled()
    }
    pub(super) fn epoch(&self) -> Option<u64> {
        let pool = self.pool.lock().expect("federation tunnel pool poisoned");
        pool.control
            .as_ref()
            .filter(|ch| ch.ready().is_some())
            .map(|ch| ch.epoch)
    }
    pub(super) fn set_websocket_connections(&self, count: usize) {
        let mut pool = self.pool.lock().expect("federation tunnel pool poisoned");
        pool.ws_connections = count;
    }
    /// A ranking hint only. The actual reservation is exclusive in pick().
    pub(super) fn has_capacity(&self) -> bool {
        let pool = self.pool.lock().expect("federation tunnel pool poisoned");
        pool.data[..pool.data.len() - pool.ws_connections]
            .iter()
            .flatten()
            .any(|ch| ch.ready().is_some() && ch.permits.available_permits() > 0)
    }
    fn reserve(self: &Arc<Self>, slot: Slot, session: &str) -> Result<Reservation> {
        let mut pool = self.pool.lock().expect("federation tunnel pool poisoned");
        if self.retired() {
            return Err(offline());
        }
        let (epoch, limit) = match slot {
            Slot::Control => {
                if pool.control.is_some() {
                    return Err(occupied());
                }
                pool.epoch = pool.epoch.wrapping_add(1);
                pool.session.clear();
                pool.session.push_str(session);
                (pool.epoch, 1)
            }
            Slot::Data(i) => {
                if pool.data.get(i).ok_or_else(unauthorized)?.is_some() {
                    return Err(occupied());
                }
                let control = pool
                    .control
                    .as_ref()
                    .filter(|ch| ch.ready().is_some())
                    .filter(|_| pool.session == session)
                    .ok_or_else(offline)?;
                (control.epoch, self.streams)
            }
        };
        let channel = Arc::new(Channel {
            epoch,
            stop: self.stop.child_token(),
            sender: OnceLock::new(),
            permits: Arc::new(Semaphore::new(limit)),
        });
        match slot {
            Slot::Control => pool.control = Some(channel.clone()),
            Slot::Data(i) => pool.data[i] = Some(channel.clone()),
        }
        Ok(Reservation {
            peer: Arc::downgrade(self),
            slot,
            channel,
        })
    }
    pub(super) fn pick(&self, control_epoch: Option<u64>) -> Result<StreamSlot> {
        self.select_stream(control_epoch, false)
    }
    fn select_stream(&self, control_epoch: Option<u64>, websocket: bool) -> Result<StreamSlot> {
        let mut pool = self.pool.lock().expect("federation tunnel pool poisoned");
        let control = pool
            .control
            .as_ref()
            .filter(|ch| ch.ready().is_some())
            .ok_or_else(offline)?;
        let channel = if let Some(epoch) = control_epoch {
            if control.epoch != epoch {
                return Err(offline());
            }
            control
        } else {
            // Rotate ties; prefer the connection with the fewest live streams.
            let start = pool.next;
            pool.next = (start + 1) % pool.data.len();
            // Zero preserves shared capacity. Otherwise reserve the last N
            // channels exclusively for long-lived Responses sessions.
            let split = pool.data.len() - pool.ws_connections;
            let data = if websocket && pool.ws_connections > 0 {
                &pool.data[split..]
            } else {
                &pool.data[..split]
            };
            (0..data.len())
                .map(|i| (start + i) % data.len())
                .filter_map(|i| data[i].as_ref())
                .filter(|ch| ch.ready().is_some())
                .max_by_key(|ch| ch.permits.available_permits())
                .ok_or_else(offline)?
        };
        let permit = channel.permits.clone().try_acquire_owned().map_err(|_| {
            tracing::debug!(node=%self.node, websocket, streams_per_connection=self.streams,
                    data_connections=pool.data.len(), dedicated_ws=pool.ws_connections,
                    "federation tunnel at capacity");
            Error::Busy
        })?;
        Ok(StreamSlot {
            sender: channel.ready().ok_or_else(offline)?.clone(),
            permit,
            channel: channel.clone(),
        })
    }
    pub(crate) async fn send(
        &self,
        request: reqwest::Request,
        epoch: Option<u64>,
        dispatched: impl FnOnce(),
    ) -> Result<reqwest::Response> {
        self.pick(epoch)?
            .send(request, || {
                dispatched();
                Ok(())
            })
            .await
    }
    pub(super) fn accept<B>(
        self: &Arc<Self>,
        gateway: &PreparedGateway,
        mut req: Request<B>,
    ) -> Result<Response<WireBody>> {
        let token = single(req.headers(), "authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|v| !v.is_empty() && v.len() <= 4096)
            .ok_or_else(unauthorized)?;
        if !super::constant_time_eq(&super::digest(token.as_bytes()), &self.token)
            || req.headers().contains_key(header::ORIGIN)
            || single(req.headers(), "sec-websocket-protocol") != Some(PROTOCOL)
        {
            return Err(unauthorized());
        }
        let slot = single(req.headers(), SLOT)
            .and_then(Slot::parse)
            .ok_or_else(unauthorized)?;
        let session = single(req.headers(), SESSION)
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(unauthorized)?;
        let response =
            super::super::websocket::handshake_for(&req, &gateway.config, Some(PROTOCOL))?;
        let reservation = self.reserve(slot, session)?;
        let upgrade = hyper::upgrade::on(&mut req);
        let leases = (
            req.extensions()
                .get::<crate::websocket::ConnectionLease>()
                .cloned(),
            req.extensions()
                .get::<Arc<crate::integrations::control::RequestLease>>()
                .cloned(),
        );
        let shutdown = req
            .extensions()
            .get::<crate::websocket::Shutdown>()
            .map(|s| s.0.clone())
            .unwrap_or_else(|| gateway.resources.tasks.stop.clone());
        tokio::spawn(async move {
            let _leases = leases;
            tokio::select! {
                _ = shutdown.cancelled() => {},
                _ = reservation.channel.stop.cancelled() => {},
                _ = center_channel(upgrade, &reservation) => {},
            }
        });
        Ok(response)
    }
}
impl Drop for CenterPeer {
    fn drop(&mut self) {
        self.retire();
    }
}

pin_project_lite::pin_project! {
    struct LeasedBody {
        #[pin]
        inner: hyper::body::Incoming,
        _permit: OwnedSemaphorePermit,
    }
}
impl http_body::Body for LeasedBody {
    type Data = Bytes;
    type Error = hyper::Error;
    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Bytes>, hyper::Error>>> {
        self.project().inner.poll_frame(cx)
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
}

struct Reservation {
    peer: Weak<CenterPeer>,
    slot: Slot,
    channel: Arc<Channel>,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.channel.stop.cancel();
        let Some(peer) = self.peer.upgrade() else {
            return;
        };
        let mut pool = peer.pool.lock().expect("federation tunnel pool poisoned");
        match self.slot {
            Slot::Control
                if pool
                    .control
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &self.channel)) =>
            {
                pool.control = None;
                for entry in &mut pool.data {
                    if let Some(ch) = entry.take() {
                        ch.stop.cancel();
                    }
                }
                peer.changed.notify_one();
            }
            Slot::Data(i)
                if pool.data[i]
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &self.channel)) =>
            {
                pool.data[i] = None;
            }
            _ => {}
        }
    }
}
async fn center_channel(upgrade: hyper::upgrade::OnUpgrade, reservation: &Reservation) {
    let Ok(Ok(io)) = timeout(HANDSHAKE, upgrade).await else {
        return;
    };
    let ws =
        WebSocketStream::from_raw_socket(TokioIo::new(io), Role::Server, Some(ws_config())).await;
    let (io, other) = duplex(2 * FRAME);
    tokio::select! { _ = bridge(ws, other) => {}, _ = center_h2(io, reservation) => {} }
}

// Remote GOAWAY debug data is opaque and may contain secrets. Record the
// protocol reason, never the peer's debug payload or request headers.
fn connection_end(node: &str, slot: Slot, role: &str, start: Instant, result: hyper::Result<()>) {
    use std::error::Error as _;
    let age_ms = start.elapsed().as_millis() as u64;
    match result {
        Ok(()) => tracing::debug!(
            node,
            ?slot,
            role,
            age_ms,
            "federation HTTP/2 connection closed"
        ),
        Err(error) => {
            let h2 = error.source().and_then(|e| e.downcast_ref::<h2::Error>());
            tracing::warn!(node, ?slot, role, age_ms, %error,
                goaway = h2.is_some_and(h2::Error::is_go_away),
                remote = h2.is_some_and(h2::Error::is_remote),
                reason = ?h2.and_then(h2::Error::reason),
                "federation HTTP/2 connection failed");
        }
    }
}

async fn center_h2<S>(io: S, reservation: &Reservation)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut h2 = client::Builder::new(TokioExecutor::new());
    h2.timer(TokioTimer::new())
        .keep_alive_interval(IDLE)
        .keep_alive_timeout(DEAD)
        .keep_alive_while_idle(true)
        .initial_stream_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .initial_max_send_streams(1)
        .max_send_buf_size(STREAM_WINDOW as usize)
        .max_header_list_size(HEADER_BYTES)
        .max_concurrent_streams(0);
    let Ok((sender, driver)) = h2.handshake::<_, reqwest::Body>(TokioIo::new(io)).await else {
        return;
    };
    let _ = reservation.channel.sender.set(sender);
    if reservation.slot.control()
        && let Some(peer) = reservation.peer.upgrade()
    {
        peer.changed.notify_one();
    }
    let start = Instant::now();
    let result = driver.await;
    if let Some(peer) = reservation.peer.upgrade() {
        connection_end(&peer.node, reservation.slot, "center", start, result);
    }
}

pub(super) fn single<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    let mut values = headers.get_all(key).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}
pub(super) fn unauthorized() -> Error {
    Error::Policy {
        status: StatusCode::UNAUTHORIZED,
        reason: "invalid_federation_tunnel_credentials",
        retry_after: None,
    }
}
pub(super) fn offline() -> Error {
    Error::Policy {
        status: StatusCode::SERVICE_UNAVAILABLE,
        reason: "federation_tunnel_offline",
        retry_after: None,
    }
}
fn occupied() -> Error {
    Error::Policy {
        status: StatusCode::CONFLICT,
        reason: "federation_tunnel_slot_occupied",
        retry_after: None,
    }
}

#[derive(Clone)]
struct EdgeRun {
    url: reqwest::Url,
    proxy: Option<Arc<Proxy>>,
    node: HeaderValue,
    token: HeaderValue,
    tls: Arc<rustls::ClientConfig>,
    target: Arc<Mutex<Weak<PreparedGateway>>>,
}
pub(super) struct Edge {
    run: EdgeRun,
    data: usize,
    started: AtomicBool,
    stop: CancellationToken,
}
impl Edge {
    pub(super) fn new(
        url: reqwest::Url,
        node: &str,
        token: &str,
        ca: &[u8],
        data: usize,
        proxy: Option<Arc<Proxy>>,
    ) -> Result<Self> {
        let mut roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for cert in CertificateDer::pem_slice_iter(ca) {
            let cert = cert.map_err(|_| Error::Config("invalid reverse federation CA".into()))?;
            roots
                .add(cert)
                .map_err(|_| Error::Config("invalid reverse federation CA".into()))?;
        }
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(Error::http)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        if url.scheme() == "tls" {
            tls.alpn_protocols = vec![wire::NATIVE_ALPN.to_vec()];
        }
        Ok(Self {
            run: EdgeRun {
                url,
                proxy,
                node: HeaderValue::from_str(node).expect("validated node id"),
                token: bearer(token)?,
                tls: Arc::new(tls),
                target: Default::default(),
            },
            data,
            started: AtomicBool::new(false),
            stop: CancellationToken::new(),
        })
    }
    pub(super) fn retire(&self) {
        self.stop.cancel();
    }
    pub(super) fn retired(&self) -> bool {
        self.stop.is_cancelled()
    }
    pub(super) fn start(&self, gateway: Weak<PreparedGateway>, shutdown: CancellationToken) {
        *self
            .run
            .target
            .lock()
            .expect("federation tunnel target poisoned") = gateway;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut random = [0u8; 16];
        if SystemRandom::new().fill(&mut random).is_err() {
            self.started.store(false, Ordering::Release);
            tracing::error!("could not allocate reverse federation session identity");
            return;
        }
        let mut session = String::with_capacity(32);
        for byte in random {
            write!(session, "{byte:02x}").expect("write to String");
        }
        let session = HeaderValue::from_str(&session).expect("hexadecimal session ID");
        for slot in std::iter::once(Slot::Control).chain((0..self.data).map(Slot::Data)) {
            let run = self.run.clone();
            let session = session.clone();
            let stop = self.stop.clone();
            let shutdown = shutdown.clone();
            handle.spawn(async move {
                tokio::select! {
                    _ = stop.cancelled() => {},
                    _ = shutdown.cancelled() => {},
                    _ = run.reconnect(slot, session) => {},
                }
            });
        }
    }
}
impl Drop for Edge {
    fn drop(&mut self) {
        self.retire();
    }
}
impl EdgeRun {
    async fn reconnect(&self, slot: Slot, session: HeaderValue) {
        let mut delay = 250u64;
        let mut reconnects = 0u64;
        loop {
            let start = Instant::now();
            self.connect(slot, &session).await;
            if start.elapsed() >= IDLE {
                delay = 250;
            }
            let mut random = [0u8; 2];
            let _ = SystemRandom::new().fill(&mut random);
            let jitter = u64::from(u16::from_le_bytes(random)) % (delay / 2);
            reconnects += 1;
            tracing::debug!(node=?self.node, ?slot, reconnects, retry_ms=delay+jitter,
                transport=self.url.scheme(), "federation tunnel reconnect");
            sleep(Duration::from_millis(delay + jitter)).await;
            delay = (delay * 2).min(10_000);
        }
    }
    async fn connect(&self, slot: Slot, session: &HeaderValue) {
        if self.url.scheme() == "tls" {
            match timeout(HANDSHAKE, self.connect_tls(slot, session)).await {
                Ok(Ok(socket)) => {
                    let peer = socket
                        .get_ref()
                        .0
                        .peer_addr()
                        .ok()
                        .map(crate::access::TransportPeer);
                    self.serve_h2(socket, peer, slot).await;
                }
                _ => tracing::debug!(
                    control = slot.control(),
                    "reverse federation TLS registration failed"
                ),
            }
            return;
        }
        let Ok(mut request) = self.url.as_str().into_client_request() else {
            return;
        };
        let headers = request.headers_mut();
        headers.insert(header::AUTHORIZATION, self.token.clone());
        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(PROTOCOL),
        );
        headers.insert(NODE, self.node.clone());
        headers.insert(SESSION, session.clone());
        headers.insert(
            SLOT,
            match slot {
                Slot::Control => HeaderValue::from_static("control"),
                Slot::Data(i) => HeaderValue::from(i),
            },
        );
        let attempt = async {
            if let Some(proxy) = &self.proxy {
                let socket = proxy.connect(&self.url).await.inspect_err(|error| {
                    tracing::debug!(%error, "reverse federation proxy connection failed");
                })?;
                client_async_tls_with_config(
                    request,
                    socket,
                    Some(ws_config()),
                    Some(Connector::Rustls(self.tls.clone())),
                )
                .await
                .map_err(Error::http)
            } else {
                connect_async_tls_with_config(
                    request,
                    Some(ws_config()),
                    true,
                    Some(Connector::Rustls(self.tls.clone())),
                )
                .await
                .map_err(Error::http)
            }
        };
        let (ws, response) = match timeout(HANDSHAKE, attempt).await {
            Ok(Ok(result)) => result,
            _ => {
                tracing::debug!(
                    control = slot.control(),
                    "reverse federation WSS connect failed"
                );
                return;
            }
        };
        if single(response.headers(), "sec-websocket-protocol") != Some(PROTOCOL) {
            return;
        }
        let (io, other) = duplex(2 * FRAME);
        let peer = match ws.get_ref() {
            MaybeTlsStream::Plain(socket) => socket.peer_addr().ok(),
            MaybeTlsStream::Rustls(socket) => socket.get_ref().0.peer_addr().ok(),
            _ => None,
        }
        .map(crate::access::TransportPeer);
        tokio::select! { _ = bridge(ws, other) => {}, _ = self.serve_h2(io, peer, slot) => {} }
    }

    async fn serve_h2<S>(&self, io: S, peer: Option<crate::access::TransportPeer>, slot: Slot)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let target = self.target.clone();
        let service = service_fn(move |mut req: Request<hyper::body::Incoming>| {
            if let Some(peer) = peer {
                req.extensions_mut().insert(peer);
            }
            let gateway = target
                .lock()
                .expect("federation tunnel target poisoned")
                .upgrade();
            async move {
                if !slot.control()
                    && req.method() == Method::CONNECT
                    && let Some(gateway) = gateway.as_ref()
                {
                    if let Err(error) = gateway.authorize_responses_stream(&mut req) {
                        return Ok(Response::builder()
                            .status(error.status())
                            .body(full(Bytes::new()))
                            .expect("static rejection"));
                    }
                    return gateway.clone().handle(req, None).await;
                }
                let allowed = req.uri().query().is_none()
                    && match slot {
                        Slot::Control => {
                            req.method() == Method::GET && req.uri().path() == wire::CATALOG
                        }
                        Slot::Data(_) => {
                            req.method() == Method::POST && req.uri().path() == wire::INFERENCE
                        }
                    };
                if allowed && let Some(gateway) = gateway {
                    return gateway.handle(req, None).await;
                }
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(full(Bytes::new()))
                        .expect("static tunnel response"),
                )
            }
        });
        let mut h2 = server::Builder::new(TokioExecutor::new());
        h2.timer(TokioTimer::new())
            .keep_alive_interval(IDLE)
            .keep_alive_timeout(DEAD)
            .initial_stream_window_size(STREAM_WINDOW)
            .initial_connection_window_size(CONNECTION_WINDOW)
            .max_send_buf_size(STREAM_WINDOW as usize)
            .max_header_list_size(HEADER_BYTES)
            // The control slot polls one catalog at a time. Data streams are
            // governed by the configured gateway and deployment admission limits.
            .max_concurrent_streams(slot.control().then_some(1));
        let start = Instant::now();
        let result = h2.serve_connection(TokioIo::new(io), service).await;
        connection_end(
            self.node.to_str().expect("validated node id"),
            slot,
            "edge",
            start,
            result,
        );
    }
}
