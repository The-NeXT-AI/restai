//! Official-wire conformance, separate from encoder/decoder self-roundtrips.
#![cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use restai_kernel as sdk;
#[path = "support/protocol_fixtures.rs"]
mod fixtures;
use fixtures::*;
use sdk::{
    protocol::{self, Content, StopReason},
    sse::Event,
};
use serde_json::{Value, json};

fn fixture_request(name: &str) {
    assert_request(&decode_request(name, &fixture(name)["request"]).unwrap());
}
fn fixture_response(name: &str, tools: bool) {
    let f = fixture(name);
    let a = protocol::builtin_adapter(name).unwrap();
    let value = f[if tools { "tool_response" } else { "response" }].clone();
    let c = a.decode_response(value.clone()).unwrap();
    let mut bytes = serde_json::to_vec(&value).unwrap();
    let borrowed = a.decode_response_buffer(&mut bytes).unwrap();
    assert_eq!(
        serde_json::to_value(&borrowed).unwrap(),
        serde_json::to_value(&c).unwrap()
    );
    assert_eq!(c.id, "fixture_1");
    assert_eq!(c.model, "fixture-model");
    assert_eq!(c.usage, sdk::protocol::Usage::new(11, 7));
    assert_eq!(
        c.reason,
        if tools {
            StopReason::ToolCalls
        } else {
            StopReason::Stop
        }
    );
    let expected = if tools {
        vec![
            Content::Text(f["expected"]["text"].as_str().unwrap().into()),
            Content::ToolCall {
                thought_signature: None,
                id: "call_weather".into(),
                name: "weather".into(),
                arguments: json!({"city":"上海","days":2}),
            },
            Content::ToolCall {
                thought_signature: None,
                id: "call_clock".into(),
                name: "clock".into(),
                arguments: json!({}),
            },
        ]
    } else {
        vec![Content::Text(
            f["expected"]["text"].as_str().unwrap().into(),
        )]
    };
    assert_eq!(c.content, expected);
}
fn fixture_stream(name: &str, tools: bool) {
    assert_snapshot(
        &snapshot(decode(name, events(&fixture(name), tools)).unwrap()),
        tools,
    );
}
fn fragmentation(name: &str) {
    let original = wire(&events(&fixture(name), true));
    for ending in ["\n", "\r\n", "\r"] {
        let text = String::from_utf8(original.clone())
            .unwrap()
            .replace('\n', ending);
        let bytes = [
            b"\xef\xbb\xbf: heartbeat".as_slice(),
            ending.as_bytes(),
            text.as_bytes(),
        ]
        .concat();
        for split in 0..=bytes.len() {
            let parsed = parse_chunks([&bytes[..split], &bytes[split..]]).unwrap();
            assert_snapshot(&snapshot(decode(name, parsed).unwrap()), true);
        }
        assert_snapshot(
            &snapshot(decode(name, parse_chunks(bytes.chunks(1)).unwrap()).unwrap()),
            true,
        );
    }
}
fn truncated(name: &str) {
    let es = events(&fixture(name), true);
    for cut in 0..es.len() {
        let mut d = protocol::builtin_adapter(name).unwrap().stream_decoder(MAX);
        for event in es[..cut].iter().cloned() {
            d.decode(event).unwrap();
        }
        assert!(
            d.finish().is_err(),
            "{name}: accepted prefix {cut}/{}",
            es.len()
        );
    }
}
fn malformed_request(name: &str) {
    let f = fixture(name);
    for (key, bad) in [
        ("stream", json!("true")),
        ("unexpected_semantics", json!({"enabled":true})),
    ] {
        let mut v = f["request"].clone();
        v[key] = bad;
        assert!(decode_request(name, &v).is_err(), "{name}: {key}");
    }
    let pointer = match name {
        "openai" => "/max_completion_tokens",
        "anthropic" => "/max_tokens",
        "gemini" => "/generationConfig/maxOutputTokens",
        "openai-responses" => "/max_output_tokens",
        _ => "/generation_config/max_output_tokens",
    };
    for bad in [json!(0), json!(-1), json!(1.5), json!("64")] {
        let mut v = f["request"].clone();
        *v.pointer_mut(pointer).unwrap() = bad;
        assert!(
            decode_request(name, &v).is_err(),
            "{name}: invalid limit {v}"
        );
    }
    let mut nullable = f["request"].clone();
    *nullable.pointer_mut(pointer).unwrap() = Value::Null;
    let result = decode_request(name, &nullable);
    if name == "anthropic" {
        assert!(result.is_err(), "Messages requires a token limit");
    } else {
        assert_eq!(
            result.unwrap().max_tokens,
            None,
            "{name}: optional token limit"
        );
    }
}
macro_rules! provider {
    ($module:ident,$name:literal,$feature:literal) => {
        #[cfg(feature=$feature)]
        mod $module {
            use super::*;
            #[test]
            fn official_request() {
                fixture_request($name);
            }
            #[test]
            fn official_response() {
                fixture_response($name, false);
            }
            #[test]
            fn official_parallel_tools() {
                fixture_response($name, true);
            }
            #[test]
            fn official_text_stream() {
                fixture_stream($name, false);
            }
            #[test]
            fn official_tool_stream() {
                fixture_stream($name, true);
            }
            #[test]
            fn every_byte_split_bom_and_line_ending() {
                fragmentation($name);
            }
            #[test]
            fn every_incomplete_event_prefix_fails() {
                truncated($name);
            }
            #[test]
            fn malformed_and_unmapped_requests_fail() {
                malformed_request($name);
            }
        }
    };
}
provider!(openai, "openai", "protocol-openai");
provider!(responses, "openai-responses", "protocol-openai");
provider!(anthropic, "anthropic", "protocol-anthropic");
provider!(gemini, "gemini", "protocol-gemini");
provider!(interactions, "gemini-interactions", "protocol-gemini");

