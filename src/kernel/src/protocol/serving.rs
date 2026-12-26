//! Metadata returned by the provider, separate from requested options and usage.
use super::OpenaiResponseMetadata;
use crate::{Error, Result, json::Ref};
use serde_json::{Value, json};

fn invalid() -> Error {
    Error::Protocol("malformed OpenAI moderation result".into())
}

fn single(value: &Value, chat: bool) -> Result<Value> {
    if value["type"] == "error" {
        return Ok(value.clone());
    }
    let result = if chat {
        if value["type"] != "moderation_results" {
            return Err(invalid());
        }
        let list = value["results"].as_array().ok_or_else(invalid)?;
        if list.len() != 1 {
            return Err(Error::Unsupported(
                "multiple moderation results require native Chat".into(),
            ));
        }
        if value["model"] != list[0]["model"] {
            return Err(invalid());
        }
        &list[0]
    } else {
        value
    };
    if result["type"] != "moderation_result"
        || !result["model"].is_string()
        || !result["flagged"].is_boolean()
    {
        return Err(invalid());
    }
    Ok(result.clone())
}

pub(super) fn read(v: Ref<'_>, chat: bool) -> Result<Option<Box<OpenaiResponseMetadata>>> {
    let tier = v.at("service_tier");
    let raw = v.at("moderation");
    if tier.is_null() && raw.is_null() {
        return Ok(None);
    }
    let service_tier = if tier.is_null() {
        None
    } else {
        Some(
            tier.as_str()
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .ok_or_else(|| Error::Protocol("invalid served tier".into()))?
                .to_owned(),
        )
    };
    let moderation = if raw.is_null() {
        None
    } else {
        let mut m = raw.to_owned();
        for side in ["input", "output"] {
            m[side] = single(&m[side], chat)?;
        }
        Some(m)
    };
    Ok(Some(Box::new(OpenaiResponseMetadata {
        service_tier,
        moderation,
    })))
}

pub(super) fn write(
    metadata: Option<&OpenaiResponseMetadata>,
    chat: bool,
    out: &mut Value,
) -> Result<()> {
    let Some(metadata) = metadata else {
        return Ok(());
    };
    if let Some(tier) = &metadata.service_tier {
        out["service_tier"] = json!(tier);
    }
    if let Some(m) = &metadata.moderation {
        let mut result = m.clone();
        for key in ["input", "output"] {
            let side = single(&m[key], false)?;
            if chat && side["type"] != "error" {
                result[key] =
                    json!({"type":"moderation_results","model":side["model"],"results":[side]});
            }
        }
        out["moderation"] = result;
    }
    Ok(())
}
