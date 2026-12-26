use super::*;
use crate::{MapSecrets, config::Config};
use bytes::Bytes;
use std::{
    hint::black_box,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
static TEMP: AtomicU64 = AtomicU64::new(0);
fn policy() -> AccessConfig {
    AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![TenantConfig {
            id: 1,
            account_id: None,
            rate: Some(RateConfig {
                worker_slices: 0,
                requests: 100_000_000,
                period_ms: 1000,
                burst_extra: 1_000_000,
            }),
            max_reading: 1024,
            max_inflight: 1024,
            tokens_per_minute: None,
        }],
        keys: vec![KeyConfig {
            id: 1,
            tenant_id: 1,
            secret_ref: "key".into(),
            rate: Some(RateConfig {
                worker_slices: 0,
                requests: 100_000_000,
                period_ms: 1000,
                burst_extra: 1_000_000,
            }),
            routes: vec!["/v1/chat/completions".into()],
            models: vec!["text".into()],
        }],
        token_models: Vec::new(),
        accounting: None,
    }
}
async fn prepare(p: &AccessConfig) -> Arc<PreparedAccess> {
    let c = Config {
        access: Some(Arc::new(p.clone())),
        ..Default::default()
    };
    let secrets = ResolvedSecrets::load(
        &c,
        &MapSecrets(HashMap::from([
            ("pepper".into(), "p".repeat(32)),
            ("key".into(), "a".repeat(64)),
        ])),
    )
    .await
    .unwrap();
    PreparedAccess::prepare(
        p,
        None,
        &secrets,
        &Mutex::new(None),
        0,
        &[crate::config::Route {
            path: "/v1/chat/completions".into(),
            client_protocol: "openai".into(),
            upstream_protocol: "openai".into(),
            upstream_url: "http://127.0.0.1:1".into(),
            upstream_model: None,
            api_key_env: None,
            byok: false,
            stream: None,
            filters: vec![],
            portal_models: false,
        }],
    )
    .unwrap()
}
fn headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        header::AUTHORIZATION,
        format!("Bearer 1.{}", "a".repeat(64)).parse().unwrap(),
    );
    h
}
fn chain() -> crate::buffer::BufferChain {
    Bytes::from_static(
        br#"{"model":"text","messages":[{"role":"user","content":"hi"}],"max_tokens":16}"#,
    )
    .into()
}
#[tokio::test]
async fn warmed_auth_two_rates_and_execution_are_zero_allocation() {
    let plan = prepare(&policy()).await;
    let h = headers();
    let body = chain();
    let run = || {
        let i = plan
            .authenticate(black_box(&h), "/v1/chat/completions")
            .unwrap();
        let mut t = plan.begin(i).unwrap();
        t.end_reading();
        t.admit_execution(&body, "text", "openai", false).unwrap();
        black_box(t);
    };
    for _ in 0..100 {
        run();
    }
    let info = allocation_counter::measure(|| {
        for _ in 0..1000 {
            run();
        }
    });
    assert_eq!(info.count_total, 0);
    assert_eq!(info.bytes_total, 0);
}
#[tokio::test]
async fn funded_inspector_reuses_scratch_and_rejects_duplicate_or_hidden_cost_fields() {
    let b = chain();
    for _ in 0..100 {
        assert!(inspect(&b, "openai", false, "text").unwrap().model_matches);
    }
    let info = allocation_counter::measure(|| {
        for _ in 0..1000 {
            black_box(inspect(&b, "openai", false, "text").unwrap());
        }
    });
    assert_eq!(info.count_total, 0);
    for body in [br#"{"model":"text","max_tokens":16,"max_tokens":32,"messages":[]}"#.as_slice(),br#"{"model":"text","max_tokens":16,"messages":[{"role":"user","content":[{"type":"image_url"}]}]}"#.as_slice()] {let c=Bytes::copy_from_slice(body).into();assert!(inspect(&c,"openai",false,"text").is_err());}
}
#[tokio::test]
#[ignore = "manual release latency benchmark; not a stable CI wall-clock assertion"]
async fn hot_path_benchmark() {
    let plan = prepare(&policy()).await;
    let h = headers();
    let body = chain();
    let mut samples = Vec::with_capacity(100000);
    for _ in 0..1000 {
        let i = plan.authenticate(&h, "/v1/chat/completions").unwrap();
        drop(plan.begin(i).unwrap());
    }
    let start = Instant::now();
    for _ in 0..100000 {
        let begin = Instant::now();
        let i = plan
            .authenticate(black_box(&h), "/v1/chat/completions")
            .unwrap();
        let mut t = plan.begin(i).unwrap();
        t.end_reading();
        t.admit_execution(&body, "text", "openai", false).unwrap();
        drop(t);
        samples.push(begin.elapsed().as_nanos());
    }
    let elapsed = start.elapsed();
    samples.sort_unstable();
    println!(
        "access_auth_2gcra_concurrency: p50={}ns p95={}ns p99={}ns throughput={:.0}/s samples={}",
        samples[50000],
        samples[95000],
        samples[99000],
        100000.0 / elapsed.as_secs_f64(),
        samples.len()
    );
    // Funded reserve/drop includes capability scan, completion submit, and persisted backpressure.
    let mut p = policy();
    p.tenants[0].account_id = Some(1);
    p.accounting = Some(AccountingConfig {
        reconciliation_file: None,
        speech_models: vec![],
        video_models: vec![],
        tariffs: Vec::new(),
        max_video_tasks: 100_000,
        prewarm_accounts: vec![1],
        journal: std::env::temp_dir().join(format!(
            "restai-bench-{}-{}.jsonl",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
        )),
        accounts: vec![AccountConfig {
            id: 1,
            currency: "USD".into(),
            initial_quanta: 1_000_000_000_000,
            grant_quanta: 100_000_000_000,
            daily_spend_quanta: None,
            monthly_spend_quanta: None,
            daily_tokens: None,
            monthly_tokens: None,
        }],
        models: vec![ModelConfig {
            model: "text".into(),
            price_version: 1,
            max_input_tokens: 128,
            max_output_tokens: 16,
            pricing: crate::kernel::Pricing {
                currency: "USD".into(),
                input_per_million: Some("1".into()),
                output_per_million: Some("4".into()),
                cached_input_per_million: None,
                cache_creation_per_million: None,
                cache_writes: None,
                context_tiers: None,
                media_tiers: None,
                max_units: None,
                minimum_units: None,
            },
        }],
        max_pending: 4096,
        batch_records: 256,
        flush_interval_ms: 2,
        credit_block_requests: 8,
    });
    let funded = prepare(&p).await;
    let funded_start = Instant::now();
    let mut latency = Vec::with_capacity(20000);
    let mut rejects = 0;
    for n in 0..21000 {
        loop {
            let begin = Instant::now();
            let i = funded.authenticate(&h, "/v1/chat/completions").unwrap();
            let mut t = funded.begin(i).unwrap();
            t.end_reading();
            match t.admit_execution(&body, "text", "openai", false) {
                Ok(()) => {
                    drop(t);
                    if n >= 1000 {
                        latency.push(begin.elapsed().as_nanos());
                    }
                    break;
                }
                Err(Rejection::GrantNotReady | Rejection::Unavailable) => {
                    rejects += 1;
                    drop(t);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Err(e) => panic!("{e:?}"),
            }
        }
    }
    latency.sort_unstable();
    println!(
        "funded_auth_2gcra_scan_reserve_submit: p50={}ns p95={}ns p99={}ns measured={} backpressure_retries={}",
        latency[10000],
        latency[19000],
        latency[19800],
        latency.len(),
        rejects
    );
    println!(
        "funded_end_to_end_admission_with_persist_backpressure: {:.0} accepted/s wall={:?}",
        21000.0 / funded_start.elapsed().as_secs_f64(),
        funded_start.elapsed()
    );
    while funded.accounting_status().unwrap().pending != 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn funded_policy() -> AccessConfig {
    let mut p = policy();
    p.tenants[0].account_id = Some(1);
    p.accounting = Some(AccountingConfig {
        reconciliation_file: None,
        speech_models: vec![],
        video_models: vec![],
        tariffs: Vec::new(),
        max_video_tasks: 100_000,
        prewarm_accounts: vec![1],
        journal: std::env::temp_dir().join(format!(
            "restai-alloc-{}-{}.jsonl",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
        )),
        accounts: vec![AccountConfig {
            id: 1,
            currency: "USD".into(),
            initial_quanta: 1_000_000_000_000,
            grant_quanta: 100_000_000_000,
            daily_spend_quanta: None,
            monthly_spend_quanta: None,
            daily_tokens: None,
            monthly_tokens: None,
        }],
        models: vec![ModelConfig {
            model: "text".into(),
            price_version: 1,
            max_input_tokens: 128,
            max_output_tokens: 16,
            pricing: crate::kernel::Pricing {
                currency: "USD".into(),
                input_per_million: Some("1".into()),
                output_per_million: Some("4".into()),
                cached_input_per_million: None,
                cache_creation_per_million: None,
                cache_writes: None,
                context_tiers: None,
                media_tiers: None,
                max_units: None,
                minimum_units: None,
            },
        }],
        max_pending: 4096,
        batch_records: 256,
        flush_interval_ms: 2,
        credit_block_requests: 8,
    });
    p
}

#[tokio::test]
async fn verified_text_funding_fits_small_daily_budget_and_detects_input_overrun() {
    for input in [5, 6] {
        let mut policy = funded_policy();
        let account = &mut policy.accounting.as_mut().unwrap().accounts[0];
        account.daily_spend_quanta = Some(70_000);
        account.daily_tokens = Some(21);
        let plan = prepare(&policy).await;
        let key = plan
            .authenticate(&headers(), "/v1/chat/completions")
            .unwrap();
        let mut ticket = plan.begin(key).unwrap();
        ticket.end_reading();
        ticket.verified_input = Some(5);
        ticket
            .admit_execution(&chain(), "text", "openai", false)
            .unwrap();
        ticket.dispatched();
        let usage = BillingRecord {
            input_tokens: Some(input),
            output_tokens: Some(2),
            ..Default::default()
        };
        assert_eq!(ticket.observe(&usage, true).is_ok(), input == 5);
        let r = ticket.reservation.as_mut().unwrap().record_mut();
        assert_eq!(r.reserved_quanta, 69_000);
        assert_eq!(r.reserved_tokens, 21);
        assert_eq!(r.funded_input.unwrap().get(), 5);
        assert_eq!(r.charge_peta, (input == 5).then_some(13_000_000_000));
        if input > 5 {
            assert_eq!(r.outcome, accounting::Outcome::Unknown)
        }
    }
}

#[tokio::test]
async fn warmed_funded_admit_and_enqueue_have_zero_allocations() {
    let p = funded_policy();
    let plan = prepare(&p).await;
    let headers = headers();
    let body = chain();
    let run = || {
        let key = plan.authenticate(&headers, "/v1/chat/completions").unwrap();
        let mut ticket = plan.begin(key).unwrap();
        ticket.end_reading();
        ticket
            .admit_execution(&body, "text", "openai", false)
            .unwrap();
        black_box(ticket);
    };
    for _ in 0..100 {
        run();
    }
    let info = allocation_counter::measure(|| {
        for _ in 0..1000 {
            run();
        }
    });
    assert_eq!(info.count_total, 0);
    assert_eq!(info.bytes_total, 0);
}

#[tokio::test]
async fn identical_worker_snapshots_share_compiled_credentials_and_permissions() {
    let p = policy();
    let config = Config {
        access: Some(Arc::new(p.clone())),
        ..Default::default()
    };
    let secrets = ResolvedSecrets::load(
        &config,
        &MapSecrets(HashMap::from([
            ("pepper".into(), "p".repeat(32)),
            ("key".into(), "a".repeat(64)),
        ])),
    )
    .await
    .unwrap();
    let state = Mutex::new(None);
    let routes = [crate::config::Route {
        path: "/v1/chat/completions".into(),
        client_protocol: "openai".into(),
        upstream_protocol: "openai".into(),
        upstream_url: "http://127.0.0.1:1".into(),
        upstream_model: None,
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    }];
    let a = PreparedAccess::prepare(&p, None, &secrets, &state, 0, &routes).unwrap();
    let b = PreparedAccess::prepare(&p, None, &secrets, &state, 1, &routes).unwrap();
    assert!(Arc::ptr_eq(&a.data, &b.data));
    assert!(Arc::ptr_eq(&a.shared, &b.shared));
    let clone = config.clone();
    assert!(Arc::ptr_eq(
        config.access.as_ref().unwrap(),
        clone.access.as_ref().unwrap()
    ));
}

#[tokio::test]
async fn regressed_final_usage_invalidates_quota_refund() {
    let mut p = policy();
    p.tenants[0].tokens_per_minute = Some(32);
    p.token_models = vec![TokenModelConfig {
        model: "text".into(),
        max_input_tokens: 16,
        max_output_tokens: 16,
    }];
    let plan = prepare(&p).await;
    let h = headers();
    let key = plan.authenticate(&h, "/v1/chat/completions").unwrap();
    let mut t = plan.begin(key).unwrap();
    t.end_reading();
    t.admit_execution(&chain(), "text", "openai", false)
        .unwrap();
    t.dispatched();
    let record = BillingRecord {
        input_tokens: Some(4),
        output_tokens: Some(4),
        ..Default::default()
    };
    t.observe(&record, true).unwrap();
    assert!(t.final_usage);
    let record = BillingRecord {
        input_tokens: Some(3),
        output_tokens: Some(3),
        ..Default::default()
    };
    assert!(t.observe(&record, true).is_err());
    assert!(!t.final_usage);
    drop(t);
    let mut next = plan.begin(key).unwrap();
    next.end_reading();
    assert!(matches!(
        next.admit_execution(&chain(), "text", "openai", false),
        Err(Rejection::TokenQuota)
    ));
}

#[test]
fn client_credentials_follow_the_entry_protocol_dialect() {
    let key = "rk_1.0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&format!("Bearer {key}")).unwrap(),
    );
    for protocol in ["openai", "gemini", "gemini-interactions", "anthropic"] {
        assert_eq!(client_credential(&headers, protocol), Some(key));
    }
    // Native headers work per protocol when Authorization is absent.
    let mut headers = http::HeaderMap::new();
    headers.insert("x-goog-api-key", http::HeaderValue::from_str(key).unwrap());
    assert_eq!(client_credential(&headers, "gemini"), Some(key));
    assert_eq!(
        client_credential(&headers, "gemini-interactions"),
        Some(key)
    );
    assert_eq!(client_credential(&headers, "openai"), None);
    assert_eq!(client_credential(&headers, "anthropic"), None);
    let mut headers = http::HeaderMap::new();
    headers.insert("x-api-key", http::HeaderValue::from_str(key).unwrap());
    assert_eq!(client_credential(&headers, "anthropic"), Some(key));
    assert_eq!(client_credential(&headers, "gemini"), None);
    assert_eq!(client_credential(&headers, "gemini-interactions"), None);
    // Authorization wins over a native header; duplicates fail closed.
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&format!("Bearer {key}")).unwrap(),
    );
    headers.insert("x-goog-api-key", http::HeaderValue::from_str(key).unwrap());
    assert_eq!(client_credential(&headers, "gemini"), Some(key));
    assert_eq!(
        client_credential(&headers, "gemini-interactions"),
        Some(key)
    );
    let mut headers = http::HeaderMap::new();
    headers.insert("x-goog-api-key", http::HeaderValue::from_str(key).unwrap());
    headers.append("x-goog-api-key", http::HeaderValue::from_str(key).unwrap());
    assert_eq!(client_credential(&headers, "gemini"), None);
    assert_eq!(client_credential(&headers, "gemini-interactions"), None);
    // A malformed or duplicated Authorization must never fall back to the
    // native Interactions header.
    headers.clear();
    headers.insert("x-goog-api-key", http::HeaderValue::from_str(key).unwrap());
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_static("Basic bad"),
    );
    assert_eq!(client_credential(&headers, "gemini-interactions"), None);
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&format!("Bearer {key}")).unwrap(),
    );
    headers.append(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&format!("Bearer {key}")).unwrap(),
    );
    assert_eq!(client_credential(&headers, "gemini-interactions"), None);
}

