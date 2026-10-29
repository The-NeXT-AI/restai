use super::super::request_support::*;
use super::super::{Content, GenerateRequest, Message};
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
            ],
        )?;
        if g.get("candidateCount").is_some() && g.at("candidateCount") != 1 {
            return Err(unsupported("candidateCount != 1"));
        }
        r.reasoning = super::super::reasoning::decode(g, "gemini", &["thinkingConfig"])?;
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
                allowed(t, &["name", "description", "parameters"])?;
                r.tools.push(tool(t, "parameters")?);
            }
        }
    }
    if let Some(config) = v.get("toolConfig") {
        allowed(config, &["functionCallingConfig"])?;
        let t = config.at("functionCallingConfig");
        allowed(t, &["mode", "allowedFunctionNames"])?;
        r.tool_choice = Some(match t.at("mode").as_str() {
            Some("AUTO") => json!("auto"),
            Some("NONE") => json!("none"),
            Some("ANY") => {
                if let Some(names) = t.get("allowedFunctionNames") {
                    let names = names.as_array().ok_or_else(|| {
                        Error::Invalid("allowedFunctionNames must be array".into())
                    })?;
                    if names.len() != 1 {
                        return Err(unsupported("multiple allowedFunctionNames"));
                    }
                    json!({"type":"function","function":{"name":names.get(0).expect("one function name")}})
                } else {
                    json!("required")
                }
            }
            _ => return Err(unsupported("Gemini functionCallingConfig mode")),
        });
    }

    validate(r, v)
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
                .is_none_or(|o| o.keys().filter(|k| *k != "thought").count() != 1)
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
                    result: f.at("response").to_owned(),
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
        let mut parts = Vec::new();
        for c in &m.content {
            parts.push(match c {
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
                } => {
                    names.insert(id.clone(), name.clone());
                    json!({"functionCall":{"id":id,"name":name,"args":arguments}})
                }
                Content::ToolResult { id, name, result } => {
                    let name = name
                        .as_ref()
                        .or_else(|| names.get(id))
                        .ok_or_else(|| unsupported("tool result has no matching function name"))?;
                    let result = if result.is_object() {
                        result.clone()
                    } else {
                        json!({"result":result})
                    };
                    json!({"functionResponse":{"id":id,"name":name,"response":result}})
                }
            });
        }
        if m.role == "system" {
            if m.content.iter().any(|c| !matches!(c, Content::Text(_))) {
                return Err(unsupported("non-text system content"));
            }
            system.extend(parts);
        } else {
            contents
                .push(json!({"role":if m.role=="assistant"{"model"}else{"user"},"parts":parts}));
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
    if !r.tools.is_empty() {
        v["tools"] = json!([{"functionDeclarations":r.tools.iter().map(|t|json!({"name":t.name,"description":t.description,"parameters":t.parameters})).collect::<Vec<_>>()}]);
    }
    if let Some(t) = &r.tool_choice {
        validate_choice(t)?;
        v["toolConfig"] = json!({"functionCallingConfig":match t.as_str() {
            Some("auto") => json!({"mode":"AUTO"}), Some("none") => json!({"mode":"NONE"}), Some("required") => json!({"mode":"ANY"}),
            _ => json!({"mode":"ANY","allowedFunctionNames":[t["function"]["name"]]}),
        }});
    }

    super::super::reasoning::encode(&r.reasoning, "gemini", &mut v)?;
    Ok(v)
}
