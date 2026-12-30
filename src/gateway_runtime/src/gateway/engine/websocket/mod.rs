//! Native WS/WSS bridge. No retries, redirect following, credential forwarding or SSE wrapping.
mod hooks;
mod live;
mod meter;
#[cfg(all(test, feature = "protocol-openai", feature = "protocol-gemini"))]
mod tests;
use super::*;
use crate::plugin::{WebSocketDirection, WebSocketSession};
use crate::protocol::realtime::{Duplex, Protocol, RealtimeBridge};
use futures_util::SinkExt;
use hooks::Hooks;
use meter::Meter;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        handshake::server::create_response_with_body,
        protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
    },
};

trait Socket: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Socket for T {}

fn ws_error() -> Error {
    Error::Protocol("WebSocket upstream/transport failure".into())
}
// HTTP Upgrade uses the configured proxy for ws and CONNECT for wss. Keep
// HTTP/1.1 negotiation explicit, and validate the server handshake before
// handing upgraded I/O (including already buffered frames) to tungstenite.
async fn connect_websocket(
    request: Request<()>,
    config: &Config,
    ca: &[u8],
) -> Result<(reqwest::Upgraded, http::HeaderMap)> {
    let (parts, _) = request.into_parts();
    let mut url = reqwest::Url::parse(&parts.uri.to_string()).map_err(|_| ws_error())?;
    let scheme = if url.scheme() == "wss" {
        "https"
    } else {
        "http"
    };
    url.set_scheme(scheme).map_err(|_| ws_error())?;
    let expected = tokio_tungstenite::tungstenite::handshake::derive_accept_key(
        parts
            .headers
            .get("sec-websocket-key")
            .ok_or_else(ws_error)?
            .as_bytes(),
    );
    let mut builder = reqwest::Client::builder()
        .http1_only()
        .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if !ca.is_empty() {
        for cert in reqwest::Certificate::from_pem_bundle(ca).map_err(Error::http)? {
            builder = builder.add_root_certificate(cert);
        }
    }
    for proxy in config.upstream_proxy.proxies()? {
        builder = builder.proxy(proxy);
    }
    let response = builder
        .build()
        .map_err(|_| ws_error())?
        .get(url)
        .headers(parts.headers)
        .send()
        .await
        .map_err(|_| ws_error())?;
    let headers = response.headers();
    if response.status() != StatusCode::SWITCHING_PROTOCOLS
        || !single(headers, "upgrade")?.is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        || !single(headers, "connection")?.is_some_and(|v| {
            v.split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("upgrade"))
        })
        || single(headers, "sec-websocket-accept")? != Some(expected.as_str())
        || headers.contains_key("sec-websocket-extensions")
        || headers.contains_key("sec-websocket-protocol")
    {
        return Err(ws_error());
    }
    let headers = headers.clone();
    let io = response.upgrade().await.map_err(|_| ws_error())?;
    Ok((io, headers))
}

