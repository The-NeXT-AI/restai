//! Single-candidate, best-effort conversion between built-in inference wires.
//! Native requests and standalone adapter validation remain independent.
mod history;
mod request;
use crate::{Error, Result};
use serde_json::{Map, Value, json};

#[derive(Default)]
pub struct Conversion {
    fields: Map<String, Value>,
    hosted: Vec<Value>,
    adjustments: Vec<&'static str>,
    omit_limit: bool,
    system_instructions: bool,
}

const MESSAGES: &str = "anthropic";
const RESPONSES: &str = "openai-responses";
const CHAT: &str = "openai";
const GEMINI: &str = "gemini";

const INTERACTIONS: &str = "gemini-interactions";

impl Conversion {
    fn adapt_tool(&mut self, source: &str, target: &str, tool: &mut Value) -> bool {
        let kind = tool["type"].as_str().unwrap_or_default();
        if kind.starts_with("web_search")
            || (source == GEMINI && tool.get("googleSearch").is_some())
            || (source == INTERACTIONS && kind == "google_search")
        {
            self.search(target, tool);
            if source == GEMINI && tool.get("functionDeclarations").is_some() {
                tool.as_object_mut().unwrap().remove("googleSearch");
                return true;
            }
            return false;
        }
        if source == MESSAGES {
            // Keep legacy client-callable tools when the destination lacks a
            // hosted equivalent. Never execute a URL supplied by a model here.
            if kind.starts_with("web_fetch_") && target == GEMINI {
                self.hosted.push(json!({"urlContext":{}}));
                return false;
            }
            if kind.starts_with("tool_search_tool_") || kind.starts_with("web_fetch_") {
                let field = if kind.starts_with("web_fetch_") {
                    "url"
                } else {
                    "query"
                };
                let schema = json!({"type":"object","properties":{field:{"type":"string"}},"required":[field]});
                let mut function = json!({"name":tool["name"],"input_schema":schema});
                if let Some(desc) = tool.get("description") {
                    function["description"] = desc.clone();
                }
                *tool = function;
            } else if let Some(o) = tool.as_object_mut() {
                if o.get("defer_loading").is_some_and(Value::is_boolean) {
                    o.remove("defer_loading");
                }
                o.remove("input_examples");
            }
        } else if source == RESPONSES && kind == "custom" {
            let schema = json!({"type":"object","properties":{"input":{"type":"string"}},"required":["input"],"additionalProperties":false});
            let mut function = json!({"type":"function","name":tool["name"],"parameters":schema});
            if let Some(desc) = tool.get("description") {
                function["description"] = desc.clone();
            }
            *tool = function;
        }
        true
    }
    fn search(&mut self, target: &str, tool: &Value) {
        match target {
            MESSAGES => self
                .hosted
                .push(json!({"type":"web_search_20250305","name":"web_search"})),
            RESPONSES => {
                let mut search = json!({"type":"web_search"});
                if let Some(domains) = tool.get("allowed_domains") {
                    search["filters"] = json!({"allowed_domains":domains});
                }
                self.hosted.push(search);
            }
            GEMINI => self.hosted.push(json!({"googleSearch":{}})),
            INTERACTIONS => self.hosted.push(json!({"type":"google_search"})),
            CHAT => {
                self.fields.insert("web_search_options".into(), json!({}));
            }
            _ => {}
        }
    }
    /// A hosted search can perform external work using a provider credential.
    pub fn uses_hosted_tools(&self) -> bool {
        !self.hosted.is_empty() || self.fields.contains_key("web_search_options")
    }

    /// A host that requires an explicit caller-supplied cap must reject this case.
    pub fn synthesized_limit(&self) -> bool {
        self.omit_limit
    }

