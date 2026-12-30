#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]

use restai_kernel::protocol::{operations::*, *};
use restai_kernel::sse::Event;
use serde_json::{Value, json};
fn spec(name: &str) -> Spec {
    specs().into_iter().find(|s| s.name == name).unwrap()
}
fn completion() -> Completion {
    Completion {
        openai_metadata: None,
        id: "msg_1".into(),
        model: "model".into(),
        content: vec![Content::Text("hi".into())],
        reason: StopReason::Stop,
        usage: Usage {
            input: 10,
            output: 5,
            cached_input: Some(3),
            reasoning_output: Some(2),
            ..Default::default()
        },
    }
}
#[test]
fn response_context_matches_request_in_every_envelope() {
    let adapter = builtin_adapter("openai-responses").unwrap();
    let request=adapter.decode_request(json!({"model":"m","input":"hi","stream":true,"stream_options":{"include_obfuscation":false},
        "metadata":{"job":"123"},"safety_identifier":"participant","parallel_tool_calls":false,"tool_choice":"none",
        "tools":[{"type":"function","name":"weather","parameters":{"type":"object","properties":{}},"strict":false}]})).unwrap();
    let chat = builtin_adapter("openai")
        .unwrap()
        .encode_request(&request)
        .unwrap();
    assert_eq!(chat["safety_identifier"], "participant");
    assert_eq!(chat["stream_options"]["include_obfuscation"], false);
    assert_eq!(chat["metadata"]["job"], "123");
    let context = ResponseContext::new(adapter.name(), &request);
    let check = |v: &Value| {
        assert_eq!(v["parallel_tool_calls"], false);
        assert_eq!(v["tools"][0]["name"], "weather");
        assert_eq!(v["tool_choice"], "none");
        assert_eq!(v["metadata"]["job"], "123");
    };
    let mut response = adapter.encode_response(&completion()).unwrap();
    context.apply(&mut response);
    check(&response);
    let mut stream = adapter.stream_encoder_at("model", true, 1 << 20, 100);
    stream.set_response_context(context);
    let mut checked = 0;
    for d in [
        Delta::Start {
            id: "r".into(),
            model: "model".into(),
            usage: Usage::default(),
        },
        Delta::Text("hi".into()),
        Delta::Finish(StopReason::Stop),
        Delta::End,
    ] {
        for event in stream.encode(d).unwrap() {
            let v: Value = serde_json::from_slice(&event.data).unwrap();
            if let Some(resource) = v.get("response") {
                check(resource);
                checked += 1;
            }
            if matches!(
                v["type"].as_str(),
                Some("response.output_text.delta" | "response.output_text.done")
            ) {
                assert_eq!(v["logprobs"], json!([]));
                checked += 1;
            }
            if v["type"] == "response.completed" {
                assert!(v["response"]["usage"]["input_tokens_details"]["cached_tokens"].is_u64());
                assert!(
                    v["response"]["usage"]["output_tokens_details"]["reasoning_tokens"].is_u64()
                );
            }
        }
    }
    assert_eq!(checked, 5);
}
#[test]
fn chat_preserves_metadata_and_refuses_to_expand_the_limit() {
    let a = builtin_adapter("openai").unwrap();
    let b = builtin_adapter("openai-responses").unwrap();
    let mut r=a.decode_request(json!({"model":"m","messages":[{"role":"user","content":"x"}],"metadata":{"job":"a"},"max_tokens":1})).unwrap();
    assert!(b.encode_request(&r).is_err());
    r.max_tokens = Some(16);
    let v = b.encode_request(&r).unwrap();
    assert_eq!(v["max_output_tokens"], 16);
    assert_eq!(v["metadata"]["job"], "a");
    for reason in ["max_messages", "steered", "reasoning_deadline_exceeded"] {
        let mut wire = b.encode_response(&completion()).unwrap();
        wire["status"] = json!("incomplete");
        wire["incomplete_details"] = json!({"reason":reason});
        let roundtrip = b
            .encode_response(&b.decode_response(wire).unwrap())
            .unwrap();
        assert_eq!(roundtrip["incomplete_details"]["reason"], reason);
    }
}
#[test]
fn interactions_timestamps_usage_and_resume() {
    let a = builtin_adapter("gemini-interactions").unwrap();
    let v = a.encode_response_at(&completion(), 1_700_000_000).unwrap();
    assert_eq!(v["created"], "2023-11-14T22:13:20Z");
    assert_eq!(v["updated"], v["created"]);
    assert_eq!(v["usage"]["total_tokens"], 15);
    assert_eq!(v["usage"]["total_output_tokens"], 3);
    assert_eq!(v["usage"]["total_thought_tokens"], 2);
    assert_eq!(a.decode_response(v).unwrap().usage, completion().usage);
    let get = spec("gemini-interaction-get");
    let url = url::Url::parse("https://host.invalid/v1beta/interactions/abc").unwrap();
    let good = bind_query(
        url.clone(),
        get.operation,
        "stream=true&last_event_id=a%2Bb",
    )
    .unwrap();
    assert_eq!(good.query_pairs().last().unwrap().1, "a+b");
    for q in [
        "stream=1",
        "stream=true&stream=false",
        "last_event_id=a&stream=false",
        "stream=true&last_event_id=",
        "key=secret",
    ] {
        assert!(bind_query(url.clone(), get.operation, q).is_err());
    }
    let event = Event::json(
        Some("interaction.completed"),
        &json!({"event_type":"interaction.completed",
        "interaction":{"id":"i","status":"requires_continuation","continuation_token":"abc"}}),
    )
    .unwrap();
    assert!(interactions::stream_terminal(&event).unwrap());
    assert_eq!(spec("openai-response-compact").method(), "POST");
}
#[test]
fn gemini_blocked_prompt_is_a_safety_terminal_in_json_and_sse() {
    let a = builtin_adapter("gemini").unwrap();
    for blocked in [
        json!({"promptFeedback":{"blockReason":"SAFETY"}}),
        json!({"candidates":[],"promptFeedback":{"blockReason":"BLOCKLIST"}}),
    ] {
        assert_eq!(
            a.decode_response(blocked.clone()).unwrap().reason,
            StopReason::ContentFilter
        );
        let mut stream = a.stream_decoder(1 << 20);
        let deltas = stream.decode(Event::json(None, &blocked).unwrap()).unwrap();
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, Delta::Finish(StopReason::ContentFilter)))
        );
        stream.finish().unwrap();
    }
    let r=a.decode_request(json!({"contents":[{"role":"user","parts":[{"text":"x"}]}],"generationConfig":{"thinkingConfig":{"thinkingLevel":"XHIGH"}}})).unwrap();
    assert_eq!(
        a.encode_request(&r).unwrap()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "XHIGH"
    );
    assert_eq!(
        a.error_body(http::StatusCode::TOO_MANY_REQUESTS, "wait")["error"]["status"],
        "RESOURCE_EXHAUSTED"
    );
}
#[test]
fn claude_versions_citations_and_terminal_states() {
    let a = builtin_adapter("anthropic").unwrap();
    let mut c = completion();
    let citation = json!({"type":"page_location","document_index":0,"start_page_number":1,"end_page_number":2,"cited_text":"hi","document_title":"paper"});
    c.reason = StopReason::PauseTurn;
    c.content.push(Content::Annotations(vec![citation.clone()]));
    let mut wire = a.encode_response(&c).unwrap();
    assert_eq!(wire["stop_reason"], "pause_turn");
    assert_eq!(wire["content"][0]["citations"][0], citation);
    let decoded = a.decode_response(wire.clone()).unwrap();
    assert_eq!(decoded.reason, StopReason::PauseTurn);
    assert_eq!(decoded.content, c.content);
    wire["stop_reason"] = json!("schema_enforcement_failed");
    assert!(a.decode_response(wire).is_err());
    assert_eq!(
        a.error_body(http::StatusCode::TOO_MANY_REQUESTS, "wait")["error"]["type"],
        "rate_limit_error"
    );
    let old = json!({"model":"claude-legacy","temperature":0.4});
    let check = |v: &Value, version: &str| {
        anthropic::validate_outbound(restai_kernel::json::Ref::Compat(v), version)
    };
    assert!(check(&old, "2023-06-01").is_ok());
    assert!(check(&old, "2026-10-21").is_err());
    let nested = json!({"messages":[{"role":"user","content":[{"type":"search_result","content":[{"type":"text","text":"source","citations":[{}]}]}]}]});
    assert!(check(&nested, "2026-10-21").is_err());
    assert!(check(&nested, "2023-06-01").is_ok());
    for field in [
        json!({"temperature":1}),
        json!({"thinking":{"type":"disabled"}}),
        json!({"tool_choice":{"type":"any"}}),
        json!({"messages":[{"role":"assistant","content":"prefill"}]}),
    ] {
        let mut body = field;
        body["model"] = json!("claude-sonnet-5-6");
        assert!(check(&body, "2023-06-01").is_err());
    }
}
#[test]
fn gpt_image_default_base64_both_directions() {
    let oa = spec("openai-images");
    let g = spec("gemini-images");
    let input = json!({"model":"gpt-image-2.6-flare","prompt":"draw"});
    let upstream = convert_json_request(oa, g, &input, "image").unwrap();
    let reverse = convert_json_request(g, oa, &upstream, "gpt-image-2.6-flare").unwrap();
    assert!(reverse.get("response_format").is_none());
    let data = json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"YWJj"}}]}}]});
    assert_eq!(
        convert_json_response(g, oa, &data, &input, "m").unwrap()["data"][0]["b64_json"],
        "YWJj"
    );
}
#[test]
fn dashscope_text_batch_indices_and_unambiguous_usage() {
    let oa = spec("openai-embeddings");
    let ds = spec("dashscope-embeddings");
    let input = json!({"input":["one","two"]});
    let model = "text-embedding-v4";
    assert_eq!(
        convert_json_request(oa, ds, &input, model).unwrap()["input"]["texts"],
        input["input"]
    );
    let mut value = json!({"output":{"embeddings":[{"embedding":[0.1],"index":1},{"embedding":[0.8],"index":0}]},"usage":{"total_tokens":7}});
    let converted = convert_json_response(ds, oa, &value, &input, model).unwrap();
    assert_eq!(converted["data"][0]["embedding"][0], 0.8);
    assert_eq!(converted["usage"]["prompt_tokens"], 7);
    value["usage"] =
        json!({"input_tokens":7,"input_tokens_details":{"image_tokens":0,"text_tokens":7}});
    assert_eq!(
        convert_json_response(ds, oa, &value, &input, model).unwrap()["usage"]["prompt_tokens"],
        7
    );
    value["output"]["embeddings"][0]["index"] = json!(0);
    assert!(convert_json_response(ds, oa, &value, &input, model).is_err());
    let rerank = convert_json_response(
        spec("dashscope-rerank"),
        spec("cohere-rerank"),
        &json!({"output":{"results":[]},"usage":{"total_tokens":7}}),
        &json!({"documents":["a"]}),
        "m",
    )
    .unwrap();
    assert_eq!(rerank["restai"]["provider_usage"]["total_tokens"], 7);
    assert_eq!(rerank["meta"]["billed_units"]["input_tokens"], 7);
    assert!(rerank["meta"]["billed_units"].get("search_units").is_none());
}

