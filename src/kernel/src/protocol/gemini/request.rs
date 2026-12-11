use super::super::request_support::*;
use super::super::{Content, GenerateRequest, Message, OutputFormat};
use crate::json::Array;
use crate::json::Ref;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) fn decode_ref(v: Ref<'_>) -> Result<GenerateRequest> {
    let mut r = base(v);
    allowed(
        v,
        &[
            "model",
            "contents",
            "systemInstruction",
            "generationConfig",
            "tools",
            "toolConfig",
            "stream",
        ],
    )?;
    if let Some(sys) = v.get("systemInstruction") {
        allowed(sys, &["parts", "role"])?;
        r.messages.push(Message {
            role: "system".into(),
            content: gemini_parts(array(sys, "parts")?)?,
        });
    }
    let mut pending: HashMap<String, std::collections::VecDeque<String>> = HashMap::new();
    let mut next_id = 0usize;
    for m in array(v, "contents")? {
        allowed(m, &["role", "parts"])?;
        let role = match m.at("role").as_str().unwrap_or("user") {
            "user" => "user",
            "model" => "assistant",
            _ => return Err(unsupported("Gemini role")),
        };
        let parts = array(m, "parts")?;
        let mut content = gemini_parts(parts)?;
        for (raw, c) in parts.iter().zip(content.iter_mut()) {
            match c {
                Content::ToolCall { id, name, .. } => {
                    if raw.at("functionCall").get("id").is_none() {
                        *id = format!("call_{next_id}");
                        next_id += 1;
                    }
                    pending
                        .entry(name.clone())
                        .or_default()
                        .push_back(id.clone());
                }
                Content::ToolResult {
                    id,
                    name: Some(name),
                    ..
                } if raw.at("functionResponse").get("id").is_none() => {
                    *id = pending
                        .get_mut(name)
                        .and_then(|ids| ids.pop_front())
                        .ok_or_else(|| {
                            Error::Invalid("functionResponse has no matching call".into())
                        })?;
                }
                Content::ToolResult {
                    id,
                    name: Some(name),
                    ..
                } => {
                    if let Some(ids) = pending.get_mut(name) {
                        ids.retain(|candidate| candidate != id);
                    }
                }
                _ => {}
            }
        }
        r.messages.push(Message {
            role: role.into(),
            content,
        });
    }
    if let Some(g) = v.get("generationConfig") {
        allowed(
            g,
            &[
                "maxOutputTokens",
                "temperature",
                "topP",
                "stopSequences",
                "candidateCount",
                "thinkingConfig",
                "responseMimeType",
                "responseSchema",
                "responseJsonSchema",
            ],
        )?;
        if g.get("candidateCount").is_some() && g.at("candidateCount") != 1 {
            return Err(unsupported("candidateCount != 1"));
        }
        r.reasoning = super::super::reasoning::decode(g, "gemini", &["thinkingConfig"])?;
        let old_schema = g.at("responseSchema");
        let json_schema = g.at("responseJsonSchema");
        if !old_schema.is_null() && !json_schema.is_null() {
            return Err(Error::Invalid("specify only one Gemini response schema".into()));
        }
        let schema = if json_schema.is_null() { old_schema } else { json_schema };
        match g.at("responseMimeType").as_str() {
            Some("application/json") if schema.is_null() => r.output_format = Some(OutputFormat::JsonObject),
            Some("application/json") => {
                let mut normalized = schema.to_owned();
                if json_schema.is_null() { normalize_gemini_schema_types(&mut normalized); }
                r.output_format = Some(schema_format(Ref::Compat(&normalized), Ref::Compat(&Value::Null))?);
            }
            None | Some("text/plain") if schema.is_null() => {}
            _ => return Err(unsupported("Gemini response MIME type")),
        }
        r.max_tokens = opt_u64(g, "maxOutputTokens")?;
        r.temperature = opt_f64(g, "temperature")?;
        r.top_p = opt_f64(g, "topP")?;
        if let Some(s) = g.get("stopSequences") {
            r.stop = crate::json::string_vec(s)?;
        }
    }
    if let Some(tools) = v.get("tools") {
        for group in tools
            .as_array()
            .ok_or_else(|| Error::Invalid("tools must be array".into()))?
        {
            allowed(group, &["functionDeclarations"])?;
            for t in array(group, "functionDeclarations")? {
                allowed(t, &["name", "description", "parameters", "parametersJsonSchema"])?;
                let mut definition = tool(t, if t.at("parametersJsonSchema").is_null() { "parameters" } else { "parametersJsonSchema" })?;
                if !t.at("parameters").is_null() && t.at("parametersJsonSchema").is_null() {
                    normalize_gemini_schema_types(&mut definition.parameters);
                }
                r.tools.push(definition);
            }
        }
    }
    if let Some(config) = v.get("toolConfig") {
        allowed(config, &["functionCallingConfig"])?;
        let t = config.at("functionCallingConfig");
        allowed(t, &["mode", "allowedFunctionNames"])?;
        let mode = match t.at("mode").as_str() {
            Some("AUTO") => "auto",
            Some("VALIDATED") => {
                for tool in &mut r.tools {
                    tool.strict = Some(true);
                }
                "auto"
            }
            Some("NONE") => "none",
            Some("ANY") => "required",
            _ => return Err(unsupported("Gemini functionCallingConfig mode")),
        };
        if let Some(names) = t.get("allowedFunctionNames").filter(|_| mode != "none") {
            restrict_tools(&mut r, mode, &crate::json::string_vec(names)?)?;
        } else {
            r.tool_choice = Some(json!(mode));
        }
    }

    validate(r, v)
}

