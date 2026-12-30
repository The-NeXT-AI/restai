//! Endpoint operations share admission, auth, pools, budgets and body ownership.
use super::*;
use crate::protocol::operations::{self as api, Format, Operation};
pub(super) struct RequestHead {
    pub(super) method: http::Method,
    pub(super) content_type: Option<http::HeaderValue>,
    pub(super) path: String,
    pub(super) query: Option<String>,
    pub(super) idempotency: Vec<http::HeaderValue>,
    provider_opt_ins: http::HeaderMap,
}
impl RequestHead {
    pub(super) fn new<B>(req: &Request<B>, spec: api::Spec) -> Result<Self> {
        #[cfg(feature = "protocol-typesafe")]
        let provider_opt_ins = if spec.format == Format::Typesafe {
            api::typesafe::opt_in_headers(req.headers())?
        } else {
            http::HeaderMap::new()
        };
        #[cfg(not(feature = "protocol-typesafe"))]
        let provider_opt_ins = {
            let _ = spec;
            http::HeaderMap::new()
        };
        Ok(Self {
            method: req.method().clone(),
            content_type: req.headers().get(header::CONTENT_TYPE).cloned(),
            path: req.uri().path().into(),
            query: req.uri().query().map(str::to_owned),
            idempotency: req
                .headers()
                .get_all("idempotency-key")
                .iter()
                .cloned()
                .collect(),
            provider_opt_ins,
        })
    }
}
impl PreparedGateway {
    pub(super) async fn execute_operation(
        self: Arc<Self>,
        index: usize,
        head: RequestHead,
        lease: BufferLease,
        mut budget: BodyLease,
        slot: &mut Option<Lifecycle>,
    ) -> Result<Response<WireBody>> {
        let route = &self.routes[index];
        let c = &self.config;
        let life = slot.as_mut().expect("operation lifecycle");
        let id = life.ctx.id;
        // Operations run on the entry route's direct channel; a caller key is
        // only consumed when that channel opted into BYOK.
        life.byok_active = route.byok;
        let source = route.client.operation().expect("operation client");
        if (c.access.is_some() || c.portal.is_some())
            && c.video_model(&route.config.path).is_none()
            && head.method == http::Method::GET
            && matches!(
                source.operation,
                Operation::VideoCreate | Operation::VideoList
            )
        {
            return Err(Error::Unsupported(
                "tenant resource listing requires an ownership repository".into(),
            ));
        }
        let target = route
            .upstream
            .operation()
            .expect("validated operation target");
        if source.operation != Operation::AudioUpload && life.deployment.is_none() {
            life._scopes
                .push(route.upstream_admission.acquire(self.upstream_limit)?);
        }
        if route.s3_video {
            self.media_admit(life)?;
        }
        let model = route
            .effective_model
            .as_deref()
            .expect("validated operation model");
        let content_type = head
            .content_type
            .as_ref()
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        let multipart = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("multipart/form-data");
        if source.operation == Operation::RealtimeCall && !multipart {
            return Err(Error::Invalid(
                "Realtime calls require multipart/form-data".into(),
            ));
        }
        let owner = lease.freeze();
        let operation_stream = source.format != Format::Cloudflare
            && !multipart
            && !owner.bytes().is_empty()
            && crate::json::with_slice(owner.bytes(), |v| {
                Ok(v.at("stream").to_owned() == Value::Bool(true))
            })?;
        let characters = if matches!(route.upstream.name(), "openai-speech" | "gemini-speech") {
            let input: Value = crate::json::from_slice(owner.bytes())?;
            input
                .get("input")
                .and_then(|v| v.as_str())
                .map(|s| s.chars().count() as u64)
                .or_else(|| {
                    input
                        .get("contents")
                        .and_then(|v| v.as_array())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|v| v["parts"].as_array())
                                .flatten()
                                .filter_map(|p| p["text"].as_str())
                                .map(|s| s.chars().count() as u64)
                                .sum()
                        })
                })
        } else {
            None
        };
        if (c.access.is_some() || c.portal.is_some()) && !multipart && !owner.bytes().is_empty() {
            crate::json::with_slice(
                owner.bytes(),
                crate::protocol::media::reject_shared_references,
            )?;
        }
        if source.operation == Operation::AudioUpload {
            let store = self.media_admit(life)?;
            let input: Value = crate::json::from_slice(owner.bytes())?;
            let tenant = life.access.as_ref().map(|a| a.identity().0);
            life.ctx.client_model = model.into();
            life.ctx.state.advance(Phase::Routing)?;
            if let Some(access) = &mut life.access {
                access
                    .admit_with_adapter(
                        &crate::buffer::BufferChain::default(),
                        model,
                        None,
                        route.upstream.as_ref(),
                        &route.config.client_protocol,
                        false,
                        route.byok,
                    )
                    .await?;
            }
            let output = Bytes::from(crate::json::to_vec(&store.issue_audio(input, tenant)?)?);
            life.ctx.state.advance(Phase::Connecting)?;
            life.ctx.state.advance(Phase::Headers)?;
            life.ctx.state.advance(Phase::Streaming)?;
            if output.len() > c.max_response_bytes {
                return Err(Error::Limit("S3 upload ticket response bytes"));
            }
            life._body_budget.resize(output.len())?;
            drop(owner);
            drop(budget);
            return Ok(Response::builder()
                .status(StatusCode::CREATED)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "private, no-store")
                .header(header::CONTENT_LENGTH, output.len())
                .header("x-request-id", id.to_string())
                .body(json_body(
                    output,
                    None,
                    slot.take().expect("upload lifecycle"),
                ))
                .expect("upload response"));
        }
        let mut audio = if route.s3_audio {
            let store = self.media_admit(life)?;
            Some((
                media::Audio::prepare(
                    &store,
                    owner.bytes(),
                    model,
                    life.access.as_ref().map(|a| a.identity().0),
                )?,
                store,
            ))
        } else {
            None
        };
        let mut request_json = None;
        // Keep a separate byte reservation only for explicit document echo.
        let mut document_budget = self.resources.bodies.lease();
        let (chain, mut upstream_content_type) = if let Some((audio, _)) = &audio {
            (audio.admission(), None)
        } else if head.method != http::Method::POST {
            if !owner.bytes().is_empty() {
                return Err(Error::Invalid(
                    "resource operation body must be empty".into(),
                ));
            }
            (crate::buffer::BufferChain::default(), None)
        } else if matches!(
            source.operation,
            Operation::WebSearch | Operation::WebFetch | Operation::ImageTask
        ) {
            let max = if source.operation == Operation::ImageTask {
                if !route.byok || life.byok.is_none() {
                    return Err(Error::Unsupported("image tasks require BYOK".into()));
                }
                4 * 1024 * 1024
            } else {
                256 * 1024
            };
            if multipart || owner.bytes().len() > max {
                return Err(Error::Invalid("expected bounded JSON tool request".into()));
            }
            let input = crate::json::with_slice(owner.bytes(), |v| {
                crate::json::validate_unique(v)?;
                Ok(v.to_owned())
            })?;
            let output = api::convert_json_request(source, target, &input, model)?;
            (
                Bytes::from(crate::json::to_vec(&output)?).into(),
                Some(http::HeaderValue::from_static("application/json")),
            )
        } else if source.format == Format::Cloudflare {
            #[cfg(feature = "protocol-cloudflare")]
            {
                (
                    api::clairic::rewrite_json(
                        owner.bytes().clone(),
                        model,
                        route.model_json.as_ref().expect("operation model JSON"),
                        c.max_request_bytes,
                    )?,
                    Some(http::HeaderValue::from_static("application/json")),
                )
            }
            #[cfg(not(feature = "protocol-cloudflare"))]
            return Err(Error::Config("protocol cloudflare is not compiled".into()));
        } else if source.format == Format::Typesafe {
            #[cfg(feature = "protocol-typesafe")]
            {
                let model_json = route.model_json.as_ref().expect("operation model JSON");
                if multipart {
                    let boundary = api::multipart::boundary(content_type)?;
                    if c.access.is_some() || c.portal.is_some() {
                        for part in api::multipart::parse(owner.bytes(), boundary)? {
                            if part.name == "request" {
                                crate::json::with_slice(
                                    &owner.bytes()[part.data],
                                    crate::protocol::media::reject_shared_references,
                                )?;
                            }
                        }
                    }
                    (
                        api::typesafe::rewrite_multipart(
                            owner.bytes().clone(),
                            boundary,
                            model,
                            model_json,
                            c.max_request_bytes,
                        )?,
                        head.content_type.clone(),
                    )
                } else {
                    (
                        api::typesafe::rewrite_json(
                            owner.bytes().clone(),
                            model,
                            model_json,
                            c.max_request_bytes,
                        )?,
                        Some(http::HeaderValue::from_static("application/json")),
                    )
                }
            }
            #[cfg(not(feature = "protocol-typesafe"))]
            return Err(Error::Config("protocol typesafe is not compiled".into()));
        } else if multipart
            && !(source.operation == Operation::ImageEdit && target.format == Format::Gemini)
        {
            if source.format != target.format || !source.upload() {
                return Err(Error::Unsupported(
                    "multipart cross-provider conversion is not defined for this operation".into(),
                ));
            }
            let boundary = api::multipart::boundary(content_type)?;
            if c.access.is_some() || c.portal.is_some() {
                for part in api::multipart::parse(owner.bytes(), boundary)? {
                    if [
                        "file_id",
                        "file_ids",
                        "previous_response_id",
                        "previous_request_id",
                        "encrypted_edit_state",
                        "conversation",
                        "input_reference",
                    ]
                    .contains(&part.name)
                        && !(part.name == "input_reference"
                            && part.filename.is_some()
                            && c.video_model(&route.config.path).is_some())
                    {
                        return Err(Error::Unsupported(
                            "tenant multipart resource reference needs host authorization".into(),
                        ));
                    }
                }
            }
            (
                if target.operation == Operation::RealtimeCall {
                    api::multipart::realtime_call(owner.bytes().clone(), boundary, model)?
                } else if target.model_in_body() {
                    api::multipart::rewrite_model(owner.bytes().clone(), boundary, model)?
                } else {
                    api::multipart::parse(owner.bytes(), boundary)?;
                    owner.bytes().clone().into()
                },
                head.content_type.clone(),
            )
        } else if source.format == target.format {
            if owner.bytes().is_empty() {
                (
                    crate::buffer::BufferChain::default(),
                    Some(http::HeaderValue::from_static("application/json")),
                )
            } else {
                let chain = if target.model_in_body() {
                    crate::json::raw::rewrite_optional_model(
                        owner.bytes().clone(),
                        model,
                        route.model_json.as_ref().expect("operation model JSON"),
                        c.max_request_bytes,
                    )?
                } else {
                    if route.metering_model.is_some() {
                        let mut input: Value = crate::json::from_slice(owner.bytes())?;
                        input
                            .as_object_mut()
                            .ok_or_else(|| Error::Invalid("operation input must be object".into()))?
                            .remove("model");
                        Bytes::from(crate::json::to_vec(&input)?).into()
                    } else {
                        crate::json::raw::scan(owner.bytes(), Some(model))?;
                        owner.bytes().clone().into()
                    }
                };
                (
                    chain,
                    Some(http::HeaderValue::from_static("application/json")),
                )
            }
        } else {
            let strict = c.strict_protocol_conversion;
            let defaults = c.operation_defaults.get(&route.config.path);
            let edit_boundary = multipart
                .then(|| api::multipart::boundary(content_type).map(str::to_owned))
                .transpose()?;
            let encode =
                move |bytes: &[u8],
                      model: &str,
                      defaults: Option<&crate::config::OperationDefaults>| {
                    if let Some(boundary) = &edit_boundary {
                        let mut input =
                            api::multipart::inline_edit_with_policy(bytes, boundary, strict)?;
                        if !strict {
                            api::adapt_options(source, target, &mut input, model);
                        }
                        let output = api::convert_json_request(source, target, &input, model)?;
                        let preferences = json!({"output_format":input["output_format"]});
                        Ok((Bytes::from(crate::json::to_vec(&output)?), preferences))
                    } else {
                        encode_request(source, target, bytes, model, defaults, strict)
                    }
                };
            let (encoded, input) = if owner.bytes().len() >= c.json_offload_threshold_bytes {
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
                let input_bytes = owner.bytes().clone();
                let model = model.to_owned();
                let defaults = defaults.cloned();
                let (encoded, input, returned_budget) = tokio::task::spawn_blocking(move || {
                    let _job = job;
                    let _activity = activity;
                    let result = encode(&input_bytes, &model, defaults.as_ref())?;
                    Ok::<_, Error>((result.0, result.1, budget))
                })
                .await
                .map_err(|_| Error::Protocol("operation request conversion job failed".into()))??;
                budget = returned_budget;
                (encoded, input)
            } else {
                encode(owner.bytes(), model, defaults)?
            };
            if input.get("documents").is_some() {
                document_budget.resize(owner.bytes().len())?;
            }
            request_json = Some(input);
            (
                encoded.into(),
                Some(http::HeaderValue::from_static("application/json")),
            )
        };
        let mut output_len = chain.byte_len() as u64;
        if output_len > c.max_request_bytes as u64 {
            return Err(Error::Limit("operation request bytes"));
        }
        budget.resize(output_len as usize)?;
        if life.ctx.client_model.is_empty() {
            life.ctx.client_model = model.into();
        }
        life.ctx.state.advance(Phase::Routing)?;
        let portal_task_resource = c.portal.is_some()
            && head.method == http::Method::GET
            && matches!(
                source.operation,
                Operation::VideoGet | Operation::VideoContent
            );
        if c.video_model(&route.config.path).is_none()
            && !portal_task_resource
            && let Some(access) = &mut life.access
        {
            if let RequestTicket::Local(ticket) = access
                && target.operation == Operation::SystemOne
                && ticket.requires_metering()
            {
                ticket.admit_decision(
                    &chain,
                    model,
                    route.metering_model.as_deref(),
                    target.name,
                    &head.provider_opt_ins,
                    multipart.then_some(content_type),
                )?;
            } else {
                access
                    .admit_with_adapter(
                        &chain,
                        model,
                        route.metering_model.as_deref(),
                        route.upstream.as_ref(),
                        &route.config.client_protocol,
                        operation_stream,
                        route.byok,
                    )
                    .await?;
            }
        }
        if let Some(RequestTicket::Portal(ticket)) = life.access.as_ref() {
            life._body_budget.resize(
                owner
                    .bytes()
                    .len()
                    .checked_mul(2)
                    .ok_or(Error::Limit("operation validation exposure"))?,
            )?;
            if target.operation == Operation::SystemOne {
                ticket.check_decision(
                    &chain,
                    model,
                    &head.provider_opt_ins,
                    multipart.then_some(content_type),
                )?;
            } else {
                ticket.validate_operation_input(source.name, owner.bytes(), content_type)?;
            }
        }
        if let (Some(characters), Some(ticket)) = (characters, life.access.as_ref())
            && ticket
                .speech_unit_bound(route.authorization_model(model))
                .is_some_and(|n| characters > n)
        {
            return Err(Error::Limit("speech characters exceed the funded bound"));
        }
        if let Some(o) = &mut life.observation {
            o.report.client_model = Some(life.ctx.client_model.as_str().into());
            o.report.upstream_model = Some(model.into());
            o.report.metering_model = Some(route.authorization_model(model).into());
            o.report.byok = life.byok_active;
            o.bind_billing(route.billing.as_ref());
            o.pricing = if life.byok_active {
                self.byok
                    .as_ref()
                    .and_then(|b| b.price(target.name, model, &route.urls[0]))
            } else {
                route.operation_price.clone()
            };
        }
        let resource = if source.name == "veo-video-get" {
            api::veo_resource_id(&route.config.path, &head.path)
                .or_else(|| api::resource_id(&route.config.path, &head.path))
        } else {
            api::resource_id(&route.config.path, &head.path)
        }
        .ok_or_else(|| Error::Invalid("invalid operation resource id".into()))?;
        let mut url = if source.name == "veo-video-get" && resource.is_some_and(|r| r.contains('/'))
        {
            api::bind_veo_resource(route.urls[0].clone(), resource)?
        } else {
            api::bind_resource(route.urls[0].clone(), resource)?
        };
        if let Some(query) = &head.query {
            url = api::bind_query(
                url,
                if source.operation == Operation::VideoCreate && head.method == http::Method::GET {
                    Operation::VideoList
                } else {
                    source.operation
                },
                query,
            )?;
        }
        if portal_task_resource && let Some(RequestTicket::Portal(ticket)) = life.access.as_ref() {
            ticket
                .authorize_task_resource(
                    route.authorization_model(model),
                    resource.ok_or_else(|| Error::Invalid("missing task resource".into()))?,
                    &url,
                )
                .await?;
        }
        let mut managed_video = self
            .prepare_video(index, &head, owner.bytes(), multipart, life)
            .await?;
        if let Some(video) = &mut managed_video
            && let Some(output) = video.list.take()
        {
            if output.len() > c.max_response_bytes {
                return Err(Error::Limit("video list response"));
            }
            life._body_budget.resize(output.len())?;
            life.ctx.state.advance(Phase::Connecting)?;
            life.ctx.state.advance(Phase::Headers)?;
            life.ctx.state.advance(Phase::Streaming)?;
            let mut response = Response::builder().status(video.local_status);
            if video.creates {
                response = response.header("x-restai-idempotent-replay", "true");
                if let Some(job) = &video.job {
                    response = response.header("x-restai-video-reservation", &job.reservation_id);
                }
            }
            return Ok(response
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "private, no-store")
                .header(header::CONTENT_LENGTH, output.len())
                .body(json_body(
                    output,
                    None,
                    slot.take().expect("video list lifecycle"),
                ))
                .expect("video list response"));
        }
        let (client, pool_lease) = self.http.select(&url, route.pools[0].as_ref());
        let body = if let Some((audio, store)) = audio.take() {
            let (body, content_type, length) = audio.body(&store).await?;
            upstream_content_type = Some(content_type);
            output_len = length;
            body
        } else if chain.len() == 1 {
            reqwest::Body::from(chain.into_iter().next().expect("one segment"))
        } else {
            reqwest::Body::wrap_stream(futures_util::stream::iter(
                chain.into_iter().map(Ok::<_, std::io::Error>),
            ))
        };
        let mut request = client
            .request(head.method.clone(), url)
            .header(header::ACCEPT_ENCODING, "identity")
            .header(header::CONTENT_LENGTH, output_len)
            .body(body);
        if let Some(content_type) = upstream_content_type {
            request = request.header(header::CONTENT_TYPE, content_type);
        }
        let (key_headers, selected_key) =
            route.dispatch_headers(life.byok_active.then_some(life.byok.as_ref()).flatten())?;
        for (name, value) in key_headers.iter().chain(head.provider_opt_ins.iter()) {
            request = request.header(name, value.clone());
        }
        if let Some(trace) = life.observation.as_ref().and_then(|o| {
            if self.config.observability.otel.traces.enabled
                && self.config.observability.otel.enabled
            {
                None
            } else {
                o.report.trace
            }
        }) {
            request = request.header("traceparent", trace.header());
        }
        if let Some(correlation) = life.access.as_ref().and_then(|t| t.correlation()) {
            request = request
                .header("x-client-request-id", &correlation)
                .header("x-restai-request-id", correlation);
        }
        if let Some(RequestTicket::Portal(ticket)) = &mut life.access
            && let Some(replay) = ticket
                .prepare_task(
                    route.urls[0].as_str(),
                    target.name,
                    &head.idempotency,
                    owner.bytes(),
                )
                .await?
        {
            let output = Bytes::from(crate::json::to_vec(&replay)?);
            life._body_budget.resize(output.len())?;
            life.ctx.state.advance(Phase::Connecting)?;
            life.ctx.state.advance(Phase::Headers)?;
            life.ctx.state.advance(Phase::Streaming)?;
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("x-restai-idempotent-replay", "true")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, output.len())
                .body(json_body(
                    output,
                    None,
                    slot.take().expect("task replay lifecycle"),
                ))
                .expect("task replay response"));
        }
        life.ctx.state.advance(Phase::Connecting)?;
        if let Some(access) = &mut life.access {
            access.dispatched();
        }
        // A local idempotency replay must not create an upstream attempt.
        #[cfg(feature = "otel")]
        let call = life
            .observation
            .as_ref()
            .and_then(|o| o.otel.as_ref())
            .map(|o| {
                o.begin(
                    &head.method,
                    &route.urls[0],
                    &route.config.upstream_protocol,
                    operation_stream,
                    c.max_event_bytes,
                )
            });
        #[cfg(feature = "otel")]
        if let Some(trace) = call.as_ref().and_then(|c| c.trace()) {
            request = request.header("traceparent", trace.header());
        }
        let response = timeout(
            Duration::from_secs(c.upstream_header_timeout_secs),
            request.send(),
        )
        .await
        .map_err(|_| Error::Timeout("operation upstream headers"))?
        .map_err(|e| Error::http(e.without_url()))?;
        route.observe_credential(selected_key, response.status(), response.headers());
        let response = transport::UpstreamResponse::new(response, pool_lease);
        #[cfg(feature = "otel")]
        let response = response.with_observation(call);
        if let Some(ticket) = life.access.as_mut() {
            ticket.upstream_headers(response.headers());
        }
        drop(owner);
        drop(budget);
        life.ctx.state.advance(Phase::Headers)?;
        let status = response.status();
        if let Some(o) = &mut life.observation {
            o.report.status = status.as_u16();
            o.headers(
                response
                    .headers()
                    .get("x-request-id")
                    .or_else(|| response.headers().get("request-id")),
            );
        }
        if !status.is_success() {
            if let Some(video) = &managed_video
                && video.creates
                && matches!(
                    status.as_u16(),
                    400 | 401 | 403 | 404 | 405 | 413 | 415 | 422 | 429
                )
                && let Some(job) = &video.job
            {
                video.ledger.video_reject(&job.reservation_id).await?;
            }
            let error = self
                .upstream_error(
                    response,
                    route,
                    life.byok_active.then_some(life.byok.as_ref()).flatten(),
                )
                .await;
            let reply = error_response(&error, Some(route.client.as_ref()));
            life.ctx.state.advance(Phase::Failed)?;
            return Ok(reply);
        }
        if response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
        {
            return Err(Error::Protocol("compressed operation response".into()));
        }
        if let Some(video) = managed_video
            && (video.observe || video.deletes)
        {
            return self.video_response(response, video, slot).await;
        }
        if route.s3_video {
            return self.persist_video(response, slot).await;
        }
        if response
            .content_length()
            .is_some_and(|n| n > c.max_response_bytes as u64)
        {
            return Err(Error::UpstreamLimit("operation response bytes"));
        }
        let observe_usage = target.observes_json_usage() && life.wants_usage();
        let native = source.format == target.format;
        let portal_operation =
            matches!(life.access.as_ref(),Some(RequestTicket::Portal(t)) if t.metered());
        let preview_operation = !operation_stream
            && !observe_usage
            && life
                .observation
                .as_ref()
                .is_some_and(|o| o.report.billing_preview.is_some())
            && !matches!(
                target.name,
                "openai-videos" | "veo-videos" | "openai-video-get" | "veo-video-get"
            )
            && !response
                .headers()
                .get(header::CONTENT_TYPE)
                .is_some_and(|ct| {
                    ct.to_str().is_ok_and(|v| {
                        v.split(';')
                            .next()
                            .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/event-stream"))
                    })
                });
        if native && !observe_usage && !portal_operation && !preview_operation {
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| http::HeaderValue::from_static("application/octet-stream"));
            let is_sse = content_type.to_str().ok().is_some_and(|ct| {
                ct.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
            });
            let location = (source.operation == Operation::RealtimeCall)
                .then(|| response.headers().get(header::LOCATION)?.to_str().ok())
                .flatten()
                .and_then(|s| s.rsplit_once("/realtime/calls/"))
                .map(|(_, id)| id)
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= 512
                        && id
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                })
                .map(|id| format!("/v1/realtime/calls/{id}"));
            let length = response.content_length();
            life.ctx.state.advance(Phase::Streaming)?;
            let life = slot.take().expect("operation lifecycle");
            let body = if let Some(length) = length {
                body::raw_json(
                    response,
                    life,
                    length,
                    Some(Duration::from_secs(if is_sse {
                        c.max_stream_secs
                    } else {
                        c.body_timeout_secs
                    })),
                    None,
                )
                .await?
            } else {
                body::raw_unknown_length(
                    response,
                    life,
                    c.max_response_bytes,
                    Some(Duration::from_secs(c.body_timeout_secs)),
                    is_sse.then_some((
                        Duration::from_secs(c.stream_idle_timeout_secs),
                        Duration::from_secs(c.max_stream_secs),
                    )),
                )
            };
            let mut reply = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, content_type)
                .header("x-request-id", id.to_string());
            if let Some(location) = location {
                reply = reply.header(header::LOCATION, location);
            }
            if let Some(length) = length {
                reply = reply.header(header::CONTENT_LENGTH, length);
            }
            return Ok(reply.body(body).expect("operation headers"));
        }
        let native_content_type = response.headers().get(header::CONTENT_TYPE).cloned();
        let mut upstream = response.bytes_stream();
        let mut bytes = self.pool.checkout();
        timeout(Duration::from_secs(c.body_timeout_secs), async {
            while let Some(chunk) = upstream.next().await {
                let chunk = chunk.map_err(|e| Error::http(e.without_url()))?;
                let length = bytes.data_mut().len().saturating_add(chunk.len());
                if length > c.max_response_bytes {
                    return Err(Error::UpstreamLimit("operation response bytes"));
                }
                life._body_budget.resize(length)?;
                if let Some(o) = &mut life.observation {
                    o.chunk(chunk.len(), false);
                }
                bytes.data_mut().extend_from_slice(&chunk);
            }
            Ok::<_, Error>(())
        })
        .await
        .map_err(|_| Error::Timeout("operation response body"))??;
        if portal_operation {
            let content_type = native_content_type
                .as_ref()
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            life._body_budget.resize(
                bytes
                    .data_mut()
                    .len()
                    .checked_mul(16)
                    .ok_or(Error::Limit("operation evidence exposure"))?,
            )?;
            if let Some(RequestTicket::Portal(ticket)) = life.access.as_mut() {
                ticket
                    .bind_task_response(target.name, bytes.data_mut())
                    .await?;
                ticket.observe_operation(
                    target.name,
                    model,
                    characters,
                    bytes.data_mut(),
                    content_type,
                )?;
                if observe_usage
                    && ticket.usage_complete()
                    && let Some(o) = &mut life.observation
                {
                    o.preview(crate::billing::rating::UsageFacts::Tokens(ticket.usage()));
                }
            }
        }
        if preview_operation && let Some(o) = &mut life.observation {
            let ct = native_content_type
                .as_ref()
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            // Optional analytics cannot turn a valid upstream reply into a billing failure.
            let length = bytes.data_mut().len();
            if portal_operation
                || length
                    .checked_mul(16)
                    .is_some_and(|n| life._body_budget.resize(n).is_ok())
            {
                o.preview_operation(target.name, characters, bytes.data_mut(), ct);
            }
        }
        if observe_usage && !portal_operation {
            let is_json = native_content_type
                .as_ref()
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| {
                    ct.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("application/json")
                });
            let observed = if bytes.data_mut().len() >= c.json_offload_threshold_bytes {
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
                let adapter = route.upstream.clone();
                let budget =
                    std::mem::replace(&mut life._body_budget, self.resources.bodies.lease());
                let (returned, budget, observed) = tokio::task::spawn_blocking(move || {
                    let _job = job;
                    let _activity = activity;
                    let observed =
                        observe_native_usage(adapter.as_ref(), bytes.data_mut(), is_json);
                    (bytes, budget, observed)
                })
                .await
                .map_err(|_| Error::Protocol("operation usage observation job failed".into()))?;
                bytes = returned;
                life._body_budget = budget;
                observed
            } else {
                observe_native_usage(route.upstream.as_ref(), bytes.data_mut(), is_json)
            };
            match observed {
                Ok(trusted) => life.observe_usage(&trusted, true)?,
                Err(_) => {
                    if let Some(o) = &mut life.observation {
                        o.report.error = Some("invalid_optional_usage");
                    }
                }
            }
        }
        if native {
            let content_type = native_content_type
                .unwrap_or_else(|| http::HeaderValue::from_static("application/octet-stream"));
            // Supplier completion is independent of downstream cancellation.
            // Keep native bytes, pooled owner and budget until delivery/drop.
            life.upstream_complete = true;
            let (output, owner) = response_bytes(bytes, None);
            let length = output.len();
            life.ctx.state.advance(Phase::Streaming)?;
            return Ok(Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, length)
                .header("x-request-id", id.to_string())
                .body(json_body(
                    output,
                    owner,
                    slot.take().expect("operation lifecycle"),
                ))
                .expect("observed native operation response"));
        }
        if portal_operation || observe_usage {
            life.upstream_complete = true;
        }
        let original = request_json.take().expect("conversion request");
        let (output, content_type) = if bytes.data_mut().len() >= c.json_offload_threshold_bytes {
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
            let mut budget =
                std::mem::replace(&mut life._body_budget, self.resources.bodies.lease());
            let model = model.to_owned();
            let max = c.max_response_bytes;
            let (output, content_type, returned_budget) = tokio::task::spawn_blocking(move || {
                let _job = job;
                let _activity = activity;
                let _documents = document_budget;
                let (output, content_type) =
                    decode_response(source, target, bytes.data_mut(), &original, &model, max)?;
                budget.resize(output.len())?;
                Ok::<_, Error>((output, content_type, budget))
            })
            .await
            .map_err(|_| Error::Protocol("operation response conversion job failed".into()))??;
            life._body_budget = returned_budget;
            (output, content_type)
        } else {
            decode_response(
                source,
                target,
                bytes.data_mut(),
                &original,
                model,
                c.max_response_bytes,
            )?
        };
        if output.len() > c.max_response_bytes {
            return Err(Error::UpstreamLimit("converted operation response"));
        }
        life._body_budget.resize(output.len())?;
        life.ctx.state.advance(Phase::Streaming)?;
        let length = output.len();
        Ok(Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, length)
            .header("x-request-id", id.to_string())
            .body(json_body(
                output,
                None,
                slot.take().expect("operation lifecycle"),
            ))
            .expect("operation response"))
    }
}

