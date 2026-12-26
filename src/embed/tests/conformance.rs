#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
mod support;
use restai_embed::{kernel as sdk, protocol, *};
#[path = "../../kernel/tests/support/protocol_fixtures.rs"]
mod fixtures;
use bytes::{Buf, Bytes};
use fixtures::*;
use http::{Response, StatusCode};
use http_body::Frame;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::*;

fn path(name: &str, streaming: bool) -> String {
    let p = fixture(name)["path"].as_str().unwrap().to_owned();
    if streaming {
        p
    } else {
        p.replace(":streamGenerateContent", ":generateContent")
    }
}
fn endpoint(name: &str) -> &'static str {
    match name {
        "gemini" => "/v1beta/models/fixture-model:generateContent",
        "gemini-interactions" => "/v1beta/interactions",
        "openai-responses" => "/v1/responses",
        "openai" => "/v1/chat/completions",
        _ => "/v1/messages",
    }
}
async fn run_matrix(streaming: bool, tools: bool, offload: bool) {
    for upstream in NAMES {
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = seen.clone();
        let server=mock(move |req|{let captured=captured.clone();async move {
            assert!(req.headers().get("authorization").is_none(),"client credential leaked");assert!(req.headers().get("cookie").is_none());assert!(req.headers().get("x-client-private").is_none());
            if upstream=="anthropic"{assert_eq!(req.headers()["anthropic-version"],"2023-06-01");}
            if upstream=="gemini"{assert_eq!(req.uri().path(),if streaming{"/v1beta/models/fixture-model:streamGenerateContent"}else{endpoint(upstream)});if streaming{assert_eq!(req.uri().query(),Some("alt=sse"));}}
            else { assert_eq!(req.uri().path(),endpoint(upstream)); }
            let body=req.into_body().collect().await.unwrap().to_bytes();let v:Value=serde_json::from_slice(&body).unwrap();
            let a=protocol::builtin_adapter(upstream).unwrap();let mut bytes=body.to_vec();let (_,r)=a.decode_request_buffer(&mut bytes,&path(upstream,streaming)).unwrap();
            assert_eq!(r.max_tokens,Some(64));assert_eq!(r.model,"fixture-model");assert_eq!(r.stream,streaming);assert_eq!(r.tools[0].name,"weather");
            assert!(v.get("private_vendor_hint").is_none());
            captured.lock().unwrap().push(v);
            let f=fixture(upstream);
            if streaming {
                let data=wire(&events(&f,tools));
                Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream! {
                    // Fragment the actual HTTP body inside UTF-8, SSE fields and JSON escapes.
                    for chunk in data.chunks(3){ yield Frame::data(Bytes::copy_from_slice(chunk)); tokio::task::yield_now().await; }
                })).unwrap()
            } else {Response::builder().header("content-type","application/json").body(json_body(f[if tools{"tool_response"}else{"response"}].clone())).unwrap()}
        }}).await;
        for client in NAMES {
            let route = Route {
                path: path(client, streaming),
                client_protocol: client.into(),
                upstream_protocol: upstream.into(),
                upstream_url: format!("{}{}", server.url, endpoint(upstream)),
                upstream_model: (upstream != "gemini").then(|| "fixture-model".into()),
                api_key_env: None,
                byok: false,
                stream: None,
                filters: vec![],
                portal_models: false,
            };
            let config = GatewayConfig {
                routes: vec![route],
                json_offload_threshold_bytes: if offload { 1 } else { usize::MAX },
                ..Default::default()
            };
            let gateway = EmbeddedGateway::builder(config)
                .registry(plugin::Registry::builtins())
                .auth(AuthPolicy::HostManaged)
                .build()
                .await
                .unwrap();
            let mut v = fixture(client)["request"].clone();
            v["stream"] = json!(streaming);
            if client != upstream {
                v["private_vendor_hint"] = json!({"value":123});
                match client {
                    "openai" => {
                        v["n"] = json!(3);
                        v["messages"][0]["name"] = json!("participant");
                        v["logit_bias"] = json!({"11":-1});
                    }
                    "openai-responses" => {
                        v["reasoning"] = json!({"summary":"detailed","effort":"high"});
                        v["include"] = json!(["reasoning.encrypted_content"]);
                    }
                    "anthropic" => v["diagnostics"] = json!({"enabled":true}),
                    "gemini" => v["generationConfig"]["candidateCount"] = json!(3),
                    "gemini-interactions" => v["generation_config"]["private_hint"] = json!(42),
                    _ => unreachable!(),
                }
            }
            let mut req = request_at(&path(client, streaming), v);
            req.headers_mut()
                .insert("authorization", "Bearer CLIENT-SECRET".parse().unwrap());
            req.headers_mut()
                .insert("cookie", "private=yes".parse().unwrap());
            req.headers_mut()
                .insert("x-client-private", "do-not-forward".parse().unwrap());
            let response = tokio::time::timeout(Duration::from_secs(5), gateway.handle(req))
                .await
                .expect("gateway response deadline");
            assert_eq!(response.status(), StatusCode::OK, "{client}->{upstream}");
            let data = tokio::time::timeout(Duration::from_secs(5), response.into_body().collect())
                .await
                .expect("gateway body deadline")
                .unwrap()
                .to_bytes();
            if streaming {
                assert_projected_snapshot(
                    &snapshot(decode(client, parse_chunks([data.as_ref()]).unwrap()).unwrap()),
                    tools,
                    client == "openai-responses" && client != upstream,
                );
            } else {
                let c = protocol::builtin_adapter(client)
                    .unwrap()
                    .decode_response(serde_json::from_slice(&data).unwrap())
                    .unwrap();
                assert_eq!(
                    c.usage,
                    fixture_usage(client == "openai-responses" && client != upstream)
                );
                assert_eq!(
                    c.reason,
                    if tools {
                        protocol::StopReason::ToolCalls
                    } else {
                        protocol::StopReason::Stop
                    }
                );
                assert_eq!(c.content.len(), if tools { 3 } else { 1 });
                assert!(
                    matches!(&c.content[0],protocol::Content::Text(t) if t==fixture("openai")["expected"]["text"].as_str().unwrap())
                );
            }
            until(|| gateway.control().status().tasks.requests == 0).await;
            let status = gateway.control().status();
            assert_eq!(status.tasks.json_jobs, 0);
            assert_eq!(status.buffered_body_bytes, 0);
        }
        assert_eq!(
            seen.lock().unwrap().len(),
            5,
            "each conversion must dispatch once"
        );
    }
}
#[tokio::test]
async fn http_json_all_25_pairs_inline() {
    run_matrix(false, true, false).await;
}
#[tokio::test]
async fn http_json_all_25_pairs_offloaded() {
    run_matrix(false, true, true).await;
}
#[tokio::test]
async fn http_sse_text_all_25_pairs() {
    run_matrix(true, false, false).await;
}
#[tokio::test]
async fn http_sse_parallel_tools_all_25_pairs() {
    run_matrix(true, true, false).await;
}

