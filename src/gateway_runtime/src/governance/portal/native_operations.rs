//! Closed, synchronous v3 text operations. The public model selects a fixed
//! endpoint. It never supplies a host, project, AWS region or bearer token.
use super::*;
use crate::kernel::billing::metering::Measurement;
use serde_json::Value;

fn unique(bytes: &[u8]) -> Result<Value> {
    crate::json::with_slice(bytes, |v| {
        crate::json::validate_unique(v)?;
        Ok(v.to_owned())
    })
}
fn text_parts(v: &Value) -> bool {
    v.as_array().is_some_and(|a| {
        !a.is_empty()
            && a.iter().all(|p| {
                p.as_object()
                    .is_some_and(|o| o.len() == 1 && p["text"].is_string())
            })
    })
}
pub(super) fn validate(protocol: &str, bytes: &[u8], output: u64) -> Result<()> {
    let v = unique(bytes)?;
    let only = |keys: &[&str]| {
        v.as_object()
            .is_some_and(|o| o.keys().all(|k| keys.contains(&k.as_str())))
    };
    let bound = |n: &Value| n.as_u64().is_some_and(|n| n > 0 && n <= output);
    let one = |n: Option<&Value>| n.is_none_or(|x| x.as_u64() == Some(1));
    let good = v.get("stream").is_none_or(|b| b == false)
        && match protocol {
            "openai-completions" => {
                v["prompt"].is_string()
                    && bound(&v["max_tokens"])
                    && one(v.get("n"))
                    && one(v.get("best_of"))
            }
            "openai-moderations" => {
                only(&["model", "input"])
                    && (v["input"].is_string()
                        || v["input"]
                            .as_array()
                            .is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_string)))
            }
            "bedrock-converse" => {
                only(&[
                    "model",
                    "messages",
                    "system",
                    "inferenceConfig",
                    "requestMetadata",
                ]) && v["messages"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty() && a.iter().all(|m| text_parts(&m["content"])))
                    && v.get("system").is_none_or(text_parts)
                    && bound(&v["inferenceConfig"]["maxTokens"])
            }
            "vertex-generate" => {
                only(&[
                    "model",
                    "contents",
                    "generationConfig",
                    "systemInstruction",
                    "safetySettings",
                ]) && v["contents"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty() && a.iter().all(|m| text_parts(&m["parts"])))
                    && v.get("systemInstruction")
                        .is_none_or(|s| text_parts(&s["parts"]))
                    && bound(&v["generationConfig"]["maxOutputTokens"])
                    && one(v["generationConfig"].get("candidateCount"))
                    && v["generationConfig"]
                        .get("responseModalities")
                        .is_none_or(|m| m == &serde_json::json!(["TEXT"]))
            }
            _ => false,
        };
    if good {
        Ok(())
    } else {
        Err(policy(
            http::StatusCode::BAD_REQUEST,
            "unsupported_funded_request",
        ))
    }
}

pub(super) fn measure(protocol: &str, bytes: &[u8]) -> Result<Option<Vec<Measurement>>> {
    let v = unique(bytes)?;
    let mut record = BillingRecord::default();
    match protocol {
        "openai-moderations" => {
            if !v["id"].as_str().is_some_and(|s| !s.is_empty())
                || !v["results"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty() && a.iter().all(|r| r["flagged"].is_boolean()))
            {
                return Ok(None);
            }
            return Ok(Some(vec![Measurement {
                meter: "moderation.requests".into(),
                quantity: Some("1".into()),
                unit: "request".into(),
                asset: "request".into(),
                dimensions: Default::default(),
                source: "provider".into(),
                evidence: "provider:moderation-result".into(),
            }]));
        }
        "bedrock-converse" => {
            let u = &v["usage"];
            let (Some(i), Some(o), Some(n)) = (
                u["inputTokens"].as_u64(),
                u["outputTokens"].as_u64(),
                u["totalTokens"].as_u64(),
            ) else {
                return Ok(None);
            };
            if i.checked_add(o) != Some(n)
                || !u.as_object().is_some_and(|fields| {
                    fields.iter().all(|(k, v)| {
                        matches!(k.as_str(), "inputTokens" | "outputTokens" | "totalTokens")
                            || v.as_u64() == Some(0)
                    })
                })
            {
                return Ok(None);
            }
            record.input_tokens = Some(i);
            record.output_tokens = Some(o);
        }
        "vertex-generate" => record.observe("gemini", bytes)?,
        "openai-completions" => {
            let u = &v["usage"];
            if let Some(total) = u.get("total_tokens") {
                let (Some(i), Some(o), Some(n)) = (
                    u["prompt_tokens"].as_u64(),
                    u["completion_tokens"].as_u64(),
                    total.as_u64(),
                ) else {
                    return Ok(None);
                };
                if i.checked_add(o) != Some(n) {
                    return Ok(None);
                }
            }
            record.observe("openai", bytes)?;
        }
        _ => return Ok(None),
    }
    crate::billing::rating::aggregate_text(&record)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cloud_input_bounds_and_ambiguous_evidence() {
        assert!(
            validate(
                "bedrock-converse",
                br#"{"messages":[{"content":[{"text":"x"}]}],"inferenceConfig":{"maxTokens":4}}"#,
                3
            )
            .is_err()
        );
        assert!(validate("vertex-generate",br#"{"contents":[{"parts":[{"fileData":{}}]}],"generationConfig":{"maxOutputTokens":1}}"#,3).is_err());
        assert!(
            measure(
                "bedrock-converse",
                br#"{"usage":{"inputTokens":2,"outputTokens":1,"totalTokens":4}}"#
            )
            .unwrap()
            .is_none()
        );
        assert!(
            measure("openai-moderations", br#"{"id":"i","results":[]}"#)
                .unwrap()
                .is_none()
        );
        assert!(measure("openai-completions", br#"{"usage":{},"usage":{}}"#).is_err());
    }
}
