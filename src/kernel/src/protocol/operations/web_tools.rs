//! The destination is the configured provider, never the URL in the request.
use super::{Operation, convert::fields};
use crate::{Error, Result};
use serde_json::Value;

pub(super) fn encode(op: Operation, v: &Value) -> Result<Value> {
    let mut output = v.clone();
    let Some(body) = output.as_object_mut() else {
        return Err(Error::Invalid("web tool expects an object".into()));
    };
    // The optional public model is a local route selector only.
    if body.remove("model").is_some_and(|m| !m.is_string()) {
        return Err(Error::Invalid("invalid web tool selector".into()));
    }
    let bounded = |s: &str| !s.trim().is_empty() && s.chars().count() <= 10_000;
    let valid = match op {
        Operation::WebSearch => {
            fields(
                &output,
                &[
                    "query",
                    "count",
                    "ori_question",
                    "localization",
                    "need_content",
                ],
            )?;
            output["query"].as_str().is_some_and(bounded)
                && output
                    .get("count")
                    .is_none_or(|n| n.as_u64().is_some_and(|n| (1..=50).contains(&n)))
                && output
                    .get("ori_question")
                    .is_none_or(|s| s.is_null() || s.as_str().is_some_and(bounded))
                && output.get("localization").is_none_or(|s| {
                    s.as_str()
                        .is_some_and(|s| s.is_empty() || s.parse::<std::net::IpAddr>().is_ok())
                })
                && output.get("need_content").is_none_or(Value::is_boolean)
        }
        Operation::WebFetch => {
            fields(&output, &["url"])?;
            output["url"].as_str().is_some_and(|s| {
                s.chars().count() <= 8192
                    && !s.chars().any(char::is_control)
                    && url::Url::parse(s).is_ok_and(|u| {
                        matches!(u.scheme(), "http" | "https")
                            && u.has_host()
                            && u.username().is_empty()
                            && u.password().is_none()
                    })
            })
        }
        _ => false,
    };
    if !valid {
        return Err(Error::Invalid("invalid web tool input".into()));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn route_selector_never_leaks_into_tool_parameters() {
        let q = json!({"model":"ds/search","query":"example","count":50,"need_content":true,"ori_question":null});
        assert_eq!(
            encode(Operation::WebSearch, &q).unwrap(),
            json!({"query":"example","count":50,"need_content":true,"ori_question":null})
        );
        for bad in [
            json!({"query":""}),
            json!({"query":"q","count":51}),
            json!({"query":"q","stream":true}),
            json!({"query":"q","localization":"bad"}),
        ] {
            assert!(encode(Operation::WebSearch, &bad).is_err());
        }
        let request = json!({"url":"https://example.org/doc?id=1"});
        assert_eq!(encode(Operation::WebFetch, &request).unwrap(), request);
        for bad in [
            "file:///tmp/test",
            "ftp://example.org",
            "https://user:password@example.org",
            "nothing",
        ] {
            assert!(encode(Operation::WebFetch, &json!({"url":bad})).is_err());
        }
    }
}
