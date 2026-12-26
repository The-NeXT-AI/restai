//! Only descend through GenerateContent wire containers. User schemas,
//! tool arguments/results and label maps may themselves contain these names.
use crate::{Error, Result, json::Ref};
use serde_json::Value;

fn alias(key: &str) -> Option<&'static str> {
    Some(match key {
        "system_instruction" => "systemInstruction",
        "generation_config" => "generationConfig",
        "safety_settings" => "safetySettings",
        "cache_control" => "cacheControl",
        "service_tier" => "serviceTier",
        "tool_config" => "toolConfig",
        "cached_content" => "cachedContent",
        "inline_data" => "inlineData",
        "file_data" => "fileData",
        "function_call" => "functionCall",
        "function_response" => "functionResponse",
        "thought_signature" => "thoughtSignature",
        "speech_metadata" => "speechMetadata",
        "mime_type" => "mimeType",
        "file_uri" => "fileUri",
        "max_output_tokens" => "maxOutputTokens",
        "top_p" => "topP",
        "top_k" => "topK",
        "frequency_penalty" => "frequencyPenalty",
        "presence_penalty" => "presencePenalty",
        "response_modalities" => "responseModalities",
        "response_format" => "responseFormat",
        "response_logprobs" => "responseLogprobs",
        "stop_sequences" => "stopSequences",
        "candidate_count" => "candidateCount",
        "thinking_config" => "thinkingConfig",
        "response_mime_type" => "responseMimeType",
        "response_schema" => "responseSchema",
        "response_json_schema" => "responseJsonSchema",
        "include_thoughts" => "includeThoughts",
        "thinking_budget" => "thinkingBudget",
        "thinking_level" => "thinkingLevel",
        "function_declarations" => "functionDeclarations",
        "parameters_json_schema" => "parametersJsonSchema",
        "function_calling_config" => "functionCallingConfig",
        "allowed_function_names" => "allowedFunctionNames",
        "speech_config" => "speechConfig",
        "voice_config" => "voiceConfig",
        "prebuilt_voice_config" => "prebuiltVoiceConfig",
        "voice_name" => "voiceName",
        "sample_rate" => "sampleRate",
        "image_config" => "imageConfig",
        "image_size" => "imageSize",
        "aspect_ratio" => "aspectRatio",
        "enable_enhanced_civic_answers" => "enableEnhancedCivicAnswers",
        "enable_affective_dialog" => "enableAffectiveDialog",
        "media_resolution" => "mediaResolution",
        "continuation_token" => "continuationToken",
        "realtime_input_config" => "realtimeInputConfig",
        "automatic_activity_detection" => "automaticActivityDetection",
        "client_content" => "clientContent",
        "turn_complete" => "turnComplete",
        "realtime_input" => "realtimeInput",
        "activity_start" => "activityStart",
        "activity_end" => "activityEnd",
        "audio_stream_end" => "audioStreamEnd",
        "tool_response" => "toolResponse",
        "function_responses" => "functionResponses",
        "_responseJsonSchema" | "_response_json_schema" => "responseJsonSchema",
        _ => return None,
    })
}

fn container(key: &str) -> bool {
    matches!(
        key,
        "contents"
            | "setup"
            | "clientContent"
            | "turns"
            | "realtimeInput"
            | "realtimeInputConfig"
            | "toolResponse"
            | "systemInstruction"
            | "parts"
            | "inlineData"
            | "fileData"
            | "generationConfig"
            | "thinkingConfig"
            | "responseFormat"
            | "text"
            | "audio"
            | "image"
            | "imageConfig"
            | "speechConfig"
            | "voiceConfig"
            | "prebuiltVoiceConfig"
            | "tools"
            | "functionDeclarations"
            | "toolConfig"
            | "functionCallingConfig"
    )
}

fn needs_normalization(v: Ref<'_>, depth: usize) -> Result<bool> {
    if depth > 32 {
        return Err(Error::Limit("Google wire nesting"));
    }
    if let Some(list) = v.as_array() {
        for child in list.iter() {
            if needs_normalization(child, depth + 1)? {
                return Ok(true);
            }
        }
    } else if let Some(obj) = v.as_object() {
        for (key, child) in obj.iter() {
            if alias(key).is_some() || (container(key) && needs_normalization(child, depth + 1)?) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Accept original proto field names alongside lowerCamelCase. A request
/// with both spellings of the same field is ambiguous even if values match.
pub fn normalize_generate_content(v: &mut Value) -> Result<()> {
    normalize(v, 0)
}

fn normalize(v: &mut Value, depth: usize) -> Result<()> {
    if depth > 32 {
        return Err(Error::Limit("Google wire nesting"));
    }
    match v {
        Value::Array(items) => {
            for item in items {
                normalize(item, depth + 1)?;
            }
        }
        Value::Object(obj) => {
            let aliases: Vec<_> = obj
                .keys()
                .filter_map(|k| alias(k).map(|name| (k.clone(), name)))
                .collect();
            for (old, name) in aliases {
                if obj.contains_key(name) {
                    return Err(Error::Invalid(format!(
                        "duplicate Google field {name} and {old}"
                    )));
                }
                let field = obj.remove(&old).expect("existing key");
                obj.insert(name.into(), field);
            }
            for (key, child) in obj.iter_mut() {
                if container(key) {
                    normalize(child, depth + 1)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn normalized(v: Ref<'_>) -> Result<Option<Value>> {
    if !needs_normalization(v, 0)? {
        return Ok(None);
    }
    let mut copy = v.to_owned();
    normalize_generate_content(&mut copy)?;
    Ok(Some(copy))
}
