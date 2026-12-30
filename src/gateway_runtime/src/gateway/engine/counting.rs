//! Authenticated, bounded count-token calls. No inference or funded reservation.
use super::*;
use crate::protocol::counting::{self, CountEndpoint};

fn rejected(status: StatusCode, reason: &'static str) -> Error {
    Error::Policy {
        status,
        reason,
        retry_after: None,
    }
}
impl PreparedGateway {
    pub(super) async fn count_tokens<B>(
        self: Arc<Self>,
        endpoint: CountEndpoint,
        request: Request<B>,
    ) -> Result<Response<WireBody>>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        if request.method() != http::Method::POST {
            return Ok(Response::builder()
                .status(405)
                .header(header::ALLOW, "POST")
                .body(full(Bytes::new()))
                .expect("static method"));
        }
        if self.registry.adapter(endpoint.protocol.name()).is_err() {
            return Err(rejected(
                StatusCode::NOT_FOUND,
                "count_protocol_not_installed",
            ));
        }
        let (parts, body) = request.into_parts();
        let auth = self.metadata_auth(&parts).await?;
        if !parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
        {
            return Err(Error::Invalid(
                "Content-Type must be application/json".into(),
            ));
        }
        if parts
            .headers
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
        {
            return Err(Error::Invalid(
                "compressed requests are not supported".into(),
            ));
        }
        if parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > self.config.max_request_bytes as u64)
        {
            return Err(Error::Limit("count request bytes"));
        }
        let reading_scope = self
            .resources
            .reader(endpoint.protocol.label())
            .acquire(self.reading_limit)?;
        let reading = self
            .resources
            .reading
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let mut budget = self.resources.bodies.lease();
        let mut bytes = Vec::new();
        let mut body = Box::pin(body);
        timeout(Duration::from_secs(self.config.body_timeout_secs), async {
            while let Some(frame) = body.frame().await {
                let frame =
                    frame.map_err(|_| Error::Invalid("incomplete count request body".into()))?;
                if let Ok(data) = frame.into_data() {
                    let length = bytes
                        .len()
                        .checked_add(data.len())
                        .ok_or(Error::Limit("count request bytes"))?;
                    if length > self.config.max_request_bytes {
                        return Err(Error::Limit("count request bytes"));
                    }
                    budget.resize(length)?;
                    bytes.extend_from_slice(&data);
                }
            }
            Ok::<_, Error>(())
        })
        .await
        .map_err(|_| Error::Timeout("count request body"))??;
        drop(reading);
        drop(reading_scope);
        drop(body);
        let job = self
            .resources
            .json_jobs
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let activity = self
            .resources
            .tasks
            .enter(crate::integrations::tasks::Kind::Json);
        let (value, mut budget, request_len) = tokio::task::spawn_blocking(move || {
            let _job = job;
            let _activity = activity;
            // Reject ambiguous routing/input fields before the owned parser's
            // compatibility last-wins behavior can hide duplicates.
            let paths: Vec<Vec<String>> = [
                "model",
                "messages",
                "input",
                "instructions",
                "system",
                "tools",
                "contents",
                "generateContentRequest",
            ]
            .into_iter()
            .map(|name| vec![name.into()])
            .chain(std::iter::once(vec![
                "generateContentRequest".into(),
                "model".into(),
            ]))
            .collect();
            crate::json::raw::select(&bytes, &paths)?;
            let value: Value = crate::json::from_slice(&bytes)?;
            Ok::<_, Error>((value, budget, bytes.len()))
        })
        .await
        .map_err(|_| Error::Protocol("count request decoding task failed".into()))??;
        if self.access.is_some() || self.portal.is_some() {
            crate::protocol::media::reject_shared_references(crate::json::Ref::Compat(&value))?;
        }
        let model = endpoint.request_model(&value)?;
        if self.config.is_retired_model(&model) {
            return Err(rejected(StatusCode::NOT_FOUND, "model_retired"));
        }
        let preferred = self
            .config
            .routes
            .iter()
            .position(|r| r.path == endpoint.inference_path);
        let mut candidates = Vec::new();
        for (base, route) in self
            .routes
            .iter()
            .take(self.config.routes.len())
            .enumerate()
        {
            if preferred.is_some_and(|preferred| preferred != base)
                || route.client.operation().is_some()
            {
                continue;
            }
            if self.routing.has_path(base) {
                candidates.extend(self.routing.count_candidates(base, &model));
            } else if preferred == Some(base)
                || route.effective_model.as_deref() == Some(model.as_str())
                || route
                    .path_metadata
                    .as_ref()
                    .is_some_and(|m| m.model == model)
                || route.effective_model.is_none()
            {
                candidates.push(base);
            }
        }
        if candidates.is_empty() {
            return Err(rejected(StatusCode::NOT_FOUND, "unknown_model"));
        }
        let mut credential = if candidates.iter().any(|i| self.routes[*i].byok_exposed) {
            self.byok
                .as_ref()
                .expect("prepared BYOK")
                .optional_credential(&parts.headers)?
        } else {
            None
        };
        let mut key_required = false;
        let mut authorized = false;
        let mut selected = None;
        for target in candidates {
            let route = &self.routes[target];
            // Federation v1 grants chat inference only. Never forward a
            // peer token or use a tunnel as a token-counting endpoint.
            if route.peer_provider.is_some() {
                continue;
            }
            let identity = route
                .metering_model
                .as_deref()
                .or(route.effective_model.as_deref())
                .unwrap_or(&model);
            if !self.metadata_allows(&auth, route, identity)
                || auth.portal.as_ref().is_some_and(|t| {
                    !t.allows_channel(identity, route.byok)
                        || !t.allows_provider(
                            identity,
                            route.portal_channel.as_ref().map(|c| c.provider.as_str()),
                        )
                })
            {
                continue;
            }
            authorized = true;
            if route.byok {
                let Some(key) = credential.as_mut() else {
                    key_required = true;
                    continue;
                };
                self.byok.as_ref().expect("prepared BYOK").bind_request(
                    key,
                    &route.config.path,
                    &model,
                )?;
                key.authorize(&route.urls[0])?;
            }
            let local = self.tokenizers.get(identity);
            let remote =
                if let Some(url) = self.config.token_counting.upstream_urls.get(identity) {
                    Some(reqwest::Url::parse(url).expect("validated count URL"))
                } else {
                    counting::upstream_url(&route.config.upstream_protocol, &route.urls[0]).ok()
                }
                .filter(|url| {
                    // A loopback inference bridge provides no independent tokenizer.
                    // Re-entering this listener's count handler can recurse until
                    // route admission is exhausted, instead of reporting no backend.
                    let listener = self.config.listen;
                    let host = url.host_str().unwrap_or_default();
                    let listener_ip = listener.ip().to_canonical();
                    let own_host = host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| {
                            ip.to_canonical() == listener_ip
                                || (listener_ip.is_unspecified() && ip.to_canonical().is_loopback())
                        })
                        || (host == "localhost"
                            && (listener_ip.is_loopback() || listener_ip.is_unspecified()));
                    !(own_host
                        && url.port_or_known_default() == Some(listener.port())
                        && CountEndpoint::parse(url.path()).is_ok_and(|path| path.is_some()))
                });
            if local.is_some() || remote.is_some() {
                selected = Some((target, local, remote));
                break;
            }
        }
        let Some((target, local, remote)) = selected else {
            if key_required {
                return Err(rejected(StatusCode::UNAUTHORIZED, "invalid_byok_key"));
            }
            return Err(rejected(
                if authorized {
                    StatusCode::NOT_IMPLEMENTED
                } else {
                    StatusCode::FORBIDDEN
                },
                if authorized {
                    "token_count_backend_unavailable"
                } else {
                    "model_access_denied"
                },
            ));
        };
        let route = &self.routes[target];
        if !route.config.filters.is_empty()
            || self
                .server_tools
                .as_ref()
                .is_some_and(|tools| tools.wants_request(&route.config.path, b"_restai"))
        {
            return Err(Error::Unsupported(
                "token counting cannot attest to request hooks or injected server tools".into(),
            ));
        }
        let permit = self
            .resources
            .inflight
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let scope = route.admission.acquire(self.route_limit)?;
        let actual_model = route
            .effective_model
            .as_deref()
            .unwrap_or(&model)
            .to_owned();
        let (tokens, backend, http_response) = if let Some(tokenizer) = local {
            let job = self
                .resources
                .json_jobs
                .clone()
                .try_acquire_owned()
                .map_err(|_| Error::Busy)?;
            let activity = self
                .resources
                .tasks
                .enter(crate::integrations::tasks::Kind::Json);
            let snapshot = self.clone();
            let tokens = tokio::task::spawn_blocking(move || {
                let _snapshot = snapshot;
                let _job = job;
                let _activity = activity;
                let _budget = budget;
                let _permit = permit;
                let _scope = scope;
                tokenizer.count(
                    endpoint.protocol,
                    &value,
                    &actual_model,
                    _snapshot.config.token_counting.max_render_bytes,
                )
            })
            .await
            .map_err(|_| Error::Protocol("tokenizer count task failed".into()))??;
            (
                tokens,
                "local-tokenizer",
                http_policy::ResponseChanges::default(),
            )
        } else {
            let _permit = permit;
            let _scope = scope;
            let _upstream = route.upstream_admission.acquire(self.upstream_limit)?;
            let mut url = remote.expect("selected count backend");
            // Static keys and BYOK are never allowed to migrate to another origin.
            if url.origin() != route.urls[0].origin() {
                return Err(Error::Config(
                    "count endpoint must use the inference origin".into(),
                ));
            }
            let key = route.byok.then_some(credential.as_ref()).flatten();
            let exchange = (route.http_policy.is_some() || route.upstream.name() == "anthropic")
                .then(|| {
                    http_policy::Exchange::new(
                        route,
                        endpoint.protocol.name(),
                        &parts.uri,
                        &parts.headers,
                    )
                });
            let mut headers = route.request_headers(key)?.into_owned();
            if let Some(exchange) = &exchange {
                let changes = exchange.request(&url)?;
                changes.apply_query(&mut url);
                changes.apply_headers(&mut headers);
            }
            let job = self
                .resources
                .json_jobs
                .clone()
                .try_acquire_owned()
                .map_err(|_| Error::Busy)?;
            let activity = self
                .resources
                .tasks
                .enter(crate::integrations::tasks::Kind::Json);
            let protocol = route.config.upstream_protocol.clone();
            #[cfg(feature = "protocol-anthropic")]
            let version = headers
                .get("anthropic-version")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("2023-06-01")
                .to_owned();
            let max_request = self.config.max_request_bytes;
            let strict = self.config.strict_protocol_conversion
                || route
                    .http_policy
                    .as_ref()
                    .is_some_and(|p| !p.compatible_conversion());
            let (output, mut budget, _permit, _scope) = tokio::task::spawn_blocking(move || {
                let _job = job;
                let _activity = activity;
                let output = counting::upstream_request_with_policy(
                    endpoint.protocol,
                    &value,
                    &protocol,
                    &actual_model,
                    strict,
                )?;
                #[cfg(feature = "protocol-anthropic")]
                if protocol == "anthropic" {
                    crate::protocol::anthropic::validate_outbound(
                        crate::json::Ref::Compat(&output),
                        &version,
                    )?;
                }
                let output = crate::json::to_vec(&output)?;
                if output.len() > max_request {
                    return Err(Error::Limit("count request expansion"));
                }
                budget.resize(
                    request_len
                        .checked_add(output.len())
                        .ok_or(Error::Limit("count request expansion"))?,
                )?;
                Ok::<_, Error>((output, budget, _permit, _scope))
            })
            .await
            .map_err(|_| Error::Protocol("count request conversion task failed".into()))??;
            let outbound_len = output.len();
            #[cfg(feature = "otel")]
            let call = parts
                .extensions
                .get::<crate::telemetry::otel::RequestObservation>()
                .map(|o| {
                    o.begin(
                        &http::Method::POST,
                        &url,
                        &route.config.upstream_protocol,
                        false,
                        self.config.max_event_bytes,
                    )
                });
            #[cfg(feature = "otel")]
            if let Some(trace) = call.as_ref().and_then(|c| c.trace()) {
                headers.insert("traceparent", trace.header());
            }
            let (client, lease) = self.http.select(&url, route.pools[0].as_ref());
            let response = timeout(
                Duration::from_secs(self.config.upstream_header_timeout_secs),
                client
                    .post(url)
                    .headers(headers)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT_ENCODING, "identity")
                    .body(output)
                    .send(),
            )
            .await
            .map_err(|_| Error::Timeout("upstream token count headers"))?
            .map_err(Error::http)?;
            let response = transport::UpstreamResponse::new(response, lease);
            #[cfg(feature = "otel")]
            let response = response.with_observation(call);
            let http_response = exchange
                .as_ref()
                .map(|exchange| exchange.response(response.status(), response.headers()))
                .unwrap_or_default();
            if !response.status().is_success() {
                if exchange.is_some() {
                    let client = self.registry.adapter(endpoint.protocol.name())?;
                    return Ok(self
                        .upstream_error_reply(
                            response,
                            route,
                            key,
                            client.as_ref(),
                            http_response,
                            Some(&parts.headers),
                        )
                        .await);
                }
                return Err(self.upstream_error(response, route, key).await);
            }
            if response
                .headers()
                .get(header::CONTENT_ENCODING)
                .is_some_and(|v| v != "identity")
            {
                return Err(Error::Protocol("compressed count-token response".into()));
            }
            let mut response = response.bytes_stream();
            let mut received = Vec::new();
            timeout(Duration::from_secs(self.config.body_timeout_secs), async {
                while let Some(chunk) = response.next().await {
                    let chunk = chunk.map_err(Error::http)?;
                    let length = received
                        .len()
                        .checked_add(chunk.len())
                        .ok_or(Error::UpstreamLimit("token count response"))?;
                    if length > self.config.max_response_bytes.min(1024 * 1024) {
                        return Err(Error::UpstreamLimit("token count response"));
                    }
                    budget.resize(request_len + outbound_len + length)?;
                    received.extend_from_slice(&chunk);
                }
                Ok::<_, Error>(())
            })
            .await
            .map_err(|_| Error::Timeout("upstream token count body"))??;
            let response: Value = crate::json::from_slice(&received)
                .map_err(|_| Error::Protocol("invalid upstream count-token JSON".into()))?;
            let tokens = counting::upstream_tokens(&route.config.upstream_protocol, &response)?;
            (tokens, "upstream", http_response)
        };
        let output = crate::json::to_vec(&endpoint.protocol.response(tokens))?;
        if output.len() > self.config.max_response_bytes {
            return Err(Error::Limit("count response bytes"));
        }
        let mut response_budget = self.resources.bodies.lease();
        response_budget.resize(output.len())?;
        Ok(http_response.apply(
            Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "no-store")
                .header("x-restai-token-count-source", backend)
                .header(header::CONTENT_LENGTH, output.len())
                .body(body::catalog_body(Bytes::from(output), response_budget))
                .expect("static count response"),
        ))
    }
}

