//! Validation shared by completed JSON responses (no per-token allocations).
use super::{Completion, Content};
use crate::{Error, Result};
pub(super) fn validate(completion: Completion) -> Result<Completion> {
    for part in &completion.content {
        if let Content::ToolCall { arguments, .. } = part
            && !arguments.is_object()
        {
            return Err(Error::Protocol("tool arguments must be object".into()));
        }
    }
    Ok(completion)
}

#[cfg(feature = "protocol-openai")]
pub(super) fn token_probs(raw: crate::json::Ref<'_>) -> Result<Vec<serde_json::Value>> {
    use crate::json::Ref;
    fn invalid() -> Error {
        Error::Protocol("invalid token log probabilities".into())
    }
    fn token(t: Ref<'_>) -> Result<()> {
        if !t.at("token").is_string()
            || t.at("logprob").as_f64().is_none()
            || t.get("bytes").is_some_and(|b| {
                !b.is_null()
                    && b.as_array()
                        .is_none_or(|a| a.iter().any(|n| n.as_u64().is_none_or(|n| n > 255)))
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let entries = raw.as_array().ok_or_else(invalid)?;
    let mut result = Vec::with_capacity(entries.len());
    for t in entries {
        token(t)?;
        if let Some(top) = t.get("top_logprobs").filter(|a| !a.is_null()) {
            for alt in top
                .as_array()
                .filter(|a| a.len() <= 20)
                .ok_or_else(invalid)?
            {
                token(alt)?;
            }
        }
        result.push(t.to_owned());
    }
    Ok(result)
}

#[cfg(feature = "protocol-openai")]
pub(super) fn chat_probs(choice: crate::json::Ref<'_>) -> Result<Vec<serde_json::Value>> {
    let raw = choice.at("logprobs");
    if !raw.is_null() && !raw.is_object() {
        return Err(Error::Protocol("Chat logprobs must be an object".into()));
    }
    if !token_probs(raw.at("refusal"))?.is_empty() {
        return Err(Error::Unsupported(
            "refusal token probabilities require Chat".into(),
        ));
    }
    token_probs(raw.at("content"))
}

#[cfg(feature = "protocol-openai")]
pub(super) fn with_probs(content: Content, logprobs: Vec<serde_json::Value>) -> Result<Content> {
    if logprobs.is_empty() {
        return Ok(content);
    }
    if let Content::Text(text) = content {
        Ok(Content::TextWithLogprobs { text, logprobs })
    } else {
        Err(Error::Protocol(
            "log probabilities without output text".into(),
        ))
    }
}
