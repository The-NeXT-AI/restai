use super::*;
use crate::protocol::{GenerateRequest, request_fields as fields};

type Object = Map<String, Value>;

fn google(name: &str) -> bool {
    matches!(name, GEMINI | INTERACTIONS)
}

fn openai(name: &str) -> bool {
    matches!(name, CHAT | RESPONSES)
}

impl Conversion {
    pub fn supports(source: &str, target: &str) -> bool {
        let known = |p| matches!(p, MESSAGES | CHAT | RESPONSES | GEMINI | INTERACTIONS);
        source != target && known(source) && known(target)
    }

    /// Static names only. Do not log arbitrary JSON keys, identifiers or values.
    pub fn adjustments(&self) -> &[&'static str] {
        &self.adjustments
    }

    fn note(&mut self, key: &'static str) {
        if !self.adjustments.contains(&key) {
            self.adjustments.push(key);
        }
    }

    pub(super) fn omit(&mut self, obj: &mut Object, keys: &[&'static str]) {
        for key in keys {
            if obj.remove(*key).is_some() {
                self.note(key);
            }
        }
    }

    fn project(&mut self, obj: &mut Object, known: &[&str]) {
        obj.retain(|key, _| {
            let keep = known.contains(&key.as_str());
            if !keep {
                self.note("vendor_extension");
            }
            keep
        });
    }

    pub fn prepare(source: &str, target: Option<&str>, input: &mut Value) -> Result<Self> {
        let mut plan = Self::default();
        let Some(target) = target.filter(|t| Self::supports(source, t)) else {
            return Ok(plan);
        };
        if source == GEMINI {
            super::super::normalize_generate_content(input)?;
        }
        let Some(body) = input.as_object_mut() else {
            return Ok(plan);
        };
        if source == CHAT && target == MESSAGES && super::super::request_support::plain_chat(body) {
            return Ok(plan);
        }
        if body
            .get("safeguards")
            .is_some_and(|v| v == false || v == &json!({"enabled":false}))
        {
            plan.omit(body, &["safeguards"]);
        }
        // Unresolved input, permission checks and execution modes are not hints.
        for key in [
            "previous_response_id",
            "previous_interaction_id",
            "conversation",
            "prompt",
            "cachedContent",
            "continuationToken",
            "continuation_token",
            "environment",
            "environment_id",
            "agent_config",
            "webhook_config",
            "agent",
            "safeguards",
        ] {
            if body.get(key).is_some_and(|v| !v.is_null()) {
                return Err(Error::Invalid(format!(
                    "{key} requires the native endpoint or a host resolver"
                )));
            }
        }
        plan.normalize_limit(source, body)?;
        plan.optional_controls(source, target, body);
        plan.history(source, body);
        let keys = match source {
            CHAT | RESPONSES => {
                plan.openai(source, target, body)?;
                if source == CHAT {
                    fields::CHAT
                } else {
                    fields::RESPONSES
                }
            }
            MESSAGES => {
                plan.messages(target, body)?;
                fields::MESSAGES
            }
            GEMINI | INTERACTIONS => {
                plan.google(source, target, body);
                if source == GEMINI {
                    fields::GEMINI
                } else {
                    fields::INTERACTIONS
                }
            }
            _ => unreachable!(),
        };
        if let Some(options) = body.get_mut("output_config").and_then(Value::as_object_mut) {
            plan.project(options, &["effort", "format"]);
        }
        if let Some(thinking) = body.get_mut("thinking").and_then(Value::as_object_mut) {
            plan.project(
                thinking,
                &["type", "budget_tokens", "display", "keep", "clear_thinking"],
            );
            plan.omit(thinking, &["keep", "clear_thinking"]);
            if matches!(
                thinking.get("display").and_then(Value::as_str),
                Some("titles" | "updates")
            ) {
                plan.omit(thinking, &["display"]);
            }
        }
        let choice = match source {
            GEMINI => body
                .get("toolConfig")
                .map(|v| &v["functionCallingConfig"]["mode"]),
            INTERACTIONS => body.get("generation_config").map(|v| &v["tool_choice"]),
            _ => body.get("tool_choice"),
        };
        let mode = choice.and_then(|v| v.as_str().or_else(|| v["type"].as_str()));
        let disabled = matches!(mode, Some("none" | "NONE"));
        let optional = disabled
            || choice.is_none_or(Value::is_null)
            || matches!(mode, Some("auto" | "AUTO" | "MODE_UNSPECIFIED"));
        if body
            .get("mcp_servers")
            .is_some_and(|v| !v.is_null() && !v.as_array().is_some_and(Vec::is_empty))
        {
            if !optional {
                return Err(Error::Invalid(
                    "forced MCP tools require a native endpoint".into(),
                ));
            }
            plan.omit(body, &["mcp_servers"]);
        }
        let limited = body.get("max_tool_calls").is_some_and(|v| !v.is_null());
        if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
            let restricted = |tool: &Value| {
                let search = tool["type"].as_str().is_some_and(|t| {
                    t.starts_with("web_search")
                        || t.starts_with("web_fetch_")
                        || t == "google_search"
                }) || tool.get("googleSearch").is_some();
                search
                    && (limited
                        || [
                            "max_uses",
                            "blocked_domains",
                            "filters",
                            "external_web_access",
                        ]
                        .iter()
                        .any(|key| !tool[key].is_null())
                        || (!tool["allowed_domains"].is_null() && target != RESPONSES)
                        || tool["googleSearch"]
                            .as_object()
                            .is_some_and(|opts| !opts.is_empty()))
            };
            if !optional && tools.iter().any(restricted) {
                return Err(Error::Unsupported(
                    "forced tool restrictions require native execution".into(),
                ));
            }
            tools.retain_mut(|tool| {
                // Do not promote a disabled or restricted hosted tool to a
                // broader one. A Google group can also contain local functions.
                if disabled || restricted(tool) {
                    if source == GEMINI && tool.get("functionDeclarations").is_some() {
                        plan.omit(tool.as_object_mut().unwrap(), &["googleSearch"]);
                    } else if restricted(tool)
                        || tool.get("googleSearch").is_some()
                        || tool["type"]
                            .as_str()
                            .is_some_and(|t| t.starts_with("web_") || t == "google_search")
                    {
                        plan.note("hosted_tool");
                        return false;
                    }
                }
                if !plan.adapt_tool(source, target, tool) {
                    return false;
                }
                let Some(obj) = tool.as_object_mut() else {
                    return true;
                };
                let kind = obj.get("type").and_then(Value::as_str);
                let local = match source {
                    GEMINI => obj.contains_key("functionDeclarations"),
                    MESSAGES => kind.is_none() || kind == Some("custom"),
                    _ => kind == Some("function"),
                };
                if optional && !local {
                    plan.note("hosted_tool");
                    return false;
                }
                if local {
                    plan.omit(
                        obj,
                        &[
                            "cache_control",
                            "defer_loading",
                            "input_examples",
                            "metadata",
                        ],
                    );
                    if let Some(f) = obj.get_mut("function").and_then(Value::as_object_mut) {
                        plan.omit(f, &["defer_loading", "metadata", "input_examples"]);
                    }
                    if source == GEMINI
                        && let Some(decls) = obj
                            .get_mut("functionDeclarations")
                            .and_then(Value::as_array_mut)
                    {
                        for decl in decls.iter_mut().filter_map(Value::as_object_mut) {
                            plan.omit(decl, &["response", "responseJsonSchema", "behavior"]);
                        }
                    }
                }
                true
            });
            if tools.is_empty() {
                body.remove("tools");
            }
        }
        plan.project(body, keys);
        Ok(plan)
    }

