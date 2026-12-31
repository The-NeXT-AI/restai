//! Apply optional per-route HTTP policies without entering the body filter chain.
use super::PreparedRoute;
use crate::{
    Result,
    plugin::{HttpContext, HttpErrorBody},
};
use http::{HeaderMap, HeaderName, Response, StatusCode, Uri, header};

pub(super) struct Exchange<'a> {
    route: &'a PreparedRoute,
    context: HttpContext<'a>,
    client_headers: &'a HeaderMap,
}

impl<'a> Exchange<'a> {
    pub(super) fn new(
        route: &'a PreparedRoute,
        client_protocol: &'a str,
        uri: &'a Uri,
        client_headers: &'a HeaderMap,
    ) -> Self {
        Self {
            route,
            context: HttpContext {
                uri,
                client_protocol,
                upstream_protocol: &route.config.upstream_protocol,
            },
            client_headers,
        }
    }

    pub(super) fn request(&self, url: &reqwest::Url) -> Result<RequestChanges> {
        let mut changes = RequestChanges::default();
        if self.context.upstream_protocol == "anthropic" {
            if url.host_str() == Some("api.anthropic.com") {
                changes.headers.insert(
                    "anthropic-version",
                    http::HeaderValue::from_static("2026-10-21"),
                );
            }
            if self.context.client_protocol == "anthropic" {
                copy_anthropic_headers(self.client_headers, &mut changes.headers)?;
            }
        }
        if let Some(policy) = &self.route.http_policy {
            let mut query = url.query().map(str::to_owned);
            policy.request(
                &self.context,
                self.client_headers,
                &mut query,
                &mut changes.headers,
            )?;
            if query.as_deref() != url.query() {
                changes.query = Some(query);
            }
            strip_reserved(&mut changes.headers, self.client_headers);
        }
        Ok(changes)
    }

    pub(super) fn websocket_headers(&self, output: &mut HeaderMap) -> Result<()> {
        if let Some(plugin) = &self.route.http_policy {
            let mut extra = HeaderMap::new();
            plugin.websocket_headers(&self.context, self.client_headers, &mut extra)?;
            for (name, value) in &extra {
                if matches!(
                    name.as_str(),
                    "authorization" | "x-api-key" | "x-goog-api-key"
                ) || (!reserved(name, self.client_headers)
                    && !name.as_str().starts_with("sec-websocket-")
                    && name != header::ORIGIN)
                {
                    output.insert(name.clone(), value.clone());
                }
            }
        }
        Ok(())
    }

    pub(super) async fn prepare(
        &self,
        changes: &mut RequestChanges,
        body: &mut crate::buffer::BufferChain,
        target: Option<(&str, &str)>,
    ) -> Result<()> {
        if let Some(plugin) = &self.route.http_policy {
            let Some(future) = (match target {
                Some((id, url)) => {
                    plugin.prepare_deployment(&self.context, id, url, self.client_headers, body)
                }
                None => plugin.prepare_inference(&self.context, self.client_headers, body),
            }) else {
                return Ok(());
            };
            let prepared = future.await?;
            for (name, value) in &prepared.headers {
                if matches!(
                    name.as_str(),
                    "authorization" | "x-api-key" | "x-goog-api-key"
                ) || !reserved(name, self.client_headers)
                {
                    changes.headers.insert(name.clone(), value.clone());
                }
            }
            *body = prepared.body.into();
        }
        Ok(())
    }

    pub(super) fn observer(
        &self,
        body: &crate::buffer::BufferChain,
    ) -> Option<Box<dyn crate::plugin::InferenceObserver>> {
        self.route
            .http_policy
            .as_ref()?
            .observe_inference(&self.context, self.client_headers, body)
    }

    pub(super) fn response(
        &self,
        status: StatusCode,
        upstream_headers: &HeaderMap,
    ) -> ResponseChanges {
        let mut changes = ResponseChanges::default();
        if let Some(policy) = &self.route.http_policy {
            changes.error_body = policy.response(
                &self.context,
                status,
                upstream_headers,
                &mut changes.headers,
            );
            strip_reserved(&mut changes.headers, upstream_headers);
        }
        changes
    }
}

