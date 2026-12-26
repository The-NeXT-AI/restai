#![cfg(feature = "protocol-gemini")]
mod support;
use bytes::Bytes;
use http::{Request, Response};
#[cfg(feature = "protocol-openai")]
use http_body::Frame;
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use serde_json::{Value, json};
#[cfg(feature = "protocol-openai")]
use std::time::Duration;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::*;
const NAME: &str = "gemini-interactions";
fn c(url: &str, source: &str, target: &str, stream: bool) -> GatewayConfig {
    let mut c = config(url);
    let r = &mut c.routes[0];
    r.client_protocol = source.into();
    r.upstream_protocol = target.into();
    r.path = if source == "gemini" {
        format!(
            "/v1beta/models/alias:{}",
            if stream {
                "streamGenerateContent"
            } else {
                "generateContent"
            }
        )
    } else {
        "/custom".into()
    };
    r.upstream_url = if target == "gemini" {
        format!("{url}/v1beta/models/fixed:generateContent")
    } else {
        format!("{url}/v1beta/interactions")
    };
    r.upstream_model = (target != "gemini").then(|| "fixed".into());
    c
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap()
}
fn completion() -> protocol::Completion {
    protocol::Completion {
        openai_metadata: None,
        id: "int_1".into(),
        model: "fixed".into(),
        content: vec![protocol::Content::Text("hello".into())],
        reason: protocol::StopReason::Stop,
        usage: protocol::Usage::new(3, 2),
    }
}
fn canonical(stream: bool) -> protocol::GenerateRequest {
    protocol::GenerateRequest {
        openai_options: None,
        generation_options: Default::default(),
        reasoning: None,
        model: "alias".into(),
        messages: vec![protocol::Message {
            role: "user".into(),
            content: vec![protocol::Content::Text("hi".into())],
        }],
        stream,
        max_tokens: Some(32),
        temperature: None,
        top_p: None,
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
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn reasoning_upstream_response_converts_to_interactions_instead_of_502() {
    for streaming in [false, true] {
        let server = mock(move |request| async move {
            assert_eq!(request.uri().path(), "/v1/chat/completions");
            let input: Value =
                serde_json::from_slice(&request.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(input["model"], "fixed");
            assert_eq!(input["stream"].as_bool().unwrap_or(false), streaming);
            let adapter = protocol::builtin_adapter("openai").unwrap();
            let mut answer = completion();
            answer.content.insert(
                0,
                protocol::Content::Reasoning {
                    text: "Let me think.".into(),
                    signature: None,
                },
            );
            if !streaming {
                return Response::new(json_body(adapter.encode_response(&answer).unwrap()));
            }
            let mut encoder = adapter.stream_encoder("fixed", true, 16384);
            let mut wire = String::new();
            for delta in [
                protocol::Delta::Start {
                    id: "int_1".into(),
                    model: "fixed".into(),
                    usage: protocol::Usage::default(),
                },
                protocol::Delta::Reasoning("Let me think.".into()),
                protocol::Delta::ReasoningEnd,
                protocol::Delta::Text("hello".into()),
                protocol::Delta::Usage(answer.usage),
                protocol::Delta::Finish(protocol::StopReason::Stop),
                protocol::Delta::End,
            ] {
                for event in encoder.encode(delta).unwrap() {
                    if let Some(name) = event.event {
                        wire.push_str(&format!("event: {name}\n"));
                    }
                    wire.push_str(&format!(
                        "data: {}\n\n",
                        String::from_utf8(event.data.to_vec()).unwrap()
                    ));
                }
            }
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(full(wire))
                .unwrap()
        })
        .await;
        let mut config = c(&server.url, NAME, "openai", streaming);
        config.routes[0].upstream_url = format!("{}/v1/chat/completions", server.url);
        let gateway = build(config).await;
        let response = gateway
            .handle(request_at(
                "/custom",
                json!({
                    "model":"alias", "input":"hi", "stream":streaming
                }),
            ))
            .await;
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        if !streaming {
            let value: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["steps"][0]["type"], "thought");
            assert_eq!(value["steps"][0]["summary"][0]["text"], "Let me think.");
            assert!(value["steps"][0].get("signature").is_none());
            assert_eq!(value["steps"][1]["content"][0]["text"], "hello");
            assert_eq!(value["usage"]["total_tokens"], 5);
        } else {
            let mut parser = restai_embed::sse::Decoder::new(16384);
            let mut decoder = protocol::builtin_adapter(NAME)
                .unwrap()
                .stream_decoder(16384);
            let mut thought = String::new();
            let mut text = String::new();
            for event in parser.push(&body).unwrap() {
                for delta in decoder.decode(event).unwrap() {
                    match delta {
                        protocol::Delta::Reasoning(fragment) => thought.push_str(&fragment),
                        protocol::Delta::Text(fragment) => text.push_str(&fragment),
                        _ => {}
                    }
                }
            }
            decoder.finish().unwrap();
            assert_eq!(thought, "Let me think.");
            assert_eq!(text, "hello");
            assert!(decoder.is_complete());
        }
    }
}

#[cfg(feature = "protocol-openai")]
fn events() -> Vec<Bytes> {
    let a = protocol::builtin_adapter(NAME).unwrap();
    let mut e = a.stream_encoder("fixed", true, 16384);
    let mut out = vec![];
    for d in [
        protocol::Delta::Start {
            id: "int_1".into(),
            model: "fixed".into(),
            usage: protocol::Usage::default(),
        },
        protocol::Delta::Text("hello".into()),
        protocol::Delta::Usage(protocol::Usage::new(3, 2)),
        protocol::Delta::Finish(protocol::StopReason::Stop),
        protocol::Delta::End,
    ] {
        for event in e.encode(d).unwrap() {
            out.push(Bytes::from(format!(
                "event: {}\ndata: {}\n\n",
                event.event.unwrap(),
                String::from_utf8(event.data.to_vec()).unwrap()
            )));
        }
    }
    out
}
#[tokio::test]
async fn real_http_json_and_sse_matrix_includes_interactions_on_both_sides() {
    let names: Vec<_> = ["openai", "openai-responses", "anthropic", "gemini", NAME]
        .into_iter()
        .filter(|n| protocol::builtin_adapter(n).is_ok())
        .collect();
    for source in &names {
        for target in &names {
            if *source != NAME && *target != NAME {
                continue;
            }
            for streaming in [false, true] {
                let target_name = target.to_string();
                let server = mock(move |r| {
                    let name = target_name.clone();
                    async move {
                        let a = protocol::builtin_adapter(&name).unwrap();
                        let mut input: Value = serde_json::from_slice(
                            &r.into_body().collect().await.unwrap().to_bytes(),
                        )
                        .unwrap();
                        if name == "gemini" {
                            input["model"] = json!("fixed");
                            input["stream"] = json!(streaming);
                        } else {
                            assert_eq!(input["model"], "fixed");
                        }
                        let input = a.decode_request(input).unwrap();
                        assert_eq!(input.max_tokens, Some(32));
                        assert_eq!(input.stream, streaming);
                        if !streaming {
                            return Response::new(json_body(
                                a.encode_response(&completion()).unwrap(),
                            ));
                        }
                        let mut e = a.stream_encoder("fixed", true, 16384);
                        let mut data = String::new();
                        for d in [
                            protocol::Delta::Start {
                                id: "int_1".into(),
                                model: "fixed".into(),
                                usage: protocol::Usage::default(),
                            },
                            protocol::Delta::Text("hello".into()),
                            protocol::Delta::Usage(protocol::Usage::new(3, 2)),
                            protocol::Delta::Finish(protocol::StopReason::Stop),
                            protocol::Delta::End,
                        ] {
                            for event in e.encode(d).unwrap() {
                                if let Some(name) = event.event {
                                    data.push_str(&format!("event: {name}\n"));
                                }
                                data.push_str(&format!(
                                    "data: {}\n\n",
                                    String::from_utf8(event.data.to_vec()).unwrap()
                                ));
                            }
                        }
                        Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(full(data))
                            .unwrap()
                    }
                })
                .await;
                let cfg = c(&server.url, source, target, streaming);
                let path = cfg.routes[0].path.clone();
                let g = build(cfg).await;
                let a = protocol::builtin_adapter(source).unwrap();
                let response = g
                    .handle(request_at(
                        &path,
                        a.encode_request(&canonical(streaming)).unwrap(),
                    ))
                    .await;
                assert_eq!(response.status(), 200, "{source}->{target}");
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                if streaming {
                    let mut sse = restai_embed::sse::Decoder::new(16384);
                    let mut d = a.stream_decoder(16384);
                    let mut text = String::new();
                    for e in sse.push(&bytes).unwrap() {
                        for d in d.decode(e).unwrap() {
                            if let protocol::Delta::Text(t) = d {
                                text.push_str(&t);
                            }
                        }
                    }
                    d.finish().unwrap();
                    assert_eq!(text, "hello", "{source}->{target}");
                } else {
                    let output = a
                        .decode_response(serde_json::from_slice(&bytes).unwrap())
                        .unwrap();
                    assert_eq!(output.content, completion().content);
                    let mut expected = completion().usage;
                    if *source == "openai-responses" || *target == "openai-responses" {
                        expected.cached_input = Some(0);
                        expected.reasoning_output = Some(0);
                    }
                    assert_eq!(output.usage, expected);
                }
            }
        }
    }
}
#[tokio::test]
async fn native_model_and_agent_requests_preserve_unknown_json_and_google_credentials() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = mock(move |r| {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            assert_eq!(r.uri().path(), "/v1beta/interactions");
            assert_eq!(r.headers()["x-goog-api-key"], "provider-key");
            assert!(r.headers().get("authorization").is_none());
            let input = r.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&input).unwrap();
            if v.get("agent").is_some() {
                assert!(v.get("model").is_none());
                assert_eq!(v["agent"], "research");
            }
            assert!(String::from_utf8_lossy(&input).contains("1.2300e+04"));
            Response::new(full(Bytes::from_static(
                br#" {"id":"i","status":"queued","opaque":true} "#,
            )))
        }
    })
    .await;
    let mut cfg = c(&server.url, NAME, NAME, false);
    cfg.routes[0].upstream_model = None;
    cfg.routes[0].api_key_env = Some("provider".into());
    let g = EmbeddedGateway::builder(cfg)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "provider".into(),
            "provider-key".into(),
        )]))))
        .build()
        .await
        .unwrap();
    for input in [br#" {"model":"test","input":"hi","unknown":1.2300e+04,"tools":[{"type":"google_search"}]} "#.as_slice(),br#" {"agent":"research","input":"hi","background":true,"unknown":1.2300e+04} "#.as_slice()] {
        let response=g.handle(Request::post("/custom").header("content-type","application/json").header("authorization","Bearer do-not-forward").body(Full::new(Bytes::copy_from_slice(input))).unwrap()).await;
        assert_eq!(response.status(),200);assert_eq!(response.into_body().collect().await.unwrap().to_bytes(),b" {\"id\":\"i\",\"status\":\"queued\",\"opaque\":true} "[..]);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        g.control()
            .capabilities()
            .unwrap()
            .compiled_protocols
            .contains(&NAME)
    );
}
#[tokio::test]
async fn native_sse_keeps_provider_events_byte_exact() {
    const SSE: &str = "event: step.delta\r\ndata: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"thought_signature\",\"signature\":\"opaque\"}}\r\n\r\n";
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full(SSE))
            .unwrap()
    })
    .await;
    let g = build(c(&server.url, NAME, NAME, true)).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"model":"alias","input":"hi","stream":true}),
        ))
        .await;
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        SSE.as_bytes()
    );
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn converted_sse_produces_content_before_upstream_terminal() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let wait = gate.clone();
    let server=mock(move |_|{let wait=wait.clone();async move{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{
        let data=events();for e in &data[..3]{yield Frame::data(e.clone());}let _p=wait.acquire().await.unwrap();for e in &data[3..]{yield Frame::data(e.clone());}
    })).unwrap()}}).await;
    let g = build(c(&server.url, "openai", NAME, true)).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"model":"alias","messages":[{"role":"user","content":"hi"}],"stream":true}),
        ))
        .await;
    let mut body = response.into_body();
    tokio::time::timeout(Duration::from_millis(500), async {
        let mut text = String::new();
        while !text.contains("hello") {
            let frame = body
                .frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .ok()
                .unwrap();
            let mut buf = vec![0; bytes::Buf::remaining(&frame)];
            let mut frame = frame;
            bytes::Buf::copy_to_slice(&mut frame, &mut buf);
            text.push_str(&String::from_utf8_lossy(&buf));
        }
    })
    .await
    .unwrap();
    gate.add_permits(1);
    body.collect().await.unwrap();
}
#[tokio::test]
async fn native_agent_aliases_and_cross_protocol_agents_fail_before_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = mock(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        async { Response::new(json_body(json!({}))) }
    })
    .await;
    let g = build(c(&server.url, NAME, NAME, false)).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"agent":"research","input":"hi"}),
        ))
        .await;
    assert_eq!(response.status(), 400);
    let response = g
        .handle(request_at(
            "/custom",
            json!({"agent":"research","model":"alias","input":"hi"}),
        ))
        .await;
    assert_eq!(response.status(), 400);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn resource_get_resume_delete_cancel_use_safe_ids_without_model_injection() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = mock(move |r| {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            assert!(r.uri().path().starts_with("/v1beta/interactions/int_1"));
            if r.uri().query().is_some() {
                assert_eq!(r.uri().query(), Some("stream=true&last_event_id=evt_1"));
                return Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(full("data: {}\n\n"))
                    .unwrap();
            }
            let bytes = r.into_body().collect().await.unwrap().to_bytes();
            assert!(bytes.is_empty() || bytes == b"{}"[..]);
            Response::new(json_body(json!({"id":"int_1","status":"completed"})))
        }
    })
    .await;
    let mut cfg = c(&server.url, NAME, NAME, false);
    cfg.routes.clear();
    for (name, path) in [
        ("gemini-interaction-get", "/interactions/{id}"),
        ("gemini-interaction-cancel", "/interactions/{id}/cancel"),
        (
            "gemini-interaction-auth-tokens",
            "/interactions/{id}/auth_tokens",
        ),
    ] {
        cfg.routes.push(Route {
            path: path.into(),
            client_protocol: name.into(),
            upstream_protocol: name.into(),
            upstream_url: format!("{}/v1beta{path}", server.url),
            upstream_model: Some("resource-owner".into()),
            api_key_env: None,
            byok: false,
            stream: None,
            filters: vec![],
            portal_models: false,
        });
    }
    let g = build(cfg).await;
    for (method, path) in [
        ("GET", "/interactions/int_1"),
        ("DELETE", "/interactions/int_1"),
        ("POST", "/interactions/int_1/cancel"),
        ("POST", "/interactions/int_1/auth_tokens"),
    ] {
        let response = g
            .handle(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Full::new(if method == "POST" {
                        Bytes::from_static(b"{}")
                    } else {
                        Bytes::new()
                    }))
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), 200);
        response.into_body().collect().await.unwrap();
    }
    let response = g
        .handle(
            Request::get("/interactions/int_1?stream=true&last_event_id=evt_1")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "data: {}\n\n"
    );
    let response = g
        .handle(
            Request::get("/interactions/bad%2Fid")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), 404);
    assert_eq!(calls.load(Ordering::SeqCst), 5);
}
fn tenant() -> access::AccessConfig {
    access::AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![access::TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 8,
            max_inflight: 1,
            tokens_per_minute: None,
        }],
        keys: vec![access::KeyConfig {
            id: 7,
            tenant_id: 1,
            secret_ref: "key".into(),
            rate: None,
            routes: vec!["/custom".into()],
            models: vec!["fixed".into()],
        }],
        token_models: vec![],
        accounting: None,
    }
}
fn secrets() -> Arc<MapSecrets> {
    Arc::new(MapSecrets(HashMap::from([
        ("pepper".into(), "p".repeat(32)),
        ("key".into(), "a".repeat(64)),
    ])))
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn shared_interactions_conversion_does_not_require_explicit_store_false() {
    // A catalog entry's first channel need not be the channel selected for a
    // model. Exercise both directions so the native guard cannot use that
    // placeholder's protocol to decide whether this is passthrough.
    for (routed, entry, target) in [
        (false, "openai", "openai"),
        (true, NAME, "openai"),
        (true, "openai", NAME),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let server = mock(move |r| {
            let call_index = count.fetch_add(1, Ordering::SeqCst);
            async move {
                let input: Value = serde_json::from_slice(
                    &r.into_body().collect().await.unwrap().to_bytes(),
                )
                .unwrap();
                assert_eq!(input["model"], "fixed");
                if target == "openai" {
                    assert_eq!(input["messages"][0]["content"], "hi");
                    if call_index == 0 {
                        assert!(input.get("store").is_none());
                    } else {
                        assert_eq!(input.get("store"), Some(&Value::Bool(false)));
                    }
                } else {
                    assert_eq!(input["store"], false);
                    assert_eq!(input["input"], "hi");
                }
                Response::new(json_body(
                    protocol::builtin_adapter(target)
                        .unwrap()
                        .encode_response(&completion())
                        .unwrap(),
                ))
            }
        })
        .await;
        let mut cfg = c(&server.url, NAME, entry, false);
        cfg.access = Some(Arc::new(tenant()));
        if routed {
            cfg.routing = serde_json::from_value(json!({
                "deployments": [{
                    "id": "selected",
                    "protocol": target,
                    "url": format!("{}/v1beta/interactions", server.url),
                    "model": "fixed",
                    "metering_model": "fixed"
                }],
                "models": [{
                    "path": "/custom",
                    "model": "alias",
                    "deployments": ["selected"],
                    "strategy": "weighted"
                }]
            }))
            .unwrap();
        }
        let g = EmbeddedGateway::builder(cfg)
            .registry(plugin::Registry::builtins())
            .secrets(secrets())
            .build()
            .await
            .unwrap();
        let call = |input: Value| {
            g.handle(
                Request::post("/custom")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer 7.{}", "a".repeat(64)))
                    .body(Full::new(Bytes::from(serde_json::to_vec(&input).unwrap())))
                    .unwrap(),
            )
        };
        let response = call(json!({"model":"alias","input":"hi"})).await;
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            status,
            if target == NAME { 400 } else { 200 },
            "entry {entry}, selected {target}: {}",
            String::from_utf8_lossy(&body)
        );
        let response = call(json!({"model":"alias","input":"hi","store":false})).await;
        assert_eq!(response.status(), 200, "selected {target}");
        response.into_body().collect().await.unwrap();
        let response = call(json!({"model":"alias","input":"hi","store":true})).await;
        assert_eq!(response.status(), if target == NAME { 400 } else { 200 });
        response.into_body().collect().await.unwrap();
        let before = calls.load(Ordering::SeqCst);
        for input in [
            json!({"model":"alias","input":"hi","store":"false"}),
            json!({"model":"alias","input":"hi","store":null}),
            json!({"model":"alias","input":"hi","background":true}),
            json!({"model":"alias","input":"hi","previous_interaction_id":"private"}),
            json!({"agent":"research","input":"hi","store":false}),
            json!({"model":"alias","input":"hi","tools":[{"type":"google_search"}]}),
            json!({"model":"alias","input":{"type":"image","uri":"https://provider/files/private"},"store":false}),
        ] {
            let response = call(input).await;
            assert_eq!(response.status(), 400);
            response.into_body().collect().await.unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), before);
    }
}

