//! Text-only compatibility for deployed OpenAI embedding and Cohere rerank routes.
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashSet;

fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}

fn bad_response() -> Error {
    Error::Protocol("invalid DashScope retrieval response".into())
}

fn fields(input: &Value, allowed: &[&str]) -> Result<()> {
    if input
        .as_object()
        .is_none_or(|object| object.keys().any(|key| !allowed.contains(&key.as_str())))
    {
        return Err(invalid("unmapped DashScope retrieval parameter"));
    }
    Ok(())
}

pub(super) fn embed_request(input: &Value, model: &str) -> Result<Value> {
    fields(input, &["model", "input", "encoding_format", "dimensions"])?;
    if input
        .get("encoding_format")
        .is_some_and(|format| format != "float")
    {
        return Err(invalid("DashScope retrieval requires float embeddings"));
    }
    let text = match &input["input"] {
        Value::String(text) => Some(text.as_str()),
        Value::Array(values) if values.len() == 1 => values[0].as_str(),
        _ => None,
    }
    .ok_or_else(|| {
        invalid("DashScope multimodal embeddings require exactly one text input; no batch fusion")
    })?;
    if text.trim().is_empty() {
        return Err(invalid("embedding text is empty"));
    }
    let mut request = json!({"model":model,"input":{"contents":[{"text":text}]}});
    if let Some(dimensions) = input.get("dimensions") {
        let dimensions = dimensions
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("embedding dimensions must be positive"))?;
        request["parameters"] = json!({"dimension":dimensions});
    }
    Ok(request)
}

pub(super) fn embed_response(value: &Value, model: &str) -> Result<Value> {
    let vectors = value["output"]["embeddings"]
        .as_array()
        .filter(|items| items.len() == 1)
        .ok_or_else(bad_response)?;
    let vector = &vectors[0];
    if vector["index"].as_u64() != Some(0)
        || vector["embedding"].as_array().is_none_or(|values| {
            values.is_empty()
                || values
                    .iter()
                    .any(|n| n.as_f64().is_none_or(|f| !f.is_finite()))
        })
    {
        return Err(bad_response());
    }
    let mut response = json!({"object":"list","model":model,"data":[{"object":"embedding","index":0,"embedding":vector["embedding"]}]});
    let mut usage = crate::billing::BillingRecord::default();
    if usage
        .observe_ref("dashscope-embeddings", crate::json::Ref::Compat(value))
        .is_ok()
        && let Some(tokens) = usage.input_tokens
    {
        response["usage"] = json!({"prompt_tokens":tokens,"total_tokens":tokens});
    }
    Ok(response)
}

pub(super) fn rerank_request(input: &Value, model: &str) -> Result<Value> {
    fields(
        input,
        &["model", "query", "documents", "top_n", "return_documents"],
    )?;
    let query = input["query"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| invalid("rerank query is empty"))?;
    let documents = input["documents"]
        .as_array()
        .filter(|docs| !docs.is_empty())
        .ok_or_else(|| invalid("rerank documents must be a nonempty array"))?;
    let texts = documents
        .iter()
        .map(|doc| {
            doc.as_str()
                .or_else(|| doc["text"].as_str())
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| invalid("rerank documents must contain text"))
        })
        .collect::<Result<Vec<_>>>()?;
    let max = texts.len() as u64;
    let top = input
        .get("top_n")
        .map_or(Some(max), Value::as_u64)
        .filter(|n| (1..=max).contains(n))
        .ok_or_else(|| invalid("rerank top_n outside document range"))?;
    let mut parameters = json!({"top_n":top});
    if let Some(value) = input.get("return_documents") {
        parameters["return_documents"] = json!(
            value
                .as_bool()
                .ok_or_else(|| invalid("rerank return_documents must be boolean"))?
        );
    }
    Ok(json!({"model":model,"input":{"query":query,"documents":texts},"parameters":parameters}))
}

pub(super) fn rerank_response(value: &Value, request: &Value) -> Result<Value> {
    let results = value["output"]["results"]
        .as_array()
        .ok_or_else(bad_response)?;
    let count = request["documents"]
        .as_array()
        .map(|docs| docs.len() as u64)
        .or_else(|| request["_restai_document_count"].as_u64())
        .ok_or_else(bad_response)?;
    let mut seen = HashSet::new();
    for result in results {
        let index = result["index"]
            .as_u64()
            .filter(|index| *index < count)
            .ok_or_else(bad_response)?;
        if !seen.insert(index)
            || result["relevance_score"]
                .as_f64()
                .is_none_or(|score| !score.is_finite())
        {
            return Err(bad_response());
        }
    }
    let mut response = json!({"results":results});
    if let Some(tokens) = value["usage"]["input_tokens"].as_u64() {
        response["meta"] = json!({"billed_units":{"input_tokens":tokens}});
    }
    Ok(response)
}