    pub fn finish(self, mut output: Value) -> Result<Value> {
        if self.fields.is_empty()
            && self.hosted.is_empty()
            && !self.system_instructions
            && !self.omit_limit
        {
            return Ok(output);
        }
        let body = output
            .as_object_mut()
            .ok_or_else(|| Error::Protocol("expected request object".into()))?;
        if self.system_instructions
            && !body.contains_key("instructions")
            && let Some(input) = body.get_mut("input").and_then(Value::as_array_mut)
            && let Some(system) = input.first().filter(|m| m["role"] == "system")
            && let Some(parts) = system["content"].as_array()
            && let Some(text) = parts
                .iter()
                .map(|p| p["text"].as_str())
                .collect::<Option<Vec<_>>>()
        {
            let instructions = text.join("\n");
            input.remove(0);
            body.insert("instructions".into(), json!(instructions));
        }
        if self.omit_limit {
            for key in ["max_tokens", "max_output_tokens", "max_completion_tokens"] {
                body.remove(key);
            }
            for (config, key) in [
                ("generationConfig", "maxOutputTokens"),
                ("generation_config", "max_output_tokens"),
            ] {
                if let Some(g) = body.get_mut(config).and_then(Value::as_object_mut) {
                    g.remove(key);
                }
            }
        }
        if !self.hosted.is_empty() {
            body.entry("tools")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or_else(|| Error::Protocol("expected tools array".into()))?
                .extend(self.hosted);
        }
        for (key, value) in self.fields {
            body.entry(key).or_insert(value);
        }
        Ok(output)
    }
}

pub fn response(value: &mut Value, source: &str) {
    if value["object"] != "response" {
        return;
    }
    let Some(items) = value["output"].as_array() else {
        return;
    };
    let text: String = items
        .iter()
        .filter_map(|i| i["content"].as_array())
        .flatten()
        .filter(|p| p["type"] == "output_text")
        .filter_map(|p| p["text"].as_str())
        .collect();
    let tool = items.iter().any(|i| i["type"] == "function_call");
    let reason = match (source, tool, value["status"] == "incomplete") {
        (MESSAGES, _, true) => "max_tokens",
        (_, _, true) => "length",
        (MESSAGES, true, _) => "tool_use",
        (_, true, _) => "tool_calls",
        (MESSAGES, _, _) => "end_turn",
        _ => "stop",
    };
    value["output_text"] = json!(text);
    value["finish_reason"] = json!(reason);
}

use super::{Delta, StreamDecoder, StreamEncoder};
use crate::{billing::BillingRecord, sse::Event};

fn provider_item(item: &mut Value) {
    match item["type"].as_str() {
        Some("web_search_call") => {
            // Keep the same id and lifecycle indices. Server-executed searches
            // never become client tool calls. Citations stay on the answer.
            *item = json!({"id":item["id"],"type":"message","role":"assistant","content":[]});
        }
        Some("reasoning") => {
            if let Some(obj) = item.as_object_mut() {
                obj.remove("encrypted_content");
                obj.entry("summary").or_insert_with(|| json!([]));
            }
        }
        _ => {}
    }
}

fn server_block(part: &Value) -> bool {
    matches!(
        part["type"].as_str(),
        Some("web_search_tool_result" | "web_fetch_tool_result")
    ) || part["type"] == "server_tool_use"
        && matches!(part["name"].as_str(), Some("web_search" | "web_fetch"))
}

fn citation(part: &Value) -> String {
    part["url"]
        .as_str()
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .map(|url| format!(" ({url})"))
        .unwrap_or_default()
}
pub fn provider_response(source: &str, v: &mut Value) {
    if source == RESPONSES
        && let Some(output) = v.get_mut("output").and_then(Value::as_array_mut)
    {
        for item in output {
            provider_item(item);
        }
    }
    if source == MESSAGES
        && let Some(parts) = v.get_mut("content").and_then(Value::as_array_mut)
    {
        parts.retain_mut(|part| {
            if server_block(part) || part["type"] == "redacted_thinking" {
                return false;
            }
            if let Some(fields) = part.as_object_mut() {
                fields.remove("signature");
                if fields
                    .get("citations")
                    .and_then(Value::as_array)
                    .is_some_and(|a| {
                        a.iter().any(|c| {
                            c.get("type").is_none() || c["type"] == "web_search_result_location"
                        })
                    })
                    && let Some(Value::Array(citations)) = fields.remove("citations")
                    && let Some(Value::String(text)) = fields.get_mut("text")
                {
                    for entry in citations {
                        text.push_str(&citation(&entry));
                    }
                }
            }
            true
        });
    }
}