fn encode_request(
    source: api::Spec,
    target: api::Spec,
    bytes: &[u8],
    model: &str,
    defaults: Option<&crate::config::OperationDefaults>,
    strict: bool,
) -> Result<(Bytes, Value)> {
    let mut input: Value = crate::json::from_slice(bytes)?;
    if source.format == Format::Gemini && source.format != target.format {
        crate::protocol::normalize_generate_content(&mut input)?;
    }
    if let Some(defaults) = defaults {
        if let Some(kind) = &defaults.input_type
            && input.get("input_type").is_none()
            && input.is_object()
        {
            input["input_type"] = json!(kind);
        }
        if !defaults.voices.is_empty() {
            let path = if source.format == Format::Openai {
                "/voice"
            } else if input
                .pointer("/generationConfig/speechConfig/voiceConfig/voice")
                .is_some()
            {
                "/generationConfig/speechConfig/voiceConfig/voice"
            } else {
                "/generationConfig/speechConfig/voiceConfig/prebuiltVoiceConfig/voiceName"
            };
            let name = input
                .pointer(path)
                .and_then(Value::as_str)
                .and_then(|name| defaults.voices.get(name))
                .ok_or_else(|| Error::Invalid("voice has no configured target mapping".into()))?;
            *input.pointer_mut(path).expect("mapped voice") = json!(name);
        }
    }
    // Explicit rank_fields can reduce an object to just its selected text.
    // For echo requests keep the original documents local and in source order.
    let echo = (!strict
        && source.operation == Operation::Rerank
        && input["return_documents"] == true
        && input["rank_fields"].is_array())
    .then(|| input["documents"].clone());
    if !strict {
        api::adapt_options(source, target, &mut input, model);
    }
    // Gemini supplies 24 kHz PCM. Keep the client rate local to the response.
    let resample = if !strict
        && source.operation == Operation::Speech
        && source.format == Format::Openai
        && target.format == Format::Gemini
        && matches!(input["sample_rate"].as_u64(), Some(8000 | 16000 | 48000))
    {
        input
            .as_object_mut()
            .and_then(|obj| obj.remove("sample_rate"))
    } else {
        None
    };
    let output = api::convert_json_request(source, target, &input, model)?;
    // Keep response preferences only. Explicit rerank echo moves the documents
    // into a separate reservation without retaining the query or a second DOM.
    let mut preferences = input
        .get("response_format")
        .map_or_else(|| json!({}), |v| json!({"response_format":v}));
    if let Some(rate) = resample {
        preferences["sample_rate"] = rate;
    }
    if source.operation == Operation::Speech && source.format == Format::Gemini {
        preferences["response_format"] = output["response_format"].clone();
        if let Some(audio) = input.pointer("/generationConfig/responseFormat/audio") {
            preferences["audio"] = audio.clone();
            preferences["modern_voice"] = json!(
                input
                    .pointer("/generationConfig/speechConfig/voiceConfig/voice")
                    .is_some()
            );
        }
    }
    if matches!(
        source.operation,
        Operation::ImageGenerate | Operation::ImageEdit
    ) && let Some(format) = input.get("output_format")
    {
        preferences["output_format"] = format.clone();
    }
    if source.operation == Operation::Embeddings && source.format == Format::Openai {
        for key in ["encoding_format", "dimensions"] {
            if let Some(value) = input.get(key) {
                preferences[key] = value.clone();
            }
        }
        preferences["_restai_input_count"] = json!(input["input"].as_array().map_or(1, Vec::len));
    }
    if source.operation == Operation::Rerank && target.format == Format::Dashscope {
        preferences["_restai_document_count"] =
            json!(input["documents"].as_array().map_or(0, Vec::len));
        if input["return_documents"] == true {
            preferences["return_documents"] = json!(true);
            preferences["documents"] = echo.unwrap_or_else(|| input["documents"].take());
        }
        if input["top_n"].is_u64() {
            preferences["top_n"] = input["top_n"].take();
        }
    }
    Ok((Bytes::from(crate::json::to_vec(&output)?), preferences))
}
fn decode_response(
    source: api::Spec,
    target: api::Spec,
    bytes: &mut [u8],
    original: &Value,
    model: &str,
    max: usize,
) -> Result<(Bytes, &'static str)> {
    crate::kernel::clock::with_created(crate::integrations::epoch_seconds(), || {
        if source.operation == Operation::Speech
            && source.format == Format::Openai
            && target.format == Format::Gemini
        {
            let response: Value = crate::json::from_mut_slice(bytes)?;
            let wav = original["response_format"] == "wav";
            let audio = if let Some(rate) = original["sample_rate"].as_u64() {
                use crate::protocol::realtime::audio::AudioFormat;
                let pcm = api::speech_bytes(&response, max, false)?;
                let rate = rate as u32;
                let mut audio = api::speech_ws::convert_pcm(
                    &pcm,
                    24000,
                    AudioFormat::Pcm16(rate),
                    max.saturating_sub(if wav { 44 } else { 0 }),
                )?;
                if wav {
                    audio.splice(..0, api::speech_ws::wav_header(audio.len(), rate)?);
                }
                audio
            } else {
                api::speech_bytes(&response, max, wav)?
            };
            Ok((
                Bytes::from(audio),
                if wav { "audio/wav" } else { "audio/pcm" },
            ))
        } else if source.operation == Operation::Speech
            && source.format == Format::Gemini
            && target.format == Format::Openai
        {
            use base64::Engine;
            if let api::speech_ws::OutputFormat::GeminiConverted { format, wav } =
                api::speech_ws::gemini_encoding(
                    &original["audio"],
                    original["modern_voice"] == true,
                )?
            {
                return Ok((
                    Bytes::from(api::speech_ws::gemini_converted(
                        bytes, 24000, format, wav, max,
                    )?),
                    "application/json",
                ));
            }
            let mime = if original["response_format"] == "wav" {
                let (samples, rate) = api::speech_ws::read_wav(Bytes::copy_from_slice(bytes))?;
                if rate != 24000 || samples.is_empty() || !samples.len().is_multiple_of(2) {
                    return Err(Error::Protocol("expected 24 kHz PCM16 WAV".into()));
                }
                "audio/wav"
            } else {
                if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
                    return Err(Error::Protocol("unaligned PCM16 speech".into()));
                }
                "audio/pcm;rate=24000"
            };
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            Ok((
                Bytes::from(crate::json::to_vec(
                    &json!({"candidates":[{"content":{"role":"model","parts":[{"inlineData":{"mimeType":mime,"data":data}}]},"finishReason":"STOP"}]}),
                )?),
                "application/json",
            ))
        } else {
            let response: Value = crate::json::from_mut_slice(bytes)?;
            let output = api::convert_json_response(target, source, &response, original, model)?;
            Ok((
                Bytes::from(crate::json::to_vec(&output)?),
                "application/json",
            ))
        }
    })
}