#[test]
fn generated_openai_deltas_honor_stream_obfuscation() {
    for client in ["openai", "openai-responses"] {
        let adapter = builtin_adapter(client).unwrap();
        for option in [Some(false), Some(true), None] {
            let mut body = if client == "openai" {
                json!({"messages":[{"role":"user","content":"hi"}]})
            } else {
                json!({"input":"hi","store":false})
            };
            body["model"] = json!("m");
            body["stream"] = json!(true);
            if let Some(flag) = option {
                body["stream_options"] = json!({"include_obfuscation":flag});
            }
            let request = adapter.decode_request(body).unwrap();
            let mut encoder = adapter.stream_encoder("m", true, 1 << 20);
            encoder.set_response_context(ResponseContext::new(client, &request));
            encoder
                .encode(Delta::Start {
                    id: "id".into(),
                    model: "m".into(),
                    usage: Usage::default(),
                })
                .unwrap();
            let events = encoder.encode(Delta::Text("hello".into())).unwrap();
            let delta = &events.last().unwrap().data;
            let value: Value = serde_json::from_slice(delta).unwrap();
            assert_eq!(value["obfuscation"].is_string(), option.unwrap_or(true));
            if option != Some(false) {
                assert_eq!(delta.len() % 32, 0);
            }
        }
    }
}

