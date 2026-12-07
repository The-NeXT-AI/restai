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
