use restai_kernel::billing::video::*;
use serde_json::json;
fn pricing(provider: VideoProvider) -> VideoPricing {
    VideoPricing {
        model: "fixed-model".into(),
        provider,
        currency: "USD".into(),
        price_version: 7,
        max_seconds: 8,
        max_videos: if provider == VideoProvider::Openai {
            1
        } else {
            2
        },
        rates: vec![VideoRate {
            resolution: if provider == VideoProvider::Openai {
                "720x1280"
            } else {
                "720p"
            }
            .into(),
            audio: None,
            per_second: "0.1".into(),
        }],
        refund_failed: false,
        refund_rejected: false,
    }
}
#[test]
fn exact_seconds_are_not_tokens_and_rates_are_decimal() {
    let p = pricing(VideoProvider::Openai);
    let q = p
        .quote_request(&json!({"prompt":"movie","seconds":"4","size":"720x1280"}))
        .unwrap();
    assert_eq!(q.reserved_peta().unwrap(), 400_000_000_000_000);
    let result=VideoResult::decode(VideoProvider::Openai,"fixed-model",&json!({"id":"video_1","status":"completed","model":"fixed-model","seconds":"2","size":"720x1280"})).unwrap();
    assert_eq!(q.charge(&result).unwrap(), Some(200_000_000_000_000));
    let mut p = p;
    p.rates[0].per_second = "0.000000001".into();
    assert_eq!(
        p.quote_dimensions(1, 1, "720x1280", None)
            .unwrap()
            .reserved_peta()
            .unwrap(),
        1_000_000
    );
}
#[test]
fn unknown_dimensions_defaults_and_unbounded_options_fail_closed() {
    let p = pricing(VideoProvider::Openai);
    for v in [
        json!({"prompt":"x"}),
        json!({"prompt":"x","seconds":9,"size":"720x1280"}),
        json!({"prompt":"x","seconds":4,"size":"unknown"}),
        json!({"prompt":"x","seconds":4,"size":"720x1280","n":2}),
        json!({"prompt":"x","seconds":-1,"size":"720x1280"}),
    ] {
        assert!(p.quote_request(&v).is_err(), "{v}");
    }
}
#[test]
fn result_identity_units_and_status_must_be_trusted() {
    let p = pricing(VideoProvider::Openai);
    let q = p.quote_dimensions(4, 1, "720x1280", None).unwrap();
    for v in [
        json!({"id":"video_1","status":"completed","model":"another","seconds":"4","size":"720x1280"}),
        json!({"id":"../bad","status":"queued"}),
        json!({"id":"video_1","status":"unknown"}),
    ] {
        assert!(VideoResult::decode(VideoProvider::Openai, "fixed-model", &v).is_err());
    }
    for v in [
        json!({"id":"video_1","status":"completed","seconds":"8","size":"720x1280"}),
        json!({"id":"video_1","status":"completed","seconds":"4","size":"1080x1920"}),
        json!({"id":"video_1","status":"completed"}),
    ] {
        let result = VideoResult::decode(VideoProvider::Openai, "fixed-model", &v).unwrap();
        assert!(q.charge(&result).is_err());
    }
}
#[test]
fn failure_is_unknown_unless_refund_contract_is_explicit() {
    let mut p = pricing(VideoProvider::Openai);
    let result = VideoResult::decode(
        VideoProvider::Openai,
        "fixed-model",
        &json!({"id":"v1","status":"failed"}),
    )
    .unwrap();
    assert_eq!(
        p.quote_dimensions(4, 1, "720x1280", None)
            .unwrap()
            .charge(&result)
            .unwrap(),
        None
    );
    p.refund_failed = true;
    assert_eq!(
        p.quote_dimensions(4, 1, "720x1280", None)
            .unwrap()
            .charge(&result)
            .unwrap(),
        Some(0)
    );
}
#[test]
fn veo_rest_partial_outputs_charge_only_generated_samples() {
    let p = pricing(VideoProvider::Veo);
    let q=p.quote_request(&json!({"instances":[{"prompt":"x"}],"parameters":{"durationSeconds":4,"sampleCount":2,"resolution":"720p"}})).unwrap();
    assert_eq!(q.reserved_peta().unwrap(), 800_000_000_000_000);
    let r=VideoResult::decode(VideoProvider::Veo,"fixed-model",&json!({"name":"models/fixed-model/operations/j1","done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{"uri":"https://never-fetched.invalid/v"}}]}}})).unwrap();
    assert_eq!(q.charge(&r).unwrap(), Some(400_000_000_000_000));
    let missing = VideoResult::decode(
        VideoProvider::Veo,
        "fixed-model",
        &json!({"name":"operations/j1","done":true,"response":{}}),
    );
    assert!(missing.is_err());
}
#[test]
fn audio_rate_and_sample_count_are_explicit() {
    let mut p = pricing(VideoProvider::Veo);
    p.rates[0].audio = Some(true);
    assert!(p.quote_request(&json!({"instances":[{"prompt":"x"}],"parameters":{"durationSeconds":4,"sampleCount":1,"resolution":"720p"}})).is_err());
    assert!(p.quote_request(&json!({"instances":[{"prompt":"x"}],"parameters":{"durationSeconds":4,"sampleCount":1,"resolution":"720p","generateAudio":true}})).is_ok());
    assert!(p.quote_request(&json!({"instances":[{"prompt":"x"}],"parameters":{"durationSeconds":4,"numberOfVideos":2,"resolution":"720p","generateAudio":true}})).is_err());
}
#[test]
fn invalid_prices_and_duplicate_tiers_are_rejected() {
    for rate in ["-1", "NaN", "0.1234567891", "1e-3"] {
        let mut p = pricing(VideoProvider::Openai);
        p.rates[0].per_second = rate.into();
        assert!(p.validate().is_err());
    }
    let mut p = pricing(VideoProvider::Openai);
    p.rates.push(p.rates[0].clone());
    assert!(p.validate().is_err());
}

#[test]
fn malformed_veo_failures_and_empty_samples_are_not_free_completion_proofs() {
    for v in [
        json!({"name":"operations/j1","done":true,"error":{}}),
        json!({"name":"operations/j1","done":true,"response":{"generateVideoResponse":{"generatedSamples":[]}}}),
        json!({"name":"operations/j1","done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{}}]}}}),
    ] {
        assert!(
            VideoResult::decode(VideoProvider::Veo, "fixed-model", &v).is_err(),
            "{v}"
        );
    }
    let filtered=VideoResult::decode(VideoProvider::Veo,"fixed-model",&json!({"name":"operations/j1","done":true,"response":{"generateVideoResponse":{"generatedSamples":[],"raiMediaFilteredCount":1}}})).unwrap();
    assert_eq!(filtered.state, VideoState::Failed);
}
