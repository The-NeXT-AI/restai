//! Bounded, one-task-per-request HTTP -> WS speech transport, shared by CLI and Embed.
//! No downstream Upgrade, detached task, connection reuse, fallback or automatic retry.
use super::*;
use crate::protocol::operations::speech_ws::{
    Backend, Event, OutputFormat, Session, SpeechRequest, finish_task,
};
use futures_util::SinkExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};
#[cfg(all(test, feature = "protocol-openai"))]
mod tests;

fn ws_error() -> Error {
    Error::Protocol("speech WebSocket upstream/transport failure".into())
}
/// Only fixed, locally defined reasons may cross the public error boundary.
/// Never return a provider body, transport error string, transcript or URL.
pub(super) fn public_error(error: &Error) -> Option<&'static str> {
    let Error::Protocol(reason) = error else {
        return None;
    };
    Some(match reason.as_str() {
        "speech WebSocket upstream/transport failure" => "speech_upstream_transport_failure",
        "speech upstream task failed" => "speech_upstream_task_failed",
        "speech task lacks final supplier usage" => "speech_missing_final_usage",
        "speech upstream closed before task-finished" => "speech_upstream_closed_before_finish",
        "speech upstream task ID mismatch" => "speech_upstream_task_id_mismatch",
        "invalid or ambiguous speech upstream JSON"
        | "invalid speech upstream field"
        | "speech upstream field must be scalar"
        | "unknown or out-of-order speech upstream event"
        | "unexpected speech binary frame"
        | "speech input finished out of order"
        | "ASR subtitles need complete sentence timestamps"
        | "ASR sentence begin_time"
        | "ASR sentence_id"
        | "ASR sentence text"
        | "ASR sentence_end"
        | "ASR final sentence changed"
        | "ASR task ended with unfinished hypothesis"
        | "unsupported TTS result event"
        | "invalid or incomplete compressed TTS audio"
        | "TTS output is empty or incomplete PCM16"
        | "speech task has no trusted terminal event" => "speech_upstream_event_invalid",
        "invalid speech usage object"
        | "speech usage must be object/null"
        | "unknown speech billing unit"
        | "invalid speech token metadata"
        | "inconsistent/regressed speech token metadata"
        | "unexpected speech usage unit"
        | "speech usage at unsupported event boundary"
        | "speech usage must be a nonnegative integer"
        | "speech usage regressed"
        | "speech usage below coverage"
        | "supplier exceeded speech unit exposure" => "speech_upstream_usage_invalid",
        _ => return None,
    })
}
fn diagnostic<T>(
    result: Result<T>,
    stage: &'static str,
    request_id: u64,
    usage: Option<&crate::billing::speech::Usage>,
) -> Result<T> {
    result.inspect_err(|error| {
        // The exact local reason is useful for schema mismatches, but only
        // after the full-string allowlist check above. Never log unknown text.
        let detail = match error {
            Error::Protocol(reason) if public_error(error).is_some() => reason.as_str(),
            _ => "unclassified",
        };
        tracing::warn!(
            request_id,
            stage,
            failure = public_error(error).unwrap_or("speech_gateway_failure"),
            detail,
            status = error.status().as_u16(),
            coverage_floor = ?usage.map(|u| u.coverage_floor),
            observed_units = ?usage.and_then(|u| u.observed_units),
            final_units = ?usage.and_then(|u| u.final_units),
            observed_after_input = ?usage.map(|u| u.observed_after_input),
            usage_complete = ?usage.map(|u| u.complete),
            "speech bridge failed"
        );
    })
}
struct Traffic {
    messages: AtomicU64,
    bytes: AtomicU64,
    max_messages: u64,
    max_bytes: u64,
}
impl Traffic {
    fn add(&self, bytes: usize) -> Result<()> {
        self.messages
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(1).filter(|n| *n <= self.max_messages)
            })
            .map_err(|_| Error::UpstreamLimit("speech session messages"))?;
        self.bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(bytes as u64).filter(|n| *n <= self.max_bytes)
            })
            .map_err(|_| Error::UpstreamLimit("speech session bytes"))?;
        Ok(())
    }
}
fn command(v: &Value, max: usize) -> Result<Message> {
    let text = crate::json::to_string(v)?;
    if text.len() > max {
        return Err(Error::Limit("speech command bytes"));
    }
    Ok(Message::Text(text.into()))
}
fn task_id() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| ws_error())?;
    b[6] = (b[6] & 15) | 64;
    b[8] = (b[8] & 63) | 128;
    let h: String = b.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}
