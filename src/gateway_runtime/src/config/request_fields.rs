//! Opt-in extension-field forwarding and removal for converted JSON requests.
use super::Config;
use crate::{Error, Result, plugin::Registry};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;

/// Match one entry route by its exact `path`. Empty lists are the strict default.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RequestFieldPolicy {
    /// Top-level keys copied unchanged to the encoded upstream JSON object.
    pub forward: Vec<String>,
    /// Slash-separated object paths. `*` traverses array elements only.
    pub drop: Vec<String>,
}

// These fields can affect decisions made outside of the conversion or select
// independently interpreted execution modes, not just provider JSON syntax.
const CONTROLS: &[&str] = &[
    "_restai",
    "model",
    "agent",
    "safeguards",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "max_output_tokens",
    "generation_config",
    "generationConfig",
];
const RESERVED_FORWARD: &[&str] = &[
    "messages",
    "input",
    "contents",
    "system",
    "system_instruction",
    "systemInstruction",
    "instructions",
    "tools",
    "tool_choice",
    "tool_config",
    "toolConfig",
    "functions",
    "function_call",
    "n",
    "candidate_count",
    "candidateCount",
    "store",
    "background",
    "previous_response_id",
    "previous_interaction_id",
    "conversation",
    "cachedContent",
];

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

pub(crate) struct Prepared {
    forward: Vec<String>,
    drop: Vec<Vec<String>>,
}

impl RequestFieldPolicy {
    pub(crate) fn prepare(&self) -> Result<Option<Prepared>> {
        if self.forward.is_empty() && self.drop.is_empty() {
            return Ok(None);
        }
        if self.forward.len() > 32 || self.drop.len() > 32 {
            return Err(Error::Config(
                "request_fields allows at most 32 rules per list".into(),
            ));
        }
        let mut forward = HashSet::new();
        for key in &self.forward {
            if !valid_key(key)
                || CONTROLS.contains(&key.as_str())
                || RESERVED_FORWARD.contains(&key.as_str())
            {
                return Err(Error::Config(format!(
                    "invalid or reserved request_fields.forward key: {key}"
                )));
            }
            if !forward.insert(key.as_str()) {
                return Err(Error::Config(format!(
                    "duplicate request_fields.forward key: {key}"
                )));
            }
        }
        let mut drop = Vec::with_capacity(self.drop.len());
        let mut seen = HashSet::new();
        for path in &self.drop {
            let parts: Vec<_> = path.strip_prefix('/').unwrap_or("").split('/').collect();
            if path.len() > 256
                || parts.len() > 8
                || parts[0] == "*"
                || parts.last() == Some(&"*")
                || parts.iter().any(|part| *part != "*" && !valid_key(part))
                || CONTROLS.contains(&parts[0])
                || parts == ["tools", "*", "defer_loading"]
            {
                return Err(Error::Config(format!(
                    "invalid or reserved request_fields.drop path: {path}"
                )));
            }
            if !seen.insert(path) || forward.contains(parts[0]) {
                return Err(Error::Config(format!(
                    "duplicate or conflicting request_fields rule: {path}"
                )));
            }
            drop.push(parts.into_iter().map(str::to_owned).collect());
        }
        Ok(Some(Prepared {
            forward: self.forward.clone(),
            drop,
        }))
    }
}

pub(crate) fn inference_protocol(protocol: &str) -> bool {
    matches!(
        protocol,
        "openai" | "openai-responses" | "anthropic" | "gemini" | "gemini-interactions"
    )
}

pub(super) fn validate(config: &Config, registry: &Registry) -> Result<()> {
    for (path, policy) in &config.request_fields {
        let route = config
            .routes
            .iter()
            .find(|route| route.path == *path)
            .ok_or_else(|| {
                Error::Config(format!("request_fields references unknown route: {path}"))
            })?;
        if policy.prepare()?.is_none() {
            continue;
        }
        let client = registry.adapter(&route.client_protocol)?;
        let upstream = registry.adapter(&route.upstream_protocol)?;
        if !inference_protocol(&route.client_protocol)
            || !inference_protocol(&route.upstream_protocol)
            || route.client_protocol == route.upstream_protocol
            || client.builtin_protocol().is_none()
            || upstream.builtin_protocol().is_none()
            || client.asynchronous()
            || upstream.asynchronous()
            || client.operation().is_some()
            || upstream.operation().is_some()
            || route.byok
            || route.portal_models
            || config
                .routing
                .models
                .iter()
                .any(|model| model.path == *path)
            || config.access.is_some()
            || config.portal.is_some()
            || registry.server_tools().is_some()
        {
            return Err(Error::Config(format!(
                "request_fields requires a fixed built-in cross-protocol inference route without BYOK, access, portal or server tools: {path}"
            )));
        }
    }
    Ok(())
}

fn drop_path(value: &mut Value, path: &[String]) {
    match path {
        [key] => {
            if let Some(object) = value.as_object_mut() {
                object.remove(key);
            }
        }
        [key, rest @ ..] if key == "*" => {
            if let Some(array) = value.as_array_mut() {
                for item in array {
                    drop_path(item, rest);
                }
            }
        }
        [key, rest @ ..] => {
            if let Some(child) = value.get_mut(key) {
                drop_path(child, rest);
            }
        }
        [] => {}
    }
}

impl Prepared {
    pub(crate) fn extract(&self, input: &mut Value) -> Result<Map<String, Value>> {
        if !input.is_object() {
            return Err(Error::Invalid("request JSON must be object".into()));
        }
        for path in &self.drop {
            drop_path(input, path);
        }
        let object = input.as_object_mut().expect("checked request object");
        Ok(self
            .forward
            .iter()
            .filter_map(|key| object.remove(key).map(|value| (key.clone(), value)))
            .collect())
    }
}
