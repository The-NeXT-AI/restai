//! Bounded provider HTTP error messages, not raw error-body passthrough.
use super::*;

const MAX_BODY_BYTES: usize = 16 * 1024;
const MAX_MESSAGE_BYTES: usize = 2048;
const MAX_READ_MILLIS: u64 = 200;
const REDACTED: &str = "[REDACTED]";

impl PreparedGateway {
    pub(super) async fn upstream_error(
        &self,
        response: transport::UpstreamResponse,
        route: &PreparedRoute,
        credential: Option<&crate::config::Credential>,
    ) -> Error {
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
        let mut message = format!("upstream returned HTTP {}", status.as_u16());
        if complete && let Some(detail) = provider_message(&bytes) {
            let mut secrets = Vec::new();
            if let Some(key) = credential {
                secrets.push(key.key());
            }
            if let Some(key) = &self.gateway_key {
                secrets.push(key.as_str());
            }
            // Redact only authentication header values; protocol/version headers are not secrets.
            for name in [
                "authorization",
                "x-api-key",
                "x-goog-api-key",
                "x-restai-upstream-key",
            ] {
                for value in route.headers.get_all(name) {
                    if let Ok(value) = value.to_str() {
                        secrets.push(value.strip_prefix("Bearer ").unwrap_or(value));
                    }
                }
            }
            let detail = sanitize(detail, &secrets);
            if !detail.is_empty() {
                message = detail;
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
        Error::Upstream {
            status,
            message,
            retry_after,
        }
    }
}

fn provider_message(bytes: &[u8]) -> Option<String> {
    // Error traffic is small; enforce serde_json's nesting limit on untrusted bodies.
    let value: Value = serde_json::from_slice(bytes).ok()?;
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .or_else(|| value.get("message").and_then(Value::as_str))
        .or_else(|| value.get("detail").and_then(Value::as_str))
        .or_else(|| value.pointer("/detail/message").and_then(Value::as_str))
        .or_else(|| value.pointer("/detail/0/msg").and_then(Value::as_str))
        .map(str::to_owned)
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
        for body in [
            br#"{"error":{"message":"no credits","metadata":{"raw":"secret"}}}"#.as_slice(),
            br#"{"error":"no credits"}"#,
            br#"{"message":"no credits"}"#,
            br#"{"detail":"no credits"}"#,
            br#"{"detail":{"message":"no credits","input":"private"}}"#,
            br#"{"detail":[{"msg":"no credits","input":"private"}]}"#,
        ] {
            assert_eq!(provider_message(body).as_deref(), Some("no credits"));
        }
        for body in [
            b"private plain text".as_slice(),
            b"<html>secret</html>",
            br#"{"secret":"private"}"#,
            br#"{"error":{"message":42}}"#,
            br#"{"error":{"message":"partial"}"#,
        ] {
            assert!(provider_message(body).is_none());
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