#[tokio::test]
async fn a_ticket_can_only_spend_once_and_conflicting_finals_are_sticky() {
    let plan = prepare(&funded_policy()).await;
    let key = plan
        .authenticate(&headers(), "/v1/chat/completions")
        .unwrap();
    let mut ticket = plan.begin(key).unwrap();
    ticket.end_reading();
    ticket
        .admit_execution(&chain(), "text", "openai", false)
        .unwrap();
    assert!(
        ticket
            .admit_execution(&chain(), "text", "openai", false)
            .is_err()
    );
    ticket.dispatched();
    let usage = BillingRecord {
        input_tokens: Some(3),
        output_tokens: Some(2),
        ..Default::default()
    };
    ticket.observe(&usage, true).unwrap();
    ticket.dispatched();
    ticket.observe(&usage, true).unwrap();
    let reservation = ticket.reservation.as_mut().unwrap();
    assert_eq!(reservation.record_mut().charge_peta, Some(11_000_000_000));
    assert!(
        reservation
            .final_usage(TokenCounts::from_record(&usage), 0)
            .is_err()
    );
    let conflicting = BillingRecord {
        output_tokens: Some(3),
        ..usage.clone()
    };
    assert!(ticket.observe(&conflicting, true).is_err());
    ticket.observe(&usage, true).unwrap();
    assert!(!ticket.final_usage);
    let record = ticket.reservation.as_mut().unwrap().record_mut();
    assert_eq!(record.outcome, Outcome::Unknown);
    assert_eq!(record.charge_peta, None);
}