impl PreparedGateway {
    pub(super) async fn execute_speech_bridge(
        self: Arc<Self>,
        index: usize,
        head: operations::RequestHead,
        lease: BufferLease,
        mut request_budget: BodyLease,
        slot: &mut Option<Lifecycle>,
    ) -> Result<Response<WireBody>> {
        let route = &self.routes[index];
        let c = &self.config;
        if head.query.is_some() || !head.idempotency.is_empty() {
            return Err(Error::Unsupported(
                "speech bridge query parameters and idempotency keys are not supported".into(),
            ));
        }
        let backend = route
            .upstream
            .operation()
            .and_then(|s| s.speech_websocket())
            .expect("validated speech backend");
        let source = route.client.operation().expect("validated speech client");
        let model = route
            .effective_model
            .as_deref()
            .expect("fixed speech model");
        let life = slot.as_mut().expect("speech lifecycle");
        let id = life.ctx.id;
        let owner = lease.freeze();
        // Account parsing/serialization copies before allocating them. Input and frame
        // budgets are independent of the output retained in the HTTP response.
        request_budget.resize(
            owner
                .bytes()
                .len()
                .checked_mul(
                    if source.format == crate::protocol::operations::Format::Gemini {
                        8
                    } else {
                        3
                    },
                )
                .ok_or(Error::Limit("speech request exposure"))?,
        )?;
        let frame_exposure = c
            .max_event_bytes
            .checked_mul(6)
            .ok_or(Error::Limit("speech frame exposure"))?;
        life._body_budget.resize(frame_exposure)?;
        let content_type = head
            .content_type
            .as_ref()
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        let strict = c.strict_protocol_conversion;
        let mut input = if owner.bytes().len() >= c.json_offload_threshold_bytes {
            let job = self
                .resources
                .json_jobs
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| Error::Busy)?;
            let activity = self
                .resources
                .tasks
                .enter(crate::integrations::tasks::Kind::Json);
            let bytes = owner.bytes().clone();
            let content_type = content_type.to_owned();
            let limits = c.speech_bridge.clone();
            let (input, returned_budget) = tokio::task::spawn_blocking(move || {
                let _job = job;
                let _activity = activity;
                let input = SpeechRequest::parse_client_with_policy(
                    source,
                    backend,
                    bytes,
                    &content_type,
                    limits.max_audio_seconds,
                    limits.max_text_bytes,
                    strict,
                )?;
                Ok::<_, Error>((input, request_budget))
            })
            .await
            .map_err(|_| Error::Protocol("speech input conversion job failed".into()))??;
            request_budget = returned_budget;
            input
        } else {
            SpeechRequest::parse_client_with_policy(
                source,
                backend,
                owner.bytes().clone(),
                content_type,
                c.speech_bridge.max_audio_seconds,
                c.speech_bridge.max_text_bytes,
                strict,
            )?
        };
        if backend == Backend::Cosyvoice {
            if let Some(mapping) = c
                .operation_defaults
                .get(&route.config.path)
                .map(|defaults| &defaults.voices)
                .filter(|m| !m.is_empty())
            {
                input.voice = mapping.get(&input.voice).cloned().ok_or_else(|| {
                    Error::Invalid("voice has no configured target mapping".into())
                })?;
            } else if source.name == "openai-speech"
                && crate::protocol::operations::speech_ws::openai_voice(&input.voice)
            {
                return Err(Error::Unsupported(
                    "configure an explicit CosyVoice voice mapping".into(),
                ));
            }
        }
        let task = task_id()?;
        // Validate every command before opening a billable task.
        let run = command(&input.run_task(&task, model), c.max_event_bytes)?;
        let text = (backend == Backend::Cosyvoice)
            .then(|| command(&input.continue_task(&task), c.max_event_bytes))
            .transpose()?;
        let finish = command(&finish_task(&task), c.max_event_bytes)?;
        if c.max_event_bytes < 2 {
            return Err(Error::Limit("speech frame needs at least one PCM16 sample"));
        }
        if life.deployment.is_none() {
            life._scopes
                .push(route.upstream_admission.acquire(self.upstream_limit)?);
        }
        if life.ctx.client_model.is_empty() {
            life.ctx.client_model = model.into();
        }
        life.ctx.state.advance(Phase::Routing)?;
        let pricing = c.speech_model(&route.config.path);
        let coverage_floor = match backend {
            Backend::Paraformer => {
                // Supplier duration is reported in whole seconds. Only the
                // complete input seconds form a lower-bound cross-check;
                // ceil below remains the conservative admission/exposure cap.
                // Neither bound substitutes for reported settlement usage.
                (input.audio.len() as u64 / 2 / u64::from(input.sample_rate)).max(1)
            }
            Backend::Cosyvoice => 1,
        };
        if let Some(maximum) = pricing.map(|(_, p)| p.pricing.max_units).or_else(|| {
            life.access
                .as_ref()
                .and_then(|t| t.speech_unit_bound(route.authorization_model(model)))
        }) {
            let requested = match backend {
                Backend::Paraformer => {
                    (input.audio.len() as u64 / 2).div_ceil(u64::from(input.sample_rate))
                }
                Backend::Cosyvoice => input.text.len() as u64, // conservative admission bound, NEVER settlement evidence
            };
            if requested > maximum {
                return Err(Error::Limit("speech request exceeds funded unit bound"));
            }
        }
        if let Some(access) = &mut life.access {
            access
                .admit_speech(
                    model,
                    route.metering_model.as_deref(),
                    route.upstream.name(),
                    route.byok,
                    pricing,
                    &task,
                    coverage_floor,
                )
                .await?;
        }
        if let Some(o) = &mut life.observation {
            o.report.client_model = Some(model.into());
            o.report.upstream_model = Some(model.into());
            o.report.metering_model = Some(model.into());
        }
        let mut request = route.urls[0]
            .as_str()
            .into_client_request()
            .map_err(|_| ws_error())?;
        for (key, value) in route
            .request_headers(route.byok.then_some(life.byok.as_ref()).flatten())?
            .iter()
        {
            request.headers_mut().insert(key.clone(), value.clone());
        }
        #[cfg(feature = "otel")]
        let otel_call = life
            .observation
            .as_ref()
            .and_then(|o| o.otel.as_ref())
            .map(|o| {
                o.begin(
                    &http::Method::GET,
                    &route.urls[0],
                    &route.config.upstream_protocol,
                    false,
                    c.max_event_bytes,
                )
            });
        #[cfg(feature = "otel")]
        if let Some(trace) = otel_call.as_ref().and_then(|c| c.trace()) {
            request.headers_mut().insert("traceparent", trace.header());
        }
        if let Some(id) = life.access.as_ref().and_then(RequestTicket::correlation) {
            request
                .headers_mut()
                .insert("x-client-request-id", id.parse().map_err(|_| ws_error())?);
        }
        let ws_config = WebSocketConfig::default()
            .read_buffer_size(4096)
            .write_buffer_size(4096)
            .max_write_buffer_size(c.max_event_bytes.saturating_add(8192))
            .max_message_size(Some(c.max_event_bytes))
            .max_frame_size(Some(c.max_event_bytes));
        let traffic = Traffic {
            messages: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            max_messages: c.speech_bridge.max_messages,
            max_bytes: c.speech_bridge.max_session_bytes,
        };
        let write_timeout = Duration::from_secs(c.body_timeout_secs);
        let idle_timeout = Duration::from_secs(c.stream_idle_timeout_secs);
        let start_timeout = Duration::from_secs(c.upstream_header_timeout_secs);
        let output_limit = if backend == Backend::Cosyvoice
            && !matches!(input.output, OutputFormat::Mp3 | OutputFormat::Opus)
        {
            c.max_response_bytes
                .saturating_sub(if input.output == OutputFormat::Wav {
                    44
                } else {
                    0
                })
                .min(
                    (u64::from(input.sample_rate) * 2 * c.speech_bridge.max_audio_seconds)
                        .try_into()
                        .unwrap_or(usize::MAX),
                )
        } else {
            c.max_response_bytes
        };
        let mut session = Session::for_request(
            &input,
            task,
            output_limit,
            c.speech_bridge.max_audio_seconds,
        );
        let funded = pricing.is_some() || life.access.as_ref().is_some_and(|t| t.metered());
        if funded {
            session.require_billing_coverage(coverage_floor);
        }
        let finished_input = AtomicBool::new(false);
        life.ctx.state.advance(Phase::Connecting)?;
        let exchange = async {
            let (mut ws, upstream_response) = timeout(
                Duration::from_secs(c.connect_timeout_secs + c.upstream_header_timeout_secs),
                connect_async_with_config(request, Some(ws_config), true),
            )
            .await
            .map_err(|_| Error::Timeout("speech upstream handshake"))?
            .map_err(|error| {
                let upstream_status = match &error {
                    tokio_tungstenite::tungstenite::Error::Http(response) => {
                        Some(response.status().as_u16())
                    }
                    _ => None,
                };
                tracing::warn!(
                    request_id = id,
                    stage = "handshake",
                    failure = "speech_upstream_transport_failure",
                    ?upstream_status,
                    "speech bridge failed"
                );
                ws_error()
            })?;
            if let Some(ticket) = &mut life.access {
                ticket.upstream_headers(upstream_response.headers());
            }
            #[cfg(feature = "otel")]
            if let Some(call) = &otel_call {
                call.headers(101);
                call.end(true);
                call.finish();
            }
            #[cfg(feature = "otel")]
            let otel_task = life
                .observation
                .as_ref()
                .and_then(|o| o.otel.as_ref())
                .and_then(|o| o.speech_task());
            let started = async {
                life.ctx.state.advance(Phase::Headers)?;
                traffic.add(run.len())?;
                if let Some(access) = &mut life.access {
                    access.dispatched();
                }
                timeout(write_timeout, ws.send(run))
                    .await
                    .map_err(|_| Error::Timeout("speech run-task write"))?
                    .map_err(|_| ws_error())
            }
            .await;
            if let Err(error) = started {
                #[cfg(feature = "otel")]
                if let Some(task) = otel_task {
                    task.finish(false);
                }
                return Err(error);
            }
            let (mut sink, mut stream) = ws.split();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let mut ready_tx = Some(ready_tx);
            let send = async {
                timeout(start_timeout, ready_rx)
                    .await
                    .map_err(|_| Error::Timeout("speech task-started"))?
                    .map_err(|_| ws_error())?;
                if let Some(text) = text {
                    traffic.add(text.len())?;
                    timeout(write_timeout, sink.send(text))
                        .await
                        .map_err(|_| Error::Timeout("speech text write"))?
                        .map_err(|_| ws_error())?;
                } else {
                    // 100ms PCM chunks, paced by sample count; receive concurrently so
                    // partial results/heartbeats cannot deadlock a long upload.
                    let chunk = ((input.sample_rate as usize / 10) * 2).min(c.max_event_bytes & !1);
                    let started = Instant::now();
                    for (index, bytes) in input.audio.chunks(chunk).enumerate() {
                        let samples = index as u64 * (chunk as u64 / 2);
                        tokio::time::sleep_until(
                            started
                                + Duration::from_secs_f64(
                                    samples as f64 / f64::from(input.sample_rate),
                                ),
                        )
                        .await;
                        traffic.add(bytes.len())?;
                        timeout(
                            write_timeout,
                            sink.send(Message::Binary(Bytes::copy_from_slice(bytes))),
                        )
                        .await
                        .map_err(|_| Error::Timeout("speech audio write"))?
                        .map_err(|_| ws_error())?;
                    }
                    // Do not finish the last audio slice faster than real time.
                    tokio::time::sleep_until(
                        started
                            + Duration::from_secs_f64(
                                input.audio.len() as f64 / (f64::from(input.sample_rate) * 2.0),
                            ),
                    )
                    .await;
                }
                traffic.add(finish.len())?;
                finished_input.store(true, Ordering::Release);
                timeout(write_timeout, sink.send(finish))
                    .await
                    .map_err(|_| Error::Timeout("speech finish-task write"))?
                    .map_err(|_| ws_error())?;
                Ok::<_, Error>(())
            };
            let receive = async {
                let start_deadline = Instant::now() + start_timeout;
                let mut started = false;
                loop {
                    let deadline = if started {
                        Instant::now() + idle_timeout
                    } else {
                        start_deadline
                    };
                    let message = diagnostic(
                        tokio::time::timeout_at(deadline, stream.next())
                            .await
                            .map_err(|_| Error::Timeout("speech upstream event"))
                            .and_then(|message| message.ok_or_else(ws_error))
                            .and_then(|message| message.map_err(|_| ws_error())),
                        "upstream_receive",
                        id,
                        Some(session.billing_usage()),
                    )?;
                    traffic.add(message.len())?;
                    let exposure = session
                        .retained_bytes()
                        .checked_add(message.len())
                        .and_then(|n| n.checked_add(256))
                        .and_then(|n| n.checked_mul(8))
                        .and_then(|n| n.checked_add(frame_exposure))
                        .ok_or(Error::Limit("speech response exposure"))?;
                    life._body_budget.resize(exposure)?;
                    if finished_input.load(Ordering::Acquire) {
                        session.input_finished()?;
                    }
                    match message {
                        Message::Text(text) => {
                            let event = diagnostic(
                                session.server_json(text.as_bytes()),
                                "upstream_event",
                                id,
                                Some(session.billing_usage()),
                            )?;
                            if funded {
                                if event == Event::Finished
                                    && !pricing.map_or_else(
                                        || {
                                            if life
                                                .access
                                                .as_ref()
                                                .is_some_and(RequestTicket::portal_speech_tokens)
                                            {
                                                session.billing_usage().terminal_tokens.is_some()
                                            } else {
                                                session.billing_usage().complete
                                            }
                                        },
                                        |(_, p)| p.has_terminal(session.billing_usage()),
                                    )
                                {
                                    return diagnostic(
                                        Err(Error::Protocol(
                                            "speech task lacks final supplier usage".into(),
                                        )),
                                        "final_usage",
                                        id,
                                        Some(session.billing_usage()),
                                    );
                                }
                                if let Some(access) = &mut life.access {
                                    diagnostic(
                                        access.speech_usage(session.billing_usage()),
                                        "funded_usage",
                                        id,
                                        Some(session.billing_usage()),
                                    )?;
                                }
                            }
                            match event {
                                Event::Started => {
                                    started = true;
                                    ready_tx
                                        .take()
                                        .ok_or_else(ws_error)?
                                        .send(())
                                        .map_err(|_| ws_error())?;
                                }
                                Event::Finished => {
                                    life.upstream_complete = true;
                                    return Ok::<_, Error>(());
                                }
                                Event::Progress => {}
                            }
                        }
                        Message::Binary(bytes) => diagnostic(
                            session.binary(&bytes),
                            "upstream_audio",
                            id,
                            Some(session.billing_usage()),
                        )?,
                        Message::Ping(_) | Message::Pong(_) => {} // tungstenite handles control replies
                        Message::Close(_) => {
                            return diagnostic(
                                Err(Error::Protocol(
                                    "speech upstream closed before task-finished".into(),
                                )),
                                "upstream_close",
                                id,
                                Some(session.billing_usage()),
                            );
                        }
                        _ => return Err(ws_error()),
                    }
                }
            };
            let result = tokio::try_join!(send, receive);
            // Best effort, bounded close on both success and protocol failure. Dropping
            // the enclosing future also drops the socket; no hidden drain/retry task.
            let _ = timeout(Duration::from_millis(100), sink.close()).await;
            #[cfg(feature = "otel")]
            if let Some(task) = otel_task {
                task.finish(result.is_ok());
            }
            result?;
            Ok::<_, Error>(session)
        };
        let session = tokio::select! {
            biased;
            _ = self.resources.tasks.stop.cancelled() => return Err(Error::Busy),
            result = timeout(Duration::from_secs(c.max_stream_secs), exchange) => result.map_err(|_| Error::Timeout("speech task duration"))??,
        };
        if let Some(o) = &mut life.observation {
            o.report.byok = route.byok;
            o.bind_billing(route.billing.as_ref());
            o.preview_speech(route.upstream.name(), session.billing_usage());
        }
        let (content_type, bytes) = if session.retained_bytes() >= c.json_offload_threshold_bytes {
            let job = self
                .resources
                .json_jobs
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| Error::Busy)?;
            let activity = self
                .resources
                .tasks
                .enter(crate::integrations::tasks::Kind::Json);
            let budget = std::mem::replace(&mut life._body_budget, self.resources.bodies.lease());
            let output = input.output;
            let rate = input.sample_rate;
            let (result, budget) = tokio::task::spawn_blocking(move || {
                let _job = job;
                let _activity = activity;
                (session.response(output, rate), budget)
            })
            .await
            .map_err(|_| Error::Protocol("speech response encoding job failed".into()))?;
            life._body_budget = budget;
            result?
        } else {
            session.response(input.output, input.sample_rate)?
        };
        if bytes.len() > c.max_response_bytes {
            return Err(Error::UpstreamLimit("speech HTTP response"));
        }
        drop(input);
        drop(owner);
        drop(request_budget);
        life.upstream_complete = true;
        life.ctx.state.advance(Phase::Streaming)?;
        if let Some(o) = &mut life.observation {
            o.report.status = 200;
            o.chunk(bytes.len(), false);
        }
        life._body_budget.resize(bytes.len())?;
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, bytes.len())
            .header(header::CACHE_CONTROL, "private, no-store")
            .header("x-request-id", id.to_string())
            .body(json_body(
                Bytes::from(bytes),
                None,
                slot.take().expect("speech response lifecycle"),
            ))
            .expect("speech response"))
    }
}