#[test]
fn official_requests_cross_every_compiled_pair() {
    for source in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let canonical = decode_request(source, &fixture(source)["request"]).unwrap();
        for target in NAMES
            .into_iter()
            .filter(|n| protocol::builtin_adapter(n).is_ok())
        {
            let encoded = protocol::builtin_adapter(target)
                .unwrap()
                .encode_request(&canonical)
                .unwrap();
            assert_request(&decode_request(target, &encoded).unwrap());
            // Provider-specific fields must not leak across the wire boundary.
            match target {
                "gemini" => {
                    assert!(encoded.get("model").is_none());
                    assert!(encoded.get("stream").is_none());
                    assert_eq!(encoded["generationConfig"]["maxOutputTokens"], 64);
                }
                "openai-responses" => {
                    assert_eq!(encoded["store"], false);
                    assert!(encoded.get("stream_options").is_none());
                    assert_eq!(encoded["tools"][0]["type"], "function");
                    assert!(encoded["tools"][0].get("function").is_none());
                }
                "gemini-interactions" => {
                    assert_eq!(encoded["store"], false);
                    assert!(encoded.get("contents").is_none());
                    assert_eq!(encoded["generation_config"]["max_output_tokens"], 64);
                }
                "anthropic" => {
                    assert_eq!(encoded["max_tokens"], 64);
                    assert!(encoded.get("stream_options").is_none());
                    assert_eq!(encoded["tools"][0]["input_schema"]["type"], "object");
                }
                _ => {
                    assert_eq!(encoded["stream_options"]["include_usage"], true);
                    assert_eq!(encoded["tools"][0]["function"]["name"], "weather");
                }
            }
        }
    }
}
#[test]
fn official_tool_histories_cross_every_compiled_pair() {
    for source in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let canonical = decode_request(source, &request(source, true)).unwrap();
        for target in NAMES
            .into_iter()
            .filter(|n| protocol::builtin_adapter(n).is_ok())
        {
            let encoded = protocol::builtin_adapter(target)
                .unwrap()
                .encode_request(&canonical)
                .unwrap();
            let decoded = decode_request(target, &encoded).unwrap();
            let calls = decoded
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .filter_map(|c| {
                    if let Content::ToolCall {
                        id,
                        name,
                        arguments,
                        ..
                    } = c
                    {
                        Some((id, name, arguments))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 2, "{source}->{target}");
            assert_eq!(calls[0].0, "call_weather");
            assert_eq!(calls[1].0, "call_clock");
            assert_eq!(calls[0].2, &json!({"city":"上海","days":2}));
            let results = decoded
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .filter_map(|c| {
                    if let Content::ToolResult { id, result, .. } = c {
                        Some((id, result))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(results.len(), 2, "{source}->{target}");
            assert_eq!(results[0].0, "call_weather");
            assert_eq!(results[1].0, "call_clock");
            for ((_, actual), text) in results.iter().zip(["sunny", "12:00"]) {
                let original = if source == "gemini" {
                    json!({"result":text})
                } else {
                    json!(text)
                };
                let expected = if target == "gemini" {
                    if original.is_object() {
                        original
                    } else {
                        json!({"result":original})
                    }
                } else if target == "gemini-interactions" || original.is_string() {
                    original
                } else {
                    json!(serde_json::to_string(&original).unwrap())
                };
                assert_eq!(
                    **actual, expected,
                    "{source}->{target}: result representation changed"
                );
            }
        }
    }
}
#[test]
fn official_responses_cross_every_compiled_pair() {
    for source in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        for tools in [false, true] {
            let f = fixture(source);
            let c = protocol::builtin_adapter(source)
                .unwrap()
                .decode_response(f[if tools { "tool_response" } else { "response" }].clone())
                .unwrap();
            for target in NAMES
                .into_iter()
                .filter(|n| protocol::builtin_adapter(n).is_ok())
            {
                let a = protocol::builtin_adapter(target).unwrap();
                let encoded = a.encode_response_at(&c, 123).unwrap();
                let result = a.decode_response(encoded.clone()).unwrap();
                assert_eq!(result.content, c.content, "{source}->{target}");
                assert_eq!(result.reason, c.reason);
                assert_eq!(result.usage, fixture_usage(target == "openai-responses"));
                match target {
                    "openai" => {
                        assert_eq!(encoded["object"], "chat.completion");
                        assert_eq!(encoded["created"], 123);
                        assert_eq!(encoded["usage"]["total_tokens"], 18);
                    }
                    "anthropic" => {
                        assert_eq!(encoded["type"], "message");
                        assert_eq!(encoded["role"], "assistant");
                    }
                    "openai-responses" => {
                        assert_eq!(encoded["object"], "response");
                        assert_eq!(encoded["created_at"], 123);
                        assert_eq!(encoded["status"], "completed");
                    }
                    "gemini" => assert_eq!(encoded["candidates"][0]["content"]["role"], "model"),
                    _ => assert_eq!(
                        encoded["status"],
                        if tools {
                            "requires_action"
                        } else {
                            "completed"
                        }
                    ),
                }
            }
        }
    }
}
#[test]
fn official_streams_cross_every_compiled_pair_owned_and_fused() {
    for source in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        for target in NAMES
            .into_iter()
            .filter(|n| protocol::builtin_adapter(n).is_ok())
        {
            for tools in [false, true] {
                let es = events(&fixture(source), tools);
                let a = protocol::builtin_adapter(source).unwrap();
                let b = protocol::builtin_adapter(target).unwrap();
                let mut decoder = a.stream_decoder(MAX);
                let mut encoder = b.stream_encoder_at("fixture-model", true, MAX, 123);
                let mut fused = Vec::new();
                for e in es.clone() {
                    decoder
                        .transcode_into(e, encoder.as_mut(), &mut fused)
                        .unwrap();
                }
                for d in decoder.finish().unwrap() {
                    fused.extend(encoder.encode(d).unwrap());
                }
                let mut encoder = b.stream_encoder_at("fixture-model", true, MAX, 123);
                let mut owned = Vec::new();
                for d in decode(source, es).unwrap() {
                    owned.extend(encoder.encode(d).unwrap());
                }
                let expected = snapshot(decode(target, owned).unwrap());
                let actual = snapshot(decode(target, fused.clone()).unwrap());
                assert_projected_snapshot(&actual, tools, target == "openai-responses");
                assert_eq!(actual, expected, "{source}->{target}");
                if target == "openai" {
                    assert_eq!(fused.last().unwrap().data, "[DONE]");
                }
                if target == "gemini" {
                    assert!(fused.iter().all(|e| e.data != "[DONE]"));
                }
                for e in fused
                    .iter()
                    .filter(|e| !e.data.is_empty() && e.data != "[DONE]")
                {
                    let v: Value = serde_json::from_slice(&e.data).unwrap();
                    if target == "openai" {
                        assert_eq!(v["created"], 123);
                    }
                    if target == "openai-responses" {
                        assert!(v["sequence_number"].is_u64());
                        assert_eq!(e.event.as_deref(), v["type"].as_str());
                    }
                    if target == "gemini-interactions" {
                        assert_eq!(e.event.as_deref(), v["event_type"].as_str());
                    }
                }
            }
        }
    }
}
#[test]
fn client_session_json_and_one_byte_sse_cross_every_compiled_pair() {
    for client in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        for upstream in NAMES
            .into_iter()
            .filter(|n| protocol::builtin_adapter(n).is_ok())
        {
            for streaming in [false, true] {
                let mut config = session_config(client, upstream);
                if !streaming {
                    config.client_path = config
                        .client_path
                        .replace(":streamGenerateContent", ":generateContent");
                }
                let mut session = sdk::Session::new(config).unwrap();
                let mut req = request(client, false);
                req["stream"] = json!(streaming);
                let plan = session
                    .prepare_request(&serde_json::to_vec(&req).unwrap())
                    .unwrap();
                assert!(!plan.headers.contains_key("authorization"));
                assert!(!plan.headers.contains_key("cookie"));
                session
                    .start_response(
                        200,
                        if streaming {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                    )
                    .unwrap();
                let f = fixture(upstream);
                let bytes = if streaming {
                    wire(&events(&f, true))
                } else {
                    serde_json::to_vec(&f["tool_response"]).unwrap()
                };
                let mut out = Vec::new();
                for byte in bytes.chunks(1) {
                    out.extend(session.push_response(byte).unwrap());
                }
                out.extend(session.finish().unwrap());
                assert_eq!(
                    session.state(),
                    sdk::SessionState::Completed,
                    "{client}->{upstream}"
                );
                assert_eq!(session.billing().usage.input_tokens.as_deref(), Some("11"));
                assert_eq!(session.billing().usage.output_tokens.as_deref(), Some("7"));
                if streaming {
                    assert_projected_snapshot(
                        &snapshot(decode(client, parse_chunks([out.as_slice()]).unwrap()).unwrap()),
                        true,
                        client == "openai-responses" && client != upstream,
                    );
                } else {
                    let c = protocol::builtin_adapter(client)
                        .unwrap()
                        .decode_response(serde_json::from_slice(&out).unwrap())
                        .unwrap();
                    assert_eq!(c.content.len(), 3);
                    assert_eq!(c.reason, StopReason::ToolCalls);
                }
            }
        }
    }
}
#[test]
fn explicit_tool_choices_and_non_equivalent_stops() {
    let Some(source) = NAMES
        .into_iter()
        .find(|n| protocol::builtin_adapter(n).is_ok())
    else {
        return;
    };
    for choice in [
        json!("auto"),
        json!("none"),
        json!("required"),
        json!({"type":"function","function":{"name":"weather"}}),
    ] {
        let mut r = decode_request(source, &request(source, false)).unwrap();
        r.tool_choice = Some(choice.clone());
        for target in NAMES
            .into_iter()
            .filter(|n| protocol::builtin_adapter(n).is_ok())
        {
            let v = protocol::builtin_adapter(target)
                .unwrap()
                .encode_request(&r)
                .unwrap();
            assert_eq!(
                decode_request(target, &v).unwrap().tool_choice,
                Some(choice.clone()),
                "{target}"
            );
        }
    }
    let mut r = decode_request(source, &request(source, false)).unwrap();
    r.stop = vec!["END".into(), "停止".into()];
    for target in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let result = protocol::builtin_adapter(target)
            .unwrap()
            .encode_request(&r);
        if target == "openai-responses" {
            assert!(result.is_err());
        } else {
            assert_eq!(
                decode_request(target, &result.unwrap()).unwrap().stop,
                r.stop
            );
        }
    }
}
#[test]
fn all_protocol_error_events_fail_instead_of_succeeding() {
    for name in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let mut d = protocol::builtin_adapter(name).unwrap().stream_decoder(MAX);
        let es = events(&fixture(name), true);
        d.decode(es[0].clone()).unwrap();
        let e = match name {
            "gemini-interactions" => Event::json(
                Some("error"),
                &json!({"event_type":"error","error":{"message":"private"}}),
            )
            .unwrap(),
            "openai-responses" => Event::json(
                Some("error"),
                &json!({"type":"error","sequence_number":100,"message":"private"}),
            )
            .unwrap(),
            _ => Event::json(None, &json!({"type":"error","error":{"message":"private"}})).unwrap(),
        };
        assert!(d.decode(e).is_err(), "{name}");
        assert!(!d.is_complete());
        assert!(d.finish().is_err());
    }
}
#[test]
fn invalid_tool_argument_objects_are_rejected_by_json_decoders() {
    for name in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let pointer = match name {
            "openai" => "/choices/0/message/tool_calls/0/function/arguments",
            "openai-responses" => "/output/1/arguments",
            "anthropic" => "/content/1/input",
            "gemini" => "/candidates/0/content/parts/1/functionCall/args",
            _ => "/steps/1/arguments",
        };
        for bad in [Value::Null, json!([]), json!(7), json!("not an object")] {
            let mut v = fixture(name)["tool_response"].clone();
            *v.pointer_mut(pointer).unwrap() = if matches!(name, "openai" | "openai-responses") {
                json!(bad.to_string())
            } else {
                bad
            };
            let a = protocol::builtin_adapter(name).unwrap();
            let mut bytes = serde_json::to_vec(&v).unwrap();
            assert!(
                a.decode_response(v).is_err(),
                "{name}: nonobject arguments accepted"
            );
            assert!(
                a.decode_response_buffer(&mut bytes).is_err(),
                "{name}: SIMD accepted nonobject arguments"
            );
        }
    }
}
#[cfg(feature = "protocol-gemini")]
#[test]
fn gemini_parts_are_a_union_not_silently_discarded_fields() {
    for part in [
        json!({"text":"visible","functionCall":{"id":"a","name":"f","args":{}}}),
        json!({"text":"visible","inlineData":{"mimeType":"image/png","data":"aGVsbG8="}}),
        json!({"functionCall":{"id":"a","name":"f","args":{}},"functionResponse":{"id":"a","name":"f","response":{}}}),
    ] {
        let mut v = fixture("gemini")["request"].clone();
        v["contents"][0]["parts"] = json!([part]);
        assert!(decode_request("gemini", &v).is_err());
    }
}

