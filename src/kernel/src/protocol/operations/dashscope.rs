//! Explicit text-only conversion for DashScope native retrieval endpoints.
//! A multimodal embedding request contains one fused input, never an OpenAI batch.
use super::Operation;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}
fn unsupported(message: &str) -> Error {
    Error::Unsupported(message.into())
}
fn fields(v: &Value, allowed: &[&str]) -> Result<()> {
    if v.as_object()
        .is_none_or(|o| o.keys().any(|k| !allowed.contains(&k.as_str())))
    {
        return Err(unsupported("unmapped DashScope retrieval parameter"));
    }
    Ok(())
}
pub(super) fn request(operation: Operation, v: &Value, model: &str) -> Result<Value> {
    match operation {
        Operation::Embeddings => {
            fields(v, &["model", "input", "encoding_format", "dimensions"])?;
            if v.get("encoding_format").is_some_and(|f| f != "float") {
                return Err(unsupported("DashScope retrieval requires float embeddings"));
            }
            let input = if let Some(s) = v["input"].as_str() {
                s
            } else {
                v["input"].as_array().filter(|a| a.len() == 1).and_then(|a| a[0].as_str())
                    .ok_or_else(|| unsupported("DashScope multimodal embeddings require exactly one text input; no batch fusion"))?
            };
            if input.trim().is_empty() {
                return Err(invalid("embedding text is empty"));
            }
            let mut out = json!({"model":model,"input":{"contents":[{"text":input}]}});
            if let Some(n) = v.get("dimensions") {
                let n = n
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| invalid("embedding dimensions must be positive integer"))?;
                out["parameters"] = json!({"dimension":n});
            }
            Ok(out)
        }
        Operation::Rerank => {
            fields(
                v,
                &["model", "query", "documents", "top_n", "return_documents"],
            )?;
            let query = v["query"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| invalid("rerank query is empty"))?;
            let docs = v["documents"]
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or_else(|| invalid("rerank documents are empty"))?;
            let texts = docs
                .iter()
                .map(|d| {
                    d.as_str()
                        .or_else(|| d["text"].as_str())
                        .map(str::to_owned)
                        .ok_or_else(|| unsupported("rerank document requires text"))
                })
                .collect::<Result<Vec<_>>>()?;
            let top = v
                .get("top_n")
                .map(|n| {
                    n.as_u64()
                        .filter(|n| *n > 0 && *n <= docs.len() as u64)
                        .ok_or_else(|| invalid("rerank top_n outside document range"))
                })
                .transpose()?
                .unwrap_or(docs.len() as u64);
            let mut parameters = json!({"top_n":top});
            if let Some(value) = v.get("return_documents") {
                parameters["return_documents"] = json!(
                    value
                        .as_bool()
                        .ok_or_else(|| invalid("return_documents must be boolean"))?
                );
            }
            Ok(
                json!({"model":model,"input":{"query":query,"documents":texts},"parameters":parameters}),
            )
        }
        _ => Err(unsupported("unsupported DashScope retrieval operation")),
    }
}
pub(super) fn response(
    operation: Operation,
    v: &Value,
    request: &Value,
    model: &str,
) -> Result<Value> {
    let protocol = || Error::Protocol("invalid DashScope retrieval response".into());
    match operation {
        Operation::Embeddings => {
            let items = v["output"]["embeddings"]
                .as_array()
                .filter(|a| a.len() == 1)
                .ok_or_else(protocol)?;
            if items[0]["index"].as_u64() != Some(0) {
                return Err(protocol());
            }
            let vector = items[0]["embedding"]
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or_else(protocol)?;
            if vector
                .iter()
                .any(|n| n.as_f64().is_none_or(|f| !f.is_finite()))
            {
                return Err(protocol());
            }
            let mut out = json!({"object":"list","model":model,"data":[{"object":"embedding","index":0,"embedding":vector}]});
            if let Some(tokens) = v["usage"]["input_tokens"].as_u64() {
                out["usage"] = json!({"prompt_tokens":tokens,"total_tokens":tokens});
            }
            Ok(out)
        }
        Operation::Rerank => {
            let count = request["documents"]
                .as_array()
                .map(Vec::len)
                .or_else(|| {
                    request["_restai_document_count"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                })
                .ok_or_else(protocol)?;
            let items = v["output"]["results"].as_array().ok_or_else(protocol)?;
            let mut indexes = HashSet::new();
            for item in items {
                let index = item["index"]
                    .as_u64()
                    .filter(|i| *i < count as u64)
                    .ok_or_else(protocol)?;
                if !indexes.insert(index)
                    || item["relevance_score"]
                        .as_f64()
                        .is_none_or(|n| !n.is_finite())
                {
                    return Err(protocol());
                }
            }
            let mut out = json!({"results":items});
            if let Some(tokens) = v["usage"]["input_tokens"].as_u64() {
                out["meta"] = json!({"billed_units":{"input_tokens":tokens}});
            }
            Ok(out)
        }
        _ => Err(unsupported("unsupported DashScope retrieval response")),
    }
}
