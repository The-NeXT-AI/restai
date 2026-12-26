//! MCP content stays in the bounded JSON tool result. No URL, including a
//! resource_link or an embedded resource URI, triggers I/O or a new tool call.
use crate::{Error, Result};
use base64::Engine;
use serde_json::Value;

fn valid_uri(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        !s.is_empty()
            && !s.contains(char::is_control)
            && reqwest::Url::parse(s)
                .is_ok_and(|u| u.username().is_empty() && u.password().is_none())
    })
}
fn binary(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        !s.is_empty() && base64::engine::general_purpose::STANDARD.decode(s).is_ok()
    })
}

pub(super) fn validate(block: &Value) -> Result<()> {
    let ok = match block["type"].as_str() {
        Some("text") => block["text"].is_string(),
        Some(kind @ ("image" | "audio")) => {
            block["mimeType"].as_str().is_some_and(|mime| {
                mime.len() <= 128
                    && mime.is_ascii()
                    && !mime.contains(char::is_control)
                    && mime.split_once('/').is_some_and(|(top, sub)| {
                        top == kind && !sub.is_empty() && !sub.contains(char::is_whitespace)
                    })
            }) && binary(&block["data"])
        }
        Some("resource_link") => {
            valid_uri(&block["uri"]) && block["name"].as_str().is_some_and(|n| !n.trim().is_empty())
        }
        Some("resource") => {
            let resource = &block["resource"];
            valid_uri(&resource["uri"])
                && match (resource.get("text"), resource.get("blob")) {
                    (Some(text), None) => text.is_string(),
                    (None, Some(blob)) => binary(blob),
                    _ => false,
                }
        }
        _ => {
            return Err(Error::Unsupported(
                "unsupported MCP tool result content".into(),
            ));
        }
    };
    if !ok {
        return Err(Error::Protocol("malformed MCP content block".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validates_mcp_media_and_opaque_resources_without_resolving_links() {
        for block in [
            json!({"type":"text","text":"hello"}),
            json!({"type":"image","mimeType":"image/png","data":"AQID"}),
            json!({"type":"audio","mimeType":"audio/wav","data":"AA=="}),
            json!({"type":"resource_link","uri":"repo://example/file","name":"file"}),
            json!({"type":"resource","resource":{"uri":"file:///example","text":"inline"}}),
            json!({"type":"resource","resource":{"uri":"repo:asset","blob":"AQ=="}}),
        ] {
            validate(&block).unwrap();
        }
        for block in [
            json!({"type":"image","mimeType":"audio/wav","data":"AA=="}),
            json!({"type":"audio","mimeType":"audio/wav","data":"@@"}),
            json!({"type":"resource_link","uri":"https://user:secret@example.org","name":"private"}),
            json!({"type":"resource","resource":{"uri":"repo:file","text":"x","blob":"AA=="}}),
            json!({"type":"resource","resource":{"uri":"repo:file"}}),
        ] {
            assert!(validate(&block).is_err());
        }
    }
}