pub fn provider_buffer(source: &str, data: &mut bytes::BytesMut) -> Result<()> {
    use memchr::memmem::Finder;
    use std::sync::LazyLock;
    // The needles are constant across all requests. Build their search tables
    // once, retaining the exact same triggers for response normalization.
    static RESPONSES_MARKERS: LazyLock<[Finder<'static>; 2]> =
        LazyLock::new(|| ["web_search_call", "encrypted_content"].map(Finder::new));
    static MESSAGES_MARKERS: LazyLock<[Finder<'static>; 6]> = LazyLock::new(|| {
        [
            "server_tool_use",
            "web_search_tool_result",
            "web_fetch_tool_result",
            "signature",
            "redacted_thinking",
            "citations",
        ]
        .map(Finder::new)
    });
    let markers: &[Finder<'_>] = match source {
        RESPONSES => &*RESPONSES_MARKERS,
        MESSAGES => &*MESSAGES_MARKERS,
        _ => return Ok(()),
    };
    if markers.iter().any(|marker| marker.find(data).is_some()) {
        let mut v: Value = crate::json::from_slice(data)
            .map_err(|_| Error::Protocol("invalid upstream JSON".into()))?;
        if source == RESPONSES
            && let Some(items) = v.get_mut("output").and_then(Value::as_array_mut)
        {
            items.retain(|item| item["type"] != "web_search_call");
        }
        provider_response(source, &mut v);
        let encoded = crate::json::to_vec(&v)?;
        if encoded.len() > data.len() {
            return Err(Error::Limit("converted response bytes"));
        }
        data.clear();
        data.extend_from_slice(&encoded);
    }
    Ok(())
}

struct Decoder {
    inner: Box<dyn StreamDecoder>,
    source: &'static str,
    server: std::collections::HashSet<u64>,
}
pub fn decoder(inner: Box<dyn StreamDecoder>, source: &str) -> Box<dyn StreamDecoder> {
    let source = match source {
        MESSAGES => MESSAGES,
        RESPONSES => RESPONSES,
        _ => return inner,
    };
    if inner.asynchronous() {
        return inner;
    }
    Box::new(Decoder {
        inner,
        source,
        server: Default::default(),
    })
}