#[test]
fn claude_stream_rejects_discarded_tool_calls_and_resumption_before_finish() {
    let adapter = builtin_adapter("anthropic").unwrap();
    for end in [
        json!({"type":"message_delta","delta":{"stop_reason":"schema_enforcement_failed"}}),
        json!({"type":"message_delta","delta":{"stop_reason":"max_tokens","stop_details":{"resumption":{"type":"available","token":"opaque"}}}}),
    ] {
        let mut decoder = adapter.stream_decoder(1 << 20);
        for v in [
            json!({"type":"message_start","message":{"id":"m","model":"claude","usage":{"input_tokens":1,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"lookup","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_stop","index":0}),
        ] {
            let decoded = decoder.decode(Event::json(None, &v).unwrap()).unwrap();
            assert!(
                !decoded
                    .iter()
                    .any(|d| matches!(d, Delta::Finish(_) | Delta::End))
            );
        }
        assert!(decoder.decode(Event::json(None, &end).unwrap()).is_err());
        assert!(decoder.finish().is_err());
    }
}

#[test]
fn legacy_media_is_scoped_to_compatible_providers() {
    for (name, official) in [
        ("openai-videos", "https://api.openai.com/v1/videos"),
        (
            "imagen-images",
            "https://generativelanguage.googleapis.com/v1beta/models/imagen:predict",
        ),
        (
            "veo-videos",
            "https://generativelanguage.googleapis.com/v1beta/models/veo:predictLongRunning",
        ),
    ] {
        let adapter = builtin_adapter(name).unwrap();
        assert!(
            adapter
                .upstream_urls(official.parse().unwrap(), Some("m"))
                .is_err()
        );
        assert!(
            adapter
                .upstream_urls(
                    "https://compatible.example/media".parse().unwrap(),
                    Some("m")
                )
                .is_ok()
        );
    }
}

#[test]
fn compact_and_interaction_tokens_have_distinct_model_and_resource_rules() {
    let compact = spec("openai-response-compact");
    let v = convert_json_request(
        compact,
        compact,
        &json!({"model":"alias","input":[]}),
        "actual",
    )
    .unwrap();
    assert_eq!(v, json!({"model":"actual","input":[]}));
    assert!(!compact.resource());
    let token = spec("gemini-interaction-auth-tokens");
    assert!(token.resource());
    assert!(!token.model_in_body());
    let input = json!({"continuation_token":"opaque","store":false});
    assert!(media::reject_shared_references(restai_kernel::json::Ref::Compat(&input)).is_err());
}

#[test]
fn rerank_separates_prompt_tokens_from_billed_tokens() {
    let request = json!({"documents":["doc"]});
    let mut result = json!({"request_id":"s","output":{"results":[{"index":0,"relevance_score":0.75}]},"usage":{"prompt_tokens":7,"total_tokens":9}});
    let convert = |v: &Value| {
        convert_json_response(
            spec("dashscope-rerank"),
            spec("cohere-rerank"),
            v,
            &request,
            "m",
        )
    };
    let v = convert(&result).unwrap();
    assert_eq!(v["id"], "s");
    assert_eq!(v["meta"]["billed_units"]["input_tokens"], 9);
    assert_eq!(v["meta"]["tokens"]["input_tokens"], 7);
    result["usage"]["prompt_tokens"] = json!(10);
    assert!(convert(&result).is_err());
}

#[test]
fn chat_text_and_tool_fragments_preserve_escaping_and_padding_boundaries() {
    let adapter = builtin_adapter("openai").unwrap();
    for pad in [true, false] {
        let request = adapter
            .decode_request(json!({
                "model":"m","stream":true,"stream_options":{"include_obfuscation":pad},
                "messages":[{"role":"user","content":"hi"}]
            }))
            .unwrap();
        let mut encoder = adapter.stream_encoder("m", true, 1 << 20);
        encoder.set_response_context(ResponseContext::new("openai", &request));
        encoder
            .encode(Delta::Start {
                id: "id".into(),
                model: "m".into(),
                usage: Usage::default(),
            })
            .unwrap();
        encoder
            .encode(Delta::ToolStart {
                index: 7,
                id: "call".into(),
                name: "f".into(),
                thought_signature: None,
            })
            .unwrap();
        for n in 0..64 {
            let text = format!("你好\n\"\\\0{}", "x".repeat(n));
            for (events, pointer) in [
                (
                    encoder.encode_text(&text).unwrap(),
                    "/choices/0/delta/content",
                ),
                (
                    encoder.encode_arguments(7, &text).unwrap(),
                    "/choices/0/delta/tool_calls/0/function/arguments",
                ),
            ] {
                let data = &events[0].data;
                let value: Value = serde_json::from_slice(data).unwrap();
                assert_eq!(value.pointer(pointer).unwrap(), &text);
                if pad {
                    let tag = value["obfuscation"].as_str().unwrap();
                    assert!((1..=32).contains(&tag.len()));
                    assert!(tag.bytes().all(|b| b.is_ascii_hexdigit()));
                    assert_eq!(data.len() % 32, 0);
                } else {
                    assert!(value.get("obfuscation").is_none());
                }
            }
        }
    }
}

#[test]
fn anthropic_delta_checks_trailing_fields_and_last_key() {
    let adapter = builtin_adapter("anthropic").unwrap();
    let mut decoder = adapter.stream_decoder(1 << 20);
    for v in [
        json!({"type":"message_start","message":{"id":"id","model":"m"}}),
        json!({"type":"content_block_start","index":7,"content_block":{"type":"text","text":""}}),
    ] {
        decoder.decode(Event::json(None, &v).unwrap()).unwrap();
    }
    let prefix =
        r#"{"delta":{"type":"text_delta","text":"ok"},"type":"content_block_delta","index":7,"#;
    for tail in [
        r#""error":null}"#,
        r#""replayed":true}"#,
        r#""incomplete":true}"#,
        r#""index":8}"#,
        r#""type":"error"}"#,
        r#""delta":{"type":"text_delta","text":"no","stop_details":{"resumption":{"token":"t"}}}}"#,
        &format!(r#""modelVersion":"{}"}}"#, "a".repeat(513)),
    ] {
        assert!(
            decoder
                .decode(Event::data(format!("{prefix}{tail}")))
                .is_err(),
            "{tail}"
        );
    }
    let event = Event::data(format!(r#"{prefix}"replayed":true,"replayed":false}}"#));
    assert!(matches!(&decoder.decode(event).unwrap()[..], [Delta::Text(t)] if t=="ok"));
}