#[tokio::test]
async fn shared_credentials_reject_state_storage_agents_and_uri_before_network() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = mock(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        async { Response::new(json_body(json!({}))) }
    })
    .await;
    let mut cfg = c(&server.url, NAME, NAME, false);
    cfg.access = Some(Arc::new(tenant()));
    let g = EmbeddedGateway::builder(cfg)
        .registry(plugin::Registry::builtins())
        .secrets(secrets())
        .build()
        .await
        .unwrap();
    for input in [
        json!({"model":"alias","input":"hi"}),
        json!({"model":"alias","input":"hi","store":true}),
        json!({"model":"alias","input":"hi","store":false,"previous_interaction_id":"private"}),
        json!({"agent":"research","input":"hi","store":false}),
        json!({"model":"alias","input":{"type":"image","uri":"https://provider/files/private"},"store":false}),
    ] {
        let response = g
            .handle(
                Request::post("/custom")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer 7.{}", "a".repeat(64)))
                    .body(Full::new(Bytes::from(serde_json::to_vec(&input).unwrap())))
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), 400);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn strict_tpm_and_shared_resource_configuration_fail_closed() {
    let mut cfg = c("http://127.0.0.1:1", NAME, NAME, false);
    let mut t = tenant();
    t.tenants[0].tokens_per_minute = Some(100);
    cfg.access = Some(Arc::new(t));
    assert!(
        EmbeddedGateway::builder(cfg)
            .registry(plugin::Registry::builtins())
            .secrets(secrets())
            .build()
            .await
            .is_err()
    );
    let mut cfg = c("http://127.0.0.1:1", NAME, NAME, false);
    cfg.routes[0].path = "/interactions/{id}".into();
    cfg.routes[0].client_protocol = "gemini-interaction-get".into();
    cfg.routes[0].upstream_protocol = "gemini-interaction-get".into();
    cfg.routes[0].upstream_url = "http://127.0.0.1:1/interactions/{id}".into();
    cfg.access = Some(Arc::new(tenant()));
    assert!(
        EmbeddedGateway::builder(cfg)
            .registry(plugin::Registry::builtins())
            .secrets(secrets())
            .build()
            .await
            .is_err()
    );
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn unsupported_conversion_and_upstream_errors_do_not_retry_or_leak() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = mock(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        async {
            Response::builder()
                .status(429)
                .header("retry-after", "2")
                .body(full("private provider credential"))
                .unwrap()
        }
    })
    .await;
    let g = build(c(&server.url, NAME, "openai", false)).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"model":"alias","input":"hi","previous_interaction_id":"private"}),
        ))
        .await;
    assert_eq!(response.status(), 400);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let g = build(c(&server.url, "openai", NAME, false)).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"model":"alias","messages":[{"role":"user","content":"hi"}]}),
        ))
        .await;
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["retry-after"], "2");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(!String::from_utf8_lossy(&bytes).contains("private provider"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn converted_truncation_uses_interactions_error_event_not_a_success_terminal() {
    let server=mock(|_| async {
        Response::builder().header("content-type","text/event-stream")
            .body(full("data: {\"id\":\"m\",\"model\":\"fixed\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"partial\"},\"finish_reason\":null}]}\n\n"))
            .unwrap()
    }).await;
    let g = build(c(&server.url, NAME, "openai", true)).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"model":"alias","input":"hi","stream":true}),
        ))
        .await;
    assert_eq!(response.status(), 200);
    let output = response.into_body().collect().await.unwrap().to_bytes();
    let mut framing = sse::Decoder::new(16384);
    let events = framing.push(&output).unwrap();
    let error = events
        .iter()
        .find(|e| e.event.as_deref() == Some("error"))
        .expect("SSE ErrorEvent");
    let body: Value = serde_json::from_slice(&error.data).unwrap();
    assert_eq!(body["event_type"], "error");
    assert!(body["error"]["message"].is_string());
    assert!(!String::from_utf8_lossy(&output).contains("interaction.completed"));
    assert!(!String::from_utf8_lossy(&output).contains("[DONE]"));
}
