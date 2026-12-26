#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use restai_kernel::{
    protocol::{
        BuiltinAdapter, Completion, Content, Delta, ProtocolAdapter, StopReason, Usage,
        WireProtocol,
    },
    sse::Event,
};
use serde_json::{Value, json};
const PROTOCOLS: [WireProtocol; 3] = [
    WireProtocol::Openai,
    WireProtocol::Anthropic,
    WireProtocol::Gemini,
];
fn request() -> Value {
    json!({"model":"test","max_tokens":128,"stream":true,"stream_options":{"include_usage":true},"temperature":0.2,"top_p":0.9,"stop":["END"],"tools":[{"type":"function","function":{"name":"weather","description":"weather","parameters":{"type":"object","properties":{"city":{"type":"string"}}}}}],"tool_choice":"auto","messages":[{"role":"system","content":"Be helpful"},{"role":"user","content":"Weather?"},{"role":"assistant","content":null,"tool_calls":[{"id":"call_a","type":"function","function":{"name":"weather","arguments":"{\"city\":\"上海\"}"}}]},{"role":"tool","tool_call_id":"call_a","content":"sunny"}]})
}
#[test]
fn request_conversion_matrix() {
    let canonical = BuiltinAdapter(WireProtocol::Openai)
        .decode_request(request())
        .unwrap();
    for p in PROTOCOLS {
        let a = BuiltinAdapter(p);
        let mut value = a.encode_request(&canonical).unwrap();
        if p == WireProtocol::Gemini {
            value["model"] = json!("test");
            value["stream"] = json!(true);
        }
        let r = a.decode_request(value).unwrap();
        assert_eq!(r.model, "test");
        assert!(r.stream);
        assert_eq!(r.max_tokens, Some(128));
        assert_eq!(r.tools[0].name, "weather");
        assert_eq!(r.stop, vec!["END"]);
        assert!(r.messages.iter().flat_map(|m| &m.content).any(
            |c| matches!(c,Content::ToolCall{arguments,..}if arguments==&json!({"city":"上海"}))
        ));
        for target in PROTOCOLS {
            BuiltinAdapter(target).encode_request(&r).unwrap();
        }
    }
}
#[test]
fn anthropic_inline_system_and_tool_results_convert_in_order() {
    let request = json!({
        "model":"qwen", "max_tokens":384, "system":"initial instruction",
        "messages":[
            {"role":"user","content":"use the test tool"},
            {"role":"system","content":[{"type":"text","text":"late instruction"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_test","name":"test_tool","input":{"value":1}}]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"call_test","is_error":true,"content":[{"type":"text","text":"not found"}]},
                {"type":"text","text":"please continue"}
            ]}
        ]
    });
    let anthropic = BuiltinAdapter(WireProtocol::Anthropic);
    let chat = BuiltinAdapter(WireProtocol::Openai);
    let canonical = anthropic.decode_request(request.clone()).unwrap();
    let converted = chat.encode_request(&canonical).unwrap();
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(
        messages[0],
        json!({"role":"system","content":"initial instruction"})
    );
    assert_eq!(
        messages[1],
        json!({"role":"user","content":"use the test tool"})
    );
    assert_eq!(
        messages[2],
        json!({"role":"system","content":"late instruction"})
    );
    assert_eq!(messages[3]["tool_calls"][0]["id"], "call_test");
    assert_eq!(
        messages[3]["tool_calls"][0]["function"]["arguments"],
        "{\"value\":1}"
    );
    assert_eq!(messages[4]["role"], "tool");
    assert_eq!(messages[4]["tool_call_id"], "call_test");
    let error: serde_json::Value =
        serde_json::from_str(messages[4]["content"].as_str().unwrap()).unwrap();
    assert_eq!(error, json!({"status":"error","output":"not found"}));
    assert_eq!(
        messages[5],
        json!({"role":"user","content":"please continue"})
    );
    chat.decode_request(converted).unwrap();

    let encoded = anthropic.encode_request(&canonical).unwrap();
    assert_eq!(encoded["system"][0]["text"], "initial instruction");
    assert_eq!(encoded["messages"][1]["role"], "system");
    assert_eq!(
        encoded["messages"][1]["content"][0]["text"],
        "late instruction"
    );
    let gemini = BuiltinAdapter(WireProtocol::Gemini);
    assert!(
        gemini
            .encode_request(&canonical)
            .unwrap_err()
            .to_string()
            .contains("inline system message")
    );
    let interactions = restai_kernel::protocol::builtin_adapter("gemini-interactions").unwrap();
    assert!(
        interactions
            .encode_request(&canonical)
            .unwrap_err()
            .to_string()
            .contains("inline system message")
    );

    let mut invalid = request;
    invalid["messages"][3]["content"][0]["is_error"] = json!("true");
    assert!(
        anthropic
            .decode_request(invalid)
            .unwrap_err()
            .to_string()
            .contains("is_error must be boolean")
    );
}

#[test]
fn anthropic_tool_search_and_safeguards_fail_explicitly_without_changing_eager_tools() {
    let source = BuiltinAdapter(WireProtocol::Anthropic);
    let chat = BuiltinAdapter(WireProtocol::Openai);
    let mut request = json!({
        "model":"m", "max_tokens":32, "messages":[{"role":"user","content":"test"}],
        "tools":[{"name":"f","description":"test tool","input_schema":{"type":"object"},"defer_loading":false}]
    });
    let parsed = source.decode_request(request.clone()).unwrap();
    let wire = chat.encode_request(&parsed).unwrap();
    assert_eq!(
        wire["tools"][0],
        json!({"type":"function","function":{"name":"f","description":"test tool","parameters":{"type":"object"}}})
    );

    request["tools"][0]["defer_loading"] = json!(true);
    let error = source.decode_request(request.clone()).unwrap_err();
    assert!(error.to_string().contains("ENABLE_TOOL_SEARCH=false"));
    request["tools"][0]["defer_loading"] = json!("false");
    assert!(
        source
            .decode_request(request.clone())
            .unwrap_err()
            .to_string()
            .contains("must be boolean")
    );
    request["tools"][0] =
        json!({"type":"tool_search_tool_regex_20251119","name":"tool_search_tool_regex"});
    assert!(
        source
            .decode_request(request.clone())
            .unwrap_err()
            .to_string()
            .contains("Tool Search")
    );
    request.as_object_mut().unwrap().remove("tools");

    let mut referenced = request.clone();
    referenced["messages"][0]["content"] = json!([{"type":"tool_result","tool_use_id":"id","content":[{"type":"tool_reference","tool_name":"f"}]}]);
    assert!(
        source
            .decode_request(referenced)
            .unwrap_err()
            .to_string()
            .contains("Tool Search")
    );

    request["safeguards"] = json!([{"type":"permission_classifier","classifier_context":{}}]);
    assert!(
        source
            .decode_request(request)
            .unwrap_err()
            .to_string()
            .contains("safeguards require a native Messages upstream")
    );
}

#[test]
fn response_conversion_matrix() {
    let c = Completion {
        openai_metadata: None,
        id: "msg_1".into(),
        model: "test".into(),
        content: vec![
            Content::Text("你好".into()),
            Content::ToolCall {
                thought_signature: None,
                id: "call_a".into(),
                name: "weather".into(),
                arguments: json!({"city":"上海"}),
            },
        ],
        reason: StopReason::ToolCalls,
        usage: Usage::new(12, 9),
    };
    for source in PROTOCOLS {
        let source = BuiltinAdapter(source);
        let decoded = source
            .decode_response(source.encode_response(&c).unwrap())
            .unwrap();
        assert_eq!(decoded.content, c.content);
        assert_eq!(decoded.reason, c.reason);
        assert_eq!(decoded.usage, c.usage);
        for target in PROTOCOLS {
            let a = BuiltinAdapter(target);
            let out = a
                .decode_response(a.encode_response(&decoded).unwrap())
                .unwrap();
            assert_eq!(out.content, c.content);
            assert_eq!(out.usage, c.usage);
        }
    }
}
fn deltas() -> Vec<Delta> {
    vec![
        Delta::Start {
            id: "msg_1".into(),
            model: "test".into(),
            usage: Usage::new(12, 0),
        },
        Delta::Text("你".into()),
        Delta::Text("好".into()),
        Delta::ToolStart {
            thought_signature: None,
            index: 0,
            id: "call_a".into(),
            name: "weather".into(),
        },
        Delta::ToolArguments {
            index: 0,
            json: "{\"city\":".into(),
        },
        Delta::ToolArguments {
            index: 0,
            json: "\"上海\"}".into(),
        },
        Delta::Usage(Usage::new(12, 9)),
        Delta::Finish(StopReason::ToolCalls),
        Delta::End,
    ]
}
fn encode(p: WireProtocol, ds: Vec<Delta>) -> Vec<Event> {
    let mut e = BuiltinAdapter(p).stream_encoder("test", true, 4096);
    ds.into_iter().flat_map(|d| e.encode(d).unwrap()).collect()
}
fn decode(p: WireProtocol, events: Vec<Event>) -> Vec<Delta> {
    let mut d = BuiltinAdapter(p).stream_decoder(4096);
    let mut out = Vec::new();
    for event in events {
        out.extend(d.decode(event).unwrap());
    }
    out.extend(d.finish().unwrap());
    out
}
#[test]
fn streaming_conversion_matrix() {
    for source in PROTOCOLS {
        for target in PROTOCOLS {
            let events = encode(source, deltas());
            let canonical = decode(source, events);
            let output = encode(target, canonical);
            let result = decode(target, output);
            let text: String = result
                .iter()
                .filter_map(|d| {
                    if let Delta::Text(t) = d {
                        Some(t.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(text, "你好", "{source:?}->{target:?}");
            let args: String = result
                .iter()
                .filter_map(|d| {
                    if let Delta::ToolArguments { json, .. } = d {
                        Some(json.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(
                serde_json::from_str::<Value>(&args).unwrap(),
                json!({"city":"上海"})
            );
            assert!(
                result
                    .iter()
                    .any(|d| matches!(d,Delta::Usage(u)if u.input==12&&u.output==9))
            );
            assert!(matches!(result.last(), Some(Delta::End)));
        }
    }
}
#[test]
fn parallel_tool_fragments_are_not_mixed() {
    for target in PROTOCOLS {
        let events = encode(
            target,
            vec![
                Delta::Start {
                    id: "m".into(),
                    model: "t".into(),
                    usage: Usage::default(),
                },
                Delta::ToolStart {
                    thought_signature: None,
                    index: 0,
                    id: "a".into(),
                    name: "one".into(),
                },
                Delta::ToolStart {
                    thought_signature: None,
                    index: 1,
                    id: "b".into(),
                    name: "two".into(),
                },
                Delta::ToolArguments {
                    index: 1,
                    json: "{\"y\":".into(),
                },
                Delta::ToolArguments {
                    index: 0,
                    json: "{\"x\":1}".into(),
                },
                Delta::ToolArguments {
                    index: 1,
                    json: "2}".into(),
                },
                Delta::Finish(StopReason::ToolCalls),
                Delta::End,
            ],
        );
        let result = decode(target, events);
        let mut args = std::collections::BTreeMap::<usize, String>::new();
        for d in result {
            if let Delta::ToolArguments { index, json } = d {
                args.entry(index).or_default().push_str(&json);
            }
        }
        assert_eq!(
            serde_json::from_str::<Value>(&args[&0]).unwrap(),
            json!({"x":1})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&args[&1]).unwrap(),
            json!({"y":2})
        );
    }
}
#[test]
fn fails_closed_for_unsupported_request_features() {
    let a = BuiltinAdapter(WireProtocol::Openai);
    for (field, value) in [
        ("n", json!(2)),
        ("response_format", json!({"type":"json_schema"})),
        ("top_logprobs", json!(1)),
    ] {
        let mut v = request();
        v[field] = value;
        assert!(a.decode_request(v).is_err(), "{field}");
    }
    let mut v = request();
    v["messages"][1]["content"] =
        json!([{"type":"unsupported_media","image_url":{"url":"https://example.com/image.png"}}]);
    assert!(a.decode_request(v).is_err());
}
#[test]
fn anthropic_target_resolves_tool_constraints_and_missing_token_limit() {
    let mut v = request();
    v.as_object_mut().unwrap().remove("max_tokens");
    v["tools"][0]["function"]["strict"] = json!(true);
    v["parallel_tool_calls"] = json!(false);
    let r = BuiltinAdapter(WireProtocol::Openai)
        .decode_request(v)
        .unwrap();
    let wire = BuiltinAdapter(WireProtocol::Anthropic)
        .encode_request(&r)
        .unwrap();
    assert_eq!(wire["max_tokens"], 4096);
    assert_eq!(wire["tools"][0]["strict"], true);
    assert_eq!(wire["tool_choice"]["disable_parallel_tool_use"], true);
}
#[test]
fn rejects_premature_and_duplicate_stream_termination() {
    for p in PROTOCOLS {
        assert!(BuiltinAdapter(p).stream_decoder(100).finish().is_err());
    }
    let mut d = BuiltinAdapter(WireProtocol::Openai).stream_decoder(100);
    assert!(d.decode(Event::data("[DONE]")).is_err());
    let mut d = BuiltinAdapter(WireProtocol::Anthropic).stream_decoder(100);
    assert!(
        d.decode(Event::json(Some("message_stop"), &json!({"type":"message_stop"})).unwrap())
            .is_err()
    );
}
#[test]
fn tool_state_is_bounded() {
    let mut e = BuiltinAdapter(WireProtocol::Gemini).stream_encoder("test", true, 8);
    e.encode(Delta::Start {
        id: "m".into(),
        model: "t".into(),
        usage: Usage::default(),
    })
    .unwrap();
    e.encode(Delta::ToolStart {
        thought_signature: None,
        index: 0,
        id: "a".into(),
        name: "b".into(),
    })
    .unwrap();
    assert!(
        e.encode(Delta::ToolArguments {
            index: 0,
            json: "x".repeat(100)
        })
        .is_err()
    );
}
#[test]
fn errors_and_unknown_blocks_are_not_swallowed() {
    let mut d = BuiltinAdapter(WireProtocol::Anthropic).stream_decoder(1000);
    assert!(
        d.decode(
            Event::json(
                Some("error"),
                &json!({"type":"error","error":{"message":"nope"}})
            )
            .unwrap()
        )
        .is_err()
    );
    let mut d = BuiltinAdapter(WireProtocol::Anthropic).stream_decoder(1000);
    d.decode(
        Event::json(
            Some("message_start"),
            &json!({"type":"message_start","message":{"id":"m","model":"t"}}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        d.decode(
            Event::json(
                Some("content_block_start"),
                &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}})
            )
            .unwrap()
        )
        .is_err()
    );
}
#[test]
fn streaming_decoder_state_is_request_local() {
    let mut first = BuiltinAdapter(WireProtocol::Openai).stream_decoder(4096);
    let mut second = BuiltinAdapter(WireProtocol::Openai).stream_decoder(4096);
    let e = Event::json(
        None,
        &json!({"id":"a","choices":[{"index":0,"delta":{"content":"x"},"finish_reason":null}]}),
    )
    .unwrap();
    assert!(matches!(
        first.decode(e.clone()).unwrap()[0],
        Delta::Start { .. }
    ));
    assert!(matches!(second.decode(e).unwrap()[0], Delta::Start { .. }));
}

#[test]
fn cached_anthropic_input_is_included_in_token_totals() {
    let a = BuiltinAdapter(WireProtocol::Anthropic);
    let c=a.decode_response(json!({"id":"m","model":"t","content":[{"type":"text","text":"x"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":7,"output_tokens":4}})).unwrap();
    assert_eq!(
        c.usage,
        Usage {
            cached_input: Some(7),
            cache_write_input: Some(3),
            ..Usage::new(12, 4)
        }
    );
    let mut d = a.stream_decoder(4096);
    let start=d.decode(Event::json(Some("message_start"),&json!({"type":"message_start","message":{"id":"m","model":"t","usage":{"input_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":7,"output_tokens":0}}})).unwrap()).unwrap();
    assert!(matches!(
        start[0],
        Delta::Start {
            usage: Usage { input: 12, .. },
            ..
        }
    ));
    let events=d.decode(Event::json(Some("message_delta"),&json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}})).unwrap()).unwrap();
    assert!(matches!(
        events[0],
        Delta::Usage(Usage {
            input: 12,
            output: 4,
            cached_input: Some(7),
            cache_write_input: Some(3),
            ..
        })
    ));
}
#[test]
fn gemini_optional_tool_ids_are_correlated_across_parts() {
    let r=BuiltinAdapter(WireProtocol::Gemini).decode_request(json!({"model":"t","contents":[{"role":"model","parts":[{"text":"tools"},{"functionCall":{"name":"f","args":{"x":1}}},{"functionCall":{"name":"f","args":{"x":2}}}]},{"role":"user","parts":[{"functionResponse":{"name":"f","response":{"answer":1}}},{"functionResponse":{"name":"f","response":{"answer":2}}}]}]})).unwrap();
    let out = BuiltinAdapter(WireProtocol::Openai)
        .encode_request(&r)
        .unwrap();
    assert_eq!(
        out["messages"][0]["tool_calls"][0]["id"],
        out["messages"][1]["tool_call_id"]
    );
    assert_eq!(
        out["messages"][0]["tool_calls"][1]["id"],
        out["messages"][2]["tool_call_id"]
    );
    assert_ne!(
        out["messages"][1]["tool_call_id"],
        out["messages"][2]["tool_call_id"]
    );
}
#[test]
fn text_and_tool_result_order_is_preserved() {
    let r=BuiltinAdapter(WireProtocol::Anthropic).decode_request(json!({"model":"t","max_tokens":1,"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":[{"type":"text","text":"result"}]},{"type":"text","text":"followup"}]}]})).unwrap();
    let out = BuiltinAdapter(WireProtocol::Openai)
        .encode_request(&r)
        .unwrap();
    assert_eq!(out["messages"][0]["role"], "tool");
    assert_eq!(out["messages"][0]["content"], "result");
    assert_eq!(out["messages"][1]["content"], "followup");
}
#[test]
fn audio_delta_and_nonobject_tool_args_are_rejected() {
    let mut d = BuiltinAdapter(WireProtocol::Openai).stream_decoder(4096);
    assert!(
        d.decode(
            Event::json(
                None,
                &json!({"choices":[{"delta":{"audio":{"data":"base64"}},"finish_reason":null}]})
            )
            .unwrap()
        )
        .is_err()
    );
    let mut v = request();
    v["messages"][2]["tool_calls"][0]["function"]["arguments"] = json!("[1,2]");
    assert!(
        BuiltinAdapter(WireProtocol::Openai)
            .decode_request(v)
            .is_err()
    );
}

#[test]
fn no_argument_tools_produce_valid_empty_json_object() {
    let output = encode(
        WireProtocol::Openai,
        vec![
            Delta::Start {
                id: "a".into(),
                model: "t".into(),
                usage: Usage::default(),
            },
            Delta::ToolStart {
                thought_signature: None,
                index: 0,
                id: "c".into(),
                name: "ping".into(),
            },
            Delta::Finish(StopReason::ToolCalls),
            Delta::End,
        ],
    );
    let created: Vec<u64> = output
        .iter()
        .filter_map(|e| {
            serde_json::from_slice::<Value>(&e.data)
                .ok()
                .and_then(|v| v["created"].as_u64())
        })
        .collect();
    assert!(created.iter().all(|c| *c == created[0]));
    let ds = decode(WireProtocol::Openai, output);
    assert!(
        ds.iter()
            .any(|d| matches!(d,Delta::ToolArguments{json,..}if json=="{}"))
    );
}
#[test]
fn gemini_stream_synthesizes_unique_tool_ids_across_events() {
    let mut d = BuiltinAdapter(WireProtocol::Gemini).stream_decoder(4096);
    let event=Event::json(None,&json!({"candidates":[{"index":0,"content":{"parts":[{"functionCall":{"name":"f","args":{}}}]}}]})).unwrap();
    let first = d.decode(event.clone()).unwrap();
    let second = d.decode(event).unwrap();
    let id = |ds: Vec<Delta>| {
        ds.into_iter()
            .find_map(|d| {
                if let Delta::ToolStart { id, .. } = d {
                    Some(id)
                } else {
                    None
                }
            })
            .unwrap()
    };
    assert_ne!(id(first), id(second));
}
#[test]
fn null_optional_tool_metadata_is_not_a_second_start() {
    let mut d = BuiltinAdapter(WireProtocol::Openai).stream_decoder(4096);
    d.decode(Event::json(None,&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"f","arguments":""}}]}}]})).unwrap()).unwrap();
    assert!(d.decode(Event::json(None,&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":null,"function":{"name":null,"arguments":"{}"}}]}}]})).unwrap()).is_ok());
}

#[test]
fn tools_without_optional_schema_have_valid_empty_object_schema() {
    let mut v = request();
    v["tools"] = json!([{"type":"function","function":{"name":"ping"}}]);
    let r = BuiltinAdapter(WireProtocol::Openai)
        .decode_request(v)
        .unwrap();
    assert_eq!(
        r.tools[0].parameters,
        json!({"type":"object","properties":{}})
    );
    for target in PROTOCOLS {
        let a = BuiltinAdapter(target);
        assert!(a.encode_request(&r).is_ok());
    }
}
#[test]
fn malformed_tool_schema_and_usage_flags_are_rejected() {
    let mut v = request();
    v["tools"][0]["function"]["parameters"] = json!(null);
    let chat = BuiltinAdapter(WireProtocol::Openai);
    assert_eq!(
        chat.decode_request(v.clone()).unwrap().tools[0].parameters,
        json!({"type":"object","properties":{}})
    );
    v["tools"][0]["function"]["parameters"] = json!([]);
    assert!(chat.decode_request(v).is_err());
    let mut v = request();
    v["stream_options"]["include_usage"] = json!("yes");
    assert!(
        BuiltinAdapter(WireProtocol::Openai)
            .decode_request(v)
            .is_err()
    );
}
#[test]
fn tool_results_cannot_be_serialized_as_model_completion() {
    let c = Completion {
        openai_metadata: None,
        id: "m".into(),
        model: "t".into(),
        content: vec![Content::ToolResult {
            id: "c".into(),
            name: None,
            result: json!("x"),
            is_error: false,
        }],
        reason: StopReason::Stop,
        usage: Usage::default(),
    };
    for p in PROTOCOLS {
        assert!(BuiltinAdapter(p).encode_response(&c).is_err());
    }
}

#[test]
fn fused_streaming_conversion_matrix_preserves_text_tools_usage() {
    for source in PROTOCOLS {
        for target in PROTOCOLS {
            let mut decoder = BuiltinAdapter(source).stream_decoder(4096);
            let mut encoder = BuiltinAdapter(target).stream_encoder("test", true, 4096);
            let mut output = Vec::new();
            for event in encode(source, deltas()) {
                output.extend(decoder.transcode(event, encoder.as_mut()).unwrap());
            }
            for delta in decoder.finish().unwrap() {
                output.extend(encoder.encode(delta).unwrap());
            }
            let result = decode(target, output);
            let text: String = result
                .iter()
                .filter_map(|d| {
                    if let Delta::Text(t) = d {
                        Some(t.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(text, "你好");
            let args: String = result
                .iter()
                .filter_map(|d| {
                    if let Delta::ToolArguments { json, .. } = d {
                        Some(json.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(
                serde_json::from_str::<Value>(&args).unwrap(),
                json!({"city":"上海"})
            );
            assert!(result.iter().any(|d| matches!(
                d,
                Delta::Usage(Usage {
                    input: 12,
                    output: 9,
                    ..
                })
            )));
            assert!(matches!(result.last(), Some(Delta::End)));
        }
    }
}
#[test]
fn fused_parallel_tool_and_escaped_text_paths_are_equivalent() {
    let canonical = vec![
        Delta::Start {
            id: "m".into(),
            model: "t".into(),
            usage: Usage::default(),
        },
        Delta::Text("\"\\\n你好😀".into()),
        Delta::ToolStart {
            thought_signature: None,
            index: 0,
            id: "a".into(),
            name: "f".into(),
        },
        Delta::ToolStart {
            thought_signature: None,
            index: 1,
            id: "b".into(),
            name: "g".into(),
        },
        Delta::ToolArguments {
            index: 0,
            json: "{\"x\":\"a\\\"b\"}".into(),
        },
        Delta::ToolArguments {
            index: 1,
            json: "{}".into(),
        },
        Delta::Finish(StopReason::ToolCalls),
        Delta::End,
    ];
    for source in PROTOCOLS {
        for target in PROTOCOLS {
            let input = encode(source, canonical.clone());
            let mut decoder = BuiltinAdapter(source).stream_decoder(4096);
            let mut encoder = BuiltinAdapter(target).stream_encoder("t", true, 4096);
            let mut output = Vec::new();
            for event in input {
                output.extend(decoder.transcode(event, encoder.as_mut()).unwrap());
            }
            for d in decoder.finish().unwrap() {
                output.extend(encoder.encode(d).unwrap());
            }
            let result = decode(target, output);
            assert!(
                result
                    .iter()
                    .any(|d| matches!(d,Delta::Text(t)if t=="\"\\\n你好😀"))
            );
            let mut args = std::collections::BTreeMap::<usize, String>::new();
            for d in result {
                if let Delta::ToolArguments { index, json } = d {
                    args.entry(index).or_default().push_str(&json);
                }
            }
            assert_eq!(
                serde_json::from_str::<Value>(&args[&0]).unwrap(),
                json!({"x":"a\"b"})
            );
            assert_eq!(serde_json::from_str::<Value>(&args[&1]).unwrap(), json!({}));
        }
    }
}

#[test]
fn cached_json_prefix_escapes_model_and_id_without_changing_created() {
    let model = "model\n\"中";
    let id = "id\t\"\\";
    let mut encoder = BuiltinAdapter(WireProtocol::Openai).stream_encoder(model, true, 4096);
    let mut events = encoder
        .encode(Delta::Start {
            id: id.into(),
            model: "upstream".into(),
            usage: Usage::default(),
        })
        .unwrap();
    events.extend(encoder.encode_text("text\n\"\\😀").unwrap());
    events.extend(encoder.encode(Delta::Finish(StopReason::Stop)).unwrap());
    events.extend(encoder.encode(Delta::End).unwrap());
    let mut created = None;
    for e in events {
        if e.data == "[DONE]" {
            continue;
        }
        let value: Value = serde_json::from_slice(&e.data).unwrap();
        assert_eq!(value["id"], id);
        assert_eq!(value["model"], model);
        if let Some(created) = created {
            assert_eq!(value["created"], created);
        } else {
            created = Some(value["created"].as_u64().unwrap());
        }
    }
}

#[test]
fn parsed_stream_usage_matches_raw_observation_without_enabling_strict_billing() {
    for source in PROTOCOLS {
        let upstream = BuiltinAdapter(source);
        let mut decoder = upstream.stream_decoder(4096);
        assert!(decoder.enable_usage_observation());
        let mut raw = restai_kernel::billing::BillingRecord::default();
        let mut found_usage = false;
        for event in encode(source, deltas()) {
            let complete = upstream.observe_stream_usage(&mut raw, &event).unwrap();
            decoder.decode(event).unwrap();
            if let Some((record, update)) = decoder.take_usage_observation() {
                assert_eq!(update.unwrap(), complete);
                assert_eq!(record.input_tokens, raw.input_tokens);
                assert_eq!(record.output_tokens, raw.output_tokens);
                assert_eq!(record.cached_input_tokens, raw.cached_input_tokens);
                found_usage |= record.input_tokens.is_some() && record.output_tokens.is_some();
            }
        }
        assert!(found_usage, "no usage observed for {source:?}");
        assert!(decoder.billing().is_none());
    }

    let mut decoder = BuiltinAdapter(WireProtocol::Openai).stream_decoder(4096);
    assert!(decoder.enable_usage_observation());
    let malformed_optional = Event::data(
        r#"{"id":"id","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":"not a number"}}}"#,
    );
    assert!(decoder.decode(malformed_optional).is_ok());
    assert!(matches!(
        decoder.take_usage_observation(),
        Some((_, Err(_)))
    ));
}

#[test]
fn structured_output_keeps_schema_separate_from_anthropic_effort() {
    let source = BuiltinAdapter(WireProtocol::Anthropic);
    let target = restai_kernel::protocol::responses::Adapter;
    let schema = json!({"type":"object","properties":{"city":{"type":"string"}},"required":["city"],"additionalProperties":false});
    let canonical = source
        .decode_request(json!({
            "model":"test","max_tokens":128,"messages":[{"role":"user","content":"Weather?"}],
            "output_config":{"format":{"type":"json_schema","schema":schema}}
        }))
        .unwrap();
    let wire = target.encode_request(&canonical).unwrap();
    assert_eq!(wire["text"]["format"]["schema"], schema);
    assert_eq!(wire["store"], false);
    assert!(wire.get("reasoning").is_none());
}

#[test]
fn gemini_signature_survives_a_chat_tool_round_trip() {
    let gemini = BuiltinAdapter(WireProtocol::Gemini);
    let chat = BuiltinAdapter(WireProtocol::Openai);
    let signature = "c2lnbmF0dXJl";
    let completion = gemini.decode_response(json!({
        "responseId":"gemini_123","modelVersion":"test",
        "candidates":[{"content":{"role":"model","parts":[
            {"functionCall":{"name":"weather","args":{"city":"杭州"}},"thoughtSignature":signature}
        ]},"finishReason":"STOP"}]
    })).unwrap();
    let message = chat.encode_response(&completion).unwrap()["choices"][0]["message"].clone();
    let id = &message["tool_calls"][0]["id"];
    assert_eq!(
        message["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        signature
    );
    let history = chat.decode_request(json!({"model":"test","messages":[
        {"role":"user","content":"Weather?"},message,{"role":"tool","tool_call_id":id,"content":"Sunny"}
    ]})).unwrap();
    let wire = gemini.encode_request(&history).unwrap();
    assert_eq!(
        wire["contents"][1]["parts"][0]["thoughtSignature"],
        signature
    );
    assert_eq!(
        wire["contents"][2]["parts"][0]["functionResponse"]["id"],
        *id
    );
}

#[test]
fn responses_preserves_usage_and_citations_in_chat_json() {
    let source = restai_kernel::protocol::responses::Adapter;
    let completion = source.decode_response(json!({
        "id":"resp_test","model":"test","object":"response","status":"completed",
        "output":[{"type":"message","content":[{"type":"output_text","text":"Answer","annotations":[
            {"type":"url_citation","title":"Reference","url":"https://example.org/reference","start_index":0,"end_index":6}
        ]}]}],
        "usage":{"input_tokens":12,"output_tokens":5,"total_tokens":17,
            "input_tokens_details":{"cached_tokens":8},"output_tokens_details":{"reasoning_tokens":2}}
    })).unwrap();
    let wire = BuiltinAdapter(WireProtocol::Openai)
        .encode_response(&completion)
        .unwrap();
    assert_eq!(wire["choices"][0]["message"]["content"], "Answer");
    assert_eq!(
        wire["choices"][0]["message"]["annotations"][0]["url_citation"]["url"],
        "https://example.org/reference"
    );
    assert_eq!(wire["usage"]["prompt_tokens_details"]["cached_tokens"], 8);
    assert_eq!(
        wire["usage"]["completion_tokens_details"]["reasoning_tokens"],
        2
    );
}

#[test]
fn admits_the_same_bounded_json_and_function_fields_after_translation() {
    let chat = BuiltinAdapter(WireProtocol::Openai);
    let mut input = request();
    input["stream"] = json!(false);
    input.as_object_mut().unwrap().remove("stop");
    input["response_format"] = json!({"type":"json_schema","json_schema":{"name":"fixture","schema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"],"additionalProperties":false},"strict":true}});
    let canonical = chat.decode_request(input).unwrap();
    for protocol in ["openai", "openai-responses", "gemini"] {
        let adapter = restai_kernel::protocol::builtin_adapter(protocol).unwrap();
        let wire = adapter.encode_request(&canonical).unwrap();
        let result = adapter
            .inspect_metered_request(restai_kernel::json::Ref::Compat(&wire), false, "test")
            .unwrap();
        assert_eq!(result.output_cap, Some(128), "{protocol}");
    }
}

#[test]
fn citations_are_outside_structured_json_in_a_converted_chat_stream() {
    let source = restai_kernel::protocol::responses::Adapter;
    let mut decoder = source.stream_decoder(16384);
    let mut encoder = BuiltinAdapter(WireProtocol::Openai).stream_encoder("test", true, 16384);
    let text = r#"{"city":"杭州"}"#;
    let annotation = json!({"type":"url_citation","title":"Reference","url":"https://example.org/reference","start_index":0,"end_index":6});
    let part = json!({"type":"output_text","text":text,"annotations":[annotation]});
    let item = json!({"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[part]});
    let terminal = json!({"id":"r","object":"response","model":"test","status":"completed","output":[item],"usage":{"input_tokens":12,"output_tokens":2,"total_tokens":14}});
    let events = [
        (
            "response.created",
            json!({"response":{"id":"r","object":"response","model":"test","status":"in_progress","output":[]}}),
        ),
        (
            "response.output_item.added",
            json!({"output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","content":[]}}),
        ),
        (
            "response.content_part.added",
            json!({"output_index":0,"item_id":"msg_1","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        ),
        (
            "response.output_text.done",
            json!({"output_index":0,"item_id":"msg_1","content_index":0,"text":text}),
        ),
        (
            "response.content_part.done",
            json!({"output_index":0,"item_id":"msg_1","content_index":0,"part":part}),
        ),
        (
            "response.output_item.done",
            json!({"output_index":0,"item":item}),
        ),
        ("response.completed", json!({"response":terminal})),
    ];
    let mut delivered = String::new();
    let mut citation_seen = false;
    for (i, (kind, mut event)) in events.into_iter().enumerate() {
        event["type"] = json!(kind);
        event["sequence_number"] = json!(i);
        for event in decoder
            .transcode(Event::json(Some(kind), &event).unwrap(), encoder.as_mut())
            .unwrap()
        {
            if let Ok(reply) = serde_json::from_slice::<Value>(&event.data) {
                let delta = &reply["choices"][0]["delta"];
                delivered.push_str(delta["content"].as_str().unwrap_or(""));
                citation_seen |= delta["annotations"][0]["url_citation"]["title"] == "Reference";
            }
        }
    }
    assert_eq!(
        serde_json::from_str::<Value>(&delivered).unwrap(),
        json!({"city":"杭州"})
    );
    assert!(citation_seen);
}
