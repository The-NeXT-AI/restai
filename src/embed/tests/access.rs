#![cfg(feature = "protocol-openai")]
#[path = "access/stream_evidence.rs"]
mod stream_evidence;
mod support;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use restai_embed::access::*;
use restai_embed::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::*;
static TEMP: AtomicUsize = AtomicUsize::new(0);
fn secrets() -> MapSecrets {
    MapSecrets(HashMap::from([
        ("pepper".into(), "p".repeat(32)),
        ("key".into(), "a".repeat(64)),
        ("rotated".into(), "b".repeat(64)),
    ]))
}
fn policy() -> AccessConfig {
    AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 8,
            max_inflight: 1,
            tokens_per_minute: None,
        }],
        keys: vec![KeyConfig {
            id: 7,
            tenant_id: 1,
            secret_ref: "key".into(),
            rate: None,
            routes: vec!["/custom".into()],
            models: vec!["client-model".into()],
        }],
        token_models: Vec::new(),
        accounting: None,
    }
}
async fn build(mut c: GatewayConfig, p: AccessConfig) -> EmbeddedGateway {
    c.access = Some(Arc::new(p));
    EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(secrets()))
        .build()
        .await
        .unwrap()
}
fn call(streaming: bool) -> Request<Full<Bytes>> {
    let mut r = request_at(
        "/custom",
        json!({"model":"client-model","messages":[{"role":"user","content":"hi"}],"max_tokens":32,"stream":streaming,"stream_options":{"include_usage":true}}),
    );
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    r
}
fn openai_config(url: &str) -> GatewayConfig {
    let mut c = config(url);
    c.routes[0].client_protocol = "openai".into();
    c.routes[0].upstream_protocol = "openai".into();
    c
}
fn response() -> Value {
    json!({"id":"c","model":"client-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}})
}
fn journal() -> PathBuf {
    std::env::temp_dir().join(format!(
        "restai-access-{}-{}.jsonl",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::SeqCst)
    ))
}
fn funded(path: PathBuf) -> AccessConfig {
    let mut p = policy();
    p.tenants[0].account_id = Some(42);
    p.tenants[0].tokens_per_minute = Some(10000);
    p.accounting = Some(AccountingConfig {
        reconciliation_file: None,
        speech_models: vec![],
        video_models: vec![],
        tariffs: Vec::new(),
        max_video_tasks: 100_000,
        prewarm_accounts: vec![42],
        journal: path,
        accounts: vec![AccountConfig {
            id: 42,
            currency: "USD".into(),
            initial_quanta: 1_000_000_000,
            grant_quanta: 10_000_000,
            daily_spend_quanta: Some(100_000_000),
            monthly_spend_quanta: Some(500_000_000),
            daily_tokens: Some(100000),
            monthly_tokens: Some(1000000),
        }],
        models: vec![ModelConfig {
            model: "client-model".into(),
            price_version: 1,
            max_input_tokens: 1024,
            max_output_tokens: 32,
            pricing: kernel::Pricing {
                currency: "USD".into(),
                input_per_million: Some("1".into()),
                output_per_million: Some("4".into()),
                cached_input_per_million: Some("0.1".into()),
                cache_creation_per_million: Some("1.25".into()),
                cache_writes: None,
                context_tiers: None,
                media_tiers: None,
                max_units: None,
                minimum_units: None,
            },
        }],
        max_pending: 8,
        batch_records: 8,
        flush_interval_ms: 2,
        credit_block_requests: 2,
    });
    p
}
fn records(path: &PathBuf) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let v: Value = serde_json::from_str(line).unwrap();
            if v["event"] == "Batch" {
                Some(v["records"].as_array().unwrap().clone())
            } else {
                None
            }
        })
        .flatten()
        .collect()
}
#[tokio::test]
async fn auth_failure_precedes_body_poll_and_metadata_never_authenticates() {
    struct NoPoll;
    impl http_body::Body for NoPoll {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Bytes>, Self::Error>>>
        {
            panic!("unauthenticated body polled")
        }
    }
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let g = build(openai_config(&server.url), policy()).await;
    let mut r = Request::post("/custom").body(NoPoll).unwrap();
    r.extensions_mut().insert(HostContext {
        metadata: HashMap::from([("tenant_id".into(), json!(1))]),
    });
    let res = g.handle(r).await;
    assert_eq!(res.status(), 401);
    assert_eq!(res.headers()["www-authenticate"], "Bearer");
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    let mut r = call(false);
    r.headers_mut()
        .append("authorization", "Bearer forged".parse().unwrap());
    assert_eq!(g.handle(r).await.status(), 401);
}
#[tokio::test]
async fn concurrent_outputs_and_reload_share_tenant_permits() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut c = openai_config(&server.url);
    c.access = Some(Arc::new(policy()));
    let g = EmbeddedGateway::builder(c.clone())
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(secrets()))
        .build()
        .await
        .unwrap();
    let held = g.handle(call(false)).await;
    assert_eq!(held.status(), 200);
    assert_eq!(g.clone().handle(call(false)).await.status(), 429);
    g.control().reload(c).await.unwrap();
    assert_eq!(g.handle(call(false)).await.status(), 429);
    drop(held);
    assert_eq!(g.handle(call(false)).await.status(), 200);
}
#[tokio::test]
async fn key_rotation_revokes_new_requests_without_resetting_rate() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut p = policy();
    p.tenants[0].rate = Some(RateConfig {
        worker_slices: 0,
        requests: 1,
        period_ms: 60000,
        burst_extra: 0,
    });
    let mut c = openai_config(&server.url);
    c.access = Some(Arc::new(p));
    let g = EmbeddedGateway::builder(c.clone())
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(secrets()))
        .build()
        .await
        .unwrap();
    assert_eq!(g.handle(call(false)).await.status(), 200);
    Arc::make_mut(c.access.as_mut().unwrap()).keys[0].secret_ref = "rotated".into();
    g.control().reload(c).await.unwrap();
    assert_eq!(g.handle(call(false)).await.status(), 401);
    let mut r = call(false);
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "b".repeat(64)).parse().unwrap(),
    );
    let res = g.handle(r).await;
    assert_eq!(res.status(), 429);
    assert!(res.headers().contains_key("retry-after"));
}
#[tokio::test]
async fn final_model_is_authorized_after_alias_rewrite() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut c = openai_config(&server.url);
    c.routes[0].upstream_model = Some("not-permitted".into());
    let g = build(c, policy()).await;
    assert_eq!(g.handle(call(false)).await.status(), 403);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}