    fn optional_controls(&mut self, source: &str, target: &str, body: &mut Object) {
        // A stateless foreground result is usable without creating a provider
        // resource. Never turn on storage, invent an ID or lose referenced input.
        if !body.get("background").is_some_and(|v| v == true) {
            if body.get("store").is_some_and(|v| v == true) {
                body.insert("store".into(), json!(false));
                self.note("store");
            }
            self.omit(body, &["storage_routing", "background_options"]);
        }
        if source == RESPONSES {
            if !body.get("stream").is_some_and(|v| v == true) {
                self.omit(body, &["stream_options"]);
            }
            if let Some(r) = body.get_mut("reasoning").and_then(Value::as_object_mut)
                && r.get("summary").is_some_and(|v| !v.is_null())
            {
                self.omit(r, &["generate_summary"]);
            }
        }
        if source == CHAT {
            Self::text_output(body, "modalities", "text");
            if !body
                .get("modalities")
                .is_some_and(|v| !v.is_null() && v != &json!(["text"]))
            {
                self.omit(body, &["audio"]);
            }
            if body.get("top_logprobs").is_some_and(Value::is_u64) && !body.contains_key("logprobs")
            {
                body.insert("logprobs".into(), json!(true));
            }
            if body.get("logprobs").is_some_and(|v| v == false) {
                self.omit(body, &["top_logprobs"]);
            }
        }
        if openai(source) {
            if body
                .get("top_logprobs")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 20)
            {
                body.insert("top_logprobs".into(), json!(20));
                self.note("top_logprobs");
            }
            if let Some(cache) = body
                .get_mut("prompt_cache_options")
                .and_then(Value::as_object_mut)
            {
                self.project(cache, &["mode", "ttl", "prewarm", "comparison_response_id"]);
            }
        }
        if source == MESSAGES {
            self.omit(body, &["cache_control"]);
            if let Some(system) = body.get_mut("system").and_then(Value::as_array_mut) {
                for part in system.iter_mut().filter_map(Value::as_object_mut) {
                    self.omit(part, &["cache_control", "citations"]);
                }
            }
        }
        if source == GEMINI {
            if let Some(config) = body.get_mut("toolConfig").and_then(Value::as_object_mut) {
                self.omit(
                    config,
                    &[
                        "includeServerSideToolInvocations",
                        "include_server_side_tool_invocations",
                        "retrievalConfig",
                    ],
                );
                if config.is_empty() {
                    body.remove("toolConfig");
                }
            }
            if let Some(g) = body
                .get_mut("generationConfig")
                .and_then(Value::as_object_mut)
            {
                Self::text_output(g, "responseModalities", "TEXT");
                if g.get("responseJsonSchema").is_some_and(|v| !v.is_null()) {
                    self.omit(g, &["responseSchema"]);
                }
                let legacy = g
                    .get("responseJsonSchema")
                    .or_else(|| g.get("responseSchema"))
                    .is_some_and(|v| !v.is_null());
                if let Some(text) = g
                    .get("responseFormat")
                    .filter(|f| f["text"].is_object())
                    .map(|f| &f["text"])
                {
                    if legacy && text["schema"].is_null() {
                        // The legacy decoder also normalizes OpenAPI type names.
                        self.omit(g, &["responseFormat"]);
                        g.insert("responseMimeType".into(), json!("application/json"));
                    } else {
                        self.omit(
                            g,
                            &[
                                "responseModalities",
                                "responseMimeType",
                                "responseJsonSchema",
                                "responseSchema",
                            ],
                        );
                    }
                } else if legacy {
                    g.entry("responseMimeType")
                        .or_insert(json!("application/json"));
                }
            }
        }
        if source == INTERACTIONS {
            Self::text_output(body, "response_modalities", "text");
            if let Some(list) = body.get("response_format").and_then(Value::as_array)
                && list.len() > 1
                && let Some(text) = list.iter().find(|part| part["type"] == "text")
            {
                body.insert("response_format".into(), text.clone());
                self.note("response_format");
            }
            if body.get("response_format").is_some_and(|v| !v.is_null()) {
                self.omit(body, &["response_modalities", "response_mime_type"]);
            }
        }
        if source == CHAT && target != RESPONSES {
            self.omit(body, &["verbosity"]);
        }
    }

    fn text_output(obj: &mut Object, key: &str, text: &str) {
        if let Some(Value::Array(items)) = obj.get_mut(key)
            && items.iter().any(|v| v == text)
        {
            items.clear();
            items.push(json!(text));
        }
    }

    // A common spelling from a different SDK must not bypass an output cap.
    fn normalize_limit(&mut self, source: &str, body: &mut Object) -> Result<()> {
        let mut cap: Option<(&str, u64)> = None;
        let positive = |value: &Value| {
            value.as_u64().filter(|n| *n > 0).ok_or_else(|| {
                Error::Invalid("output token limit must be a positive integer".into())
            })
        };
        for key in [
            "max_tokens",
            "max_completion_tokens",
            "max_output_tokens",
            "maxOutputTokens",
        ] {
            if let Some(value) = body.remove(key).filter(|v| !v.is_null()) {
                let n = positive(&value)?;
                if let Some((_, prev)) = cap {
                    self.note("token_limit");
                    cap = Some((key, prev.min(n)));
                } else {
                    cap = Some((key, n));
                }
            }
        }
        let Some((from, value)) = cap else {
            return Ok(());
        };
        let (obj, key) = match source {
            GEMINI | INTERACTIONS => {
                let (config, key) = if source == GEMINI {
                    ("generationConfig", "maxOutputTokens")
                } else {
                    ("generation_config", "max_output_tokens")
                };
                let obj = body
                    .entry(config)
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or_else(|| Error::Invalid(format!("{config} must be an object")))?;
                (obj, key)
            }
            RESPONSES => (body, "max_output_tokens"),
            CHAT if from == "max_completion_tokens" => (body, from),
            _ => (body, "max_tokens"),
        };
        let n = if let Some(prev) = obj.get(key).filter(|v| !v.is_null()) {
            self.note("token_limit");
            value.min(positive(prev)?)
        } else {
            value
        };
        obj.insert(key.into(), json!(n));
        Ok(())
    }

    fn messages(&mut self, target: &str, body: &mut Object) -> Result<()> {
        self.system_instructions = target == RESPONSES && body.contains_key("system");
        // The source decoder requires a ceiling. A synthesized value is never
        // sent to a target that accepts requests without one.
        if !body.contains_key("max_tokens") {
            self.omit_limit = true;
            body.insert("max_tokens".into(), json!(4096));
        }
        // A small positive manual budget can still express effort. Never
        // raise max_tokens to make room for the source provider's minimum.
        if let Some(budget) = body
            .get("thinking")
            .and_then(|v| v["budget_tokens"].as_u64())
            && budget > 0
            && (budget < 1024
                || body["max_tokens"]
                    .as_u64()
                    .is_some_and(|limit| budget >= limit))
            && body["thinking"]["type"] == "enabled"
        {
            let thinking = body.get_mut("thinking").unwrap().as_object_mut().unwrap();
            self.omit(thinking, &["budget_tokens"]);
            thinking.insert("type".into(), json!("adaptive"));
            if let Some(config) = body
                .entry("output_config")
                .or_insert_with(|| json!({}))
                .as_object_mut()
            {
                config
                    .entry("effort")
                    .or_insert_with(|| json!(super::super::reasoning::effort_for_budget(budget)));
            }
        }
        if target != GEMINI {
            self.omit(body, &["top_k"]);
        }
        self.omit(body, &["diagnostics", "speed"]);
        if body.get("inference_geo").is_some_and(|v| v == "global") {
            self.omit(body, &["inference_geo"]);
        }
        if google(target) {
            self.omit(body, &["metadata"]);
        } else if let Some(metadata) = body.get_mut("metadata").and_then(Value::as_object_mut) {
            self.project(metadata, &["user_id"]);
        }
        if let Some(format) = body.remove("output_format") {
            let config = body.entry("output_config").or_insert_with(|| json!({}));
            let config = config
                .as_object_mut()
                .ok_or_else(|| Error::Invalid("output_config must be an object".into()))?;
            config.entry("format").or_insert(format);
        }
        if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
            messages.retain_mut(|m| {
                if m["role"] == "assistant"
                    && let Some(parts) = m.get_mut("content").and_then(Value::as_array_mut)
                {
                    let before = parts.len();
                    parts.retain_mut(|p| {
                        if p["type"] == "thinking" && p["signature"].is_string() {
                            p.as_object_mut().unwrap().remove("signature");
                            self.note("signature");
                        }
                        p["type"] != "redacted_thinking"
                    });
                    if parts.len() != before {
                        self.note("redacted_thinking");
                        return !parts.is_empty();
                    }
                }
                true
            });
        }
        Ok(())
    }

    fn openai(&mut self, source: &str, target: &str, body: &mut Object) -> Result<()> {
        if let Some(stream) = body
            .get_mut("stream_options")
            .and_then(Value::as_object_mut)
        {
            self.project(
                stream,
                if source == CHAT {
                    &["include_usage", "include_obfuscation"]
                } else {
                    &["include_obfuscation"]
                },
            );
            if stream.is_empty() {
                body.remove("stream_options");
            }
        }
        if !openai(target) {
            if target == MESSAGES {
                if let Some(metadata) = body.get_mut("metadata").and_then(Value::as_object_mut) {
                    self.project(metadata, &["user_id"]);
                }
                if let Some(user) = body.get("user").filter(|u| u.is_string()).cloned()
                    && let Some(metadata) = body
                        .entry("metadata")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                {
                    metadata.entry("user_id").or_insert(user);
                }
            } else {
                self.omit(body, &["metadata"]);
            }
            self.omit(
                body,
                &[
                    "user",
                    "safety_identifier",
                    "prompt_cache_key",
                    "prompt_cache_retention",
                    "prompt_cache_options",
                    "logprobs",
                    "top_logprobs",
                    "include",
                ],
            );
            if body
                .get("service_tier")
                .is_some_and(|v| v != "default" && v != "auto")
            {
                self.omit(body, &["service_tier"]);
            }
        } else if let Some(cache) = body
            .get_mut("prompt_cache_options")
            .and_then(Value::as_object_mut)
        {
            self.omit(cache, &["prewarm", "comparison_response_id"]);
            if cache.get("ttl").is_some_and(|v| v == "12h") {
                self.omit(cache, &["ttl"]);
            }
        }
        if let Some(reasoning) = body.get_mut("reasoning").and_then(Value::as_object_mut) {
            self.project(
                reasoning,
                if source == CHAT {
                    &["effort", "max_tokens", "enabled", "exclude"]
                } else {
                    &["effort", "summary", "generate_summary", "context"]
                },
            );
        }
        if source == CHAT {
            if !google(target)
                || body
                    .get("seed")
                    .and_then(Value::as_i64)
                    .is_some_and(|n| i32::try_from(n).is_err())
            {
                self.omit(body, &["seed"]);
            }
            if target != GEMINI {
                self.omit(body, &["frequency_penalty", "presence_penalty"]);
            }
            if body.get("n").and_then(Value::as_u64).is_some_and(|n| n > 1) {
                self.omit(body, &["n"]);
            }
            self.omit(body, &["prediction", "logit_bias"]);
            if body.get("tool_choice").is_some_and(|v| v == "none") {
                self.omit(body, &["web_search_options"]);
            }
            if let Some(opts) = body.get("web_search_options").filter(|v| v.is_object()) {
                self.search(target, opts);
                body.remove("web_search_options");
            }
            if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
                for message in messages {
                    if !matches!(message["role"].as_str(), Some("function" | "tool"))
                        && let Some(m) = message.as_object_mut()
                    {
                        self.omit(m, &["name"]);
                    }
                }
            }
        } else {
            self.omit(body, &["context_management", "truncation", "image"]);
            if let Some(text) = body.get_mut("text").and_then(Value::as_object_mut) {
                self.project(text, &["format", "verbosity"]);
            }
            if let Some(include) = body.get_mut("include").and_then(Value::as_array_mut) {
                let len = include.len();
                include.retain(|v| v == "message.output_text.logprobs");
                if include.len() != len {
                    self.note("include");
                }
            }
            if let Some(reasoning) = body.get_mut("reasoning").and_then(Value::as_object_mut) {
                self.omit(reasoning, &["context"]);
                if target == CHAT {
                    self.omit(reasoning, &["summary", "generate_summary"]);
                } else {
                    for key in ["summary", "generate_summary"] {
                        if let Some(v) = reasoning.get_mut(key)
                            && matches!(v.as_str(), Some("concise" | "detailed"))
                        {
                            *v = json!("auto");
                            self.note(key);
                        }
                    }
                }
                if reasoning.is_empty() {
                    body.remove("reasoning");
                }
            }
            if let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) {
                items.retain_mut(|item| {
                    if item["type"] == "reasoning" {
                        self.omit(item.as_object_mut().unwrap(), &["encrypted_content"]);
                        if item["summary"].is_null()
                            || item["summary"].as_array().is_some_and(Vec::is_empty)
                        {
                            self.note("empty_reasoning");
                            return false;
                        }
                    }
                    true
                });
            }
        }
        Ok(())
    }

    fn google(&mut self, source: &str, target: &str, body: &mut Object) {
        let gemini = source == GEMINI;
        if !google(target) {
            self.omit(body, &["labels"]);
            let tier = if gemini {
                "serviceTier"
            } else {
                "service_tier"
            };
            if body.get(tier).is_some_and(|v| v != "standard") {
                self.omit(body, &[tier]);
            }
        }
        let key = if gemini {
            "generationConfig"
        } else {
            "generation_config"
        };
        let Some(g) = body.get_mut(key).and_then(Value::as_object_mut) else {
            return;
        };
        if target != CHAT && !google(target) {
            self.omit(g, &["seed"]);
        }
        if !gemini {
            self.project(g, fields::INTERACTIONS_GENERATION);
            if target == GEMINI {
                self.omit(g, &["stream_function_call_arguments"]);
            }
            if target == CHAT && g.get("thinking_summaries").is_some_and(|v| v == "none") {
                self.omit(g, &["thinking_summaries"]);
            }
            return;
        }
        self.project(g, fields::GEMINI_GENERATION);
        if target != MESSAGES {
            self.omit(g, &["topK"]);
        }
        if target != CHAT {
            self.omit(g, &["frequencyPenalty", "presencePenalty"]);
        }
        self.omit(
            g,
            &[
                "responseLogprobs",
                "logprobs",
                "enableEnhancedCivicAnswers",
                "enableAffectiveDialog",
                "mediaResolution",
            ],
        );
        if g.get("candidateCount")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 1)
        {
            self.omit(g, &["candidateCount"]);
        }
        if let Some(thinking) = g.get_mut("thinkingConfig").and_then(Value::as_object_mut) {
            self.project(
                thinking,
                &["thinkingLevel", "thinkingBudget", "includeThoughts"],
            );
            if target == CHAT && thinking.get("includeThoughts").is_some_and(|v| v == false) {
                self.omit(thinking, &["includeThoughts"]);
            }
            if target == INTERACTIONS
                && let Some(n) = thinking.get("thinkingBudget").and_then(Value::as_u64)
            {
                self.omit(thinking, &["thinkingBudget"]);
                if n > 0 {
                    thinking.entry("thinkingLevel").or_insert_with(|| {
                        json!(super::super::reasoning::effort_for_budget(n).to_ascii_uppercase())
                    });
                }
            }
        }
    }

    /// Apply model-dependent choices only after the host has resolved aliases.
    pub fn adapt_request(target: &str, request: &mut GenerateRequest, modern_claude: bool) {
        Self::adapt_history(target, request);
        if target == MESSAGES {
            let model = request.model.rsplit('/').next().unwrap_or_default();
            let sonnet = model == "claude-sonnet-5-6" || model.starts_with("claude-sonnet-5-6-");
            if modern_claude || sonnet {
                request.temperature = None;
                request.top_p = None;
                request.generation_options.top_k = None;
            }
            if sonnet && let Some(choice) = &request.tool_choice {
                // Automatic selection can only see the originally named function.
                if let Some(name) = choice["function"]["name"].as_str()
                    && request.tools.iter().any(|tool| tool.name == name)
                {
                    request.tools.retain(|tool| tool.name == name);
                    request.tool_choice = Some(json!("auto"));
                } else if choice == "required" && !request.tools.is_empty() {
                    request.tool_choice = Some(json!("auto"));
                }
            }
            if let Some(reasoning) = &mut request.reasoning {
                let options = &mut reasoning.options;
                let budget = options["thinking"]["budget_tokens"].as_u64();
                if options.get("thinking").is_some()
                    && (sonnet
                        || budget
                            .is_some_and(|n| n < 1024 || n >= request.max_tokens.unwrap_or(4096)))
                {
                    let mut adaptive = json!({"type":"adaptive"});
                    if let Some(display) = options["thinking"].get("display") {
                        adaptive["display"] = display.clone();
                    }
                    options["thinking"] = adaptive;
                }
                if !sonnet {
                    return;
                }
                if options.get("enable_thinking") == Some(&Value::Bool(false)) {
                    options.as_object_mut().unwrap().remove("enable_thinking");
                }
                if options["reasoning"]["enabled"] == false {
                    options["reasoning"]
                        .as_object_mut()
                        .unwrap()
                        .remove("enabled");
                }
                if options["thinkingConfig"]["thinkingBudget"] == 0 {
                    options["thinkingConfig"]
                        .as_object_mut()
                        .unwrap()
                        .remove("thinkingBudget");
                }
                if options["reasoning_effort"] == "none" {
                    options.as_object_mut().unwrap().remove("reasoning_effort");
                }
                if options["reasoning"]["effort"] == "none" {
                    options["reasoning"]
                        .as_object_mut()
                        .unwrap()
                        .remove("effort");
                }
            }
        }
    }
}
