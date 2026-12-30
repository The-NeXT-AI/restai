//! Funded end-to-end tests. Inspect actual WAL records rather than estimates.
use super::*;

fn component(meter: &str, amount: &str, max: u64) -> Value {
    json!({"id":meter,"meter":meter,"unit":"token","scope":"request","maxAssets":1,
        "maximum":max.to_string(),"minimum":"0","quantum":"1","rates":[{"amount":amount,"per":"1000000","when":{}}]})
}

fn price(protocol: &str, profile: &str, components: Vec<Value>) -> FundedTariff {
    serde_json::from_value(json!({
        "model":"client-model","protocol":protocol,"max_input_tokens":1024,
        "max_output_tokens":if profile=="embedding"{0}else{32},
        "price":{"version":2,"profile":profile,"currency":"USD","components":components}
    }))
    .unwrap()
}
fn standard() -> FundedTariff {
    price(
        "openai",
        "text-totals",
        vec![
            component("usage.input.tokens", "1", 1024),
            component("usage.output.tokens", "4", 32),
        ],
    )
}
fn itemized(path: &PathBuf, t: FundedTariff) -> AccessConfig {
    let mut p = funded(path.clone());
    let a = p.accounting.as_mut().unwrap();
    a.models.clear();
    a.tariffs.push(t);
    p
}
async fn close(g: &EmbeddedGateway) {
    let status = g
        .control()
        .shutdown(Duration::from_secs(3))
        .await
        .status
        .accounting
        .unwrap();
    assert_eq!(status.pending, 0);
    assert!(status.healthy);
}
async fn try_start(url: &str, p: AccessConfig) -> Result<EmbeddedGateway> {
    let mut c = openai_config(url);
    c.access = Some(Arc::new(p));
    EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(secrets()))
        .build()
        .await
}
#[test]
fn prepaid_model_has_one_price_and_requires_full_coverage() {
    let mut p = funded(journal());
    let a = p.accounting.as_mut().unwrap();
    a.tariffs.push(standard());
    assert!(p.validate().is_err());
    for bad in [
        "cap",
        "protocol",
        "duplicate",
        "grant",
        "currency",
        "unsupported",
    ] {
        let mut candidate = itemized(&journal(), standard());
        let a = candidate.accounting.as_mut().unwrap();
        match bad {
            "cap" => a.tariffs[0].price.components[1].maximum = "31".into(),
            "protocol" => a.tariffs[0].protocol = "typesafe-systemone".into(),
            "duplicate" => a.tariffs.push(standard()),
            "grant" => a.accounts[0].grant_quanta = 1,
            "currency" => a.tariffs[0].price.currency = "CNY".into(),
            _ => a.tariffs[0].price.profile = billing_sdk::rating::Profile::Jev,
        }
        assert!(candidate.validate().is_err(), "{bad}");
    }
}

