#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use restai_kernel::{
    protocol::{self, Content, Delta, StopReason, Usage},
    sse::Event,
};
use serde_json::{Value, json};

fn adapter(name: &str) -> std::sync::Arc<dyn protocol::ProtocolAdapter> {
    protocol::builtin_adapter(name).unwrap()
}
fn request() -> Value {
    json!({"model":"m","max_tokens":128,"messages":[{"role":"user","content":"hi"}]})
}
fn completion(reasoning: Value) -> Value {
    json!({"id":"c","model":"m","choices":[{"index":0,"message":{"role":"assistant","reasoning_content":reasoning,"content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":7,"total_tokens":10}})
}
fn start() -> Delta {
    Delta::Start {
        id: "c".into(),
        model: "m".into(),
        usage: Usage::new(3, 0),
    }
}
fn sequence() -> Vec<Delta> {
    vec![
        start(),
        Delta::Reasoning("先想\n".into()),
        Delta::Reasoning("一步".into()),
        Delta::ReasoningEnd,
        Delta::Text("visible one".into()),
        Delta::Reasoning("再想".into()),
        Delta::ReasoningEnd,
        Delta::Text("visible two".into()),
        Delta::ToolStart {
            thought_signature: None,
            index: 0,
            id: "call".into(),
            name: "f".into(),
        },
        Delta::ToolArguments {
            index: 0,
            json: "{}".into(),
        },
        Delta::Usage(Usage::new(3, 7)),
        Delta::Finish(StopReason::ToolCalls),
        Delta::End,
    ]
}
fn encode(name: &str, deltas: Vec<Delta>) -> Vec<Event> {
    let mut e = adapter(name).stream_encoder("m", true, 65536);
    deltas
        .into_iter()
        .flat_map(|d| e.encode(d).unwrap())
        .collect()
}
fn decode(name: &str, events: Vec<Event>) -> Vec<Delta> {
    let mut d = adapter(name).stream_decoder(65536);
    let mut out = Vec::new();
    for e in events {
        out.extend(d.decode(e).unwrap());
    }
    out.extend(d.finish().unwrap());
    out
}
fn thoughts(deltas: &[Delta]) -> String {
    deltas
        .iter()
        .filter_map(|d| {
            if let Delta::Reasoning(s) = d {
                Some(s.as_str())
            } else {
                None
            }
        })
        .collect()
}
fn text(deltas: &[Delta]) -> String {
    deltas
        .iter()
        .filter_map(|d| {
            if let Delta::Text(s) = d {
                Some(s.as_str())
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn provider_controls_are_explicit_and_roundtrip_without_model_name_heuristics() {
    for controls in [
        json!({"thinking":{"type":"enabled"},"reasoning_effort":"max"}),
        json!({"reasoning_split":true}),
        json!({"reasoning_split":false}),
        json!({"thinking":{"type":"enabled","keep":"all"}}),
        json!({"thinking":{"type":"enabled","keep":null}}),
        json!({"thinking":{"type":"enabled","clear_thinking":false}}),
        json!({"enable_thinking":true,"thinking_budget":4096}),
        json!({"reasoning":{"enabled":true,"max_tokens":4096}}),
    ] {
        let mut v = request();
        v.as_object_mut()
            .unwrap()
            .extend(controls.as_object().unwrap().clone());
        let r = adapter("openai").decode_request(v).unwrap();
        let wire = adapter("openai").encode_request(&r).unwrap();
        for (key, value) in controls.as_object().unwrap() {
            assert_eq!(&wire[key], value, "{key}");
        }
    }
}
#[test]
fn retained_tool_history_keeps_every_turn_reasoning_and_does_not_mix_it_with_content() {
    let mut v = request();
    v["messages"] = json!([
        {"role":"user","content":"do it"},
        {"role":"assistant","content":"before","reasoning_content":"first","tool_calls":[{"id":"a","type":"function","function":{"name":"f","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"a","content":"one"},
        {"role":"assistant","content":null,"reasoning_content":"second","tool_calls":[{"id":"b","type":"function","function":{"name":"f","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"b","content":"two"},
        {"role":"assistant","content":"answer","reasoning_content":"third"}]);
    let r = adapter("openai").decode_request(v).unwrap();
    for target in ["openai", "anthropic", "gemini"] {
        let wire = adapter(target).encode_request(&r).unwrap();
        let again = adapter(target).decode_request(wire).unwrap();
        let all: Vec<_> = again
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|p| {
                if let Content::Reasoning { text, .. } = p {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(all, vec!["first", "second", "third"], "{target}");
    }
}
#[test]
fn reasoning_only_empty_and_null_are_distinct_and_invalid_types_fail() {
    for value in [json!(""), json!("thought"), Value::Null] {
        let c = adapter("openai")
            .decode_response(completion(value.clone()))
            .unwrap();
        let wire = adapter("openai").encode_response(&c).unwrap();
        if value.is_null() {
            assert!(
                wire["choices"][0]["message"]
                    .get("reasoning_content")
                    .is_none()
            );
        } else {
            assert_eq!(wire["choices"][0]["message"]["reasoning_content"], value);
        }
    }
    for bad in [json!(7), json!({}), json!([]), json!(true)] {
        assert!(adapter("openai").decode_response(completion(bad)).is_err());
    }
    let mut v = request();
    v["messages"][0]["reasoning_content"] = json!("user thought");
    assert!(adapter("openai").decode_request(v).is_err());
}
#[test]
fn visible_reasoning_json_crosses_three_protocols_without_changing_total_usage() {
    let c = adapter("openai")
        .decode_response(completion(json!("thought")))
        .unwrap();
    for name in ["openai", "anthropic", "gemini"] {
        let wire = adapter(name).encode_response(&c).unwrap();
        let again = adapter(name).decode_response(wire).unwrap();
        assert_eq!(again.content, c.content, "{name}");
        assert_eq!(again.usage, c.usage);
    }
}
#[test]
fn bridged_reasoning_surfaces_as_summary_items_on_a_responses_client() {
    // Chat upstreams expose thinking models' reasoning as reasoning_content.
    // The bridge maps it to native reasoning items with summary_text parts so
    // Responses clients keep the reasoning; history echoes ride back through
    // the request decoder. Usage still bills the reasoning tokens.
    let c = adapter("openai")
        .decode_response(completion(json!("thought")))
        .unwrap();
    let wire = adapter("openai-responses").encode_response(&c).unwrap();
    assert_eq!(wire["status"], "completed");
    let output = wire["output"].as_array().unwrap();
    assert_eq!(output[0]["type"], "reasoning");
    assert_eq!(output[0]["summary"][0]["type"], "summary_text");
    assert_eq!(output[0]["summary"][0]["text"], "thought");
    assert_eq!(output[1]["type"], "message");
    assert_eq!(output[1]["content"][0]["text"], "answer");
    assert_eq!(wire["usage"]["total_tokens"], 10);
    // The emitted object decodes back into the same content, usage intact.
    let again = adapter("openai-responses")
        .decode_response(wire.clone())
        .unwrap();
    assert_eq!(again.content, c.content);
    assert_eq!(
        again.usage,
        Usage {
            cached_input: Some(0),
            reasoning_output: Some(0),
            ..c.usage
        }
    );

    // Reasoning history echoed as input items becomes assistant reasoning and
    // re-encodes back to native items (multi-turn round-trip).
    let history = json!({
        "model":"m","max_output_tokens":128,"stream":false,
        "input":[
            {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"thought"}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]},
        ],
    });
    let r = adapter("openai-responses").decode_request(history).unwrap();
    let encoded = adapter("openai-responses").encode_request(&r).unwrap();
    let items = encoded["input"].as_array().unwrap();
    assert_eq!(items[0]["type"], "reasoning");
    assert_eq!(items[0]["summary"][0]["text"], "thought");
    // Chat upstreams receive the same history as reasoning_content.
    let chat = adapter("openai").encode_request(&r).unwrap();
    assert_eq!(chat["messages"][0]["role"], "assistant");
    assert_eq!(chat["messages"][0]["reasoning_content"], "thought");

    // Streaming: reasoning deltas surface as native summary events while the
    // answer text, tool calls and usage still stream and decode back.
    let events = encode("openai-responses", sequence());
    let mut summary_deltas = 0;
    for event in &events {
        let bytes: Vec<u8> = event
            .encode()
            .unwrap()
            .into_iter()
            .flat_map(|b| b.to_vec())
            .collect();
        let text = String::from_utf8(bytes).unwrap();
        if text.contains("response.reasoning_summary_text.delta") {
            summary_deltas += 1;
        }
        assert!(!text.contains("requires native"), "{text}");
    }
    assert_eq!(summary_deltas, 3, "two reasoning rounds' deltas stream");
    let deltas = decode("openai-responses", events);
    assert_eq!(thoughts(&deltas), "先想\n一步再想");
    assert!(text(&deltas).contains("visible one"));
    assert!(text(&deltas).contains("visible two"));
    assert!(deltas.iter().any(|d| matches!(d, Delta::ToolStart { .. })));
    assert!(
        deltas
            .iter()
            .any(|d| matches!(d, Delta::Usage(u) if u.output == 7))
    );
}
#[test]
fn interleaved_stream_order_matches_owned_and_fused_paths_across_every_supported_pair() {
    for source in ["openai", "anthropic", "gemini"] {
        for target in ["openai", "anthropic", "gemini"] {
            let events = encode(source, sequence());
            let mut d = adapter(source).stream_decoder(65536);
            let mut e = adapter(target).stream_encoder("m", true, 65536);
            let mut fused = Vec::new();
            for event in events.clone() {
                d.transcode_into(event, e.as_mut(), &mut fused).unwrap();
            }
            for delta in d.finish().unwrap() {
                fused.extend(e.encode(delta).unwrap());
            }
            let owned = encode(target, decode(source, events));
            let converted = decode(target, fused);
            let owned = decode(target, owned);
            assert_eq!(thoughts(&converted), "先想\n一步再想");
            assert_eq!(text(&converted), "visible onevisible two");
            let semantic = |ds: Vec<Delta>| {
                ds.into_iter()
                    .filter(|d| {
                        matches!(
                            d,
                            Delta::Reasoning(_)
                                | Delta::Text(_)
                                | Delta::ToolStart { .. }
                                | Delta::ToolArguments { .. }
                        )
                    })
                    .map(|d| serde_json::to_value(d).unwrap())
                    .collect::<Vec<_>>()
            };
            assert_eq!(semantic(converted), semantic(owned), "{source}->{target}");
        }
    }
}
#[test]
fn anthropic_empty_signature_is_unsigned_in_chat_tool_history() {
    let messages = adapter("anthropic");
    let chat = adapter("openai");
    let mut request = json!({
        "model":"m", "max_tokens":128,
        "messages":[
            {"role":"user","content":"run the tool"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"prior thought","signature":""},
                {"type":"tool_use","id":"call_1","name":"f","input":{}}
            ]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"ok"}]}
        ]
    });
    let mut buffer = serde_json::to_vec(&request).unwrap();
    let (_, parsed) = messages
        .decode_request_buffer(&mut buffer, "/v1/messages")
        .unwrap();
    let wire = chat.encode_request(&parsed).unwrap();
    assert_eq!(wire["messages"][1]["reasoning_content"], "prior thought");
    assert_eq!(wire["messages"][1]["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        wire["messages"][2],
        json!({"role":"tool","tool_call_id":"call_1","content":"ok"})
    );
    let owned = messages.decode_request(request.clone()).unwrap();
    assert_eq!(chat.encode_request(&owned).unwrap(), wire);

    for signature in ["opaque-signature", " "] {
        request["messages"][1]["content"][0]["signature"] = json!(signature);
        let parsed = messages.decode_request(request.clone()).unwrap();
        assert!(
            chat.encode_request(&parsed).is_err(),
            "nonempty signatures stay opaque"
        );
        assert_eq!(
            messages.encode_request(&parsed).unwrap()["messages"][1]["content"][0]["signature"],
            signature
        );
    }
    request["messages"][1]["content"][0]["signature"] = json!(42);
    assert!(messages.decode_request(request.clone()).is_err());
    request["messages"][1]["content"][0] = json!({"type":"redacted_thinking","data":"opaque"});
    let parsed = messages.decode_request(request).unwrap();
    assert!(
        chat.encode_request(&parsed).is_err(),
        "redacted blocks stay opaque"
    );
}

#[test]
fn signed_omitted_and_redacted_anthropic_blocks_roundtrip_without_fabricating_signatures() {
    let v = json!({"id":"c","model":"m","content":[{"type":"thinking","thinking":"","signature":"opaque"},{"type":"redacted_thinking","data":"encrypted"},{"type":"text","text":"answer"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":7}});
    let c = adapter("anthropic").decode_response(v.clone()).unwrap();
    assert_eq!(
        adapter("anthropic").encode_response(&c).unwrap()["content"],
        v["content"]
    );
    for target in [
        "openai",
        "gemini",
        "openai-responses",
        "gemini-interactions",
    ] {
        assert!(
            adapter(target).encode_response(&c).is_err(),
            "{target} must not drop signature"
        );
    }
    let deltas = vec![
        start(),
        Delta::Reasoning("".into()),
        Delta::ReasoningSignature("opaque".into()),
        Delta::ReasoningEnd,
        Delta::RedactedThinking("encrypted".into()),
        Delta::Text("answer".into()),
        Delta::Finish(StopReason::Stop),
        Delta::End,
    ];
    let out = decode("anthropic", encode("anthropic", deltas));
    assert!(
        out.iter()
            .any(|d| matches!(d,Delta::ReasoningSignature(s) if s=="opaque"))
    );
    assert!(
        out.iter()
            .any(|d| matches!(d,Delta::RedactedThinking(s) if s=="encrypted"))
    );
}
#[test]
fn structured_chat_reasoning_details_preserve_encrypted_payload_and_unknown_metadata() {
    let details = json!([{"type":"reasoning.encrypted","data":"opaque","format":"provider-v1","index":0,"new_metadata":{"x":1}}]);
    let mut v = completion(json!("summary"));
    v["choices"][0]["message"]["reasoning_details"] = details.clone();
    let c = adapter("openai").decode_response(v).unwrap();
    assert_eq!(
        adapter("openai").encode_response(&c).unwrap()["choices"][0]["message"]["reasoning_details"],
        details
    );
    let raw = details.as_array().unwrap().clone();
    let out = decode(
        "openai",
        encode(
            "openai",
            vec![
                start(),
                Delta::ReasoningDetails(raw.clone()),
                Delta::Text("answer".into()),
                Delta::Finish(StopReason::Stop),
                Delta::End,
            ],
        ),
    );
    assert!(
        out.iter()
            .any(|d| matches!(d,Delta::ReasoningDetails(ds) if ds==&raw))
    );
    assert!(adapter("anthropic").encode_response(&c).is_err());
}
#[test]
fn aliases_do_not_duplicate_reasoning_and_conflicting_aliases_are_rejected() {
    let mut v = completion(json!("same"));
    v["choices"][0]["message"]["reasoning"] = json!("same");
    let c = adapter("openai").decode_response(v.clone()).unwrap();
    assert_eq!(
        c.content
            .iter()
            .filter(|c| matches!(c, Content::Reasoning { .. }))
            .count(),
        1
    );
    v["choices"][0]["message"]["reasoning"] = json!("different");
    assert!(adapter("openai").decode_response(v).is_err());
}
#[test]
fn thoughts_count_as_first_content_even_without_answer_text() {
    for name in ["openai", "anthropic", "gemini"] {
        let events = encode(
            name,
            vec![
                start(),
                Delta::Reasoning("thought".into()),
                Delta::ReasoningEnd,
                Delta::Finish(StopReason::Stop),
                Delta::End,
            ],
        );
        let mut d = adapter(name).stream_decoder(4096);
        d.enable_content_observation();
        for e in events {
            d.decode(e).unwrap();
        }
        assert!(d.has_content(), "{name}");
    }
}
#[test]
fn reasoning_after_finish_and_thinking_after_signature_are_errors() {
    let mut d = adapter("openai").stream_decoder(4096);
    for e in encode("openai", vec![start(), Delta::Finish(StopReason::Stop)]) {
        d.decode(e).unwrap();
    }
    assert!(
        d.decode(
            Event::json(
                None,
                &json!({"choices":[{"delta":{"reasoning_content":"late"}}]})
            )
            .unwrap()
        )
        .is_err()
    );
    let mut e = adapter("anthropic").stream_encoder("m", true, 4096);
    e.encode(start()).unwrap();
    e.encode(Delta::Reasoning("thought".into())).unwrap();
    e.encode(Delta::ReasoningSignature("s".into())).unwrap();
    assert!(e.encode(Delta::Reasoning("late".into())).is_err());
}
#[test]
fn portable_controls_convert_and_retention_stays_native() {
    let mut v = request();
    v["reasoning_effort"] = json!("high");
    let r = adapter("openai").decode_request(v).unwrap();
    assert_eq!(
        adapter("anthropic").encode_request(&r).unwrap()["output_config"]["effort"],
        "high"
    );
    assert_eq!(
        adapter("openai-responses").encode_request(&r).unwrap()["reasoning"]["effort"],
        "high"
    );
    let mut v = request();
    v["thinking"] = json!({"type":"adaptive","display":"omitted"});
    let r = adapter("openai").decode_request(v).unwrap();
    assert_eq!(
        adapter("anthropic").encode_request(&r).unwrap()["thinking"],
        json!({"type":"adaptive","display":"omitted"})
    );
    for controls in [
        json!({"thinking":{"type":"enabled","clear_thinking":false}}),
        json!({"thinking":{"type":"enabled","keep":"all"}}),
    ] {
        let mut v = request();
        v.as_object_mut()
            .unwrap()
            .extend(controls.as_object().unwrap().clone());
        let r = adapter("openai").decode_request(v).unwrap();
        assert!(adapter("anthropic").encode_request(&r).is_err());
    }
}
#[test]
fn chat_and_messages_reasoning_preferences_convert_to_responses() {
    for (controls, expected) in [
        (json!({"thinking":{"type":"disabled"}}), None),
        (
            json!({"thinking":{"type":"disabled"},"reasoning_effort":"high"}),
            None,
        ),
        (json!({"reasoning":{"enabled":false,"effort":"high"}}), None),
        (json!({"enable_thinking":false}), None),
        (json!({"reasoning_split":true}), None),
        (json!({"thinking":{"type":"adaptive"}}), None),
        (json!({"reasoning_effort":"none"}), Some("none")),
        (
            json!({"thinking":{"type":"enabled","budget_tokens":4096}}),
            Some("medium"),
        ),
        (
            json!({"reasoning":{"enabled":true,"effort":"low","max_tokens":32768}}),
            Some("low"),
        ),
    ] {
        let mut v = request();
        v.as_object_mut()
            .unwrap()
            .extend(controls.as_object().unwrap().clone());
        let r = adapter("openai").decode_request(v).unwrap();
        let wire = adapter("openai-responses").encode_request(&r).unwrap();
        assert_eq!(wire["reasoning"]["effort"].as_str(), expected, "{controls}");
        if expected.is_none() {
            assert!(
                !wire.as_object().unwrap().contains_key("reasoning"),
                "{controls}"
            );
        }
        assert_eq!(wire["max_output_tokens"], 128);
    }

    let v = json!({"model":"m","max_tokens":128,"messages":[{"role":"user","content":"hi"}],
        "thinking":{"type":"enabled","budget_tokens":8192}});
    let r = adapter("anthropic").decode_request(v.clone()).unwrap();
    let chat = adapter("openai").encode_request(&r).unwrap();
    assert_eq!(chat["thinking"], v["thinking"]);
    assert!(chat.get("reasoning_effort").is_none());
    let responses = adapter("openai-responses").encode_request(&r).unwrap();
    assert_eq!(responses["reasoning"]["effort"], "medium");
    assert_eq!(responses["max_output_tokens"], 128);
}

#[test]
fn chat_and_gemini_translate_portable_levels() {
    let mut v = request();
    v["reasoning_effort"] = json!("high");
    let r = adapter("openai").decode_request(v).unwrap();
    assert_eq!(
        adapter("gemini").encode_request(&r).unwrap()["generationConfig"]["thinkingConfig"],
        json!({"thinkingLevel":"HIGH"})
    );
    let mut v = request();
    v["reasoning_effort"] = json!("none");
    let r = adapter("openai").decode_request(v).unwrap();
    assert_eq!(
        adapter("anthropic").encode_request(&r).unwrap()["thinking"],
        json!({"type":"disabled"})
    );

    let v = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
        "generationConfig":{"thinkingConfig":{"thinkingLevel":"LOW"}}});
    let r = adapter("gemini").decode_request(v).unwrap();
    assert_eq!(
        adapter("openai").encode_request(&r).unwrap()["reasoning_effort"],
        "low"
    );
}

#[test]
fn malformed_controls_and_unknown_control_semantics_fail_closed() {
    for controls in [
        json!({"thinking":{"type":"enabled","clear_thinking":"false"}}),
        json!({"thinking":{"type":"enabled","keep":"some"}}),
        json!({"thinking":{"type":"enabled","budget_tokens":-1}}),
        json!({"thinking":{"type":"enabled","unknown":true}}),
        json!({"reasoning_effort":"bogus"}),
        json!({"reasoning_split":1}),
        json!({"reasoning":{"enabled":"yes"}}),
    ] {
        let mut v = request();
        v.as_object_mut()
            .unwrap()
            .extend(controls.as_object().unwrap().clone());
        assert!(adapter("openai").decode_request(v).is_err(), "{controls}");
    }
}
#[test]
fn native_reasoning_settings_round_trip_and_context_scope_stays_native() {
    let v = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":128,"thinkingConfig":{"includeThoughts":true,"thinkingBudget":-1}}});
    let r = adapter("gemini").decode_request(v.clone()).unwrap();
    assert_eq!(
        adapter("gemini").encode_request(&r).unwrap()["generationConfig"],
        v["generationConfig"]
    );
    assert!(
        adapter("openai")
            .encode_request(&r)
            .unwrap()
            .get("reasoning_effort")
            .is_none()
    );
    let v = json!({"model":"m","input":"hi","reasoning":{"effort":"high","summary":"auto","context":"all_turns"}});
    let r = adapter("openai-responses")
        .decode_request(v.clone())
        .unwrap();
    assert_eq!(
        adapter("openai-responses").encode_request(&r).unwrap()["reasoning"],
        v["reasoning"]
    );
    assert!(adapter("openai").encode_request(&r).is_err());
}
#[test]
fn native_minimax_think_tags_are_preserved_as_content_not_heuristically_parsed() {
    let mut v = completion(Value::Null);
    v["choices"][0]["message"]["content"] = json!("<think>original</think>answer");
    let c = adapter("openai").decode_response(v).unwrap();
    assert!(matches!(&c.content[0],Content::Text(t) if t=="<think>original</think>answer"));
}
#[test]
fn metered_reasoning_keeps_the_total_cap_and_still_rejects_hosted_charges() {
    for (name, v) in [
        (
            "openai",
            json!({"model":"m","max_tokens":128,"thinking":{"type":"enabled","keep":"all"},"messages":[{"role":"assistant","content":"a","reasoning_content":"thought"}]}),
        ),
        (
            "anthropic",
            json!({"model":"m","max_tokens":128,"thinking":{"type":"adaptive"},"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"","signature":"opaque"},{"type":"text","text":"a"}]}]}),
        ),
        (
            "gemini",
            json!({"generationConfig":{"maxOutputTokens":128,"thinkingConfig":{"thinkingBudget":-1}},"contents":[{"role":"model","parts":[{"thought":true,"text":"thought"}]}]}),
        ),
    ] {
        let proof =
            protocol::inspect_metered(name, restai_kernel::json::Ref::Compat(&v), false, "m")
                .unwrap();
        assert_eq!(proof.output_cap, Some(128));
        let mut v = v;
        v["tools"] = json!([{"type":"web_search","name":"search"}]);
        assert!(
            protocol::inspect_metered(name, restai_kernel::json::Ref::Compat(&v), false, "m")
                .is_err()
        );
    }
}
#[test]
fn client_session_converts_reasoning_over_every_utf8_sse_byte_boundary() {
    let events = encode(
        "anthropic",
        vec![
            start(),
            Delta::Reasoning("思考😀".into()),
            Delta::ReasoningEnd,
            Delta::Text("回答".into()),
            Delta::Finish(StopReason::Stop),
            Delta::End,
        ],
    );
    let wire: Vec<u8> = events
        .iter()
        .flat_map(|e| e.encode().unwrap().into_iter().flat_map(|b| b.to_vec()))
        .collect();
    for split in 0..=wire.len() {
        let mut s = restai_kernel::Session::new(restai_kernel::ClientConfig {
            upstream_protocol: "anthropic".into(),
            upstream_url: "https://example.test/v1/messages".into(),
            ..Default::default()
        })
        .unwrap();
        let mut v = request();
        v["stream"] = json!(true);
        s.prepare_request(&serde_json::to_vec(&v).unwrap()).unwrap();
        s.start_response(200, "text/event-stream").unwrap();
        let mut out = s.push_response(&wire[..split]).unwrap();
        if !s.is_complete() {
            out.extend(s.push_response(&wire[split..]).unwrap());
        }
        out.extend(s.finish().unwrap());
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("reasoning_content"));
        assert!(out.contains("思考😀"));
        assert!(out.contains("回答"));
        assert!(out.contains("[DONE]"));
    }
}
