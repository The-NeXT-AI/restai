#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use restai_kernel::{
    protocol::{
        self, Content, Delta, GenerateRequest, Media, MediaKind, MediaSource, Message,
        ProtocolAdapter, StopReason, Usage,
    },
    sse::Event,
};
use serde_json::{Value, json};
fn request() -> Value {
    json!({"model":"test","max_tokens":64,"messages":[{"role":"user","content":[{"type":"text","text":"describe"},{"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8="}}]}]})
}
#[test]
fn image_and_text_convert_through_all_three_protocols() {
    let r = protocol::openai::Adapter.decode_request(request()).unwrap();
    for name in ["openai", "anthropic", "gemini", "openai-responses"] {
        let a = protocol::builtin_adapter(name).unwrap();
        let mut v = a.encode_request(&r).unwrap();
        if name == "gemini" {
            v["model"] = json!("test");
        }
        let decoded = a.decode_request(v).unwrap();
        assert_eq!(decoded.messages[0].content, r.messages[0].content, "{name}");
    }
}
#[test]
fn document_and_audio_input_are_typed_not_flattened() {
    let a = protocol::openai::Adapter;
    let mut v = request();
    v["messages"][0]["content"] =
        json!([{"type":"input_audio","input_audio":{"data":"aGVsbG8=","format":"wav"}}]);
    let r = a.decode_request(v).unwrap();
    let g = protocol::gemini::Adapter.encode_request(&r).unwrap();
    assert_eq!(
        g["contents"][0]["parts"][0]["inlineData"]["mimeType"],
        "audio/wav"
    );
    assert!(protocol::anthropic::Adapter.encode_request(&r).is_err());
    let mut v = request();
    v["messages"][0]["content"] = json!([{"type":"file","file":{"file_data":"data:application/pdf;base64,aGVsbG8=","filename":"paper.pdf"}}]);
    let r = a.decode_request(v).unwrap();
    let out = protocol::anthropic::Adapter.encode_request(&r).unwrap();
    assert_eq!(out["messages"][0]["content"][0]["type"], "document");
}
#[test]
fn generated_gemini_media_is_not_replaced_with_null() {
    let c=protocol::gemini::Adapter.decode_response(json!({"responseId":"g","modelVersion":"test","candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"aGVsbG8="}}]},"finishReason":"STOP"}]})).unwrap();
    assert!(matches!(&c.content[0],Content::Media(m) if m.kind==MediaKind::Image));
    let out = protocol::gemini::Adapter.encode_response(&c).unwrap();
    assert_eq!(
        out["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
        "aGVsbG8="
    );
    assert!(protocol::openai::Adapter.encode_response(&c).is_err());
}
#[test]
fn video_uri_and_provider_file_scope_are_preserved_or_rejected() {
    let r=protocol::gemini::Adapter.decode_request(json!({"model":"m","contents":[{"role":"user","parts":[{"fileData":{"mimeType":"video/mp4","fileUri":"gs://bucket/movie.mp4"}}]}]})).unwrap();
    assert!(matches!(&r.messages[0].content[0],Content::Media(m) if m.kind==MediaKind::Video));
    assert!(protocol::openai::Adapter.encode_request(&r).is_err());
    let m = Media {
        kind: MediaKind::Document,
        mime_type: "application/pdf".into(),
        source: MediaSource::FileId {
            id: "file_1".into(),
            provider: "anthropic".into(),
        },
        filename: None,
        detail: None,
    };
    assert!(protocol::media::encode_openai(&m, true).is_err());
    assert!(protocol::media::encode_anthropic(&m).is_ok());
}
#[test]
fn bad_media_sources_and_unbounded_decode_fail() {
    for url in [
        "file:///etc/passwd",
        "ftp://host/f",
        "https://user:password@host/x",
        "https://host/x#fragment",
        "data:image/png,raw",
    ] {
        assert!(Media::url(MediaKind::Image, url, "").is_err(), "{url}");
    }
    for data in ["", "*===", "aaaa=", "====", "abc", "Zh==", "Zm9="] {
        let m = Media {
            kind: MediaKind::Image,
            mime_type: "image/png".into(),
            source: MediaSource::Base64 { data: data.into() },
            filename: None,
            detail: None,
        };
        assert!(m.validate().is_err(), "{data}");
    }
    let m = Media::url(MediaKind::Image, "data:image/png;base64,aGVsbG8=", "").unwrap();
    assert!(m.bytes(4).is_err());
    assert_eq!(m.bytes(5).unwrap(), b"hello");
}
#[test]
fn text_only_financial_proof_still_rejects_multimodal_charges() {
    let r = protocol::openai::Adapter.decode_request(request()).unwrap();
    let wire = protocol::openai::Adapter.encode_request(&r).unwrap();
    assert!(
        protocol::inspect_metered(
            "openai",
            restai_kernel::json::Ref::Compat(&wire),
            false,
            "test"
        )
        .is_err()
    );
}
fn response_adapter() -> protocol::responses::Adapter {
    protocol::responses::Adapter
}
fn response_request() -> Value {
    json!({"model":"test","max_output_tokens":32,"store":false,"input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]},{"type":"function_call","call_id":"c1","name":"f","arguments":"{}"},{"type":"function_call_output","call_id":"c1","output":"ok"}],"tools":[{"type":"function","name":"f","parameters":{"type":"object"}}]})
}
#[test]
fn responses_inputs_functions_and_limits_roundtrip() {
    let a = response_adapter();
    let r = a.decode_request(response_request()).unwrap();
    assert_eq!(r.max_tokens, Some(32));
    let wire = a.encode_request(&r).unwrap();
    let again = a.decode_request(wire).unwrap();
    assert_eq!(again.messages.len(), r.messages.len());
    assert_eq!(again.messages[1].content, r.messages[1].content);
    for target in ["openai", "anthropic", "gemini"] {
        protocol::builtin_adapter(target)
            .unwrap()
            .encode_request(&r)
            .unwrap();
    }
}
#[test]
fn responses_conversion_accepts_named_chat_tool_results() {
    let chat = protocol::openai::Adapter.decode_request(json!({
        "model": "test",
        "messages": [
            {"role":"user","content":"Check the weather"},
            {"role":"assistant","tool_calls":[{"id":"call_weather","type":"function","function":{"name":"weather","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"call_weather","name":"weather","content":"sunny"}
        ]
    })).unwrap();
    assert!(matches!(
        &chat.messages[2].content[..],
        [Content::ToolResult { name: Some(name), .. }] if name == "weather"
    ));
    let wire = response_adapter().encode_request(&chat).unwrap();
    assert_eq!(
        wire["input"][2],
        json!({
            "type":"function_call_output",
            "call_id":"call_weather",
            "output":"sunny"
        })
    );
}
#[test]
fn stateful_provider_tools_and_options_are_not_silently_discarded() {
    let a = response_adapter();
    for (name, value) in [
        ("previous_response_id", json!("resp_1")),
        ("background", json!(true)),
        ("store", json!(true)),
        ("text", json!({"format":{"type":"json_schema"}})),
    ] {
        let mut v = response_request();
        v[name] = value;
        assert!(a.decode_request(v).is_err(), "{name}");
    }
    let mut v = response_request();
    v["tools"] = json!([{"type":"web_search"}]);
    assert!(a.decode_request(v).is_err());
}
#[test]
fn responses_cached_tokens_above_input_count_as_uncached_input() {
    let a = response_adapter();
    let response = |input: u64, total: u64, cached: u64| json!({"id":"resp_1","object":"response","model":"test","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok","annotations":[]}]}],"usage":{"input_tokens":input,"output_tokens":54,"total_tokens":total,"input_tokens_details":{"cached_tokens":cached}}});
    // agentic-proxy on a prompt-cache hit: only the uncached part is in input_tokens.
    let v = response(2046, 2100, 14933);
    let c = a.decode_response(v.clone()).unwrap();
    assert_eq!(
        c.usage,
        Usage {
            cached_input: Some(14933),
            ..Usage::new(16979, 54)
        }
    );
    let mut b = Default::default();
    a.observe_usage(&mut b, &serde_json::to_vec(&v).unwrap())
        .unwrap();
    assert_eq!(b.input_tokens, Some(16979));
    assert_eq!(b.cached_input_tokens, Some(14933));
    // Input that already includes the cached part stays as reported.
    let c = a.decode_response(response(20000, 20054, 16000)).unwrap();
    assert_eq!(c.usage.input, 20000);
    // The total check still rejects inconsistent usage.
    assert!(a.decode_response(response(2046, 1, 14933)).is_err());
}
#[test]
fn responses_final_usage_and_incomplete_are_normalized() {
    let a = response_adapter();
    let v = json!({"id":"resp_1","object":"response","model":"test","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5,"input_tokens_details":{"cached_tokens":1}}});
    let c = a.decode_response(v.clone()).unwrap();
    assert_eq!(c.reason, StopReason::Length);
    assert_eq!(
        c.usage,
        Usage {
            cached_input: Some(1),
            ..Usage::new(2, 3)
        }
    );
    let mut b = Default::default();
    a.observe_usage(&mut b, &serde_json::to_vec(&v).unwrap())
        .unwrap();
    assert_eq!(b.cached_input_tokens, Some(1));
    let mut bad = v;
    bad["usage"]["total_tokens"] = json!(4);
    assert!(a.decode_response(bad).is_err());
}
#[test]
fn responses_stream_preserves_text_parallel_tools_and_terminal_usage() {
    let a = response_adapter();
    let mut e = a.stream_encoder("test", true, 16384);
    let deltas = vec![
        Delta::Start {
            id: "r".into(),
            model: "test".into(),
            usage: Usage::default(),
        },
        Delta::Text("hello".into()),
        Delta::ToolStart {
            thought_signature: None,
            index: 2,
            id: "c2".into(),
            name: "f".into(),
        },
        Delta::ToolStart {
            thought_signature: None,
            index: 3,
            id: "c3".into(),
            name: "g".into(),
        },
        Delta::ToolArguments {
            index: 2,
            json: "{\"x\":".into(),
        },
        Delta::ToolArguments {
            index: 3,
            json: "{}".into(),
        },
        Delta::ToolArguments {
            index: 2,
            json: "1}".into(),
        },
        Delta::Finish(StopReason::ToolCalls),
        Delta::Usage(Usage::new(3, 4)),
        Delta::End,
    ];
    let mut events = Vec::new();
    for d in deltas {
        events.extend(e.encode(d).unwrap());
    }
    assert!(
        events
            .iter()
            .any(|e| e.event.as_deref() == Some("response.completed"))
    );
    let mut decoder = a.stream_decoder(16384);
    assert!(decoder.enable_billing());
    let mut output = Vec::new();
    for ev in events {
        output.extend(decoder.decode(ev).unwrap());
    }
    assert!(
        output
            .iter()
            .any(|d| matches!(d,Delta::Text(t) if t=="hello"))
    );
    assert!(output.iter().any(|d| matches!(
        d,
        Delta::Usage(Usage {
            input: 3,
            output: 4,
            ..
        })
    )));
    assert!(decoder.finish().is_ok());
    assert!(decoder.is_complete());
    assert!(decoder.billing_complete());
    assert_eq!(decoder.billing().unwrap().total_tokens(), Some(7));
}
#[test]
fn responses_stream_bounds_failure_and_truncation_fail_closed() {
    let a = response_adapter();
    let mut decoder = a.stream_decoder(1024);
    assert!(
        decoder
            .decode(
                Event::json(
                    Some("response.output_text.delta"),
                    &json!({"type":"response.output_text.delta","delta":"x"})
                )
                .unwrap()
            )
            .is_err()
    );
    assert!(decoder.finish().is_err());
    let mut e = a.stream_encoder("test", true, 10);
    assert!(
        e.encode(Delta::Start {
            id: "r".into(),
            model: "test".into(),
            usage: Usage::default()
        })
        .is_ok()
    );
    assert!(e.encode(Delta::Text("x".repeat(20))).is_err());
    assert!(a.stream_encoder("t", true, 100).encode(Delta::End).is_err());
}
#[test]
fn responses_text_function_proof_is_explicit_but_images_rejected() {
    let a = response_adapter();
    let mut v = response_request();
    v["stream"] = json!(true);
    assert!(
        a.inspect_metered_request(restai_kernel::json::Ref::Compat(&v), true, "test")
            .is_ok()
    );
    v["input"] = json!([{"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,aGVsbG8="}]}]);
    assert!(
        a.inspect_metered_request(restai_kernel::json::Ref::Compat(&v), true, "test")
            .is_err()
    );
}
#[test]
fn can_construct_media_requests_without_wire_json() {
    let _ = GenerateRequest {
        openai_options: None,
        generation_options: Default::default(),
        reasoning: None,
        model: "test".into(),
        messages: vec![Message {
            role: "user".into(),
            content: vec![Content::Media(
                Media::url(MediaKind::Image, "https://example.com/img", "").unwrap(),
            )],
        }],
        stream: false,
        max_tokens: Some(1),
        temperature: None,
        top_p: None,
        stop: vec![],
        tools: vec![],
        tool_choice: None,
        parallel_tool_calls: None,
        output_format: None,
        legacy_function_calls: false,
        verbosity: None,
        include_usage: false,
    };
}

#[test]
fn text_documents_remain_documents_and_refusals_remain_refusals() {
    let c=protocol::media::decode_anthropic(restai_kernel::json::Ref::Compat(&json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"hello 世界"}}))).unwrap();
    let Content::Media(m) = c else {
        panic!("text document was flattened")
    };
    assert_eq!(m.kind, MediaKind::Document);
    let wire = protocol::media::encode_anthropic(&m).unwrap();
    assert_eq!(wire["source"]["type"], "text");
    assert_eq!(wire["source"]["data"], "hello 世界");
    let mut e = response_adapter().stream_encoder("test", true, 16384);
    let mut d = response_adapter().stream_decoder(16384);
    let mut deltas = Vec::new();
    for delta in [
        Delta::Start {
            id: "r".into(),
            model: "test".into(),
            usage: Usage::default(),
        },
        Delta::Refusal("cannot do that".into()),
        Delta::Finish(StopReason::Stop),
        Delta::End,
    ] {
        for event in e.encode(delta).unwrap() {
            deltas.extend(d.decode(event).unwrap());
        }
    }
    assert!(d.finish().is_ok());
    assert!(
        deltas
            .iter()
            .any(|d| matches!(d,Delta::Refusal(t) if t=="cannot do that"))
    );
    let c = protocol::Completion {
        openai_metadata: None,
        id: "r".into(),
        model: "test".into(),
        content: vec![Content::Refusal("no".into())],
        reason: StopReason::Stop,
        usage: Usage::default(),
    };
    let wire = protocol::openai::Adapter.encode_response(&c).unwrap();
    assert_eq!(wire["choices"][0]["message"]["refusal"], "no");
    assert_eq!(
        protocol::openai::Adapter
            .decode_response(wire)
            .unwrap()
            .content,
        c.content
    );
}
fn text_events() -> Vec<Event> {
    let mut e = response_adapter().stream_encoder("test", true, 16384);
    let mut events = Vec::new();
    for d in [
        Delta::Start {
            id: "r".into(),
            model: "test".into(),
            usage: Usage::default(),
        },
        Delta::Text("hello".into()),
        Delta::Finish(StopReason::Stop),
        Delta::End,
    ] {
        events.extend(e.encode(d).unwrap());
    }
    events
}
#[test]
fn response_done_identity_sequence_and_terminal_tampering_is_rejected() {
    for (kind, key, value) in [
        ("response.output_text.done", "text", json!("different")),
        ("response.output_text.delta", "item_id", json!("other")),
        ("response.output_text.delta", "sequence_number", json!(0)),
    ] {
        let mut events = text_events();
        let event = events
            .iter_mut()
            .find(|e| e.event.as_deref() == Some(kind))
            .unwrap();
        let mut v: Value = serde_json::from_slice(&event.data).unwrap();
        v[key] = value;
        *event = Event::json(Some(kind), &v).unwrap();
        let mut d = response_adapter().stream_decoder(16384);
        assert!(
            events.into_iter().any(|e| d.decode(e).is_err()),
            "{kind} {key}"
        );
    }
    for field in ["id", "status"] {
        let mut events = text_events();
        let event = events.last_mut().unwrap();
        let mut v: Value = serde_json::from_slice(&event.data).unwrap();
        v["response"][field] = json!("changed");
        *event = Event::json(Some("response.completed"), &v).unwrap();
        let mut d = response_adapter().stream_decoder(16384);
        assert!(events.into_iter().any(|e| d.decode(e).is_err()));
    }
    let mut events = text_events();
    events.insert(1, events[0].clone());
    let mut d = response_adapter().stream_decoder(16384);
    assert!(events.into_iter().any(|e| d.decode(e).is_err()));
}
#[test]
fn nested_unmapped_media_fields_and_mime_mismatch_fail_closed() {
    for v in [
        json!({"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8=","crop":"center"}}),
        json!({"type":"input_file","file_data":"https://example.test/x"}),
        json!({"type":"input_image","file_id":"f","image_url":"https://example.test/x"}),
        json!({"type":"input_audio","input_audio":{"format":"wav","data":"aGVsbG8=","rate":8000}}),
    ] {
        assert!(protocol::media::decode_openai(restai_kernel::json::Ref::Compat(&v)).is_err());
    }
    assert!(Media::url(MediaKind::Image, "data:audio/wav;base64,aGVsbG8=", "").is_err());
}

#[test]
fn responses_no_argument_tools_have_consistent_deltas_done_and_terminal() {
    let mut encoder = response_adapter().stream_encoder("test", true, 16384);
    let mut decoder = response_adapter().stream_decoder(16384);
    let mut arguments = String::new();
    for delta in [
        Delta::Start {
            id: "r".into(),
            model: "test".into(),
            usage: Usage::default(),
        },
        Delta::ToolStart {
            thought_signature: None,
            index: 7,
            id: "c".into(),
            name: "f".into(),
        },
        Delta::Finish(StopReason::ToolCalls),
        Delta::End,
    ] {
        for event in encoder.encode(delta).unwrap() {
            for delta in decoder.decode(event).unwrap() {
                if let Delta::ToolArguments { json, .. } = delta {
                    arguments.push_str(&json);
                }
            }
        }
    }
    decoder.finish().unwrap();
    assert_eq!(arguments, "{}");
}
#[test]
fn metered_caps_are_optional_and_field_errors_stay_precise() {
    // The output cap is optional in the proof; callers fall back to verified
    // model limits. Present-but-zero stays rejected.
    for name in ["openai", "anthropic", "gemini"] {
        let v = match name {
            "openai" => json!({"model":"m","messages":[{"role":"user","content":"hi"}]}),
            "anthropic" => json!({"model":"m","messages":[{"role":"user","content":"hi"}]}),
            _ => {
                json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{}})
            }
        };
        let proof =
            protocol::inspect_metered(name, restai_kernel::json::Ref::Compat(&v), false, "m")
                .unwrap();
        assert_eq!(proof.output_cap, None, "{name}");
    }
    let err = protocol::responses::Adapter
        .inspect_metered_request(
            restai_kernel::json::Ref::Compat(&json!({"model":"m","input":"hi","stream":false})),
            false,
            "m",
        )
        .unwrap();
    assert_eq!(err.output_cap, None);
    let zero = json!({"model":"m","max_tokens":0,"messages":[{"role":"user","content":"hi"}]});
    assert!(
        protocol::inspect_metered(
            "openai",
            restai_kernel::json::Ref::Compat(&zero),
            false,
            "m"
        )
        .is_err()
    );
    // Field-name mapping for the caller-side "bound required" error.
    assert_eq!(
        protocol::output_cap_field("openai"),
        "\"max_tokens\"/\"max_completion_tokens\""
    );
    assert_eq!(
        protocol::output_cap_field("openai-responses"),
        "\"max_output_tokens\""
    );
    assert_eq!(protocol::output_cap_field("anthropic"), "\"max_tokens\"");
    assert_eq!(
        protocol::output_cap_field("gemini"),
        "\"generationConfig.maxOutputTokens\""
    );
    // Unsupported fields are still named instead of a generic capability error.
    let err = protocol::inspect_metered(
        "openai",
        restai_kernel::json::Ref::Compat(&json!({"model":"m","max_tokens":8,"web_search":{},"messages":[{"role":"user","content":"hi"}]})),
        false,
        "m",
    )
    .unwrap_err();
    assert!(err.to_string().contains("web_search"), "{err}");
}