#[tokio::test]
async fn unsupported_semantics_never_dispatch_upstream() {
    let count = Arc::new(AtomicUsize::new(0));
    let observed = count.clone();
    let server = mock(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        async { Response::new(json_body(json!({}))) }
    })
    .await;
    for (client, target, key, value) in [
        (
            "openai-responses",
            "openai",
            "previous_response_id",
            json!("private_id"),
        ),
        (
            "openai-responses",
            "anthropic",
            "conversation",
            json!("private_conversation"),
        ),
        (
            "anthropic",
            "gemini",
            "thinking",
            json!({"type":"enabled","budget_tokens":0}),
        ),
        ("anthropic", "openai", "safeguards", json!({"enabled":true})),
        (
            "gemini",
            "openai",
            "cached_content",
            json!("cachedContents/private"),
        ),
        (
            "openai",
            "openai-responses",
            "max_completion_tokens",
            json!(8),
        ),
        (
            "gemini-interactions",
            "openai",
            "previous_interaction_id",
            json!("private"),
        ),
        (
            "gemini-interactions",
            "anthropic",
            "background",
            json!(true),
        ),
        (
            "gemini",
            "openai",
            "safetySettings",
            json!([{"category":"HARM_CATEGORY_HATE_SPEECH","threshold":"BLOCK_NONE"}]),
        ),
    ] {
        let g = EmbeddedGateway::builder(GatewayConfig {
            routes: vec![Route {
                path: path(client, false),
                client_protocol: client.into(),
                upstream_protocol: target.into(),
                upstream_url: format!("{}{}", server.url, endpoint(target)),
                upstream_model: (target != "gemini").then(|| "fixture-model".into()),
                api_key_env: None,
                byok: false,
                stream: None,
                filters: vec![],
                portal_models: false,
            }],
            ..Default::default()
        })
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap();
        let mut v = fixture(client)["request"].clone();
        v["stream"] = json!(false);
        v[key] = value;
        let response = g.handle(request_at(&path(client, false), v)).await;
        assert!(
            response.status().is_client_error(),
            "{client}->{target} {key}: {}",
            response.status()
        );
        drop(response);
        assert_eq!(g.control().status().tasks.requests, 0);
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

async fn build_for(client: &str, upstream: &str, url: &str, streaming: bool) -> EmbeddedGateway {
    EmbeddedGateway::builder(GatewayConfig {
        routes: vec![Route {
            path: path(client, streaming),
            client_protocol: client.into(),
            upstream_protocol: upstream.into(),
            upstream_url: format!("{url}{}", endpoint(upstream)),
            upstream_model: (upstream != "gemini").then(|| "fixture-model".into()),
            api_key_env: None,
            byok: false,
            stream: None,
            filters: vec![],
            portal_models: false,
        }],
        ..Default::default()
    })
    .registry(plugin::Registry::builtins())
    .auth(AuthPolicy::HostManaged)
    .build()
    .await
    .unwrap()
}
#[tokio::test]
async fn cross_protocol_truncation_never_fabricates_a_success_terminal() {
    for upstream in NAMES {
        let server = mock(move |_| async move {
            let mut es = events(&fixture(upstream), false);
            es.pop();
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(full(wire(&es)))
                .unwrap()
        })
        .await;
        for client in NAMES.into_iter().filter(|n| *n != upstream) {
            let g = build_for(client, upstream, &server.url, true).await;
            let response = g
                .handle(request_at(
                    &path(client, true),
                    fixture(client)["request"].clone(),
                ))
                .await;
            assert_eq!(response.status(), 200);
            let data = response.into_body().collect().await.unwrap().to_bytes();
            let parsed = parse_chunks([data.as_ref()]).unwrap();
            assert!(
                parsed.iter().any(|e| e.event.as_deref()
                    == Some(if client == "openai-responses" {
                        "response.failed"
                    } else {
                        "error"
                    })),
                "{client}<-{upstream}: missing error"
            );
            assert!(
                decode(client, parsed).is_err(),
                "{client}<-{upstream}: accepted truncated stream"
            );
            assert!(!String::from_utf8_lossy(&data).contains("[DONE]"));
            until(|| g.control().status().tasks.requests == 0).await;
        }
    }
}
#[tokio::test]
async fn native_protocol_extensions_and_unknown_sse_are_byte_exact() {
    const OPAQUE: &str = " {\"unknown\":1.2300e+04,\"reasoning\":{\"opaque\":true}} ";
    const SSE: &str = ": provider comment\r\nid: native-1\r\nevent: vendor.future\r\ndata: {\"opaque\":true}\r\n\r\n";
    for name in NAMES {
        for streaming in [false, true] {
            let server = mock(move |req| async move {
                let data = req.into_body().collect().await.unwrap().to_bytes();
                let v: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(v["unknown_provider_option"], json!({"keep":true}));
                Response::builder()
                    .header(
                        "content-type",
                        if streaming {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                    )
                    .body(full(if streaming { SSE } else { OPAQUE }))
                    .unwrap()
            })
            .await;
            let g = build_for(name, name, &server.url, streaming).await;
            let mut v = fixture(name)["request"].clone();
            v["stream"] = json!(streaming);
            v["unknown_provider_option"] = json!({"keep":true});
            let response = g.handle(request_at(&path(name, streaming), v)).await;
            assert_eq!(response.status(), 200);
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                if streaming {
                    SSE.as_bytes()
                } else {
                    OPAQUE.as_bytes()
                }
            );
        }
    }
}
#[tokio::test]
async fn provider_http_failures_are_sanitized_and_never_retried() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = mock(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        async {
            Response::builder()
                .status(429)
                .header("content-type", "application/json")
                .body(full(
                    "{\"error\":{\"message\":\"quota exceeded; echoed key sk-private-upstream-credential\"}}",
                ))
                .unwrap()
        }
    })
    .await;
    for client in NAMES {
        let upstream = if client == "anthropic" {
            "openai"
        } else {
            "anthropic"
        };
        let g = build_for(client, upstream, &server.url, false).await;
        let mut v = fixture(client)["request"].clone();
        v["stream"] = json!(false);
        let response = g.handle(request_at(&path(client, false), v)).await;
        assert!(!response.status().is_success());
        let data = text(response).await;
        // Arbitrary provider text stays readable; echoed credential forms are
        // redacted per the documented masking policy.
        assert!(data.contains("quota exceeded"));
        assert!(!data.contains("sk-private-upstream-credential"));
        assert!(
            serde_json::from_str::<Value>(&data)
                .unwrap()
                .get("error")
                .is_some()
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);
}
#[tokio::test]
async fn converted_text_arrives_before_upstream_terminal_for_all_20_cross_pairs() {
    for upstream in NAMES {
        for client in NAMES.into_iter().filter(|n| *n != upstream) {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let wait = gate.clone();
            let server=mock(move |_|{let wait=wait.clone();async move{
            Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream! {
                let mut es=events(&fixture(upstream),false);let last=es.pop().unwrap();
                yield Frame::data(Bytes::from(wire(&es)));
                let _permit=wait.acquire().await.unwrap();yield Frame::data(Bytes::from(wire(&[last])));
            })).unwrap()
        }}).await;
            let g = build_for(client, upstream, &server.url, true).await;
            let response = g
                .handle(request_at(
                    &path(client, true),
                    fixture(client)["request"].clone(),
                ))
                .await;
            let mut body = response.into_body();
            let mut bytes = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), async {
                while !String::from_utf8_lossy(&bytes).contains("你好") {
                    let mut frame = body
                        .frame()
                        .await
                        .expect("stream ended before text")
                        .unwrap()
                        .into_data()
                        .ok()
                        .unwrap();
                    bytes.extend_from_slice(&frame.copy_to_bytes(frame.remaining()));
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{client}<-{upstream}: text was buffered until terminal"));
            gate.add_permits(1);
            bytes.extend(body.collect().await.unwrap().to_bytes());
            assert_projected_snapshot(
                &snapshot(decode(client, parse_chunks([bytes.as_slice()]).unwrap()).unwrap()),
                false,
                client == "openai-responses",
            );
        }
    }
}

