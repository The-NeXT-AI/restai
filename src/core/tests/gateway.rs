#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    body::{Frame, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use restai::{
    Error,
    config::{Config, Route},
    gateway::Gateway,
    plugin::{Filter, Module, Registry, RequestContext},
    sse::Event,
};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
type Body = UnsyncBoxBody<Bytes, Error>;
fn full(v: Value) -> Body {
    Full::new(Bytes::from(v.to_string()))
        .map_err(|never: Infallible| match never {})
        .boxed_unsync()
}
fn stream(s: impl Stream<Item = Result<Frame<Bytes>, Error>> + Send + 'static) -> Body {
    let s: Pin<Box<dyn Stream<Item = Result<Frame<Bytes>, Error>> + Send>> = Box::pin(s);
    StreamBody::new(s).boxed_unsync()
}
struct Server {
    url: String,
    stop: CancellationToken,
    task: JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
    }
}
async fn mock<F, Fut>(f: F) -> Server
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _=token.cancelled()=>break,
                Some(_)=connections.join_next(),if !connections.is_empty()=>{},
                accepted=listener.accept()=>{let(socket,_)=accepted.unwrap();let f=f.clone();connections.spawn(async move{let service=service_fn(move|req|{let fut=f(req);async move{Ok::<_,Infallible>(fut.await)}});let _=hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(socket),service).await;});}
            }
        }
    });
    Server { url, stop, task }
}
fn config(url: &str, client: &str, upstream: &str) -> Config {
    Config {
        routes: vec![Route {
            path: "/v1/chat/completions".into(),
            client_protocol: client.into(),
            upstream_protocol: upstream.into(),
            upstream_url: format!("{url}/upstream"),
            upstream_model: Some("provider-model".into()),
            api_key_env: None,
            byok: false,
            stream: None,
            filters: Vec::new(),
            portal_models: false,
        }],
        ..Config::default()
    }
}
async fn gateway(c: Config, r: Registry) -> Server {
    let g = Gateway::new(c, r).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let s = stop.clone();
    let task = tokio::spawn(async move {
        g.serve(listener, s).await.unwrap();
    });
    Server { url, stop, task }
}
fn chat(stream: bool) -> Value {
    json!({"model":"client-model","messages":[{"role":"system","content":"brief"},{"role":"user","content":"hi"}],"max_tokens":32,"stream":stream,"stream_options":{"include_usage":true}})
}
#[tokio::test]
async fn chat_model_retirement_and_tool_compatibility_are_scoped() {
    let upstream = mock(|request| async move {
        let bytes = request.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        Response::new(full(json!({"observed":body})))
    })
    .await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.retired_model_prefixes = vec!["glm".into(), "chatglm".into()];
    c.chat_completions_tools_without_reasoning = vec!["gpt-6-luna".into()];
    c.chat_completions_required_reasoning = vec!["gpt-6.2-sol".into()];
    let proxy = gateway(c, Registry::builtins()).await;
    let url = format!("{}/v1/chat/completions", proxy.url);
    let client = reqwest::Client::new();
    for name in ["glm-5.3", "z-ai/GLM-5.4", "do/glm54", "chatglm3"] {
        let mut body = chat(false);
        body["model"] = json!(name);
        assert_eq!(
            client.post(&url).json(&body).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    for (model, tools, requested, expected) in [
        ("gpt-6-luna", true, "medium", "none"),
        ("gpt-6-luna", false, "medium", "medium"),
        ("gpt-6.2-sol", true, "medium", "medium"),
        ("gpt-6.2-sol", true, "none", "low"),
        ("other-model", true, "medium", "medium"),
    ] {
        let mut body = chat(false);
        body["model"] = json!(model);
        body["reasoning_effort"] = json!(requested);
        body["temperature"] = json!(0.2);
        if tools {
            body["tools"] = json!([{"type":"function","function":{"name":"check"}}]);
        }
        let result: Value = client
            .post(&url)
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["observed"]["reasoning_effort"], expected);
        if model == "gpt-6-luna" || model == "gpt-6.2-sol" {
            assert_eq!(result["observed"]["max_completion_tokens"], 32);
            assert!(result["observed"].get("max_tokens").is_none());
            assert_eq!(
                result["observed"].get("temperature").is_some(),
                expected == "none"
            );
        } else {
            assert_eq!(result["observed"]["max_tokens"], 32);
            assert_eq!(result["observed"]["temperature"], 0.2);
        }
    }
}
#[tokio::test]
async fn chat_with_legacy_thinking_off_reaches_a_responses_upstream() {
    let upstream = mock(|request| async move {
        let bytes = request.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body.get("reasoning").is_none());
        assert!(body.get("thinking").is_none());
        assert_eq!(body["max_output_tokens"], 280);
        Response::new(full(json!({
            "id":"resp_compat","object":"response","model":"provider-model","status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}],
            "usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}
        })))
    })
    .await;
    let proxy = gateway(
        config(&upstream.url, "openai", "openai-responses"),
        Registry::builtins(),
    )
    .await;
    let response: Value = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", proxy.url))
        .json(&json!({
            "model":"client-model","messages":[{"role":"user","content":"hello"}],
            "max_tokens":280,"temperature":0.4,"thinking":{"type":"disabled"}
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(response["choices"][0]["message"]["content"], "OK");
}

#[tokio::test]
async fn anthropic_conversion_delivers_openai_url_citations() {
    let upstream = mock(|request| async move {
        let raw = request.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&raw).unwrap();
        let annotations = if body["messages"][0]["content"] == "with citation" {
            json!([{"type":"url_citation","url_citation":{"url":"https://example.test"}}])
        } else {
            json!([])
        };
        Response::new(full(json!({
            "id":"chat_completion_test", "model":"gpt-6-luna",
            "choices":[{"index":0,"message":{"role":"assistant","content":"LUNA_OK",
                       "refusal":null,"annotations":annotations},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":20,"completion_tokens":5}
        })))
    })
    .await;
    let proxy = gateway(
        config(&upstream.url, "anthropic", "openai"),
        Registry::builtins(),
    )
    .await;
    let client = reqwest::Client::new();
    for (text, expected) in [
        ("plain answer", "LUNA_OK"),
        (
            "with citation",
            "LUNA_OK\n\n[Source](<https://example.test/>)",
        ),
    ] {
        let response = client.post(format!("{}/v1/chat/completions", proxy.url))
            .json(&json!({"model":"gpt-6-luna","max_tokens":100,"messages":[{"role":"user","content":text}]}))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["content"][0]["text"], expected);
    }
}

#[tokio::test]
async fn request_fields_forward_and_drop_only_configured_fields() {
    let observed = Arc::new(Mutex::new(Vec::<Value>::new()));
    let shared = observed.clone();
    let upstream = mock(move |request| {
        let seen = shared.clone();
        async move {
            let raw = request.into_body().collect().await.unwrap().to_bytes();
            seen.lock().unwrap().push(serde_json::from_slice(&raw).unwrap());
            Response::new(full(json!({
                "id":"chatcmpl-fields", "model":"provider-model",
                "choices":[{"index":0,"message":{"role":"assistant","content":"converted"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":5,"completion_tokens":2}
            })))
        }
    }).await;
    let payload = json!({
        "model":"client-model", "max_tokens":32,
        "metadata":{"user_id":"drop-me"}, "context_management":{"edits":[]},
        "system":[{"type":"text","text":"instructions","cache_control":{"type":"ephemeral"}}],
        "messages":[
            {"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]},
            {"role":"system","content":[{"type":"text","text":"late instruction","cache_control":{"type":"ephemeral"}}]}
        ],
        "chat_template_kwargs":{"enable_thinking":false}
    });
    let http = client();
    for (threshold, enabled, hook, strict) in [
        (1, false, false, true),
        (1, true, false, true),
        (8192, true, false, true),
        (8192, true, true, true),
        (1, true, false, false),
        (8192, true, true, false),
    ] {
        let mut config = config(&upstream.url, "anthropic", "openai");
        config.routes[0].path = "/v1/messages".into();
        config.json_offload_threshold_bytes = threshold;
        config.strict_protocol_conversion = strict;
        if enabled {
            let parsed = restai_embed::GatewayConfig::from_toml(r#"
                [request_fields."/v1/messages"]
                forward = ["chat_template_kwargs", "reasoning_effort"]
                drop = ["/metadata", "/context_management", "/system/*/cache_control", "/messages/*/content/*/cache_control"]
            "#).unwrap();
            config.request_fields = parsed.request_fields;
        }
        let mut registry = Registry::builtins();
        if hook {
            registry
                .register_module(Arc::new(SuffixModule(Arc::new(AtomicUsize::new(0)))))
                .unwrap();
            config.routes[0].filters.push("suffix".into());
        }
        let proxy = gateway(config, registry).await;
        let url = format!("{}/v1/messages", proxy.url);
        let response = http.post(&url).json(&payload).send().await.unwrap();
        if !enabled {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(observed.lock().unwrap().is_empty());
            continue;
        }
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap()["content"][0]["text"],
            "converted"
        );
        let out = observed.lock().unwrap().pop().unwrap();
        assert_eq!(out["chat_template_kwargs"], payload["chat_template_kwargs"]);
        assert_eq!(out["model"], "provider-model");
        assert_eq!(out["max_tokens"], 32);
        assert_eq!(
            out["messages"],
            json!([
                {"role":"system", "content":"instructions"},
                {"role":"user", "content":"hi"},
                {"role":"system", "content":"late instruction"}
            ])
        );
        assert!(out.get("metadata").is_none() && out.get("context_management").is_none());
        if hook {
            assert_eq!(out["temperature"], 0.1);
        }

        let mut unknown = payload.clone();
        unknown["not_configured"] = json!(42);
        let response = http.post(&url).json(&unknown).send().await.unwrap();
        if strict {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(
                response
                    .text()
                    .await
                    .unwrap()
                    .contains("field not_configured")
            );
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            let out = observed.lock().unwrap().pop().unwrap();
            assert!(out.get("not_configured").is_none());
            assert_eq!(out["chat_template_kwargs"], payload["chat_template_kwargs"]);
        }

        let mut collision = payload.clone();
        collision["output_config"] = json!({"effort":"high"});
        collision["reasoning_effort"] = json!("low");
        let response = http.post(&url).json(&collision).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("conflicts with converted upstream field")
        );
        assert!(observed.lock().unwrap().is_empty());
    }
}

#[test]
fn request_fields_reject_invalid_rules_and_ineligible_routes() {
    for (client_protocol, entry, rules, message) in [
        (
            "anthropic",
            "/missing",
            r#"forward = ["metadata"]"#,
            "unknown route",
        ),
        (
            "openai",
            "/v1/chat/completions",
            r#"forward = ["metadata"]"#,
            "cross-protocol",
        ),
        (
            "anthropic",
            "/v1/chat/completions",
            r#"forward = ["model"]"#,
            "reserved",
        ),
        (
            "anthropic",
            "/v1/chat/completions",
            r#"drop = ["/stream"]"#,
            "reserved",
        ),
        (
            "anthropic",
            "/v1/chat/completions",
            r#"drop = ["/messages/*"]"#,
            "invalid",
        ),
        (
            "anthropic",
            "/v1/chat/completions",
            r#"drop = ["/safeguards"]"#,
            "reserved",
        ),
        (
            "anthropic",
            "/v1/chat/completions",
            r#"forward = ["safeguards"]"#,
            "reserved",
        ),
        (
            "anthropic",
            "/v1/chat/completions",
            r#"drop = ["/tools/*/defer_loading"]"#,
            "reserved",
        ),
        (
            "anthropic",
            "/v1/chat/completions",
            "forward = [\"metadata\"]\ndrop = [\"/metadata/user_id\"]",
            "conflicting",
        ),
    ] {
        let mut cfg = config("http://127.0.0.1:9", client_protocol, "openai");
        let parsed = restai_embed::GatewayConfig::from_toml(&format!(
            "[request_fields.\"{entry}\"]\n{rules}"
        ))
        .unwrap();
        cfg.request_fields = parsed.request_fields;
        let error = cfg.validate(&Registry::builtins()).unwrap_err().to_string();
        assert!(
            error.contains("request_fields") && error.contains(message),
            "{error}"
        );
    }
}

#[tokio::test]
async fn token_count_never_reenters_its_inference_bridge() {
    let mut c = config("http://127.0.0.1:18090", "anthropic", "openai");
    c.listen = "127.0.0.1:18090".parse().unwrap();
    c.routes[0].path = "/v1/messages".into();
    c.routes[0].upstream_url = "http://127.0.0.1:18090/v1/chat/completions".into();
    c.retired_model_prefixes = vec!["glm".into()];
    let proxy = gateway(c, Registry::builtins()).await;
    let client = reqwest::Client::new();
    for (model, expected) in [
        ("gpt-6-luna", StatusCode::NOT_IMPLEMENTED),
        ("glm-5.3", StatusCode::NOT_FOUND),
    ] {
        let response = client
            .post(format!("{}/v1/messages/count_tokens", proxy.url))
            .json(&json!({"model":model,"messages":[{"role":"user","content":"Count this."}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
}

fn anthropic_reply() -> Value {
    json!({"id":"msg_a","type":"message","role":"assistant","model":"provider-model","content":[{"type":"text","text":"你好"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":2}})
}
fn anthropic_events() -> Vec<Bytes> {
    let values = vec![
        json!({"type":"message_start","message":{"id":"msg_a","model":"provider-model","usage":{"input_tokens":5,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ];
    values
        .into_iter()
        .map(|v| {
            Bytes::from(format!(
                "event: {}\ndata: {}\n\n",
                v["type"].as_str().unwrap(),
                v
            ))
        })
        .collect()
}
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}
#[tokio::test]
async fn json_proxy_converts_request_and_response() {
    let seen = Arc::new(Mutex::new(None));
    let target = seen.clone();
    let upstream = mock(move |req| {
        let seen = target.clone();
        async move {
            assert!(req.headers().get("authorization").is_none());
            assert_eq!(req.headers()["anthropic-version"], "2023-06-01");
            let v: Value =
                serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            *seen.lock().unwrap() = Some(v);
            Response::new(full(anthropic_reply()))
        }
    })
    .await;
    let server = gateway(
        config(&upstream.url, "openai", "anthropic"),
        Registry::builtins(),
    )
    .await;
    let response = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .bearer_auth("must-not-forward")
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "你好");
    assert_eq!(body["model"], "client-model");
    assert_eq!(body["usage"]["total_tokens"], 7);
    let seen = seen.lock().unwrap();
    let seen = seen.as_ref().unwrap();
    assert_eq!(seen["model"], "provider-model");
    assert_eq!(seen["system"][0]["text"], "brief");
    assert_eq!(seen["messages"][0]["role"], "user");
}
#[tokio::test]
async fn streaming_is_incremental_and_does_not_wait_for_tcp_eof() {
    let upstream=mock(|_|async{
        Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{
            for event in anthropic_events(){for byte in event{yield Frame::data(Bytes::from(vec![byte]));}tokio::time::sleep(Duration::from_millis(15)).await;}
            // A valid protocol terminal marker is sufficient; do not retain the pool permit.
            tokio::time::sleep(Duration::from_secs(30)).await;
        })).unwrap()
    }).await;
    let server = gateway(
        config(&upstream.url, "openai", "anthropic"),
        Registry::builtins(),
    )
    .await;
    let response = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(true))
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["x-accel-buffering"], "no");
    let mut chunks = response.bytes_stream();
    let first = timeout(Duration::from_secs(1), chunks.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!first.is_empty());
    let rest = timeout(Duration::from_secs(2), async {
        let mut b = first.to_vec();
        while let Some(c) = chunks.next().await {
            b.extend_from_slice(&c.unwrap());
        }
        String::from_utf8(b).unwrap()
    })
    .await
    .unwrap();
    assert!(rest.contains("你好"));
    assert!(rest.contains("[DONE]"));
    assert!(rest.contains("\"total_tokens\":7"));
    assert!(!rest.contains("event: error"));
}
#[tokio::test]
async fn raw_stream_is_byte_exact_even_across_heartbeat_deadline() {
    let upstream=mock(|_|async{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{
        yield Frame::data(Bytes::from_static(b"data: {\"partial"));tokio::time::sleep(Duration::from_millis(1100)).await;
        yield Frame::data(Bytes::from_static(b"\":true}\r\n\r\n"));
    })).unwrap()}).await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.heartbeat_secs = 1;
    c.stream_idle_timeout_secs = 3;
    let server = gateway(c, Registry::builtins()).await;
    let b = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(true))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(b.as_ref(), b"data: {\"partial\":true}\r\n\r\n");
}
#[tokio::test]
async fn truncated_stream_is_an_error_not_success() {
    let upstream = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(stream(async_stream::try_stream! {
                for e in anthropic_events().into_iter().take(3){yield Frame::data(e);}
            }))
            .unwrap()
    })
    .await;
    let server = gateway(
        config(&upstream.url, "openai", "anthropic"),
        Registry::builtins(),
    )
    .await;
    let b = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(true))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(b.contains("event: error"));
    assert!(!b.contains("[DONE]"));
}
#[tokio::test]
async fn request_and_sse_limits_are_enforced() {
    let upstream=mock(|_|async{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{yield Frame::data(Bytes::from(format!("data: {}\n\n","x".repeat(1024))));})).unwrap()}).await;
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.max_request_bytes = 512;
    c.max_event_bytes = 128;
    let server = gateway(c, Registry::builtins()).await;
    let response = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&json!({"model":"x","messages":[{"role":"user","content":"x".repeat(1000)}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(true))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("event: error"));
    assert!(body.contains("limit exceeded"));
}
struct Probe(Arc<AtomicUsize>);
impl Drop for Probe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
#[tokio::test]
async fn downstream_cancel_releases_upstream_and_admission_slot() {
    let drops = Arc::new(AtomicUsize::new(0));
    let probe = drops.clone();
    let upstream=mock(move|_|{let probe=probe.clone();async move{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{
        let _probe=Probe(probe);yield Frame::data(Bytes::from_static(b"data: hi\n\n"));
        loop{tokio::time::sleep(Duration::from_millis(20)).await;yield Frame::data(Bytes::from_static(b": keepalive\n\n"));}
    })).unwrap()}}).await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.max_inflight = 1;
    let server = gateway(c, Registry::builtins()).await;
    let http = client();
    let url = format!("{}/v1/chat/completions", server.url);
    let mut first = http
        .post(&url)
        .json(&chat(true))
        .send()
        .await
        .unwrap()
        .bytes_stream();
    first.next().await.unwrap().unwrap();
    assert_eq!(
        http.post(&url)
            .json(&chat(true))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(first);
    timeout(Duration::from_secs(2), async {
        while drops.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let next = http.post(&url).json(&chat(true)).send().await.unwrap();
    assert_eq!(next.status(), StatusCode::OK);
    drop(next);
}
struct SuffixModule(Arc<AtomicUsize>);
struct SuffixFilter(Arc<AtomicUsize>);
impl Module for SuffixModule {
    fn name(&self) -> &str {
        "suffix"
    }
    fn create(&self) -> Box<dyn Filter> {
        Box::new(SuffixFilter(self.0.clone()))
    }
}
impl Filter for SuffixFilter {
    fn on_request(&mut self, _: &mut RequestContext, v: &mut Value) -> restai::Result<()> {
        v["temperature"] = json!(0.1);
        Ok(())
    }
    fn on_response(&mut self, _: &mut RequestContext, v: &mut Value) -> restai::Result<()> {
        v["custom"] = json!(true);
        Ok(())
    }
    fn on_event(&mut self, _: &mut RequestContext, mut e: Event) -> restai::Result<Vec<Event>> {
        if e.data != b"[DONE]".as_slice() && !e.data.is_empty() {
            let mut v: Value = restai::json::from_slice(&e.data)?;
            if let Some(t) = v["choices"][0]["delta"]["content"]
                .as_str()
                .filter(|t| !t.is_empty())
            {
                v["choices"][0]["delta"]["content"] = json!(format!("{t}!"));
            }
            e.data = Bytes::from(v.to_string());
        }
        Ok(vec![e])
    }
    fn on_finish(&mut self, _: &RequestContext) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
#[tokio::test]
async fn static_plugins_transform_json_and_stream_and_finalize() {
    let upstream = mock(|req| async {
        let v: Value =
            serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["temperature"], 0.1);
        if v["stream"] == true {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(
                    async_stream::try_stream! {for e in anthropic_events(){yield Frame::data(e);}},
                ))
                .unwrap()
        } else {
            Response::new(full(anthropic_reply()))
        }
    })
    .await;
    let finishes = Arc::new(AtomicUsize::new(0));
    let mut registry = Registry::builtins();
    registry
        .register_module(Arc::new(SuffixModule(finishes.clone())))
        .unwrap();
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.routes[0].filters = vec!["suffix".into()];
    let server = gateway(c, registry).await;
    let http = client();
    let url = format!("{}/v1/chat/completions", server.url);
    let b: Value = http
        .post(&url)
        .json(&chat(false))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(b["custom"], true);
    let b = http
        .post(&url)
        .json(&chat(true))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(b.contains("你好!"));
    assert_eq!(finishes.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn upstream_errors_are_sanitized_and_not_retried() {
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let upstream = mock(move |_| {
        let n = n.clone();
        async move {
            n.fetch_add(1, Ordering::SeqCst);
            Response::builder()
                .status(429)
                .header("retry-after", "2")
                .body(full(json!({"secret":"do-not-leak"})))
                .unwrap()
        }
    })
    .await;
    let server = gateway(
        config(&upstream.url, "openai", "anthropic"),
        Registry::builtins(),
    )
    .await;
    let r = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
    assert_eq!(r.headers()["retry-after"], "2");
    assert!(!r.text().await.unwrap().contains("do-not-leak"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn route_method_health_and_auth() {
    let upstream = mock(|_| async { Response::new(full(anthropic_reply())) }).await;
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.gateway_api_key_env = Some("PATH".into());
    let server = gateway(c, Registry::builtins()).await;
    let http = client();
    let url = format!("{}/v1/chat/completions", server.url);
    assert_eq!(
        http.get(format!("{}/healthz", server.url))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.get(format!("{}/unknown", server.url))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(http.get(&url).send().await.unwrap().status(), 405);
    assert_eq!(
        http.post(&url)
            .json(&chat(false))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.post(&url)
            .bearer_auth(std::env::var("PATH").unwrap())
            .json(&chat(false))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}
#[test]
fn bad_configuration_and_duplicate_registration_are_rejected() {
    let mut c = config("http://localhost", "openai", "anthropic");
    c.routes.push(c.routes[0].clone());
    assert!(c.validate(&Registry::builtins()).is_err());
    c.routes.pop();
    c.routes[0].filters = vec!["unknown".into()];
    assert!(c.validate(&Registry::builtins()).is_err());
    c.routes[0].filters.clear();
    c.routes[0].upstream_url = "http://secret:password@localhost/api".into();
    assert!(c.validate(&Registry::builtins()).is_err());
    let mut r = Registry::builtins();
    assert!(
        r.register_adapter(Arc::new(restai::protocol::BuiltinAdapter(
            restai::protocol::WireProtocol::Openai
        )))
        .is_err()
    );
}

#[tokio::test]
async fn openai_upstream_converts_to_anthropic_client() {
    let upstream=mock(|req|async{
        let v:Value=serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();assert_eq!(v["messages"][0]["role"],"user");assert_eq!(v["stream_options"]["include_usage"],true);
        Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{
            for value in [json!({"id":"c","model":"t","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"},"finish_reason":null}]}),json!({"id":"c","model":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),json!({"id":"c","model":"t","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":2}})]{yield Frame::data(Bytes::from(format!("data: {value}\n\n")));}
            yield Frame::data(Bytes::from_static(b"data: [DONE]\n\n"));
        })).unwrap()
    }).await;
    let server = gateway(
        config(&upstream.url, "anthropic", "openai"),
        Registry::builtins(),
    )
    .await;
    let r=client().post(format!("{}/v1/chat/completions",server.url)).json(&json!({"model":"alias","max_tokens":12,"stream":true,"messages":[{"role":"user","content":"hi"}]})).send().await.unwrap();
    let body = r.text().await.unwrap();
    assert!(body.contains("event: message_start"));
    assert!(body.contains("event: content_block_delta"));
    assert!(body.contains("event: message_stop"));
    assert!(body.contains("\"input_tokens\":5"));
    assert!(!body.contains("[DONE]"));
}
#[tokio::test]
async fn chat_cache_usage_survives_messages_and_responses_conversion() {
    let upstream = mock(|request| async move {
        let raw = request.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&raw).unwrap();
        let mut usage = json!({"prompt_tokens":43,"completion_tokens":8,"total_tokens":51});
        match body["messages"][0]["content"].as_str().unwrap() {
            "hit" => {
                usage["prompt_tokens_details"] = json!({"cached_tokens":34,"cache_write_tokens":3});
                usage["prompt_cache_hit_tokens"] = json!(40);
            }
            "miss" => usage["prompt_tokens_details"] = json!({"cached_tokens":0}),
            "legacy" => {
                usage["prompt_cache_hit_tokens"] = json!(43);
                usage["prompt_cache_miss_tokens"] = json!(0);
            }
            "missing" => {}
            other => panic!("unexpected test prompt {other}"),
        }
        if body["stream"] == true {
            assert_eq!(body["stream_options"]["include_usage"], true);
            let events = [
                json!({"id":"c","model":"t","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"},"finish_reason":null}]}),
                json!({"id":"c","model":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                json!({"id":"c","model":"t","choices":[],"usage":usage}),
            ];
            let sse = events.map(|event| format!("data: {event}\n\n")).concat() + "data: [DONE]\n\n";
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(futures_util::stream::once(async move {
                    Ok(Frame::data(Bytes::from(sse)))
                })))
                .unwrap()
        } else {
            Response::new(full(json!({"id":"c","model":"t","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":usage})))
        }
    }).await;

    let mut cfg = config(&upstream.url, "anthropic", "openai");
    cfg.routes[0].path = "/v1/messages".into();
    let mut responses = cfg.routes[0].clone();
    responses.path = "/v1/responses".into();
    responses.client_protocol = "openai-responses".into();
    cfg.routes.push(responses);
    let server = gateway(cfg, Registry::builtins()).await;
    let client = client();
    for (prompt, cached, written) in [
        ("hit", Some(34u64), Some(3u64)),
        ("miss", Some(0), None),
        ("legacy", Some(43), None),
        ("missing", None, None),
    ] {
        let mut messages_usage = json!({
            "input_tokens":43 - cached.unwrap_or(0) - written.unwrap_or(0), "output_tokens":8
        });
        let mut responses_usage = json!({"input_tokens":43,"output_tokens":8,"total_tokens":51,
            "input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}});
        if let Some(cached) = cached {
            messages_usage["cache_read_input_tokens"] = json!(cached);
            responses_usage["input_tokens_details"]["cached_tokens"] = json!(cached);
        }
        if let Some(written) = written {
            messages_usage["cache_creation_input_tokens"] = json!(written);
            responses_usage["input_tokens_details"]["cache_write_tokens"] = json!(written);
        }
        for streaming in [false, true] {
            for (path, payload, expected) in [
                (
                    "/v1/messages",
                    json!({"model":"alias","max_tokens":12,"messages":[{"role":"user","content":prompt}],"stream":streaming}),
                    &messages_usage,
                ),
                (
                    "/v1/responses",
                    json!({"model":"alias","max_output_tokens":12,"input":prompt,"stream":streaming}),
                    &responses_usage,
                ),
            ] {
                let response = client
                    .post(format!("{}{path}", server.url))
                    .json(&payload)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap();
                let usage = if streaming {
                    let bytes = response.bytes().await.unwrap();
                    let mut decoder = restai::sse::Decoder::new(4096);
                    let events = decoder.push(&bytes).unwrap();
                    let terminal = if path == "/v1/messages" {
                        "message_delta"
                    } else {
                        "response.completed"
                    };
                    let event = events
                        .iter()
                        .find(|e| e.event.as_deref() == Some(terminal))
                        .unwrap();
                    let value: Value = serde_json::from_slice(&event.data).unwrap();
                    if path == "/v1/messages" {
                        value["usage"].clone()
                    } else {
                        value["response"]["usage"].clone()
                    }
                } else {
                    response.json::<Value>().await.unwrap()["usage"].clone()
                };
                assert_eq!(
                    &usage, expected,
                    "{path}, stream={streaming}, prompt={prompt}"
                );
            }
        }
    }
}

#[tokio::test]
async fn gemini_upstream_uses_stream_endpoint_and_sse_query() {
    let upstream=mock(|req|async{
        assert_eq!(req.uri().path(),"/v1beta/models/test:streamGenerateContent");assert_eq!(req.uri().query(),Some("alt=sse"));
        let v:Value=serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();assert!(v.get("model").is_none());assert!(v.get("stream").is_none());assert_eq!(v["contents"][0]["parts"][0]["text"],"hi");
        Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{
            yield Frame::data(Bytes::from(format!("data: {}\n\n",json!({"responseId":"r","modelVersion":"test","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"hello"}]}}]}))));
            yield Frame::data(Bytes::from(format!("data: {}\n\n",json!({"candidates":[{"index":0,"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}))));
        })).unwrap()
    }).await;
    let mut c = config(&upstream.url, "openai", "gemini");
    c.routes[0].upstream_model = None;
    c.routes[0].upstream_url = format!("{}/v1beta/models/test:generateContent", upstream.url);
    let server = gateway(c, Registry::builtins()).await;
    let body = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(true))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("hello"));
    assert!(body.contains("[DONE]"));
    assert!(body.contains("\"total_tokens\":7"));
}
#[tokio::test]
async fn parsed_stream_sends_heartbeats_and_finishes_beyond_idle_and_lifetime_limits() {
    let upstream = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(stream(async_stream::try_stream! {
                let mut events = anthropic_events().into_iter();
                yield Frame::data(events.next().unwrap());
                tokio::time::sleep(Duration::from_millis(2200)).await;
                for event in events {
                    yield Frame::data(event);
                }
            }))
            .unwrap()
    })
    .await;
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.heartbeat_secs = 1;
    c.stream_idle_timeout_secs = 2;
    c.max_stream_secs = 1;
    let server = gateway(c, Registry::builtins()).await;
    let body = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(true))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains(": restai heartbeat"));
    assert!(body.contains("你好"));
    assert!(body.contains("[DONE]"));
    assert!(!body.contains("event: error"));
}
#[tokio::test]
async fn graceful_shutdown_drains_active_stream() {
    let ready = Arc::new(tokio::sync::Notify::new());
    let pending = ready.clone();
    let upstream=mock(move|_|{let pending=pending.clone();async move{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{
        let events=anthropic_events();yield Frame::data(events[0].clone());pending.notified().await;for event in events.into_iter().skip(1){yield Frame::data(event);}
    })).unwrap()}}).await;
    let server = gateway(
        config(&upstream.url, "openai", "anthropic"),
        Registry::builtins(),
    )
    .await;
    let mut response = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(true))
        .send()
        .await
        .unwrap();
    let first = response.chunk().await.unwrap().unwrap();
    assert!(!first.is_empty());
    server.stop.cancel();
    ready.notify_one();
    let rest = response.text().await.unwrap();
    assert!(rest.contains("[DONE]"));
    timeout(Duration::from_secs(2), async {
        while !server.task.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn converted_inference_waits_for_slow_headers_and_buffered_body() {
    let upstream = mock(|_| async {
        tokio::time::sleep(Duration::from_millis(1100)).await;
        Response::new(stream(async_stream::try_stream! {
            let bytes = Bytes::from(anthropic_reply().to_string());
            yield Frame::data(bytes.slice(..1));
            tokio::time::sleep(Duration::from_millis(1100)).await;
            yield Frame::data(bytes.slice(1..));
        }))
    })
    .await;
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.upstream_header_timeout_secs = 1;
    c.body_timeout_secs = 1;
    let server = gateway(c, Registry::builtins()).await;
    let r = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "你好");
    assert_eq!(body["usage"]["total_tokens"], 7);
}
#[tokio::test]
async fn gateway_refuses_missing_secret_at_startup() {
    let mut c = config("http://localhost", "openai", "anthropic");
    c.routes[0].api_key_env = Some("RESTAI_MISSING_TEST_SECRET_13285956".into());
    assert!(Gateway::new(c, Registry::builtins()).is_err());
}

#[tokio::test]
async fn oversized_upstream_response_is_bad_gateway_not_client_413() {
    let upstream =
        mock(|_| async { Response::new(full(json!({"content":"x".repeat(4096)}))) }).await;
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.max_response_bytes = 256;
    let server = gateway(c, Registry::builtins()).await;
    let r = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 502);
}
#[tokio::test]
async fn gemini_client_stream_method_is_taken_from_url() {
    let upstream = mock(|req| async {
        let v: Value =
            serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["stream"], true);
        assert_eq!(v["max_tokens"], 32);
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(stream(
                async_stream::try_stream! {for e in anthropic_events(){yield Frame::data(e);}},
            ))
            .unwrap()
    })
    .await;
    let mut c = config(&upstream.url, "gemini", "anthropic");
    c.routes[0].path = "/v1beta/models/client-alias:streamGenerateContent".into();
    let server = gateway(c, Registry::builtins()).await;
    let body=client().post(format!("{}/v1beta/models/client-alias:streamGenerateContent",server.url)).json(&json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":32}})).send().await.unwrap().text().await.unwrap();
    assert!(body.contains("你好"));
    assert!(body.contains("\"finishReason\":\"STOP\""));
    assert!(body.contains("client-alias"));
    assert!(!body.contains("[DONE]"));
}

struct Observer;
struct ObserveFilter;
impl Module for Observer {
    fn name(&self) -> &str {
        "observer"
    }
    fn create(&self) -> Box<dyn Filter> {
        Box::new(ObserveFilter)
    }
}
impl Filter for ObserveFilter {
    fn needs_request_json(&self) -> bool {
        false
    }
    fn needs_response_json(&self) -> bool {
        false
    }
    fn needs_sse_events(&self) -> bool {
        false
    }
    fn on_request(&mut self, _: &mut RequestContext, _: &mut Value) -> restai::Result<()> {
        panic!("unneeded request JSON hook")
    }
    fn on_response(&mut self, _: &mut RequestContext, _: &mut Value) -> restai::Result<()> {
        panic!("unneeded response JSON hook")
    }
    fn on_event(&mut self, _: &mut RequestContext, _: Event) -> restai::Result<Vec<Event>> {
        panic!("unneeded SSE hook")
    }
}
#[tokio::test]
async fn observer_plugin_keeps_alias_rewrite_byte_exact_and_response_opaque() {
    let upstream=mock(|req|async{let length=req.headers()["content-length"].to_str().unwrap().parse::<usize>().unwrap();let body=req.into_body().collect().await.unwrap().to_bytes();assert_eq!(length,body.len());assert_eq!(body.as_ref(),br#" {"model":"provider-model", "custom":1.2300e+04, "messages":[{"content":"opaque"}]} "#);Response::new(Full::new(Bytes::from_static(b"opaque unchanged response")).map_err(|never:Infallible|match never{}).boxed_unsync())}).await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.routes[0].filters = vec!["observer".into()];
    let mut r = Registry::builtins();
    r.register_module(Arc::new(Observer)).unwrap();
    let server = gateway(c, r).await;
    let response=client().post(format!("{}/v1/chat/completions",server.url)).header("content-type","application/json").body(Bytes::from_static(br#" {"model":"client-model", "custom":1.2300e+04, "messages":[{"content":"opaque"}]} "#)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "opaque unchanged response");
}
#[tokio::test]
async fn raw_fast_path_rejects_invalid_body_before_upstream_and_obeys_stream_override() {
    let called = Arc::new(AtomicUsize::new(0));
    let calls = called.clone();
    let upstream=mock(move|req|{let calls=calls.clone();async move{calls.fetch_add(1,Ordering::SeqCst);let body=req.into_body().collect().await.unwrap().to_bytes();let value:Value=serde_json::from_slice(&body).unwrap();assert_eq!(value["stream"],true);Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{yield Frame::data(Bytes::from_static(b"data: raw-extension\n\n"));})).unwrap()}}).await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.routes[0].stream = Some(true);
    let server = gateway(c, Registry::builtins()).await;
    let url = format!("{}/v1/chat/completions", server.url);
    for body in [r#"{"model":"a","model":"b"}"#, r#"{"model":"a","x":[1,]}"#] {
        assert_eq!(
            client()
                .post(&url)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }
    assert_eq!(called.load(Ordering::SeqCst), 0);
    let body = client()
        .post(&url)
        .header("content-type", "application/json")
        .body(r#"{"model":"a"}"#)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "data: raw-extension\n\n");
    assert_eq!(called.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "javascript")]
mod javascript_cases {
    use super::*;
    use restai::javascript::{self, ScriptConfig};
    use std::path::{Path, PathBuf};
    static SCRIPT_ID: AtomicUsize = AtomicUsize::new(0);
    struct ScriptFile(PathBuf);
    impl ScriptFile {
        fn new(source: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "restai-js-{}-{}.js",
                std::process::id(),
                SCRIPT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&path, source).unwrap();
            Self(path)
        }
        fn config(&self) -> ScriptConfig {
            ScriptConfig {
                name: "js-test".into(),
                path: self.0.to_string_lossy().into(),
                filter: true,
                ..Default::default()
            }
        }
    }
    impl Drop for ScriptFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    async fn register(script: ScriptConfig) -> Registry {
        let mut registry = Registry::builtins();
        javascript::install(&mut registry, &[script], Path::new("."))
            .await
            .unwrap();
        registry
    }
    async fn custom_registry() -> Registry {
        register(ScriptConfig {
            name: "custom-billing".into(),
            path: Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("examples/custom_protocol.js")
                .to_string_lossy()
                .into(),
            protocol: Some("custom".into()),
            filter: true,
            ..Default::default()
        })
        .await
    }
    fn custom_response() -> Value {
        json!({"request_id":"private-1","model":"custom-model","answer":"custom hello","meter":{"in":7,"out":2,"cost":"0.0012","currency":"USD"}})
    }
    fn custom_events() -> Vec<Bytes> {
        [
            json!({"kind":"start","id":"private-1","model":"custom-model"}),
            json!({"kind":"text","text":"custom hello"}),
            json!({"kind":"usage","meter":{"in":7,"out":2}}),
            json!({"kind":"finish"}),
            json!({"kind":"end"}),
        ]
        .into_iter()
        .map(|v| {
            Bytes::from(format!(
                "event: {}\ndata: {}\n\n",
                v["kind"].as_str().unwrap(),
                v
            ))
        })
        .collect()
    }
    #[tokio::test]
    async fn js_custom_upstream_converts_json_and_sse() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let upstream=mock(move|req|{let capture=capture.clone();async move {
            let value:Value=restai::json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
            let streaming=value["stream"].as_bool().unwrap();capture.lock().unwrap().push(value);
            if streaming {Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{for event in custom_events(){for fragment in event.chunks(3){yield Frame::data(Bytes::copy_from_slice(fragment));}}})).unwrap()}
            else {Response::new(full(custom_response()))}
        }}).await;
        let mut c = config(&upstream.url, "openai", "custom");
        c.routes[0].filters = vec!["custom-billing".into()];
        let server = gateway(c, custom_registry().await).await;
        let body: Value = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "custom hello");
        assert_eq!(body["usage"]["total_tokens"], 9);
        let body = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(true))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            body.contains("custom hello") && body.contains("[DONE]"),
            "{body}"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["model"], "provider-model");
        assert!(seen[0]["prompt"].as_str().unwrap().contains("hi"));
    }
    #[tokio::test]
    async fn js_custom_client_converts_json_and_sse() {
        let upstream=mock(|req|async move {
            let v:Value=restai::json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
            if v["stream"]==true {Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{for event in anthropic_events(){yield Frame::data(event);}})).unwrap()}
            else {Response::new(full(anthropic_reply()))}
        }).await;
        let server = gateway(
            config(&upstream.url, "custom", "anthropic"),
            custom_registry().await,
        )
        .await;
        for streaming in [false, true] {
            let response = client()
                .post(format!("{}/v1/chat/completions", server.url))
                .json(&json!({"model":"private","prompt":"hi","stream":streaming,"limit":32}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let text = response.text().await.unwrap();
            if streaming {
                assert!(
                    text.contains("\"kind\":\"text\"") && text.contains("\"kind\":\"end\""),
                    "{text}"
                );
            } else {
                let v: Value = restai::json::from_str(&text).unwrap();
                assert_eq!(v["answer"], "你好");
            }
        }
    }
    #[tokio::test]
    async fn js_protocol_state_is_request_local_and_truncation_is_rejected() {
        let r = custom_registry().await;
        let a = r.adapter("custom").unwrap();
        for _ in 0..2 {
            let mut decoder = a.stream_decoder(1024 * 1024);
            for event in custom_events() {
                let mut parser = restai::sse::Decoder::new(1024 * 1024);
                let events = parser.push(&event).unwrap();
                for event in events {
                    decoder.decode_async(event).await.unwrap();
                }
            }
            assert!(decoder.is_complete());
            decoder.finish_async().await.unwrap();
        }
        let mut decoder = a.stream_decoder(1024 * 1024);
        assert!(decoder.finish_async().await.is_err());
    }
    #[tokio::test]
    async fn js_filter_awaits_fetch_without_blocking_the_reactor() {
        let policy = mock(|_| async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Response::new(full(json!({"suffix":" fetched"})))
        })
        .await;
        let file = ScriptFile::new(&format!(
            r#"export const hooks={{async on_response(value,state,ctx){{const response=await fetch('{}/policy');if(!response.ok)throw Error('bad policy');const policy=await response.json();value.choices[0].message.content+=policy.suffix;return value;}}}};"#,
            policy.url
        ));
        let mut script = file.config();
        script.network.allow_origins = vec![policy.url.clone()];
        let r = register(script).await;
        let upstream = mock(|_| async { Response::new(full(anthropic_reply())) }).await;
        let mut c = config(&upstream.url, "openai", "anthropic");
        c.routes[0].filters = vec!["js-test".into()];
        let server = gateway(c, r).await;
        let request = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send();
        let (response, healthy) = tokio::join!(request, async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            client()
                .get(format!("{}/healthz", server.url))
                .send()
                .await
                .unwrap()
        });
        assert_eq!(healthy.status(), StatusCode::OK);
        let body: Value = response.unwrap().json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "你好 fetched");
    }
    #[tokio::test]
    async fn js_fetch_denies_unlisted_origins_and_does_not_follow_redirects() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let target = mock(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { Response::new(full(json!({"secret":true}))) }
        })
        .await;
        let redirect = target.url.clone();
        let source = mock(move |_| {
            let url = redirect.clone();
            async move {
                Response::builder()
                    .status(302)
                    .header("location", url)
                    .body(full(json!({})))
                    .unwrap()
            }
        })
        .await;
        let file = ScriptFile::new(&format!(
            r#"export const hooks={{async on_request(value){{let blocked=false;try{{await fetch('{target}');}}catch(e){{blocked=true;}}if(!blocked)throw Error('network was open');const response=await fetch('{source}');if(response.status!==302)throw Error('redirect followed');return value;}}}};"#,
            target = target.url,
            source = source.url
        ));
        let mut script = file.config();
        script.network.allow_origins = vec![source.url.clone()];
        let r = register(script).await;
        let mut filters = r.filters(&["js-test".into()]).unwrap();
        let mut ctx = RequestContext::new(1, "/".into());
        let mut v = chat(false);
        filters[0].on_request_async(&mut ctx, &mut v).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn js_fetch_body_budget_and_request_budget_are_enforced() {
        let upstream = mock(|_| async {
            Response::new(full(
                json!({"value":"0123456789012345678901234567890123456789"}),
            ))
        })
        .await;
        let file = ScriptFile::new(&format!(
            r#"export const hooks={{async on_request(v){{let failures=0;for(let i=0;i<2;i++){{try{{const r=await fetch('{}');await r.text();}}catch(e){{failures++;}}}}if(failures!==2)throw Error('budget bypass');return v;}}}};"#,
            upstream.url
        ));
        let mut script = file.config();
        script.network.allow_origins = vec![upstream.url.clone()];
        script.network.max_response_bytes = 8;
        script.network.max_requests = 1;
        let r = register(script).await;
        r.filters(&["js-test".into()]).unwrap()[0]
            .on_request_async(&mut RequestContext::new(1, "/".into()), &mut chat(false))
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn js_infinite_loop_and_never_settling_promise_are_bounded() {
        for source in [
            "export const hooks={on_request(){while(true){}}};",
            "export const hooks={on_request(){return new Promise(()=>{});}};",
        ] {
            let file = ScriptFile::new(source);
            let mut script = file.config();
            script.timeout_ms = 25;
            let r = register(script).await;
            let start = std::time::Instant::now();
            assert!(
                r.filters(&["js-test".into()]).unwrap()[0]
                    .on_request_async(&mut RequestContext::new(1, "/".into()), &mut chat(false))
                    .await
                    .is_err()
            );
            assert!(start.elapsed() < Duration::from_secs(2));
        }
    }
    #[tokio::test]
    async fn js_event_filter_state_and_request_isolation() {
        let file = ScriptFile::new(
            "export const hooks={on_event(event,state){state.n=(state.n??0)+1;event.id=String(state.n);return [event];}};",
        );
        let r = register(file.config()).await;
        for _ in 0..2 {
            let mut filters = r.filters(&["js-test".into()]).unwrap();
            let mut ctx = RequestContext::new(1, "/".into());
            for n in 1..=2 {
                let output = filters[0]
                    .on_event_async(&mut ctx, Event::data("test"))
                    .await
                    .unwrap();
                assert_eq!(output[0].id, Some(n.to_string()));
            }
        }
    }
    #[tokio::test]
    async fn js_billing_reads_raw_upstream_before_response_conversion() {
        let upstream = mock(|_| async { Response::new(full(anthropic_reply())) }).await;
        let file = ScriptFile::new(
            "export const hooks={on_billing(packet,state,ctx){if(packet.protocol!=='anthropic')throw Error('wrong protocol');const v=JSON.parse(packet.data);if(v.type!=='message')throw Error('not upstream');return {amount:'0.0021',currency:'USD'};},on_response(value,state,ctx){value.billing=ctx.billing;return value;}};",
        );
        let mut c = config(&upstream.url, "openai", "anthropic");
        c.routes[0].filters = vec!["js-test".into()];
        let server = gateway(c, register(file.config()).await).await;
        let body: Value = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["billing"]["input_tokens"], 5);
        assert_eq!(body["billing"]["output_tokens"], 2);
        assert_eq!(body["billing"]["amount"], "0.0021");
    }
    #[tokio::test]
    async fn js_fetch_posts_json_and_has_single_consumption_response_body() {
        let policy = mock(|req| async {
            assert_eq!(req.method(), http::Method::POST);
            assert_eq!(req.headers()["x-plugin"], "yes");
            let bytes = req.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&bytes[..], br#"{"check":true}"#);
            Response::builder()
                .header("x-policy", "ok")
                .body(full(json!({"allowed":true})))
                .unwrap()
        })
        .await;
        let file = ScriptFile::new(&format!(
            r#"export const hooks={{async on_request(value){{const r=await fetch('{}',{{method:'POST',headers:{{'x-plugin':'yes','content-type':'application/json'}},body:JSON.stringify({{check:true}})}});if(r.headers.get('X-Policy')!=='ok'||r.bodyUsed)throw Error('response headers');if(!(await r.json()).allowed||!r.bodyUsed)throw Error('response json');let twice=false;try{{await r.text();}}catch(e){{twice=true;}}if(!twice)throw Error('body reused');return value;}}}};"#,
            policy.url
        ));
        let mut script = file.config();
        script.network.allow_origins = vec![policy.url.clone()];
        let r = register(script).await;
        r.filters(&["js-test".into()]).unwrap()[0]
            .on_request_async(&mut RequestContext::new(1, "/".into()), &mut chat(false))
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn js_fetch_timeout_is_catchable() {
        let policy = mock(|_| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Response::new(full(json!({})))
        })
        .await;
        let file = ScriptFile::new(&format!(
            r#"export const hooks={{async on_request(v){{let failed=false;try{{await fetch('{}');}}catch(e){{failed=true;}}if(!failed)throw Error('fetch did not time out');return v;}}}};"#,
            policy.url
        ));
        let mut script = file.config();
        script.network.allow_origins = vec![policy.url.clone()];
        script.network.timeout_ms = 25;
        let r = register(script).await;
        r.filters(&["js-test".into()]).unwrap()[0]
            .on_request_async(&mut RequestContext::new(1, "/".into()), &mut chat(false))
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn js_instruction_budget_heap_and_output_limits_are_enforced() {
        for source in [
            "export const hooks={on_request(){while(true){}}};",
            "export const hooks={on_request(){return {value:'x'.repeat(40*1024*1024)};}};",
            "export const hooks={on_request(){return {value:'x'.repeat(1024*1024)};}};",
        ] {
            let file = ScriptFile::new(source);
            let mut script = file.config();
            script.memory_limit = 4 * 1024 * 1024;
            script.max_interrupts = 1;
            let r = register(script).await;
            let start = std::time::Instant::now();
            assert!(
                r.filters(&["js-test".into()]).unwrap()[0]
                    .on_request_async(&mut RequestContext::new(1, "/".into()), &mut chat(false))
                    .await
                    .is_err()
            );
            assert!(start.elapsed() < Duration::from_secs(2));
        }
    }
    #[tokio::test]
    async fn js_proto_keys_are_data_and_unsafe_integer_outputs_are_rejected() {
        let file = ScriptFile::new(
            "export const hooks={on_request(v){if(!Object.hasOwn(v,'__proto__')||v.__proto__.key!==1)throw Error('prototype changed');if(v.key!==undefined)throw Error('prototype pollution');return v;}};",
        );
        let r = register(file.config()).await;
        let mut v: Value = restai::json::from_str(r#"{"__proto__":{"key":1}}"#).unwrap();
        r.filters(&["js-test".into()]).unwrap()[0]
            .on_request_async(&mut RequestContext::new(1, "/".into()), &mut v)
            .await
            .unwrap();
        assert_eq!(v["__proto__"]["key"], 1);
        let file = ScriptFile::new(
            "export const hooks={on_request(){return {tokens:9007199254740992};}};",
        );
        let r = register(file.config()).await;
        assert!(
            r.filters(&["js-test".into()]).unwrap()[0]
                .on_request_async(&mut RequestContext::new(1, "/".into()), &mut chat(false))
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn js_billing_extracts_custom_cost_and_unknown_usage_remains_unknown() {
        let r = custom_registry().await;
        let mut ctx = RequestContext::new(1, "/".into());
        let mut filters = r.filters(&["custom-billing".into()]).unwrap();
        filters[0]
            .on_billing_async(
                &mut ctx,
                restai::billing::BillingInput {
                    protocol: "custom",
                    source: "response",
                    data: br#"{"meter":{"in":7,"out":2,"cost":"0.0012","currency":"USD"}}"#,
                    event: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(ctx.billing.total_tokens(), Some(9));
        assert_eq!(ctx.billing.amount.as_deref(), Some("0.0012"));
        let mut ctx = RequestContext::new(2, "/".into());
        filters[0]
            .on_billing_async(
                &mut ctx,
                restai::billing::BillingInput {
                    protocol: "custom",
                    source: "sse",
                    data: br#"{"kind":"text","text":"hi"}"#,
                    event: Some("text"),
                },
            )
            .await
            .unwrap();
        assert_eq!(ctx.billing.total_tokens(), None);
    }
    #[tokio::test]
    async fn js_background_fetch_is_not_a_detached_task() {
        let policy = mock(|_| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Response::new(full(json!({})))
        })
        .await;
        let file = ScriptFile::new(&format!(
            r#"export const hooks={{on_request(v){{fetch('{}');return v;}}}};"#,
            policy.url
        ));
        let mut script = file.config();
        script.network.allow_origins = vec![policy.url.clone()];
        let r = register(script).await;
        assert!(
            r.filters(&["js-test".into()]).unwrap()[0]
                .on_request_async(&mut RequestContext::new(1, "/".into()), &mut chat(false))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn js_protocol_can_await_fetch_and_request_is_decoded_only_once() {
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let policy = mock(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Response::new(full(json!({"allowed":true}))) }
        })
        .await;
        let source = format!(
            "{}\nconst decode=protocol.decode_request; protocol.decode_request=async wire=>{{await fetch('{}');return decode(wire);}};hooks.on_request=value=>value;",
            include_str!("../examples/custom_protocol.js"),
            policy.url
        );
        let file = ScriptFile::new(&source);
        let mut script = file.config();
        script.protocol = Some("custom".into());
        script.network.allow_origins = vec![policy.url.clone()];
        let upstream = mock(|_| async { Response::new(full(anthropic_reply())) }).await;
        let mut c = config(&upstream.url, "custom", "anthropic");
        c.routes[0].filters = vec!["js-test".into()];
        let server = gateway(c, register(script).await).await;
        let response = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&json!({"model":"private","prompt":"hello","stream":false}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _: Value = response.json().await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn js_billing_can_await_an_external_pricing_lookup() {
        let pricing = mock(|req| async {
            let body: Value =
                restai::json::from_slice(&req.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(body["input_tokens"], 5);
            assert_eq!(body["output_tokens"], 2);
            Response::new(full(json!({"amount":"0.0012","currency":"USD"})))
        })
        .await;
        let file = ScriptFile::new(&format!(
            r#"export const hooks={{async on_billing(packet,state,ctx){{const r=await fetch('{}',{{method:'POST',headers:{{'content-type':'application/json'}},body:JSON.stringify(ctx.billing)}});return await r.json();}},on_response(value,state,ctx){{value.billing=ctx.billing;return value;}}}};"#,
            pricing.url
        ));
        let mut script = file.config();
        script.network.allow_origins = vec![pricing.url.clone()];
        let upstream = mock(|_| async { Response::new(full(anthropic_reply())) }).await;
        let mut c = config(&upstream.url, "openai", "anthropic");
        c.routes[0].filters = vec!["js-test".into()];
        let server = gateway(c, register(script).await).await;
        let body: Value = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["billing"]["amount"], "0.0012");
        assert_eq!(body["billing"]["input_tokens"], 5);
    }

    #[tokio::test]
    async fn js_standard_library_runs_inside_conversion_sse_and_billing_hooks() {
        let file = ScriptFile::new(
            r#"
            import crypto from 'crypto'; import zlib from 'zlib'; import qs from 'querystring';
            export const hooks={
                on_request(value,state,ctx){state.id=qs.parse(qs.stringify({id:ctx.request_id})).id;return value;},
                async on_billing(packet,state){
                    const digest=Buffer.from(await crypto.webcrypto.subtle.digest('SHA-256',new TextEncoder().encode(packet.data))).toString('hex');
                    return {metadata:{fingerprint:digest,correlation:state.id}};
                },
                on_response(value,state,ctx){value.audit=ctx.billing.metadata;return value;},
                on_event(event,state,ctx){
                    if(event.data==='[DONE]')return;
                    const wire=JSON.parse(event.data);const text=wire.choices?.[0]?.delta?.content;
                    if(text){if(!ctx.billing.metadata.fingerprint)throw Error('missing billing before SSE');wire.choices[0].delta.content=zlib.gunzipSync(zlib.gzipSync(text)).toString().toUpperCase();event.data=JSON.stringify(wire);return [event];}
                }
            };
        "#,
        );
        let upstream=mock(|req|async move {
            let value:Value=restai::json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
            if value["stream"]==true {Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{for event in anthropic_events(){yield Frame::data(event);}})).unwrap()}
            else {Response::new(full(anthropic_reply()))}
        }).await;
        let mut c = config(&upstream.url, "openai", "anthropic");
        c.routes[0].filters = vec!["js-test".into()];
        let server = gateway(c, register(file.config()).await).await;
        let response = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value = response.json().await.unwrap();
        assert_eq!(value["choices"][0]["message"]["content"], "你好");
        assert_eq!(value["audit"]["fingerprint"].as_str().unwrap().len(), 64);
        assert!(
            value["audit"]["correlation"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .is_ok()
        );
        let response = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(true))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let wire = response.text().await.unwrap();
        assert!(wire.contains("你好") && wire.contains("[DONE]"), "{wire}");
    }

    #[tokio::test]
    async fn host_backed_raw_private_protocol_converts_json_and_sse() {
        let config_script = ScriptConfig {
            name: "envelope".into(),
            path: Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("examples/host_protocol.js")
                .to_string_lossy()
                .into(),
            protocol: Some("envelope".into()),
            raw_protocol: true,
            ..Default::default()
        };
        let registry = register(config_script).await;
        let upstream=mock(|req|async move {let value:Value=restai::json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();if value["stream"]==true {Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{for e in anthropic_events(){yield Frame::data(e);}})).unwrap()}else{Response::new(full(anthropic_reply()))}}).await;
        let server = gateway(config(&upstream.url, "envelope", "anthropic"), registry).await;
        for streaming in [false, true] {
            let response = client()
                .post(format!("{}/v1/chat/completions", server.url))
                .json(&json!({"payload":chat(streaming),"ignored":"x".repeat(16384)}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            if streaming {
                let text = response.text().await.unwrap();
                assert!(
                    text.contains("你好") && text.contains("\"done\":true"),
                    "{text}"
                );
            } else {
                let value: Value = response.json().await.unwrap();
                assert_eq!(value["payload"]["choices"][0]["message"]["content"], "你好");
            }
        }
    }
    #[tokio::test]
    async fn batch_event_hook_context_projection_and_billing_subscriptions() {
        let file = ScriptFile::new(
            r#"export const hooks={on_events(events,state,ctx){if(Object.keys(ctx).join()!=='request_id')throw Error('unexpected context');state.n=(state.n??0)+1;return events.map(e=>({...e,id:String(state.n)}));},on_billing(packet){if(packet.event!=='usage')throw Error('subscription bypass');return {amount:'0.1'};}};"#,
        );
        let mut script = file.config();
        script.context_fields = Some(vec!["request_id".into()]);
        script.billing_events = Some(vec!["usage".into()]);
        let registry = register(script).await;
        let mut filters = registry.filters(&["js-test".into()]).unwrap();
        let mut context = RequestContext::new(1, "/".into());
        let events = vec![
            restai::sse::Event {
                data: Bytes::from_static(b"a"),
                ..Default::default()
            },
            restai::sse::Event {
                data: Bytes::from_static(b"b"),
                ..Default::default()
            },
        ];
        let out =
            restai::plugin::filter_events_async(&mut filters, &mut context, events, 1024 * 1024)
                .await
                .unwrap();
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|e| e.id.as_deref() == Some("1")));
        for event in ["text", "usage"] {
            filters[0]
                .on_billing_async(
                    &mut context,
                    restai::billing::BillingInput {
                        protocol: "custom",
                        source: "sse",
                        event: Some(event),
                        data: b"{}",
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(context.billing.amount.as_deref(), Some("0.1"));
    }
    #[tokio::test]
    async fn request_only_filter_releases_vm_before_stream_lifetime_ends() {
        let file = ScriptFile::new(
            "let n=0;export const hooks={on_request(v){if(++n!==1)throw Error('global leak');return v;}};",
        );
        let mut script = file.config();
        script.max_instances = 1;
        let registry = register(script).await;
        let mut first = registry.filters(&["js-test".into()]).unwrap();
        let mut second = registry.filters(&["js-test".into()]).unwrap();
        first[0]
            .on_request_async(&mut RequestContext::new(1, "/".into()), &mut chat(true))
            .await
            .unwrap();
        second[0]
            .on_request_async(&mut RequestContext::new(2, "/".into()), &mut chat(true))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn js_export_validation_is_atomic_and_network_free() {
        let source = ScriptFile::new("export const hooks={on_request(v){return v;}};");
        let invalid = ScriptFile::new("export const protocol={};");
        let mut bad = invalid.config();
        bad.filter = false;
        bad.protocol = Some("broken".into());
        let mut r = Registry::builtins();
        assert!(
            javascript::install(&mut r, &[source.config(), bad], Path::new("."))
                .await
                .is_err()
        );
        assert!(r.filters(&["js-test".into()]).is_err());
        let file = ScriptFile::new(
            "await fetch('https://example.com');export const hooks={on_request(v){return v;}};",
        );
        assert!(
            javascript::install(&mut r, &[file.config()], Path::new("."))
                .await
                .is_err()
        );
    }
}

mod billing_cases {
    use super::*;
    use restai::billing::{BillingInput, BillingRecord};
    struct BillingObserver(Arc<Mutex<Vec<(restai::state::Phase, BillingRecord)>>>);
    struct BillingFilter(Arc<Mutex<Vec<(restai::state::Phase, BillingRecord)>>>);
    impl Module for BillingObserver {
        fn name(&self) -> &str {
            "billing-observer"
        }
        fn create(&self) -> Box<dyn Filter> {
            Box::new(BillingFilter(self.0.clone()))
        }
    }
    impl Filter for BillingFilter {
        fn needs_request_json(&self) -> bool {
            false
        }
        fn needs_response_json(&self) -> bool {
            false
        }
        fn needs_sse_events(&self) -> bool {
            false
        }
        fn needs_billing(&self) -> bool {
            true
        }
        fn on_billing(
            &mut self,
            _: &mut RequestContext,
            _: BillingInput<'_>,
        ) -> restai::Result<()> {
            Ok(())
        }
        fn on_finish(&mut self, ctx: &RequestContext) {
            self.0
                .lock()
                .unwrap()
                .push((ctx.state.phase(), ctx.billing.clone()));
        }
    }
    #[tokio::test]
    async fn native_billing_observation_preserves_raw_wire_and_cumulative_totals() {
        let original=Bytes::from_static(b": comment\r\nevent: message\r\nX-unknown: keep\r\ndata: {\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\r\n\r\ndata: {\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\r\n\r\ndata: [DONE]\r\n\r\n");
        let bytes = original.clone();
        let upstream=mock(move|_|{let bytes=bytes.clone();async move{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{for chunk in bytes.chunks(7){yield Frame::data(Bytes::copy_from_slice(chunk));}})).unwrap()}}).await;
        let records = Arc::new(Mutex::new(Vec::new()));
        let mut r = Registry::builtins();
        r.register_module(Arc::new(BillingObserver(records.clone())))
            .unwrap();
        let mut c = config(&upstream.url, "openai", "openai");
        c.routes[0].filters = vec!["billing-observer".into()];
        let server = gateway(c, r).await;
        let body = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(true))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(body, original);
        let records = records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, restai::state::Phase::Completed);
        assert_eq!(records[0].1.total_tokens(), Some(5));
    }

    #[tokio::test]
    async fn billing_usage_survives_client_usage_suppression() {
        let upstream=mock(|_|async {Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{for event in anthropic_events(){yield Frame::data(event);}})).unwrap()}).await;
        let records = Arc::new(Mutex::new(Vec::new()));
        let mut r = Registry::builtins();
        r.register_module(Arc::new(BillingObserver(records.clone())))
            .unwrap();
        let mut c = config(&upstream.url, "openai", "anthropic");
        c.routes[0].filters = vec!["billing-observer".into()];
        let server = gateway(c, r).await;
        let mut request = chat(true);
        request["stream_options"]["include_usage"] = json!(false);
        let body = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&request)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(body.contains("[DONE]"));
        assert!(!body.contains("\"usage\""), "{body}");
        let records = records.lock().unwrap();
        assert_eq!(records[0].1.total_tokens(), Some(7));
    }
    #[tokio::test]
    async fn cancellation_retains_observed_partial_billing_without_fabricating_output() {
        let upstream=mock(|_|async {Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{yield Frame::data(Bytes::from_static(b"data: {\"usage\":{\"prompt_tokens\":3}}\n\n"));tokio::time::sleep(Duration::from_secs(30)).await;})).unwrap()}).await;
        let records = Arc::new(Mutex::new(Vec::new()));
        let mut r = Registry::builtins();
        r.register_module(Arc::new(BillingObserver(records.clone())))
            .unwrap();
        let mut c = config(&upstream.url, "openai", "openai");
        c.routes[0].filters = vec!["billing-observer".into()];
        let server = gateway(c, r).await;
        let response = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(true))
            .send()
            .await
            .unwrap();
        let mut chunks = response.bytes_stream();
        assert!(chunks.next().await.unwrap().is_ok());
        drop(chunks);
        timeout(Duration::from_secs(2), async {
            while records.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let records = records.lock().unwrap();
        assert_eq!(records[0].0, restai::state::Phase::Cancelled);
        assert_eq!(records[0].1.input_tokens, Some(3));
        assert_eq!(records[0].1.output_tokens, None);
        assert_eq!(records[0].1.total_tokens(), None);
    }
}

#[tokio::test]
async fn native_custom_protocol_is_not_bypassed_when_both_sides_have_the_same_name() {
    use restai::protocol::{
        BuiltinAdapter, Completion, GenerateRequest, ProtocolAdapter, RequestMetadata,
        StreamDecoder, StreamEncoder, WireProtocol,
    };
    struct Private(Arc<AtomicUsize>);
    fn standard() -> BuiltinAdapter {
        BuiltinAdapter(WireProtocol::Openai)
    }
    impl ProtocolAdapter for Private {
        fn name(&self) -> &str {
            "private-rust"
        }
        fn request_metadata(&self, v: &Value, path: &str) -> restai::Result<RequestMetadata> {
            standard().request_metadata(v, path)
        }
        fn decode_request(&self, v: Value) -> restai::Result<GenerateRequest> {
            self.0.fetch_add(1, Ordering::SeqCst);
            standard().decode_request(v)
        }
        fn encode_request(&self, v: &GenerateRequest) -> restai::Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            standard().encode_request(v)
        }
        fn decode_response(&self, v: Value) -> restai::Result<Completion> {
            self.0.fetch_add(1, Ordering::SeqCst);
            standard().decode_response(v)
        }
        fn encode_response(&self, v: &Completion) -> restai::Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            standard().encode_response(v)
        }
        fn stream_decoder(&self, max: usize) -> Box<dyn StreamDecoder> {
            standard().stream_decoder(max)
        }
        fn stream_encoder(&self, model: &str, usage: bool, max: usize) -> Box<dyn StreamEncoder> {
            standard().stream_encoder(model, usage, max)
        }
    }
    let upstream=mock(|_|async{Response::new(full(json!({"id":"id","model":"m","choices":[{"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}})))}).await;
    let count = Arc::new(AtomicUsize::new(0));
    let mut r = Registry::builtins();
    r.register_adapter(Arc::new(Private(count.clone())))
        .unwrap();
    let server = gateway(config(&upstream.url, "private-rust", "private-rust"), r).await;
    let body: Value = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "hello");
    assert_eq!(count.load(Ordering::SeqCst), 4);
}

// Inspect actual HTTP/1.1 framing rather than reqwest chunks (which may be
// coalesced by its body decoder independently of the wire chunk boundaries).
async fn wire_response(server: &Server, request: Value) -> (String, Vec<Bytes>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(server.url.trim_start_matches("http://"))
        .await
        .unwrap();
    let request = request.to_string();
    socket.write_all(format!("POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", request.len(), request).as_bytes()).await.unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(3), socket.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    let split = response.windows(4).position(|s| s == b"\r\n\r\n").unwrap();
    let headers = String::from_utf8(response[..split].to_vec()).unwrap();
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    let wire = Bytes::from(response).slice(split + 4..);
    if !headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return (headers, vec![wire]);
    }
    let mut offset = 0;
    let mut chunks = Vec::new();
    loop {
        let end = offset
            + wire[offset..]
                .windows(2)
                .position(|s| s == b"\r\n")
                .unwrap();
        let count =
            usize::from_str_radix(std::str::from_utf8(&wire[offset..end]).unwrap(), 16).unwrap();
        offset = end + 2;
        if count == 0 {
            break;
        }
        chunks.push(wire.slice(offset..offset + count));
        offset += count;
        assert_eq!(&wire[offset..offset + 2], b"\r\n");
        offset += 2;
    }
    assert_eq!(&wire[offset..], b"\r\n");
    (headers, chunks)
}
#[tokio::test]
async fn converted_sse_coalesces_ready_events_into_complete_bounded_wire_chunks() {
    let upstream = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(stream(async_stream::try_stream! {
                for event in anthropic_events() { yield Frame::data(event); }
            }))
            .unwrap()
    })
    .await;
    let server = gateway(
        config(&upstream.url, "openai", "anthropic"),
        Registry::builtins(),
    )
    .await;
    let (_, chunks) = wire_response(&server, chat(true)).await;
    let mut decoder = restai::sse::Decoder::new(1024 * 1024);
    let mut events = Vec::new();
    for chunk in &chunks {
        assert!(chunk.starts_with(b"data: "));
        assert!(chunk.ends_with(b"\n\n"));
        let decoded = decoder.push_bytes(chunk.clone()).unwrap();
        assert!(!decoded.is_empty(), "each batch contains complete events");
        assert!(chunk.len() <= 64 * 1024);
        events.extend(decoded);
    }
    decoder.finish().unwrap();
    assert_eq!(events.len(), 5); // role, text, finish, usage, [DONE]
    assert!(
        chunks.len() < events.len(),
        "ready events should share HTTP chunks"
    );
    assert_eq!(events.last().unwrap().data, "[DONE]");
}
#[tokio::test]
async fn buffered_json_has_exact_content_length_without_chunked_encoding() {
    for converted in [false, true] {
        let upstream = mock(|_| async { Response::new(full(anthropic_reply())) }).await;
        let server = gateway(
            config(
                &upstream.url,
                "openai",
                if converted { "anthropic" } else { "openai" },
            ),
            Registry::builtins(),
        )
        .await;
        let (headers, chunks) = wire_response(&server, chat(false)).await;
        let lower = headers.to_ascii_lowercase();
        assert!(!lower.contains("transfer-encoding:"));
        let length: usize = lower
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(length, chunks[0].len());
        let body: Value = serde_json::from_slice(&chunks[0]).unwrap();
        assert_eq!(
            if converted {
                &body["choices"][0]["message"]["content"]
            } else {
                &body["content"][0]["text"]
            },
            "你好"
        );
    }
}

#[tokio::test]
async fn multiline_sse_metadata_and_spilled_chains_remain_one_wire_chunk() {
    struct MetadataModule;
    struct MetadataFilter;
    fn event() -> Event {
        Event {
            event: Some("message".into()),
            id: Some("7".into()),
            retry: Some(600),
            comments: vec!["keepalive".into()],
            ..Event::data(Bytes::from("hello\n".repeat(64)))
        }
    }
    impl Module for MetadataModule {
        fn name(&self) -> &str {
            "metadata"
        }
        fn create(&self) -> Box<dyn Filter> {
            Box::new(MetadataFilter)
        }
    }
    impl Filter for MetadataFilter {
        fn needs_request_json(&self) -> bool {
            false
        }
        fn needs_response_json(&self) -> bool {
            false
        }
        fn on_event(&mut self, _: &mut RequestContext, _: Event) -> restai::Result<Vec<Event>> {
            Ok(vec![event()])
        }
    }
    let upstream = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(stream(async_stream::try_stream! {
                yield Frame::data(Bytes::from_static(b"data: trigger\n\n"));
            }))
            .unwrap()
    })
    .await;
    let mut registry = Registry::builtins();
    registry.register_module(Arc::new(MetadataModule)).unwrap();
    let mut c = config(&upstream.url, "openai", "openai");
    c.routes[0].filters.push("metadata".into());
    let server = gateway(c, registry).await;
    let (_, chunks) = wire_response(&server, chat(true)).await;
    assert_eq!(chunks.len(), 1);
    let expected: Vec<u8> = event().encode().unwrap().into_iter().flatten().collect();
    assert_eq!(chunks[0], expected);
    let mut decoder = restai::sse::Decoder::new(1024 * 1024);
    assert_eq!(
        decoder.push_bytes(chunks[0].clone()).unwrap(),
        vec![event()]
    );
    decoder.finish().unwrap();
}

#[tokio::test]
async fn slow_upload_does_not_reserve_upstream_execution_and_readers_are_route_isolated() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let upstream = mock(|_| async { Response::new(full(json!({}))) }).await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.max_inflight = 1;
    c.max_reading = 2;
    let mut other = c.routes[0].clone();
    other.path = "/other".into();
    c.routes.push(other);
    let server = gateway(c, Registry::builtins()).await;
    let address = server.url.strip_prefix("http://").unwrap();
    let mut slow = tokio::net::TcpStream::connect(address).await.unwrap();
    slow.write_all(b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n\r\n{").await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let http = client();
    // A second reader on the same route cannot exhaust the remaining route's read slot.
    assert_eq!(
        http.post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let response = http
        .post(format!("{}/other", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap();
    slow.shutdown().await.unwrap();
    let mut discard = Vec::new();
    let _ = slow.read_to_end(&mut discard).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        http.post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn default_execution_quotas_allow_a_hot_route_to_use_idle_capacity() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let held = gate.clone();
    let a = mock(move |_| {
        let gate = held.clone();
        async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(async_stream::try_stream! {
                    yield Frame::data(Bytes::from_static(b"data: live\n\n"));
                    let _permit = gate.acquire().await.unwrap();
                }))
                .unwrap()
        }
    })
    .await;
    let b = mock(|_| async { Response::new(full(json!({}))) }).await;
    let mut c = config(&a.url, "openai", "openai");
    c.max_inflight = 2;
    let mut other = c.routes[0].clone();
    other.path = "/other".into();
    other.upstream_url = format!("{}/upstream", b.url);
    c.routes.push(other);
    let server = gateway(c, Registry::builtins()).await;
    let http = client();
    let url = format!("{}/v1/chat/completions", server.url);
    let mut active = Vec::new();
    for _ in 0..2 {
        let r = http.post(&url).json(&chat(true)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let mut body = r.bytes_stream();
        assert!(body.next().await.unwrap().is_ok());
        active.push(body);
    }
    let r = http
        .post(format!("{}/other", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(active);
    gate.add_permits(2);
}

#[tokio::test]
async fn upstream_and_route_quotas_leave_other_upstreams_available() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let held = gate.clone();
    let a = mock(move |_| {
        let gate = held.clone();
        async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(async_stream::try_stream! {
                    yield Frame::data(Bytes::from_static(b"data: live\n\n"));
                    let _permit = gate.acquire().await.unwrap();
                }))
                .unwrap()
        }
    })
    .await;
    let b = mock(|_| async { Response::new(full(json!({}))) }).await;
    let mut c = config(&a.url, "openai", "openai");
    c.max_inflight = 2;
    c.max_route_inflight = Some(1);
    c.max_upstream_inflight = Some(1);
    let mut alias = c.routes[0].clone();
    alias.path = "/alias".into();
    c.routes.push(alias);
    let mut other = c.routes[0].clone();
    other.path = "/other".into();
    other.upstream_url = format!("{}/upstream", b.url);
    c.routes.push(other);
    let server = gateway(c, Registry::builtins()).await;
    let http = client();
    let mut active = http
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(true))
        .send()
        .await
        .unwrap()
        .bytes_stream();
    active.next().await.unwrap().unwrap();
    for path in ["/alias", "/v1/chat/completions"] {
        assert_eq!(
            http.post(format!("{}{path}", server.url))
                .json(&chat(true))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    let response = http
        .post(format!("{}/other", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap();
    drop(active);
    gate.add_permits(1);
}

#[tokio::test]
async fn global_body_payload_budget_rejects_and_recovers_after_cancel() {
    use tokio::io::AsyncWriteExt;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let upstream = mock(move |_| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            Response::new(full(json!({})))
        }
    })
    .await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.max_buffered_body_bytes = 32;
    c.routes[0].upstream_model = None;
    let mut other = c.routes[0].clone();
    other.path = "/other".into();
    c.routes.push(other);
    let server = gateway(c, Registry::builtins()).await;
    let mut slow = tokio::net::TcpStream::connect(server.url.strip_prefix("http://").unwrap())
        .await
        .unwrap();
    slow.write_all(b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n                        {").await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let http = client();
    let url = format!("{}/other", server.url);
    assert_eq!(
        http.post(&url)
            .json(&json!({"model":"m"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    drop(slow);
    timeout(Duration::from_secs(1), async {
        loop {
            let response = http
                .post(&url)
                .json(&json!({"model":"m"}))
                .send()
                .await
                .unwrap();
            if response.status() == StatusCode::OK {
                response.bytes().await.unwrap();
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn large_native_json_offload_preserves_request_and_response_semantics() {
    let text = "large text ".repeat(10000);
    let reply = text.clone();
    let upstream = mock(move |request| {
        let reply = reply.clone();
        async move {
            let input: Value =
                serde_json::from_slice(&request.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(input["messages"][0]["content"][0]["text"], reply);
            let mut response = anthropic_reply();
            response["content"][0]["text"] = json!(reply);
            Response::new(full(response))
        }
    })
    .await;
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.json_offload_threshold_bytes = 1;
    let server = gateway(c, Registry::builtins()).await;
    let response=client().post(format!("{}/v1/chat/completions",server.url)).json(&json!({"model":"client-model","messages":[{"role":"user","content":text}],"max_tokens":32})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let output: Value = response.json().await.unwrap();
    assert_eq!(output["choices"][0]["message"]["content"], text);
    assert_eq!(output["model"], "client-model");
}

// Count actual upstream TCP connections, not reqwest response chunks.
async fn counted_tail_upstream(converted: bool) -> (Server, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = calls.clone();
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _=stopping.cancelled()=>break,
                Some(_)=connections.join_next(),if !connections.is_empty()=>{},
                item=listener.accept()=>{
                    let (socket,_)=item.unwrap(); count.fetch_add(1,Ordering::SeqCst); let calls=requests.clone();
                    connections.spawn(async move {
                        let service=service_fn(move |request:Request<Incoming>| { let calls=calls.clone(); async move {
                            request.into_body().collect().await.unwrap(); calls.fetch_add(1,Ordering::SeqCst);
                            let body=stream(async_stream::try_stream! {
                                if converted { for event in anthropic_events() { yield Frame::data(event); } }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                                if !converted { yield Frame::data(Bytes::from_static(b"secret error")); }
                            });
                            Ok::<_,Infallible>(Response::builder().status(if converted {200} else {429})
                                .header("content-type",if converted {"text/event-stream"}else{"application/json"})
                                .header("retry-after","2").body(body).unwrap())
                        }});
                        let _=hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(socket),service).await;
                    });
                }
            }
        }
    });
    (Server { url, stop, task }, accepted, calls)
}

#[tokio::test]
async fn bounded_error_tail_recycling_preserves_http1_keepalive_without_retry() {
    let (upstream, connections, calls) = counted_tail_upstream(false).await;
    let server = gateway(
        config(&upstream.url, "openai", "openai"),
        Registry::builtins(),
    )
    .await;
    let http = client();
    for _ in 0..4 {
        let response = http
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "2");
        assert!(!response.text().await.unwrap().contains("secret error"));
        // Recycling is asynchronous: do not require an unavailable in-use connection.
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn converted_sse_recycles_delayed_http_tail_without_delaying_done() {
    let (upstream, connections, calls) = counted_tail_upstream(true).await;
    let server = gateway(
        config(&upstream.url, "openai", "anthropic"),
        Registry::builtins(),
    )
    .await;
    let http = client();
    for _ in 0..4 {
        let response = http
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(true))
            .send()
            .await
            .unwrap();
        assert!(response.text().await.unwrap().ends_with("data: [DONE]\n\n"));
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

#[test]
fn performance_resource_configuration_rejects_invalid_limits() {
    let registry = Registry::builtins();
    for field in 0..8 {
        let mut c = config("http://127.0.0.1:9", "openai", "openai");
        match field {
            0 => c.max_reading = 0,
            1 => c.max_reading = tokio::sync::Semaphore::MAX_PERMITS + 1,
            2 => c.max_buffered_body_bytes = 0,
            3 => c.json_offload_threshold_bytes = 0,
            4 => c.max_route_inflight = Some(0),
            5 => c.max_upstream_inflight = Some(c.max_inflight + 1),
            6 => c.upstream_drain_timeout_ms = 1001,
            _ => c.upstream_drain_max_bytes = 0,
        }
        assert!(c.validate(&registry).is_err(), "field {field}");
    }
}

#[tokio::test]
async fn pending_tail_does_not_delay_sse_completion_or_retain_execution_slot() {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = release.clone();
    let upstream = mock(move |_| {
        let gate = gate.clone();
        async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(async_stream::try_stream! {
                    for event in anthropic_events() { yield Frame::data(event); }
                    let _permit=gate.acquire().await.unwrap();
                }))
                .unwrap()
        }
    })
    .await;
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.max_inflight = 1;
    c.upstream_drain_timeout_ms = 1000;
    let server = gateway(c, Registry::builtins()).await;
    let http = client();
    // No upstream HTTP EOF is possible until release is signalled below.
    for _ in 0..2 {
        let output = timeout(Duration::from_millis(500), async {
            let response = http
                .post(format!("{}/v1/chat/completions", server.url))
                .json(&chat(true))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.text().await.unwrap()
        })
        .await
        .unwrap();
        assert!(output.ends_with("data: [DONE]\n\n"));
    }
    release.add_permits(2);
}

#[tokio::test]
async fn offloaded_invalid_json_keeps_client_and_upstream_error_statuses_distinct() {
    let upstream = mock(|_| async {
        Response::new(
            Full::new(Bytes::from_static(b"not JSON"))
                .map_err(|never: Infallible| match never {})
                .boxed_unsync(),
        )
    })
    .await;
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.json_offload_threshold_bytes = 1;
    let server = gateway(c, Registry::builtins()).await;
    let http = client();
    let url = format!("{}/v1/chat/completions", server.url);
    assert_eq!(
        http.post(&url)
            .header("content-type", "application/json")
            .body("{bad")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http.post(&url)
            .json(&chat(false))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_GATEWAY
    );
}

#[tokio::test]
async fn known_length_opaque_json_streams_before_tail_and_finalizes_completed() {
    opaque_json_streams_before_tail_and_finalizes_completed(true).await;
}

#[tokio::test]
async fn unknown_length_opaque_json_streams_before_tail_and_finalizes_completed() {
    opaque_json_streams_before_tail_and_finalizes_completed(false).await;
}

async fn opaque_json_streams_before_tail_and_finalizes_completed(known_length: bool) {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let release = gate.clone();
    let finished = Arc::new(Mutex::new(Vec::new()));
    struct Observe(Arc<Mutex<Vec<restai::state::Phase>>>);
    impl Module for Observe {
        fn name(&self) -> &str {
            "observe_raw_json"
        }
        fn create(&self) -> Box<dyn Filter> {
            Box::new(Observe(self.0.clone()))
        }
    }
    impl Filter for Observe {
        fn needs_request_json(&self) -> bool {
            false
        }
        fn needs_response_json(&self) -> bool {
            false
        }
        fn needs_sse_events(&self) -> bool {
            false
        }
        fn on_finish(&mut self, ctx: &RequestContext) {
            self.0.lock().unwrap().push(ctx.state.phase());
        }
    }
    let upstream = mock(move |_| {
        let gate = gate.clone();
        async move {
            let mut response = Response::builder();
            if known_length {
                response = response.header("content-length", "11");
            }
            response
                .body(stream(async_stream::try_stream! {
                    yield Frame::data(Bytes::from_static(b"{\"ok\":"));
                    let _permit=gate.acquire().await.unwrap();
                    yield Frame::data(Bytes::from_static(b"true}"));
                }))
                .unwrap()
        }
    })
    .await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.routes[0].filters = vec!["observe_raw_json".into()];
    let mut registry = Registry::builtins();
    registry
        .register_module(Arc::new(Observe(finished.clone())))
        .unwrap();
    let server = gateway(c, registry).await;
    let response = timeout(
        Duration::from_millis(500),
        client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.content_length(), known_length.then_some(11));
    let mut chunks = response.bytes_stream();
    assert_eq!(
        timeout(Duration::from_millis(500), chunks.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Bytes::from_static(b"{\"ok\":")
    );
    assert!(finished.lock().unwrap().is_empty());
    release.add_permits(1);
    let mut tail = Vec::new();
    while let Some(chunk) = chunks.next().await {
        tail.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(tail, b"true}");
    timeout(Duration::from_secs(1), async {
        loop {
            if !finished.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *finished.lock().unwrap(),
        vec![restai::state::Phase::Completed]
    );
}

#[tokio::test]
async fn opaque_json_truncation_is_transport_error_and_cancellation_frees_admission() {
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = hold.clone();
    let upstream = mock(move |request| {
        let gate = gate.clone();
        async move {
            let input: Value =
                serde_json::from_slice(&request.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            let model = input["model"].as_str().unwrap().to_owned();
            if model == "ok" {
                return Response::new(full(json!({})));
            }
            Response::builder()
                .header("content-length", "11")
                .body(stream(async_stream::try_stream! {
                    yield Frame::data(Bytes::from_static(b"{\"ok\":"));
                    if model=="hold" { let _permit=gate.acquire().await.unwrap(); }
                    else { tokio::time::sleep(Duration::from_millis(20)).await; }
                }))
                .unwrap()
        }
    })
    .await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.max_inflight = 1;
    c.routes[0].upstream_model = None;
    let server = gateway(c, Registry::builtins()).await;
    let http = client();
    let url = format!("{}/v1/chat/completions", server.url);
    for model in ["broken", "hold"] {
        let response = http
            .post(&url)
            .json(&json!({"model":model}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut chunks = response.bytes_stream();
        assert_eq!(
            chunks.next().await.unwrap().unwrap(),
            Bytes::from_static(b"{\"ok\":")
        );
        if model == "broken" {
            assert!(chunks.next().await.unwrap().is_err());
        }
        drop(chunks);
        timeout(Duration::from_secs(1), async {
            loop {
                let response = http
                    .post(&url)
                    .json(&json!({"model":"ok"}))
                    .send()
                    .await
                    .unwrap();
                if response.status() == StatusCode::OK {
                    response.bytes().await.unwrap();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    hold.add_permits(1);
}

#[tokio::test]
async fn unknown_length_opaque_json_enforces_limit_after_forwarding_prefix() {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = release.clone();
    let upstream = mock(move |_| {
        let gate = gate.clone();
        async move {
            Response::new(stream(async_stream::try_stream! {
                yield Frame::data(Bytes::from_static(b"{\"ok\":"));
                let _permit = gate.acquire().await.unwrap();
                yield Frame::data(Bytes::from_static(b"true}"));
            }))
        }
    })
    .await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.max_response_bytes = 10;
    let server = gateway(c, Registry::builtins()).await;
    let response = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.bytes_stream();
    assert_eq!(
        body.next().await.unwrap().unwrap(),
        Bytes::from_static(b"{\"ok\":")
    );
    release.add_permits(1);
    assert!(body.next().await.unwrap().is_err());
}

#[tokio::test]
async fn unknown_length_response_budget_failure_releases_execution_and_bytes() {
    let upstream=mock(|request| async move {
        let input:Value=serde_json::from_slice(&request.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let oversized=input["model"]=="large";
        Response::new(stream(async_stream::try_stream! {
            yield Frame::data(Bytes::from_static(if oversized { b"0123456789012345678901234567890123456789" } else { b"{}" }));
        }))
    }).await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.max_inflight = 1;
    c.max_buffered_body_bytes = 32;
    // Synchronous observation needs the complete JSON and must still reserve bytes.
    c.observability.enabled = true;
    c.observability.usage = true;
    c.routes[0].upstream_model = None;
    let server = gateway(c, Registry::builtins()).await;
    let http = client();
    let url = format!("{}/v1/chat/completions", server.url);
    assert_eq!(
        http.post(&url)
            .json(&json!({"model":"large"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let response = http
        .post(&url)
        .json(&json!({"model":"ok"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap(), Bytes::from_static(b"{}"));
}

#[tokio::test]
async fn converted_sse_batch_is_sent_before_more_upstream_data_arrives() {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = release.clone();
    let upstream = mock(move |_| {
        let gate = gate.clone();
        async move {
            Response::builder().header("content-type", "text/event-stream")
                .body(stream(async_stream::try_stream! {
                    let events = anthropic_events();
                    let first: Vec<u8> = events[..3].iter().flat_map(|event| event.iter().copied()).collect();
                    yield Frame::data(Bytes::from(first));
                    let _permit = gate.acquire().await.unwrap();
                    for event in &events[3..] { yield Frame::data(event.clone()); }
                })).unwrap()
        }
    }).await;
    let server = gateway(
        config(&upstream.url, "openai", "anthropic"),
        Registry::builtins(),
    )
    .await;
    let response = timeout(
        Duration::from_secs(1),
        client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(true))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    let mut body = response.bytes_stream();
    let mut output = Vec::new();
    timeout(Duration::from_secs(1), async {
        loop {
            output.extend_from_slice(&body.next().await.unwrap().unwrap());
            if String::from_utf8_lossy(&output).contains("你好") {
                break;
            }
        }
    })
    .await
    .expect("ready text must arrive without waiting to fill a target-sized batch");
    // The upstream cannot release its remaining events until after the first text arrives.
    release.add_permits(1);
    while let Some(chunk) = body.next().await {
        output.extend_from_slice(&chunk.unwrap());
    }
    assert!(output.ends_with(b"data: [DONE]\n\n"));
}

#[tokio::test]
async fn byok_native_http_converts_auth_and_exports_estimated_cost() {
    let upstream = mock(|req| async move {
        assert_eq!(req.headers()["x-api-key"], "native-provider-secret");
        assert!(req.headers().get("authorization").is_none());
        assert!(req.headers().get("cookie").is_none());
        Response::new(full(anthropic_reply()))
    })
    .await;
    let path = std::env::temp_dir().join(format!(
        "restai-byok-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut c = config(&upstream.url, "openai", "anthropic");
    c.routes[0].byok = true;
    c.byok = Some(Arc::new(restai::config::ByokConfig {
        prices: vec![restai::config::ByokPrice {
            protocol: "anthropic".into(),
            origin: None,
            model: "provider-model".into(),
            pricing: restai::billing::Pricing {
                currency: "USD".into(),
                input_per_million: Some("1".into()),
                output_per_million: Some("2".into()),
                cached_input_per_million: None,
                cache_creation_per_million: None,
                cache_writes: None,
                context_tiers: None,
                media_tiers: None,
                max_units: None,
                minimum_units: None,
            },
        }],
        ..Default::default()
    }));
    c.observability.enabled = true;
    c.observability.usage = true;
    c.observability.report_file = Some(path.clone());
    let server = gateway(c, Registry::builtins()).await;
    let response = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .bearer_auth("native-provider-secret")
        .header("cookie", "private-cookie")
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "你好"
    );
    let report = timeout(Duration::from_secs(3), async {
        loop {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            if let Some(line) = text.lines().next() {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(report["byok"], true);
    assert_eq!(report["usage_complete"], true);
    assert_eq!(report["estimated_cost"], "0.000009");
    assert_eq!(report["cost_currency"], "USD");
    assert!(!report.to_string().contains("native-provider-secret"));
    drop(server);
    // Windows cannot unlink an open JSONL file; let the async writer close first.
    timeout(Duration::from_secs(5), async {
        loop {
            match std::fs::remove_file(&path) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("cannot remove BYOK test report: {error}"),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn upstream_error_messages_are_returned_for_json_and_stream_requests() {
    for protocol in ["openai", "anthropic", "gemini"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let upstream = mock(move |_| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(402)
                    .header("retry-after", "7")
                    .body(full(
                        json!({"error":{"message":"Insufficient credits for this model", "code":402,
                        "metadata":{"raw":"private provider payload"}},"secret":"not forwarded"}),
                    ))
                    .unwrap()
            }
        })
        .await;
        let mut c = config(&upstream.url, "openai", protocol);
        if protocol == "gemini" {
            c.routes[0].upstream_model = None;
            c.routes[0].upstream_url = format!(
                "{}/v1beta/models/provider-model:generateContent",
                upstream.url
            );
        }
        let server = gateway(c, Registry::builtins()).await;
        for streaming in [false, true] {
            let response = client()
                .post(format!("{}/v1/chat/completions", server.url))
                .json(&chat(streaming))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 402);
            assert_eq!(response.headers()["retry-after"], "7");
            let body: Value = response.json().await.unwrap();
            assert_eq!(
                body["error"]["message"],
                "Insufficient credits for this model"
            );
            assert!(!body.to_string().contains("private provider payload"));
            assert!(!body.to_string().contains("not forwarded"));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "do not retry billable requests"
        );
    }
}

#[tokio::test]
async fn upstream_error_redacts_byok_credentials_but_keeps_diagnostics() {
    let upstream = mock(|request| async move {
        assert_eq!(request.headers()["authorization"], "Bearer current-request-key");
        Response::builder().status(401).body(full(json!({"error":{"message":
            "Invalid API key current-request-key; Bearer another-private-key; key sk-or-v1-masked***1234"}}))).unwrap()
    }).await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.routes[0].byok = true;
    c.byok = Some(Arc::new(restai::config::ByokConfig {
        header: "x-restai-upstream-key".into(),
        ..Default::default()
    }));
    c.observability.enabled = true;
    c.observability.usage = true;
    let server = gateway(c, Registry::builtins()).await;
    let response = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .header("x-restai-upstream-key", "current-request-key")
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("Invalid API key"));
    assert!(message.contains("[REDACTED]"));
    for key in [
        "current-request-key",
        "another-private-key",
        "sk-or-v1-masked",
    ] {
        assert!(!message.contains(key), "credential leaked: {message}");
    }
}

#[tokio::test]
async fn upstream_error_invalid_oversized_and_truncated_bodies_keep_status() {
    let cases = [
        Bytes::new(),
        Bytes::from_static(b"<html>secret details</html>"),
        Bytes::from_static(br#"{"error":{"message":"incomplete"}"#),
        Bytes::from(
            json!({"error":{"message":"too large to expose", "raw":"x".repeat(20*1024)}})
                .to_string(),
        ),
    ];
    for data in cases {
        let upstream = mock(move |_| {
            let data = data.clone();
            async move {
                Response::builder()
                    .status(429)
                    .header("retry-after", "Wed, 21 Oct 2037 07:28:00 GMT")
                    .body(
                        Full::new(data)
                            .map_err(|never: Infallible| match never {})
                            .boxed_unsync(),
                    )
                    .unwrap()
            }
        })
        .await;
        let server = gateway(
            config(&upstream.url, "openai", "openai"),
            Registry::builtins(),
        )
        .await;
        let response = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 429);
        assert_eq!(
            response.headers()["retry-after"],
            "Wed, 21 Oct 2037 07:28:00 GMT"
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["message"], "upstream returned HTTP 429");
    }
}

#[tokio::test]
async fn upstream_error_slow_body_does_not_hide_status_or_stall_client() {
    let upstream = mock(|_| async {
        Response::builder()
            .status(503)
            .header("retry-after", "2")
            .body(stream(async_stream::try_stream! {
                yield Frame::data(Bytes::from_static(br#"{"error":{"message":"partial"#));
                tokio::time::sleep(Duration::from_secs(30)).await;
            }))
            .unwrap()
    })
    .await;
    let server = gateway(
        config(&upstream.url, "openai", "openai"),
        Registry::builtins(),
    )
    .await;
    let body = timeout(Duration::from_secs(2), async {
        let response = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&chat(false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(response.headers()["retry-after"], "2");
        response.json::<Value>().await.unwrap()
    })
    .await
    .expect("error-body reads must be bounded");
    assert_eq!(body["error"]["message"], "upstream returned HTTP 503");
}

#[tokio::test]
async fn upstream_error_redacts_static_provider_key_and_bounds_unicode_message() {
    let upstream = mock(|_| async {
        Response::builder().status(403).body(full(json!({"error":{"message":
            format!("Model permission denied for {}: {}", std::env::var("PATH").unwrap(), "余额不足".repeat(800))}}))).unwrap()
    }).await;
    let mut c = config(&upstream.url, "openai", "openai");
    c.routes[0].api_key_env = Some("PATH".into());
    let server = gateway(c, Registry::builtins()).await;
    let response = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("Model permission denied for [REDACTED]"));
    assert!(message.len() <= 2051);
    assert!(message.ends_with("..."));
    assert!(!message.contains(&std::env::var("PATH").unwrap()));
}

#[tokio::test]
async fn gemini_url_routes_resolve_provider_prefixed_public_ids() {
    let upstream = mock(move |req| {
        async move {
            let _ = req.into_body().collect().await.unwrap().to_bytes();
            Response::new(full(json!({
                "id": "chatcmpl-x", "object": "chat.completion", "model": "glm-5.3",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "好"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
            })))
        }
    })
    .await;
    let c = Config {
        routes: vec![Route {
            path: "/v1beta/models/bigmodel/glm-5.3:generateContent".into(),
            client_protocol: "gemini".into(),
            upstream_protocol: "openai".into(),
            upstream_url: format!("{}/upstream", upstream.url),
            upstream_model: Some("glm-5.3".into()),
            api_key_env: None,
            byok: false,
            stream: None,
            filters: Vec::new(),
            portal_models: false,
        }],
        routing: restai::routing::RoutingConfig {
            deployments: vec![restai::routing::DeploymentConfig {
                id: "bigmodel-glm53".into(),
                protocol: "openai".into(),
                url: format!("{}/upstream", upstream.url),
                model: Some("glm-5.3".into()),
                metering_model: Some("bigmodel/glm-5.3".into()),
                api_key_env: None,
                byok: false,
                weight: 1,
                max_inflight: 256,
                failure_threshold: 3,
                cooldown_ms: 1000,
                rate: None,
                tokens: None,
                quota: None,
            }],
            models: vec![restai::routing::ModelRoute {
                path: "/v1beta/models/bigmodel/glm-5.3:generateContent".into(),
                model: "bigmodel/glm-5.3".into(),
                deployments: vec!["bigmodel-glm53".into()],
                retry: None,
                strategy: "weighted".into(),
            }],
            ..Default::default()
        },
        ..Config::default()
    };
    // Provider-prefixed public ids keep their full form in the URL model slot.
    let pm = restai::protocol::builtin_adapter("gemini")
        .unwrap()
        .path_metadata("/v1beta/models/bigmodel/glm-5.3:generateContent")
        .unwrap()
        .expect("metadata");
    assert_eq!(pm.model, "bigmodel/glm-5.3");
    assert!(!pm.stream);
    let pm = restai::protocol::builtin_adapter("gemini")
        .unwrap()
        .path_metadata("/v1beta/models/gemini-2.0:streamGenerateContent")
        .unwrap()
        .expect("metadata");
    assert_eq!(pm.model, "gemini-2.0");
    assert!(pm.stream);
    let server = gateway(c, Registry::builtins()).await;
    let response = client()
        .post(format!(
            "{}/v1beta/models/bigmodel/glm-5.3:generateContent",
            server.url
        ))
        .header("Content-Type", "application/json")
        .body(
            r#"{"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":64}}"#,
        )
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["candidates"][0]["content"]["parts"][0]["text"], "好");
    assert_eq!(body["usageMetadata"]["promptTokenCount"], 3);
}

#[tokio::test]
async fn protocol_native_credentials_authenticate_their_own_entries() {
    let upstream = mock(|_| async { Response::new(full(anthropic_reply())) }).await;
    let key = std::env::var("PATH").unwrap();
    let mut gemini = config(&upstream.url, "gemini", "anthropic");
    gemini.routes[0].path = "/v1beta/models/glm-x:generateContent".into();
    gemini.gateway_api_key_env = Some("PATH".into());
    let gemini_server = gateway(gemini, Registry::builtins()).await;
    let mut messages = config(&upstream.url, "anthropic", "anthropic");
    messages.routes[0].path = "/v1/messages".into();
    messages.gateway_api_key_env = Some("PATH".into());
    let messages_server = gateway(messages, Registry::builtins()).await;
    let mut chat = config(&upstream.url, "openai", "anthropic");
    chat.gateway_api_key_env = Some("PATH".into());
    let chat_server = gateway(chat, Registry::builtins()).await;
    let http = client();

    // Gemini entries accept x-goog-api-key; anthropic entries x-api-key.
    let ok = http
        .post(format!(
            "{}/v1beta/models/glm-x:generateContent",
            gemini_server.url
        ))
        .header("x-goog-api-key", &key)
        .header("Content-Type", "application/json")
        .body(
            r#"{"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":64}}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK, "{}", ok.text().await.unwrap());
    let ok = http
        .post(format!("{}/v1/messages", messages_server.url))
        .header("x-api-key", &key)
        .header("Content-Type", "application/json")
        .body(r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"max_tokens":8}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    // The native header of ANOTHER protocol is not a credential here.
    let denied = http
        .post(format!("{}/v1/chat/completions", chat_server.url))
        .header("x-goog-api-key", &key)
        .json(&chat_body(false))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    // Bearer keeps working on every entry.
    let ok = http
        .post(format!("{}/v1/chat/completions", chat_server.url))
        .bearer_auth(&key)
        .json(&chat_body(false))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
}

fn chat_body(stream: bool) -> Value {
    json!({"model":"client-model","messages":[{"role":"user","content":"hi"}],"max_tokens":32,"stream":stream})
}

fn inference_retry_gateway(upstream: &str, protocol: &str, path: &str) -> Config {
    serde_json::from_value(json!({
        "inference_retry": {
            "defaults": {"enabled": true, "max_retries": 2},
            "protocols": { (protocol): {"enabled": false} }
        },
        "routes": [{
            "path": path,
            "client_protocol": protocol,
            "upstream_protocol": protocol,
            "upstream_url": format!("{upstream}/upstream")
        }],
        "routing": {
            "deployments": [{
                "id": "primary",
                "protocol": protocol,
                "url": format!("{upstream}/upstream"),
                "model": "provider-model",
                "cooldown_ms": 15
            }],
            "models": [{
                "path": path,
                "model": "client-model",
                "deployments": ["primary"],
                "retry": {"enabled": true, "max_retries": 1}
            },{
                "path": path,
                "model": "disabled-model",
                "deployments": ["primary"]
            }]
        }
    }))
    .unwrap()
}

fn rate_limit_reply(code: &str, retry_after: &str) -> Response<Body> {
    Response::builder()
        .status(429)
        .header("content-type", "application/json")
        .header("retry-after", retry_after)
        .body(full(json!({"error":{"code":code,"message":"limited"}})))
        .unwrap()
}

#[tokio::test]
async fn inference_retry_replays_exact_body_after_reentering_the_circuit() {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let attempts = bodies.clone();
    let upstream = mock(move |request| {
        let attempts = attempts.clone();
        async move {
            let body = request.into_body().collect().await.unwrap().to_bytes();
            let mut attempts = attempts.lock().unwrap();
            attempts.push(body.clone());
            if attempts.len() == 1 {
                return rate_limit_reply("rate_limit_exceeded", "1");
            }
            assert_eq!(attempts[0], body);
            Response::new(full(json!({"ok":true})))
        }
    })
    .await;
    let server = gateway(
        inference_retry_gateway(&upstream.url, "openai", "/v1/chat/completions"),
        Registry::builtins(),
    )
    .await;
    let begin = std::time::Instant::now();
    let result = client()
        .post(format!("{}/v1/chat/completions", server.url))
        .json(&chat(false))
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 200);
    assert_eq!(bodies.lock().unwrap().len(), 2);
    assert!(begin.elapsed() >= Duration::from_secs(1));
}

#[tokio::test]
async fn inference_retry_honors_count_budget_and_permanent_errors() {
    for (model, code, hint, expected) in [
        ("client-model", "rate_limit_exceeded", "0", 2),
        ("client-model", "rate_limit_exceeded", "30", 1),
        ("client-model", "insufficient_quota", "0", 1),
        ("disabled-model", "rate_limit_exceeded", "0", 1),
    ] {
        let count = Arc::new(AtomicUsize::new(0));
        let attempts = count.clone();
        let upstream = mock(move |_| {
            let attempts = attempts.clone();
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                rate_limit_reply(code, hint)
            }
        })
        .await;
        let server = gateway(
            inference_retry_gateway(&upstream.url, "openai", "/v1/chat/completions"),
            Registry::builtins(),
        )
        .await;
        let mut payload = chat(false);
        payload["model"] = json!(model);
        let result = client()
            .post(format!("{}/v1/chat/completions", server.url))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), 429);
        if hint == "30" {
            assert!(
                result.headers()["retry-after"]
                    .to_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    >= 29
            );
        }
        assert_eq!(
            count.load(Ordering::SeqCst),
            expected,
            "{model} {code} {hint}"
        );
    }
}

#[tokio::test]
async fn inference_retry_leaves_started_streams_to_the_stream_handler() {
    let count = Arc::new(AtomicUsize::new(0));
    let attempts = count.clone();
    let upstream = mock(move |_| {
        let attempts = attempts.clone();
        async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(futures_util::stream::once(async {
                    Ok(Frame::data(Bytes::from_static(
                        b"data: {\"type\":\"response.failed\"}\n\n",
                    )))
                })))
                .unwrap()
        }
    })
    .await;
    let server = gateway(
        inference_retry_gateway(&upstream.url, "openai-responses", "/v1/responses"),
        Registry::builtins(),
    )
    .await;
    let result = client()
        .post(format!("{}/v1/responses", server.url))
        .json(&json!({"model":"client-model","input":"hello","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 200);
    assert!(result.text().await.unwrap().contains("response.failed"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn inference_retry_shares_one_half_open_probe() {
    let calls = Arc::new(AtomicUsize::new(0));
    let attempts = calls.clone();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let upstream = mock(move |_| {
        let attempts = attempts.clone();
        let barrier = barrier.clone();
        async move {
            if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                barrier.wait().await;
                return rate_limit_reply("rate_limit_exceeded", "1");
            }
            // Both retry timers expire while this probe owns the half-open slot.
            tokio::time::sleep(Duration::from_millis(500)).await;
            Response::new(full(json!({"ok":true})))
        }
    })
    .await;
    let server = gateway(
        inference_retry_gateway(&upstream.url, "openai", "/v1/chat/completions"),
        Registry::builtins(),
    )
    .await;
    let url = format!("{}/v1/chat/completions", server.url);
    let http = client();
    let (first, second) = tokio::join!(
        http.post(&url).json(&chat(false)).send(),
        http.post(&url).json(&chat(false)).send(),
    );
    let mut statuses = [
        first.unwrap().status().as_u16(),
        second.unwrap().status().as_u16(),
    ];
    statuses.sort();
    assert_eq!(statuses, [200, 429]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn inference_retry_is_cancelled_when_the_caller_disconnects() {
    let calls = Arc::new(AtomicUsize::new(0));
    let attempts = calls.clone();
    let first_attempt = Arc::new(tokio::sync::Notify::new());
    let notify = first_attempt.clone();
    let upstream = mock(move |_| {
        let attempts = attempts.clone();
        let notify = notify.clone();
        async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            notify.notify_one();
            rate_limit_reply("rate_limit_exceeded", "1")
        }
    })
    .await;
    let server = gateway(
        inference_retry_gateway(&upstream.url, "openai", "/v1/chat/completions"),
        Registry::builtins(),
    )
    .await;
    let url = format!("{}/v1/chat/completions", server.url);
    let task = tokio::spawn(async move { client().post(url).json(&chat(false)).send().await });
    timeout(Duration::from_secs(2), first_attempt.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn restores_gemini_tool_signature_through_responses_without_sharing_it_across_credentials() {
    let upstream = mock(|req| async move {
        let streaming = req.uri().path().ends_with(":streamGenerateContent");
        let body: Value = serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let history = body["contents"].as_array().unwrap();
        let reply = if history.len() == 1 {
            json!({"responseId":"gemini_test","modelVersion":"fixture","candidates":[{"index":0,
                "content":{"role":"model","parts":[{"functionCall":{"name":"lookup","args":{"city":"杭州"}},
                "thoughtSignature":"c2lnbmF0dXJl"}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}})
        } else {
            if history[1]["parts"][0]["thoughtSignature"] != "c2lnbmF0dXJl" {
                return Response::builder().status(StatusCode::BAD_REQUEST)
                    .body(full(json!({"error":{"message":"Missing fixture signature"}}))).unwrap();
            }
            assert_eq!(history[1]["parts"][0]["functionCall"]["id"], history[2]["parts"][0]["functionResponse"]["id"]);
            json!({"responseId":"gemini_test_done","modelVersion":"fixture","candidates":[{"index":0,
                "content":{"role":"model","parts":[{"text":"Done"}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":3}})
        };
        if streaming {
            let event = format!("data: {reply}\n\n");
            Response::builder().header("content-type","text/event-stream")
                .body(stream(futures_util::stream::once(async move { Ok(Frame::data(Bytes::from(event))) }))).unwrap()
        } else {
            Response::new(full(reply))
        }
    }).await;
    let mut config = config(&upstream.url, "openai-responses", "gemini");
    config.routes[0].upstream_model = None;
    config.routes[0].upstream_url = format!(
        "{}/v1beta/models/provider-model:generateContent",
        upstream.url
    );
    let server = gateway(config, Registry::builtins()).await;
    let url = format!("{}/v1/chat/completions", server.url);
    let http = client();
    for streaming in [false, true] {
        let reply = http
            .post(&url)
            .bearer_auth("fixture-a")
            .json(
                &json!({"model":"fixture","input":"Look it up.","store":false,"stream":streaming}),
            )
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let first: Value = if streaming {
            let events = reply.text().await.unwrap();
            events
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|event| event["type"] == "response.completed")
                .expect("Responses terminal")["response"]
                .clone()
        } else {
            reply.json().await.unwrap()
        };
        let call = &first["output"][0];
        assert_eq!(call["name"], "lookup");
        let input = |call: &Value| {
            json!({"model":"fixture","store":false,"input":[
                {"role":"user","content":"Look it up."},call,
                {"type":"function_call_output","call_id":call["call_id"],"output":"Found"}
            ]})
        };
        let wrong_credential = http
            .post(&url)
            .bearer_auth("fixture-b")
            .json(&input(call))
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_credential.status(), StatusCode::BAD_REQUEST);
        let mut changed = call.clone();
        changed["arguments"] = json!("{\"city\":\"上海\"}");
        let wrong_args = http
            .post(&url)
            .bearer_auth("fixture-a")
            .json(&input(&changed))
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_args.status(), StatusCode::BAD_REQUEST);
        let result: Value = http
            .post(&url)
            .bearer_auth("fixture-a")
            .json(&input(call))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["output"][0]["content"][0]["text"], "Done");
    }
}
