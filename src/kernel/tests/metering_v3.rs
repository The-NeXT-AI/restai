use restai_kernel::billing::metering::{Measurement, Plan, amount};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    name: String,
    plan: Plan,
    measurements: Vec<Measurement>,
    amount: String,
    upper_bound: String,
    lines: Value,
}
#[test]
fn typescript_golden_fixtures_match_bit_for_bit() {
    let cases: Vec<Fixture> =
        serde_json::from_str(include_str!("fixtures/metering-v3.json")).unwrap();
    for case in cases {
        let (cost, lines) = case.plan.rate(&case.measurements).unwrap();
        assert_eq!(amount(cost).unwrap(), case.amount, "{}", case.name);
        assert_eq!(
            case.plan.upper_bound().unwrap().to_string(),
            case.upper_bound,
            "{}",
            case.name
        );
        assert_eq!(
            serde_json::to_value(lines).unwrap(),
            case.lines,
            "{}",
            case.name
        );
        let mut unknown = case.measurements.clone();
        unknown[0].quantity = None;
        assert!(case.plan.rate(&unknown).is_err(), "{}", case.name);
        let mut duplicate = case.measurements.clone();
        duplicate.push(duplicate[0].clone());
        assert!(case.plan.rate(&duplicate).is_err(), "{}", case.name);
    }
}

#[test]
fn modalities_reconcile_cache_subsets_and_never_relabel_missing_details() {
    use restai_kernel::protocol::realtime::{gemini_http_usage, openai_realtime_usage};
    let gemini = serde_json::json!({"promptTokenCount":20,"candidatesTokenCount":8,"cachedContentTokenCount":5,"thoughtsTokenCount":2,"totalTokenCount":30,
    "promptTokensDetails":[{"modality":"TEXT","tokenCount":10},{"modality":"IMAGE","tokenCount":10}],"cacheTokensDetails":[{"modality":"IMAGE","tokenCount":5}],"candidatesTokensDetails":[{"modality":"AUDIO","tokenCount":8}]});
    let usage = gemini_http_usage(&gemini).unwrap();
    assert_eq!(usage.output.text, 2);
    assert_eq!(usage.input.image, 10);
    assert_eq!(usage.cached.image, 5);
    let mut missing = gemini.clone();
    missing
        .as_object_mut()
        .unwrap()
        .remove("cacheTokensDetails");
    assert!(gemini_http_usage(&missing).is_err());
    let mut residual = gemini.clone();
    residual["promptTokenCount"] = serde_json::json!(21);
    assert!(gemini_http_usage(&residual).is_err());
    let mut overflow = gemini.clone();
    overflow["cacheTokensDetails"][0]["tokenCount"] = serde_json::json!(11);
    overflow["cachedContentTokenCount"] = serde_json::json!(11);
    assert!(gemini_http_usage(&overflow).is_err());
    let invalid = serde_json::json!({"input_tokens":4,"output_tokens":1,"total_tokens":5,"input_token_details":{"text_tokens":3,"cached_tokens":0},"output_token_details":{"text_tokens":1}});
    assert!(openai_realtime_usage(&invalid).is_err());
}

#[test]
fn v3_inline_media_admission_is_not_the_legacy_text_only_proof() {
    use restai_kernel::json::Ref;
    use restai_kernel::protocol::{inspect_metered, inspect_modalities};
    let audio = serde_json::json!({"model":"audio","messages":[{"role":"user","content":[{"type":"input_audio","input_audio":{"data":"AAAA","format":"wav"}}]}],"modalities":["text","audio"],"audio":{"voice":"alloy","format":"pcm16"},"max_tokens":10});
    assert!(inspect_metered("openai", Ref::Compat(&audio), false, "audio").is_err());
    assert_eq!(
        inspect_modalities("openai", Ref::Compat(&audio), false, "audio")
            .unwrap()
            .output_cap,
        Some(10)
    );
    let mut hosted = audio.clone();
    hosted["tools"] = serde_json::json!([{"type":"web_search"}]);
    assert!(inspect_modalities("openai", Ref::Compat(&hosted), false, "audio").is_err());
    let mut tier = audio.clone();
    tier["service_tier"] = serde_json::json!("priority");
    assert!(inspect_modalities("openai", Ref::Compat(&tier), false, "audio").is_err());
    let gemini = serde_json::json!({"contents":[{"role":"user","parts":[{"inlineData":{"mimeType":"image/png","data":"AAAA"}}]}],"generationConfig":{"maxOutputTokens":10,"responseModalities":["TEXT","IMAGE"],"imageConfig":{"imageSize":"1K","aspectRatio":"1:1"}}});
    assert!(inspect_modalities("gemini", Ref::Compat(&gemini), false, "image").is_ok());
    let mut external = gemini.clone();
    external["contents"][0]["parts"][0] =
        serde_json::json!({"fileData":{"fileUri":"files/other-tenant"}});
    assert!(inspect_modalities("gemini", Ref::Compat(&external), false, "image").is_err());
}

#[test]
fn common_openai_audio_and_image_usage_are_disjoint_and_missing_cache_split_is_unknown() {
    use restai_kernel::protocol::realtime::{openai_chat_usage, openai_image_usage};
    let audio = serde_json::json!({"prompt_tokens":20,"completion_tokens":7,"total_tokens":27,"prompt_tokens_details":{"cached_tokens":0,"audio_tokens":12},"completion_tokens_details":{"audio_tokens":5,"reasoning_tokens":1}});
    let usage = openai_chat_usage(&audio).unwrap();
    assert_eq!(usage.input.text, 8);
    assert_eq!(usage.output.text, 2);
    let mut missing = audio.clone();
    missing["prompt_tokens_details"]["cached_tokens"] = serde_json::json!(1);
    assert!(openai_chat_usage(&missing).is_err());
    let image = serde_json::json!({"input_tokens":15,"output_tokens":25,"total_tokens":40,"input_tokens_details":{"text_tokens":5,"image_tokens":10}});
    let usage = openai_image_usage(&image).unwrap();
    assert_eq!(usage.input.image, 10);
    assert_eq!(usage.output.image, 25);
}