#[tokio::test]
async fn native_messages_honors_version_and_beta_before_dispatch() {
    for version in ["2023-06-01", "2026-10-21"] {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let server = mock(move |req| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(req.headers()["anthropic-version"], version);
                assert_eq!(req.headers()["anthropic-beta"], "example-2026-10-21");
                Response::new(json_body(fixture("anthropic")["response"].clone()))
            }
        })
        .await;
        let g = build_for("anthropic", "anthropic", &server.url, false).await;
        let send = |body, ver: &str| {
            let mut req = request_at(&path("anthropic", false), body);
            req.headers_mut()
                .insert("anthropic-version", ver.parse().unwrap());
            req.headers_mut()
                .insert("anthropic-beta", "example-2026-10-21".parse().unwrap());
            req
        };
        let mut input = json!({"model":"fixture-model","messages":[{"role":"user","content":"hi"}],"max_tokens":64});
        let ok = g.handle(send(input.clone(), version)).await;
        assert_eq!(ok.status(), 200);
        ok.into_body().collect().await.unwrap();
        assert!(
            g.handle(send(input.clone(), "invalid"))
                .await
                .status()
                .is_client_error()
        );
        if version == "2026-10-21" {
            input["temperature"] = json!(0.3);
            assert!(
                g.handle(send(input, version))
                    .await
                    .status()
                    .is_client_error()
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn default_sonnet_routes_support_text_streaming_and_parallel_tools() {
    for streaming in [false, true] {
        for tools in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let server = mock(move |req| {
                let seen = seen.clone();
                async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(req.uri().path(), "/v1/messages");
                    assert_eq!(req.headers()["x-api-key"], "local-test-key");
                    let bytes = req.into_body().collect().await.unwrap().to_bytes();
                    let wire_request: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(wire_request["model"], "claude-sonnet-5-6");
                    assert!(wire_request.get("temperature").is_none());
                    assert_eq!(wire_request.get("tools").is_some(), tools);
                    let f = fixture("anthropic");
                    if streaming {
                        Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(full(wire(&events(&f, tools))))
                            .unwrap()
                    } else {
                        Response::new(json_body(
                            f[if tools { "tool_response" } else { "response" }].clone(),
                        ))
                    }
                }
            })
            .await;
            let config = include_str!("../../../restai.toml")
                .replace("https://api.anthropic.com", &server.url);
            // Pin the mock origin so this test can never contact a provider.
            assert!(config.contains(&format!("{}/v1/messages", server.url)));
            let gateway = EmbeddedGateway::builder(GatewayConfig::from_toml(&config).unwrap())
                .registry(plugin::Registry::builtins())
                .secrets(Arc::new(MapSecrets(std::collections::HashMap::from([(
                    "ANTHROPIC_API_KEY".into(),
                    "local-test-key".into(),
                )]))))
                .auth(AuthPolicy::HostManaged)
                .build()
                .await
                .unwrap();
            for (client, endpoint) in [
                ("openai", "/v1/chat/completions"),
                ("anthropic", "/v1/messages"),
            ] {
                let mut request = json!({"model":"anthropic/claude-sonnet-5-6","stream":streaming,
                    "max_tokens":64,"messages":[{"role":"user","content":"hi"}]});
                if tools {
                    request["tools"] = fixture(client)["request"]["tools"].clone();
                }
                let result = gateway.handle(request_at(endpoint, request.clone())).await;
                assert_eq!(
                    result.status(),
                    200,
                    "{client}, stream={streaming}, tools={tools}"
                );
                let bytes = result.into_body().collect().await.unwrap().to_bytes();
                if streaming {
                    let deltas = decode(client, parse_chunks([bytes.as_ref()]).unwrap()).unwrap();
                    assert!(matches!(deltas.last(), Some(protocol::Delta::End)));
                    assert_eq!(
                        deltas.iter().any(|d| matches!(
                            d,
                            protocol::Delta::Finish(protocol::StopReason::ToolCalls)
                        )),
                        tools
                    );
                } else {
                    let c = protocol::builtin_adapter(client)
                        .unwrap()
                        .decode_response(serde_json::from_slice(&bytes).unwrap())
                        .unwrap();
                    assert_eq!(c.reason == protocol::StopReason::ToolCalls, tools);
                }
                request["temperature"] = json!(0.4);
                let with_hint = gateway.handle(request_at(endpoint, request)).await;
                if client == "anthropic" {
                    assert!(with_hint.status().is_client_error());
                } else {
                    assert_eq!(with_hint.status(), StatusCode::OK);
                    with_hint.into_body().collect().await.unwrap();
                }
            }
            assert_eq!(calls.load(Ordering::SeqCst), 3);
        }
    }
}