fn observe_native_usage(
    adapter: &dyn ProtocolAdapter,
    bytes: &[u8],
    is_json: bool,
) -> Result<crate::billing::BillingRecord> {
    if !is_json {
        return Err(Error::Protocol(
            "expected JSON for native token usage".into(),
        ));
    }
    let mut trusted = crate::billing::BillingRecord::default();
    adapter.observe_usage(&mut trusted, bytes)?;
    Ok(trusted)
}

/// A Portal operation chooses a model using an unambiguous JSON/multipart scalar.
/// This only chooses a candidate; authorization still uses the resolved ticket.
pub(super) fn public_model(head: &RequestHead, bytes: &[u8]) -> Result<String> {
    let content_type = head
        .content_type
        .as_ref()
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let model = if content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        let boundary = api::multipart::boundary(content_type)?;
        let fields = api::multipart::parse(bytes, boundary)?;
        let models: Vec<_> = fields.iter().filter(|p| p.name == "model").collect();
        if models.is_empty() && fields.first().is_some_and(|f| f.name == "request") {
            let body = &bytes[fields[0].data.clone()];
            let name = crate::json::raw::scan(body, None)?.model.into_owned();
            if name.is_empty() || name.len() > 256 {
                return Err(Error::Invalid("invalid multipart model".into()));
            }
            return Ok(name);
        }
        if models.len() != 1 || models[0].filename.is_some() {
            return Err(Error::Invalid(
                "multipart requires exactly one scalar model".into(),
            ));
        }
        std::str::from_utf8(&bytes[models[0].data.clone()])
            .map_err(|_| Error::Invalid("model must be UTF-8".into()))?
            .to_owned()
    } else {
        crate::json::raw::scan(bytes, None)?.model.into_owned()
    };
    if model.is_empty() || model.len() > 256 {
        return Err(Error::Invalid("model must have 1..=256 bytes".into()));
    }
    Ok(model)
}