fn clean_close(frame: &Option<CloseFrame>) -> bool {
    frame
        .as_ref()
        .is_none_or(|f| matches!(f.code, CloseCode::Normal | CloseCode::Away))
}
pub(super) fn single<'a>(
    headers: &'a http::HeaderMap,
    name: &'static str,
) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let value = values.next();
    if values.next().is_some() {
        return Err(Error::Invalid("duplicate WebSocket/security header".into()));
    }
    value
        .map(|v| {
            v.to_str()
                .map_err(|_| Error::Invalid("invalid WebSocket header".into()))
        })
        .transpose()
}
impl PreparedGateway {
    pub(super) async fn websocket<B>(
        self: Arc<Self>,
        index: usize,
        mut req: Request<B>,
        observation: &mut Option<crate::telemetry::Observation>,
        observer: Option<Arc<dyn crate::Observer>>,
        id: u64,
    ) -> Result<Response<WireBody>>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        let entry = &self.routes[index];
        if entry.config.portal_models
            && crate::config::catalog_protocols::is_pending(&entry.config.upstream_url)
        {
            return Err(Error::Policy {
                status: StatusCode::NOT_FOUND,
                reason: "route_not_found",
                retry_after: None,
            });
        }
        if req.method() != http::Method::GET {
            return Ok(Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header(header::ALLOW, "GET")
                .body(full(Bytes::new()))
                .expect("method"));
        }
        let protocol = entry
            .client
            .websocket_protocol()
            .unwrap_or(Protocol::OpenaiResponsesWs);
        let ticket_model = self.transport_model(&req, index)?;
        let browser = if let Some(portal) = &self.portal {
            portal
                .exchange_browser_ticket(&mut req, &entry.config.path, &ticket_model)
                .await?
        } else {
            false
        };
        let grant = req
            .extensions()
            .get::<federation::ResponsesStream>()
            .cloned();
        let tunnel = grant.is_some();
        let mut response = if tunnel {
            if protocol != Protocol::OpenaiResponsesWs
                || entry.peer_provider.is_some()
                || entry.byok
                || entry.config.portal_models
                || self.routing.has_path(index)
            {
                return Err(crate::access::Rejection::Forbidden.error());
            }
            Response::new(full(Bytes::new()))
        } else {
            handshake(&req, &self.config, protocol == Protocol::OpenaiRealtime)?
        };
        if browser {
            response.headers_mut().insert(
                "sec-websocket-protocol",
                http::HeaderValue::from_static("restai"),
            );
        }
        let public_model = self.transport_model(&req, index)?;
        let mut ticket = self
            .authenticate_transport(
                req.headers(),
                req.extensions()
                    .get::<crate::access::TransportPeer>()
                    .copied(),
                index,
            )
            .await?;
        let credential = self.transport_credential(&req, index, &public_model)?;
        let identity = self.routing.request_identity(
            ticket.as_ref().map(|t| t.identity()),
            req.extensions().get::<crate::RoutingIdentity>(),
            credential.as_ref().map(|c| c.key()),
        );
        let manual = self.transport_manual(&req)?;
        let (selected, mut deployment, origin_scope) = self
            .select_transport(
                index,
                &public_model,
                ticket.as_ref(),
                credential.as_ref(),
                identity,
                manual.as_deref(),
            )
            .await?;
        let route = &self.routes[selected];
        let upstream_protocol = route
            .upstream
            .websocket_protocol()
            .unwrap_or(Protocol::OpenaiResponsesWs);
        let model = route
            .effective_model
            .as_deref()
            .ok_or_else(|| Error::Invalid("WebSocket model is unavailable".into()))?;
        let local_policy = self
            .config
            .websocket
            .policy(upstream_protocol, model)
            .cloned();
        let mut policy = local_policy.clone();
        if let Some(t) = ticket.as_mut() {
            t.bind_runtime_channel(route.portal_channel.clone());
            t.bind_supplier(route.urls[0].as_str(), model);
            policy = t
                .admit_websocket_route(
                    model,
                    route.metering_model.as_deref(),
                    upstream_protocol,
                    local_policy.as_ref(),
                    route.byok,
                )
                .await?;
            t.end_reading()?;
        }
        if !tunnel && let Some(key) = &self.gateway_key {
            let supplied =
                single(req.headers(), "authorization")?.and_then(|s| s.strip_prefix("Bearer "));
            if !supplied.is_some_and(|s| constant_time_eq(s.as_bytes(), key.as_bytes())) {
                return Err(crate::access::Rejection::Unauthorized.error());
            }
        }
        let strict = !route.byok && ticket.as_ref().is_some_and(|t| t.requires_metering());
        let mut realtime = if upstream_protocol == Protocol::OpenaiLive {
            None
        } else {
            let meter = Meter::new(
                upstream_protocol,
                model,
                policy,
                strict,
                tunnel
                    || route.peer_provider.is_some()
                    || self.access.is_some()
                    || self.portal.is_some(),
            );
            let mut bridge = RealtimeBridge::new(
                protocol,
                upstream_protocol,
                model,
                &format!("restai-ws-{id}"),
                self.config.max_event_bytes,
                strict,
            )?
            .with_strict_conversion(self.config.strict_protocol_conversion);
            if strict && let Some(policy) = &meter.policy {
                bridge.set_output_limit(policy.max_output_tokens)?;
            }
            Some((meter, bridge))
        };
        let permit = self
            .resources
            .inflight
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let scopes = (
            route.admission.acquire(self.route_limit)?,
            match origin_scope {
                Some(scope) => scope,
                None => route.upstream_admission.acquire(self.upstream_limit)?,
            },
        );
        let max = self.config.max_event_bytes;
        let mut budget = self.resources.bodies.lease();
        // Two read payloads, transformed JSON payload and two bounded write buffers.
        budget.resize(
            max.checked_mul(
                if protocol != upstream_protocol || !route.config.filters.is_empty() {
                    12
                } else {
                    6
                },
            )
            .ok_or(Error::Limit("WebSocket buffer exposure"))?,
        )?;
        let ws_config = WebSocketConfig::default()
            .read_buffer_size(4096)
            .write_buffer_size(4096)
            .max_write_buffer_size(max.saturating_add(8192))
            .max_message_size(Some(max))
            .max_frame_size(Some(max));
        let mut url = route.urls[0].clone();
        if matches!(url.scheme(), "http" | "https") {
            let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
            url.set_scheme(scheme).map_err(|_| ws_error())?;
        }
        if upstream_protocol == Protocol::OpenaiRealtime {
            url.set_query(None);
            url.query_pairs_mut().append_pair("model", model);
        }
        let shared_live_key = (self.access.is_some() || self.portal.is_some()) && !route.byok;
        if upstream_protocol == Protocol::OpenaiLive {
            live::Session::new(model, &public_model, shared_live_key).for_path(url.path())?;
        }
        // A peer session sends only a CONNECT with the federation credential.
        // Never assemble provider headers for that logical destination.
        let upstream_request = if route.peer_provider.is_some() {
            None
        } else {
            let mut upstream_request =
                url.as_str().into_client_request().map_err(|_| ws_error())?;
            for (key, value) in route
                .request_headers(route.byok.then_some(credential.as_ref()).flatten())?
                .iter()
            {
                upstream_request
                    .headers_mut()
                    .insert(key.clone(), value.clone());
            }
            http_policy::Exchange::new(
                route,
                &entry.config.client_protocol,
                req.uri(),
                req.headers(),
            )
            .websocket_headers(upstream_request.headers_mut())?;
            if let Some(correlation) = ticket.as_ref().and_then(|t| t.correlation()) {
                upstream_request.headers_mut().insert(
                    "x-restai-request-id",
                    correlation.parse().map_err(|_| ws_error())?,
                );
            }
            Some(upstream_request)
        };
        #[cfg(feature = "otel")]
        let otel_call = observation.as_ref().and_then(|o| o.otel.as_ref()).map(|o| {
            o.begin(
                &http::Method::GET,
                &url,
                &route.config.upstream_protocol,
                false,
                self.config.max_event_bytes,
            )
        });
        #[cfg(feature = "otel")]
        let upstream_request = if let Some(trace) = otel_call.as_ref().and_then(|c| c.trace()) {
            upstream_request.map(|mut upstream_request| {
                upstream_request
                    .headers_mut()
                    .insert("traceparent", trace.header());
                upstream_request
            })
        } else {
            upstream_request
        };
        let mut context = RequestContext::new(id, route.config.path.clone());
        context.client_model = public_model.clone();
        for phase in [Phase::Reading, Phase::Routing, Phase::Connecting] {
            context.state.advance(phase)?;
        }
        let mut hooks = Hooks::new(
            context,
            self.registry.filters(&route.config.filters)?,
            WebSocketSession {
                client_protocol: protocol.name().into(),
                upstream_protocol: upstream_protocol.name().into(),
                model: model.into(),
            },
        );
        let delegated = ticket
            .as_ref()
            .and_then(RequestTicket::delegation_stop)
            .unwrap_or_default();
        let client_headers = req.headers();
        let opening = async {
            timeout(
                Duration::from_secs(self.config.upstream_header_timeout_secs),
                hooks.open(),
            )
            .await
            .map_err(|_| Error::Timeout("WebSocket open hooks"))??;
            if let (Some(policy), Some(request)) = (&route.http_policy, &upstream_request) {
                policy.upstream_headers(client_headers, request.headers());
            }
            let connected = timeout(
                Duration::from_secs(
                    self.config.connect_timeout_secs + self.config.upstream_header_timeout_secs,
                ),
                async {
                    let (io, headers, slot): (Box<dyn Socket>, _, _) =
                        if let Some(peer) = &route.peer_provider {
                            let (io, permit) = peer.open_responses_stream(model).await?;
                            (Box::new(io), http::HeaderMap::new(), Some(permit))
                        } else {
                            let (io, headers) = connect_websocket(
                                upstream_request.ok_or_else(ws_error)?,
                                &self.config,
                                self.http.ca_pem(),
                            )
                            .await
                            .map_err(|_| ws_error())?;
                            (Box::new(io), headers, None)
                        };
                    let ws =
                        WebSocketStream::from_raw_socket(io, Role::Client, Some(ws_config)).await;
                    Ok::<_, Error>((ws, headers, slot))
                },
            )
            .await
            .map_err(|_| Error::Timeout("WebSocket upstream handshake"))??;
            Ok::<_, Error>(connected)
        };
        let (upstream, upstream_response, stream_slot) = tokio::select! {
            biased;
            _=delegated.cancelled()=>return Err(Error::Protocol("delegation expired or revoked".into())),
            _=federation::ResponsesStream::revoked(grant.as_ref())=>return Err(crate::access::Rejection::Forbidden.error()),
            result=opening=>result?,
        };
        #[cfg(feature = "otel")]
        if let Some(call) = &otel_call {
            call.headers(101);
            call.end(true);
            call.finish();
        }
        #[cfg(feature = "otel")]
        if let Some(o) = observation.as_ref().and_then(|o| o.otel.as_ref()) {
            o.websocket();
        }
        if let Some(ticket) = ticket.as_mut() {
            ticket.upstream_headers(&upstream_response);
        }
        let upgrade = hyper::upgrade::on(&mut req);
        let owner = req
            .extensions()
            .get::<Arc<crate::integrations::control::RequestLease>>()
            .cloned();
        let connection = req
            .extensions()
            .get::<crate::websocket::ConnectionLease>()
            .cloned();
        let stop = req
            .extensions()
            .get::<crate::websocket::Shutdown>()
            .map(|s| s.0.clone())
            .unwrap_or_else(|| self.resources.tasks.stop.clone());
        let activity = self
            .resources
            .tasks
            .enter(crate::integrations::tasks::Kind::Request);
        if let Some(o) = observation.as_mut() {
            o.report.status = 101;
            o.report.client_model = Some(public_model.as_str().into());
            o.report.metering_model = route.metering_model.clone();
            o.report.byok = route.byok;
            o.bind_billing(route.billing.as_ref());
            o.report.upstream_model = Some(model.into());
            if let Some(t) = &ticket {
                let (tenant, key) = t.identity();
                o.report.tenant_id = Some(tenant);
                o.report.credential_id = Some(key);
            }
        }
        hooks.ctx.state.advance(Phase::Headers)?;
        hooks.ctx.state.advance(Phase::Streaming)?;
        response
            .headers_mut()
            .insert("x-request-id", id.to_string().parse().expect("numeric ID"));
        if let Some(d) = deployment.as_mut() {
            d.dispatched();
        }
        let delegated = ticket
            .as_ref()
            .and_then(RequestTicket::delegation_stop)
            .unwrap_or_default();
        let mut observation = observation.take();
        let live_model = (upstream_protocol == Protocol::OpenaiLive)
            .then(|| route.effective_model.as_ref().expect("fixed model").clone());
        tokio::spawn(async move {
            let (_permit, _scopes, _budget, _activity, _owner, _connection) =
                (permit, scopes, budget, activity, owner, connection);
            let operation = async {
                let upgraded = timeout(
                    Duration::from_secs(self.config.header_timeout_secs),
                    upgrade,
                )
                .await
                .map_err(|_| Error::Timeout("downstream WebSocket Upgrade"))?
                .map_err(|_| ws_error())?;
                let downstream = WebSocketStream::from_raw_socket(
                    hyper_util::rt::TokioIo::new(upgraded),
                    Role::Server,
                    Some(ws_config),
                )
                .await;
                if let Some((meter, bridge)) = realtime.as_mut() {
                    self.relay_websocket(
                        downstream,
                        upstream,
                        meter,
                        &mut ticket,
                        &stop,
                        bridge,
                        &mut hooks,
                        &public_model,
                    )
                    .await
                } else {
                    Box::pin(live::relay(
                        downstream,
                        upstream,
                        &self.config,
                        &stop,
                        &mut hooks,
                        live::Session::new(
                            live_model.as_deref().expect("Live route"),
                            &public_model,
                            shared_live_key,
                        )
                        .for_path(url.path())?,
                    ))
                    .await
                }
            };
            let result = tokio::select! {
                biased;
                _ = delegated.cancelled() => {
                    if let Some((meter, _)) = realtime.as_mut() {
                        meter.poison();
                    }
                    Err(Error::Protocol("delegation expired or revoked".into()))
                },
                _ = federation::ResponsesStream::revoked(grant.as_ref()) => {
                    if let Some((meter, _)) = realtime.as_mut() {
                        meter.poison();
                    }
                    Err(Error::Protocol("federation WebSocket grant revoked".into()))
                },
                result = operation => result,
            };
            // The CONNECT transport is gone. Session hooks and durable
            // settlement retain their own guards, not the tunnel stream.
            drop(stream_slot);
            let meter = realtime.as_ref().map(|(meter, _)| meter);
            let complete = meter.map_or(matches!(result, Ok(true)), Meter::complete);
            if let Some(meter) = meter
                && let (Some(ticket), Some(policy)) = (&mut ticket, &meter.policy)
                && ticket.requires_metering()
                && let Err(error) =
                    ticket.websocket_usage(policy, &meter.usage, meter.completed, complete)
            {
                ticket.invalidate_usage();
                tracing::warn!(request_id=id,status=?error.status(),"WebSocket usage could not settle");
            }
            if let Some(o) = &mut observation {
                if let Some(t) = &ticket {
                    o.usage(t.usage(), t.usage_complete());
                }
                if let Some(meter) = meter
                    && complete
                    && meter.completed > 0
                {
                    o.preview(crate::billing::rating::UsageFacts::Modalities(&meter.usage));
                }
                if let Err(error) = &result {
                    o.error(error);
                }
                o.finish(if result.is_err() {
                    Phase::Failed
                } else if complete {
                    Phase::Completed
                } else {
                    Phase::Cancelled
                });
            }
            let _ = hooks.ctx.state.advance(if result.is_err() {
                Phase::Failed
            } else if complete {
                Phase::Completed
            } else {
                Phase::Cancelled
            });
            // Async close is best-effort and bounded; Drop still releases per-session VMs/state.
            let _ = timeout(Duration::from_millis(100), hooks.close()).await;
            if let Some(observer) = observer {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    observer.on_finish(&hooks.ctx)
                }));
            }
            if let Some(d) = deployment.as_mut() {
                d.finish(if result.is_ok() && complete {
                    Phase::Completed
                } else {
                    Phase::Failed
                });
            }
            if let Some(t) = ticket.as_mut()
                && let Err(error) = t.finish().await
            {
                tracing::warn!(request_id=id,status=?error.status(),"WebSocket durable completion failed");
            }
            drop(deployment);
            drop(ticket);
            tracing::info!(
                request_id = id,
                complete,
                responses = meter.map_or(0, |m| m.completed),
                "WebSocket session finalized"
            );
        });
        Ok(response)
    }
    #[allow(clippy::too_many_arguments)]
    async fn relay_websocket<D, U>(
        &self,
        mut down: WebSocketStream<D>,
        mut up: WebSocketStream<U>,
        meter: &mut Meter,
        ticket: &mut Option<RequestTicket>,
        stop: &tokio_util::sync::CancellationToken,
        bridge: &mut RealtimeBridge,
        hooks: &mut Hooks,
        public_model: &str,
    ) -> Result<bool>
    where
        D: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        U: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let write_timeout = Duration::from_secs(self.config.downstream_write_timeout_secs);
        let idle = Duration::from_secs(self.config.stream_idle_timeout_secs);
        let until = Instant::now() + Duration::from_secs(self.config.max_stream_secs);
        let mut last_progress = Instant::now();
        let mut bytes = 0u64;
        let mut messages = 0u64;
        let mut configured = true;
        if let Some(initial) = meter.initial()? {
            configured = false;
            timeout(
                write_timeout,
                up.send(Message::Text(crate::json::to_string(&initial)?.into())),
            )
            .await
            .map_err(|_| Error::Timeout("WebSocket session configuration"))?
            .map_err(|_| ws_error())?;
        }
        let result: Result<bool> = async {
            for event in bridge.initial()? {
                timeout(write_timeout,down.send(Message::Text(crate::json::to_string(&event)?.into()))).await
                    .map_err(|_|Error::Timeout("WebSocket initial greeting"))?.map_err(|_|ws_error())?;
            }
            loop {
                let (client,message) = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Ok(false),
                    _ = tokio::time::sleep_until(until) => return Err(Error::Timeout("WebSocket lifetime")),
                    _ = tokio::time::sleep_until(last_progress+idle) => return Err(Error::Timeout("WebSocket idle")),
                    m = up.next() => (false,m),
                    m = down.next(), if configured => (true,m),
                };
                let Some(message) = message else { return Ok(false); };
                let message = message.map_err(|_| ws_error())?;
                if let Message::Close(frame) = &message { return Ok(clean_close(frame)); }
                if matches!(message,Message::Ping(_) | Message::Pong(_)) {
                    // RFC6455 control frames are handled independently on each hop.
                    if client { timeout(write_timeout,down.flush()).await.map_err(|_| Error::Timeout("WebSocket control write"))?.map_err(|_| ws_error())?; }
                    else { timeout(write_timeout,up.flush()).await.map_err(|_| Error::Timeout("WebSocket control write"))?.map_err(|_| ws_error())?; }
                    continue;
                }
                last_progress=Instant::now();
                messages=messages.checked_add(1).ok_or(Error::Limit("WebSocket messages"))?;
                bytes=bytes.checked_add(message.len() as u64).ok_or(Error::Limit("WebSocket bytes"))?;
                if messages>self.config.websocket.max_session_messages || bytes>self.config.websocket.max_session_bytes {
                    return Err(Error::Limit("WebSocket session traffic"));
                }
                let text = match &message { Message::Text(t) => t.as_bytes(), Message::Binary(b) if !client => b.as_ref(),
                    _ => return Err(Error::Invalid("vendor WebSocket events must contain JSON, audio is base64 inside events".into())) };
                let mut value: Value = match crate::json::from_slice(text) {
                    Ok(value) => value,
                    Err(error) => { if !client { meter.poison(); } return Err(error); }
                };
                let mut exchange=Duplex::default();
                if client {
                    alias_model(&mut value,public_model,meter.model_name())?;
                    let filtered=tokio::select! {
                        biased;
                        _=stop.cancelled()=>return Ok(false),
                        v=tokio::time::timeout_at(until.min(last_progress+idle),hooks.message(WebSocketDirection::Client,value,self.config.max_event_bytes))=>v.map_err(|_|Error::Timeout("WebSocket client hook"))??,
                    };
                    for event in filtered {
                        let converted=bridge.client(event)?;
                        exchange.upstream.extend(converted.upstream);exchange.downstream.extend(converted.downstream);
                        plugin::validate_websocket_messages(&exchange.upstream,self.config.max_event_bytes)?;
                        plugin::validate_websocket_messages(&exchange.downstream,self.config.max_event_bytes)?;
                    }
                } else {
                    // Financial evidence is consumed before any mutable hook or conversion.
                    if let Err(error) = meter.server(&value) { meter.poison(); return Err(error); }
                    if value["type"]=="session.updated" && !configured {
                        if value.pointer("/session/audio/input/turn_detection").is_none_or(|x| !x.is_null())
                            || value.pointer("/session/audio/input/transcription").is_some_and(|x|!x.is_null()) {
                            meter.poison();
                            return Err(Error::Protocol("provider did not acknowledge funded manual-turn configuration".into()));
                        }
                        configured=true;
                    }
                    if let (Some(t),Some(p))=(ticket.as_mut(),meter.policy.as_ref()) && t.requires_metering() { t.websocket_usage(p,&meter.usage,meter.completed,false)?; }
                    if hooks.empty() && !bridge.converted() {
                        messages=messages.checked_add(1).ok_or(Error::Limit("WebSocket messages"))?;
                        bytes=bytes.checked_add(message.len() as u64).ok_or(Error::Limit("WebSocket bytes"))?;
                        if messages>self.config.websocket.max_session_messages || bytes>self.config.websocket.max_session_bytes {return Err(Error::Limit("WebSocket session traffic"));}
                        timeout(write_timeout,down.send(message)).await.map_err(|_| Error::Timeout("WebSocket downstream write"))?.map_err(|_| ws_error())?;
                        continue;
                    }
                    let filtered=tokio::select! {
                        biased;
                        _=stop.cancelled()=>return Ok(false),
                        v=tokio::time::timeout_at(until.min(last_progress+idle),hooks.message(WebSocketDirection::Upstream,value.clone(),self.config.max_event_bytes))=>v.map_err(|_|Error::Timeout("WebSocket upstream hook"))??,
                    };
                    if bridge.converted() {hooks::validate_control(&value,&filtered)?;}
                    for event in filtered {
                        let converted=bridge.server(event)?;
                        exchange.upstream.extend(converted.upstream);exchange.downstream.extend(converted.downstream);
                        plugin::validate_websocket_messages(&exchange.upstream,self.config.max_event_bytes)?;
                        plugin::validate_websocket_messages(&exchange.downstream,self.config.max_event_bytes)?;
                    }
                }
                plugin::validate_websocket_messages(&exchange.upstream,self.config.max_event_bytes)?;
                plugin::validate_websocket_messages(&exchange.downstream,self.config.max_event_bytes)?;
                for mut event in exchange.upstream {
                    // Run the provider's immutable model/financial policy AFTER client hooks and conversion.
                    meter.client(&mut event)?;
                    let encoded=crate::json::to_vec(&event)?;
                    if encoded.len()>self.config.max_event_bytes {return Err(Error::Limit("WebSocket transformed event"));}
                    messages=messages.checked_add(1).ok_or(Error::Limit("WebSocket messages"))?;
                    bytes=bytes.checked_add(encoded.len() as u64).ok_or(Error::Limit("WebSocket bytes"))?;
                    if messages>self.config.websocket.max_session_messages || bytes>self.config.websocket.max_session_bytes {return Err(Error::Limit("WebSocket session traffic"));}
                    if let Some(t)=ticket.as_mut() {t.dispatched();}
                    timeout(write_timeout,up.send(Message::Text(String::from_utf8(encoded).expect("JSON UTF8").into())))
                        .await.map_err(|_|Error::Timeout("WebSocket upstream write"))?.map_err(|_|ws_error())?;
                }
                for event in exchange.downstream {
                    let encoded=crate::json::to_string(&event)?;
                    messages=messages.checked_add(1).ok_or(Error::Limit("WebSocket messages"))?;
                    bytes=bytes.checked_add(encoded.len() as u64).ok_or(Error::Limit("WebSocket bytes"))?;
                    if messages>self.config.websocket.max_session_messages || bytes>self.config.websocket.max_session_bytes {return Err(Error::Limit("WebSocket session traffic"));}
                    timeout(write_timeout,down.send(Message::Text(encoded.into())))
                        .await.map_err(|_|Error::Timeout("WebSocket downstream write"))?.map_err(|_|ws_error())?;
                }
            }
        }.await;
        let frame = CloseFrame {
            code: if result.is_ok() {
                CloseCode::Normal
            } else {
                CloseCode::Policy
            },
            reason: if result.is_ok() {
                "session closed".into()
            } else {
                "gateway session policy or upstream failure".into()
            },
        };
        // Bound close handshakes even if one peer stops consuming data.
        let _ = timeout(write_timeout, async {
            let _ = down.close(Some(frame.clone())).await;
            let _ = up.close(Some(frame)).await;
        })
        .await;
        result
    }
}

