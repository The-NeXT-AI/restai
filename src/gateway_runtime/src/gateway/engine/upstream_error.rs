//! Bounded provider errors, with opt-in native JSON relay for trusted routes.
use super::*;

const MAX_BODY_BYTES: usize = 16 * 1024;
const MAX_MESSAGE_BYTES: usize = 2048;
const MAX_READ_MILLIS: u64 = 200;
const REDACTED: &str = "[REDACTED]";

impl PreparedGateway {
    pub(super) async fn upstream_error_reply(
        &self,
        response: transport::UpstreamResponse,
        route: &PreparedRoute,
        credential: Option<&crate::config::Credential>,
        client: &dyn ProtocolAdapter,
        changes: http_policy::ResponseChanges,
        client_headers: Option<&http::HeaderMap>,
    ) -> Response<WireBody> {
        self.upstream_error_with_retry(response, route, credential, client, changes, client_headers)
            .await
            .0
    }

    pub(super) async fn upstream_error_with_retry(
        &self,
        response: transport::UpstreamResponse,
        route: &PreparedRoute,
        credential: Option<&crate::config::Credential>,
        client: &dyn ProtocolAdapter,
        changes: http_policy::ResponseChanges,
        client_headers: Option<&http::HeaderMap>,
    ) -> (Response<WireBody>, bool) {
        let relay = changes.error_body == plugin::HttpErrorBody::UpstreamJson
            && client.name() == route.upstream.name()
            && response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
            && (response.status().is_client_error() || response.status().is_server_error());
        let (error, body, transient) = self
            .inspect_upstream_error(response, route, credential, relay, client_headers)
            .await;
        let mut reply = match body {
            Some((bytes, budget)) => Response::builder()
                .status(error.status())
                .header(header::CONTENT_TYPE, "application/json")
                .body(body::catalog_body(bytes, budget))
                .expect("static upstream error response"),
            None => error_response(&error, Some(client)),
        };
        if let Error::Upstream {
            retry_after: Some(value),
            ..
        } = error
        {
            reply.headers_mut().insert(header::RETRY_AFTER, value);
        }
        (changes.apply(reply), transient)
    }

    pub(super) async fn upstream_error(
        &self,
        response: transport::UpstreamResponse,
        route: &PreparedRoute,
        credential: Option<&crate::config::Credential>,
    ) -> Error {
        self.inspect_upstream_error(response, route, credential, false, None)
            .await
            .0
    }

    async fn inspect_upstream_error(
        &self,
        response: transport::UpstreamResponse,
        route: &PreparedRoute,
        credential: Option<&crate::config::Credential>,
        relay: bool,
        client_headers: Option<&http::HeaderMap>,
    ) -> (Error, Option<(Bytes, BodyLease)>, bool) {
        let status = response.status();
        let status = if status.is_client_error() || status.is_server_error() {
            status
        } else {
            StatusCode::BAD_GATEWAY
        };
        let retry_after = response.headers().get(header::RETRY_AFTER).cloned();
        let version = response.version();
        let compressed = response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|value| value != "identity");
        let max = self.config.max_response_bytes.min(MAX_BODY_BYTES);
        let oversized = response
            .content_length()
            .is_some_and(|length| length > max as u64);
        let mut stream = response.bytes_stream();
        let mut budget = self.resources.bodies.lease();
        let mut bytes = Vec::new();
        let mut complete = false;
        if !compressed && !oversized {
            let read = timeout(Duration::from_millis(MAX_READ_MILLIS), async {
                let mut frames = 0usize;
                while let Some(chunk) = stream.next().await {
                    frames += 1;
                    let Ok(chunk) = chunk else {
                        return false;
                    };
                    let Some(length) = bytes.len().checked_add(chunk.len()) else {
                        return false;
                    };
                    if frames > 128 || length > max || budget.resize(length).is_err() {
                        return false;
                    }
                    bytes.extend_from_slice(&chunk);
                }
                true
            })
            .await;
            complete = matches!(read, Ok(true));
        }
        let mut transient = false;
        let mut message = format!("upstream returned HTTP {}", status.as_u16());
        if complete && let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            transient = status == StatusCode::TOO_MANY_REQUESTS && temporary_rate_limit(&value);
            let mut secrets = Vec::new();
            if let Some(key) = credential {
                secrets.push(key.key());
            }
            if let Some(key) = &self.gateway_key {
                secrets.push(key.as_str());
            }
            secrets.extend(authentication_secrets(&route.headers));
            if let Some(keys) = route
                .portal_channel
                .as_ref()
                .and_then(|c| c.key_pool.as_ref())
            {
                secrets.extend(keys.values());
            }
            if relay && let Some(headers) = client_headers {
                secrets.extend(authentication_secrets(headers));
            }
            if relay
                && value.is_object()
                && !contains_secret(&value, &secrets)
                && !has_secret(std::str::from_utf8(&bytes).unwrap_or_default(), &secrets)
            {
                return (
                    Error::Upstream {
                        status,
                        message,
                        retry_after,
                    },
                    Some((Bytes::from(bytes), budget)),
                    transient,
                );
            }
            if let Some(detail) = provider_message(&value) {
                let detail = sanitize(detail.into(), &secrets);
                if !detail.is_empty() {
                    message = detail;
                }
            }
        }
        if !complete {
            upstream::recycle(
                &self.resources,
                stream,
                version,
                self.config.upstream_drain_timeout_ms,
                self.config.upstream_drain_max_bytes,
            );
        }
        (
            Error::Upstream {
                status,
                message,
                retry_after,
            },
            None,
            transient,
        )
    }
}

