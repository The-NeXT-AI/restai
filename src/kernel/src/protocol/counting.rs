//! Pure count-token endpoint contracts and stateless request projections.
//! This does not perform tokenization, network I/O or financial metering.
use crate::{Error, Result};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountProtocol {
    Openai,
    Responses,
    Anthropic,
    Gemini,
    Interactions,
}
#[derive(Debug, Clone)]
pub struct CountEndpoint {
    pub protocol: CountProtocol,
    pub inference_path: String,
    pub model: Option<String>,
}
impl CountProtocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Responses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Interactions => "gemini-interactions",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Openai => "/v1/chat/completions/count_tokens",
            Self::Responses => "/v1/responses/input_tokens",
            Self::Anthropic => "/v1/messages/count_tokens",
            Self::Gemini => "/v1beta/models/{model}:countTokens",
            Self::Interactions => "/v1beta/interactions/count_tokens",
        }
    }
    pub fn response(self, tokens: u64) -> Value {
        match self {
            Self::Openai => json!({"object":"chat.completion.input_tokens", "input_tokens":tokens}),
            Self::Responses => json!({"object":"response.input_tokens", "input_tokens":tokens}),
            Self::Anthropic | Self::Interactions => json!({"input_tokens":tokens}),
            Self::Gemini => json!({"totalTokens":tokens}),
        }
    }
}
impl CountEndpoint {
    pub fn parse(path: &str) -> Result<Option<Self>> {
        let (protocol, inference) = match path {
            "/v1/chat/completions/count_tokens" => (CountProtocol::Openai, "/v1/chat/completions"),
            "/v1/responses/input_tokens" => (CountProtocol::Responses, "/v1/responses"),
            "/v1/messages/count_tokens" => (CountProtocol::Anthropic, "/v1/messages"),
            "/v1beta/interactions/count_tokens" => {
                (CountProtocol::Interactions, "/v1beta/interactions")
            }
            "/v1/interactions/count_tokens" => (CountProtocol::Interactions, "/v1/interactions"),
            "/interactions/count_tokens" => (CountProtocol::Interactions, "/interactions"),
            _ => {
                for prefix in ["/v1beta/models/", "/v1/models/"] {
                    if let Some(model) = path
                        .strip_prefix(prefix)
                        .and_then(|p| p.strip_suffix(":countTokens"))
                    {
                        let model = decode_model(model)?;
                        if model.is_empty() || model.len() > 256 {
                            return Err(Error::Invalid("invalid count-token model".into()));
                        }
                        return Ok(Some(Self {
                            protocol: CountProtocol::Gemini,
                            inference_path: format!("{prefix}{model}:generateContent"),
                            model: Some(model),
                        }));
                    }
                }
                return Ok(None);
            }
        };
        Ok(Some(Self {
            protocol,
            inference_path: inference.into(),
            model: None,
        }))
    }
    pub fn request_model(&self, body: &Value) -> Result<String> {
        if !body.is_object() {
            return Err(Error::Invalid("count request must be a JSON object".into()));
        }
        if let Some(model) = &self.model {
            if body.as_object().expect("validated object").keys().any(|k| {
                ![
                    "contents",
                    "generateContentRequest",
                    "generate_content_request",
                ]
                .contains(&k.as_str())
            }) {
                return Err(Error::Unsupported(
                    "Gemini count body accepts contents or generateContentRequest only".into(),
                ));
            }
            if body.get("contents").is_some() && google_request(body)?.is_some() {
                return Err(Error::Invalid(
                    "contents and generateContentRequest are mutually exclusive".into(),
                ));
            }
            if let Some(value) = google_request(body)? {
                if !value.is_object() {
                    return Err(Error::Invalid(
                        "generateContentRequest must be an object".into(),
                    ));
                }
                if let Some(supplied) = value.get("model") {
                    let supplied = supplied
                        .as_str()
                        .ok_or_else(|| Error::Invalid("model must be a string".into()))?;
                    if supplied.strip_prefix("models/").unwrap_or(supplied) != model {
                        return Err(Error::Invalid(
                            "Gemini URL and generateContentRequest models disagree".into(),
                        ));
                    }
                }
            }
            return Ok(model.clone());
        }
        body.get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty() && m.len() <= 256)
            .map(str::to_owned)
            .ok_or_else(|| Error::Invalid("count request requires a nonempty model".into()))
    }
}
fn decode_model(model: &str) -> Result<String> {
    let mut bytes = Vec::with_capacity(model.len());
    let mut input = model.as_bytes().iter().copied();
    while let Some(b) = input.next() {
        if b == b'%' {
            let hi = input.next().and_then(|v| (v as char).to_digit(16));
            let lo = input.next().and_then(|v| (v as char).to_digit(16));
            bytes.push(
                hi.zip(lo)
                    .map(|(hi, lo)| (hi * 16 + lo) as u8)
                    .ok_or_else(|| Error::Invalid("invalid model percent escape".into()))?,
            );
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8(bytes).map_err(|_| Error::Invalid("invalid model UTF-8".into()))
}
fn google_request(body: &Value) -> Result<Option<&Value>> {
    match (
        body.get("generateContentRequest"),
        body.get("generate_content_request"),
    ) {
        (Some(_), Some(_)) => Err(Error::Invalid("duplicate generateContentRequest".into())),
        (camel, snake) => Ok(camel.or(snake)),
    }
}

pub fn canonical(
    protocol: CountProtocol,
    value: &Value,
    model: &str,
) -> Result<super::GenerateRequest> {
    let mut value = if protocol == CountProtocol::Gemini {
        google_request(value)?.unwrap_or(value).clone()
    } else {
        value.clone()
    };
    let object = value
        .as_object_mut()
        .ok_or_else(|| Error::Invalid("count request must be an object".into()))?;
    if protocol == CountProtocol::Gemini {
        object.remove("model");
    } else {
        object.insert("model".into(), json!(model));
    }
    if protocol == CountProtocol::Anthropic {
        object.entry("max_tokens").or_insert(json!(1));
    }
    let mut request = super::builtin_adapter(protocol.name())?.decode_request(value)?;
    request.model = model.into();
    request.stream = false;
    Ok(request)
}
/// Construct a provider's official count payload. Native count requests retain
/// provider-specific input fields; conversions only use existing safe codecs.
pub fn upstream_request(
    source: CountProtocol,
    value: &Value,
    target: &str,
    model: &str,
) -> Result<Value> {
    upstream_request_with_policy(source, value, target, model, false)
}

pub fn upstream_request_with_policy(
    source: CountProtocol,
    value: &Value,
    target: &str,
    model: &str,
    strict: bool,
) -> Result<Value> {
    let wire = match target {
        "openai" | "openai-responses" => CountProtocol::Responses,
        "anthropic" => CountProtocol::Anthropic,
        "gemini" => CountProtocol::Gemini,
        _ => {
            return Err(Error::Unsupported(
                "upstream has no official count-token API; configure a local tokenizer".into(),
            ));
        }
    };
    let mut body = if source == wire {
        if source == CountProtocol::Gemini {
            google_request(value)?.unwrap_or(value).clone()
        } else {
            value.clone()
        }
    } else {
        let mut input;
        let mut conversion = super::compatibility::Conversion::default();
        let value = if strict {
            value
        } else {
            input = if source == CountProtocol::Gemini {
                google_request(value)?.unwrap_or(value).clone()
            } else {
                value.clone()
            };
            conversion = super::compatibility::Conversion::prepare(
                source.name(),
                Some(wire.name()),
                &mut input,
            )?;
            &input
        };
        let mut request = canonical(source, value, model)?;
        if !strict {
            super::compatibility::Conversion::adapt_request(wire.name(), &mut request, false);
        }
        // Counting never generates output. Do not send a fake cap through
        // Responses' minimum-budget checks (Messages needs a temporary one).
        request.generation_options = Default::default();
        request.openai_options = None;
        request.stop.clear();
        for message in &mut request.messages {
            message
                .content
                .retain(|c| !matches!(c, super::Content::CacheBreakpoint { .. }));
        }
        request.max_tokens = (wire == CountProtocol::Anthropic).then_some(1);
        conversion.finish(super::builtin_adapter(wire.name())?.encode_request(&request)?)?
    };
    let object = body
        .as_object_mut()
        .ok_or_else(|| Error::Invalid("count input must be an object".into()))?;
    for field in [
        "max_tokens",
        "max_completion_tokens",
        "max_output_tokens",
        "stream",
        "stream_options",
        "temperature",
        "top_p",
        "top_k",
        "stop",
        "stop_sequences",
        "background",
        "store",
        "metadata",
        "service_tier",
        "safety_identifier",
        "user",
        "moderation",
        "prompt_cache_key",
        "prompt_cache_retention",
        "prompt_cache_options",
        "seed",
        "top_logprobs",
        "logprobs",
        "frequency_penalty",
        "presence_penalty",
    ] {
        object.remove(field);
    }
    object.insert(
        "model".into(),
        json!(if wire == CountProtocol::Gemini {
            format!("models/{model}")
        } else {
            model.into()
        }),
    );
    if wire == CountProtocol::Gemini {
        Ok(json!({"generateContentRequest":body}))
    } else {
        Ok(body)
    }
}
pub fn upstream_url(protocol: &str, inference: &url::Url) -> Result<url::Url> {
    let path = inference.path();
    let path = match protocol {
        "anthropic" => path.strip_suffix("/messages").map(|p| format!("{p}/messages/count_tokens")),
        "openai" => path.strip_suffix("/chat/completions").map(|p| format!("{p}/responses/input_tokens")),
        "openai-responses" => path.strip_suffix("/responses").map(|p| format!("{p}/responses/input_tokens")),
        "gemini" => path.rsplit_once(':').filter(|(_, method)| matches!(*method, "generateContent" | "streamGenerateContent")).map(|(p, _)| format!("{p}:countTokens")),
        _ => None,
    }.ok_or_else(|| Error::Unsupported("cannot derive upstream count-token endpoint; configure token_counting.upstream_urls or a local tokenizer".into()))?;
    let mut url = inference.clone();
    url.set_path(&path);
    let pairs: Vec<_> = url
        .query_pairs()
        .filter(|(name, _)| name != "alt")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(pairs);
    }
    Ok(url)
}
pub fn upstream_tokens(protocol: &str, value: &Value) -> Result<u64> {
    let field = if protocol == "gemini" {
        "totalTokens"
    } else {
        "input_tokens"
    };
    if matches!(protocol, "openai" | "openai-responses")
        && value
            .get("object")
            .is_some_and(|v| v != "response.input_tokens")
    {
        return Err(Error::Protocol("invalid input-token count object".into()));
    }
    value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::Protocol("upstream returned no valid token count".into()))
}