#[cfg(feature = "local-tokenizers")]
#[tokio::test]
async fn verified_chat_template_funds_a_small_request_with_the_original_tariff() {
    let path = journal();
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut config = openai_config(&server.url);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tokenizers/tiny/tokenizer.json");
    config.token_counting.tokenizers =
        serde_json::from_value(json!([{"id":"tiny","path":tokenizer,"models":["client-model"]}]))
            .unwrap();
    config
        .token_counting
        .verified_input_margin
        .insert("client-model".into(), 1);
    let mut policy = funded(path.clone());
    policy.accounting.as_mut().unwrap().accounts[0].daily_tokens = Some(37);
    let g = build(config, policy).await;
    let mut req = call(false);
    *req.body_mut() = Full::new(Bytes::from(json!({
        "model":"client-model","messages":[{"role":"user","content":"hello world"}],"max_tokens":32
    }).to_string()));
    let reply = g.handle(req).await;
    assert_eq!(reply.status(), 200);
    let _ = text(reply).await;
    until(|| g.control().status().accounting.unwrap().settled == 1).await;
    let entries = records(&path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["funded_input"], 5);
    assert_eq!(entries[0]["reserved_tokens"], 37);
    assert_eq!(entries[0]["reserved_quanta"], 134250);
    assert_eq!(entries[0]["charge_peta"], "11000000000");
    assert_eq!(server.accepted.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn funded_json_settles_exact_usage_without_a_billing_filter() {
    let path = journal();
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let g = build(openai_config(&server.url), funded(path.clone())).await;
    let reply = g.handle(call(false)).await;
    assert_eq!(reply.status(), 200);
    let _ = text(reply).await;
    until(|| {
        g.control()
            .status()
            .accounting
            .as_ref()
            .is_some_and(|s| s.settled == 1 && s.pending == 0)
    })
    .await;
    let records = records(&path);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["outcome"], "final");
    assert_eq!(records[0]["charge_peta"], "11000000000");
    assert_eq!(records[0]["usage"]["input"], 3);
    assert_eq!(records[0]["usage"]["output"], 2);
    let report = g.control().shutdown(Duration::from_secs(1)).await;
    assert!(report.status.accounting.unwrap().pending == 0);
}
#[tokio::test]
async fn funded_sse_fuses_metering_and_preserves_raw_bytes() {
    let wire=Bytes::from_static(b"data: {\"id\":\"c\",\"model\":\"client-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n");
    let original = wire.clone();
    let server = mock(move |_| {
        let wire = wire.clone();
        async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(full(wire))
                .unwrap()
        }
    })
    .await;
    let path = journal();
    let g = build(openai_config(&server.url), funded(path.clone())).await;
    let reply = g.handle(call(true)).await;
    assert_eq!(reply.status(), 200);
    let output = reply.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(output, original);
    until(|| g.control().status().accounting.unwrap().settled == 1).await;
    let r = records(&path);
    assert_eq!(r[0]["charge_peta"], "11000000000");
}
#[tokio::test]
async fn cancelled_sse_retains_unknown_reservation_and_releases_concurrency() {
    let server=mock(|_|async{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{yield http_body::Frame::data(Bytes::from_static(b"data: {\"id\":\"c\",\"model\":\"client-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n"));tokio::time::sleep(Duration::from_secs(60)).await;})).unwrap()}).await;
    let path = journal();
    let g = build(openai_config(&server.url), funded(path.clone())).await;
    let mut body = g.handle(call(true)).await.into_body();
    assert!(body.frame().await.unwrap().is_ok());
    drop(body);
    until(|| g.control().status().accounting.unwrap().unknown == 1).await;
    let r = records(&path);
    assert_eq!(r[0]["outcome"], "unknown");
    assert!(r[0]["charge_peta"].is_null());
    assert!(r[0]["reserved_quanta"].as_u64().unwrap() > 0);
    assert_ne!(g.handle(call(true)).await.status(), 429);
}
#[tokio::test]
async fn funded_unknown_features_empty_messages_and_excess_cap_reject_before_send() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let g = build(openai_config(&server.url), funded(journal())).await;
    for extra in [
        json!({"n":2}),
        json!({"tools":[{"type":"web_search"}]}),
        json!({"max_tokens":33}),
        json!({"reasoning_effort":"not-a-supported-effort"}),
    ] {
        let mut data = json!({"model":"client-model","messages":[{"role":"user","content":"hi"}],"max_tokens":32});
        data.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let mut r = request_at("/custom", data);
        r.headers_mut().insert(
            "authorization",
            format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
        );
        assert_eq!(g.handle(r).await.status(), 400);
    }
    let mut r = call(true);
    *r.body_mut() = Full::new(Bytes::from_static(
        br#"{"model":"client-model","messages":[],"max_tokens":32,"stream":true}"#,
    ));
    assert_eq!(g.handle(r).await.status(), 400);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn completion_capacity_is_reserved_before_upstream_send() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut p = funded(journal());
    p.tenants[0].max_inflight = 8;
    p.accounting.as_mut().unwrap().max_pending = 1;
    p.accounting.as_mut().unwrap().batch_records = 1;
    let g = build(openai_config(&server.url), p).await;
    let held = g.handle(call(false)).await;
    assert_eq!(held.status(), 200);
    assert_eq!(g.handle(call(false)).await.status(), 503);
    drop(held);
    until(|| g.control().status().accounting.unwrap().pending == 0).await;
    assert_eq!(g.handle(call(false)).await.status(), 200);
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn funded_cross_protocol_json_and_sse_use_trusted_upstream_counts() {
    let server=mock(|request|async move{
  let body=request.into_body().collect().await.unwrap().to_bytes();let input:Value=serde_json::from_slice(&body).unwrap();assert_eq!(input["model"],"client-model");
  if input["stream"]==true{
   let wire=concat!("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"client-model\",\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n\n", "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n", "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n", "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n", "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n", "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
   Response::builder().header("content-type","text/event-stream").body(full(wire)).unwrap()
  }else{Response::new(json_body(json!({"id":"m","type":"message","model":"client-model","role":"assistant","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})))}
 }).await;
    let path = journal();
    let mut c = openai_config(&server.url);
    c.routes[0].upstream_protocol = "anthropic".into();
    let g = build(c, funded(path.clone())).await;
    for streaming in [false, true] {
        let reply = g.handle(call(streaming)).await;
        assert_eq!(reply.status(), 200);
        let value = text(reply).await;
        assert!(value.contains("hello"));
    }
    until(|| g.control().status().accounting.unwrap().settled == 2).await;
    let events = records(&path);
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|r| r["charge_peta"] == "11000000000"));
}
#[tokio::test]
async fn edge_uses_only_transport_identity_and_fails_closed_without_it() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut p = policy();
    p.edge_rate = Some(RateConfig {
        worker_slices: 0,
        requests: 1,
        period_ms: 60000,
        burst_extra: 0,
    });
    let g = build(openai_config(&server.url), p).await;
    let mut forged = call(false);
    forged
        .headers_mut()
        .insert("x-forwarded-for", "127.0.0.2".parse().unwrap());
    assert_eq!(g.handle(forged).await.status(), 503);
    let peer = TransportPeer("127.0.0.1:1234".parse().unwrap());
    let mut r = call(false);
    r.extensions_mut().insert(peer);
    let response = g.handle(r).await;
    assert_eq!(response.status(), 200);
    drop(response);
    let mut r = call(false);
    r.extensions_mut().insert(peer);
    r.headers_mut()
        .insert("x-forwarded-for", "127.0.0.3".parse().unwrap());
    assert_eq!(g.handle(r).await.status(), 429);
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn missing_final_usage_never_settles_anthropic_start_zero_as_final_zero() {
    let wire = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"client-model\",\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );
    let server = mock(move |_| async move {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full(wire))
            .unwrap()
    })
    .await;
    let mut c = openai_config(&server.url);
    c.routes[0].upstream_protocol = "anthropic".into();
    let path = journal();
    let g = build(c, funded(path.clone())).await;
    let _ = text(g.handle(call(true)).await).await;
    until(|| g.control().status().accounting.unwrap().pending == 0).await;
    let r = records(&path);
    assert_eq!(r[0]["outcome"], "unknown");
    assert!(r[0]["charge_peta"].is_null());
}
#[tokio::test]
async fn billing_plugins_cannot_modify_trusted_debits() {
    struct Module;
    struct Filter;
    impl plugin::Module for Module {
        fn name(&self) -> &str {
            "mutate-bill"
        }
        fn create(&self) -> Box<dyn plugin::Filter> {
            Box::new(Filter)
        }
    }
    impl plugin::Filter for Filter {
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
            ctx: &mut plugin::RequestContext,
            _: billing_sdk::BillingInput<'_>,
        ) -> Result<()> {
            ctx.billing.input_tokens = Some(999999);
            ctx.billing.amount = Some("100000".into());
            Ok(())
        }
    }
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let path = journal();
    let mut c = openai_config(&server.url);
    c.access = Some(Arc::new(funded(path.clone())));
    c.routes[0].filters = vec!["mutate-bill".into()];
    let mut registry = plugin::Registry::builtins();
    registry.register_module(Arc::new(Module)).unwrap();
    let g = EmbeddedGateway::builder(c)
        .registry(registry)
        .secrets(Arc::new(secrets()))
        .build()
        .await
        .unwrap();
    let reply = g.handle(call(false)).await;
    assert_eq!(reply.status(), 200);
    drop(reply);
    until(|| g.control().status().accounting.unwrap().settled == 1).await;
    assert_eq!(records(&path)[0]["charge_peta"], "11000000000");
}
#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn large_converted_json_preserves_offload_and_escaped_payload() {
    let content = "hello\n\"世界\\".repeat(10000);
    let expected = content.clone();
    let server=mock(move |_|{let content=content.clone();async move{Response::new(json_body(json!({"id":"m","type":"message","model":"client-model","content":[{"type":"text","text":content}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})))}}).await;
    let mut c = openai_config(&server.url);
    c.routes[0].upstream_protocol = "anthropic".into();
    c.json_offload_threshold_bytes = 1024;
    let g = build(c, funded(journal())).await;
    let reply = g.handle(call(false)).await;
    assert_eq!(reply.status(), 200);
    let v: Value = serde_json::from_str(&text(reply).await).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], expected);
    until(|| g.control().status().accounting.unwrap().settled == 1).await;
}
#[tokio::test]
async fn graceful_shutdown_closes_journal_and_allows_restart_without_reissuing_spent_funds() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let path = journal();
    let p = funded(path.clone());
    let g = build(openai_config(&server.url), p.clone()).await;
    drop(g.handle(call(false)).await);
    let status = g.control().shutdown(Duration::from_secs(1)).await.status;
    assert!(status.accounting.unwrap().closed);
    assert!(!path.with_extension("accounting.lock").exists());
    let restarted = build(openai_config(&server.url), p).await;
    assert_eq!(restarted.handle(call(false)).await.status(), 200);
}