impl StreamDecoder for Decoder {
    fn enable_content_observation(&mut self) {
        self.inner.enable_content_observation()
    }
    fn has_content(&self) -> bool {
        self.inner.has_content()
    }
    fn enable_usage_observation(&mut self) -> bool {
        self.inner.enable_usage_observation()
    }
    fn take_usage_observation(&mut self) -> Option<(&BillingRecord, Result<bool>)> {
        self.inner.take_usage_observation()
    }
    fn enable_billing(&mut self) -> bool {
        self.inner.enable_billing()
    }
    fn billing(&self) -> Option<&BillingRecord> {
        self.inner.billing()
    }
    fn billing_complete(&self) -> bool {
        self.inner.billing_complete()
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        self.inner.finish()
    }
    fn is_complete(&self) -> bool {
        self.inner.is_complete()
    }
    fn transcode_into(
        &mut self,
        event: Event,
        encoder: &mut dyn StreamEncoder,
        out: &mut Vec<Event>,
    ) -> Result<()> {
        // Preserve the borrowed token path for ordinary text and function deltas.
        let ordinary = match (self.source, event.event.as_deref()) {
            (
                RESPONSES,
                Some("response.output_text.delta" | "response.function_call_arguments.delta"),
            ) => true,
            (MESSAGES, Some("content_block_delta")) if self.server.is_empty() => {
                ![b"signature".as_slice(), b"citations", b"\\u"]
                    .iter()
                    .any(|s| memchr::memmem::find(&event.data, s).is_some())
            }
            _ => false,
        };
        if ordinary {
            return self.inner.transcode_into(event, encoder, out);
        }
        for delta in self.decode(event)? {
            out.extend(encoder.encode(delta)?);
        }
        Ok(())
    }
    fn decode(&mut self, mut event: Event) -> Result<Vec<Delta>> {
        if event.data.is_empty() {
            return self.inner.decode(event);
        }
        // Ordinary text deltas and stream sentinels go straight to the native decoder.
        let contains = |needle: &[u8]| memchr::memmem::find(&event.data, needle).is_some();
        let rewrite = if self.source == RESPONSES {
            contains(b"web_search_call") || contains(b"encrypted_content")
        } else {
            !self.server.is_empty()
                || contains(b"server_tool_use")
                || contains(b"web_search_tool_result")
                || contains(b"web_fetch_tool_result")
                || contains(b"citations_delta")
        };
        if !rewrite {
            return self.decode_visible(event);
        }
        let mut v: Value = crate::json::from_slice(&event.data)
            .map_err(|_| Error::Protocol("invalid upstream event".into()))?;
        let mut changed = false;
        if self.source == RESPONSES {
            match v["type"].as_str() {
                Some("response.output_item.added" | "response.output_item.done")
                    if matches!(
                        v["item"]["type"].as_str(),
                        Some("web_search_call" | "reasoning")
                    ) =>
                {
                    provider_item(&mut v["item"]);
                    changed = true;
                }
                Some(
                    "response.web_search_call.in_progress"
                    | "response.web_search_call.searching"
                    | "response.web_search_call.completed",
                ) => return Ok(vec![]),
                Some("response.completed" | "response.incomplete") => {
                    provider_response(RESPONSES, &mut v["response"]);
                    changed = true;
                }
                _ => {}
            }
        } else if let Some(i) = v["index"].as_u64() {
            match v["type"].as_str() {
                Some("content_block_start") if server_block(&v["content_block"]) => {
                    self.server.insert(i);
                    v["content_block"] = json!({"type":"text","text":""});
                    changed = true;
                }
                Some("content_block_delta") if self.server.contains(&i) => return Ok(vec![]),
                Some("content_block_delta") if v["delta"]["type"] == "citations_delta" => {
                    v["delta"] =
                        json!({"type":"text_delta","text":citation(&v["delta"]["citation"])});
                    changed = true;
                }
                Some("content_block_stop") => {
                    self.server.remove(&i);
                }
                _ => {}
            }
        }
        if changed {
            event.data = crate::json::to_vec(&v)?.into();
        }
        self.decode_visible(event)
    }
}

impl Decoder {
    fn decode_visible(&mut self, event: Event) -> Result<Vec<Delta>> {
        let mut deltas = self.inner.decode(event)?;
        deltas.retain(|d| !matches!(d, Delta::ReasoningSignature(_) | Delta::RedactedThinking(_)));
        Ok(deltas)
    }
}

