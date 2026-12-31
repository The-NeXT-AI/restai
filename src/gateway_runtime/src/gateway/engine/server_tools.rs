//! MCP runs share the native engine's auth, routing, transport, budgets, codecs and output owner.
use super::*;
use crate::{
    protocol::{Completion, Content, Delta, GenerateRequest, StopReason, Usage},
    server_tools::{Prepared, Selection, conversation},
};
use std::collections::HashSet;

pub(super) struct RunResources {
    _permit: OwnedSemaphorePermit,
    _budget: crate::server_tools::limits::ByteLease,
}

struct Attempt {
    access: Option<RequestTicket>,
    deployment: Option<crate::routing::Lease>,
    phase: Phase,
    _origin: Option<ScopePermit>,
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if self.phase == Phase::Failed {
            if let Some(t) = &mut self.access {
                t.invalidate_usage();
            }
            if let Some(d) = &mut self.deployment {
                d.invalidate_usage();
            }
        }
        if let Some(d) = &mut self.deployment {
            d.finish(self.phase);
        }
    }
}
impl PreparedGateway {
    pub(super) async fn execute_server_tools(
        self: Arc<Self>,
        index: usize,
        selection: Selection,
        request: GenerateRequest,
        slot: &mut Option<Lifecycle>,
    ) -> Result<Response<WireBody>> {
        if !request.tools.is_empty()
            || request
                .tool_choice
                .as_ref()
                .is_some_and(|v| !matches!(v.as_str(), Some("auto" | "none")))
        {
            return Err(Error::Invalid(
                "gateway MCP tools cannot mix with client tools or a forced tool choice".into(),
            ));
        }
        if request
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|c| !matches!(c, Content::Text(_)))
        {
            return Err(Error::Unsupported(
                "server_tools initial input must contain text only".into(),
            ));
        }
        if request.max_tokens.is_none_or(|n| n == 0) {
            return Err(Error::Invalid(
                "server_tools requires an explicit positive output token limit".into(),
            ));
        }
        if request.model.is_empty() || request.model.len() > 256 {
            return Err(Error::Invalid("invalid server_tools model".into()));
        }
        let tools = self.server_tools.as_ref().expect("prepared MCP").clone();
        let permit = tools.shared.run()?;
        let mut budget = tools.shared.lease();
        // Reserve all potentially retained encoded history/results/catalogues before starting I/O.
        // This is not an RSS/DOM bound; ordinary encoded model bodies have their existing separate budget.
        let reserved = selection
            .profile
            .max_history_bytes
            .checked_add(
                selection
                    .profile
                    .max_result_bytes
                    .checked_mul(selection.profile.max_tool_calls)
                    .ok_or(Error::Limit("MCP run bytes"))?,
            )
            .and_then(|n| n.checked_add(selection.profile.servers.len().checked_mul(512 * 1024)?))
            .and_then(|n| n.checked_add(self.config.max_response_bytes))
            .ok_or(Error::Limit("MCP run bytes"))?;
        budget.resize(reserved)?;
        let life = slot.as_mut().expect("MCP lifecycle");
        life.server_tool_run = true;
        #[cfg(feature = "otel")]
        if let Some(o) = life.observation.as_ref().and_then(|o| o.otel.as_ref()) {
            o.multiple();
        }
        life.server_tool_resources = Some(Box::new(RunResources {
            _permit: permit,
            _budget: budget,
        }));
        life.ctx.client_model = request.model.clone();
        life.ctx.state.advance(Phase::Routing)?;
        if let Some(access) = &mut life.access {
            access.begin_server_tool_run()?;
        }
        if let Some(o) = &mut life.observation {
            o.report.client_model = Some(request.model.as_str().into());
        }
        life.ctx.state.advance(Phase::Connecting)?;
        let stream = self.routes[index].config.stream.unwrap_or(request.stream);
        #[cfg(feature = "otel")]
        if let Some(o) = life.observation.as_ref().and_then(|o| o.otel.as_ref()) {
            o.stream(stream);
        }
        let timeout_ms = selection.profile.max_run_timeout_ms;
        let request_id = life.ctx.id.to_string();
        let include_usage = request.include_usage;
        let context =
            crate::protocol::ResponseContext::new(self.routes[index].client.name(), &request);
        if stream {
            let mut life = slot.take().expect("MCP stream lifecycle");
            // Lazy body polling owns and cancels the entire run; no detached task or unbounded channel.
            let body = frames(async_stream::try_stream! {
                let result={
                    let future=timeout(Duration::from_millis(timeout_ms),self.clone().run_server_tools(index,tools,selection,request,&mut life));
                    tokio::pin!(future);
                    let mut heartbeat=tokio::time::interval(Duration::from_secs(self.config.heartbeat_secs));
                    heartbeat.tick().await;
                    loop {tokio::select! {
                        result=&mut future=>break result.map_err(|_|Error::Timeout("MCP run")).and_then(|r|r),
                        _=heartbeat.tick()=>yield Frame::data(Bytes::from_static(b": restai MCP running\n\n").into()),
                    }}
                };
                let completion=match result {
                    Ok(c)=>c,
                    Err(error)=>{life.ctx.state.advance(Phase::Failed)?;if let Some(o)=&mut life.observation{o.error(&error);}yield Frame::data(super::stream_error(&error).into());return;}
                };
                life.ctx.state.advance(Phase::Headers)?;
                life.ctx.state.advance(Phase::Streaming)?;
                let route=&self.routes[index];
                let mut encoder=route.client.stream_encoder_at(&completion.model,include_usage,self.config.max_event_bytes,crate::integrations::epoch_seconds());
                encoder.set_response_context(context);
                let mut deltas=vec![Delta::Start{id:completion.id.clone(),model:completion.model.clone(),usage:Usage{output:0,..completion.usage}}];
                for part in completion.content {match part{Content::Text(t)=>{
                    let limit=(self.config.max_event_bytes/8).clamp(4,16*1024);
                    let mut rest=t.as_str();while !rest.is_empty(){let mut end=rest.len().min(limit);while !rest.is_char_boundary(end){end-=1;}deltas.push(Delta::Text(rest[..end].into()));rest=&rest[end..];}
                },_=>{life.ctx.state.advance(Phase::Failed)?;yield Frame::data(super::stream_error(&Error::Unsupported("MCP final streaming content".into())).into());return;}}}
                deltas.extend([Delta::Usage(completion.usage),Delta::Finish(completion.reason),Delta::End]);
                for delta in deltas {
                    let encoded=async {
                        let last = matches!(delta, Delta::End);
                        let events = encoder.encode(delta)?;
                        let max = self.config.max_event_bytes.saturating_mul(4);
                        if last {
                            plugin::finish_sse_async(&mut life.filters, &mut life.ctx, events, max).await
                        } else {
                            plugin::filter_events_async(&mut life.filters, &mut life.ctx, events, max).await
                        }
                    }.await;
                    let mut events=match encoded {
                        Ok(events)=>events,
                        Err(error)=>{life.ctx.state.advance(Phase::Failed)?;if let Some(o)=&mut life.observation{o.error(&error);}yield Frame::data(super::stream_error(&error).into());return;}
                    };
                    for output in event_batches(&mut events){yield Frame::data(output?);}
                }
                life.ctx.state.advance(Phase::Completed)?;
            });
            Ok(Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header(header::CACHE_CONTROL, "no-cache, no-transform")
                .header("x-accel-buffering", "no")
                .header("x-request-id", request_id)
                .body(body)
                .expect("MCP SSE headers"))
        } else {
            let completion = timeout(
                Duration::from_millis(timeout_ms),
                self.clone()
                    .run_server_tools(index, tools, selection, request, life),
            )
            .await
            .map_err(|_| Error::Timeout("MCP run"))??;
            life.ctx.state.advance(Phase::Headers)?;
            let mut value = self.routes[index]
                .client
                .encode_response_at(&completion, crate::integrations::epoch_seconds())?;
            context.apply(&mut value);
            for filter in &mut life.filters {
                if filter.needs_response_json() {
                    if filter.asynchronous() {
                        filter.on_response_async(&mut life.ctx, &mut value).await?;
                    } else {
                        filter.on_response(&mut life.ctx, &mut value)?;
                    }
                }
            }
            let bytes = Bytes::from(crate::json::to_vec(&value)?);
            if bytes.len() > self.config.max_response_bytes {
                return Err(Error::UpstreamLimit("MCP final response"));
            }
            life._body_budget.resize(bytes.len())?;
            life.ctx.state.advance(Phase::Streaming)?;
            Ok(Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, bytes.len())
                .header("x-request-id", life.ctx.id.to_string())
                .body(json_body(
                    bytes,
                    None,
                    slot.take().expect("MCP output owner"),
                ))
                .expect("MCP JSON headers"))
        }
    }
    async fn run_server_tools(
        self: Arc<Self>,
        index: usize,
        tools: Arc<Prepared>,
        selection: Selection,
        mut request: GenerateRequest,
        life: &mut Lifecycle,
    ) -> Result<Completion> {
        let profile = &selection.profile;
        let catalogue = if request.tool_choice.as_ref().and_then(Value::as_str) == Some("none") {
            None
        } else {
            Some(tools.discover(&selection).await?)
        };
        if let Some(catalogue) = &catalogue {
            request.tools = catalogue.definitions();
        }
        request.stream = false;
        request.include_usage = false;
        let client_model = request.model.clone();
        let requested_cap = request
            .max_tokens
            .expect("validated token limit")
            .min(profile.max_round_output_tokens);
        let mut pinned = None;
        let mut wire = None;
        let mut seen = HashSet::new();
        let mut called = 0usize;
        let mut total = crate::billing::BillingRecord {
            input_tokens: Some(0),
            output_tokens: Some(0),
            ..Default::default()
        };
        for round in 0..profile.max_inference_rounds {
            let output_so_far = total.output_tokens.unwrap_or(0);
            let remaining = profile
                .max_total_output_tokens
                .checked_sub(output_so_far)
                .filter(|n| *n > 0)
                .ok_or(Error::Limit("MCP total output tokens"))?;
            let cap = requested_cap.min(remaining);
            let mut attempt = Attempt {
                access: life.access.as_ref().map(|a| a.new_tool_attempt()),
                deployment: None,
                _origin: None,
                phase: Phase::Cancelled,
            };
            let selected = if self.routing.has_path(index) {
                let byok_blocked = std::sync::atomic::AtomicBool::new(false);
                let eligible = |target: usize| {
                    let keyed = !self.routes[target].byok || life.byok.is_some();
                    if !keyed {
                        byok_blocked.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    keyed
                        && life.access.as_ref().is_none_or(|a| {
                            let route = &self.routes[target];
                            a.allows_channel(route.authorization_model(&client_model), route.byok)
                                && a.allows_provider(
                                    route.authorization_model(&client_model),
                                    route.portal_channel.as_deref(),
                                )
                        })
                };
                let origin = |target: usize| match self.routes[target]
                    .upstream_admission
                    .acquire(self.upstream_limit)
                {
                    Ok(p) => Ok(Some(p)),
                    Err(Error::Busy) => Ok(None),
                    Err(e) => Err(e),
                };
                let byok_exhausted = |e: &Error| {
                    byok_blocked.load(std::sync::atomic::Ordering::Relaxed)
                        && matches!(
                            e,
                            Error::Policy { status, reason, .. }
                                if matches!(status.as_u16(), 503 | 403)
                                    && (*reason == "no_available_deployment"
                                        || *reason == "no_authorized_deployment")
                        )
                };
                let (selected, permit) = if let Some(route) = pinned {
                    self.routing
                        .admit_pinned(index, &client_model, route, Some(cap), eligible, origin)
                        .map_err(|e| {
                            if byok_exhausted(&e) {
                                Error::Policy {
                                    status: http::StatusCode::UNAUTHORIZED,
                                    reason: "invalid_byok_key",
                                    retry_after: None,
                                }
                            } else {
                                e
                            }
                        })?
                } else {
                    match self
                        .routing
                        .resolve(
                            index,
                            &client_model,
                            Some(cap),
                            life.routing_identity,
                            life.manual_channel.as_deref(),
                            eligible,
                            origin,
                        )
                        .await
                    {
                        Ok(ok) => ok,
                        Err(e) if byok_exhausted(&e) => {
                            return Err(Error::Policy {
                                status: http::StatusCode::UNAUTHORIZED,
                                reason: "invalid_byok_key",
                                retry_after: None,
                            });
                        }
                        Err(e) => return Err(e),
                    }
                };
                attempt._origin = Some(permit);
                if let Some(o) = &mut life.observation {
                    o.report.deployment = Some(selected.lease.id());
                }
                attempt.deployment = Some(selected.lease);
                selected.route
            } else {
                index
            };
            pinned = Some(selected);
            let route = &self.routes[selected];
            life.byok_active = route.byok;
            if let Some(o) = &mut life.observation {
                o.report.byok = life.byok_active;
            }
            if !matches!(
                route.upstream.name(),
                "openai" | "openai-responses" | "anthropic" | "gemini"
            ) {
                return Err(Error::Unsupported(
                    "no MCP continuation for upstream protocol".into(),
                ));
            }
            if let Some(o) = &mut life.observation {
                if life.byok_active {
                    o.pricing = self.byok.as_ref().and_then(|b| {
                        b.price(
                            route.upstream.name(),
                            route.effective_model.as_deref().unwrap_or(&client_model),
                            &route.urls[0],
                        )
                    });
                }
                o.report.upstream_model = route.effective_model.clone();
                o.report.metering_model = route
                    .metering_model
                    .clone()
                    .or_else(|| o.report.upstream_model.clone());
            }
            if wire.is_none() {
                request.model = route
                    .effective_model
                    .as_deref()
                    .unwrap_or(&client_model)
                    .into();
                request.max_tokens = Some(cap);
                if route.compatible_conversion(self.config.strict_protocol_conversion) {
                    Conversion::adapt_request(
                        route.upstream.name(),
                        &mut request,
                        route.urls[0].host_str() == Some("api.anthropic.com"),
                    );
                }
                wire = Some(route.upstream.encode_request(&request)?);
            }
            let wire = wire.as_mut().expect("upstream conversation");
            conversation::set_limit(wire, route.upstream.name(), cap);
            let bytes = if life.filters.iter().any(|f| f.needs_upstream_json()) {
                plugin::filter_upstream_json(&mut life.filters, &mut life.ctx, wire.clone()).await?
            } else {
                Bytes::from(crate::json::to_vec(wire)?)
            };
            if bytes.len() > self.config.max_request_bytes
                || bytes.len() > profile.max_history_bytes
            {
                return Err(Error::Limit("MCP conversation history bytes"));
            }
            let mut encoded_budget = self.resources.bodies.lease();
            encoded_budget.resize(bytes.len())?;
            let chain: crate::buffer::BufferChain = bytes.into();
            if let Some(d) = &mut attempt.deployment {
                d.reserve_tokens(&chain, route.upstream.as_ref(), &request.model, false)?;
            }
            if let Some(a) = &mut attempt.access {
                a.bind_runtime_channel(route.portal_channel.clone());
                a.bind_supplier(&route.config.upstream_url, &request.model);
                a.admit_tool_attempt(
                    &chain,
                    &request.model,
                    route.metering_model.as_deref(),
                    route.upstream.as_ref(),
                    &route.config.client_protocol,
                    life.byok_active,
                )
                .await?;
            }
            let strict = attempt
                .access
                .as_ref()
                .is_some_and(|a| a.requires_metering())
                || attempt
                    .deployment
                    .as_ref()
                    .is_some_and(|d| d.requires_metering());
            if let Some(o) = &mut life.observation {
                o.report.usage_complete = false;
            }
            let result = self
                .read_tool_attempt(route, chain, &mut attempt, life)
                .await;
            let raw_bytes = match result {
                Ok(r) => r,
                Err(e) => {
                    attempt.phase = Phase::Failed;
                    return Err(e);
                }
            };
            drop(encoded_budget);
            attempt.phase = Phase::Failed;
            let raw: Value = crate::json::from_slice(&raw_bytes)
                .map_err(|_| Error::Protocol("invalid model JSON during MCP run".into()))?;
            let mut trusted = crate::billing::BillingRecord::default();
            route.upstream.observe_usage(&mut trusted, &raw_bytes)?;
            let completion = conversation::project(route.upstream.as_ref(), &raw, strict, round)?;
            let (input, output) =
                trusted
                    .input_tokens
                    .zip(trusted.output_tokens)
                    .ok_or_else(|| {
                        Error::Protocol("MCP round requires complete trusted token usage".into())
                    })?;
            if output > cap {
                return Err(Error::Protocol(
                    "model exceeded MCP round output limit".into(),
                ));
            }
            if let Some(a) = &mut attempt.access {
                a.observe(&trusted, true)?;
            }
            if let Some(d) = &mut attempt.deployment {
                d.observe(&trusted, true)?;
            }
            #[cfg(feature = "otel")]
            if let Some(call) = life
                .observation
                .as_ref()
                .and_then(|o| o.otel.as_ref())
                .and_then(|o| o.current())
            {
                call.usage(&trusted, true);
                call.finish();
            }
            // The paid attempt is now known. Later tools/encoding/cancellation cannot invalidate this charge.
            attempt.phase = Phase::Completed;
            if let Some(a) = &mut attempt.access {
                a.finish().await?;
            }
            drop(attempt);
            total.input_tokens = Some(
                total
                    .input_tokens
                    .unwrap_or(0)
                    .checked_add(input)
                    .ok_or(Error::Limit("MCP aggregate usage"))?,
            );
            total.output_tokens = Some(
                output_so_far
                    .checked_add(output)
                    .ok_or(Error::Limit("MCP aggregate usage"))?,
            );
            for (aggregate, update) in [
                (&mut total.cached_input_tokens, trusted.cached_input_tokens),
                (
                    &mut total.cache_creation_input_tokens,
                    trusted.cache_creation_input_tokens,
                ),
            ] {
                if let Some(tokens) = update {
                    *aggregate = Some(
                        aggregate
                            .unwrap_or(0)
                            .checked_add(tokens)
                            .ok_or(Error::Limit("MCP aggregate cache usage"))?,
                    );
                }
            }
            life.ctx.billing = total.clone();
            if let Some(o) = &mut life.observation {
                o.usage(&total, true);
            }
            if life.filters.iter().any(|f| f.needs_billing()) {
                plugin::observe_billing(
                    &mut life.filters,
                    &mut life.ctx,
                    crate::billing::BillingInput {
                        protocol: route.upstream.name(),
                        source: "response",
                        data: &raw_bytes,
                        event: None,
                    },
                    self.config.max_event_bytes,
                )
                .await?;
                // Hook output is untrusted and never replaces our aggregate meter.
                life.ctx.billing = total.clone();
            }
            let count = completion
                .content
                .iter()
                .filter(|p| matches!(p, Content::ToolCall { .. }))
                .count();
            if count == 0 {
                if completion.reason == StopReason::ToolCalls {
                    return Err(Error::Protocol(
                        "model ended for tools without calls".into(),
                    ));
                }
                let mut final_completion = completion;
                final_completion.id = format!("restai_{}", life.ctx.id);
                final_completion.model = client_model;
                final_completion.usage = Usage {
                    input: total.input_tokens.unwrap_or(0),
                    output: total.output_tokens.unwrap_or(0),
                    cached_input: total.cached_input_tokens,
                    cache_write_input: total.cache_creation_input_tokens,
                    ..final_completion.usage
                };
                if let Some(o) = &mut life.observation {
                    o.chunk(0, true);
                }
                if let Some(c) = &catalogue {
                    c.close().await;
                }
                life._body_budget.resize(0)?;
                return Ok(final_completion);
            }
            if completion.reason != StopReason::ToolCalls {
                return Err(Error::Protocol("incomplete model tool batch".into()));
            }
            if round + 1 >= profile.max_inference_rounds
                || called
                    .checked_add(count)
                    .is_none_or(|n| n > profile.max_tool_calls)
                || total.output_tokens.unwrap_or(0) >= profile.max_total_output_tokens
            {
                return Err(Error::Limit("MCP round/tool/output budget"));
            }
            let catalogue = catalogue
                .as_ref()
                .ok_or_else(|| Error::Protocol("tools called despite tool_choice none".into()))?;
            catalogue.validate_batch(&completion.content, profile, &mut seen, round)?;
            called += count;
            // Fully validate the batch before any tool starts. All grants remain pinned to this run.
            let results = catalogue.execute(&completion.content, profile).await?;
            conversation::append(wire, route.upstream.name(), &raw, &results)?;
            if crate::json::to_vec(wire)?
                .len()
                .checked_add(catalogue.bytes)
                .is_none_or(|n| n > profile.max_history_bytes)
            {
                return Err(Error::Limit("MCP history/catalogue bytes"));
            }
            life._body_budget.resize(0)?;
        }
        Err(Error::Limit("MCP inference rounds"))
    }
    async fn read_tool_attempt(
        &self,
        route: &PreparedRoute,
        chain: crate::buffer::BufferChain,
        attempt: &mut Attempt,
        life: &mut Lifecycle,
    ) -> Result<Vec<u8>> {
        let _origin = if attempt._origin.is_none() {
            Some(route.upstream_admission.acquire(self.upstream_limit)?)
        } else {
            None
        };
        if let Some(a) = &mut attempt.access {
            a.dispatched();
        }
        if let Some(d) = &mut attempt.deployment {
            d.dispatched();
        }
        let response = self
            .send_inference(
                InferenceTarget {
                    client_headers: None,
                    peer_permit: None,
                    deployment: None,
                    route,
                    credential: life.byok_active.then_some(life.byok.as_ref()).flatten(),
                    http: http_policy::RequestChanges::default(),
                    header_timeout: Duration::from_secs(self.config.upstream_header_timeout_secs),
                },
                chain,
                false,
                life.observation.as_mut(),
                attempt.access.as_ref().and_then(|a| a.correlation()),
                None, // Server tools never dispatch over federation.
            )
            .await?;
        if let Some(a) = &mut attempt.access {
            a.upstream_headers(response.headers());
        }
        if let Some(o) = &mut life.observation {
            o.headers(
                response
                    .headers()
                    .get("x-request-id")
                    .or_else(|| response.headers().get("request-id")),
            );
        }
        if !response.status().is_success() {
            if let Some(d) = &mut attempt.deployment {
                d.rejected(
                    response.status(),
                    response.headers().get(header::RETRY_AFTER),
                );
            }
            return Err(self
                .upstream_error(
                    response,
                    route,
                    life.byok_active.then_some(life.byok.as_ref()).flatten(),
                )
                .await);
        }
        if response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|h| h != "identity")
            || !response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .is_some_and(|ct| {
                    ct.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("application/json")
                })
        {
            return Err(Error::Protocol(
                "MCP inference requires uncompressed JSON response".into(),
            ));
        }
        if response
            .content_length()
            .is_some_and(|n| n > self.config.max_response_bytes as u64)
        {
            return Err(Error::UpstreamLimit("MCP model response bytes"));
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        timeout(Duration::from_secs(self.config.body_timeout_secs), async {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(Error::http)?;
                let len = bytes
                    .len()
                    .checked_add(chunk.len())
                    .ok_or(Error::UpstreamLimit("MCP model response"))?;
                if len > self.config.max_response_bytes {
                    return Err(Error::UpstreamLimit("MCP model response"));
                }
                life._body_budget.resize(len)?;
                if let Some(o) = &mut life.observation {
                    o.chunk(chunk.len(), false);
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::Timeout("MCP model response"))??;
        Ok(bytes)
    }
}