#[tokio::test]
async fn compatible_price_migration_with_shadow_and_restart_has_one_debit_per_request() {
    let path = journal();
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let v2 = build(openai_config(&server.url), funded(path.clone())).await;
    assert_eq!(v2.handle(call(false)).await.status(), 200);
    close(&v2).await;
    let mut c = openai_config(&server.url);
    c.routes[0].upstream_model = Some("client-model".into());
    c.observability.enabled = true;
    c.observability.usage = true;
    let mut shadow = standard().price;
    shadow.components[0].rates[0].amount = "100".into();
    c.observability.billing =
        serde_json::from_value(json!([{"protocol":"openai","origin":server.url,
        "model":"client-model","sale":shadow,"cost":shadow}]))
        .unwrap();
    let g = build(c, itemized(&path, standard())).await;
    let output = g.handle(call(false)).await;
    assert_eq!(output.status(), 200);
    assert!(text(output).await.contains("hello"));
    close(&g).await;
    let events = records(&path);
    assert_eq!(events.len(), 2);
    assert!(events[0].get("rating").is_none());
    assert_eq!(events[0]["charge_peta"], "11000000000");
    assert_eq!(events[1]["charge_peta"], events[0]["charge_peta"]);
    assert_eq!(events[1]["reserved_quanta"], 1_152_000);
    assert_eq!(events[1]["reserved_tokens"], 1056);
    assert_eq!(events[1]["rating"]["statement"]["amount"], "0.000011");
    assert_eq!(
        events[1]["rating"]["statement"]["lines"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(events[1]["price_version"], 2);
    let mut changed = standard();
    changed.price.components[0].rates[0].amount = "2".into();
    assert!(
        try_start(&server.url, itemized(&path, changed.clone()))
            .await
            .is_err()
    );
    changed.price.version = 3;
    let g = build(openai_config(&server.url), itemized(&path, changed)).await;
    drop(text(g.handle(call(false)).await).await);
    close(&g).await;
    let events = records(&path);
    assert_eq!(events.len(), 3);
    assert_eq!(events[2]["charge_peta"], "14000000000");
}

#[tokio::test]
async fn wrong_deployment_never_dispatches_or_opens_a_second_price() {
    let path = journal();
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut t = standard();
    t.upstream_model = Some("another-provider-model".into());
    let g = build(openai_config(&server.url), itemized(&path, t)).await;
    assert_eq!(g.handle(call(false)).await.status(), 403);
    close(&g).await;
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    assert!(records(&path).is_empty());
}

#[tokio::test]
async fn missing_cache_proof_keeps_the_reservation_and_returns_the_reply() {
    let path = journal();
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let t = price(
        "openai",
        "text-cached",
        vec![
            component("text.input.uncached_tokens", "1", 1024),
            component("text.input.cache_read_tokens", "0.1", 1024),
            component("text.output.tokens", "4", 32),
        ],
    );
    let mut p = itemized(&path, t);
    let a = p.accounting.as_mut().unwrap();
    a.accounts[0].initial_quanta = 1_254_400;
    a.accounts[0].grant_quanta = 1_254_400;
    let g = build(openai_config(&server.url), p.clone()).await;
    assert!(text(g.handle(call(false)).await).await.contains("hello"));
    close(&g).await;
    let events = records(&path);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "unknown");
    assert!(events[0]["charge_peta"].is_null());
    assert!(events[0]["rating"]["statement"].is_null());
    let g = build(openai_config(&server.url), p).await;
    assert_ne!(g.handle(call(false)).await.status(), 200);
    close(&g).await;
    assert_eq!(records(&path).len(), 1);
}

#[tokio::test]
async fn native_embedding_requires_one_text_and_charges_no_output() {
    for (protocol, invalid, valid, reply) in [
        (
            "openai-embeddings",
            json!({"input":["a","b"]}),
            json!({"input":"a"}),
            json!({"data":[],"usage":{"prompt_tokens":21,"total_tokens":21}}),
        ),
        (
            "cohere-embeddings",
            json!({"texts":["a","b"]}),
            json!({"texts":["a"]}),
            json!({"meta":{"billed_units":{"input_tokens":21},"tokens":{"input_tokens":32}}}),
        ),
        (
            "dashscope-embeddings",
            json!({"input":{"contents":[{"image":"x"}]}}),
            json!({"input":{"texts":["a"]}}),
            json!({"usage":{"input_tokens":21,"image_tokens":0}}),
        ),
    ] {
        let path = journal();
        let server = mock(move |_| {
            let reply = reply.clone();
            async move {
                Response::builder()
                    .header("content-type", "application/json")
                    .body(json_body(reply))
                    .unwrap()
            }
        })
        .await;
        let t = price(
            protocol,
            "embedding",
            vec![component("usage.input.tokens", "0.1", 1024)],
        );
        let mut c = openai_config(&server.url);
        c.routes[0].client_protocol = protocol.into();
        c.routes[0].upstream_protocol = protocol.into();
        c.routes[0].upstream_model = Some("client-model".into());
        let g = build(c, itemized(&path, t)).await;
        for (mut input, status) in [(invalid, 400), (valid, 200)] {
            input["model"] = json!("client-model");
            let mut r = request_at("/custom", input);
            r.headers_mut().insert(
                "authorization",
                call(false).headers()["authorization"].clone(),
            );
            let r = g.handle(r).await;
            let code = r.status();
            let body = text(r).await;
            assert_eq!(code, status, "{protocol} {body}");
        }
        close(&g).await;
        let events = records(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0]["charge_peta"], "2100000000",
            "{protocol} {events:?}"
        );
        assert_eq!(events[0]["usage"]["output"], 0);
    }
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn claude_cross_protocol_charges_cache_lifetimes_once_and_replays() {
    let path = journal();
    let server = claude_provider().await;
    let mut c = openai_config(&server.url);
    c.routes[0].upstream_protocol = "anthropic".into();
    let t = price(
        "anthropic",
        "anthropic-ttl",
        cache_lanes(1024, 1024, 1024, [300, 3600]),
    );
    let mut p = itemized(&path, t);
    p.accounting.as_mut().unwrap().accounts[0].grant_quanta = 20_000_000;
    let g = build(c.clone(), p.clone()).await;
    let response = g.handle(call(false)).await;
    assert_eq!(response.status(), 200);
    assert!(text(response).await.contains("hello"));
    close(&g).await;
    let events = records(&path);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["usage"]["input"], 1000);
    assert_eq!(events[0]["charge_peta"], "1260000000000", "{events:?}");
    assert_eq!(
        events[0]["rating"]["statement"]["lines"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    close(&build(c, p).await).await;
    assert_eq!(records(&path).len(), 1);
}

#[tokio::test]
async fn identical_wal_replay_cannot_spend_twice_and_mutated_receipts_fail_closed() {
    let path = journal();
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let mut p = itemized(&path, standard());
    let account = &mut p.accounting.as_mut().unwrap().accounts[0];
    // One full reservation plus exactly one completed 11,000-quanta request.
    account.initial_quanta = 1_163_000;
    account.grant_quanta = 1_152_000;
    let g = build(openai_config(&server.url), p.clone()).await;
    drop(text(g.handle(call(false)).await).await);
    close(&g).await;
    let wal = std::fs::read_to_string(&path).unwrap();
    let mut batch: Value = wal
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|v| v["event"] == "Batch")
        .unwrap();
    batch["id"] = json!(2);
    std::fs::write(&path, format!("{wal}{batch}\n")).unwrap();
    let next = build(openai_config(&server.url), p.clone()).await;
    let r = next.handle(call(false)).await;
    assert_eq!(r.status(), 200);
    drop(text(r).await);
    close(&next).await;

    let conflict = journal();
    batch["records"][0]["charge_peta"] = json!("0");
    std::fs::write(&conflict, format!("{wal}{batch}\n")).unwrap();
    assert!(
        try_start(&server.url, itemized(&conflict, standard()))
            .await
            .is_err()
    );

    let corrupted = journal();
    std::fs::write(
        &corrupted,
        wal.replace("\"charge_peta\":\"11000000000\"", "\"charge_peta\":\"0\""),
    )
    .unwrap();
    assert!(
        try_start(&server.url, itemized(&corrupted, standard()))
            .await
            .is_err()
    );
}
#[tokio::test]
async fn streamed_usage_is_charged_once_and_cancelled_without_proof_remains_unknown() {
    for complete in [true, false] {
        let path = journal();
        let server = mock(move |_| async move {
            let mut wire = String::from("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n");
            if complete {
                wire.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n");
            }
            Response::builder().header("content-type","text/event-stream").body(full(wire)).unwrap()
        }).await;
        let g = build(openai_config(&server.url), itemized(&path, standard())).await;
        let reply = g.handle(call(true)).await;
        if complete {
            drop(text(reply).await);
        } else {
            drop(reply);
        }
        close(&g).await;
        let events = records(&path);
        assert_eq!(events.len(), 1);
        if complete {
            assert_eq!(events[0]["charge_peta"], "11000000000");
        } else {
            assert_eq!(events[0]["outcome"], "unknown");
            assert!(events[0]["charge_peta"].is_null());
        }
    }
}

#[cfg(feature = "protocol-anthropic")]
async fn claude_provider() -> Server {
    mock(|_| async {
        Response::new(json_body(json!({
            "id":"msg","role":"assistant","type":"message","model":"client-model",
            "content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn",
            "usage":{
                "input_tokens":100,"output_tokens":5,"cache_read_input_tokens":600,
                "cache_creation_input_tokens":300,
                "cache_creation":{"ephemeral_5m_input_tokens":200,"ephemeral_1h_input_tokens":100}
            }
        })))
    })
    .await
}

fn cache_lanes(input: u64, read: u64, each_write: u64, ttl: [u64; 2]) -> Vec<Value> {
    let mut write = component("text.input.cache_write_tokens", "2.5", each_write);
    write["scope"] = json!("asset");
    write["maxAssets"] = json!(2);
    write["rates"] = json!([
        {"amount":"2.5","per":"1000000","when":{"ttlSeconds":ttl[0]}},
        {"amount":"4","per":"1000000","when":{"ttlSeconds":ttl[1]}}
    ]);
    vec![
        component("text.input.uncached_tokens", "2", input),
        component("text.input.cache_read_tokens", "0.2", read),
        write,
        component("text.output.tokens", "8", 32),
    ]
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn portal_v3_lost_ack_reuses_the_same_event_and_changed_quote_never_dispatches() {
    use billing_sdk::metering::Plan;
    use std::{
        sync::Mutex,
        time::{SystemTime, UNIX_EPOCH},
    };
    for changed in [false, true] {
        let provider = claude_provider().await;
        let plan: Plan = serde_json::from_value(json!({
            "schema":3,"currency":"USD","components":cache_lanes(100,600,200,[300,3600])
        }))
        .unwrap();
        let model = json!({"model":"client-model","kind":"text","unit":"multi_meter",
            "price_version":"2","pricing":{"currency":"USD"},
            "metering_profile":"text-tokens-v1","metered_plan":plan});
        let batches = Arc::new(Mutex::new(Vec::new()));
        let grants = Arc::new(AtomicUsize::new(0));
        let received = batches.clone();
        let requests = grants.clone();
        let endpoint = mock(move |req| {
            let batches = received.clone();
            let grants = requests.clone();
            let mut model = model.clone();
            let plan = plan.clone();
            async move {
                let path = req.uri().path().to_owned();
                let body = req.into_body().collect().await.unwrap().to_bytes();
                let reply = match path.as_str() {
                    "/api/billing/gateway/resolve" => json!({
                        "key_id":"7","tenant_id":"1","account_id":"42","currency":"USD",
                        "version":1,"routes":["/custom"],"models":[model],"valid_for_ms":5000
                    }),
                    "/api/billing/gateway/grants" => {
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(request["metered_model"]["price_version"], "2");
                        grants.fetch_add(1, Ordering::SeqCst);
                        if changed {
                            model["price_version"] = json!("3");
                        }
                        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                        json!({"grant_id":"grant-1","account_id":"42","key_id":"7",
                            "money_peta":plan.upper_bound().unwrap().to_string(),
                            "tokens":plan.token_bound().unwrap().to_string(),
                            "meter_budget":plan.budget().unwrap(),
                            "expires_at_ms":now.as_millis() as u64+60000,"models":[model]})
                    }
                    "/api/billing/gateway/settle" => {
                        let mut log = batches.lock().unwrap();
                        log.push(serde_json::from_slice::<Value>(&body).unwrap());
                        if log.len() == 1 {
                            // The central ledger accepted the debit but the ACK was lost.
                            return Response::builder().status(503).body(full("retry")).unwrap();
                        }
                        json!({"accepted":0,"duplicates":1})
                    }
                    "/api/billing/gateway/returns" => json!({"returned":true}),
                    "/api/billing/gateway/changes" => json!({"events":[],"cursor":"0"}),
                    _ => panic!("unexpected path {path}"),
                };
                Response::new(json_body(reply))
            }
        })
        .await;
        let mut config = openai_config(&provider.url);
        config.routes[0].upstream_protocol = "anthropic".into();
        config.portal = Some(Arc::new(portal::PortalConfig {
            url: endpoint.url.clone(),
            journal: journal(),
            durable_request: true,
            ..Default::default()
        }));
        let g = EmbeddedGateway::builder(config)
            .registry(plugin::Registry::builtins())
            .secrets(Arc::new(MapSecrets(HashMap::from([(
                "RESTAI_PORTAL_TOKEN".into(),
                "mock-service-token-for-billing-tests".into(),
            )]))))
            .build()
            .await
            .unwrap();
        let reply = g.handle(call(false)).await;
        let status = reply.status();
        let body = text(reply).await;
        if changed {
            assert!(!status.is_success(), "{body}");
            assert_eq!(provider.accepted.load(Ordering::SeqCst), 0);
        } else {
            assert_eq!(status, 200, "{body}");
            until(|| batches.lock().unwrap().len() >= 2).await;
        }
        g.control().shutdown(Duration::from_secs(5)).await;
        assert_eq!(grants.load(Ordering::SeqCst), 1);
        let log = batches.lock().unwrap();
        if changed {
            assert!(log.is_empty());
            continue;
        }
        assert_eq!(log.len(), 2);
        assert_eq!(log[0], log[1]);
        assert_eq!(log[0]["records"].as_array().unwrap().len(), 1);
        let record = &log[0]["records"][0];
        assert!(record["event_id"].is_string());
        assert_eq!(record["outcome"], "FINAL");
        assert_eq!(record["reserved_tokens"], "1132");
        assert_eq!(record["charge_peta"], "1260000000000");
        assert_eq!(record["measurements"].as_array().unwrap().len(), 5);
        assert!(record["input_tokens"].is_null());
    }
}

#[tokio::test]
async fn competing_requests_share_one_hold_and_subquantum_lines_round_once() {
    let path = journal();
    let mut t = standard();
    // 1 peta per token. Five tokens across two lines use one account quantum.
    for component in &mut t.price.components {
        component.rates[0].amount = "0.000000001".into();
    }
    let mut p = itemized(&path, t);
    p.tenants[0].max_inflight = 2;
    let account = &mut p.accounting.as_mut().unwrap().accounts[0];
    account.initial_quanta = 1;
    account.grant_quanta = 1;
    let calls = Arc::new(AtomicUsize::new(0));
    let accepted = calls.clone();
    let provider = mock(move |_| {
        accepted.fetch_add(1, Ordering::SeqCst);
        async { Response::new(json_body(response())) }
    })
    .await;
    let g = build(openai_config(&provider.url), p.clone()).await;
    let (a, b) = tokio::join!(g.handle(call(false)), g.handle(call(false)));
    assert_ne!(a.status().is_success(), b.status().is_success());
    drop(text(a).await);
    drop(text(b).await);
    close(&g).await;
    let events = records(&path);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["reserved_quanta"], 1);
    assert_eq!(events[0]["charge_peta"], "5");
    let g = build(openai_config(&provider.url), p).await;
    assert!(!g.handle(call(false)).await.status().is_success());
    close(&g).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn responses_cache_ttls_bill_reasoning_once_within_the_output() {
    let path = journal();
    let server = mock(|_| async {
        Response::new(json_body(json!({
            "id":"resp_1","object":"response","status":"completed","model":"client-model",
            "output":[],"usage":{
                "input_tokens":1000,"input_tokens_details":{"cached_tokens":600,"cache_write_tokens":300,
                "cache_write_tokens_details":{"ttl_30m_tokens":200,"ttl_12h_tokens":100}},
                "output_tokens":5,"output_tokens_details":{"reasoning_tokens":3},"total_tokens":1005
            }
        })))
    }).await;
    let mut config = openai_config(&server.url);
    config.routes[0].client_protocol = "openai-responses".into();
    config.routes[0].upstream_protocol = "openai-responses".into();
    let t = price(
        "openai-responses",
        "responses-ttl",
        cache_lanes(1024, 1024, 1024, [1800, 43200]),
    );
    let mut p = itemized(&path, t);
    p.accounting.as_mut().unwrap().accounts[0].grant_quanta = 20_000_000;
    let g = build(config, p).await;
    let mut request = request_at(
        "/custom",
        json!({
            "model":"client-model","input":"hi","store":false,"max_output_tokens":32
        }),
    );
    request.headers_mut().insert(
        "authorization",
        call(false).headers()["authorization"].clone(),
    );
    let r = g.handle(request).await;
    let status = r.status();
    let body = text(r).await;
    assert_eq!(status, 200, "{body}");
    close(&g).await;
    let events = records(&path);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["charge_peta"], "1260000000000", "{events:?}");
}

#[tokio::test]
async fn deepseek_hit_and_miss_must_sum_to_provider_input_before_debit() {
    for (miss, amount) in [(30, json!("154000000000")), (29, Value::Null)] {
        let path = journal();
        let provider = mock(move |_| async move {
            let mut reply = response();
            reply["usage"] = json!({"prompt_tokens":100,"completion_tokens":10,
                "total_tokens":110,"prompt_cache_hit_tokens":70,"prompt_cache_miss_tokens":miss});
            Response::new(json_body(reply))
        })
        .await;
        let t = price(
            "openai",
            "deepseek",
            vec![
                component("text.input.uncached_tokens", "2", 1024),
                component("text.input.cache_read_tokens", "0.2", 1024),
                component("text.output.tokens", "8", 32),
            ],
        );
        let p = itemized(&path, t);
        let c = openai_config(&provider.url);
        let g = build(c.clone(), p.clone()).await;
        drop(text(g.handle(call(false)).await).await);
        close(&g).await;
        let events = records(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["charge_peta"], amount, "{events:?}");
        assert_eq!(
            events[0]["outcome"],
            if miss == 30 { "final" } else { "unknown" }
        );
        close(&build(c, p).await).await;
    }
}

#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn gemini_includes_tool_and_thinking_usage_once_in_the_wallet() {
    let path = journal();
    let provider = mock(|_| async {
        Response::new(json_body(json!({
            "responseId":"g","modelVersion":"client-model",
            "candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"hello"}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,
                "thoughtsTokenCount":1,"toolUsePromptTokenCount":1,"totalTokenCount":7}
        })))
    }).await;
    let mut c = openai_config(&provider.url);
    c.routes[0].upstream_protocol = "gemini".into();
    c.routes[0].upstream_url = format!(
        "{}/v1beta/models/client-model:generateContent",
        provider.url
    );
    let mut t = standard();
    t.protocol = "gemini".into();
    let g = build(c, itemized(&path, t)).await;
    let reply = g.handle(call(false)).await;
    let status = reply.status();
    let body = text(reply).await;
    assert_eq!(status, 200, "{body}");
    close(&g).await;
    let events = records(&path);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["charge_peta"], "16000000000", "{events:?}");
}

