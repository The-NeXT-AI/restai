//! Fixed JSON operations for a caller-owned task proxy. The proxy must enforce
//! task ownership per bearer. Callbacks, account selectors and global lists
//! are never forwarded.
use super::convert::fields;
use crate::{Error, Result};
use serde_json::Value;

pub(super) fn encode(protocol: &str, input: &Value) -> Result<Value> {
    let mut output = input.clone();
    let object = output
        .as_object_mut()
        .ok_or_else(|| Error::Invalid("expected task object".into()))?;
    if object.remove("model").is_some_and(|v| !v.is_string()) {
        return Err(Error::Invalid("invalid image task model".into()));
    }
    let text = |v: &Value| {
        v.as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.len() <= 16000)
    };
    let id = |v: &Value| {
        v.as_str().is_some_and(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    };
    let image = |v: &Value| {
        v.as_str().is_some_and(|s| {
            s.split_once(";base64,").is_some_and(|(kind, data)| {
                matches!(
                    kind,
                    "data:image/png" | "data:image/jpeg" | "data:image/webp"
                ) && !data.is_empty()
                    && data.len() % 4 == 0
                    && data
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
            })
        })
    };
    let images = |v: &Value, min| {
        v.as_array()
            .is_some_and(|a| (min..=5).contains(&a.len()) && a.iter().all(image))
    };
    let v = &output;
    let valid = match protocol {
        "mj-imagine" | "mj-shorten" => {
            if protocol == "mj-imagine" {
                fields(v, &["prompt", "base64Array", "botType"])?;
            } else {
                fields(v, &["prompt", "botType"])?;
            }
            text(&v["prompt"])
                && v.get("base64Array").is_none_or(|a| images(a, 0))
                && v.get("botType").is_none_or(|b| {
                    matches!(
                        b.as_str(),
                        Some("mj" | "niji" | "MID_JOURNEY" | "NIJI_JOURNEY")
                    )
                })
        }
        "mj-blend" => {
            fields(v, &["base64Array", "dimensions"])?;
            images(&v["base64Array"], 2)
                && v.get("dimensions")
                    .is_none_or(|d| matches!(d.as_str(), Some("SQUARE" | "LANDSCAPE" | "PORTRAIT")))
        }
        "mj-describe" => {
            fields(v, &["base64", "language"])?;
            image(&v["base64"]) && v.get("language").is_none_or(text)
        }
        "mj-edit" | "mj-retexture" => {
            fields(v, &["image", "prompt"])?;
            image(&v["image"]) && text(&v["prompt"])
        }
        "mj-action" => {
            fields(v, &["taskId", "customId", "enableRemix"])?;
            id(&v["taskId"])
                && text(&v["customId"])
                && v.get("enableRemix").is_none_or(Value::is_boolean)
        }
        "mj-modal" => {
            fields(v, &["taskId", "prompt"])?;
            id(&v["taskId"]) && text(&v["prompt"])
        }
        "mj-video" => {
            fields(
                v,
                &["image", "endImage", "prompt", "motion", "loop", "batchSize"],
            )?;
            image(&v["image"])
                && text(&v["prompt"])
                && v.get("endImage").is_none_or(image)
                && v.get("motion")
                    .is_none_or(|m| matches!(m.as_str(), Some("low" | "high")))
                && v.get("loop").is_none_or(Value::is_boolean)
                && v.get("batchSize")
                    .is_none_or(|n| matches!(n.as_u64(), Some(1 | 2 | 4)))
        }
        "mj-tasks" => {
            fields(v, &["ids"])?;
            v["ids"]
                .as_array()
                .is_some_and(|a| (1..=50).contains(&a.len()) && a.iter().all(id))
        }
        _ => false,
    };
    if !valid {
        return Err(Error::Invalid("invalid image task input".into()));
    }
    Ok(output)
}

#[cfg(test)]
pub fn sample(name: &str) -> Value {
    use serde_json::json;
    let img = "data:image/png;base64,YWJj";
    match name {
        "mj-imagine" | "mj-shorten" => json!({"prompt":"sunrise"}),
        "mj-tasks" => json!({"ids":["42"]}),
        "mj-action" => json!({"taskId":"42","customId":"button"}),
        "mj-modal" => json!({"taskId":"42","prompt":"more blue"}),
        "mj-blend" => json!({"base64Array":[img,img]}),
        "mj-describe" => json!({"base64":img}),
        "mj-edit" | "mj-retexture" | "mj-video" => json!({"prompt":"red","image":img}),
        _ => panic!("unknown operation"),
    }
}

#[cfg(test)]
#[test]
fn validates_all_task_payloads() {
    use serde_json::json;
    for spec in super::specs()
        .into_iter()
        .filter(|s| s.operation == super::Operation::ImageTask)
    {
        let input = sample(spec.name);
        assert_eq!(encode(spec.name, &input).unwrap(), input);
        let mut injected = input;
        injected["notifyHook"] = json!("https://external.example");
        assert!(encode(spec.name, &injected).is_err());
    }
    for ids in [
        json!([]),
        json!(["../1"]),
        json!([null]),
        json!(vec!["42"; 51]),
    ] {
        assert!(encode("mj-tasks", &json!({"ids":ids})).is_err());
    }
}
