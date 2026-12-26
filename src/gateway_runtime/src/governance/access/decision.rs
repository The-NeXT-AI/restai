//! Fixed native decision endpoints. Token ceilings are supplier-enforced
//! capabilities, independent of the request-size and complexity guards below.
use super::{Error, Profile, Result, Ticket};
use crate::{
    buffer::BufferChain,
    json::Ref,
    protocol::{MeteredRequest, operations::multipart},
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionLimits {
    pub max_request_bytes: usize,
    pub max_items: usize,
    /// Jev: canonical JSON bytes for the shared state plus any one named question.
    #[serde(default)]
    pub max_state_question_bytes: usize,
    #[serde(default)]
    pub long_context: bool,
    #[serde(default)]
    pub max_images: usize,
    #[serde(default)]
    pub max_documents: usize,
}

fn invalid() -> Error {
    Error::Unsupported("decision request exceeds its funded capabilities".into())
}

impl DecisionLimits {
    pub(crate) fn validate(&self, profile: Profile) -> Result<()> {
        if self.max_request_bytes == 0
            || self.max_items == 0
            || self.max_images > 32
            || self.max_documents > 32
            || match profile {
                Profile::Jev => {
                    self.max_state_question_bytes == 0
                        || self.max_state_question_bytes > self.max_request_bytes
                        || self.max_documents != 0
                }
                Profile::Clairic => self.long_context || self.max_state_question_bytes != 0,
                _ => true,
            }
        {
            return Err(Error::Config("invalid funded decision limits".into()));
        }
        Ok(())
    }

    fn inspect(
        &self,
        v: Ref<'_>,
        model: &str,
        profile: Profile,
        parts: &HashSet<&str>,
    ) -> Result<MeteredRequest> {
        crate::json::validate_unique(v)?;
        let (allowed, item_key): (&[&str], _) = match profile {
            Profile::Jev => (
                &["model", "state", "questions", "stream", "assets"],
                "questions",
            ),
            Profile::Clairic => (
                &[
                    "model",
                    "state",
                    "fields",
                    "stream",
                    "images",
                    "documents",
                    "reference_date",
                    "options",
                ],
                "fields",
            ),
            _ => return Err(invalid()),
        };
        if v.as_object()
            .ok_or_else(invalid)?
            .keys()
            .any(|k| !allowed.contains(&k))
            || v.at("model").as_str() != Some(model)
            || v.get("stream").is_some_and(|s| s.as_bool() != Some(false))
        {
            return Err(invalid());
        }
        let items = v.at(item_key).as_object().ok_or_else(invalid)?;
        if items.is_empty() || items.iter().count() > self.max_items {
            return Err(invalid());
        }
        if profile == Profile::Jev {
            let state = serde_json::to_vec(&v.at("state").to_owned())?.len();
            let remaining = self
                .max_state_question_bytes
                .checked_sub(state)
                .ok_or_else(invalid)?;
            for (name, q) in items.iter() {
                if !q.is_object() || serde_json::to_vec(&(name, q.to_owned()))?.len() > remaining {
                    return Err(invalid());
                }
            }
            let mut unused = parts.clone();
            if let Some(assets) = v.get("assets") {
                for (_, asset) in assets.as_object().ok_or_else(invalid)?.iter() {
                    if asset.at("type").as_str() != Some("image")
                        || asset.as_object().ok_or_else(invalid)?.iter().count() != 2
                        || !unused.remove(asset.at("part").as_str().ok_or_else(invalid)?)
                    {
                        return Err(invalid());
                    }
                }
            }
            if !unused.is_empty() {
                return Err(invalid());
            }
        } else {
            // Native Clairic validation already enforces embedded-only media.
            for (key, cap) in [
                ("images", self.max_images),
                ("documents", self.max_documents),
            ] {
                if let Some(media) = v.get(key)
                    && media.as_array().is_none_or(|a| a.len() > cap)
                {
                    return Err(invalid());
                }
            }
        }
        Ok(MeteredRequest {
            model_matches: true,
            output_cap: None,
        })
    }
}

impl DecisionLimits {
    pub(crate) fn check_request(
        &self,
        chain: &BufferChain,
        model: &str,
        profile: Profile,
        headers: &http::HeaderMap,
        multipart_type: Option<&str>,
    ) -> Result<MeteredRequest> {
        let images = headers.contains_key("typesafe-danger-zone-images");
        if chain.byte_len() > self.max_request_bytes
            || headers.contains_key("typesafe-danger-zone-long-context") != self.long_context
            || images != multipart_type.is_some()
        {
            return Err(invalid());
        }
        let Some(content_type) = multipart_type else {
            return super::inspect_chain(chain, |v| {
                self.inspect(v, model, profile, &HashSet::new())
            });
        };
        if profile != Profile::Jev || self.max_images == 0 {
            return Err(invalid());
        }
        let boundary = multipart::boundary(content_type)?;
        let mut bytes = Vec::with_capacity(chain.byte_len());
        for segment in chain.segments() {
            bytes.extend_from_slice(segment);
        }
        let parts = multipart::parse(&bytes, boundary)?;
        let (request, files) = parts.split_first().ok_or_else(invalid)?;
        if request.name != "request" || files.is_empty() || files.len() > self.max_images {
            return Err(invalid());
        }
        let mut names = HashSet::new();
        for part in files {
            if part.data.is_empty() || part.name == "request" || !names.insert(part.name) {
                return Err(invalid());
            }
        }
        crate::json::with_slice(&bytes[request.data.clone()], |v| {
            self.inspect(v, model, profile, &names)
        })
    }
}

impl Ticket {
    pub(crate) fn admit_decision(
        &mut self,
        chain: &BufferChain,
        model: &str,
        metering: Option<&str>,
        protocol: &str,
        headers: &http::HeaderMap,
        multipart_type: Option<&str>,
    ) -> Result<()> {
        self.admit_inner(model, metering, protocol, true, |m| {
            let limits = m.decision.as_ref().ok_or_else(invalid)?;
            let profile = m.profile().ok_or_else(invalid)?;
            limits.check_request(chain, model, profile, headers, multipart_type)
        })
        .map_err(super::Rejection::error)
    }
}
