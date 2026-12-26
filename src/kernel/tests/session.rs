#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use restai_kernel::*;
use serde_json::{Value, json};
fn config(target: &str) -> ClientConfig {
    ClientConfig {
        upstream_protocol: target.into(),
        upstream_url: if target == "gemini" {
            "https://example.test/v1beta/models/provider:generateContent".into()
        } else {
            "https://example.test/api".into()
        },
        created_at: 123,
        request_id: Some("test".into()),
        ..Default::default()
    }
}
fn request(stream: bool) -> Vec<u8> {
    serde_json::to_vec(&json!({"model":"alias","max_tokens":32,"stream":stream,
    "stream_options":{"include_usage":true},"messages":[{"role":"user","content":"hi"}]}))
    .unwrap()
}
fn response() -> Vec<u8> {
    serde_json::to_vec(&json!({"id":"m","model":"provider","type":"message","role":"assistant",
    "content":[{"type":"text","text":"你好"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":1}})).unwrap()
}
fn events() -> Vec<u8> {
    [json!({"type":"message_start","message":{"id":"m","model":"provider","usage":{"input_tokens":3,"cache_read_input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"})].into_iter().flat_map(|v|format!("event: {}\ndata: {v}\n\n",v["type"].as_str().unwrap()).into_bytes()).collect()
}
#[test]
fn json_conversion_and_cached_usage_with_exact_decimal_pricing() {
    let mut c = config("anthropic");
    c.pricing = Some(Pricing {
        currency: "USD".into(),
        input_per_million: Some("2".into()),
        output_per_million: Some("8".into()),
        cached_input_per_million: Some("0.5".into()),
        cache_creation_per_million: None,
        cache_writes: None,
        context_tiers: None,
        media_tiers: None,
        max_units: None,
        minimum_units: None,
    });
    let mut s = Session::new(c).unwrap();
    let plan = s.prepare_request(&request(false)).unwrap();
    assert!(!plan.headers.contains_key("authorization"));
    assert!(!plan.headers.contains_key("cookie"));
    let body: Value = serde_json::from_str(&plan.body).unwrap();
    assert_eq!(body["max_tokens"], 32);
    s.start_response(200, "application/json").unwrap();
    assert!(s.push_response(&response()).unwrap().is_empty());
    let result: Value = serde_json::from_slice(&s.finish().unwrap()).unwrap();
    assert_eq!(result["created"], 123);
    assert_eq!(result["model"], "alias");
    assert_eq!(result["choices"][0]["message"]["content"], "你好");
    let billing = s.billing();
    assert_eq!(billing.usage.input_tokens.as_deref(), Some("4"));
    assert_eq!(billing.usage.total_tokens.as_deref(), Some("6"));
    assert_eq!(billing.usage.estimated_amount.as_deref(), Some("0.0000225"));
    assert!(!billing.authoritative);
}
#[test]
fn every_utf8_and_sse_split_boundary_preserves_conversion_and_billing() {
    let wire = events();
    for split in 0..=wire.len() {
        let mut s = Session::new(config("anthropic")).unwrap();
        s.prepare_request(&request(true)).unwrap();
        s.start_response(200, "text/event-stream").unwrap();
        let mut out = s.push_response(&wire[..split]).unwrap();
        if !s.is_complete() {
            out.extend(s.push_response(&wire[split..]).unwrap());
        }
        out.extend(s.finish().unwrap());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("你好"));
        assert!(text.contains("[DONE]"));
        assert_eq!(s.billing().usage.total_tokens.as_deref(), Some("6"));
        assert_eq!(s.state(), SessionState::Completed);
    }
}
#[test]
fn one_byte_utf8_chunks_and_missing_terminal_marker_fail_closed() {
    let wire = events();
    let mut s = Session::new(config("anthropic")).unwrap();
    s.prepare_request(&request(true)).unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    let mut out = Vec::new();
    for byte in &wire {
        out.extend(s.push_response(&[*byte]).unwrap());
    }
    out.extend(s.finish().unwrap());
    assert!(String::from_utf8(out).unwrap().contains("你好"));
    let mut s = Session::new(config("anthropic")).unwrap();
    s.prepare_request(&request(true)).unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    s.push_response(&wire[..wire.len() / 2]).unwrap();
    assert!(s.finish().is_err());
    assert_eq!(s.state(), SessionState::Failed);
}
#[test]
fn repeat_usage_is_a_snapshot_not_an_increment_and_large_counters_are_strings() {
    let mut s = Session::new(config("openai")).unwrap();
    s.prepare_request(&request(true)).unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    let usage =
        b"data: {\"usage\":{\"prompt_tokens\":9007199254740993,\"completion_tokens\":2}}\n\n";
    s.push_response(usage).unwrap();
    let first = s.billing();
    s.push_response(usage).unwrap();
    let second = s.billing();
    assert_eq!(first, second);
    s.push_response(b"data: [DONE]\n\n").unwrap();
    assert_eq!(
        s.billing().usage.total_tokens.as_deref(),
        Some("9007199254740995")
    );
    assert!(s.finish().unwrap().is_empty());
}
#[test]
fn cancellation_keeps_known_usage_and_releases_pending_conversion_state() {
    let mut s = Session::new(config("anthropic")).unwrap();
    s.prepare_request(&request(true)).unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    let wire = events();
    s.push_response(&wire[..wire.windows(2).position(|b| b == b"\n\n").unwrap() + 2])
        .unwrap();
    let bill = s.cancel();
    assert_eq!(bill.state, SessionState::Cancelled);
    assert_eq!(bill.usage.input_tokens.as_deref(), Some("4"));
    assert_eq!(bill.usage.output_tokens.as_deref(), Some("0"));
    assert!(s.push_response(b"other").is_err());
    assert_eq!(s.state(), SessionState::Cancelled);
}
#[test]
fn unknown_usage_does_not_become_fabricated_zero_or_cost() {
    let mut s = Session::new(config("openai")).unwrap();
    s.prepare_request(&request(false)).unwrap();
    s.start_response(200, "application/json").unwrap();
    s.push_response(br#"{"any":"opaque"}"#).unwrap();
    assert_eq!(s.finish().unwrap(), br#"{"any":"opaque"}"#);
    assert!(!s.billing().usage_observed);
    assert_eq!(s.billing().usage.total_tokens, None);
}
#[test]
fn plain_json_preserves_unknown_fields_and_original_request_spans() {
    let mut s = Session::new(config("openai")).unwrap();
    let body = br#" { "model":"a", "messages":[],"unknown":1.230e+04 } "#;
    assert_eq!(s.prepare_request(body).unwrap().body.as_bytes(), body);
}
#[test]
fn limits_invalid_order_and_response_status_are_enforced() {
    let mut c = config("openai");
    c.limits.max_request_bytes = 3;
    let mut s = Session::new(c).unwrap();
    assert!(s.prepare_request(&request(false)).is_err());
    let mut s = Session::new(config("openai")).unwrap();
    assert!(s.push_response(b"x").is_err());
    let mut s = Session::new(config("openai")).unwrap();
    s.prepare_request(&request(false)).unwrap();
    let head = s.start_response(302, "application/json").unwrap();
    assert_eq!(head.status, 502);
    s.push_response(b"secret redirect body").unwrap();
    let error = String::from_utf8(s.finish().unwrap()).unwrap();
    assert!(!error.contains("secret"));
    assert_eq!(s.state(), SessionState::Failed);
}
#[test]
fn event_and_response_size_limits_fail_without_completing() {
    let mut c = config("openai");
    c.limits.max_event_bytes = 10;
    let mut s = Session::new(c).unwrap();
    s.prepare_request(&request(true)).unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    assert!(s.push_response(b"data: very long payload\n\n").is_err());
    assert_eq!(s.state(), SessionState::Failed);
    let mut c = config("openai");
    c.limits.max_response_bytes = 3;
    let mut s = Session::new(c).unwrap();
    s.prepare_request(&request(false)).unwrap();
    s.start_response(200, "application/json").unwrap();
    assert!(s.push_response(b"1234").is_err());
}
#[test]
fn fixed_endpoint_rules_and_gemini_path_metadata_are_portable() {
    let mut c = config("gemini");
    c.client_protocol = "gemini".into();
    c.client_path = "/v1beta/models/client:streamGenerateContent".into();
    let mut s = Session::new(c).unwrap();
    let plan = s
        .prepare_request(br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#)
        .unwrap();
    assert!(plan.url.contains(":streamGenerateContent?alt=sse"));
    assert!(plan.stream);
    let mut c = config("openai");
    c.upstream_url = "http://localhost/api".into();
    assert!(Session::new(c.clone()).is_err());
    c.allow_http = true;
    assert!(Session::new(c).is_ok());
    for url in [
        "https://user:secret@example.test/api",
        "https://example.test/api#fragment",
        "file:///tmp/key",
    ] {
        let mut c = config("openai");
        c.upstream_url = url.into();
        assert!(Session::new(c).is_err());
    }
}
#[test]
fn estimates_use_checked_integer_math_not_float_and_reject_invalid_rates() {
    for rate in ["-1", "NaN", "1e3", "0.1234567890", ".2"] {
        let mut c = config("openai");
        c.pricing = Some(Pricing {
            currency: "USD".into(),
            input_per_million: Some(rate.into()),
            output_per_million: Some("1".into()),
            cached_input_per_million: None,
            cache_creation_per_million: None,
            cache_writes: None,
            context_tiers: None,
            media_tiers: None,
            max_units: None,
            minimum_units: None,
        });
        assert!(Session::new(c).is_err());
    }
}

#[test]
fn native_ledger_is_bounded_revisioned_and_never_accumulates_replayed_usage() {
    let mut s = Session::new(config("openai")).unwrap();
    s.prepare_request(&request(false)).unwrap();
    let initial = s.billing();
    let mut ledger = BillingLedger::new(1).unwrap();
    assert!(ledger.record(initial.clone()).unwrap());
    assert!(!ledger.record(initial.clone()).unwrap());
    s.cancel();
    let final_snapshot = s.billing();
    assert!(ledger.record(final_snapshot).unwrap());
    assert!(!ledger.record(initial).unwrap());
    assert_eq!(ledger.get("test").unwrap().state, SessionState::Cancelled);
    let mut extra = s.billing();
    extra.request_id = "another".into();
    assert!(ledger.record(extra).is_err());
}

#[test]
fn passthrough_streams_also_enforce_output_batch_limit() {
    let mut c = config("openai");
    c.limits.max_output_batch_bytes = 3;
    let mut s = Session::new(c).unwrap();
    s.prepare_request(&request(true)).unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    assert!(s.push_response(b": comment\n\n").is_err());
    assert_eq!(s.state(), SessionState::Failed);
}

#[test]
fn responses_client_json_sse_and_native_terminal_are_supported_without_runtime() {
    let mut c = config("anthropic");
    c.client_protocol = "openai-responses".into();
    c.client_path = "/v1/responses".into();
    let input =
        serde_json::to_vec(&json!({"model":"alias","input":"hi","max_output_tokens":32})).unwrap();
    let mut s = Session::new(c.clone()).unwrap();
    s.prepare_request(&input).unwrap();
    s.start_response(200, "application/json").unwrap();
    s.push_response(&response()).unwrap();
    let out: Value = serde_json::from_slice(&s.finish().unwrap()).unwrap();
    assert_eq!(out["object"], "response");
    assert_eq!(out["created_at"], 123);
    assert_eq!(out["output"][0]["content"][0]["text"], "你好");
    let input = serde_json::to_vec(
        &json!({"model":"alias","input":"hi","max_output_tokens":32,"stream":true}),
    )
    .unwrap();
    let mut s = Session::new(c).unwrap();
    s.prepare_request(&input).unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    let output = s.push_response(&events()).unwrap();
    assert!(s.is_complete());
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("response.completed")
    );
    let native = ClientConfig {
        client_protocol: "openai-responses".into(),
        upstream_protocol: "openai-responses".into(),
        upstream_url: "https://provider.test/v1/responses".into(),
        ..Default::default()
    };
    let mut s = Session::new(native.clone()).unwrap();
    let plan = s.prepare_request(&input).unwrap();
    assert!(!plan.body.contains("stream_options"));
    s.start_response(200, "text/event-stream").unwrap();
    let wire=b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"provider_future_tool\"}]}}\n\n";
    assert_eq!(s.push_response(wire).unwrap(), wire);
    assert!(s.is_complete());
    let mut s = Session::new(native).unwrap();
    s.prepare_request(&input).unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    s.push_response(b": heartbeat\n\n").unwrap();
    assert!(s.finish().is_err());
}

#[test]
fn compatible_session_preserves_shared_options_and_supports_explicit_strict_mode() {
    let input = json!({"model":"alias","messages":[{"role":"user","content":"hi","name":"alice"}],
        "n":4,"vendor_hint":"private","seed":17,"max_output_tokens":64,"temperature":0.25,
        "presence_penalty":0.75,"frequency_penalty":0.5,"logprobs":true,"top_logprobs":2,
        "metadata":{"user_id":"id","hint":"shared"},"service_tier":"default"});
    let bytes = serde_json::to_vec(&input).unwrap();
    for target in [
        "gemini",
        "gemini-interactions",
        "anthropic",
        "openai-responses",
    ] {
        let mut c = config(target);
        if target == "gemini-interactions" {
            c.upstream_url = "https://example.test/v1beta/interactions".into();
        }
        let mut session = Session::new(c.clone()).unwrap();
        let output: Value =
            serde_json::from_str(&session.prepare_request(&bytes).unwrap().body).unwrap();
        assert!(!output.to_string().contains("private"));
        assert!(output.get("n").is_none());
        match target {
            "gemini" => {
                assert_eq!(output["generationConfig"]["maxOutputTokens"], 64);
                assert_eq!(output["generationConfig"]["seed"], 17);
                assert_eq!(output["generationConfig"]["presencePenalty"], 0.75);
                assert_eq!(output["generationConfig"]["frequencyPenalty"], 0.5);
            }
            "gemini-interactions" => {
                assert_eq!(output["generation_config"]["seed"], 17);
                assert_eq!(output["generation_config"]["max_output_tokens"], 64);
                assert!(
                    output["generation_config"]
                        .get("presence_penalty")
                        .is_none()
                );
            }
            "anthropic" => {
                assert_eq!(output["metadata"], json!({"user_id":"id"}));
                assert_eq!(output["max_tokens"], 64);
                assert_eq!(output["messages"][0]["content"][0]["text"], "hi");
                assert_eq!(output["service_tier"], "standard_only");
            }
            _ => {
                assert_eq!(output["metadata"], input["metadata"]);
                assert_eq!(output["top_logprobs"], 2);
                assert_eq!(output["max_output_tokens"], 64);
                assert!(output.get("seed").is_none());
            }
        }
        c.strict_protocol_conversion = true;
        assert!(Session::new(c).unwrap().prepare_request(&bytes).is_err());
    }
}