// Classify machine-readable provider errors before normalizing client errors.
fn temporary_rate_limit(value: &Value) -> bool {
    let code = value.pointer("/error/code").and_then(Value::as_str);
    let kind = value.pointer("/error/type").and_then(Value::as_str);
    matches!(
        code.or(kind),
        Some("rate_limit_exceeded" | "rate_limit_error" | "rateLimitExceeded")
    )
}

fn authentication_secrets(headers: &http::HeaderMap) -> impl Iterator<Item = &str> {
    [
        "authorization",
        "x-api-key",
        "x-goog-api-key",
        "x-restai-upstream-key",
    ]
    .into_iter()
    .flat_map(|name| headers.get_all(name).into_iter())
    .filter_map(|value| value.to_str().ok())
    .map(|value| value.strip_prefix("Bearer ").unwrap_or(value))
}

fn has_secret(text: &str, secrets: &[&str]) -> bool {
    secrets
        .iter()
        .any(|secret| !secret.is_empty() && text.contains(secret))
}

fn contains_secret(value: &Value, secrets: &[&str]) -> bool {
    match value {
        Value::String(text) => has_secret(text, secrets),
        Value::Array(array) => array.iter().any(|item| contains_secret(item, secrets)),
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| has_secret(key, secrets) || contains_secret(item, secrets)),
        _ => false,
    }
}

fn provider_message(value: &Value) -> Option<&str> {
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .or_else(|| value.get("message").and_then(Value::as_str))
        .or_else(|| value.get("detail").and_then(Value::as_str))
        .or_else(|| value.pointer("/detail/message").and_then(Value::as_str))
        .or_else(|| value.pointer("/detail/0/msg").and_then(Value::as_str))
        .or_else(|| value.pointer("/errors/0/message").and_then(Value::as_str))
}

fn sanitize(mut message: String, secrets: &[&str]) -> String {
    // Redact before truncating, otherwise the visible prefix could reveal half a key.
    let mut secrets = secrets.to_vec();
    secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    // Replace all matching spans in one pass so short/overlapping secrets cannot
    // rewrite a redaction marker or expose a suffix of a longer credential.
    let mut hidden = vec![false; message.len()];
    for secret in secrets.into_iter().filter(|secret| !secret.is_empty()) {
        for (start, _) in message.match_indices(secret) {
            hidden[start..start + secret.len()].fill(true);
        }
    }
    let mut redacted = String::new();
    let mut in_secret = false;
    for (start, ch) in message.char_indices() {
        if hidden[start] {
            if !in_secret {
                redacted.push_str(REDACTED);
            }
            in_secret = true;
        } else {
            redacted.push(ch);
            in_secret = false;
        }
    }
    message = redacted;
    // Also hide echoed bearer tokens and common provider key forms not in this request.
    let mut output = String::new();
    let mut bearer = false;
    for word in message.split_whitespace() {
        if !output.is_empty() {
            output.push(' ');
        }
        if bearer
            || ["sk-", "AIza"].iter().any(|prefix| {
                word.match_indices(prefix).any(|(at, _)| {
                    at == 0
                        || !word[..at]
                            .chars()
                            .next_back()
                            .is_some_and(|ch| ch.is_ascii_alphanumeric())
                })
            })
        {
            output.push_str(REDACTED);
            bearer = false;
        } else {
            output.extend(word.chars().filter(|ch| !ch.is_control()));
            bearer = word
                .trim_matches(|ch: char| !ch.is_ascii_alphabetic())
                .eq_ignore_ascii_case("bearer");
        }
    }
    if output.len() > MAX_MESSAGE_BYTES {
        let mut end = MAX_MESSAGE_BYTES;
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        output.truncate(end);
        output.push_str("...");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_message_fields_are_exposed() {
        fn message(body: &[u8]) -> Option<String> {
            let value = serde_json::from_slice(body).ok()?;
            provider_message(&value).map(str::to_owned)
        }
        for body in [
            br#"{"error":{"message":"no credits","metadata":{"raw":"secret"}}}"#.as_slice(),
            br#"{"error":"no credits"}"#,
            br#"{"message":"no credits"}"#,
            br#"{"detail":"no credits"}"#,
            br#"{"detail":{"message":"no credits","input":"private"}}"#,
            br#"{"detail":[{"msg":"no credits","input":"private"}]}"#,
        ] {
            assert_eq!(message(body).as_deref(), Some("no credits"));
        }
        for body in [
            b"private plain text".as_slice(),
            b"<html>secret</html>",
            br#"{"secret":"private"}"#,
            br#"{"error":{"message":42}}"#,
            br#"{"error":{"message":"partial"}"#,
        ] {
            assert!(message(body).is_none());
        }
    }
    #[test]
    fn credentials_are_redacted_before_utf8_safe_truncation() {
        let message = sanitize(
            "No credits for sk-or-test abc-private Bearer other-token\ntry later".into(),
            &["abc-private"],
        );
        assert_eq!(
            message,
            "No credits for [REDACTED] [REDACTED] Bearer [REDACTED] try later"
        );
        let large = sanitize(format!("{}sk-private", "好".repeat(1000)), &["sk-private"]);
        assert!(large.len() <= MAX_MESSAGE_BYTES + 3);
        assert!(!large.contains("sk-private"));
        assert!(!sanitize("\0bad\u{001b}message".into(), &[]).contains('\u{001b}'));
        assert_eq!(
            sanitize("ABCDE ask-again".into(), &["ABCD", "BCDE"]),
            "[REDACTED] ask-again"
        );
        assert_eq!(sanitize("a".into(), &["a"]), "[REDACTED]");
    }
}