#[cfg(any(feature = "protocol-typesafe", feature = "protocol-cloudflare"))]
#[path = "decisions.rs"]
mod decisions;

#[tokio::test]
async fn contradictory_total_cannot_charge_even_without_reconciliation() {
    let server = mock(|_| async {
        let mut v = response();
        v["usage"]["total_tokens"] = json!(999);
        Response::new(json_body(v))
    })
    .await;
    let path = journal();
    let g = build(openai_config(&server.url), funded(path.clone())).await;
    let r = g.handle(call(false)).await;
    assert_eq!(r.status(), 200);
    drop(text(r).await);
    close(&g).await;
    let events = records(&path);
    assert_eq!(events[0]["outcome"], "unknown");
    assert!(events[0]["charge_peta"].is_null());
}

#[tokio::test]
async fn legacy_price_edits_require_a_new_version_without_corrupting_the_journal() {
    let server = mock(|_| async { Response::new(json_body(response())) }).await;
    let path = journal();
    let mut p = funded(path.clone());
    let g = build(openai_config(&server.url), p.clone()).await;
    drop(text(g.handle(call(false)).await).await);
    close(&g).await;
    let before = std::fs::read(&path).unwrap();
    p.accounting.as_mut().unwrap().models[0]
        .pricing
        .input_per_million = Some("2".into());
    assert!(try_start(&server.url, p.clone()).await.is_err());
    assert_eq!(before, std::fs::read(&path).unwrap());
    p.accounting.as_mut().unwrap().models[0].price_version = 2;
    close(&build(openai_config(&server.url), p).await).await;
}