#[tokio::test]
async fn interrupted_local_stream_reconciles_once_after_restart_at_original_price() {
    let mut p = funded_policy();
    let cfg = p.accounting.as_mut().unwrap();
    let journal = cfg.journal.clone();
    let path = journal.with_extension("receipts.json");
    cfg.reconciliation_file = Some(path.clone());
    cfg.accounts[0].daily_tokens = Some(1000);
    let funded = prepare(&p).await;
    let submit = |partial: bool| {
        let key = funded
            .authenticate(&headers(), "/v1/chat/completions")
            .unwrap();
        let mut ticket = funded.begin(key).unwrap();
        ticket.end_reading();
        ticket
            .admit_execution(&chain(), "text", "openai", false)
            .unwrap();
        let id = ticket.correlation().unwrap();
        ticket.dispatched();
        if partial {
            ticket
                .observe(
                    &BillingRecord {
                        input_tokens: Some(5),
                        output_tokens: Some(1),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            // A later conflicting chunk must not erase the trusted floor.
            assert!(
                ticket
                    .observe(
                        &BillingRecord {
                            input_tokens: Some(2),
                            output_tokens: Some(1),
                            ..Default::default()
                        },
                        true
                    )
                    .is_err()
            );
        }
        id
    };
    let first = submit(true);
    let free = submit(false);
    let conflict = submit(true);
    let overflow = submit(false);
    let stale = submit(false);
    let wait_for = |funded: Arc<PreparedAccess>, unknown| async move {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let s = funded.accounting_status().unwrap();
                assert!(s.healthy);
                if s.pending == 0 && s.unknown == unknown {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    };
    wait_for(funded.clone(), 5).await;
    let unlocked = || async {
        tokio::time::timeout(Duration::from_secs(3), async {
            while journal.with_extension("accounting.lock").exists() {
                tokio::time::sleep(Duration::from_millis(2)).await
            }
        })
        .await
        .unwrap();
    };
    drop(funded);
    unlocked().await;
    let proof = |id: &str, receipt: &str, result: serde_json::Value| {
        serde_json::json!({
            "event_id":id,"grant_id":1,"account_id":1,"currency":"USD","model":"text","price_version":1,"receipt_id":receipt,"result":result
        })
    };
    let usage = |input: u64, output: u64| serde_json::json!({"outcome":"FINAL","input":input,"output":output,"cached":0,"created":0,"total":input+output});
    let mut wrong = proof(&stale, "wrong", usage(5, 2));
    wrong["price_version"] = 2.into();
    let records = vec![
        proof(&first, "paid", usage(5, 2)),
        proof(&free, "free", serde_json::json!({"outcome":"NO_CHARGE"})),
        proof(&conflict, "regression", usage(2, 1)),
        proof(&overflow, "above-request-cap", usage(1, 17)),
        wrong,
    ];
    std::fs::write(&path, serde_json::to_vec(&records).unwrap()).unwrap();
    let m = &mut p.accounting.as_mut().unwrap().models[0];
    m.price_version = 2;
    m.pricing.output_per_million = Some("5".into());
    let restarted = prepare(&p).await;
    wait_for(restarted.clone(), 3).await;
    assert_eq!(restarted.accounting_status().unwrap().settled, 1);
    drop(restarted);
    unlocked().await;
    let restarted = prepare(&p).await;
    wait_for(restarted.clone(), 3).await;
    drop(restarted);
    unlocked().await;
    let log = std::fs::read_to_string(&journal).unwrap();
    assert_eq!(log.matches("\"event\":\"Resolution\"").count(), 2);
    assert!(log.contains("\"charge_peta\":\"13000000000\""));
    assert!(log.contains("\"charge_peta\":\"0\""));
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(journal).unwrap();
}
