#![cfg(feature = "protocol-gemini")]
use restai_kernel::{
    ClientConfig, Session,
    billing::BillingRecord,
    protocol::{
        self, Completion, Content, Delta, GenerateRequest, Message, ProtocolAdapter, StopReason,
        Usage,
    },
    sse::Event,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
const NAME: &str = "gemini-interactions";
fn adapter() -> protocol::interactions::Adapter {
    protocol::interactions::Adapter
}
fn request() -> GenerateRequest {
    GenerateRequest {
        openai_options: None,
        generation_options: Default::default(),
        reasoning: None,
        model: "test".into(),
        messages: vec![Message {
            role: "user".into(),
            content: vec![Content::Text("你好".into())],
        }],
        stream: true,
        max_tokens: Some(32),
        temperature: Some(0.2),
        top_p: Some(0.9),
        stop: vec![],
        tools: vec![],
        tool_choice: None,
        parallel_tool_calls: None,
        output_format: None,
        legacy_function_calls: false,
        verbosity: None,
        include_usage: true,
    }
}
fn completion() -> Completion {
    Completion {
        openai_metadata: None,
        id: "int_1".into(),
        model: "test".into(),
        content: vec![Content::Text("你好".into())],
        reason: StopReason::Stop,
        usage: Usage::new(3, 2),
    }
}
fn event(v: Value) -> Event {
    Event::json(v["event_type"].as_str(), &v).unwrap()
}
fn created() -> Event {
    event(
        json!({"event_type":"interaction.created","interaction":{"id":"int_1","model":"test","status":"in_progress"}}),
    )
}
fn terminal(status: &str) -> Event {
    event(
        json!({"event_type":"interaction.completed","interaction":{"id":"int_1","model":"test","status":status,"usage":{"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5}}}),
    )
}
fn text_events() -> Vec<Event> {
    vec![
        created(),
        event(json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}})),
        event(json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"你好"}})),
        event(json!({"event_type":"step.stop","index":0})),
        terminal("completed"),
    ]
}
fn all_adapters() -> Vec<std::sync::Arc<dyn ProtocolAdapter>> {
    ["openai", "openai-responses", "anthropic", "gemini", NAME]
        .into_iter()
        .filter_map(|n| protocol::builtin_adapter(n).ok())
        .collect()
}
#[test]
fn feature_registration_transport_and_explicit_metering_boundary() {
    assert_eq!(protocol::builtin_adapter(NAME).unwrap().name(), NAME);
    assert!(restai_kernel::compiled_protocols().contains(&NAME));
    let a = adapter();
    assert!(!a.metering_capabilities().bounded_text_tools);
    assert!(a.metering_capabilities().trusted_usage);
    let url = url::Url::parse("https://provider.test/v1beta/interactions").unwrap();
    assert_eq!(
        a.upstream_urls(url.clone(), Some("fixed")).unwrap(),
        [url.clone(), url]
    );
    assert!(
        a.upstream_urls(
            url::Url::parse("https://provider.test/models/a:generateContent").unwrap(),
            None
        )
        .is_err()
    );
    assert_eq!(
        a.upstream_headers(Some("secret")).unwrap()["x-goog-api-key"],
        "secret"
    );
    assert!(a.upstream_headers(Some("bad\r\nkey")).is_err());
    assert_eq!(
        a.output_limit(restai_kernel::json::Ref::Compat(
            &json!({"generation_config":{"max_output_tokens":32}})
        )),
        Some(32)
    );
}
#[test]
fn stateless_requests_roundtrip_all_compiled_protocols() {
    let original = request();
    for a in all_adapters() {
        let mut wire = a.encode_request(&original).unwrap();
        if a.name() == "gemini" {
            wire["model"] = json!("test");
            wire["stream"] = json!(true);
        }
        let canonical = a.decode_request(wire).unwrap();
        let wire = adapter().encode_request(&canonical).unwrap();
        assert_eq!(wire["store"], false);
        let decoded = adapter().decode_request(wire).unwrap();
        assert_eq!(decoded.messages[0].content, original.messages[0].content);
        assert_eq!(decoded.max_tokens, Some(32));
    }
}
#[test]
fn tool_history_system_and_tool_choice_are_mapped_without_gemini_camel_case() {
    let wire = json!({"model":"test","system_instruction":"system","store":false,"stream":true,
        "input":[{"type":"user_input","content":[{"type":"text","text":"question"}]},
            {"type":"function_call","id":"call_1","name":"weather","arguments":{"city":"上海"}},
            {"type":"function_result","call_id":"call_1","name":"weather","result":{"ok":true}}],
        "tools":[{"type":"function","name":"weather","parameters":{"type":"object"}}],
        "generation_config":{"max_output_tokens":32,"stop_sequences":["END"],"tool_choice":{"allowed_tools":{"mode":"any","tools":["weather"]}}}});
    let r = adapter().decode_request(wire).unwrap();
    assert_eq!(r.messages[0].role, "system");
    assert_eq!(r.stop, vec!["END"]);
    let wire = adapter().encode_request(&r).unwrap();
    assert_eq!(
        wire["generation_config"]["tool_choice"]["allowed_tools"]["tools"],
        json!(["weather"])
    );
    assert!(wire.get("contents").is_none());
    let r2 = adapter().decode_request(wire).unwrap();
    assert_eq!(r2.messages[2].content, r.messages[2].content);
    assert_eq!(r2.messages[3].content, r.messages[3].content);
}
#[test]
fn input_string_content_object_and_step_forms_are_explicit() {
    for input in [
        json!("hello"),
        json!({"type":"text","text":"hello"}),
        json!([{"type":"text","text":"hello"}]),
        json!([{"type":"user_input","content":[{"type":"text","text":"hello"}]}]),
    ] {
        let r = adapter()
            .decode_request(json!({"model":"test","input":input}))
            .unwrap();
        assert_eq!(r.messages[0].content, vec![Content::Text("hello".into())]);
    }
}
#[test]
fn unsupported_state_agents_reasoning_hosted_tools_and_media_fail_closed_in_conversion() {
    let base = json!({"model":"test","input":"hello"});
    for (key, value) in [
        ("previous_interaction_id", json!("private")),
        ("background", json!(true)),
        ("store", json!(true)),
        ("agent", json!("research")),
        ("response_format", json!({"type":"json"})),
        ("generation_config", json!({"thinking_level":"unknown"})),
        ("tools", json!([{"type":"google_search"}])),
        (
            "input",
            json!({"type":"image","data":"YQ==","mime_type":"audio/wav"}),
        ),
        ("stream", json!("yes")),
    ] {
        let mut v = base.clone();
        v[key] = value;
        assert!(adapter().decode_request(v).is_err(), "{key}");
    }
    assert!(
        adapter()
            .decode_request(json!({"model":"test","input":[]}))
            .is_err()
    );
    assert!(
        adapter()
            .decode_request(
                json!({"model":"test","input":"hi","generation_config":{"max_output_tokens":0}})
            )
            .is_err()
    );
}
#[test]
fn json_response_roundtrip_and_all_compiled_targets() {
    for c in [
        completion(),
        Completion {
            content: vec![Content::ToolCall {
                thought_signature: None,
                id: "call_1".into(),
                name: "weather".into(),
                arguments: json!({"city":"上海"}),
            }],
            reason: StopReason::ToolCalls,
            ..completion()
        },
    ] {
        let v = adapter().encode_response(&c).unwrap();
        let decoded = adapter().decode_response(v).unwrap();
        assert_eq!(decoded.content, c.content);
        assert_eq!(decoded.usage, c.usage);
        assert_eq!(decoded.reason, c.reason);
        for target in all_adapters() {
            target.encode_response(&decoded).unwrap();
        }
    }
}
#[test]
fn json_nonfinal_unknown_reason_and_thought_steps_are_not_flattened() {
    for status in [
        "queued",
        "in_progress",
        "incomplete",
        "failed",
        "cancelled",
        "requires_action",
    ] {
        let mut v = adapter().encode_response(&completion()).unwrap();
        v["status"] = json!(status);
        assert!(adapter().decode_response(v).is_err(), "{status}");
    }
    let mut v = adapter().encode_response(&completion()).unwrap();
    v["steps"][0]["thought_signature"] = json!("opaque");
    assert!(adapter().decode_response(v).is_err());
    let mut c = completion();
    c.reason = StopReason::Length;
    assert!(adapter().encode_response(&c).is_err());
}
#[test]
fn unsigned_reasoning_has_a_distinct_thought_step_and_no_fabricated_signature() {
    let mut c = completion();
    c.content.insert(
        0,
        Content::Reasoning {
            text: "先思考，再回答".into(),
            signature: None,
        },
    );
    let wire = adapter().encode_response(&c).unwrap();
    assert_eq!(
        wire["steps"][0],
        json!({"type":"thought","summary":[{"type":"text","text":"先思考，再回答"}]})
    );
    assert_eq!(wire["steps"][1]["type"], "model_output");
    assert!(wire["steps"][0].get("signature").is_none());
    let decoded = adapter().decode_response(wire.clone()).unwrap();
    assert_eq!(decoded.content, c.content);
    assert_eq!(decoded.usage, c.usage);
    for content in [
        Content::Reasoning {
            text: "signed".into(),
            signature: Some("opaque".into()),
        },
        Content::RedactedThinking("opaque".into()),
        Content::ReasoningDetails(vec![json!({"data":"encrypted"})]),
    ] {
        c.content = vec![content];
        assert!(adapter().encode_response(&c).is_err());
    }
    for patch in [
        json!({"type":"thought","signature":"opaque","summary":[{"type":"text","text":"thinking"}]}),
        json!({"type":"thought","summary":[{"type":"image","data":"aGVsbG8="}]}),
        json!({"type":"thought","summary":[{"type":"text","text":"thinking","annotations":[{"type":"citation"}]}]}),
    ] {
        let mut invalid = wire.clone();
        invalid["steps"][0] = patch;
        assert!(adapter().decode_response(invalid).is_err());
    }
}

