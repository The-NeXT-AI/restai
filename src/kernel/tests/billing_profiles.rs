//! Price-contract fixtures from docs/billing-design.md §9.
use restai_kernel::billing::{
    BillingRecord,
    metering::{self, Component, Measurement, Plan, Rate, peta},
    rating::{Profile, Profile::*, Tariff, UsageFacts::*, VideoFacts, VideoFormula},
    realtime,
    speech::{Meter, Unit},
};
use serde_json::{Value, json};

fn component(meter: &str, amount: &str, per: u64, maximum: u64) -> Component {
    let unit = metering::unit(meter).unwrap_or(match meter {
        "usage.input.tokens" | "usage.output.tokens" => "token",
        "image.input.count" => "image",
        "document.input.pages" => "page",
        "request.success.count" => "request",
        "voice.creation.count" => "voice",
        "rerank.search_units" => "search_unit",
        _ => "millisecond",
    });
    Component {
        id: meter.into(),
        meter: meter.into(),
        unit: unit.into(),
        rates: vec![Rate {
            when: Default::default(),
            amount: amount.into(),
            per: per.to_string(),
        }],
        quantum: "1".into(),
        scope: "request".into(),
        minimum: "0".into(),
        maximum: maximum.to_string(),
        max_assets: 1,
    }
}
fn price(profile: Profile, components: Vec<Component>) -> Tariff {
    Tariff {
        profile,
        components,
        version: 7,
        served_model: None,
        currency: "USD".into(),
    }
}
fn single(p: Profile, m: &str, a: &str, per: u64, max: u64) -> Tariff {
    price(p, vec![component(m, a, per, max)])
}
fn evidence(c: &Component, quantity: u64, asset: &str) -> Measurement {
    Measurement {
        meter: c.meter.clone(),
        unit: c.unit.clone(),
        asset: asset.into(),
        quantity: Some(quantity.to_string()),
        source: "provider".into(),
        evidence: "provider:terminal".into(),
        dimensions: Default::default(),
    }
}
fn text(profile: Profile) -> Tariff {
    let token = |m, a, max| component(m, a, 1_000_000, max);
    if profile == TextTotals {
        return price(
            profile,
            vec![
                token("usage.input.tokens", "2", 10000),
                token("usage.output.tokens", "8", 1000),
            ],
        );
    }
    if matches!(profile, TextCached | Deepseek) {
        return price(
            profile,
            vec![
                token("text.input.uncached_tokens", "2", 10000),
                token("text.input.cache_read_tokens", "0.2", 10000),
                token("text.output.tokens", "8", 1000),
            ],
        );
    }
    let mut write = token("text.input.cache_write_tokens", "2.5", 10000);
    if matches!(profile, AnthropicTtl | ResponsesTtl) {
        write.scope = "asset".into();
        write.max_assets = 2;
        let ttls = if profile == AnthropicTtl {
            [300, 3600]
        } else {
            [1800, 43200]
        };
        write.rates = ttls
            .into_iter()
            .zip(["2.5", "4"])
            .map(|(ttl, amount)| Rate {
                amount: amount.into(),
                per: "1000000".into(),
                when: json!({"ttlSeconds":ttl}).as_object().unwrap().clone(),
            })
            .collect();
    }
    price(
        profile,
        vec![
            token("text.input.uncached_tokens", "2", 10000),
            token("text.input.cache_read_tokens", "0.2", 10000),
            write,
            token("text.output.tokens", "8", 1000),
        ],
    )
}
#[cfg(any(
    feature = "protocol-typesafe",
    feature = "protocol-cloudflare",
    feature = "protocol-anthropic",
    feature = "protocol-gemini",
    feature = "protocol-openai"
))]
fn observed(protocol: &str, value: Value) -> BillingRecord {
    let mut record = BillingRecord::default();
    record
        .observe(protocol, &serde_json::to_vec(&value).unwrap())
        .unwrap();
    record
}