fn normalize_gemini_schema_types(schema: &mut Value) {
    if let Some(schema) = schema.as_object_mut() {
        if let Some(kind) = schema.get_mut("type") {
            if let Some(value) = kind.as_str() {
                *kind = json!(value.to_ascii_lowercase());
            }
        }
        if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            for property in properties.values_mut() { normalize_gemini_schema_types(property); }
        }
        if let Some(items) = schema.get_mut("items") { normalize_gemini_schema_types(items); }
        if let Some(options) = schema.get_mut("anyOf").and_then(Value::as_array_mut) {
            for option in options { normalize_gemini_schema_types(option); }
        }
    }
}

pub(super) fn gemini_parts(parts: Array<'_>) -> Result<Vec<Content>> {
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            allowed(
                p,
                &[
                    "text",
                    "thought",
                    "thoughtSignature",
                    "functionCall",
                    "functionResponse",
                    "inlineData",
                    "fileData",
                ],
            )?;
            if p.get("thought").is_some_and(|b| !b.is_boolean()) {
                return Err(Error::Invalid("thought must be boolean".into()));
            }
            if p.as_object()
                .is_none_or(|o| o.keys().filter(|k| !matches!(*k, "thought" | "thoughtSignature")).count() != 1)
            {
                return Err(Error::Invalid(
                    "Gemini part needs exactly one data field".into(),
                ));
            }
            if p.get("inlineData").is_some() || p.get("fileData").is_some() {
                return super::super::media::decode_gemini(p);
            }
            if p.at("thought").as_bool() == Some(true) {
                return Ok(Content::Reasoning {
                    text: string(p, "text")?,
                    signature: None,
                });
            }
            if let Some(t) = p.get("text") {
                return Ok(Content::Text(
                    t.as_str()
                        .ok_or_else(|| Error::Invalid("text must be string".into()))?
                        .into(),
                ));
            }
            if let Some(f) = p.get("functionCall") {
                allowed(f, &["id", "name", "args"])?;
                return Ok(Content::ToolCall {
                    thought_signature: super::super::model::request::thought_signature(p.at("thoughtSignature"))?,
                    id: f
                        .at("id")
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("call_{i}")),
                    name: string(f, "name")?,
                    arguments: f
                        .get("args")
                        .map(Ref::to_owned)
                        .unwrap_or_else(|| json!({})),
                });
            }
            if let Some(f) = p.get("functionResponse") {
                allowed(f, &["id", "name", "response"])?;
                return Ok(Content::ToolResult {
                    id: f
                        .at("id")
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("call_{i}")),
                    name: Some(string(f, "name")?),
                    result: f.at("response").get("error")
                        .filter(|_| f.at("response").as_object().is_some_and(|output| output.keys().count() == 1))
                        .unwrap_or_else(|| f.at("response")).to_owned(),
                    is_error: f.at("response").get("error").is_some(),
                });
            }
            Err(unsupported("Gemini multimodal parts"))
        })
        .collect()
}