#[tokio::test]
async fn conversion_delivers_controls_to_the_actual_upstream() {
    for (client, target, input, expected) in [
        (
            "openai-responses",
            "openai",
            json!({"model":"m","input":"test","store":true,"stream_options":{"include_obfuscation":true}}),
            json!({"store":false,"messages":[{"role":"user","content":"test"}]}),
        ),
        (
            "openai",
            "openai-responses",
            json!({"model":"m","messages":[{"role":"user","content":"test"}],"store":false,"logprobs":true,"top_logprobs":2,"prompt_cache_key":"prefix","prompt_cache_options":{"mode":"explicit","ttl":"30m"},"service_tier":"flex"}),
            json!({"include":["message.output_text.logprobs"],"store":false,"top_logprobs":2,"prompt_cache_key":"prefix","prompt_cache_options":{"mode":"explicit","ttl":"30m"},"service_tier":"flex"}),
        ),
        (
            "gemini",
            "gemini-interactions",
            json!({"contents":[{"role":"user","parts":[{"text":"test"}]}],"serviceTier":"standard","safetySettings":[{"category":"HARM_CATEGORY_HARASSMENT","threshold":"BLOCK_ONLY_HIGH"}],"generationConfig":{"seed":-1,"thinkingConfig":{"thinkingLevel":"HIGH","includeThoughts":true}}}),
            json!({"service_tier":"standard","safety_settings":[{"type":"harassment","threshold":"block_only_high"}],"generation_config":{"seed":-1,"thinking_level":"high","thinking_summaries":"auto"}}),
        ),
    ] {
        let server = mock(move |r| {
            let expected = expected.clone();
            async move {
                let body = r.into_body().collect().await.unwrap().to_bytes();
                let wire: Value = serde_json::from_slice(&body).unwrap();
                for (key, value) in expected.as_object().unwrap() {
                    assert_eq!(&wire[key], value, "{target} {key}");
                }
                Response::builder()
                    .header("content-type", "application/json")
                    .body(json_body(fixture(target)["response"].clone()))
                    .unwrap()
            }
        })
        .await;
        let gateway = build_for(client, target, &server.url, false).await;
        let response = gateway
            .handle(request_at(&path(client, false), input))
            .await;
        let status = response.status();
        assert_eq!(status, StatusCode::OK, "{client}: {}", text(response).await);
    }
}