#[cfg(feature = "protocol-anthropic")]
#[test]
fn anthropic_split_stream_and_json_match_without_changing_legacy_aggregate() {
    let mut usage = json!({"input_tokens":1000,"cache_read_input_tokens":6000,"cache_creation_input_tokens":3000,
                         "cache_creation":{"ephemeral_5m_input_tokens":2000,"ephemeral_1h_input_tokens":1000}});
    let mut stream = observed("anthropic", json!({"message":{"usage":usage}}));
    let tariff = text(AnthropicTtl).compile().unwrap();
    assert!(tariff.rate(Tokens(&stream)).is_err());
    for _ in 0..2 {
        stream
            .observe("anthropic", br#"{"usage":{"output_tokens":500}}"#)
            .unwrap();
    }
    usage["output_tokens"] = json!(500);
    let full = observed("anthropic", json!({"usage":usage}));
    assert_eq!(stream, full);
    assert_eq!(full.total_tokens(), Some(10500));
    assert_eq!(full.cache_write_ttls, None);
    let wire = serde_json::to_value(&full).unwrap();
    assert!(wire.get("provider_details").is_none());
    let aggregate: BillingRecord = serde_json::from_value(wire).unwrap();
    assert!(tariff.rate(Tokens(&aggregate)).is_err());
    let flat = text(Text).compile().unwrap();
    assert_eq!(
        flat.rate(Tokens(&aggregate)).unwrap(),
        flat.rate(Tokens(&full)).unwrap()
    );
    let s = tariff.rate(Tokens(&stream)).unwrap();
    assert_eq!(s.amount, "0.0162");
    assert_eq!(s.upper_bound, "0.11");
    assert_eq!(
        s.lines
            .iter()
            .map(|l| l.amount.as_str())
            .collect::<Vec<_>>(),
        ["0.002", "0.0012", "0.005", "0.004", "0.004"]
    );
    assert_eq!(
        s.lines
            .iter()
            .map(|l| peta(&l.amount).unwrap())
            .sum::<u128>(),
        peta(&s.amount).unwrap()
    );
    for bad in [
        Value::Null,
        json!({"ephemeral_5m_input_tokens":3000}),
        json!({"ephemeral_5m_input_tokens":2000,"ephemeral_1h_input_tokens":900}),
        json!({"unknown":3000}),
    ] {
        usage["cache_creation"] = bad;
        let malformed = observed("anthropic", json!({"usage":usage}));
        assert_eq!(malformed.total_tokens(), Some(10500));
        assert!(tariff.rate(Tokens(&malformed)).is_err());
    }
    stream.observe("anthropic",br#"{"usage":{"cache_creation":{"ephemeral_5m_input_tokens":1900,"ephemeral_1h_input_tokens":1100}}}"#).unwrap();
    assert!(tariff.rate(Tokens(&stream)).is_err());
}

#[test]
fn ttl_zero_requires_evidence_and_exact_lifetimes() {
    let mut r = BillingRecord {
        input_tokens: Some(10),
        output_tokens: Some(0),
        cached_input_tokens: Some(0),
        ..Default::default()
    };
    let mut p = text(AnthropicTtl);
    let t = p.compile().unwrap();
    assert!(t.rate(Tokens(&r)).is_err());
    r.cache_creation_input_tokens = Some(0);
    let s = t.rate(Tokens(&r)).unwrap();
    assert_eq!(s.lines.len(), 5);
    assert_eq!(s.lines[2].billable_quantity, "0");
    assert_eq!(s.lines[3].dimensions["ttlSeconds"], 3600);
    p.components[2].scope = "request".into();
    assert!(p.compile().is_err());
    p.components[2].scope = "asset".into();
    p.components[2].rates[1]
        .when
        .insert("ttlSeconds".into(), json!(60));
    assert!(p.compile().is_err());
}

#[cfg(feature = "protocol-openai")]
#[test]
fn responses_reasoning_is_included_and_cache_is_a_subset() {
    let r = observed(
        "openai-responses",
        json!({"usage":{"input_tokens":10000,"input_tokens_details":{"cached_tokens":6000,"cache_write_tokens":3000,
        "cache_write_tokens_details":{"ttl_30m_tokens":2000,"ttl_12h_tokens":1000}},
        "output_tokens":500,"output_tokens_details":{"reasoning_tokens":300},"total_tokens":10500}}),
    );
    let t = text(ResponsesTtl).compile().unwrap();
    assert_eq!(t.rate(Tokens(&r)).unwrap().amount, "0.0162");
    assert!(
        text(AnthropicTtl)
            .compile()
            .unwrap()
            .rate(Tokens(&r))
            .is_err()
    );
    let lenient = observed(
        "openai-responses",
        json!({"usage":{"input_tokens":2,"input_tokens_details":{"cached_tokens":3},"output_tokens":4}}),
    );
    assert_eq!(lenient.input_tokens, Some(5));
    assert!(
        text(Text)
            .compile()
            .unwrap()
            .rate(Tokens(&lenient))
            .is_err()
    );
}

#[cfg(feature = "protocol-openai")]
#[test]
fn openai_compatible_cache_counters_must_reconcile() {
    let p = text(Deepseek).compile().unwrap();
    let mut v = json!({"usage":{"prompt_tokens":100,"completion_tokens":10,"total_tokens":110,
        "prompt_cache_hit_tokens":70,"prompt_cache_miss_tokens":30}});
    let r = observed("openai", v.clone());
    assert_eq!(p.rate(Tokens(&r)).unwrap().amount, "0.000154");
    assert_eq!(r.cached_input_tokens, None);
    for (k, n) in [
        ("prompt_cache_hit_tokens", 69),
        ("prompt_cache_miss_tokens", 31),
        ("total_tokens", 109),
    ] {
        let mut bad = v.clone();
        bad["usage"][k] = json!(n);
        assert!(p.rate(Tokens(&observed("openai", bad))).is_err());
    }
    v["usage"]["prompt_tokens_details"] = json!({"cached_tokens":69});
    assert!(p.rate(Tokens(&observed("openai", v))).is_err());
    let plain = observed(
        "openai",
        json!({"usage":{"prompt_tokens":10,"completion_tokens":3}}),
    );
    assert!(p.rate(Tokens(&plain)).is_err());
    assert!(
        text(TextCached)
            .compile()
            .unwrap()
            .rate(Tokens(&plain))
            .is_err()
    );
    assert_eq!(
        text(TextTotals)
            .compile()
            .unwrap()
            .rate(Tokens(&plain))
            .unwrap()
            .amount,
        "0.000044"
    );
}

#[cfg(feature = "protocol-gemini")]
#[test]
fn gemini_and_interactions_charge_tools_and_thoughts_once() {
    let t = text(TextTotals).compile().unwrap();
    for r in [
        observed(
            "gemini",
            json!({"usageMetadata":{"promptTokenCount":3,"toolUsePromptTokenCount":1,"candidatesTokenCount":2,"thoughtsTokenCount":1,"totalTokenCount":7}}),
        ),
        observed(
            "gemini-interactions",
            json!({"usage":{"total_input_tokens":3,"total_tool_use_tokens":1,"total_output_tokens":2,"total_thought_tokens":1,"total_tokens":7}}),
        ),
    ] {
        assert_eq!(t.rate(Tokens(&r)).unwrap().amount, "0.000032");
    }
}

#[cfg(feature = "protocol-typesafe")]
#[test]
fn jev_bills_shared_input_once_and_pins_alias() {
    let mut p = single(Jev, "usage.input.tokens", "0.05", 1_000_000, 10000);
    p.served_model = Some("jev-1".into());
    let t = p.compile().unwrap();
    for (i, o, amount) in [(120, 12, "0.000006"), (285, 20, "0.00001425")] {
        let mut r = observed(
            "typesafe-systemone",
            json!({"model":"jev-1","answers":{"a":1,"b":2,"c":false},"usage":{"input_tokens":i,"output_tokens":o}}),
        );
        assert_eq!(r.total_tokens(), Some(i + o));
        assert_eq!(t.rate(Tokens(&r)).unwrap().amount, amount);
        r.output_tokens = None;
        assert!(t.rate(Tokens(&r)).is_err());
    }
    for model in [json!("jev-2"), Value::Null] {
        assert!(
            t.rate(Tokens(&observed(
                "typesafe-systemone",
                json!({"model":model,"usage":{"input_tokens":120,"output_tokens":0}})
            )))
            .is_err()
        );
    }
}

#[cfg(feature = "protocol-cloudflare")]
#[test]
fn clairic_passes_never_multiply_billed_usage() {
    let r = observed(
        "cloudflare-clairic",
        json!({"success":true,"result":{"usage":{"input_tokens":655,"output_tokens":0,"passes":3,"state_tokens":61}}}),
    );
    let t = single(Clairic, "usage.input.tokens", "1", 1_000_000, 1000)
        .compile()
        .unwrap();
    assert_eq!(t.rate(Tokens(&r)).unwrap().amount, "0.000655");
}

#[cfg(feature = "protocol-openai")]
#[test]
fn embeddings_share_input_only_price() {
    let t = single(Embedding, "usage.input.tokens", "0.1", 1_000_000, 1000)
        .compile()
        .unwrap();
    for (protocol, v) in [
        (
            "openai-embeddings",
            json!({"usage":{"prompt_tokens":16,"total_tokens":16}}),
        ),
        (
            "cohere-embeddings",
            json!({"meta":{"billed_units":{"input_tokens":16}}}),
        ),
        (
            "dashscope-embeddings",
            json!({"usage":{"total_tokens":16,"text_tokens":16}}),
        ),
    ] {
        assert_eq!(
            t.rate(Tokens(&observed(protocol, v))).unwrap().amount,
            "0.0000016"
        );
    }
}

#[test]
fn supplier_tokens_and_asr_seconds_are_independent_terminal_proofs() {
    let cost = price(
        SpeechTokens,
        vec![
            component("usage.input.tokens", "4", 1_000_000, 1000),
            component("usage.output.tokens", "8", 1_000_000, 1000),
        ],
    )
    .compile()
    .unwrap();
    let sale = single(AsrDuration, "audio.input.duration", "0.001", 1000, 300000)
        .compile()
        .unwrap();
    for (u, tokens, duration) in [
        (
            json!({"duration":12,"input_tokens":180,"output_tokens":24,"total_tokens":204}),
            true,
            true,
        ),
        (
            json!({"input_tokens":180,"output_tokens":24,"total_tokens":204}),
            true,
            false,
        ),
        (json!({"duration":12}), false, true),
        (Value::Null, false, false),
    ] {
        let mut m = Meter::streaming(Unit::Seconds);
        m.require_coverage(10);
        m.observe(&json!({"header":{"event":"result-generated"},"payload":{"usage":u,"output":{"sentence":{"heartbeat":true}}}}),true).unwrap();
        assert!(cost.rate(Speech(Unit::Seconds, m.usage())).is_err());
        assert!(sale.rate(Speech(Unit::Seconds, m.usage())).is_err());
        m.observe(
            &json!({"header":{"event":"task-finished"},"payload":{"usage":u}}),
            true,
        )
        .unwrap();
        let facts = Speech(Unit::Seconds, m.usage());
        assert_eq!(
            cost.rate(facts).ok().map(|s| s.amount).as_deref(),
            tokens.then_some("0.000912")
        );
        assert_eq!(
            sale.rate(facts).ok().map(|s| s.amount).as_deref(),
            duration.then_some("0.012")
        );
        assert!(
            !serde_json::to_value(m.usage())
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("terminal_tokens")
        );
    }
    let mut m = Meter::new(Unit::Seconds);
    assert!(m.observe(&json!({"header":{"event":"task-finished"},"payload":{"usage":{"input_tokens":180,"output_tokens":24,"total_tokens":205}}}),true).is_err());
}
#[test]
fn tts_uses_provider_characters_not_utf8_length() {
    let mut m = Meter::streaming(Unit::Characters);
    m.require_coverage("湖A9！".chars().count() as u64);
    m.observe(
        &json!({"header":{"event":"task-finished"},"payload":{"usage":{"characters":5}}}),
        true,
    )
    .unwrap();
    let t = single(TtsCharacters, "text.input.characters", "2", 10000, 100)
        .compile()
        .unwrap();
    assert_eq!(
        t.rate(Speech(Unit::Characters, m.usage())).unwrap().amount,
        "0.001"
    );
    assert!(t.rate(Speech(Unit::Seconds, m.usage())).is_err());
}

#[test]
fn generated_music_rounds_per_track_and_rejects_duplicate_assets() {
    let mut p = single(AudioDuration, "audio.output.duration", "0.02", 1000, 20000);
    p.components[0].max_assets = 2;
    let tracks = [
        evidence(&p.components[0], 12100, "a"),
        evidence(&p.components[0], 6200, "b"),
    ];
    assert_eq!(
        p.compile()
            .unwrap()
            .rate(Measurements(&tracks))
            .unwrap()
            .amount,
        "0.366"
    );
    p.components[0].quantum = "1000".into();
    assert_eq!(
        p.compile()
            .unwrap()
            .rate(Measurements(&tracks))
            .unwrap()
            .amount,
        "0.38"
    );
    p.components[0].scope = "asset".into();
    let t = p.compile().unwrap();
    assert_eq!(t.rate(Measurements(&tracks)).unwrap().amount, "0.4");
    assert!(
        t.rate(Measurements(&[tracks[0].clone(), tracks[0].clone()]))
            .is_err()
    );
}

#[test]
fn image_evidence_cannot_mix_count_and_pixels() {
    let p = single(ImageCount, "image.output.count", "0.04", 1, 4);
    let count = evidence(&p.components[0], 1, "image-0");
    let t = p.compile().unwrap();
    assert_eq!(t.rate(Measurements(&[count])).unwrap().amount, "0.04");
    assert!(
        t.rate(Measurements(&[evidence(&p.components[0], 2, "image-0")]))
            .is_err()
    );
    let pixels = single(
        ImagePixels,
        "image.output.pixels",
        "0.02",
        1_000_000,
        4000000,
    );
    let mut m = evidence(&pixels.components[0], 2000000, "image-0");
    m.dimensions = json!({"width":1000,"height":2000})
        .as_object()
        .unwrap()
        .clone();
    let t = pixels.compile().unwrap();
    assert_eq!(
        t.rate(Measurements(std::slice::from_ref(&m)))
            .unwrap()
            .amount,
        "0.04"
    );
    m.dimensions.insert("height".into(), json!(2001));
    assert!(t.rate(Measurements(&[m])).is_err());
    assert!(
        price(ImageCount, [p.components, pixels.components].concat())
            .compile()
            .is_err()
    );
}
#[test]
fn multimodal_disjoint_text_audio_image_video_cache_lanes() {
    let mut u = realtime::Usage {
        input: realtime::Tokens {
            text: 100,
            audio: 50,
            image: 80,
            video: 20,
        },
        cached: realtime::Tokens {
            text: 10,
            audio: 5,
            image: 8,
            video: 2,
        },
        output: realtime::Tokens {
            text: 10,
            audio: 20,
            image: 10,
            video: 10,
        },
    };
    let lanes = metering::modality_measurements(&u)
        .unwrap()
        .iter()
        .map(|m| {
            component(
                &m.meter,
                if m.meter.contains("cache_read") {
                    "0.1"
                } else {
                    "1"
                },
                1000000,
                1000,
            )
        })
        .collect();
    let t = price(ModalityTokens, lanes).compile().unwrap();
    let s = t.rate(Modalities(&u)).unwrap();
    assert_eq!(s.lines.len(), 12);
    assert_eq!(s.amount, "0.0002775");
    let mut r = BillingRecord {
        modality_usage: Some(u.clone()),
        input_tokens: Some(250),
        output_tokens: Some(50),
        ..Default::default()
    };
    assert_eq!(s, t.rate(Tokens(&r)).unwrap());
    r.input_tokens = Some(251);
    assert!(t.rate(Tokens(&r)).is_err());
    u.cached.audio = 51;
    assert!(t.rate(Modalities(&u)).is_err());
}

#[test]
fn video_duration_total_reference_and_tokens_are_alternatives() {
    let mut v = VideoFacts {
        input_ms: Some(3000),
        output_ms: Some(5000),
        has_reference: Some(true),
        billed_tokens: Some(20000),
        ..Default::default()
    };
    for (p, m, ms, max, amount, bound) in [
        (
            VideoDuration,
            "video.output.duration",
            5000,
            8000,
            "2.5",
            "4",
        ),
        (VideoTotal, "video.billable.duration", 8000, 14000, "4", "7"),
        (
            VideoReference,
            "video.billable.duration",
            10000,
            16000,
            "5",
            "8",
        ),
        (VideoTokens, "video.output.tokens", 0, 30000, "1", "1.5"),
    ] {
        let (a, per) = if p == VideoTokens {
            ("50", 1000000)
        } else {
            ("0.5", 1000)
        };
        let t = single(p, m, a, per, max).compile().unwrap();
        v.billed_ms = Some(ms);
        let s = t.rate(Video(&v)).unwrap();
        assert_eq!((s.amount.as_str(), s.upper_bound.as_str()), (amount, bound));
        v.billed_ms = Some(ms + 1);
        if matches!(p, VideoReference | VideoTotal) {
            assert!(t.rate(Video(&v)).is_err());
        }
    }
    let t = single(
        VideoReference,
        "video.billable.duration",
        "0.5",
        1000,
        16000,
    )
    .compile()
    .unwrap();
    v.input_ms = Some(0);
    v.has_reference = Some(false);
    v.billed_ms = Some(5000);
    assert_eq!(t.rate(Video(&v)).unwrap().amount, "2.5");
    v.has_reference = None;
    assert!(t.rate(Video(&v)).is_err());
}
#[test]
fn video_monotone_ceiling_overflow_and_mixed_input() {
    for formula in [
        VideoFormula::Output,
        VideoFormula::Total,
        VideoFormula::Reference,
    ] {
        let upper = formula.milliseconds(6000, 8000, true).unwrap();
        for i in (0..=6000).step_by(25) {
            for o in (25..=8000).step_by(25) {
                assert!(formula.milliseconds(i, o, true).unwrap() <= upper);
                assert_eq!(formula.milliseconds(0, o, false).unwrap(), o);
            }
        }
        assert!(formula.milliseconds(1000, 5000, false).is_err());
        assert!(formula.milliseconds(0, 0, false).is_err());
    }
    assert!(
        VideoFormula::Reference
            .milliseconds(u64::MAX, 1, true)
            .is_err()
    );
    let t = price(
        VideoMixed,
        vec![
            component("video.input.duration", "0.1", 1000, 6000),
            component("video.output.duration", "0.5", 1000, 8000),
            component("image.input.count", "0.05", 1, 3),
        ],
    )
    .compile()
    .unwrap();
    let mut v = VideoFacts {
        input_ms: Some(3000),
        output_ms: Some(5000),
        input_images: Some(2),
        ..Default::default()
    };
    assert_eq!(t.rate(Video(&v)).unwrap().amount, "2.9");
    v.input_images = None;
    assert!(t.rate(Video(&v)).is_err());
}
#[test]
fn dimensions_version_maximum_and_absent_quantities_fail_closed() {
    let mut p = single(VideoDuration, "video.output.duration", "0.5", 1000, 8000);
    p.served_model = Some("model-a".into());
    p.components[0].rates[0].when = json!({"resolution":"720p","audio":true})
        .as_object()
        .unwrap()
        .clone();
    let t = p.compile().unwrap();
    let mut v = VideoFacts {
        output_ms: Some(8000),
        resolution: Some("720p".into()),
        audio: Some(true),
        served_model: Some("model-b".into()),
        ..Default::default()
    };
    assert!(t.rate(Video(&v)).is_err());
    v.served_model = Some("model-a".into());
    assert_eq!(
        peta(&t.rate(Video(&v)).unwrap().amount).unwrap(),
        t.upper_bound_peta()
    );
    v.output_ms = Some(8001);
    assert!(t.rate(Video(&v)).is_err());
    v.output_ms = Some(7999);
    v.audio = None;
    assert!(t.rate(Video(&v)).is_err());
    p.version = 0;
    assert!(p.compile().is_err());
}

#[test]
fn negotiated_v3_token_pair_rates_input_once_and_preserves_output() {
    let plan = Plan {
        schema: 3,
        limits: Some(json!({"decision":{"max_items":3,"max_request_bytes":4096}})),
        currency: "USD".into(),
        components: vec![
            component("usage.input.tokens", "1", 1_000_000, 1024),
            component("usage.output.tokens", "0", 1_000_000, 1024),
        ],
    };
    let mut values = vec![
        evidence(&plan.components[0], 120, "request"),
        evidence(&plan.components[1], 12, "request"),
    ];
    let (amount, lines) = plan.rate(&values).unwrap();
    assert_eq!(amount, 120_000_000_000);
    assert_eq!(lines.len(), 2);
    values.push(values[0].clone());
    assert!(plan.rate(&values).is_err());
}

#[test]
fn local_meters_are_not_v3_wire_extensions() {
    for (p, m) in [
        (SearchUnits, "rerank.search_units"),
        (VoiceCreation, "voice.creation.count"),
        (DocumentPages, "document.input.pages"),
        (SuccessfulRequest, "request.success.count"),
    ] {
        let spec = single(p, m, "0.01", 1, 100);
        let mut e = evidence(&spec.components[0], 1, "resource-1");
        let t = spec.compile().unwrap();
        assert_eq!(
            t.rate(Measurements(std::slice::from_ref(&e)))
                .unwrap()
                .amount,
            "0.01"
        );
        e.quantity = None;
        assert!(t.rate(Measurements(&[e])).is_err());
        assert!(
            Plan {
                schema: 3,
                limits: None,
                currency: "USD".into(),
                components: spec.components
            }
            .validate()
            .is_err()
        );
    }
}

#[cfg(feature = "protocol-openai")]
#[test]
fn duplicate_keys_and_regressing_snapshots_never_produce_a_price() {
    let t = text(TextTotals).compile().unwrap();
    let mut r = BillingRecord::default();
    r.observe(
        "openai",
        br#"{"usage":{"prompt_tokens":12,"prompt_tokens":10,"completion_tokens":1}}"#,
    )
    .unwrap();
    assert!(t.rate(Tokens(&r)).is_err());
    let mut r = observed(
        "openai",
        json!({"usage":{"prompt_tokens":100,"completion_tokens":10}}),
    );
    for n in [9, 12] {
        r.observe(
            "openai",
            &serde_json::to_vec(&json!({"usage":{"completion_tokens":n}})).unwrap(),
        )
        .unwrap();
        assert_eq!(r.output_tokens, Some(n));
        assert!(t.rate(Tokens(&r)).is_err());
    }
}
#[cfg(feature = "protocol-openai")]
#[test]
fn retrieval_counters_require_an_unambiguous_native_unit() {
    use restai_kernel::protocol::operations::retrieval_usage::rerank;
    let tokens = single(RerankTokens, "usage.input.tokens", "1", 1000000, 10000)
        .compile()
        .unwrap();
    for (protocol, body) in [
        (
            "cohere-rerank",
            json!({"meta":{"billed_units":{"input_tokens":128}}}),
        ),
        ("dashscope-rerank", json!({"usage":{"total_tokens":128}})),
    ] {
        let m = rerank(protocol, &serde_json::to_vec(&body).unwrap()).unwrap();
        assert_eq!(tokens.rate(Measurements(&[m])).unwrap().amount, "0.000128");
    }
    for bad in [
        r#"{"meta":{"billed_units":{"search_units":1,"input_tokens":10}}}"#,
        r#"{"meta":{"billed_units":{"input_tokens":5,"input_tokens":5}}}"#,
        r#"{"usage":{"total_tokens":3}}"#,
    ] {
        assert!(rerank("cohere-rerank", bad.as_bytes()).is_err());
    }
}
#[test]
fn native_video_quotes_match_preview_for_partial_and_complete_delivery() {
    use restai_kernel::billing::video::*;
    let quote = VideoQuote {
        sale: None,
        model: "fixed".into(),
        provider: VideoProvider::Veo,
        currency: "USD".into(),
        price_version: 1,
        seconds: 4,
        count: 2,
        rate: VideoRate {
            resolution: "720p".into(),
            audio: None,
            per_second: "0.1".into(),
        },
        refund_failed: false,
        refund_rejected: false,
    };
    let mut r = VideoResult {
        usage: None,
        resource: "models/fixed/operations/job".into(),
        state: VideoState::Completed,
        seconds: None,
        count: 1,
        resolution: None,
    };
    let mut p = single(VideoDuration, "video.output.duration", "0.1", 1000, 4000);
    p.components[0].scope = "asset".into();
    p.components[0].max_assets = 2;
    let t = p.compile().unwrap();
    assert_eq!(t.upper_bound_peta(), quote.reserved_peta().unwrap());
    for count in [1, 2] {
        r.count = count;
        let facts = VideoFacts::completed(&quote, &r).unwrap();
        let s = t.rate(Video(&facts)).unwrap();
        assert_eq!(s.lines.len(), count as usize);
        assert_eq!(Some(peta(&s.amount).unwrap()), quote.charge(&r).unwrap());
    }
    r.count = 3;
    assert!(VideoFacts::completed(&quote, &r).is_err());
    r.state = VideoState::Pending;
    assert!(VideoFacts::completed(&quote, &r).is_err());
}
#[test]
fn legacy_context_thresholds_and_zero_rates_remain_exact() {
    let original: restai_kernel::billing::Pricing = serde_json::from_value(json!({
    "currency":"USD","input_per_million":"2","output_per_million":"8",
    "context_tiers":[
        {"up_to_tokens":200000,"input_per_million":"2","output_per_million":"8"},
        {"up_to_tokens":null,"input_per_million":"4","output_per_million":"12"}
    ]}))
    .unwrap();
    let mut r = BillingRecord {
        output_tokens: Some(1000),
        ..Default::default()
    };
    for (n, amount) in [
        (199999, "0.407998"),
        (200000, "0.408"),
        (200001, "0.812004"),
    ] {
        r.input_tokens = Some(n);
        assert_eq!(original.estimate(&r).unwrap().as_deref(), Some(amount));
    }
    let free = single(Jev, "usage.input.tokens", "0", 1000000, 300000)
        .compile()
        .unwrap();
    assert_eq!(free.rate(Tokens(&r)).unwrap().amount, "0");
    r.input_tokens = None;
    assert!(free.rate(Tokens(&r)).is_err());
}

#[cfg(feature = "protocol-anthropic")]
#[test]
fn negotiated_portal_ttl_and_local_price_have_the_same_single_terminal_amount() {
    use restai_kernel::billing::rating::Contract;
    let t = text(AnthropicTtl);
    let local = Contract::Local(Box::new(t.compile().unwrap()));
    let plan = Plan {
        schema: 3,
        limits: None,
        currency: "USD".into(),
        components: t.components,
    };
    let portal = Contract::portal(&plan).unwrap();
    let input = observed(
        "anthropic",
        json!({"usage":{"input_tokens":1000,"cache_read_input_tokens":6000,"cache_creation_input_tokens":3000,
        "cache_creation":{"ephemeral_5m_input_tokens":2000,"ephemeral_1h_input_tokens":1000},"output_tokens":500}}),
    );
    let values = portal.text_measurements(&input).unwrap().unwrap();
    assert_eq!(values.len(), 5);
    let amount = peta("0.0162").unwrap();
    assert_eq!(
        local.settle(&input, None, amount).unwrap().unwrap().peta,
        amount
    );
    assert_eq!(
        portal
            .settle(&input, Some(&values), amount)
            .unwrap()
            .unwrap()
            .peta,
        amount
    );
    assert_eq!(
        portal.upper_bound(0, 0).unwrap(),
        local.upper_bound(0, 0).unwrap()
    );
    assert!(portal.settle(&input, Some(&values), amount - 1).is_err());
    assert!(local.settle(&input, None, amount - 1).is_err());
    assert!(portal.settle(&input, None, amount).unwrap().is_none());
    assert!(local.settle(&input, Some(&values), amount).is_err());
    let mut unknown = input.clone();
    unknown.provider_details = None;
    assert!(portal.text_measurements(&unknown).unwrap().is_none());
    let aggregate = restai_kernel::billing::rating::aggregate_text(&input)
        .unwrap()
        .unwrap();
    assert_eq!(aggregate.len(), 4);
    assert_eq!(aggregate[3].quantity.as_deref(), Some("3000"));
}