#[cfg(all(test, feature = "protocol-openai"))]
mod tests {
    use super::*;

    #[test]
    fn route_defaults_supply_cohere_intent_and_select_voice() {
        let spec = |name: &str| api::specs().into_iter().find(|s| s.name == name).unwrap();
        let defaults = crate::config::OperationDefaults {
            input_type: Some("search_document".into()),
            ..Default::default()
        };
        let (out, _) = encode_request(
            spec("openai-embeddings"),
            spec("cohere-embeddings"),
            br#"{"input":"hi"}"#,
            "embed-v4.0",
            Some(&defaults),
            false,
        )
        .unwrap();
        let value: Value = crate::json::from_slice(&out).unwrap();
        assert_eq!(value["input_type"], "search_document");
        #[cfg(feature = "protocol-gemini")]
        {
            let defaults = crate::config::OperationDefaults {
                voices: [("alloy".into(), "Kore".into())].into(),
                ..Default::default()
            };
            let (out, _) = encode_request(
                spec("openai-speech"),
                spec("gemini-speech"),
                br#"{"voice":"alloy","input":"test","response_format":"pcm"}"#,
                "gemini",
                Some(&defaults),
                false,
            )
            .unwrap();
            let value: Value = crate::json::from_slice(&out).unwrap();
            assert_eq!(
                value["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
                "Kore"
            );
        }
    }
    #[test]
    fn dashscope_rerank_keeps_document_count_without_retaining_text() {
        let spec = |name: &str| api::specs().into_iter().find(|s| s.name == name).unwrap();
        let source = spec("cohere-rerank");
        let target = spec("dashscope-rerank");
        let (_, preferences) = encode_request(
            source,
            target,
            br#"{"query":"q","documents":["a","b"]}"#,
            "fixed",
            None,
            false,
        )
        .unwrap();
        assert_eq!(preferences, json!({"_restai_document_count":2}));
        let (ranked, echo) = encode_request(source, target,
            br#"{"query":"q","documents":[{"id":"a","text":"A","title":"Title"},"B"],"rank_fields":["title","text"],"return_documents":true,"top_n":1}"#,
            "fixed", None, false).unwrap();
        let upstream: Value = crate::json::from_slice(&ranked).unwrap();
        assert_eq!(upstream["input"]["documents"], json!(["Title\nA", "B"]));
        assert!(echo.get("query").is_none());
        let mut body =
            crate::json::to_vec(&json!({"output":{"results":[{"index":0,"relevance_score":0.7}]}}))
                .unwrap();
        let (bytes, _) = decode_response(source, target, &mut body, &echo, "fixed", 1024).unwrap();
        let reply: Value = crate::json::from_slice(&bytes).unwrap();
        assert_eq!(
            reply["results"][0]["document"],
            json!({"id":"a","text":"A","title":"Title"})
        );
        let decode = |index| {
            let mut body = crate::json::to_vec(
                &json!({"output":{"results":[{"index":index,"relevance_score":0.9}]}}),
            )
            .unwrap();
            decode_response(source, target, &mut body, &preferences, "fixed", 1024)
        };
        assert!(decode(1).is_ok());
        assert!(decode(2).is_err());
    }
}