#[tokio::test]
async fn gpt6_local_stop_cuts_text_without_sending_unsupported_stop() {
    for model in ["gpt-6-luna", "gpt-6.3-astra", "gpt-6-luna-2026-12-01"] {
        let server = mock(move |r| async move {
            let raw = r.into_body().collect().await.unwrap().to_bytes();
            let wire: Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(wire["model"], model);
            assert!(wire.get("stop").is_none());
            Response::new(json_body(json!({"id":"c","model":model,"choices":[{
                "index":0,"message":{"role":"assistant","content":"before<end>after"},"finish_reason":"stop"
            }]})))
        }).await;
        let mut cfg = config(&server.url);
        cfg.routes[0].client_protocol = "anthropic".into();
        cfg.routes[0].upstream_protocol = "openai".into();
        cfg.routes[0].upstream_model = Some(model.into());
        let g = EmbeddedGateway::builder(cfg)
            .registry(plugin::Registry::builtins())
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .unwrap();
        let req = json!({"model":"alias","messages":[{"role":"user","content":"hi"}],
            "stop_sequences":["<end>"],"max_tokens":32});
        let response = g.handle(request_at("/custom", req)).await;
        let status = response.status();
        let raw = text(response).await;
        assert_eq!(status, StatusCode::OK, "{model} {raw}");
        let reply: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(reply["content"][0]["text"], "before");
    }
}