#[derive(Clone, Default)]
pub(super) struct RequestChanges {
    query: Option<Option<String>>,
    headers: HeaderMap,
}

impl RequestChanges {
    pub(super) fn apply_query(&self, url: &mut reqwest::Url) {
        if let Some(query) = &self.query {
            url.set_query(query.as_deref());
        }
    }

    pub(super) fn apply_headers(self, headers: &mut HeaderMap) {
        headers.extend(self.headers);
    }
}

#[derive(Default)]
pub(super) struct ResponseChanges {
    headers: HeaderMap,
    pub(super) error_body: HttpErrorBody,
}

impl ResponseChanges {
    pub(super) fn apply<B>(self, mut response: Response<B>) -> Response<B> {
        response.headers_mut().extend(self.headers);
        response
    }
}

fn strip_reserved(headers: &mut HeaderMap, source: &HeaderMap) {
    let reserved: Vec<_> = headers
        .keys()
        .filter(|name| reserved(name, source))
        .cloned()
        .collect();
    for name in reserved {
        headers.remove(name);
    }
}

fn reserved(name: &HeaderName, source: &HeaderMap) -> bool {
    let name = name.as_str();
    matches!(
        name,
        "accept"
            | "accept-encoding"
            | "authorization"
            | "connection"
            | "content-encoding"
            | "content-length"
            | "content-type"
            | "cookie"
            | "expect"
            | "forwarded"
            | "host"
            | "keep-alive"
            | "set-cookie"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "via"
            | "www-authenticate"
            | "x-api-key"
            | "x-goog-api-key"
            | "x-request-id"
            | "x-client-request-id"
            | "x-real-ip"
            | "traceparent"
            | "tracestate"
            | "x-accel-buffering"
    ) || name.starts_with("proxy-")
        || name.starts_with("x-forwarded-")
        || name.starts_with("x-restai-")
        || source.get_all(header::CONNECTION).iter().any(|value| {
            value
                .as_bytes()
                .split(|byte| *byte == b',')
                .any(|item| item.trim_ascii().eq_ignore_ascii_case(name.as_bytes()))
        })
}

fn copy_anthropic_headers(source: &HeaderMap, target: &mut HeaderMap) -> Result<()> {
    for name in ["anthropic-version", "anthropic-beta"] {
        if reserved(&HeaderName::from_static(name), source) {
            continue;
        }
        for value in source.get_all(name) {
            if name == "anthropic-version" {
                if source.get_all(name).iter().count() != 1
                    || !matches!(value.to_str(), Ok("2023-06-01" | "2026-10-21"))
                {
                    return Err(crate::Error::Invalid(
                        "unsupported or ambiguous anthropic-version".into(),
                    ));
                }
                target.insert(name, value.clone());
            } else {
                let flags = value
                    .to_str()
                    .map_err(|_| crate::Error::Invalid("invalid anthropic-beta".into()))?;
                if flags.split(',').map(str::trim).any(|s| {
                    s.is_empty()
                        || !s
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                }) {
                    return Err(crate::Error::Invalid("invalid anthropic-beta".into()));
                }
                target.append(name, value.clone());
            }
        }
    }
    Ok(())
}

#[cfg(feature = "protocol-anthropic")]
impl RequestChanges {
    pub(super) fn validate_claude(
        &self,
        chain: &crate::buffer::BufferChain,
        model: &str,
    ) -> Result<()> {
        let version = self
            .headers
            .get("anthropic-version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("2023-06-01");
        if version != "2026-10-21" && !model.starts_with("claude-") {
            return Ok(());
        }
        let validate = |bytes: &[u8]| {
            crate::json::with_slice(bytes, |view| {
                crate::protocol::anthropic::validate_outbound(view, version)
            })
        };
        if chain.len() == 1 {
            return validate(chain.segments().next().expect("one segment"));
        }
        let mut body = Vec::with_capacity(chain.byte_len());
        for segment in chain.segments() {
            body.extend_from_slice(segment);
        }
        validate(&body)
    }
}
