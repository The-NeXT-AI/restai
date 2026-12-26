use super::*;
use crate::{
    access::*,
    billing::speech::{Pricing, Unit},
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
static TEMP: AtomicUsize = AtomicUsize::new(0);
struct Journal(PathBuf);
impl Journal {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "restai-speech-billing-{}-{}.jsonl",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
        )))
    }
}
impl Drop for Journal {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn funded_config(url: &str, asr: bool, path: &std::path::Path) -> GatewayConfig {
    let mut c = config(url, asr);
    let mut access = access_policy("fixed-vendor-model");
    access.tenants[0].account_id = Some(42);
    access.accounting = Some(AccountingConfig {
        reconciliation_file: None,
        prewarm_accounts: vec![42],
        journal: path.into(),
        accounts: vec![AccountConfig {
            id: 42,
            currency: "CNY".into(),
            initial_quanta: 1_000_000_000,
            grant_quanta: 500_000_000,
            daily_spend_quanta: None,
            monthly_spend_quanta: None,
            daily_tokens: Some(1000),
            monthly_tokens: None,
        }],
        models: vec![],
        video_models: vec![],
        speech_models: vec![SpeechModelConfig {
            tariff: None,
            route: "/speech".into(),
            pricing: Pricing {
                model: "fixed-vendor-model".into(),
                unit: if asr { Unit::Seconds } else { Unit::Characters },
                currency: "CNY".into(),
                price_version: 7,
                per_unit: "0.001".into(),
                max_units: 100,
                billing_increment: 1,
                minimum_units: 0,
            },
        }],
        tariffs: Vec::new(),
        max_video_tasks: 10,
        max_pending: 32,
        batch_records: 16,
        flush_interval_ms: 1,
        credit_block_requests: 1,
    });
    c.access = Some(Arc::new(access));
    c
}
async fn build_funded(c: GatewayConfig) -> EmbeddedGateway {
    try_build(c).await.unwrap()
}
async fn try_build(c: GatewayConfig) -> Result<EmbeddedGateway> {
    EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([
            ("PROVIDER_KEY".into(), "vendor-secret".into()),
            ("pepper".into(), "p".repeat(32)),
            ("client".into(), "a".repeat(64)),
        ]))))
        .build()
        .await
}
fn authorized() -> Request<Full<Bytes>> {
    let mut r = request();
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 1.{}", "a".repeat(64)).parse().unwrap(),
    );
    r
}
fn asr_request() -> Request<Full<Bytes>> {
    audio_request(4)
}
fn audio_request(length: usize) -> Request<Full<Bytes>> {
    let mut b =
        b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.pcm\"\r\n\r\n"
            .to_vec();
    b.extend(std::iter::repeat_n(0, length));
    b.extend_from_slice(b"\r\n--b\r\nContent-Disposition: form-data; name=\"audio_format\"\r\n\r\npcm\r\n--b\r\nContent-Disposition: form-data; name=\"sample_rate\"\r\n\r\n16000\r\n--b--\r\n");
    Request::post("/speech")
        .header("content-type", "multipart/form-data; boundary=b")
        .header("authorization", format!("Bearer 1.{}", "a".repeat(64)))
        .body(Full::new(Bytes::from(b)))
        .unwrap()
}
async fn record(g: &EmbeddedGateway, journal: &Journal) -> Value {
    timeout(Duration::from_secs(4), async {
        loop {
            if g.control()
                .status()
                .accounting
                .as_ref()
                .is_some_and(|a| a.pending == 0)
            {
                let text = std::fs::read_to_string(&journal.0).unwrap();
                for line in text.lines().rev() {
                    let v: Value = serde_json::from_str(line).unwrap();
                    if v["event"] == "Batch" {
                        for r in v["records"].as_array().unwrap().iter().rev() {
                            if r["speech"].is_object() {
                                return r.clone();
                            }
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap()
}
async fn stop(g: &EmbeddedGateway) {
    let report = g.control().shutdown(Duration::from_secs(3)).await;
    assert!(report.status.native_idle(), "{:?}", report.status);
}
async fn finish_tts(ws: &mut Ws, id: &str, units: Value) {
    ws.send(Message::Binary(Bytes::from_static(&[0, 1, 2, 3])))
        .await
        .unwrap();
    let mut v = event(id, "task-finished");
    v["payload"]["usage"] = json!({"characters":units});
    send(ws, v).await;
    let _ = ws.next().await;
}
fn assert_final(r: &Value, units: u64) {
    assert_eq!(r["outcome"], "final");
    assert_eq!(
        r["charge_peta"],
        (u128::from(units) * 1_000_000_000_000).to_string()
    );
    assert_eq!(r["speech"]["usage"]["final_units"], units);
    assert_eq!(r["speech"]["usage"]["complete"], true);
    assert_eq!(r["price_version"], 7);
    assert_eq!(r["reserved_tokens"], 0);
    assert!(r["usage"]["input"].is_null());
    assert!(r["usage"]["output"].is_null());
}
#[tokio::test]
async fn funded_tts_settles_only_terminal_cumulative_characters() {
    let j = Journal::new();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        for n in [3, 3, 5] {
            let mut v = event(&id, "result-generated");
            v["payload"] = json!({"output":{"type":"sentence-end"},"usage":{"characters":n}});
            send(&mut ws, v).await;
        }
        finish_tts(&mut ws, &id, json!(7)).await;
    })
    .await;
    let g = build_funded(funded_config(&url, false, &j.0)).await;
    let r = g.handle(authorized()).await;
    assert_eq!(r.status(), 200);
    drop(body(r).await);
    let r = record(&g, &j).await;
    assert_final(&r, 7);
    vendor.await.unwrap();
    stop(&g).await;
    let wal = std::fs::read_to_string(&j.0).unwrap();
    assert!(!wal.contains("vendor-secret"));
    assert!(!wal.contains("hello"));
    assert!(!wal.contains("client-cookie"));
}
#[tokio::test]
async fn funded_asr_uses_final_post_input_supplier_duration_not_audio_bytes() {
    let j = Journal::new();
    let (url,vendor)=mock(|mut ws|async move {let id=start(&mut ws,true).await;let _=next(&mut ws).await;
        let mut v=event(&id,"result-generated");v["payload"]=json!({"output":{"sentence":{"begin_time":0,"text":"hello","sentence_end":true}},"usage":{"duration":3}});send(&mut ws,v.clone()).await;
        assert_eq!(json(&mut ws).await["header"]["action"],"finish-task");v["payload"]["usage"]["duration"]=json!(5);send(&mut ws,v).await;send(&mut ws,event(&id,"task-finished")).await;let _=ws.next().await;
    }).await;
    let g = build_funded(funded_config(&url, true, &j.0)).await;
    let r = g.handle(asr_request()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(r).await).unwrap(),
        json!({"text":"hello"})
    );
    assert_final(&record(&g, &j).await, 5);
    vendor.await.unwrap();
    stop(&g).await;
}
#[tokio::test]
async fn funded_asr_accepts_partial_and_heartbeat_usage_but_settles_only_final_evidence() {
    for final_evidence in [false, true] {
        let j = Journal::new();
        let (url, vendor) = mock(move |mut ws| async move {
            let id = start(&mut ws, true).await;
            let _ = next(&mut ws).await;
            let mut partial = event(&id, "result-generated");
            partial["payload"] = json!({
                "output":{"sentence":{"begin_time":0,"text":"","sentence_end":false}},
                "usage":{"duration":1}
            });
            send(&mut ws, partial.clone()).await;
            assert_eq!(json(&mut ws).await["header"]["action"], "finish-task");
            let mut heartbeat = event(&id, "result-generated");
            heartbeat["payload"] =
                json!({"output":{"sentence":{"heartbeat":true}},"usage":{"duration":3}});
            send(&mut ws, heartbeat).await;
            partial["payload"]["usage"]["duration"] = json!(4);
            send(&mut ws, partial.clone()).await;
            if final_evidence {
                partial["payload"]["output"]["sentence"]["text"] = json!("hello");
                partial["payload"]["output"]["sentence"]["sentence_end"] = json!(true);
                partial["payload"]["usage"]["duration"] = json!(5);
                send(&mut ws, partial).await;
            }
            send(&mut ws, event(&id, "task-finished")).await;
            let _ = ws.next().await;
        })
        .await;
        let g = build_funded(funded_config(&url, true, &j.0)).await;
        let response = g.handle(asr_request()).await;
        assert_eq!(response.status(), if final_evidence { 200 } else { 502 });
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        let r = record(&g, &j).await;
        if final_evidence {
            assert_eq!(value, json!({"text":"hello"}));
            assert_final(&r, 5);
        } else {
            assert_eq!(value["error"]["message"], "speech_missing_final_usage");
            assert_eq!(r["outcome"], "unknown");
            assert!(r["charge_peta"].is_null());
            assert!(r["speech"]["usage"]["final_units"].is_null());
        }
        vendor.await.unwrap();
        stop(&g).await;
    }
}
#[tokio::test]
async fn funded_asr_fractional_second_lower_bound_preserves_supplier_evidence_and_holds() {
    for (bytes, duration, floor, succeeds) in [
        (80000, 2, 2, true),  // 2.5s input, 2 supplier seconds
        (64000, 1, 2, false), // exact 2s input cannot be covered by 1s
        (80000, 1, 2, false), // 2.5s input cannot be covered by 1s
    ] {
        let j = Journal::new();
        let (url, vendor) = mock(move |mut ws| async move {
            let id = start(&mut ws, true).await;
            let mut received = 0;
            loop {
                match next(&mut ws).await {
                    Message::Binary(chunk) => received += chunk.len(),
                    Message::Text(command) => {
                        let value: Value = serde_json::from_str(&command).unwrap();
                        assert_eq!(value["header"]["action"], "finish-task");
                        break;
                    }
                    other => panic!("unexpected client frame: {other:?}"),
                }
            }
            assert_eq!(received, bytes);
            let mut result = event(&id, "result-generated");
            result["payload"] = json!({
                "output":{"sentence":{"begin_time":0,"text":"hello","sentence_end":true}},
                "usage":{"duration":duration}
            });
            send(&mut ws, result).await;
            send(&mut ws, event(&id, "task-finished")).await;
            let _ = ws.next().await;
        })
        .await;
        let g = build_funded(funded_config(&url, true, &j.0)).await;
        let response = g.handle(audio_request(bytes)).await;
        assert_eq!(response.status(), if succeeds { 200 } else { 502 });
        drop(body(response).await);
        let r = record(&g, &j).await;
        assert_eq!(r["speech"]["usage"]["coverage_floor"], floor);
        assert_eq!(r["speech"]["usage"]["observed_units"], duration);
        if succeeds {
            assert_final(&r, duration);
        } else {
            assert_eq!(r["outcome"], "unknown");
            assert!(r["charge_peta"].is_null());
            assert!(r["reserved_quanta"].as_u64().unwrap() > 0);
        }
        vendor.await.unwrap();
        stop(&g).await;
    }
}
#[tokio::test]
async fn fractional_input_still_uses_ceil_for_funded_admission_before_dialing() {
    let j = Journal::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let mut c = funded_config(&url, true, &j.0);
    Arc::make_mut(c.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .speech_models[0]
        .pricing
        .max_units = 1;
    let g = build_funded(c).await;
    let response = g.handle(audio_request(32002)).await; // 1s + one sample
    assert_eq!(response.status(), 413);
    drop(body(response).await);
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    stop(&g).await;
}
#[tokio::test]
async fn missing_tts_terminal_usage_retains_unknown_hold_instead_of_zero_charge() {
    let j = Journal::new();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        let mut v = event(&id, "result-generated");
        v["payload"] = json!({"output":{"type":"sentence-end"},"usage":{"characters":5}});
        send(&mut ws, v).await;
        ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
            .await
            .unwrap();
        send(&mut ws, event(&id, "task-finished")).await;
        let _ = ws.next().await;
    })
    .await;
    let g = build_funded(funded_config(&url, false, &j.0)).await;
    let response = g.handle(authorized()).await;
    assert_eq!(response.status(), 502);
    let value: Value = serde_json::from_slice(&body(response).await).unwrap();
    assert_eq!(value["error"]["message"], "speech_missing_final_usage");
    let r = record(&g, &j).await;
    assert_eq!(r["outcome"], "unknown");
    assert!(r["charge_peta"].is_null());
    assert_eq!(r["reserved_quanta"], 100_000_000);
    assert_eq!(r["speech"]["usage"]["observed_units"], 5);
    vendor.await.unwrap();
    stop(&g).await;
}
#[tokio::test]
async fn early_asr_snapshot_is_not_final_even_with_normal_task_finished() {
    let j = Journal::new();
    let (url,vendor)=mock(|mut ws|async move {let id=start(&mut ws,true).await;let _=next(&mut ws).await;
        let mut v=event(&id,"result-generated");v["payload"]=json!({"output":{"sentence":{"begin_time":0,"text":"hi","sentence_end":true}},"usage":{"duration":5}});send(&mut ws,v).await;
        while json_or_binary(&mut ws).await != "finish-task" {}send(&mut ws,event(&id,"task-finished")).await;let _=ws.next().await;
    }).await;
    let g = build_funded(funded_config(&url, true, &j.0)).await;
    assert_eq!(g.handle(audio_request(6400)).await.status(), 502);
    assert_eq!(record(&g, &j).await["outcome"], "unknown");
    vendor.await.unwrap();
    stop(&g).await;
}
#[tokio::test]
async fn invalid_or_over_bound_or_regressed_usage_never_settles() {
    for units in [
        json!(-1),
        json!(1.5),
        json!("7"),
        json!(null),
        json!(101),
        json!(4),
    ] {
        let j = Journal::new();
        let (url, vendor) = mock(move |mut ws| async move {
            let id = start(&mut ws, false).await;
            tts_input(&mut ws, &id).await;
            let mut v = event(&id, "result-generated");
            v["payload"] = json!({"output":{"type":"sentence-end"},"usage":{"characters":5}});
            send(&mut ws, v).await;
            finish_tts(&mut ws, &id, units).await;
        })
        .await;
        let g = build_funded(funded_config(&url, false, &j.0)).await;
        assert_eq!(g.handle(authorized()).await.status(), 502);
        let r = record(&g, &j).await;
        assert_eq!(r["outcome"], "unknown");
        assert!(r["charge_peta"].is_null());
        vendor.await.unwrap();
        stop(&g).await;
    }
}
#[tokio::test]
async fn handshake_failure_is_unsent_and_can_refund_without_supplier_dispatch() {
    let j = Journal::new();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", l.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = l.accept().await.unwrap();
        drop(socket);
    });
    let g = build_funded(funded_config(&url, false, &j.0)).await;
    assert_eq!(g.handle(authorized()).await.status(), 502);
    let r = record(&g, &j).await;
    assert_eq!(r["outcome"], "unsent");
    assert!(r["charge_peta"].is_null());
    server.await.unwrap();
    stop(&g).await;
    assert_eq!(frozen(&j), 0);
}
#[tokio::test]
async fn abort_before_terminal_leaves_unknown_but_discarding_known_output_keeps_final_cost() {
    let j = Journal::new();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (url, vendor) = mock(move |mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ready_tx.send(()).unwrap();
        let _ = ws.next().await;
    })
    .await;
    let g = build_funded(funded_config(&url, false, &j.0)).await;
    let copy = g.clone();
    let h = tokio::spawn(async move { copy.handle(authorized()).await });
    ready_rx.await.unwrap();
    h.abort();
    let _ = h.await;
    assert_eq!(record(&g, &j).await["outcome"], "unknown");
    vendor.await.unwrap();
    stop(&g).await;
    let j = Journal::new();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        finish_tts(&mut ws, &id, json!(7)).await;
    })
    .await;
    let g = build_funded(funded_config(&url, false, &j.0)).await;
    let out = g.handle(authorized()).await;
    assert_eq!(out.status(), 200);
    drop(out);
    assert_final(&record(&g, &j).await, 7);
    vendor.await.unwrap();
    stop(&g).await;
}
#[tokio::test]
async fn json_encoding_failure_after_trusted_final_does_not_revoke_known_charge() {
    let j = Journal::new();
    let (url,vendor)=mock(|mut ws|async move {let id=start(&mut ws,true).await;let _=next(&mut ws).await;let _=json(&mut ws).await;
        let mut v=event(&id,"result-generated");v["payload"]=json!({"output":{"sentence":{"begin_time":0,"text":"\0".repeat(744),"sentence_end":true}},"usage":{"duration":5}});send(&mut ws,v).await;send(&mut ws,event(&id,"task-finished")).await;let _=ws.next().await;
    }).await;
    let mut c = funded_config(&url, true, &j.0);
    c.max_response_bytes = 1000;
    let g = build_funded(c).await;
    assert_eq!(g.handle(asr_request()).await.status(), 502);
    assert_final(&record(&g, &j).await, 5);
    vendor.await.unwrap();
    stop(&g).await;
}