#[test]
fn reasoning_sse_roundtrip_preserves_step_order_terminal_content_and_usage() {
    let mut encoder = adapter().stream_encoder("test", true, 16384);
    let mut decoder = adapter().stream_decoder(16384);
    let mut reasoning = String::new();
    let mut answer = String::new();
    let mut thoughts_ended = 0;
    let mut usage = None;
    for delta in [
        Delta::Start {
            id: "int_1".into(),
            model: "test".into(),
            usage: Usage::default(),
        },
        Delta::Reasoning("先".into()),
        Delta::Reasoning("思考".into()),
        Delta::ReasoningEnd,
        Delta::Text("你好".into()),
        Delta::Usage(Usage::new(3, 2)),
        Delta::Finish(StopReason::Stop),
        Delta::End,
    ] {
        for event in encoder.encode(delta).unwrap() {
            let mut wire: Value = serde_json::from_slice(&event.data).unwrap();
            if wire["event_type"] == "interaction.completed" {
                wire["interaction"]["steps"] = json!([
                    {"type":"thought","summary":[{"type":"text","text":"先思考"}]},
                    {"type":"model_output","content":[{"type":"text","text":"你好"}]}
                ]);
            }
            for decoded in decoder.decode(self::event(wire)).unwrap() {
                match decoded {
                    Delta::Reasoning(text) => reasoning.push_str(&text),
                    Delta::ReasoningEnd => thoughts_ended += 1,
                    Delta::Text(text) => answer.push_str(&text),
                    Delta::Usage(u) => usage = Some(u),
                    _ => {}
                }
            }
        }
    }
    decoder.finish().unwrap();
    assert!(decoder.is_complete());
    assert_eq!(
        (reasoning.as_str(), answer.as_str(), thoughts_ended),
        ("先思考", "你好", 1)
    );
    assert_eq!(
        usage,
        Some(Usage::new(3, 2))
    );
}