#[test]
fn provider_authentication_headers_are_exact_sensitive_and_injection_safe() {
    for name in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let a = protocol::builtin_adapter(name).unwrap();
        let headers = a.upstream_headers(Some("fixture-secret")).unwrap();
        let key = match name {
            "anthropic" => "x-api-key",
            "gemini" | "gemini-interactions" => "x-goog-api-key",
            _ => "authorization",
        };
        assert_eq!(
            headers[key],
            if key == "authorization" {
                "Bearer fixture-secret"
            } else {
                "fixture-secret"
            }
        );
        assert!(headers[key].is_sensitive());
        for other in ["authorization", "x-api-key", "x-goog-api-key"] {
            if other != key {
                assert!(!headers.contains_key(other));
            }
        }
        for bad in [
            "secret\r\nInjected: true",
            "secret\nInjected: true",
            "secret\0hidden",
        ] {
            assert!(a.upstream_headers(Some(bad)).is_err(), "{name}");
        }
        let no_key = a.upstream_headers(None).unwrap();
        assert!(!no_key.contains_key(key));
    }
}
#[test]
fn usage_snapshots_from_independent_fixtures_are_idempotent_and_absence_is_unknown() {
    for name in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let a = protocol::builtin_adapter(name).unwrap();
        let mut b = sdk::billing::BillingRecord::default();
        a.observe_usage(&mut b, b"{\"opaque\":true}").unwrap();
        assert_eq!(b.input_tokens, None);
        assert_eq!(b.output_tokens, None);
        let reply = serde_json::to_vec(&fixture(name)["tool_response"]).unwrap();
        a.observe_usage(&mut b, &reply).unwrap();
        let once = b.clone();
        a.observe_usage(&mut b, &reply).unwrap();
        assert_eq!(b, once);
        assert_eq!(b.input_tokens, Some(11));
        assert_eq!(b.output_tokens, Some(7));
        assert_eq!(b.total_tokens(), Some(18));
        let mut b = sdk::billing::BillingRecord::default();
        let mut decoder = a.stream_decoder(MAX);
        assert!(decoder.enable_usage_observation(), "{name}");
        let mut observed = sdk::billing::BillingRecord::default();
        for e in events(&fixture(name), true) {
            let complete = a.observe_stream_usage(&mut b, &e).unwrap();
            decoder.decode(e).unwrap();
            if let Some((record, update)) = decoder.take_usage_observation() {
                assert_eq!(update.unwrap(), complete, "{name}");
                observed = record.clone();
            }
        }
        assert_eq!(observed, b, "{name}");
        assert_eq!(b.input_tokens, Some(11));
        assert_eq!(b.output_tokens, Some(7));
    }
}
#[test]
fn finish_reasons_have_exact_wire_mappings_or_explicit_rejection() {
    for name in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let a = protocol::builtin_adapter(name).unwrap();
        let mut c = a
            .decode_response(fixture(name)["response"].clone())
            .unwrap();
        for reason in [
            StopReason::Stop,
            StopReason::Length,
            StopReason::ContentFilter,
        ] {
            c.reason = reason;
            let allowed = name != "gemini-interactions" || reason == StopReason::Stop;
            let result = a.encode_response(&c);
            if !allowed {
                assert!(result.is_err(), "{name} {reason:?}");
                continue;
            }
            let wire = result.unwrap();
            assert_eq!(a.decode_response(wire.clone()).unwrap().reason, reason);
            let expected = match (name, reason) {
                ("openai", StopReason::Stop) => "stop",
                ("openai", StopReason::Length) => "length",
                ("openai", _) => "content_filter",
                ("anthropic", StopReason::Stop) => "end_turn",
                ("anthropic", StopReason::ContentFilter) => "refusal",
                ("anthropic", _) => "max_tokens",
                ("gemini", StopReason::Stop) => "STOP",
                ("gemini", StopReason::Length) => "MAX_TOKENS",
                ("gemini", _) => "SAFETY",
                ("openai-responses", StopReason::Stop) => "completed",
                ("openai-responses", _) => "incomplete",
                _ => "completed",
            };
            let pointer = match name {
                "openai" => "/choices/0/finish_reason",
                "anthropic" => "/stop_reason",
                "gemini" => "/candidates/0/finishReason",
                _ => "/status",
            };
            assert_eq!(wire.pointer(pointer).unwrap(), expected);
            let mut encoder = a.stream_encoder("fixture-model", true, MAX);
            let mut out = Vec::new();
            for d in [
                sdk::protocol::Delta::Start {
                    id: c.id.clone(),
                    model: c.model.clone(),
                    usage: c.usage,
                },
                sdk::protocol::Delta::Text("x".into()),
                sdk::protocol::Delta::Finish(reason),
                sdk::protocol::Delta::End,
            ] {
                out.extend(encoder.encode(d).unwrap());
            }
            assert_eq!(snapshot(decode(name, out).unwrap()).reason, Some(reason));
        }
    }
}
#[test]
fn repeated_terminal_and_post_terminal_content_are_rejected() {
    for name in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let a = protocol::builtin_adapter(name).unwrap();
        let es = events(&fixture(name), true);
        for extra in [es.last().unwrap().clone(), es[0].clone()] {
            let mut d = a.stream_decoder(MAX);
            for e in es.clone() {
                d.decode(e).unwrap();
            }
            d.finish().unwrap();
            assert!(d.decode(extra).is_err(), "{name}: data after terminal");
        }
    }
}
#[test]
fn refusals_only_cross_protocols_with_equivalent_refusal_content() {
    let Some(source) = NAMES
        .into_iter()
        .find(|n| protocol::builtin_adapter(n).is_ok())
    else {
        return;
    };
    let a = protocol::builtin_adapter(source).unwrap();
    let mut c = a
        .decode_response(fixture(source)["response"].clone())
        .unwrap();
    c.content = vec![Content::Refusal("不能执行该请求".into())];
    for name in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        let a = protocol::builtin_adapter(name).unwrap();
        let result = a.encode_response(&c);
        if matches!(name, "openai" | "openai-responses" | "anthropic") {
            assert_eq!(
                a.decode_response(result.unwrap()).unwrap().content,
                c.content
            );
        } else {
            assert!(result.is_err(), "{name}: refusal became text");
        }
    }
}
#[test]
fn malformed_json_stream_events_are_rejected_for_every_protocol() {
    for name in NAMES
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
    {
        for bytes in [b"{".as_slice(), b"null", b"[]", b"{\"bad\":\"\xff\"}"] {
            assert!(
                protocol::builtin_adapter(name)
                    .unwrap()
                    .stream_decoder(MAX)
                    .decode(Event::data(bytes.to_vec()))
                    .is_err(),
                "{name}: {bytes:?}"
            );
        }
    }
}
#[cfg(feature = "protocol-gemini")]
#[test]
fn gemini_omitted_optional_no_argument_object_is_normalized_to_empty_object() {
    let a = protocol::builtin_adapter("gemini").unwrap();
    let part = json!({"functionCall":{"id":"call_empty","name":"clock"}});
    let mut request = fixture("gemini")["request"].clone();
    request["contents"] = json!([{"role":"model","parts":[part]}]);
    let canonical = decode_request("gemini", &request).unwrap();
    assert!(
        matches!(&canonical.messages[1].content[0],Content::ToolCall{arguments,..} if arguments==&json!({}))
    );
    let mut response = fixture("gemini")["response"].clone();
    response["candidates"][0]["content"]["parts"] = json!([part]);
    let c = a.decode_response(response.clone()).unwrap();
    assert!(matches!(&c.content[0],Content::ToolCall{arguments,..} if arguments==&json!({})));
    let ds = decode("gemini", vec![Event::json(None, &response).unwrap()]).unwrap();
    assert_eq!(snapshot(ds).calls["call_empty"].1, json!({}));
}
#[cfg(feature = "protocol-openai")]
#[test]
fn responses_empty_logprobs_follow_official_examples_but_nonempty_are_not_dropped() {
    let a = protocol::builtin_adapter("openai-responses").unwrap();
    for value in [json!([]), Value::Null] {
        let mut v = fixture("openai-responses")["response"].clone();
        v["output"][0]["content"][0]["logprobs"] = value;
        assert!(
            a.decode_response(v).is_ok(),
            "official empty logprobs must not reject text"
        );
    }
    for kind in ["response.output_text.delta", "response.output_text.done"] {
        let mut es = events(&fixture("openai-responses"), false);
        let e = es
            .iter_mut()
            .find(|e| e.event.as_deref() == Some(kind))
            .unwrap();
        let mut v: Value = serde_json::from_slice(&e.data).unwrap();
        v["logprobs"] = json!([{"token":"你","logprob":-0.1,"top_logprobs":[]}]);
        *e = Event::json(Some(kind), &v).unwrap();
        assert!(
            decode("openai-responses", es).is_err(),
            "{kind}: log probabilities were silently dropped"
        );
    }
}
