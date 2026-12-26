use restai_kernel::billing::video::*;
use serde_json::json;
fn pricing(provider: VideoProvider) -> VideoPricing {
    VideoPricing {
        tariff: None,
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

fn itemized(profile: &str) -> VideoPricing {
    let mut p = pricing(VideoProvider::Veo);
    p.max_videos = 1;
    p.rates[0].per_second.clear();
    let lane = |meter: &str, unit: &str, maximum: u64, amount: &str, per: u64| {
        json!({
            "id":meter,"meter":meter,"unit":unit,"scope":"request","maxAssets":1,
            "minimum":"0","maximum":maximum.to_string(),"quantum":"1",
            "rates":[{"when":{"resolution":"720p"},"amount":amount,"per":per.to_string()}]
        })
    };
    let components = match profile {
        "video-duration" => vec![lane(
            "video.output.duration",
            "millisecond",
            8000,
            "0.5",
            1000,
        )],
        "video-tokens" => vec![lane("video.output.tokens", "token", 30000, "50", 1000000)],
        "video-total" | "video-reference" => vec![lane(
            "video.billable.duration",
            "millisecond",
            16000,
            "0.5",
            1000,
        )],
        _ => vec![
            lane("video.input.duration", "millisecond", 6000, "0.1", 1000),
            lane("video.output.duration", "millisecond", 8000, "0.5", 1000),
            lane("image.input.count", "image", 3, "0.2", 1),
        ],
    };
    p.tariff = Some(
        serde_json::from_value(json!({
            "max_input_ms":if matches!(profile,"video-tokens"|"video-duration"){0}else{6000},
            "price":{"profile":profile,"components":components,"version":7,"currency":"USD"}
        }))
        .unwrap(),
    );
    p
}
fn input_with_reference() -> serde_json::Value {
    json!({"instances":[{"prompt":"x","video":{"bytesBase64Encoded":"AA=="},"image":{"bytesBase64Encoded":"AA=="}}],
        "parameters":{"durationSeconds":8,"sampleCount":1,"resolution":"720p"}})
}
fn video_proof(usage: serde_json::Value) -> serde_json::Value {
    json!({"name":"models/fixed-model/operations/v1","done":true,"response":{
        "generateVideoResponse":{"generatedSamples":[{"video":{"uri":"https://mock.invalid/a"}}]},
        "usage":usage
    }})
}
#[test]
fn itemized_video_contracts_are_exclusive_and_use_one_formula_for_hold_and_final() {
    for (profile, hold, amount, count) in [
        ("video-total", "7", "4", 1),
        ("video-reference", "8", "5", 1),
        ("video-mixed", "4.8", "3", 3),
        ("video-tokens", "1.5", "1", 1),
    ] {
        let p = itemized(profile);
        let quote = p.quote_request(&input_with_reference()).unwrap();
        assert_eq!(
            restai_kernel::billing::metering::amount(quote.reserved_peta().unwrap()).unwrap(),
            hold
        );
        let result=quote.decode_result(&video_proof(json!({
            "input_video_duration":"3.000","output_video_duration":5,"has_reference":true,
            "input_image_count":1,"video_count":1,"duration":if profile=="video-reference"{10}else{8},
            "completion_tokens":20000,"total_tokens":20000
        }))).unwrap();
        let charge = quote.settle(&result).unwrap().unwrap();
        let s = charge.statement.unwrap();
        assert_eq!(s.lines.len(), count);
        assert_eq!(s.amount, amount);
        assert_eq!(s.upper_bound, hold);
        if profile == "video-tokens" {
            assert_eq!(s.lines[0].actual_quantity, None);
        }
        let missing = quote.decode_result(&video_proof(json!({}))).unwrap();
        assert!(quote.settle(&missing).unwrap().is_none());
    }
}
#[test]
fn itemized_video_rejects_unfunded_dimensions_and_conflicting_supplier_facts() {
    let p = itemized("video-reference");
    let q = p.quote_request(&input_with_reference()).unwrap();
    for bad in [
        json!({"input_video_duration":3,"output_video_duration":5,"duration":8,"has_reference":true}),
        json!({"input_video_duration":3,"output_video_duration":5,"duration":10,"has_reference":false}),
        json!({"input_video_duration":"6.001","output_video_duration":5,"duration":"11.001","has_reference":true}),
    ] {
        let r = q.decode_result(&video_proof(bad)).unwrap();
        assert!(q.charge(&r).is_err());
    }
    let mut input = input_with_reference();
    input["instances"][0]
        .as_object_mut()
        .unwrap()
        .remove("video");
    let q = p.quote_request(&input).unwrap();
    assert_eq!(q.reserved_peta().unwrap(), 4_000_000_000_000_000);
    let r=q.decode_result(&video_proof(json!({"input_video_duration":0,"output_video_duration":"5.125","duration":"5.125","has_reference":false}))).unwrap();
    assert_eq!(q.charge(&r).unwrap(), Some(2_562_500_000_000_000));
    let mut p = itemized("video-tokens");
    let q = p.quote_request(&input).unwrap();
    assert!(
        q.decode_result(&video_proof(
            json!({"completion_tokens":5,"total_tokens":6})
        ))
        .is_err()
    );
    p.rates[0].per_second = "1".into();
    assert!(p.validate().is_err());
    p.rates[0].per_second.clear();
    p.tariff.as_mut().unwrap().price.components[0].minimum = "500".into();
    assert!(p.validate().is_err());
    let mut p = itemized("video-total");
    p.tariff.as_mut().unwrap().price.components[0].maximum = "9000".into();
    assert!(p.validate().is_err());
}
#[test]
fn itemized_duration_rounds_each_successful_clip_once() {
    let mut p = itemized("video-duration");
    p.max_videos = 2;
    let c = &mut p.tariff.as_mut().unwrap().price.components[0];
    c.max_assets = 2;
    c.scope = "asset".into();
    c.quantum = "2000".into();
    let q = p.quote_dimensions(3, 2, "720p", None).unwrap();
    assert_eq!(q.reserved_peta().unwrap(), 4_000_000_000_000_000);
    let result = q.decode_result(&video_proof(json!({}))).unwrap();
    let statement = q.settle(&result).unwrap().unwrap().statement.unwrap();
    assert_eq!(statement.lines.len(), 1);
    assert_eq!(statement.lines[0].billable_quantity, "4000");
    assert_eq!(statement.amount, "2");
}

#[test]
fn reference_mode_selects_a_single_rate_and_funds_the_more_expensive_case() {
    let mut p = itemized("video-reference");
    let rates = &mut p.tariff.as_mut().unwrap().price.components[0].rates;
    rates[0].when.insert("mode".into(), json!("reference"));
    let mut standard = rates[0].clone();
    standard.when.insert("mode".into(), json!("standard"));
    standard.amount = "2".into();
    rates.push(standard);
    assert_eq!(
        p.maximum_reservation(&p.rates[0]).unwrap(),
        16_000_000_000_000_000
    );
    let q = p.quote_request(&input_with_reference()).unwrap();
    assert_eq!(q.reserved_peta().unwrap(), 8_000_000_000_000_000);
    let r = q
        .decode_result(&video_proof(json!({
            "input_video_duration":3,"output_video_duration":5,"duration":10,"has_reference":true
        })))
        .unwrap();
    assert_eq!(q.charge(&r).unwrap(), Some(5_000_000_000_000_000));
    p.tariff.as_mut().unwrap().price.components[0]
        .rates
        .remove(0);
    assert!(p.validate().is_err());
}