pub(super) fn handshake<B>(
    req: &Request<B>,
    config: &Config,
    realtime: bool,
) -> Result<Response<WireBody>> {
    handshake_for(req, config, realtime.then_some("realtime"))
}

pub(super) fn handshake_for<B>(
    req: &Request<B>,
    config: &Config,
    protocol: Option<&'static str>,
) -> Result<Response<WireBody>> {
    if req.version() != http::Version::HTTP_11 {
        return Err(Error::Invalid("WebSocket requires HTTP/1.1 Upgrade".into()));
    }
    for h in [
        "connection",
        "upgrade",
        "sec-websocket-key",
        "sec-websocket-version",
        "origin",
        "authorization",
        "content-length",
    ] {
        single(req.headers(), h)?;
    }
    if req.headers().contains_key(header::TRANSFER_ENCODING)
        || single(req.headers(), "content-length")?.is_some_and(|n| n != "0")
    {
        return Err(Error::Invalid(
            "WebSocket handshake must not have a request body".into(),
        ));
    }
    if let Some(origin) = single(req.headers(), "origin")?
        && !config.websocket.allowed_origins.iter().any(|o| o == origin)
    {
        return Err(crate::access::Rejection::Forbidden.error());
    }
    if let Some(protocols) = single(req.headers(), "sec-websocket-protocol")?
        && Some(protocols) != protocol
    {
        return Err(Error::Invalid(
            "unsupported WebSocket subprotocol; credentials must use gateway authentication".into(),
        ));
    }
    let key = single(req.headers(), "sec-websocket-key")?
        .ok_or_else(|| Error::Invalid("missing WebSocket key".into()))?;
    use base64::Engine;
    if !base64::engine::general_purpose::STANDARD
        .decode(key)
        .is_ok_and(|b| b.len() == 16)
    {
        return Err(Error::Invalid("invalid WebSocket key".into()));
    }
    let mut response = create_response_with_body(req, || full(Bytes::new()))
        .map_err(|_| Error::Invalid("invalid WebSocket Upgrade handshake".into()))?;
    if let Some(protocol) =
        protocol.filter(|_| req.headers().contains_key("sec-websocket-protocol"))
    {
        response.headers_mut().insert(
            "sec-websocket-protocol",
            http::HeaderValue::from_static(protocol),
        );
    }
    Ok(response)
}

fn alias_model(value: &mut Value, public: &str, upstream: &str) -> Result<()> {
    for pointer in ["/model", "/session/model", "/setup/model"] {
        if let Some(field) = value.pointer_mut(pointer) {
            let name = field
                .as_str()
                .ok_or_else(|| Error::Invalid("WebSocket model must be a string".into()))?;
            let trimmed = name.strip_prefix("models/").unwrap_or(name);
            if trimmed != public && trimmed != upstream {
                return Err(Error::Invalid(
                    "WebSocket cannot switch the authorized model".into(),
                ));
            }
            *field = Value::String(if pointer == "/setup/model" {
                format!("models/{upstream}")
            } else {
                upstream.into()
            });
        }
    }
    Ok(())
}
