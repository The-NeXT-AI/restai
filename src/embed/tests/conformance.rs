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
                assert_snapshot(
                    &snapshot(decode(client, parse_chunks([data.as_ref()]).unwrap()).unwrap()),
                    tools,
                );
            } else {
                let c = protocol::builtin_adapter(client)
                    .unwrap()
                    .decode_response(serde_json::from_slice(&data).unwrap())
                    .unwrap();
                assert_eq!(
                    c.usage,
                    sdk::protocol::Usage {
                        input: 11,
                        output: 7
                    }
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
            "reasoning",
            json!({"effort":"high","summary":"auto"}),
        ),
        (
            "anthropic",
            "gemini",
            "thinking",
            json!({"type":"enabled","budget_tokens":32}),
        ),
        ("gemini-interactions", "openai", "store", json!(true)),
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
                parsed.iter().any(|e| e.event.as_deref() == Some("error")),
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
            assert_snapshot(
                &snapshot(decode(client, parse_chunks([bytes.as_slice()]).unwrap()).unwrap()),
                false,
            );
        }
    }
}