#[tokio::test]
async fn released_tokens_can_fund_the_next_request_before_restart() {
    let server = mock(|_| async {
        let mut v = response();
        v.as_object_mut().unwrap().remove("usage");
        Response::new(json_body(v))
    })
    .await;
    let path = journal();
    let proof = path.with_extension("proof");
    let mut p = itemized(&path, standard());
    let a = p.accounting.as_mut().unwrap();
    a.reconciliation_file = Some(proof.clone());
    a.accounts[0].daily_tokens = Some(1056);
    a.credit_block_requests = 1;
    let g = build(openai_config(&server.url), p.clone()).await;
    drop(text(g.handle(call(false)).await).await);
    until(|| g.control().status().accounting.unwrap().unknown == 1).await;
    let event = records(&path).remove(0);
    let boot: [u8; 16] = serde_json::from_value(event["boot"].clone()).unwrap();
    let receipt = json!([{
        "event_id":format!("{:032x}:{}",u128::from_be_bytes(boot),event["sequence"]),
        "receipt_id":"free","account_id":42,"grant_id":event["grant_id"],"model":"client-model",
        "currency":"USD","price_version":2,"result":{"outcome":"NO_CHARGE"}
    }]);
    std::fs::write(&proof, receipt.to_string()).unwrap();
    until(|| g.control().status().accounting.unwrap().unknown == 0).await;
    let next = g.handle(call(false)).await;
    assert_eq!(next.status(), 200);
    drop(text(next).await);
    close(&g).await;
    let g = build(openai_config(&server.url), p).await;
    assert_eq!(g.control().status().accounting.unwrap().unknown, 1);
    assert_ne!(g.handle(call(false)).await.status(), 200);
    close(&g).await;
    let events = records(&path);
    assert_eq!(events.len(), 2);
    assert_ne!(events[0]["grant_id"], events[1]["grant_id"]);
    for line in std::fs::read_to_string(&path).unwrap().lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        if entry["event"] == "Topup" {
            assert_eq!(entry["tokens"].as_u64().unwrap_or(0), 0);
        }
    }
    std::fs::remove_file(proof).unwrap();
}