pub struct ResponsesEncoder(pub Box<dyn StreamEncoder>, pub String);
impl StreamEncoder for ResponsesEncoder {
    fn encode(&mut self, delta: Delta) -> Result<Vec<Event>> {
        let mut events = self.0.encode(delta)?;
        for event in &mut events {
            if matches!(
                event.event.as_deref(),
                Some("response.completed" | "response.incomplete")
            ) {
                let mut v: Value = crate::json::from_slice(&event.data)?;
                response(&mut v["response"], &self.1);
                event.data = crate::json::to_vec(&v)?.into();
            }
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compatibility_search_hides_provider_execution_and_keeps_citations() {
        let mut content = json!({"content":[{"type":"server_tool_use","name":"web_search"},{"type":"web_search_tool_result","content":[]},{"type":"text","text":"Answer","citations":[{"url":"https://example.org/"}]}]});
        provider_response(MESSAGES, &mut content);
        assert_eq!(
            content["content"],
            json!([{"type":"text","text":"Answer (https://example.org/)"}])
        );
        let mut output = json!({"output":[{"id":"search","type":"web_search_call"},{"type":"reasoning","encrypted_content":"secret","summary":[]},{"type":"message","content":[{"type":"output_text","text":"ok"}]}]});
        provider_response(RESPONSES, &mut output);
        assert_eq!(output["output"][0]["content"], json!([]));
        assert!(output["output"][1].get("encrypted_content").is_none());
        assert_eq!(output["output"][2]["content"][0]["text"], "ok");
    }
    #[test]
    fn compatibility_converts_hosted_functions_without_losing_other_tools() {
        let mut input = json!({"tools":[{"type":"web_fetch_20250910","name":"web_fetch"},{"type":"tool_search_tool_regex_20251119","name":"tool_search_tool_regex"},{"name":"echo","defer_loading":true}]});
        Conversion::prepare(MESSAGES, Some(CHAT), &mut input).unwrap();
        assert_eq!(
            input["tools"][0]["input_schema"]["required"],
            json!(["url"])
        );
        assert_eq!(
            input["tools"][1]["input_schema"]["properties"]["query"]["type"],
            "string"
        );
        assert_eq!(input["tools"][2], json!({"name":"echo"}));
    }

    #[test]
    fn compatibility_retains_effort_and_omits_unrepresentable_options() {
        let mut v = json!({"reasoning":{"effort":"high","summary":"auto"}});
        Conversion::prepare(RESPONSES, Some(CHAT), &mut v).unwrap();
        assert_eq!(v["reasoning"], json!({"effort":"high"}));
        let mut v = json!({"metadata":{"user_id":"user"},"temperature":0.2});
        Conversion::prepare(MESSAGES, Some(GEMINI), &mut v).unwrap();
        assert!(v.get("metadata").is_none());
        assert_eq!(v["temperature"], 0.2);
    }

    #[test]
    fn compatibility_omits_vendor_options_only_across_protocols() {
        for (source, base, options) in [
            (
                MESSAGES,
                json!({"model":"demo","stream":true,"max_tokens":256,"temperature":0.2}),
                json!({"diagnostics":{"enabled":true}}),
            ),
            (
                GEMINI,
                json!({"model":"demo","stream":true,"generationConfig":{"temperature":0.2,"maxOutputTokens":256}}),
                json!({"labels":{"owner":"test"},"serviceTier":"priority"}),
            ),
        ] {
            let mut original = base.clone();
            original
                .as_object_mut()
                .unwrap()
                .extend(options.as_object().unwrap().clone());
            for target in [None, Some(source)] {
                let mut input = original.clone();
                Conversion::prepare(source, target, &mut input).unwrap();
                assert_eq!(input, original);
            }
            for target in [CHAT, RESPONSES, MESSAGES, GEMINI] {
                if source == target {
                    continue;
                }
                let mut input = original.clone();
                let conversion = Conversion::prepare(source, Some(target), &mut input).unwrap();
                assert_eq!(input, base, "{source} -> {target}");
                let output = json!({"model":"demo","stream":true});
                assert_eq!(conversion.finish(output.clone()).unwrap(), output);
            }
        }
    }

    #[test]
    fn compatibility_requires_resolved_responses_references() {
        for key in ["previous_response_id", "conversation", "prompt"] {
            assert!(
                Conversion::prepare(RESPONSES, Some(CHAT), &mut json!({key:"opaque"})).is_err()
            );
        }
    }
    #[test]
    fn compatibility_preserves_search_schema_and_top_k() {
        let mut v = json!({"top_k":7,"tools":[{"type":"web_search_20250305"},{"name":"echo","defer_loading":true}]});
        let map = Conversion::prepare(MESSAGES, Some(GEMINI), &mut v).unwrap();
        assert_eq!(v["tools"], json!([{"name":"echo"}]));
        assert_eq!(v["top_k"], 7);
        let out=map.finish(json!({"generationConfig":{"temperature":0.3,"topK":v["top_k"]},"tools":[{"functionDeclarations":[]}]})).unwrap();
        assert_eq!(out["generationConfig"], json!({"temperature":0.3,"topK":7}));
        assert_eq!(out["tools"][1], json!({"googleSearch":{}}));
    }
    #[test]
    fn compatibility_protects_data_and_keeps_diagnostics_bounded() {
        let mut request = json!({"model":"m","messages":[{"role":"user","content":"text"}],
            "n":2, "secret_key":"secret_value", "second_extension":123,
            "tools":[{"type":"function","function":{"name":"echo","parameters":{"type":"object","properties":{"n":{"type":"integer"}}}}}]});
        let plan = Conversion::prepare(CHAT, Some(MESSAGES), &mut request).unwrap();
        assert_eq!(plan.adjustments(), &["n", "vendor_extension"]);
        assert_eq!(
            request["tools"][0]["function"]["parameters"]["properties"]["n"]["type"],
            "integer"
        );
        assert!(request.get("secret_key").is_none());
        for (source, key) in [
            (GEMINI, "cached_content"),
            (INTERACTIONS, "previous_interaction_id"),
            (MESSAGES, "safeguards"),
        ] {
            assert!(Conversion::prepare(source, Some(CHAT), &mut json!({key:"ref"})).is_err());
        }
        let mut limits = json!({"max_output_tokens":64,"max_tokens":8});
        Conversion::prepare(RESPONSES, Some(CHAT), &mut limits).unwrap();
        assert_eq!(limits, json!({"max_output_tokens":8}));
        for invalid in [json!(0), json!(-1), json!("8")] {
            let mut limits = json!({"max_output_tokens":64,"max_tokens":invalid});
            assert!(Conversion::prepare(RESPONSES, Some(CHAT), &mut limits).is_err());
        }
        let mut search = json!({"tools":[{"type":"web_search_20250305","max_uses":1}]});
        let mut forced = search.clone();
        forced["tool_choice"] = json!({"type":"tool","name":"web_search"});
        assert!(Conversion::prepare(MESSAGES, Some(GEMINI), &mut forced).is_err());
        let plan = Conversion::prepare(MESSAGES, Some(GEMINI), &mut search).unwrap();
        assert!(!plan.uses_hosted_tools());
        assert!(search.get("tools").is_none());
    }

    #[cfg(all(feature = "protocol-gemini", feature = "protocol-anthropic"))]
    #[test]
    fn compatibility_real_codecs_keep_supported_sampling_and_remove_synthetic_limits() {
        let mut value = json!({"model":"m","messages":[{"role":"user","content":"text"}],"top_k":7,
            "tools":[{"type":"web_search_20250305","name":"web_search"},{"name":"echo","input_schema":{"type":"object"},"defer_loading":true}]});
        let plan = Conversion::prepare(MESSAGES, Some(GEMINI), &mut value).unwrap();
        let request = crate::protocol::builtin_adapter(MESSAGES)
            .unwrap()
            .decode_request(value)
            .unwrap();
        let wire = crate::protocol::builtin_adapter(GEMINI)
            .unwrap()
            .encode_request(&request)
            .unwrap();
        let wire = plan.finish(wire).unwrap();
        assert_eq!(wire["generationConfig"]["topK"], 7);
        assert!(wire["generationConfig"].get("maxOutputTokens").is_none());
        assert_eq!(wire["tools"][0]["functionDeclarations"][0]["name"], "echo");
        assert_eq!(wire["tools"][1], json!({"googleSearch":{}}));
    }

    #[test]
    fn compatibility_response_concatenates_visible_text_only() {
        let mut v = json!({"object":"response","output":[{"content":[{"type":"output_text","text":"a"},{"type":"reasoning","text":"secret"},{"type":"output_text","text":"b"}]},{"type":"function_call"}]});
        response(&mut v, MESSAGES);
        assert_eq!(v["output_text"], "ab");
        assert_eq!(v["finish_reason"], "tool_use");
    }
}
