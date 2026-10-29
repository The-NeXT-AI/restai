//! Native client WS -> DashScope task WS. One live task, bounded memory, no replay.
use super::*;
use crate::protocol::operations::speech_ws::{Event, StreamingSession, parse_message};
use futures_util::SinkExt;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
    },
};
#[cfg(all(test, feature = "protocol-openai"))]
mod tests;
fn failure() -> Error {
    Error::Protocol("speech WebSocket transport/session failure".into())
}

struct Traffic {
    messages: u64,
    bytes: u64,
    max_messages: u64,
    max_bytes: u64,
}
impl Traffic {
    fn add(&mut self, len: usize) -> Result<()> {
        self.messages = self
            .messages
            .checked_add(1)
            .ok_or(Error::Limit("speech WS messages"))?;
        self.bytes = self
            .bytes
            .checked_add(len as u64)
            .ok_or(Error::Limit("speech WS bytes"))?;
        if self.messages > self.max_messages || self.bytes > self.max_bytes {
            return Err(Error::Limit("speech WS session traffic"));
        }
        Ok(())
    }
}
async fn send<S>(ws: &mut WebSocketStream<S>, message: Message, duration: Duration) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    timeout(duration, ws.send(message))
        .await
        .map_err(|_| Error::Timeout("speech WS write"))?
        .map_err(|_| failure())
}
impl PreparedGateway {
    pub(super) async fn speech_websocket<B>(
        self: Arc<Self>,
        index: usize,
        mut req: Request<B>,
        mut observation: Option<crate::telemetry::Observation>,
        observer: Option<Arc<dyn crate::Observer>>,
        id: u64,
    ) -> Result<Response<WireBody>>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        let route = &self.routes[index];
        let c = &self.config;
        if req.method() != http::Method::GET {
            return Ok(Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header(header::ALLOW, "GET")
                .body(full(Bytes::new()))
                .expect("static response"));
        }
        let mut response = websocket::handshake(&req, c, false)?;
        if req.uri().query().is_some() || req.headers().contains_key("idempotency-key") {
            return Err(Error::Invalid(
                "speech WS does not accept query parameters or idempotency keys".into(),
            ));
        }
        let model = route
            .effective_model
            .as_deref()
            .expect("fixed speech model");
        let mut ticket = if let Some(access) = &self.access {
            access
                .admit_peer(req.extensions().get::<crate::access::TransportPeer>())
                .map_err(crate::access::Rejection::error)?;
            let key = access
                .authenticate_index(req.headers(), route.access_route_id)
                .map_err(crate::access::Rejection::error)?;
            let mut ticket = access.begin(key).map_err(crate::access::Rejection::error)?;
            ticket.admit_speech_connection(model)?;
            ticket.end_reading();
            Some(ticket)
        } else {
            None
        };
        if let Some(key) = &self.gateway_key {
            let supplied = websocket::single(req.headers(), "authorization")?
                .and_then(|v| v.strip_prefix("Bearer "));
            if !supplied.is_some_and(|v| constant_time_eq(v.as_bytes(), key.as_bytes())) {
                return Err(crate::access::Rejection::Unauthorized.error());
            }
        }
        let permit = self
            .resources
            .inflight
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let scopes = (
            route.admission.acquire(self.route_limit)?,
            route.upstream_admission.acquire(self.upstream_limit)?,
        );
        let mut budget = self.resources.bodies.lease();
        budget.resize(
            c.max_event_bytes
                .checked_mul(32)
                .ok_or(Error::Limit("speech WS buffer exposure"))?,
        )?;
        let ws_config = WebSocketConfig::default()
            .read_buffer_size(4096)
            .write_buffer_size(4096)
            .max_write_buffer_size(c.max_event_bytes.saturating_add(8192))
            .max_message_size(Some(c.max_event_bytes))
            .max_frame_size(Some(c.max_event_bytes));
        let mut upstream_request = route.urls[0]
            .as_str()
            .into_client_request()
            .map_err(|_| failure())?;
        for (key, value) in &route.headers {
            upstream_request
                .headers_mut()
                .insert(key.clone(), value.clone());
        }
        let stop = req
            .extensions()
            .get::<crate::websocket::Shutdown>()
            .map(|s| s.0.clone())
            .unwrap_or_else(|| self.resources.tasks.stop.clone());
        let dialing = timeout(
            Duration::from_secs(c.connect_timeout_secs + c.upstream_header_timeout_secs),
            tokio_tungstenite::connect_async_with_config(upstream_request, Some(ws_config), true),
        );
        let (upstream, _) = tokio::select! {
            biased;
            _ = self.resources.tasks.stop.cancelled() => return Err(Error::Busy),
            _ = stop.cancelled() => return Err(Error::Busy),
            result = dialing => result.map_err(|_| Error::Timeout("speech WS upstream handshake"))?
                .map_err(|_| failure())?,
        };
        let upgrade = hyper::upgrade::on(&mut req);
        let owner = req
            .extensions()
            .get::<Arc<crate::integrations::control::RequestLease>>()
            .cloned();
        let connection = req
            .extensions()
            .get::<crate::websocket::ConnectionLease>()
            .cloned();
        let activity = self
            .resources
            .tasks
            .enter(crate::integrations::tasks::Kind::Request);
        let mut context = RequestContext::new(id, route.config.path.clone());
        context.client_model = model.into();
        for phase in [
            Phase::Reading,
            Phase::Routing,
            Phase::Connecting,
            Phase::Headers,
            Phase::Streaming,
        ] {
            context.state.advance(phase)?;
        }
        if let Some(o) = &mut observation {
            o.report.status = 101;
            o.report.client_model = Some(model.into());
            o.report.upstream_model = Some(model.into());
            if let Some(t) = &ticket {
                let (tenant, key) = t.identity();
                o.report.tenant_id = Some(tenant);
                o.report.credential_id = Some(key);
            }
        }
        response
            .headers_mut()
            .insert("x-request-id", id.to_string().parse().expect("numeric ID"));
        tokio::spawn(async move {
            let (_permit, _scopes, _budget, _activity, _owner, _connection) =
                (permit, scopes, budget, activity, owner, connection);
            let result = async {
                let upgraded = timeout(
                    Duration::from_secs(self.config.header_timeout_secs),
                    upgrade,
                )
                .await
                .map_err(|_| Error::Timeout("speech WS downstream Upgrade"))?
                .map_err(|_| failure())?;
                let downstream = WebSocketStream::from_raw_socket(
                    hyper_util::rt::TokioIo::new(upgraded),
                    Role::Server,
                    Some(ws_config),
                )
                .await;
                self.relay_speech_websocket(index, downstream, upstream, &mut ticket, &stop)
                    .await
            };
            let result = tokio::select! {
                biased;
                _ = self.resources.tasks.stop.cancelled() => Err(Error::Busy),
                _ = stop.cancelled() => Err(Error::Busy),
                result = timeout(Duration::from_secs(self.config.max_stream_secs), result) =>
                    result.map_err(|_| Error::Timeout("speech WS lifetime")).and_then(|r| r),
            };
            let phase = if result.is_ok() {
                Phase::Completed
            } else {
                Phase::Failed
            };
            let _ = context.state.advance(phase);
            if let Some(o) = &mut observation {
                if let Err(error) = &result {
                    o.error(error);
                }
                o.finish(phase);
            }
            if let Some(observer) = observer {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    observer.on_finish(&context)
                }));
            }
            drop(ticket); // Known final evidence settles; a dispatched incomplete task remains Unknown.
            tracing::info!(
                request_id = id,
                complete = result.is_ok(),
                "speech WebSocket session finalized"
            );
        });
        Ok(response)
    }
    async fn relay_speech_websocket<D, U>(
        &self,
        index: usize,
        mut down: WebSocketStream<D>,
        mut up: WebSocketStream<U>,
        ticket: &mut Option<crate::access::Ticket>,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<()>
    where
        D: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        U: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let c = &self.config;
        let route = &self.routes[index];
        let backend = route
            .upstream
            .operation()
            .and_then(|s| s.speech_websocket())
            .expect("speech backend");
        let model = route
            .effective_model
            .as_deref()
            .expect("fixed speech model");
        let pricing = c.speech_model(&route.config.path);
        let mut session = StreamingSession::new(
            backend,
            c.speech_bridge.max_audio_seconds,
            c.speech_bridge.max_text_bytes,
            c.max_response_bytes,
            pricing.map(|(_, p)| p.pricing.max_units),
        );
        let mut traffic = Traffic {
            messages: 0,
            bytes: 0,
            max_messages: c
                .speech_bridge
                .max_messages
                .min(c.websocket.max_session_messages),
            max_bytes: c
                .speech_bridge
                .max_session_bytes
                .min(c.websocket.max_session_bytes),
        };
        let up_write = Duration::from_secs(c.body_timeout_secs);
        let down_write = Duration::from_secs(c.downstream_write_timeout_secs);
        let idle = Duration::from_secs(c.stream_idle_timeout_secs);
        let mut progress = Instant::now();
        let mut starting_deadline =
            Some(progress + Duration::from_secs(c.upstream_header_timeout_secs));
        let result = async {
            loop {
                let deadline = starting_deadline.map_or(progress + idle, |d| d.min(progress + idle));
                let (client, message) = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Err(Error::Busy),
                    _ = self.resources.tasks.stop.cancelled() => return Err(Error::Busy),
                    _ = tokio::time::sleep_until(deadline) => return Err(Error::Timeout("speech WS idle/task-started")),
                    m = up.next() => (false,m),
                    m = down.next() => (true,m),
                };
                let message = message.ok_or_else(failure)?.map_err(|_| failure())?;
                traffic.add(message.len())?;
                match &message {
                    Message::Close(_) => return Err(failure()),
                    Message::Ping(_) | Message::Pong(_) => {
                        if client { timeout(down_write, down.flush()).await.map_err(|_| Error::Timeout("speech WS control"))?.map_err(|_| failure())?; }
                        else { timeout(up_write, up.flush()).await.map_err(|_| Error::Timeout("speech WS control"))?.map_err(|_| failure())?; }
                        continue;
                    }
                    Message::Text(text) => {
                        let mut value = parse_message(text.as_bytes()).map_err(|_| {
                            if client { Error::Invalid("invalid/ambiguous speech client JSON".into()) }
                            else { Error::Protocol("invalid/ambiguous speech upstream JSON".into()) }
                        })?;
                        if client {
                            let starting = session.waiting_run();
                            session.client(&mut value, model)?;
                            if starting {
                                if let Some(t) = ticket.as_mut() { t.admit_speech(model, pricing, session.task_id().expect("task ID"), 1)?; }
                                starting_deadline = Some(Instant::now() + Duration::from_secs(c.upstream_header_timeout_secs));
                            }
                            if value["header"]["action"] == "finish-task"
                                && let Some(t) = ticket.as_mut() {
                                t.speech_coverage(session.coverage_floor())?;
                            }
                            let encoded = crate::json::to_string(&value)?;
                            if encoded.len() > c.max_event_bytes { return Err(Error::Limit("speech WS command bytes")); }
                            traffic.add(encoded.len())?;
                            if let Some(t) = ticket.as_mut() { t.dispatched(); }
                            send(&mut up, Message::Text(encoded.into()), up_write).await?;
                        } else {
                            let event = session.server(&value)?;
                            if event == Event::Started { starting_deadline = None; }
                            if pricing.is_some() && event == Event::Finished && !session.billing_usage().complete {
                                return Err(Error::Protocol("speech task lacks final supplier usage".into()));
                            }
                            if let Some(t) = ticket.as_mut() { t.speech_usage(session.billing_usage())?; }
                            // Read trusted evidence before forwarding any mutable/provider content.
                            traffic.add(message.len())?;
                            send(&mut down, message, down_write).await?;
                            if event == Event::Finished { return Ok(()); }
                        }
                    }
                    Message::Binary(bytes) => {
                        if client { session.client_binary(bytes)?; traffic.add(bytes.len())?; send(&mut up, message, up_write).await?; }
                        else { session.server_binary(bytes)?; traffic.add(bytes.len())?; send(&mut down, message, down_write).await?; }
                    }
                    _ => return Err(failure()),
                }
                progress = Instant::now();
            }
        }.await;
        let close = CloseFrame {
            code: if result.is_ok() {
                CloseCode::Normal
            } else {
                CloseCode::Policy
            },
            reason: if result.is_ok() {
                "speech task finished".into()
            } else {
                "speech task failed or session policy rejected".into()
            },
        };
        let _ = timeout(Duration::from_millis(100), async {
            let _ = down.close(Some(close.clone())).await;
            let _ = up.close(Some(close)).await;
        })
        .await;
        result
    }
}