#[test]
fn thought_sse_is_bounded_and_does_not_accept_text_or_signature_as_an_alias() {
    let mut decoder = adapter().stream_decoder(256);
    decoder.decode(created()).unwrap();
    decoder
        .decode(event(
            json!({"event_type":"step.start","index":0,"step":{"type":"thought"}}),
        ))
        .unwrap();
    let mut failed = false;
    for _ in 0..40 {
        if decoder.decode(event(json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_summary","content":{"type":"text","text":"01234567890123456789"}}}))).is_err() { failed = true; break; }
    }
    assert!(failed);
    for delta in [
        json!({"type":"text","text":"not an answer"}),
        json!({"type":"thought_signature","signature":"opaque"}),
        json!({"type":"thought_summary","content":{"type":"image","data":"aGVsbG8="}}),
    ] {
        let mut decoder = adapter().stream_decoder(16384);
        decoder.decode(created()).unwrap();
        decoder
            .decode(event(
                json!({"event_type":"step.start","index":0,"step":{"type":"thought"}}),
            ))
            .unwrap();
        assert!(
            decoder
                .decode(event(
                    json!({"event_type":"step.delta","index":0,"delta":delta})
                ))
                .is_err()
        );
    }
    let mut encoder = adapter().stream_encoder("test", true, 16384);
    encoder
        .encode(Delta::Start {
            id: "int_1".into(),
            model: "test".into(),
            usage: Usage::default(),
        })
        .unwrap();
    assert!(
        encoder
            .encode(Delta::ReasoningSignature("opaque".into()))
            .is_err()
    );
}

#[test]
fn usage_observation_includes_thought_and_tool_tokens_without_double_counting() {
    let u = json!({"total_input_tokens":3,"total_tool_use_tokens":2,"total_output_tokens":4,"total_thought_tokens":1,"total_tokens":10,"total_cached_tokens":2});
    let mut b = BillingRecord::default();
    for _ in 0..2 {
        b.observe(
            NAME,
            &serde_json::to_vec(
                &json!({"event_type":"interaction.completed","interaction":{"usage":u}}),
            )
            .unwrap(),
        )
        .unwrap();
    }
    assert_eq!(b.input_tokens, Some(5));
    assert_eq!(b.output_tokens, Some(5));
    assert_eq!(b.cached_input_tokens, Some(2));
    b.observe(NAME, br#"{"step_usage":{"total_input_tokens":999}}"#)
        .unwrap();
    assert_eq!(b.input_tokens, Some(5));
    b.observe(
        NAME,
        br#"{"metadata":{"total_usage":{"total_input_tokens":7,"total_output_tokens":4}}}"#,
    )
    .unwrap();
    assert_eq!(b.input_tokens, Some(7));
}
#[test]
fn invalid_and_unknown_usage_never_become_fabricated_zero() {
    let mut b = BillingRecord::default();
    b.observe(NAME, b"{}").unwrap();
    assert_eq!(b.input_tokens, None);
    for usage in [
        json!({"total_input_tokens":-1}),
        json!({"total_input_tokens":3,"total_output_tokens":2,"total_tokens":99}),
        json!({"total_input_tokens":3,"total_cached_tokens":4}),
        json!({"total_thought_tokens":2}),
        json!({"total_output_tokens":u64::MAX,"total_thought_tokens":1}),
    ] {
        assert!(
            b.observe(NAME, &serde_json::to_vec(&json!({"usage":usage})).unwrap())
                .is_err()
        );
    }
}
#[test]
fn text_sse_is_incremental_and_final_usage_is_observed() {
    let mut d = adapter().stream_decoder(16384);
    let mut text = String::new();
    let mut terminal = false;
    for e in text_events() {
        for delta in d.decode(e).unwrap() {
            match delta {
                Delta::Text(t) => text.push_str(&t),
                Delta::Usage(u) => assert_eq!(
                    u,
                    Usage::new(3, 2)
                ),
                Delta::End => terminal = true,
                _ => {}
            }
        }
    }
    assert_eq!(text, "你好");
    assert!(terminal);
    assert!(d.is_complete());
    d.finish().unwrap();
}
fn tool_deltas() -> Vec<Delta> {
    vec![
        Delta::Start {
            id: "int_1".into(),
            model: "test".into(),
            usage: Usage::default(),
        },
        Delta::ToolStart {
            thought_signature: None,
            index: 0,
            id: "call_a".into(),
            name: "a".into(),
        },
        Delta::ToolStart {
            thought_signature: None,
            index: 1,
            id: "call_b".into(),
            name: "b".into(),
        },
        Delta::ToolArguments {
            index: 0,
            json: "{\"x\":".into(),
        },
        Delta::ToolArguments {
            index: 1,
            json: "{\"y\":2}".into(),
        },
        Delta::ToolArguments {
            index: 0,
            json: "1}".into(),
        },
        Delta::Usage(Usage::new(3, 2)),
        Delta::Finish(StopReason::ToolCalls),
        Delta::End,
    ]
}
#[test]
fn parallel_tools_have_request_local_argument_state() {
    let mut e = adapter().stream_encoder("test", true, 16384);
    let mut d = adapter().stream_decoder(16384);
    let mut args = [String::new(), String::new()];
    for delta in tool_deltas() {
        for event in e.encode(delta).unwrap() {
            for delta in d.decode(event).unwrap() {
                if let Delta::ToolArguments { index, json } = delta {
                    args[index].push_str(&json);
                }
            }
        }
    }
    d.finish().unwrap();
    assert_eq!(args, ["{\"x\":1}", "{\"y\":2}"]);
}
#[test]
fn no_argument_tools_emit_valid_empty_object() {
    let mut e = adapter().stream_encoder("test", true, 16384);
    let mut d = adapter().stream_decoder(16384);
    let mut args = String::new();
    for delta in [
        Delta::Start {
            id: "int_1".into(),
            model: "test".into(),
            usage: Usage::default(),
        },
        Delta::ToolStart {
            thought_signature: None,
            index: 0,
            id: "call_a".into(),
            name: "a".into(),
        },
        Delta::Finish(StopReason::ToolCalls),
        Delta::End,
    ] {
        for event in e.encode(delta).unwrap() {
            for delta in d.decode(event).unwrap() {
                if let Delta::ToolArguments { json, .. } = delta {
                    args.push_str(&json);
                }
            }
        }
    }
    assert_eq!(args, "{}");
    d.finish().unwrap();
}
#[test]
fn streaming_conversion_to_and_from_every_compiled_adapter() {
    for source in all_adapters() {
        for target in all_adapters() {
            let mut encoder = source.stream_encoder("test", true, 16384);
            let mut decoder = source.stream_decoder(16384);
            let mut target_encoder = target.stream_encoder("test", true, 16384);
            let mut target_decoder = target.stream_decoder(16384);
            let mut text = String::new();
            for delta in [
                Delta::Start {
                    id: "int_1".into(),
                    model: "test".into(),
                    usage: Usage::default(),
                },
                Delta::Text("你好".into()),
                Delta::Usage(Usage::new(3, 2)),
                Delta::Finish(StopReason::Stop),
                Delta::End,
            ] {
                for event in encoder.encode(delta).unwrap() {
                    let mut out = Vec::new();
                    decoder
                        .transcode_into(event, target_encoder.as_mut(), &mut out)
                        .unwrap();
                    for event in out {
                        for delta in target_decoder.decode(event).unwrap() {
                            if let Delta::Text(t) = delta {
                                text.push_str(&t);
                            }
                        }
                    }
                }
            }
            for delta in decoder.finish().unwrap() {
                for event in target_encoder.encode(delta).unwrap() {
                    for delta in target_decoder.decode(event).unwrap() {
                        if let Delta::Text(t) = delta {
                            text.push_str(&t);
                        }
                    }
                }
            }
            target_decoder
                .finish()
                .unwrap_or_else(|e| panic!("{} -> {}: {e}", source.name(), target.name()));
            assert_eq!(text, "你好", "{} -> {}", source.name(), target.name());
        }
    }
}
#[test]
fn truncated_duplicate_and_out_of_order_streams_fail_closed() {
    let mut d = adapter().stream_decoder(16384);
    d.decode(created()).unwrap();
    assert!(d.finish().is_err());
    assert!(d.decode(created()).is_err());
    for bad in [
        event(json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"bad"}})),
        event(json!({"event_type":"step.start","index":128,"step":{"type":"model_output"}})),
        terminal("failed"),
    ] {
        let mut d = adapter().stream_decoder(16384);
        d.decode(created()).unwrap();
        assert!(d.decode(bad).is_err());
    }
    let mut d = adapter().stream_decoder(16384);
    for e in text_events() {
        d.decode(e).unwrap();
    }
    assert!(d.decode(terminal("completed")).is_err());
}
#[test]
fn terminal_identity_steps_and_status_are_checked() {
    for change in ["id", "model", "status", "steps"] {
        let mut d = adapter().stream_decoder(16384);
        for e in text_events().into_iter().take(4) {
            d.decode(e).unwrap();
        }
        let mut v: Value = serde_json::from_slice(&terminal("completed").data).unwrap();
        v["interaction"][change] = if change == "steps" {
            json!([{"type":"model_output","content":[{"type":"text","text":"tampered"}]}])
        } else {
            json!("wrong")
        };
        assert!(d.decode(event(v)).is_err(), "{change}");
    }
}
#[test]
fn partial_final_resource_without_steps_is_supported_but_event_type_must_match() {
    let mut d = adapter().stream_decoder(16384);
    d.decode(created()).unwrap();
    d.decode(terminal("completed")).unwrap();
    d.finish().unwrap();
    let mut d = adapter().stream_decoder(16384);
    let mut e = created();
    e.event = Some("step.start".into());
    assert!(d.decode(e).is_err());
}
#[test]
fn unknown_provider_deltas_and_events_are_not_silently_discarded() {
    for e in [
        event(
            json!({"event_type":"content.delta","index":0,"delta":{"type":"text","text":"old schema"}}),
        ),
        event(json!({"event_type":"step.start","index":0,"step":{"type":"provider_private_step"}})),
    ] {
        let mut d = adapter().stream_decoder(16384);
        d.decode(created()).unwrap();
        assert!(d.decode(e).is_err());
    }
}
#[test]
fn retained_output_and_arguments_are_bounded() {
    let mut d = adapter().stream_decoder(256);
    d.decode(created()).unwrap();
    d.decode(event(
        json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
    ))
    .unwrap();
    let mut failed = false;
    for _ in 0..30 {
        if d.decode(event(json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"01234567890123456789"}}))).is_err(){failed=true;break;}
    }
    assert!(failed);
    let mut e = adapter().stream_encoder("test", true, 256);
    e.encode(Delta::Start {
        id: "i".into(),
        model: "test".into(),
        usage: Usage::default(),
    })
    .unwrap();
    assert!(e.encode(Delta::Text("x".repeat(512))).is_err());
}
#[test]
fn native_sessions_preserve_extensions_and_agent_identity_without_injecting_model() {
    for input in [
        json!({"model":"test","input":"hi","generation_config":{"thinking_level":"high"},"unknown":1.2300}),
        json!({"agent":"research","input":"hi","background":true}),
    ] {
        let mut s = Session::new(ClientConfig {
            client_protocol: NAME.into(),
            upstream_protocol: NAME.into(),
            upstream_url: "https://provider.test/v1beta/interactions".into(),
            ..Default::default()
        })
        .unwrap();
        let bytes = serde_json::to_vec(&input).unwrap();
        let prepared = s.prepare_request(&bytes).unwrap();
        assert_eq!(prepared.body.as_bytes(), bytes);
    }
}
#[test]
fn native_client_sse_terminal_and_truncation_are_checked_without_parsing_steps() {
    let config = ClientConfig {
        client_protocol: NAME.into(),
        upstream_protocol: NAME.into(),
        upstream_url: "https://provider.test/v1beta/interactions".into(),
        ..Default::default()
    };
    let mut s = Session::new(config.clone()).unwrap();
    s.prepare_request(br#"{"model":"test","input":"hi","stream":true}"#)
        .unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    let data = format!(
        "data: {}\n\n",
        String::from_utf8(terminal("completed").data.to_vec()).unwrap()
    );
    s.push_response(data.as_bytes()).unwrap();
    assert!(s.is_complete());
    let mut s = Session::new(config).unwrap();
    s.prepare_request(br#"{"model":"test","input":"hi","stream":true}"#)
        .unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    assert!(s.finish().is_err());
}
#[test]
fn shared_state_references_and_opaque_uri_require_host_authorization() {
    use protocol::interactions::validate_shared_request;
    for input in [
        json!({"model":"test","input":"hi"}),
        json!({"model":"test","input":"hi","store":true}),
        json!({"agent":"research","input":"hi","store":false}),
        json!({"model":"test","store":false,"input":{"type":"image","uri":"https://provider/files/private"}}),
    ] {
        assert!(validate_shared_request(restai_kernel::json::Ref::Compat(&input)).is_err());
    }
    validate_shared_request(restai_kernel::json::Ref::Compat(
        &json!({"model":"test","input":"hi","store":false}),
    ))
    .unwrap();
    assert!(
        protocol::media::reject_shared_references(restai_kernel::json::Ref::Compat(
            &json!({"previous_interaction_id":"private"})
        ))
        .is_err()
    );
}
#[test]
fn resource_adapters_use_google_auth_and_cannot_be_chat_sessions() {
    for (name, method) in [
        ("gemini-interaction-get", "GET"),
        ("gemini-interaction-delete", "DELETE"),
        ("gemini-interaction-cancel", "POST"),
    ] {
        let a = protocol::builtin_adapter(name).unwrap();
        let spec = a.operation().unwrap();
        assert!(spec.resource());
        assert_eq!(spec.method(), method);
        assert!(!spec.model_in_body());
        assert_eq!(
            a.upstream_headers(Some("key")).unwrap()["x-goog-api-key"],
            "key"
        );
        assert!(
            Session::new(ClientConfig {
                client_protocol: name.into(),
                upstream_protocol: name.into(),
                upstream_url: "https://provider.test/v1beta/interactions/i".into(),
                ..Default::default()
            })
            .is_err()
        );
    }
    assert!(
        protocol::builtin_adapter("gemini-interaction-get")
            .unwrap()
            .operation()
            .unwrap()
            .allows_method("DELETE")
    );
}

#[test]
fn final_status_checkpoints_cannot_disagree_or_restart_output() {
    for bad in [
        terminal("requires_action"),
        event(json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}})),
    ] {
        let mut d = adapter().stream_decoder(16384);
        d.decode(created()).unwrap();
        d.decode(event(json!({"event_type":"interaction.status_update","interaction_id":"int_1","status":"completed"}))).unwrap();
        assert!(d.decode(bad).is_err());
    }
}
#[test]
fn every_single_byte_utf8_boundary_works_through_client_session() {
    let wire: Vec<u8> = text_events()
        .into_iter()
        .flat_map(|e| {
            format!(
                "event: {}\ndata: {}\n\n",
                e.event.unwrap(),
                String::from_utf8(e.data.to_vec()).unwrap()
            )
            .into_bytes()
        })
        .collect();
    let mut s = Session::new(ClientConfig {
        client_protocol: NAME.into(),
        upstream_protocol: NAME.into(),
        upstream_url: "https://provider.test/v1beta/interactions".into(),
        ..Default::default()
    })
    .unwrap();
    s.prepare_request(br#"{"model":"test","input":"hi","stream":true}"#)
        .unwrap();
    s.start_response(200, "text/event-stream").unwrap();
    let mut output = Vec::new();
    for byte in &wire {
        output.extend(s.push_response(&[*byte]).unwrap());
    }
    assert_eq!(output, wire);
    assert!(s.is_complete());
}

#[test]
fn native_terminal_requires_an_id_and_usage_requires_an_object() {
    let e =
        event(json!({"event_type":"interaction.completed","interaction":{"status":"completed"}}));
    assert!(protocol::interactions::stream_terminal(&e).is_err());
    for usage in [json!([]), json!("bad"), json!(42)] {
        assert!(
            BillingRecord::default()
                .observe(NAME, &serde_json::to_vec(&json!({"usage":usage})).unwrap())
                .is_err()
        );
    }
    let mut encoder = adapter().stream_encoder("test", true, 16384);
    encoder
        .encode(Delta::Start {
            id: "i".into(),
            model: "test".into(),
            usage: Usage::default(),
        })
        .unwrap();
    encoder
        .encode(Delta::ToolStart {
            thought_signature: None,
            index: 0,
            id: "same".into(),
            name: "a".into(),
        })
        .unwrap();
    assert!(
        encoder
            .encode(Delta::ToolStart {
                thought_signature: None,
                index: 1,
                id: "same".into(),
                name: "b".into()
            })
            .is_err()
    );
}
#[test]
fn parallel_tools_transcode_to_and_from_all_compiled_adapters() {
    for source in all_adapters() {
        for target in all_adapters() {
            let mut encoder = source.stream_encoder("test", true, 16384);
            let mut decoder = source.stream_decoder(16384);
            let mut output = target.stream_encoder("test", true, 16384);
            let mut check = target.stream_decoder(16384);
            let mut observed = BTreeMap::<usize, String>::new();
            for delta in tool_deltas() {
                for event in encoder.encode(delta).unwrap() {
                    let mut out = Vec::new();
                    decoder
                        .transcode_into(event, output.as_mut(), &mut out)
                        .unwrap();
                    for event in out {
                        for delta in check.decode(event).unwrap() {
                            if let Delta::ToolArguments { index, json } = delta {
                                observed.entry(index).or_default().push_str(&json);
                            }
                        }
                    }
                }
            }
            for delta in decoder.finish().unwrap() {
                for event in output.encode(delta).unwrap() {
                    for delta in check.decode(event).unwrap() {
                        if let Delta::ToolArguments { index, json } = delta {
                            observed.entry(index).or_default().push_str(&json);
                        }
                    }
                }
            }
            for delta in check.finish().unwrap() {
                if let Delta::ToolArguments { index, json } = delta {
                    observed.entry(index).or_default().push_str(&json);
                }
            }
            assert_eq!(observed.len(), 2, "{} -> {}", source.name(), target.name());
            assert_eq!(
                serde_json::from_str::<Value>(&observed[&0]).unwrap(),
                json!({"x":1})
            );
            assert_eq!(
                serde_json::from_str::<Value>(&observed[&1]).unwrap(),
                json!({"y":2})
            );
        }
    }
}

#[test]
fn content_list_is_one_user_turn_and_financial_proof_is_explicitly_unavailable() {
    let wire =
        json!({"model":"test","input":[{"type":"text","text":"one"},{"type":"text","text":"two"}]});
    let request = adapter().decode_request(wire.clone()).unwrap();
    assert_eq!(request.messages.len(), 1);
    assert_eq!(request.messages[0].content.len(), 2);
    assert!(
        adapter()
            .inspect_metered_request(restai_kernel::json::Ref::Compat(&wire), false, "test")
            .is_err()
    );
}