#[tokio::test]
async fn portal_v2_contradictory_totals_remain_unknown() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let upstream = mock(|_| async {
        let mut v = response();
        v["usage"]["total_tokens"] = json!(999);
        Response::new(json_body(v))
    })
    .await;
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = log.clone();
    let server = mock(move |req| {
        let sink = sink.clone();
        async move {
            let path = req.uri().path().to_owned();
            let model = json!({
                "model":"client-model","price_version":"1","max_input_tokens":1024,
                "max_output_tokens":32,
                "pricing":{"currency":"USD","input_per_million":"1","output_per_million":"4"}
            });
            let reply = match path.as_str() {
                "/api/billing/gateway/resolve" => json!({
                    "key_id":"7","tenant_id":"1","account_id":"42","currency":"USD",
                    "version":1,"routes":["/custom"],"models":[model],"valid_for_ms":5000
                }),
                "/api/billing/gateway/changes" => json!({"events":[],"cursor":"0"}),
                "/api/billing/gateway/grants" => {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                    json!({
                        "grant_id":"grant-1","key_id":"7","account_id":"42",
                        "money_peta":"1000000000000000","tokens":"1000000",
                        "expires_at_ms":now.as_millis() as u64 + 60000,"models":[model]
                    })
                }
                "/api/billing/gateway/settle" => {
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let batch: Value = serde_json::from_slice(&body).unwrap();
                    sink.lock().unwrap().push(batch);
                    json!({"accepted":1,"duplicates":0})
                }
                "/api/billing/gateway/returns" => json!({"returned":true}),
                _ => panic!("unexpected path {path}"),
            };
            Response::new(json_body(reply))
        }
    })
    .await;
    let mut cfg = openai_config(&upstream.url);
    cfg.portal = Some(Arc::new(portal::PortalConfig {
        url: server.url.clone(),
        journal: journal(),
        durable_request: true,
        ..Default::default()
    }));
    let g = EmbeddedGateway::builder(cfg)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "RESTAI_PORTAL_TOKEN".into(),
            "mock-service-token-for-billing-tests".into(),
        )]))))
        .build()
        .await
        .unwrap();
    let r = g.handle(call(false)).await;
    let status = r.status();
    let body = text(r).await;
    assert_eq!(status, 200, "{body}");
    until(|| !log.lock().unwrap().is_empty()).await;
    g.control().shutdown(Duration::from_secs(3)).await;
    let log = log.lock().unwrap();
    let e = &log[0]["records"][0];
    assert_eq!(e["outcome"], "UNKNOWN", "{e}");
    assert!(e["charge_peta"].is_null());
}
