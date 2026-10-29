use bytes::Bytes;
use restai_kernel::{json, protocol};
use serde_json::{Value, json};
fn inspect(p: &str, v: &Value) -> bool {
    protocol::inspect_metered(p, json::Ref::Compat(v), false, "m").is_ok()
}
#[test]
fn three_protocol_text_and_function_tools_share_the_same_eligibility_contract() {
    let openai = json!({"model":"m","messages":[{"role":"assistant","content":null,"tool_calls":[{"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]},{"role":"tool","tool_call_id":"c","content":"result"}],"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object"}}}],"max_tokens":32});
    let anthropic = json!({"model":"m","messages":[{"role":"assistant","content":[{"type":"tool_use","id":"c","name":"f","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":"result"}]}],"tools":[{"name":"f","input_schema":{"type":"object"}}],"max_tokens":32});
    let gemini = json!({"contents":[{"role":"model","parts":[{"functionCall":{"id":"c","name":"f","args":{}}}]},{"role":"user","parts":[{"functionResponse":{"id":"c","name":"f","response":{}}}]}],"tools":[{"functionDeclarations":[{"name":"f","parameters":{"type":"object"}}]}],"generationConfig":{"maxOutputTokens":32}});
    for (p, v) in [
        ("openai", openai),
        ("anthropic", anthropic),
        ("gemini", gemini),
    ] {
        assert!(inspect(p, &v), "{p}");
    }
}
#[test]
fn non_token_charges_modalities_duplicates_and_unknown_capabilities_fail_closed() {
    for (p, v) in [
        (
            "openai",
            json!({"model":"m","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"x"}}]}],"max_tokens":4}),
        ),
        (
            "anthropic",
            json!({"model":"m","messages":[{"role":"user","content":"hi"}],"max_tokens":4,"tools":[{"type":"web_search_20250305","name":"web_search"}]}),
        ),
        (
            "gemini",
            json!({"contents":[{"parts":[{"inlineData":{"data":"a"}}]}],"generationConfig":{"maxOutputTokens":4}}),
        ),
    ] {
        assert!(!inspect(p, &v));
    }
    let b = br#"{"model":"m","max_tokens":4,"max_tokens":8,"messages":[]}"#;
    assert!(json::with_slice(b, |v| protocol::inspect_metered("openai", v, false, "m")).is_err());
    assert!(!inspect(
        "openai",
        &json!({"model":"m","messages":[],"max_tokens":4})
    ));
}
#[test]
fn upstream_usage_splice_preserves_unknown_bytes_and_is_idempotent() {
    for b in [
        br#"{ "model":"m", "stream":true, "vendor":1.2300e+02 }"#.as_slice(),
        br#"{"model":"m","stream_options":null}"#.as_slice(),
        br#"{"model":"m","stream_options":{ }}"#.as_slice(),
        br#"{"model":"m","stream_options":{"include_usage":false}}"#.as_slice(),
    ] {
        let input = Bytes::copy_from_slice(b);
        let meta = json::raw::scan(&input, None).unwrap();
        let chain = json::raw::force_usage(input.clone(), &meta, 4096).unwrap();
        let bytes = Bytes::from(
            chain
                .into_iter()
                .flat_map(|b| b.to_vec())
                .collect::<Vec<_>>(),
        );
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["stream_options"]["include_usage"], true);
        if value.get("vendor").is_some() {
            assert!(std::str::from_utf8(&bytes).unwrap().contains("1.2300e+02"));
        }
        let meta = json::raw::scan(&bytes, None).unwrap();
        let unchanged = json::raw::force_usage(bytes.clone(), &meta, 4096).unwrap();
        assert_eq!(unchanged.byte_len(), bytes.len());
        assert!(json::raw::force_usage(input, &meta, 1).is_err() || meta.include_usage);
    }
}
#[test]
fn warmed_borrowed_text_tool_proof_is_zero_allocation() {
    let input=br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object"}}}],"max_tokens":16}"#;
    for _ in 0..100 {
        json::with_slice(input, |v| {
            protocol::inspect_metered("openai", v, false, "m")
        })
        .unwrap();
    }
    let info = allocation_counter::measure(|| {
        for _ in 0..1000 {
            std::hint::black_box(
                json::with_slice(input, |v| {
                    protocol::inspect_metered("openai", v, false, "m")
                })
                .unwrap(),
            );
        }
    });
    assert_eq!(info.count_total, 0);
}
#[test]
fn adapter_eligibility_is_explicit_not_a_provider_name_allowlist() {
    struct Private;
    impl protocol::ProtocolAdapter for Private {
        fn name(&self) -> &str {
            "private"
        }
        fn decode_request(&self, _: Value) -> restai_kernel::Result<protocol::GenerateRequest> {
            unreachable!()
        }
        fn encode_request(&self, _: &protocol::GenerateRequest) -> restai_kernel::Result<Value> {
            unreachable!()
        }
        fn decode_response(&self, _: Value) -> restai_kernel::Result<protocol::Completion> {
            unreachable!()
        }
        fn encode_response(&self, _: &protocol::Completion) -> restai_kernel::Result<Value> {
            unreachable!()
        }
        fn stream_decoder(&self, _: usize) -> Box<dyn protocol::StreamDecoder> {
            unreachable!()
        }
        fn stream_encoder(&self, _: &str, _: bool, _: usize) -> Box<dyn protocol::StreamEncoder> {
            unreachable!()
        }
    }
    use protocol::ProtocolAdapter;
    assert!(!Private.metering_capabilities().trusted_usage);
}

#[test]
fn fused_model_stream_usage_rewrite_is_bounded_and_zero_allocation() {
    let input =
        Bytes::from_static(br#"{"model":"old","messages":[{"role":"user","content":"hi"}]}"#);
    let replacement = Bytes::from_static(br#""new""#);
    let run = || {
        let meta = json::raw::scan(&input, None).unwrap();
        json::raw::rewrite_cached_with_usage(
            input.clone(),
            &meta,
            Some(("new", &replacement)),
            Some(true),
            true,
            4096,
        )
        .unwrap()
    };
    let chain = run();
    let bytes = chain
        .into_iter()
        .flat_map(|b| b.to_vec())
        .collect::<Vec<_>>();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["model"], "new");
    assert_eq!(value["stream"], true);
    assert_eq!(value["stream_options"]["include_usage"], true);
    let info = allocation_counter::measure(|| {
        for _ in 0..1000 {
            std::hint::black_box(run());
        }
    });
    assert_eq!(info.count_total, 0);
    let meta = json::raw::scan(&input, None).unwrap();
    assert!(
        json::raw::rewrite_cached_with_usage(
            input.clone(),
            &meta,
            Some(("new", &replacement)),
            Some(true),
            true,
            1
        )
        .is_err()
    );
}
#[cfg(feature = "protocol-gemini")]
#[test]
fn gemini_billable_counters_include_thinking_and_tool_prompts_and_reject_inconsistent_totals() {
    let mut record = restai_kernel::billing::BillingRecord::default();
    record.observe("gemini",br#"{"usageMetadata":{"promptTokenCount":3,"toolUsePromptTokenCount":1,"candidatesTokenCount":2,"thoughtsTokenCount":1,"totalTokenCount":7}}"#).unwrap();
    assert_eq!(record.input_tokens, Some(4));
    assert_eq!(record.output_tokens, Some(3));
    assert!(record.observe("gemini",br#"{"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":99}}"#).is_err());
    assert!(record.observe("gemini",br#"{"usageMetadata":{"promptTokenCount":18446744073709551615,"toolUsePromptTokenCount":1}}"#).is_err());
}

#[test]
fn invalid_reasoning_controls_are_rejected_even_with_disabled_protocol_features() {
    for (protocol, body) in [
        (
            "openai",
            json!({"model":"m","max_tokens":16,"reasoning_effort":"invalid","messages":[{"role":"user","content":"hi"}]}),
        ),
        (
            "anthropic",
            json!({"model":"m","max_tokens":16,"thinking":{"type":"invalid"},"messages":[{"role":"user","content":"hi"}]}),
        ),
        (
            "gemini",
            json!({"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":16,"thinkingConfig":{"thinkingBudget":-2}}}),
        ),
    ] {
        assert!(!inspect(protocol, &body), "{protocol}");
    }
}