pub(super) fn encode(r: &GenerateRequest) -> Result<Value> {
    let mut v;
    let mut system = Vec::new();
    let mut contents = Vec::new();
    let mut names = HashMap::new();
    for m in &r.messages {
        if m.role == "system" && !contents.is_empty() {
            return Err(unsupported("Gemini GenerateContent cannot preserve an inline system message"));
        }
        let mut parts = Vec::new();
        for c in &m.content {
            parts.push(match c {
                Content::Annotations(_) => continue,
                Content::Reasoning {
                    text,
                    signature: None,
                } => json!({"text":text,"thought":true}),
                Content::Reasoning { .. }
                | Content::RedactedThinking(_)
                | Content::ReasoningDetails(_) => {
                    return Err(unsupported(
                        "opaque reasoning has no lossless Gemini mapping",
                    ));
                }
                Content::Text(t) => json!({"text":t}),
                Content::Media(m) => super::super::media::encode_gemini(m)?,
                Content::Refusal(_) => {
                    return Err(unsupported("Gemini has no matching refusal content part"));
                }
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature,
                } => {
                    names.insert(id.clone(), name.clone());
                    function_call(id, name, arguments, thought_signature.as_deref())
                }
                Content::ToolResult { id, name, result, is_error } => {
                    let name = name
                        .as_ref()
                        .or_else(|| names.get(id))
                        .ok_or_else(|| unsupported("tool result has no matching function name"))?;
                    let result = if *is_error {
                        json!({"error":result})
                    } else if result.is_object() {
                        result.clone()
                    } else {
                        json!({"result":result})
                    };
                    json!({"functionResponse":{"id":id,"name":name,"response":result}})
                }
            });
        }
        if matches!(m.role.as_str(), "system" | "developer") {
            if m.content.iter().any(|c| !matches!(c, Content::Text(_))) {
                return Err(unsupported("non-text system content"));
            }
            system.extend(parts);
        } else {
            let role = if m.role == "assistant" { "model" } else { "user" };
            let mut run = Vec::new();
            let mut had_result = None;
            for part in parts {
                let is_result = part.get("functionResponse").is_some();
                if had_result.is_some_and(|was_result| was_result != is_result) {
                    contents.push(json!({"role":role,"parts":std::mem::take(&mut run)}));
                }
                run.push(part);
                had_result = Some(is_result);
            }
            if !run.is_empty() {
                contents.push(json!({"role":role,"parts":run}));
            }
        }
    }
    v = json!({"contents":contents,"generationConfig":{}});
    if !system.is_empty() {
        v["systemInstruction"] = json!({"parts":system});
    }
    let g = &mut v["generationConfig"];
    if let Some(n) = r.max_tokens {
        g["maxOutputTokens"] = json!(n);
    }
    if let Some(n) = r.temperature {
        g["temperature"] = json!(n);
    }
    if let Some(n) = r.top_p {
        g["topP"] = json!(n);
    }
    if !r.stop.is_empty() {
        g["stopSequences"] = json!(r.stop);
    }
    if let Some(format) = &r.output_format {
        g["responseMimeType"] = json!("application/json");
        if let OutputFormat::JsonSchema { schema, .. } = format {
            g["responseJsonSchema"] = schema.clone();
        }
    }
    if !r.tools.is_empty() {
        if r.parallel_tool_calls == Some(false) {
            return Err(unsupported("Gemini route cannot enforce the requested tool constraints"));
        }
        v["tools"] = json!([{"functionDeclarations":r.tools.iter().map(|t|
            json!({"name":t.name,"description":t.description,"parametersJsonSchema":t.parameters})
        ).collect::<Vec<_>>()}]);
    }
    let strict = r.tools.iter().any(|tool| tool.strict == Some(true));
    if let Some(t) = &r.tool_choice {
        validate_choice(t)?;
        v["toolConfig"] = json!({"functionCallingConfig": match t.as_str() {
            Some("auto") if strict => json!({"mode":"VALIDATED"}),
            Some("auto") => json!({"mode":"AUTO"}),
            Some("none") => json!({"mode":"NONE"}),
            Some("required") => json!({"mode":"ANY"}),
            _ => json!({"mode":"ANY","allowedFunctionNames":[t["function"]["name"]]}),
        }});
    } else if strict {
        v["toolConfig"] = json!({"functionCallingConfig":{"mode":"VALIDATED"}});
    }

    super::super::reasoning::encode(&r.reasoning, "gemini", &mut v)?;
    Ok(v)
}

pub(super) fn function_call(id: &str, name: &str, arguments: &Value, thought_signature: Option<&str>) -> Value {
    let mut part = json!({"functionCall":{"id":id,"name":name,"args":arguments}});
    if let Some(signature) = thought_signature {
        part["thoughtSignature"] = json!(signature);
    }
    part
}