// Only a deployment-verified upper bound may reduce a hold. Estimation
// endpoints, caller counters and server-side state are never authority.
fn plain_prompt(v: &serde_json::Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    o.keys().all(|k| {
        matches!(
            k.as_str(),
            "messages"
                | "model"
                | "stream"
                | "stream_options"
                | "max_tokens"
                | "max_completion_tokens"
                | "temperature"
                | "top_p"
                | "stop"
                | "n"
                | "system"
        )
    }) && o.get("system").is_none_or(|s| s.is_string())
        && o.get("n").is_none_or(|n| n.as_u64() == Some(1))
        && o.get("stream_options").is_none_or(|s| {
            s.as_object()
                .is_some_and(|o| o.keys().all(|k| k == "include_usage"))
        })
        && v["messages"].as_array().is_some_and(|m| {
            !m.is_empty()
                && m.iter().all(|msg| {
                    msg.as_object().is_some_and(|fields| fields.len() == 2)
                        && matches!(
                            msg["role"].as_str(),
                            Some("system" | "user" | "assistant" | "developer")
                        )
                        && msg["content"].is_string()
                })
        })
}
impl PreparedGateway {
    pub(super) async fn verified_input(
        &self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        protocol: &str,
    ) -> Result<Option<u64>> {
        let config = &self.config.token_counting;
        let margin = config.verified_input_margin.get(model).copied();
        let bytes = config.verified_byte_overhead.get(model).copied();
        if margin.is_none() && bytes.is_none() {
            return Ok(None);
        }
        let protocol = match protocol {
            "openai" => counting::CountProtocol::Openai,
            "anthropic" => counting::CountProtocol::Anthropic,
            _ => return Ok(None),
        };
        let body = crate::access::inspect_chain(chain, |v| {
            crate::json::validate_unique(v)?;
            Ok(v.to_owned())
        })?;
        if !plain_prompt(&body) {
            return Ok(None);
        }
        if let Some(overhead) = bytes {
            return Ok((chain.byte_len() as u64).checked_add(overhead));
        }
        let Some(tokenizer) = self.tokenizers.get(model) else {
            return Ok(None);
        };
        let permit = self
            .resources
            .json_jobs
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let limit = config.max_render_bytes;
        let model = model.to_owned();
        let count = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            tokenizer.count(protocol, &body, &model, limit)
        })
        .await
        .map_err(|_| Error::Busy)?;
        Ok(count
            .ok()
            .and_then(|n| n.checked_add(margin?))
            .filter(|&n| n > 0))
    }
}

#[test]
fn funding_only_uses_closed_text_prompts() {
    let mut body = serde_json::json!({"messages":[{"role":"user","content":"hello"}]});
    assert!(plain_prompt(&body));
    for field in [
        "tools",
        "previous_response_id",
        "usage",
        "input_tokens",
        "attachments",
    ] {
        body[field] = serde_json::json!(1);
        assert!(!plain_prompt(&body));
        body.as_object_mut().unwrap().remove(field);
    }
    body["messages"][0]["content"] = serde_json::json!([{"type":"image_url"}]);
    assert!(!plain_prompt(&body));
}
