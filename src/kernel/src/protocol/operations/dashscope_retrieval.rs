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
    super::embeddings::encoding(input)?;
    let texts = match &input["input"] {
        Value::String(_) => std::slice::from_ref(&input["input"]),
        Value::Array(values) => values.as_slice(),
        _ => return Err(invalid("embedding input must contain text")),
    };
    if texts.is_empty()
        || texts
            .iter()
            .any(|t| t.as_str().is_none_or(|s| s.trim().is_empty()))
    {
        return Err(invalid("embedding text is empty or invalid"));
    }
    let limit = match model {
        "text-embedding-v1" | "text-embedding-v2" => Some(25),
        "text-embedding-v3" | "text-embedding-v4" => Some(10),
        "qwen3.7-text-embedding" | "qwen3.7-text-embedding-flash" => Some(20),
        _ => None,
    };
    let mut request = if let Some(limit) = limit {
        if texts.len() > limit {
            return Err(invalid("DashScope text embedding batch too large"));
        }
        json!({"model":model,"input":{"texts":texts}})
    } else {
        if texts.len() != 1 {
            return Err(invalid(
                "multimodal embeddings require one text, never fuse a batch",
            ));
        }
        json!({"model":model,"input":{"contents":[{"text":texts[0]}]}})
    };
    if let Some(dimensions) = input.get("dimensions").filter(|v| !v.is_null()) {
        let dimensions = dimensions
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("embedding dimensions must be positive"))?;
        request["parameters"] = json!({"dimension":dimensions});
    }
    Ok(request)
}

pub(super) fn embed_response(value: &Value, model: &str, request: &Value) -> Result<Value> {
    let vectors = value["output"]["embeddings"]
        .as_array()
        .ok_or_else(bad_response)?;
    let mut batch = super::embeddings::Batch::new(request, vectors.len())?;
    for vector in vectors {
        let index = vector["index"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(bad_response)?;
        if vector.get("type").is_some_and(|kind| kind != "text") {
            return Err(bad_response());
        }
        batch.insert(index, &vector["embedding"])?;
    }
    let mut response = json!({"object":"list","model":model});
    response["data"] = batch.finish()?;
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
        &[
            "model",
            "query",
            "documents",
            "top_n",
            "return_documents",
            "priority",
            "relevant_spans",
            "max_tokens_per_doc",
        ],
    )?;
    if !input["priority"].is_null() && input["priority"] != 0 {
        return Err(Error::Unsupported(
            "Cohere priority requires native scheduling".into(),
        ));
    }
    if !input["max_tokens_per_doc"].is_null() {
        return Err(Error::Unsupported(
            "max_tokens_per_doc requires the Cohere tokenizer".into(),
        ));
    }
    if !input["relevant_spans"].is_null() && input["relevant_spans"] != json!({"enabled":false}) {
        return Err(Error::Unsupported(
            "relevant_spans requires model attribution".into(),
        ));
    }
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
        .filter(|n| !n.is_null())
        .map_or(Some(max), Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("rerank top_n must be positive"))?
        .min(max);
    let mut parameters = json!({"top_n":top});
    if let Some(value) = input.get("return_documents").filter(|v| !v.is_null()) {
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
    if let Some(top) = request["top_n"].as_u64() {
        response["results"]
            .as_array_mut()
            .unwrap()
            .truncate(usize::try_from(top).unwrap_or(usize::MAX));
    }
    for result in response["results"].as_array_mut().unwrap() {
        if request["return_documents"] == true {
            let index = result["index"].as_u64().unwrap() as usize;
            let doc = request["documents"].get(index).ok_or_else(bad_response)?;
            result["document"] = if doc.is_string() {
                json!({"text":doc})
            } else {
                doc.clone()
            };
        } else {
            result.as_object_mut().unwrap().remove("document");
        }
    }
    if let Some(id) = value["request_id"].as_str() {
        response["id"] = json!(id);
    }
    let usage = &value["usage"];
    let input = usage["input_tokens"]
        .as_u64()
        .or_else(|| usage["prompt_tokens"].as_u64());
    let total = usage["total_tokens"].as_u64();
    if let Some(tokens) = input.or(total) {
        if total.is_some_and(|n| tokens > n)
            || usage["input_tokens"]
                .as_u64()
                .zip(usage["prompt_tokens"].as_u64())
                .is_some_and(|(a, b)| a != b)
        {
            return Err(bad_response());
        }
        // The provider reports token counts, never a Cohere search-unit count.
        response["meta"]["billed_units"]["input_tokens"] = json!(total.unwrap_or(tokens));
        // Preserve the original response shape on legacy input_tokens-only APIs.
        if total.is_some() || usage.get("prompt_tokens").is_some() {
            response["meta"]["tokens"]["input_tokens"] = json!(tokens);
            response["restai"]["provider_usage"] = usage.clone();
        }
    }
    Ok(response)
}