#[tokio::test]
async fn gateway_local_stop_preserves_visible_logprobs_and_full_usage_in_json_and_sse() {
    use protocol::{Delta, StopReason, Usage};
    for stream in [false, true] {
        let server = mock(move |r| async move {
            let raw = r.into_body().collect().await.unwrap().to_bytes();
            let input: Value = serde_json::from_slice(&raw).unwrap();
            assert!(input.get("stop").is_none());
            assert_eq!(input["include"],json!(["message.output_text.logprobs"]));
            let token = |s:&str| json!({"token":s,"bytes":s.as_bytes(),"logprob":-1.0,"top_logprobs":[]});
            if stream {
                let responses = protocol::builtin_adapter("openai-responses").unwrap();
                let mut enc = responses.stream_encoder_at("m",true,1<<20,1);
                let mut events=Vec::new();
                for d in [
                    Delta::Start{id:"test".into(),model:"m".into(),usage:Usage::default()},
                    Delta::TextWithLogprobs{text:"好结".into(),logprobs:vec![token("好"),token("结")]},
                    Delta::TextWithLogprobs{text:"束private".into(),logprobs:vec![token("束"),token("private")]},
                    Delta::Usage(Usage::new(4,4)),
                    Delta::Finish(StopReason::Length),Delta::End,
                ] { events.extend(enc.encode(d).unwrap()); }
                Response::builder().header("content-type","text/event-stream").body(full(wire(&events))).unwrap()
            } else {
                Response::new(json_body(json!({"id":"r","object":"response","model":"m","status":"completed",
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"好结束private",
                    "logprobs":[token("好"),token("结束"),token("private")]}]}],"usage":{"input_tokens":4,"output_tokens":4,"total_tokens":8}})))
            }
        }).await;
        let g = build_for("openai", "openai-responses", &server.url, stream).await;
        let req = json!({"model":"alias","messages":[{"role":"user","content":"hi"}],"stream":stream,
            "stop":"结束","logprobs":true,"top_logprobs":2,"max_tokens":80});
        let mut req = req;
        if stream {
            req["stream_options"] = json!({"include_usage":true});
        }
        let response = g.handle(request_at(&path("openai", stream), req)).await;
        let status = response.status();
        let raw = text(response).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        assert!(
            !raw.contains("private") && !raw.contains('结') && !raw.contains('束'),
            "{raw}"
        );
        let items: Vec<Value> = if stream {
            parse_chunks([raw.as_bytes()])
                .unwrap()
                .into_iter()
                .filter(|e| e.data.as_ref() != b"[DONE]")
                .map(|e| serde_json::from_slice(&e.data).unwrap())
                .collect()
        } else {
            vec![serde_json::from_str(&raw).unwrap()]
        };
        let visible = items
            .iter()
            .find(|v| v["choices"][0]["logprobs"]["content"].is_array())
            .unwrap();
        assert_eq!(
            visible["choices"][0]["logprobs"]["content"][0]["token"],
            "好"
        );
        assert_eq!(
            visible["choices"][0]["logprobs"]["content"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            items.iter().any(|v| v["usage"]["completion_tokens"] == 4),
            "{raw}"
        );
        assert!(
            items
                .iter()
                .any(|v| v["choices"][0]["finish_reason"] == "stop"),
            "{raw}"
        );
    }
}