#[tokio::test]
async fn funded_function_tools_settle_the_same_trusted_token_prices() {
    let server=mock(|req|async move{let v:Value=serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();assert_eq!(v["tools"][0]["type"],"function");let mut r=response();r["choices"][0]["message"]=json!({"role":"assistant","content":null,"tool_calls":[{"id":"call","type":"function","function":{"name":"lookup","arguments":"{}"}}]});r["choices"][0]["finish_reason"]=json!("tool_calls");Response::new(json_body(r))}).await;
    let path = journal();
    let g = build(openai_config(&server.url), funded(path.clone())).await;
    let mut r = call(false);
    *r.body_mut()=Full::new(Bytes::from(serde_json::to_vec(&json!({"model":"client-model","messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}],"max_tokens":32})).unwrap()));
    let res = g.handle(r).await;
    assert_eq!(res.status(), 200);
    res.into_body().collect().await.unwrap();
    until(|| g.control().status().accounting.unwrap().settled == 1).await;
    let r = records(&path);
    assert_eq!(r[0]["outcome"], "final");
    assert_eq!(r[0]["usage"]["input"], 3);
    assert_eq!(r[0]["usage"]["output"], 2);
    assert_eq!(r[0]["charge_peta"], "11000000000");
}
#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn funded_gemini_json_and_sse_authorize_the_url_model_and_settle_billable_usage() {
    for streaming in [false, true] {
        let server=mock(move|req|async move{assert!(req.uri().path().contains("provider-model:"));let v:Value=serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();assert!(v.get("contents").is_some());let value=json!({"responseId":"g","modelVersion":"provider-model","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"hello"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"thoughtsTokenCount":1,"toolUsePromptTokenCount":1}});if streaming {Response::builder().header("content-type","text/event-stream").body(full(format!("data: {}\n\n",serde_json::to_string(&value).unwrap()))).unwrap()}else{Response::new(json_body(value))}}).await;
        let path = journal();
        let mut c = openai_config(&server.url);
        c.routes[0].upstream_protocol = "gemini".into();
        c.routes[0].upstream_url = format!(
            "{}/v1beta/models/provider-model:generateContent",
            server.url
        );
        let mut p = funded(path.clone());
        p.keys[0].models = vec!["provider-model".into()];
        p.accounting.as_mut().unwrap().models[0].model = "provider-model".into();
        let g = build(c, p).await;
        let res = g.handle(call(streaming)).await;
        assert_eq!(res.status(), 200);
        res.into_body().collect().await.unwrap();
        until(|| g.control().status().accounting.unwrap().settled == 1).await;
        let r = records(&path);
        assert_eq!(r[0]["usage"]["input"], 4);
        assert_eq!(r[0]["usage"]["output"], 3);
        assert_eq!(r[0]["charge_peta"], "16000000000");
    }
}

#[tokio::test]
async fn telemetry_cannot_write_into_the_funding_journal() {
    let path = journal();
    let mut c = openai_config("http://127.0.0.1:9");
    c.access = Some(Arc::new(funded(path.clone())));
    c.observability.enabled = true;
    c.observability.report_file = Some(path.clone());
    let result = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(secrets()))
        .build()
        .await;
    assert!(result.is_err());
    assert!(!path.exists());
}
#[cfg(unix)]
#[tokio::test]
async fn missing_journal_alias_through_symlink_parent_is_rejected_before_creation() {
    let root = journal().with_extension("dir");
    let alias = root.with_extension("alias");
    std::fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    let path = root.join("journal.jsonl");
    let mut c = openai_config("http://127.0.0.1:9");
    c.access = Some(Arc::new(funded(path.clone())));
    c.observability.enabled = true;
    c.observability.report_file = Some(alias.join("journal.jsonl"));
    let result = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(secrets()))
        .build()
        .await;
    assert!(result.is_err());
    assert!(!path.exists());
    std::fs::remove_file(alias).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[tokio::test]
async fn confirmed_json_usage_survives_response_and_billing_hook_failures() {
    struct FailingHook(bool);
    impl plugin::Module for FailingHook {
        fn name(&self) -> &str {
            "failing-output"
        }
        fn create(&self) -> Box<dyn plugin::Filter> {
            Box::new(Self(self.0))
        }
    }
    impl plugin::Filter for FailingHook {
        fn needs_request_json(&self) -> bool {
            false
        }
        fn needs_response_json(&self) -> bool {
            !self.0
        }
        fn needs_sse_events(&self) -> bool {
            false
        }
        fn needs_billing(&self) -> bool {
            self.0
        }
        fn on_response(&mut self, _: &mut plugin::RequestContext, _: &mut Value) -> Result<()> {
            Err(Error::Plugin("response hook failed".into()))
        }
        fn on_billing(
            &mut self,
            _: &mut plugin::RequestContext,
            _: billing_sdk::BillingInput<'_>,
        ) -> Result<()> {
            Err(Error::Plugin("billing hook failed".into()))
        }
    }
    for billing in [false, true] {
        let server = mock(|_| async { Response::new(json_body(response())) }).await;
        let path = journal();
        let mut c = openai_config(&server.url);
        c.access = Some(Arc::new(funded(path.clone())));
        c.routes[0].filters = vec!["failing-output".into()];
        c.observability.enabled = true;
        c.observability.usage = true;
        let reports = Arc::new(telemetry::ReportQueue::new(8).unwrap());
        let mut registry = plugin::Registry::builtins();
        registry
            .register_module(Arc::new(FailingHook(billing)))
            .unwrap();
        let g = EmbeddedGateway::builder(c)
            .registry(registry)
            .secrets(Arc::new(secrets()))
            .observer(reports.clone())
            .build()
            .await
            .unwrap();
        assert_eq!(g.handle(call(false)).await.status(), 502);
        until(|| g.control().status().accounting.unwrap().pending == 0).await;
        let status = g.control().status().accounting.unwrap();
        assert_eq!(status.settled, 1);
        assert_eq!(status.unknown, 0);
        let r = records(&path);
        assert_eq!(r[0]["outcome"], "final");
        assert_eq!(r[0]["charge_peta"], "11000000000");
        let report = reports.pop().unwrap();
        assert_eq!(report.phase, "failed");
        assert!(report.usage_complete);
        assert_eq!(report.input_tokens, Some(3));
        assert_eq!(report.output_tokens, Some(2));
        assert!(
            g.control()
                .shutdown(Duration::from_secs(1))
                .await
                .status
                .native_idle()
        );
    }
}

#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn shared_gemini_cache_reference_is_rejected_before_dispatch() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let path = "/v1beta/models/client-model:generateContent";
    let mut c = openai_config(&server.url);
    c.routes[0].path = path.into();
    c.routes[0].client_protocol = "gemini".into();
    c.routes[0].upstream_protocol = "gemini".into();
    c.routes[0].upstream_url = format!("{}{path}", server.url);
    let mut p = policy();
    p.keys[0].routes = vec![path.into()];
    let g = build(c, p).await;
    let mut r = request_at(
        path,
        json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
        "cachedContent":"cachedContents/other-tenant"}),
    );
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    assert_eq!(g.handle(r).await.status(), 400);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn funded_function_schema_can_use_business_resource_names() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let path = journal();
    let g = build(openai_config(&server.url), funded(path.clone())).await;
    let mut r = call(false);
    let mut input: Value = serde_json::from_slice(
        r.body()
            .clone()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
    )
    .unwrap();
    input["tools"] = json!([{"type":"function","function":{"name":"lookup","parameters":{
        "type":"object","properties":{"file_id":{"type":"string"},"conversation":{"type":"string"}}}}}]);
    *r.body_mut() = Full::new(Bytes::from(serde_json::to_vec(&input).unwrap()));
    let reply = g.handle(r).await;
    assert_eq!(reply.status(), 200);
    drop(reply);
    until(|| g.control().status().accounting.unwrap().settled == 1).await;
    assert_eq!(records(&path)[0]["charge_peta"], "11000000000");
    let _ = g.control().shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn final_sse_usage_survives_terminal_output_hook_failure() {
    struct TerminalHook(bool);
    impl plugin::Module for TerminalHook {
        fn name(&self) -> &str {
            "terminal-failure"
        }
        fn create(&self) -> Box<dyn plugin::Filter> {
            Box::new(Self(self.0))
        }
    }
    impl plugin::Filter for TerminalHook {
        fn needs_request_json(&self) -> bool {
            false
        }
        fn needs_response_json(&self) -> bool {
            false
        }
        fn needs_sse_events(&self) -> bool {
            !self.0
        }
        fn needs_billing(&self) -> bool {
            self.0
        }
        fn on_event(
            &mut self,
            _: &mut plugin::RequestContext,
            event: sse::Event,
        ) -> Result<Vec<sse::Event>> {
            if event.data == "[DONE]" {
                return Err(Error::Plugin("terminal hook failed".into()));
            }
            Ok(vec![event])
        }
        fn on_billing(
            &mut self,
            _: &mut plugin::RequestContext,
            input: billing_sdk::BillingInput<'_>,
        ) -> Result<()> {
            if input.data == b"[DONE]" {
                return Err(Error::Plugin("terminal billing hook failed".into()));
            }
            Ok(())
        }
    }
    let wire = concat!(
        "data: {\"id\":\"c\",\"model\":\"client-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n"
    );
    for billing in [false, true] {
        let server = mock(move |_| async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(full(wire))
                .unwrap()
        })
        .await;
        let path = journal();
        let mut c = openai_config(&server.url);
        c.access = Some(Arc::new(funded(path.clone())));
        c.routes[0].filters = vec!["terminal-failure".into()];
        let mut registry = plugin::Registry::builtins();
        registry
            .register_module(Arc::new(TerminalHook(billing)))
            .unwrap();
        let g = EmbeddedGateway::builder(c)
            .registry(registry)
            .secrets(Arc::new(secrets()))
            .build()
            .await
            .unwrap();
        let mut body = g.handle(call(true)).await.into_body();
        while let Some(frame) = body.frame().await {
            if frame.is_err() {
                break;
            }
        }
        drop(body);
        until(|| g.control().status().accounting.unwrap().pending == 0).await;
        assert_eq!(g.control().status().accounting.unwrap().settled, 1);
        assert_eq!(records(&path)[0]["charge_peta"], "11000000000");
        let _ = g.control().shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn invalid_or_truncated_sse_never_keeps_a_final_charge() {
    let prefix = concat!(
        "data: {\"id\":\"c\",\"model\":\"client-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n"
    );
    for tail in ["", "data: [DONE]\n\ndata: {}\n\n"] {
        let wire = format!("{prefix}{tail}");
        let server = mock(move |_| {
            let wire = wire.clone();
            async move {
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(full(wire))
                    .unwrap()
            }
        })
        .await;
        let path = journal();
        let g = build(openai_config(&server.url), funded(path.clone())).await;
        let mut body = g.handle(call(true)).await.into_body();
        while let Some(frame) = body.frame().await {
            if frame.is_err() {
                break;
            }
        }
        drop(body);
        until(|| g.control().status().accounting.unwrap().pending == 0).await;
        assert_eq!(g.control().status().accounting.unwrap().unknown, 1);
        assert_eq!(records(&path)[0]["outcome"], "unknown");
        assert!(records(&path)[0]["charge_peta"].is_null());
        let _ = g.control().shutdown(Duration::from_secs(1)).await;
    }
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn known_json_usage_survives_inline_and_offloaded_client_encoding_failure() {
    for threshold in [1, 1024 * 1024] {
        let server = mock(|_| async {
            let mut value = response();
            // A plain refusal maps to Messages. Opaque encrypted reasoning cannot.
            value["choices"][0]["message"] = json!({"role":"assistant","content":"answer",
                "reasoning_details":[{"type":"reasoning.encrypted","data":"opaque"}]});
            Response::new(json_body(value))
        })
        .await;
        let path = journal();
        let mut c = openai_config(&server.url);
        c.routes[0].client_protocol = "anthropic".into();
        c.json_offload_threshold_bytes = threshold;
        let g = build(c, funded(path.clone())).await;
        let mut r = request_at(
            "/custom",
            json!({"model":"client-model","messages":[{"role":"user","content":"hi"}],"max_tokens":32}),
        );
        r.headers_mut().insert(
            "authorization",
            format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
        );
        assert_eq!(g.handle(r).await.status(), 502);
        until(|| g.control().status().accounting.unwrap().pending == 0).await;
        assert_eq!(g.control().status().accounting.unwrap().settled, 1);
        assert_eq!(records(&path)[0]["charge_peta"], "11000000000");
        let _ = g.control().shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn request_hooks_cannot_introduce_shared_response_references() {
    struct Inject;
    impl plugin::Module for Inject {
        fn name(&self) -> &str {
            "inject-reference"
        }
        fn create(&self) -> Box<dyn plugin::Filter> {
            Box::new(Self)
        }
    }
    impl plugin::Filter for Inject {
        fn needs_response_json(&self) -> bool {
            false
        }
        fn needs_sse_events(&self) -> bool {
            false
        }
        fn on_request(&mut self, _: &mut plugin::RequestContext, input: &mut Value) -> Result<()> {
            input["previous_response_id"] = json!("other-tenant");
            Ok(())
        }
    }
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut c = openai_config(&server.url);
    c.routes[0].client_protocol = "openai-responses".into();
    c.routes[0].upstream_protocol = "openai-responses".into();
    c.routes[0].filters = vec!["inject-reference".into()];
    c.access = Some(Arc::new(policy()));
    let mut registry = plugin::Registry::builtins();
    registry.register_module(Arc::new(Inject)).unwrap();
    let g = EmbeddedGateway::builder(c)
        .registry(registry)
        .secrets(Arc::new(secrets()))
        .build()
        .await
        .unwrap();
    let mut r = request_at(
        "/custom",
        json!({"model":"client-model","input":"hi","store":false}),
    );
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    assert_eq!(g.handle(r).await.status(), 400);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn confirmed_sse_usage_survives_fused_terminal_encoder_failure() {
    use protocol::{
        Completion, Delta, GenerateRequest, ProtocolAdapter, StreamDecoder, StreamEncoder,
    };
    struct Client;
    struct Encoder(Box<dyn StreamEncoder>);
    impl StreamEncoder for Encoder {
        fn encode(&mut self, delta: Delta) -> Result<Vec<sse::Event>> {
            if matches!(delta, Delta::End) {
                return Err(Error::Plugin("terminal encoding failed".into()));
            }
            self.0.encode(delta)
        }
    }
    impl ProtocolAdapter for Client {
        fn name(&self) -> &str {
            "failing-client"
        }
        fn decode_request(&self, v: Value) -> Result<GenerateRequest> {
            protocol::openai::Adapter.decode_request(v)
        }
        fn encode_request(&self, r: &GenerateRequest) -> Result<Value> {
            protocol::openai::Adapter.encode_request(r)
        }
        fn decode_response(&self, v: Value) -> Result<Completion> {
            protocol::openai::Adapter.decode_response(v)
        }
        fn encode_response(&self, r: &Completion) -> Result<Value> {
            protocol::openai::Adapter.encode_response(r)
        }
        fn stream_decoder(&self, max: usize) -> Box<dyn StreamDecoder> {
            protocol::openai::Adapter.stream_decoder(max)
        }
        fn stream_encoder(&self, model: &str, usage: bool, max: usize) -> Box<dyn StreamEncoder> {
            Box::new(Encoder(
                protocol::openai::Adapter.stream_encoder(model, usage, max),
            ))
        }
    }
    let wire = concat!(
        "data: {\"id\":\"c\",\"model\":\"client-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n"
    );
    let server = mock(move |_| async move {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full(wire))
            .unwrap()
    })
    .await;
    let path = journal();
    let mut c = openai_config(&server.url);
    c.routes[0].client_protocol = "failing-client".into();
    c.access = Some(Arc::new(funded(path.clone())));
    let mut registry = plugin::Registry::builtins();
    registry.register_adapter(Arc::new(Client)).unwrap();
    let g = EmbeddedGateway::builder(c)
        .registry(registry)
        .secrets(Arc::new(secrets()))
        .build()
        .await
        .unwrap();
    let output = text(g.handle(call(true)).await).await;
    assert!(output.contains("event: error"));
    until(|| g.control().status().accounting.unwrap().pending == 0).await;
    assert_eq!(g.control().status().accounting.unwrap().settled, 1);
    assert_eq!(records(&path)[0]["charge_peta"], "11000000000");
    let _ = g.control().shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn funded_reasoning_is_admitted_preserved_and_settled_without_double_counting() {
    let server = mock(|req| async move {
        let wire: Value =
            serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(wire["reasoning_effort"], "high");
        assert_eq!(wire["thinking"]["clear_thinking"], false);
        assert_eq!(wire["messages"][0]["reasoning_content"], "previous thought");
        let mut v = response();
        v["choices"][0]["message"]["reasoning_content"] = json!("model thought");
        // This is a subset of completion_tokens, not additional output usage.
        v["usage"]["completion_tokens_details"] = json!({"reasoning_tokens":1});
        Response::builder()
            .header("content-type", "application/json")
            .body(json_body(v))
            .unwrap()
    })
    .await;
    let path = journal();
    let g = build(openai_config(&server.url), funded(path.clone())).await;
    let mut req = call(false);
    *req.body_mut() = Full::new(Bytes::from(serde_json::to_vec(&json!({"model":"client-model","max_tokens":32,"reasoning_effort":"high","thinking":{"type":"enabled","clear_thinking":false},"messages":[{"role":"assistant","content":"previous answer","reasoning_content":"previous thought"},{"role":"user","content":"next"}]})).unwrap()));
    let response = g.handle(req).await;
    assert_eq!(response.status(), 200);
    let output: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        output["choices"][0]["message"]["reasoning_content"],
        "model thought"
    );
    until(|| g.control().status().accounting.unwrap().settled == 1).await;
    let records = records(&path);
    assert_eq!(records[0]["charge_peta"], "11000000000");
}

#[path = "access/settlement.rs"]
mod settlement;