async fn json_or_binary(ws: &mut Ws) -> String {
    let frame = next(ws).await;
    if frame.is_binary() {
        return String::new();
    }
    serde_json::from_slice::<Value>(&frame.into_data()).unwrap()["header"]["action"]
        .as_str()
        .unwrap()
        .into()
}
fn frozen(j: &Journal) -> u64 {
    let mut grants = 0;
    let mut returns = 0;
    for line in std::fs::read_to_string(&j.0).unwrap().lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        match v["event"].as_str() {
            Some("Grant") => grants += v["money"].as_u64().unwrap(),
            Some("Return") => returns += v["money"].as_u64().unwrap(),
            _ => {}
        }
    }
    grants - returns
}
#[tokio::test]
async fn settled_charge_and_unknown_hold_survive_restart_and_tampered_charge_is_rejected() {
    let j = Journal::new();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        finish_tts(&mut ws, &id, json!(7)).await;
    })
    .await;
    let c = funded_config(&url, false, &j.0);
    let g = build_funded(c.clone()).await;
    drop(body(g.handle(authorized()).await).await);
    assert_final(&record(&g, &j).await, 7);
    vendor.await.unwrap();
    stop(&g).await;
    assert_eq!(frozen(&j), 7_000_000);
    let g = build_funded(c.clone()).await;
    stop(&g).await;
    assert_eq!(frozen(&j), 7_000_000);
    let original = std::fs::read_to_string(&j.0).unwrap();
    for field in [
        "charge_peta",
        "pricing",
        "speech",
        "reserved_tokens",
        "price_version",
    ] {
        let lines: Vec<String> = original
            .lines()
            .map(|line| {
                let mut v: Value = serde_json::from_str(line).unwrap();
                if v["event"] == "Batch" {
                    for r in v["records"].as_array_mut().unwrap() {
                        if r["speech"].is_object() {
                            match field {
                                "charge_peta" => r["charge_peta"] = json!("1"),
                                "pricing" => {
                                    r["speech"]["policy"]["pricing"]["per_unit"] = json!("0")
                                }
                                "speech" => {
                                    r.as_object_mut().unwrap().remove("speech");
                                }
                                "reserved_tokens" => r["reserved_tokens"] = json!(1),
                                "price_version" => r["price_version"] = json!(8),
                                _ => unreachable!(),
                            }
                        }
                    }
                }
                serde_json::to_string(&v).unwrap()
            })
            .collect();
        std::fs::write(&j.0, lines.join("\n") + "\n").unwrap();
        assert!(try_build(c.clone()).await.is_err(), "{field}");
    }
    std::fs::write(&j.0, original).unwrap();
    let j = Journal::new();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.close(None).await.unwrap();
    })
    .await;
    let c = funded_config(&url, false, &j.0);
    let g = build_funded(c.clone()).await;
    assert_eq!(g.handle(authorized()).await.status(), 502);
    assert_eq!(record(&g, &j).await["outcome"], "unknown");
    vendor.await.unwrap();
    stop(&g).await;
    assert_eq!(frozen(&j), 100_000_000);
    let g = build_funded(c).await;
    stop(&g).await;
    assert_eq!(frozen(&j), 100_000_000);
}
#[tokio::test]
async fn two_requests_cannot_duplicate_one_account_balance() {
    let j = Journal::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let (url, vendor) = mock(move |mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        tx.send(()).unwrap();
        done_rx.await.unwrap();
        finish_tts(&mut ws, &id, json!(7)).await;
    })
    .await;
    let mut c = funded_config(&url, false, &j.0);
    let a = &mut Arc::make_mut(c.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .accounts[0];
    a.initial_quanta = 100_000_000;
    a.grant_quanta = 100_000_000;
    let g = build_funded(c).await;
    let copy = g.clone();
    let first = tokio::spawn(async move { copy.handle(authorized()).await });
    rx.await.unwrap();
    let second = g.handle(authorized()).await;
    assert!(!second.status().is_success());
    drop(second);
    done_tx.send(()).unwrap();
    assert_eq!(first.await.unwrap().status(), 200);
    assert_final(&record(&g, &j).await, 7);
    vendor.await.unwrap();
    stop(&g).await;
    assert_eq!(frozen(&j), 7_000_000);
}
#[tokio::test]
async fn speech_does_not_spend_or_require_fabricated_token_quota() {
    let j = Journal::new();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        finish_tts(&mut ws, &id, json!(7)).await;
    })
    .await;
    let mut c = funded_config(&url, false, &j.0);
    Arc::make_mut(c.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .accounts[0]
        .daily_tokens = Some(0);
    let g = build_funded(c).await;
    let out = g.handle(authorized()).await;
    assert_eq!(out.status(), 200);
    drop(out);
    assert_final(&record(&g, &j).await, 7);
    vendor.await.unwrap();
    stop(&g).await;
}
#[tokio::test]
async fn speech_currency_daily_and_monthly_spend_budgets_are_enforced() {
    for daily in [true, false] {
        let j = Journal::new();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut c = funded_config(&format!("ws://{}", l.local_addr().unwrap()), false, &j.0);
        let a = &mut Arc::make_mut(c.access.as_mut().unwrap())
            .accounting
            .as_mut()
            .unwrap()
            .accounts[0];
        if daily {
            a.daily_spend_quanta = Some(50_000_000);
        } else {
            a.monthly_spend_quanta = Some(50_000_000);
        }
        let g = build_funded(c).await;
        let out = g.handle(authorized()).await;
        assert!(!out.status().is_success());
        drop(out);
        assert!(
            timeout(Duration::from_millis(50), l.accept())
                .await
                .is_err()
        );
        stop(&g).await;
    }
    let j = Journal::new();
    let mut c = funded_config("wss://vendor.example/ws", false, &j.0);
    Arc::make_mut(c.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .speech_models[0]
        .pricing
        .currency = "USD".into();
    assert!(try_build(c).await.is_err());
}
#[tokio::test]
async fn funded_config_requires_matching_policy_and_rejects_token_tpm_or_price_reload() {
    let j = Journal::new();
    let c = funded_config("wss://vendor.example/ws", false, &j.0);
    for case in ["missing", "unit", "model", "bound", "route", "tpm"] {
        let mut c = c.clone();
        let a = Arc::make_mut(c.access.as_mut().unwrap());
        match case {
            "missing" => a.accounting.as_mut().unwrap().speech_models.clear(),
            "unit" => a.accounting.as_mut().unwrap().speech_models[0].pricing.unit = Unit::Seconds,
            "model" => {
                a.accounting.as_mut().unwrap().speech_models[0]
                    .pricing
                    .model = "other".into()
            }
            "bound" => a.accounting.as_mut().unwrap().accounts[0].grant_quanta = 1,
            "route" => a.accounting.as_mut().unwrap().speech_models[0].route = "/missing".into(),
            "tpm" => a.tenants[0].tokens_per_minute = Some(100),
            _ => unreachable!(),
        }
        assert!(try_build(c).await.is_err(), "{case}");
    }
    let g = build_funded(c.clone()).await;
    let mut changed = c;
    Arc::make_mut(changed.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .speech_models[0]
        .pricing
        .price_version = 8;
    assert!(g.control().reload(changed).await.is_err());
    stop(&g).await;
}
#[tokio::test]
async fn speech_and_http_tokens_share_one_wallet_without_double_reserving_money() {
    let j = Journal::new();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (url, vendor) = mock(move |mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ready_tx.send(()).unwrap();
        release_rx.await.unwrap();
        finish_tts(&mut ws, &id, json!(7)).await;
    })
    .await;
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_url = format!("http://{}/v1/chat/completions", http.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let seen = accepted.clone();
    let http_vendor = tokio::spawn(async move {
        let (socket, _) = http.accept().await.unwrap();
        seen.fetch_add(1, Ordering::Relaxed);
        let service = hyper::service::service_fn(
            |req: Request<hyper::body::Incoming>| async move {
                let input: Value =
                    serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes())
                        .unwrap();
                assert_eq!(input["model"], "chat-model");
                Ok::<_,Infallible>(Response::builder().header("content-type","application/json").body(Full::new(Bytes::from(json!({"id":"chat-1","object":"chat.completion","model":"chat-model","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}).to_string()))).unwrap())
            },
        );
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
            .await;
    });
    let mut c = funded_config(&url, false, &j.0);
    c.routes.push(Route {
        path: "/chat".into(),
        client_protocol: "openai".into(),
        upstream_protocol: "openai".into(),
        upstream_url: http_url,
        upstream_model: Some("chat-model".into()),
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    });
    let a = Arc::make_mut(c.access.as_mut().unwrap());
    a.keys[0].routes.push("/chat".into());
    a.keys[0].models.push("chat-model".into());
    let ledger = a.accounting.as_mut().unwrap();
    ledger.accounts[0].initial_quanta = 100_000_000;
    ledger.accounts[0].grant_quanta = 100_000_000;
    ledger.models.push(ModelConfig {
        model: "chat-model".into(),
        price_version: 1,
        max_input_tokens: 10,
        max_output_tokens: 10,
        pricing: crate::kernel::Pricing {
            currency: "CNY".into(),
            input_per_million: Some("1000".into()),
            output_per_million: Some("1000".into()),
            cached_input_per_million: None,
            cache_creation_per_million: None,
            cache_writes: None,
            context_tiers: None,
            media_tiers: None,
            max_units: None,
            minimum_units: None,
        },
    });
    let g = build_funded(c).await;
    let copy = g.clone();
    let first = tokio::spawn(async move { copy.handle(authorized()).await });
    ready_rx.await.unwrap();
    let chat = || {
        Request::post("/chat")
            .header("authorization", format!("Bearer 1.{}", "a".repeat(64)))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(
                br#"{"model":"alias","messages":[{"role":"user","content":"hi"}],"max_tokens":3}"#,
            )))
            .unwrap()
    };
    let blocked = g.handle(chat()).await;
    assert!(!blocked.status().is_success());
    drop(blocked);
    assert_eq!(accepted.load(Ordering::Relaxed), 0);
    release_tx.send(()).unwrap();
    let first = first.await.unwrap();
    assert_eq!(first.status(), 200);
    drop(first);
    assert_final(&record(&g, &j).await, 7);
    let response = g.handle(chat()).await;
    assert_eq!(response.status(), 200);
    drop(body(response).await);
    timeout(Duration::from_secs(3), async {
        while g.control().status().accounting.as_ref().unwrap().pending != 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(g.control().status().accounting.as_ref().unwrap().settled, 2);
    vendor.await.unwrap();
    stop(&g).await;
    http_vendor.abort();
    let _ = http_vendor.await;
    assert_eq!(frozen(&j), 12_000_000); // 7 speech units + 5 actual chat tokens, same account.
}

#[tokio::test]
#[ignore = "subprocess helper, invoked only by parent speech crash-recovery test"]
async fn speech_crash_child() {
    let path = std::env::var_os("RESTAI_TEST_SPEECH_CRASH_JOURNAL")
        .expect("parent supplies speech journal");
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (url, _vendor) = mock(move |mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ready_tx.send(()).unwrap();
        let _ = ws.next().await;
    })
    .await;
    let mut c = funded_config(&url, false, std::path::Path::new(&path));
    let a = &mut Arc::make_mut(c.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .accounts[0];
    a.initial_quanta = 100_000_000;
    a.grant_quanta = 100_000_000;
    let g = build_funded(c).await;
    let _request = tokio::spawn(async move { g.handle(authorized()).await });
    ready_rx.await.unwrap();
    // Abrupt exit: no Lifecycle/Reservation/Accounting destructors can report usage.
    std::process::exit(0);
}

#[tokio::test]
async fn process_exit_during_speech_keeps_old_boot_grant_frozen() {
    let j = Journal::new();
    let module = module_path!().split_once("::").unwrap().1;
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::speech_crash_child"),
            "--ignored",
        ])
        .env("RESTAI_TEST_SPEECH_CRASH_JOURNAL", &j.0)
        .spawn()
        .unwrap();
    let pid = child.id();
    assert!(child.wait_with_output().unwrap().status.success());
    let lock = j.0.with_extension("accounting.lock");
    assert_eq!(
        std::fs::read_to_string(&lock).unwrap().trim(),
        pid.to_string()
    );
    // Only remove the stale lock owned by the known child after joining it.
    std::fs::remove_file(lock).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut c = funded_config(&format!("ws://{}", l.local_addr().unwrap()), false, &j.0);
    let a = &mut Arc::make_mut(c.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .accounts[0];
    a.initial_quanta = 100_000_000;
    a.grant_quanta = 100_000_000;
    let g = build_funded(c).await;
    assert!(!g.handle(authorized()).await.status().is_success());
    assert!(
        timeout(Duration::from_millis(50), l.accept())
            .await
            .is_err()
    );
    stop(&g).await;
    assert_eq!(frozen(&j), 100_000_000);
}

#[tokio::test]
async fn configured_minimum_increment_precision_and_zero_price_settle_exactly() {
    for (rate, minimum, increment, expected_quanta) in [
        ("0.001", 11, 10, 20_000_000u64),
        ("0.000000001", 0, 1, 7),
        ("0", 0, 1, 0),
    ] {
        let j = Journal::new();
        let (url, vendor) = mock(|mut ws| async move {
            let id = start(&mut ws, false).await;
            tts_input(&mut ws, &id).await;
            finish_tts(&mut ws, &id, json!(7)).await;
        })
        .await;
        let mut c = funded_config(&url, false, &j.0);
        let p = &mut Arc::make_mut(c.access.as_mut().unwrap())
            .accounting
            .as_mut()
            .unwrap()
            .speech_models[0]
            .pricing;
        p.per_unit = rate.into();
        p.minimum_units = minimum;
        p.billing_increment = increment;
        let g = build_funded(c.clone()).await;
        let response = g.handle(authorized()).await;
        assert_eq!(response.status(), 200);
        drop(response);
        let r = record(&g, &j).await;
        assert_eq!(r["outcome"], "final");
        assert_eq!(
            r["charge_peta"],
            (u128::from(expected_quanta) * 1_000_000).to_string()
        );
        assert_eq!(r["speech"]["usage"]["final_units"], 7);
        vendor.await.unwrap();
        stop(&g).await;
        assert_eq!(frozen(&j), expected_quanta);
        let restarted = build_funded(c).await;
        stop(&restarted).await;
        assert_eq!(frozen(&j), expected_quanta);
    }
}

fn itemized_config(url: &str, path: &std::path::Path, asr: bool, profile: &str) -> GatewayConfig {
    let mut c = funded_config(url, asr, path);
    let policy = &mut Arc::make_mut(c.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .speech_models[0];
    let lane = |meter: &str, unit: &str, maximum: u64, amount: &str, per: u64| {
        json!({
            "id":meter,"meter":meter,"unit":unit,"maximum":maximum.to_string(),"minimum":"0",
            "quantum":"1","scope":"request","maxAssets":1,
            "rates":[{"when":{},"amount":amount,"per":per.to_string()}]
        })
    };
    let components = match profile {
        "speech-tokens" => vec![
            lane("usage.input.tokens", "token", 200, "4", 1000000),
            lane("usage.output.tokens", "token", 40, "8", 1000000),
        ],
        "asr-duration" => vec![lane(
            "audio.input.duration",
            "millisecond",
            100000,
            "0.001",
            1000,
        )],
        _ => vec![lane("text.input.characters", "character", 100, "2", 10000)],
    };
    policy.pricing.per_unit.clear();
    policy.tariff = Some(
        serde_json::from_value(json!({
            "version":7,"currency":"CNY","profile":profile,"components":components
        }))
        .unwrap(),
    );
    c
}

#[tokio::test]
async fn itemized_speech_terminal_selects_one_sale_and_replays_token_proof() {
    for (profile, duration, tokens, expected) in [
        ("asr-duration", true, true, Some("12000000000000")),
        ("asr-duration", false, true, None),
        ("speech-tokens", true, true, Some("912000000000")),
        ("speech-tokens", false, true, Some("912000000000")),
        ("speech-tokens", true, false, None),
    ] {
        let j = Journal::new();
        let (url, vendor) = mock(move |mut ws| async move {
            let id = start(&mut ws, true).await;
            let _ = next(&mut ws).await;
            assert_eq!(json(&mut ws).await["header"]["action"], "finish-task");
            let mut v = event(&id, "result-generated");
            v["payload"] =
                json!({"output":{"sentence":{"begin_time":0,"text":"hello","sentence_end":true}}});
            send(&mut ws, v).await;
            let mut terminal = event(&id, "task-finished");
            let mut usage = if tokens {
                json!({"input_tokens":180,"output_tokens":24,"total_tokens":204})
            } else {
                json!({})
            };
            if duration {
                usage["duration"] = json!(12);
            }
            terminal["payload"]["usage"] = usage;
            send(&mut ws, terminal).await;
            let _ = ws.next().await;
        })
        .await;
        let config = itemized_config(&url, &j.0, true, profile);
        let g = build_funded(config.clone()).await;
        let reply = g.handle(asr_request()).await;
        let status = reply.status();
        drop(body(reply).await);
        let r = record(&g, &j).await;
        let token_price = profile == "speech-tokens";
        assert_eq!(status.is_success(), expected.is_some(), "{profile} {r}");
        assert_eq!(r["charge_peta"].as_str(), expected, "{profile} {r}");
        assert_eq!(r["reserved_tokens"], if token_price { 240 } else { 0 });
        if expected.is_some() {
            let s = &r["speech"]["statement"];
            assert_eq!(s["profile"], profile);
            assert_eq!(
                s["lines"].as_array().unwrap().len(),
                if token_price { 2 } else { 1 }
            );
            if token_price {
                assert_eq!(r["usage"]["input"], 180);
                assert_eq!(r["usage"]["output"], 24);
            } else {
                assert!(r["usage"]["input"].is_null());
            }
        } else {
            assert_eq!(r["outcome"], "unknown");
            assert!(r["speech"]["statement"].is_null());
        }
        vendor.await.unwrap();
        stop(&g).await;
        stop(&build_funded(config).await).await;
        let wal = std::fs::read_to_string(&j.0).unwrap();
        assert_eq!(
            wal.lines()
                .filter(|l| l.contains("\"event\":\"Batch\""))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn itemized_tts_uses_supplier_characters_and_refuses_duplicate_price() {
    let j = Journal::new();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        finish_tts(&mut ws, &id, json!(7)).await;
    })
    .await;
    let c = itemized_config(&url, &j.0, false, "tts-characters");
    let mut conflicting = c.clone();
    Arc::make_mut(conflicting.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .speech_models[0]
        .pricing
        .per_unit = "0.001".into();
    assert!(try_build(conflicting).await.is_err());
    let g = build_funded(c.clone()).await;
    let r = g.handle(authorized()).await;
    assert_eq!(r.status(), 200);
    drop(body(r).await);
    let r = record(&g, &j).await;
    assert_eq!(r["speech"]["statement"]["lines"][0]["actualQuantity"], "7");
    assert_eq!(r["charge_peta"], "1400000000000");
    vendor.await.unwrap();
    stop(&g).await;
    let mut changed = c.clone();
    let policy = &mut Arc::make_mut(changed.access.as_mut().unwrap())
        .accounting
        .as_mut()
        .unwrap()
        .speech_models[0];
    policy.tariff.as_mut().unwrap().components[0].rates[0].amount = "3".into();
    assert!(try_build(changed).await.is_err());
    let wal = std::fs::read_to_string(&j.0).unwrap();
    std::fs::write(
        &j.0,
        wal.replace("\"actualQuantity\":\"7\"", "\"actualQuantity\":\"6\""),
    )
    .unwrap();
    assert!(try_build(c).await.is_err());
}

#[tokio::test]
async fn itemized_tts_token_sale_does_not_add_character_fee() {
    let j = Journal::new();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from_static(&[0, 1, 2, 3])))
            .await
            .unwrap();
        let mut v = event(&id, "task-finished");
        v["payload"]["usage"] =
            json!({"characters":7,"input_tokens":10,"output_tokens":21,"total_tokens":31});
        send(&mut ws, v).await;
        let _ = ws.next().await;
    })
    .await;
    let c = itemized_config(&url, &j.0, false, "speech-tokens");
    let g = build_funded(c.clone()).await;
    let reply = g.handle(authorized()).await;
    assert_eq!(reply.status(), 200);
    drop(body(reply).await);
    let r = record(&g, &j).await;
    assert_eq!(r["charge_peta"], "208000000000");
    assert_eq!(r["usage"]["output"], 21);
    assert_eq!(r["speech"]["usage"]["final_units"], 7);
    assert_eq!(
        r["speech"]["statement"]["lines"].as_array().unwrap().len(),
        2
    );
    vendor.await.unwrap();
    stop(&g).await;
    stop(&build_funded(c).await).await;
}
