use restai_kernel::{
    billing::realtime::{Modality, Pricing, Tokens, Usage},
    protocol::realtime::*,
};
use serde_json::json;
fn prices() -> Pricing {
    Pricing {
        currency: "USD".into(),
        input_per_million: [(Modality::Text, "2".into()), (Modality::Audio, "8".into())].into(),
        cached_input_per_million: [
            (Modality::Text, "0.2".into()),
            (Modality::Audio, "0.5".into()),
        ]
        .into(),
        output_per_million: [(Modality::Text, "4".into()), (Modality::Audio, "16".into())].into(),
    }
}
fn realtime() -> serde_json::Value {
    json!({"input_tokens":30,"output_tokens":7,"total_tokens":37,
        "input_token_details":{"text_tokens":10,"audio_tokens":20,"image_tokens":0,"cached_tokens":5,
            "cached_tokens_details":{"text_tokens":4,"audio_tokens":1,"image_tokens":0}},
        "output_token_details":{"text_tokens":3,"audio_tokens":4}})
}
#[test]
fn modality_prices_and_cached_subsets_are_exact() {
    let usage = openai_realtime_usage(&realtime()).unwrap();
    assert_eq!(prices().cost(&usage).unwrap(), 241_300_000_000);
    assert_eq!(usage.input.total().unwrap(), 30);
    assert_eq!(usage.cached.total().unwrap(), 5);
    assert_eq!(prices().upper_bound(30, 7).unwrap(), 352_000_000_000);
}
#[test]
fn missing_modality_cache_prices_are_not_assumed_free_or_text() {
    let usage = openai_realtime_usage(&realtime()).unwrap();
    let mut p = prices();
    p.cached_input_per_million.remove(&Modality::Audio);
    assert!(p.cost(&usage).is_err());
    let mut p = prices();
    p.input_per_million.remove(&Modality::Audio);
    assert!(p.cost(&usage).is_err());
}
#[test]
fn usage_is_complete_nonnegative_and_reconciles_all_totals() {
    for (path, value) in [
        ("/input_tokens", json!(-1)),
        ("/input_tokens", json!(29)),
        ("/total_tokens", json!(38)),
        ("/output_token_details/audio_tokens", json!(5)),
        ("/input_token_details/cached_tokens", json!(6)),
        (
            "/input_token_details/cached_tokens_details/text_tokens",
            json!(11),
        ),
    ] {
        let mut v = realtime();
        *v.pointer_mut(path).unwrap() = value;
        assert!(openai_realtime_usage(&v).is_err(), "{path}");
    }
    let mut v = realtime();
    v["input_token_details"]["video_tokens"] = json!(1);
    assert!(openai_realtime_usage(&v).is_err());
    assert!(openai_realtime_usage(&json!({"input_tokens":1,"output_tokens":0})).is_err());
}
#[test]
fn responses_reasoning_is_already_in_output_total() {
    let usage = responses_usage(
        &json!({"input_tokens":10,"output_tokens":5,"total_tokens":15,
        "input_tokens_details":{"cached_tokens":2},"output_tokens_details":{"reasoning_tokens":3}}),
    )
    .unwrap();
    assert_eq!(usage.output.text, 5);
    assert_eq!(prices().cost(&usage).unwrap(), 36_400_000_000);
}
#[test]
fn gemini_snapshot_preserves_modalities_and_explicit_thoughts() {
    let v = json!({"promptTokenCount":30,"responseTokenCount":7,"thoughtsTokenCount":2,"totalTokenCount":39,
        "cachedContentTokenCount":5,"promptTokensDetails":[{"modality":"TEXT","tokenCount":10},{"modality":"AUDIO","tokenCount":20}],
        "cacheTokensDetails":[{"modality":"TEXT","tokenCount":4},{"modality":"AUDIO","tokenCount":1}],
        "responseTokensDetails":[{"modality":"TEXT","tokenCount":3},{"modality":"AUDIO","tokenCount":4}]});
    let usage = gemini_usage(&v).unwrap();
    assert_eq!(usage.output.text, 5);
    assert_eq!(prices().cost(&usage).unwrap(), 249_300_000_000);
    let mut v = v;
    v["toolUsePromptTokenCount"] = json!(1);
    assert!(gemini_usage(&v).is_err());
}
#[test]
fn gemini_duplicate_unknown_or_missing_modality_is_rejected() {
    let mut v = json!({"promptTokenCount":1,"responseTokenCount":0,"totalTokenCount":1,
        "promptTokensDetails":[{"modality":"TEXT","tokenCount":1}]});
    assert!(gemini_usage(&v).is_ok());
    v["promptTokensDetails"] =
        json!([{"modality":"TEXT","tokenCount":1},{"modality":"TEXT","tokenCount":0}]);
    assert!(gemini_usage(&v).is_err());
    v["promptTokensDetails"] = json!([{"modality":"OTHER","tokenCount":1}]);
    assert!(gemini_usage(&v).is_err());
    v["promptTokensDetails"] = json!(null);
    assert!(gemini_usage(&v).is_err());
}
#[test]
fn overflow_and_invalid_decimal_never_wrap_or_round_with_float() {
    let a = Usage {
        input: Tokens {
            text: u64::MAX,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(
        a.checked_add(&Usage {
            input: Tokens {
                text: 1,
                ..Default::default()
            },
            ..Default::default()
        })
        .is_err()
    );
    let mut p = prices();
    p.input_per_million.insert(Modality::Text, "-1".into());
    assert!(p.validate().is_err());
    p.input_per_million
        .insert(Modality::Text, "0.0000000001".into());
    assert!(p.validate().is_err());
}
#[test]
fn websocket_adapter_cannot_be_accidentally_used_as_http_session() {
    #[cfg(feature = "protocol-openai")]
    assert!(
        restai_kernel::Session::new(restai_kernel::ClientConfig {
            client_protocol: "openai-realtime".into(),
            upstream_protocol: "openai-realtime".into(),
            ..Default::default()
        })
        .is_err()
    );
}
