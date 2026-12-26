#![cfg(feature = "protocol-openai")]
mod support;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use restai_embed::{access::*, billing_sdk::video::*, *};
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
fn path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "restai-video-{}-{}.jsonl",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ))
}
fn policy(journal: PathBuf) -> AccessConfig {
    AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![1, 2]
            .into_iter()
            .map(|id| TenantConfig {
                id,
                account_id: Some(42),
                rate: None,
                max_reading: 16,
                max_inflight: 16,
                tokens_per_minute: Some(100),
            })
            .collect(),
        keys: vec![7, 8]
            .into_iter()
            .map(|id| KeyConfig {
                id,
                tenant_id: id - 6,
                secret_ref: format!("key{id}"),
                rate: None,
                routes: vec![
                    "/videos",
                    "/videos/{id}",
                    "/videos/{id}/content",
                    "/videos/{id}/remix",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
                models: vec!["fixed-model".into()],
            })
            .collect(),
        token_models: vec![],
        accounting: Some(AccountingConfig {
            reconciliation_file: None,
            prewarm_accounts: vec![42],
            journal,
            accounts: vec![AccountConfig {
                id: 42,
                currency: "USD".into(),
                initial_quanta: 10_000_000_000,
                grant_quanta: 2_000_000_000,
                daily_spend_quanta: None,
                monthly_spend_quanta: None,
                daily_tokens: None,
                monthly_tokens: None,
            }],
            models: vec![],
            speech_models: vec![],
            video_models: vec![VideoModelConfig {
                backend: "test".into(),
                create_route: "/videos".into(),
                resource_routes: vec!["/videos/{id}", "/videos/{id}/content", "/videos/{id}/remix"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                pricing: VideoPricing {
                    tariff: None,
                    model: "fixed-model".into(),
                    provider: VideoProvider::Openai,
                    currency: "USD".into(),
                    price_version: 1,
                    max_seconds: 8,
                    max_videos: 1,
                    rates: vec![VideoRate {
                        resolution: "720x1280".into(),
                        audio: None,
                        per_second: "0.1".into(),
                    }],
                    refund_failed: false,
                    refund_rejected: false,
                },
            }],
            tariffs: Vec::new(),
            max_video_tasks: 1000,
            max_pending: 64,
            batch_records: 16,
            flush_interval_ms: 1,
            credit_block_requests: 1,
        }),
    }
}
fn configuration(url: &str, p: AccessConfig) -> GatewayConfig {
    let mut c = config(url);
    c.access = Some(Arc::new(p));
    c.routes = vec![
        ("/videos", "openai-videos", ""),
        ("/videos/{id}", "openai-video-get", "/{id}"),
        (
            "/videos/{id}/content",
            "openai-video-content",
            "/{id}/content",
        ),
        ("/videos/{id}/remix", "openai-video-remix", "/{id}/remix"),
    ]
    .into_iter()
    .map(|(path, protocol, suffix)| Route {
        path: path.into(),
        client_protocol: protocol.into(),
        upstream_protocol: protocol.into(),
        upstream_url: format!("{url}/videos{suffix}"),
        upstream_model: Some("fixed-model".into()),
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    })
    .collect();
    c
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    try_build(c).await.unwrap()
}
async fn try_build(c: GatewayConfig) -> Result<EmbeddedGateway> {
    EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([
            ("pepper".into(), "p".repeat(32)),
            ("key7".into(), "a".repeat(64)),
            ("key8".into(), "b".repeat(64)),
        ]))))
        .build()
        .await
}
fn request(method: &str, path: &str, key: u64, v: Option<Value>) -> Request<Full<Bytes>> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(
            "authorization",
            format!(
                "Bearer {key}.{}",
                if key == 7 { "a" } else { "b" }.repeat(64)
            ),
        )
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(
            v.map(|v| serde_json::to_vec(&v).unwrap())
                .unwrap_or_default(),
        )))
        .unwrap()
}
fn create() -> Request<Full<Bytes>> {
    request(
        "POST",
        "/videos",
        7,
        Some(json!({"prompt":"movie","seconds":"4","size":"720x1280"})),
    )
}
async fn body(r: Response<GatewayBody>) -> Value {
    let b = r.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&b).unwrap()
}
fn queued(id: &str) -> Value {
    json!({"id":id,"status":"queued","model":"fixed-model","seconds":"4","size":"720x1280"})
}
fn completed(id: &str, seconds: u64) -> Value {
    json!({"id":id,"status":"completed","model":"fixed-model","seconds":seconds.to_string(),"size":"720x1280"})
}
fn events(path: &PathBuf) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
async fn stop(g: &EmbeddedGateway) {
    let r = g.control().shutdown(Duration::from_secs(3)).await;
    assert!(r.status.accounting.unwrap().closed);
}
#[tokio::test]
async fn funded_create_owned_list_and_concurrent_poll_settle_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = mock(move |r| {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            Response::new(json_body(if r.method() == "POST" {
                queued("video_1")
            } else {
                completed("video_1", 4)
            }))
        }
    })
    .await;
    let journal = path();
    let g = build(configuration(&server.url, policy(journal.clone()))).await;
    let response = g.handle(create()).await;
    assert_eq!(response.status(), 200);
    let reservation = response.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    body(response).await;
    assert!(
        g.control()
            .video_task(&reservation)
            .await
            .unwrap()
            .charge_peta
            .is_none()
    );
    let list = body(g.handle(request("GET", "/videos?limit=1", 7, None)).await).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for (method, path) in [
        ("GET", "/videos/video_1"),
        ("GET", "/videos/video_1/content"),
        ("DELETE", "/videos/video_1"),
        ("POST", "/videos/video_1/remix"),
    ] {
        let response = g
            .handle(request(
                method,
                path,
                8,
                if method == "POST" {
                    Some(json!({"prompt":"x"}))
                } else {
                    None
                },
            ))
            .await;
        assert_eq!(response.status(), 404, "{path}");
        body(response).await;
    }
    let list = body(g.handle(request("GET", "/videos", 8, None)).await).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (a, b) = tokio::join!(
        g.handle(request("GET", "/videos/video_1", 7, None)),
        g.handle(request("GET", "/videos/video_1", 7, None))
    );
    for response in [a, b] {
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers()["x-restai-video-charge-peta"],
            "400000000000000"
        );
        body(response).await;
    }
    let settled = events(&journal)
        .iter()
        .filter(|e| {
            e["event"] == "Video"
                && e["change"]["kind"] == "Observe"
                && e["change"]["charge_peta"].is_string()
        })
        .count();
    assert_eq!(settled, 1);
    stop(&g).await;
}
#[tokio::test]
async fn failures_hold_until_evidence_and_reconciliation_is_idempotent() {
    let server = mock(|r| async move {
        Response::new(json_body(if r.method() == "POST" {
            queued("video_1")
        } else {
            json!({"id":"video_1","status":"failed"})
        }))
    })
    .await;
    let journal = path();
    let g = build(configuration(&server.url, policy(journal.clone()))).await;
    let response = g.handle(create()).await;
    let reservation = response.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    body(response).await;
    let pending = g
        .handle(request("DELETE", "/videos/video_1", 7, None))
        .await;
    assert_eq!(pending.status(), 409);
    body(pending).await;
    assert_eq!(
        g.handle(request("GET", "/videos/video_1", 7, None))
            .await
            .status(),
        200
    );
    assert!(
        g.control()
            .video_task(&reservation)
            .await
            .unwrap()
            .charge_peta
            .is_none()
    );
    for _ in 0..2 {
        let job = g
            .control()
            .reconcile_video(
                &reservation,
                "0",
                "supplier statement #42 confirms no charge",
            )
            .await
            .unwrap();
        assert_eq!(job.charge_peta.as_deref(), Some("0"));
    }
    assert!(
        g.control()
            .reconcile_video(&reservation, "1", "conflicting charge")
            .await
            .is_err()
    );
    assert_eq!(
        events(&journal)
            .iter()
            .filter(|e| e["change"]["evidence"].is_string())
            .count(),
        1
    );
    stop(&g).await;
}
#[tokio::test]
async fn contractual_failed_refund_and_partial_completion_are_exact() {
    for failed in [false, true] {
        let server = mock(move |r| async move {
            Response::new(json_body(if r.method() == "POST" {
                queued("video_1")
            } else if failed {
                json!({"id":"video_1","status":"failed"})
            } else {
                completed("video_1", 2)
            }))
        })
        .await;
        let mut p = policy(path());
        p.accounting.as_mut().unwrap().video_models[0]
            .pricing
            .refund_failed = true;
        let g = build(configuration(&server.url, p)).await;
        let response = g.handle(create()).await;
        let reservation = response.headers()["x-restai-video-reservation"]
            .to_str()
            .unwrap()
            .to_owned();
        body(response).await;
        let response = g.handle(request("GET", "/videos/video_1", 7, None)).await;
        assert_eq!(response.status(), 200);
        body(response).await;
        assert_eq!(
            g.control()
                .video_task(&reservation)
                .await
                .unwrap()
                .charge_peta
                .as_deref(),
            Some(if failed { "0" } else { "200000000000000" })
        );
        stop(&g).await;
    }
}
#[tokio::test]
async fn wrong_results_and_ambiguous_http_errors_never_refund() {
    for mode in [0, 1, 2, 3] {
        let server = mock(move |r| async move {
            if r.method() == "POST" {
                Response::new(json_body(queued("video_1")))
            } else {
                match mode {
                    0 => Response::new(json_body(completed("video_other", 4))),
                    1 => Response::new(json_body(completed("video_1", 9))),
                    2 => Response::new(full("{truncated")),
                    _ => Response::builder()
                        .status(500)
                        .body(full("upstream error"))
                        .unwrap(),
                }
            }
        })
        .await;
        let mut p = policy(path());
        p.accounting.as_mut().unwrap().video_models[0]
            .pricing
            .refund_failed = true;
        let g = build(configuration(&server.url, p)).await;
        let response = g.handle(create()).await;
        let reservation = response.headers()["x-restai-video-reservation"]
            .to_str()
            .unwrap()
            .to_owned();
        body(response).await;
        let response = g.handle(request("GET", "/videos/video_1", 7, None)).await;
        assert!(response.status().is_client_error() || response.status().is_server_error());
        body(response).await;
        let job = g.control().video_task(&reservation).await.unwrap();
        assert!(job.charge_peta.is_none());
        assert_eq!(job.reserved_quanta, 400_000_000);
        stop(&g).await;
    }
}
#[tokio::test]
async fn restart_keeps_ownership_price_snapshot_and_old_boot_refunds() {
    let server = mock(|r| async move {
        Response::new(json_body(if r.method() == "POST" {
            queued("video_1")
        } else {
            completed("video_1", 2)
        }))
    })
    .await;
    let journal = path();
    let p = policy(journal.clone());
    let g = build(configuration(&server.url, p.clone())).await;
    let response = g.handle(create()).await;
    let reservation = response.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    body(response).await;
    stop(&g).await;
    drop(g);
    let mut changed = p;
    changed.accounting.as_mut().unwrap().video_models[0]
        .pricing
        .price_version = 2;
    changed.accounting.as_mut().unwrap().video_models[0]
        .pricing
        .rates[0]
        .per_second = "0.2".into();
    let g = build(configuration(&server.url, changed)).await;
    let r = g.handle(request("GET", "/videos/video_1", 8, None)).await;
    assert_eq!(r.status(), 404);
    body(r).await;
    let response = g.handle(request("GET", "/videos/video_1", 7, None)).await;
    assert_eq!(response.status(), 200);
    body(response).await;
    let job = g.control().video_task(&reservation).await.unwrap();
    assert_eq!(job.quote.price_version, 1);
    assert_eq!(job.charge_peta.as_deref(), Some("200000000000000"));
    let terminal = events(&journal)
        .into_iter()
        .find(|e| e["change"]["charge_peta"].is_string())
        .unwrap();
    assert_eq!(terminal["change"]["return_to_root"], true);
    stop(&g).await;
}
#[tokio::test]
async fn invalid_dimensions_and_empty_balance_never_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let server = mock(move |_| {
        let c = c.clone();
        async move {
            let n = c.fetch_add(1, Ordering::SeqCst);
            Response::new(json_body(queued(&format!("video_{n}"))))
        }
    })
    .await;
    let mut p = policy(path());
    let a = p.accounting.as_mut().unwrap();
    a.accounts[0].initial_quanta = 400_000_000;
    a.accounts[0].grant_quanta = 400_000_000;
    a.video_models[0].pricing.max_seconds = 4;
    let g = build(configuration(&server.url, p)).await;
    let response = g
        .handle(request(
            "POST",
            "/videos",
            7,
            Some(json!({"prompt":"x","seconds":8,"size":"720x1280"})),
        ))
        .await;
    assert_eq!(response.status(), 400);
    body(response).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let response = g.handle(create()).await;
    assert_eq!(response.status(), 200);
    body(response).await;
    for _ in 0..3 {
        let response = g.handle(create()).await;
        assert_ne!(response.status(), 200);
        body(response).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    stop(&g).await;
}
#[tokio::test]
async fn paid_multipart_and_remix_preserve_native_semantics() {
    let server = mock(|r| async move {
        let remix = r.uri().path().ends_with("/remix");
        if remix {
            let v: Value =
                serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
            assert_eq!(v, json!({"prompt":"remix"}));
        }
        Response::new(json_body(queued(if remix { "video_2" } else { "video_1" })))
    })
    .await;
    let g = build(configuration(&server.url, policy(path()))).await;
    let input = "--x\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmovie\r\n--x\r\nContent-Disposition: form-data; name=\"seconds\"\r\n\r\n4\r\n--x\r\nContent-Disposition: form-data; name=\"size\"\r\n\r\n720x1280\r\n--x--\r\n";
    let req = Request::post("/videos")
        .header("authorization", format!("Bearer 7.{}", "a".repeat(64)))
        .header("content-type", "multipart/form-data; boundary=x")
        .body(Full::new(Bytes::from_static(input.as_bytes())))
        .unwrap();
    let response = g.handle(req).await;
    assert_eq!(response.status(), 200);
    body(response).await;
    let response = g
        .handle(request(
            "POST",
            "/videos/video_1/remix",
            7,
            Some(json!({"prompt":"remix"})),
        ))
        .await;
    assert_eq!(response.status(), 200);
    let reservation = response.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    body(response).await;
    let job = g.control().video_task(&reservation).await.unwrap();
    assert_eq!(job.quote.seconds, 4);
    assert_eq!(job.provider_id.as_deref(), Some("video_2"));
    stop(&g).await;
}
#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn veo_rest_jobs_bill_generated_count_without_fetching_assets() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let server=mock(move|r|{let c=c.clone();async move{c.fetch_add(1,Ordering::SeqCst);Response::new(json_body(if r.method()=="POST"{json!({"name":"models/fixed-model/operations/job_1","done":false})}else{json!({"name":"models/fixed-model/operations/job_1","done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{"uri":"https://not-fetched.invalid/v"}}]}}})}))}}).await;
    let mut p = policy(path());
    let m = &mut p.accounting.as_mut().unwrap().video_models[0];
    m.pricing.provider = VideoProvider::Veo;
    m.pricing.max_videos = 2;
    m.pricing.rates[0].resolution = "720p".into();
    m.resource_routes = vec!["/videos/{id}".into()];
    for k in &mut p.keys {
        k.routes = vec!["/videos".into(), "/videos/{id}".into()];
    }
    let mut config = configuration(&server.url, p);
    config.routes.truncate(2);
    config.routes[0].client_protocol = "veo-videos".into();
    config.routes[0].upstream_protocol = "veo-videos".into();
    config.routes[0].upstream_url = format!(
        "{}/v1beta/models/fixed-model:predictLongRunning",
        server.url
    );
    config.routes[1].client_protocol = "veo-video-get".into();
    config.routes[1].upstream_protocol = "veo-video-get".into();
    config.routes[1].upstream_url =
        format!("{}/v1beta/models/fixed-model/operations/{{id}}", server.url);
    let g = build(config).await;
    let response=g.handle(request("POST","/videos",7,Some(json!({"instances":[{"prompt":"x"}],"parameters":{"durationSeconds":4,"sampleCount":2,"resolution":"720p"}})))).await;
    assert_eq!(response.status(), 200);
    let reservation = response.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    body(response).await;
    let response = g.handle(request("GET", "/videos/job_1", 7, None)).await;
    assert_eq!(response.status(), 200);
    body(response).await;
    assert_eq!(
        g.control()
            .video_task(&reservation)
            .await
            .unwrap()
            .charge_peta
            .as_deref(),
        Some("400000000000000")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    stop(&g).await;
}

#[tokio::test]
async fn creation_idempotency_survives_restart_and_rejects_body_changes() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server = mock(move |_| {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Response::new(json_body(completed("video_1", 2)))
        }
    })
    .await;
    let p = policy(path());
    let g = build(configuration(&server.url, p.clone())).await;
    let keyed = || {
        let mut r = create();
        r.headers_mut()
            .insert("idempotency-key", "unique-create-1".parse().unwrap());
        r
    };
    let response = g.handle(keyed()).await;
    assert_eq!(response.status(), 200);
    let reservation = response.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    body(response).await;
    for _ in 0..2 {
        let response = g.handle(keyed()).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-restai-idempotent-replay"], "true");
        let v = body(response).await;
        assert_eq!(v["seconds"], "2");
    }
    let mut changed = request(
        "POST",
        "/videos",
        7,
        Some(json!({"prompt":"different","seconds":"4","size":"720x1280"})),
    );
    changed
        .headers_mut()
        .insert("idempotency-key", "unique-create-1".parse().unwrap());
    assert_eq!(g.handle(changed).await.status(), 409);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    stop(&g).await;
    drop(g);
    let g = build(configuration(&server.url, p)).await;
    let response = g.handle(keyed()).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["x-restai-video-reservation"],
        reservation
    );
    body(response).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    stop(&g).await;
}
#[tokio::test]
async fn concurrent_duplicate_create_and_ambiguous_create_are_never_replayed_upstream() {
    for invalid in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = mock(move |_| {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                Response::new(if invalid {
                    full("{truncated")
                } else {
                    json_body(queued("video_1"))
                })
            }
        })
        .await;
        let journal = path();
        let g = build(configuration(&server.url, policy(journal.clone()))).await;
        let keyed = || {
            let mut r = create();
            r.headers_mut()
                .insert("idempotency-key", "unique-concurrent".parse().unwrap());
            r
        };
        let (a, b) = tokio::join!(g.handle(keyed()), g.handle(keyed()));
        for r in [a, b] {
            assert!(r.status() == 200 || r.status() == 409 || (invalid && r.status() == 502));
            body(r).await;
        }
        let response = g.handle(keyed()).await;
        assert_eq!(response.status(), if invalid { 409 } else { 200 });
        body(response).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            events(&journal)
                .iter()
                .filter(|v| v["change"]["kind"] == "Reserve")
                .count(),
            1
        );
        stop(&g).await;
    }
}
#[tokio::test]
async fn rejected_creation_refunds_only_with_explicit_contract_and_never_for_5xx() {
    for (code, refund) in [(400, false), (400, true), (500, true)] {
        let server = mock(move |_| async move {
            Response::builder()
                .status(code)
                .body(full("supplier rejection"))
                .unwrap()
        })
        .await;
        let journal = path();
        let mut p = policy(journal.clone());
        p.accounting.as_mut().unwrap().video_models[0]
            .pricing
            .refund_rejected = refund;
        let g = build(configuration(&server.url, p)).await;
        let response = g.handle(create()).await;
        assert_eq!(response.status(), code);
        body(response).await;
        let rows = events(&journal);
        let reservation = rows
            .iter()
            .find_map(|e| e["change"]["job"]["reservation_id"].as_str())
            .unwrap();
        let job = g.control().video_task(reservation).await.unwrap();
        assert_eq!(
            job.charge_peta.as_deref(),
            if code == 400 && refund {
                Some("0")
            } else {
                None
            }
        );
        stop(&g).await;
    }
}
#[tokio::test]
async fn settled_delete_removes_only_owned_metadata_and_does_not_refund() {
    let server = mock(|r| async move {
        if r.method() == "DELETE" {
            Response::builder().status(204).body(full("")).unwrap()
        } else {
            Response::new(json_body(completed("video_1", 4)))
        }
    })
    .await;
    let g = build(configuration(&server.url, policy(path()))).await;
    let response = g.handle(create()).await;
    let reservation = response.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    body(response).await;
    let response = g
        .handle(request("DELETE", "/videos/video_1", 7, None))
        .await;
    assert_eq!(response.status(), 204);
    response.into_body().collect().await.unwrap();
    assert_eq!(
        g.handle(request("GET", "/videos/video_1", 7, None))
            .await
            .status(),
        404
    );
    let job = g.control().video_task(&reservation).await.unwrap();
    assert!(job.deleted);
    assert_eq!(job.charge_peta.as_deref(), Some("400000000000000"));
    stop(&g).await;
}
fn chat_tariff() -> FundedTariff {
    let lane = |meter: &str| {
        json!({
            "id":meter, "meter":meter, "unit":"token", "scope":"request", "maxAssets":1,
            "minimum":"0","maximum":"1","quantum":"1",
            "rates":[{"when":{},"amount":"5000","per":"1000000"}]
        })
    };
    serde_json::from_value(json!({
        "model":"chat-model","protocol":"openai","max_input_tokens":1,"max_output_tokens":1,
        "price":{"version":2,"profile":"text-totals","currency":"USD",
            "components":[lane("usage.input.tokens"),lane("usage.output.tokens")]}
    }))
    .unwrap()
}

#[tokio::test]
async fn itemized_chat_and_video_share_one_wallet() {
    mixed_wallet(true).await;
}

#[tokio::test]
async fn mixed_token_and_video_models_spend_one_wallet_without_media_tpm_tokens() {
    mixed_wallet(false).await;
}

async fn mixed_wallet(itemized: bool) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server=mock(move|r|{let counter=counter.clone();async move{counter.fetch_add(1,Ordering::SeqCst);Response::new(json_body(if r.uri().path()=="/chat" {json!({"id":"c1","model":"chat-model","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}})}else{completed("video_1",4)}))}}).await;
    let mut p = policy(path());
    let a = p.accounting.as_mut().unwrap();
    a.accounts[0].initial_quanta = 410_000_000;
    a.accounts[0].grant_quanta = 410_000_000;
    a.video_models[0].pricing.max_seconds = 4;
    if itemized {
        a.tariffs.push(chat_tariff());
    } else {
        a.models.push(ModelConfig {
            model: "chat-model".into(),
            price_version: 1,
            max_input_tokens: 1,
            max_output_tokens: 1,
            pricing: kernel::Pricing {
                currency: "USD".into(),
                input_per_million: Some("5000".into()),
                output_per_million: Some("5000".into()),
                cached_input_per_million: None,
                cache_creation_per_million: None,
                cache_writes: None,
                context_tiers: None,
                media_tiers: None,
                max_units: None,
                minimum_units: None,
            },
        });
    }
    for k in &mut p.keys {
        k.routes.push("/chat".into());
        k.models.push("chat-model".into());
    }
    let mut c = configuration(&server.url, p);
    c.routes.push(Route {
        path: "/chat".into(),
        client_protocol: "openai".into(),
        upstream_protocol: "openai".into(),
        upstream_url: format!("{}/chat", server.url),
        upstream_model: Some("chat-model".into()),
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    });
    let g = build(c).await;
    let r = g.handle(create()).await;
    assert_eq!(r.status(), 200);
    body(r).await;
    let chat = || {
        request(
            "POST",
            "/chat",
            7,
            Some(
                json!({"model":"chat-model","messages":[{"role":"user","content":"x"}],"max_tokens":1}),
            ),
        )
    };
    let r = g.handle(chat()).await;
    assert_eq!(r.status(), 200);
    body(r).await;
    for _ in 0..100 {
        if g.control().status().accounting.unwrap().pending == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let r = g.handle(chat()).await;
    assert_ne!(r.status(), 200);
    body(r).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    stop(&g).await;
}
#[tokio::test]
async fn task_capacity_is_bounded_and_polling_survives_capacity_exhaustion() {
    let server = mock(|r| async move {
        Response::new(json_body(if r.method() == "POST" {
            queued("video_1")
        } else {
            completed("video_1", 4)
        }))
    })
    .await;
    let mut p = policy(path());
    let accounting = p.accounting.as_mut().unwrap();
    accounting.max_video_tasks = 1;
    // An unused create reservation must not be replayed as the first text tariff.
    accounting.tariffs.push(chat_tariff());
    let g = build(configuration(&server.url, p.clone())).await;
    let r = g.handle(create()).await;
    assert_eq!(r.status(), 200);
    body(r).await;
    let r = g.handle(create()).await;
    assert_eq!(r.status(), 503);
    body(r).await;
    let r = g.handle(request("GET", "/videos/video_1", 7, None)).await;
    assert_eq!(r.status(), 200);
    body(r).await;
    stop(&g).await;
    stop(&build(configuration(&server.url, p)).await).await;
}

#[tokio::test]
async fn cancel_during_creation_retains_hold_and_deduplicates_the_unknown_request() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server = mock(move |_| {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            Response::new(json_body(queued("video_1")))
        }
    })
    .await;
    let g = build(configuration(&server.url, policy(path()))).await;
    let keyed = || {
        let mut r = create();
        r.headers_mut()
            .insert("idempotency-key", "cancelled-create".parse().unwrap());
        r
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(50), g.handle(keyed()))
            .await
            .is_err()
    );
    let r = g.handle(keyed()).await;
    assert_eq!(r.status(), 409);
    let v = body(r).await;
    let reservation = v["reservation_id"].as_str().unwrap();
    let job = g.control().video_task(reservation).await.unwrap();
    assert!(job.charge_peta.is_none());
    assert_eq!(job.reserved_quanta, 400_000_000);
    assert_eq!(g.control().status().accounting.unwrap().video_unsettled, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    stop(&g).await;
}

#[tokio::test]
async fn duplicate_provider_id_cannot_transfer_task_to_another_tenant() {
    let server = mock(|_| async { Response::new(json_body(queued("video_1"))) }).await;
    let journal = path();
    let g = build(configuration(&server.url, policy(journal.clone()))).await;
    let r = g.handle(create()).await;
    assert_eq!(r.status(), 200);
    body(r).await;
    let r = g
        .handle(request(
            "POST",
            "/videos",
            8,
            Some(json!({"prompt":"movie","seconds":"4","size":"720x1280"})),
        ))
        .await;
    assert_eq!(r.status(), 409);
    body(r).await;
    let r = g.handle(request("GET", "/videos/video_1", 8, None)).await;
    assert_eq!(r.status(), 404);
    body(r).await;
    let rows = events(&journal);
    let seeds: Vec<_> = rows
        .iter()
        .filter_map(|e| e["change"]["job"]["reservation_id"].as_str())
        .collect();
    assert_eq!(seeds.len(), 2);
    let job = g.control().video_task(seeds[1]).await.unwrap();
    assert!(job.provider_id.is_none());
    assert!(job.charge_peta.is_none());
    stop(&g).await;
}
#[tokio::test]
async fn reference_upload_is_binary_but_shared_reference_fields_are_not_authorized() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server = mock(move |r| {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            let b = r.into_body().collect().await.unwrap().to_bytes();
            assert!(b.windows(4).any(|s| s == b"\0\xff\x01\x02"));
            Response::new(json_body(queued("video_1")))
        }
    })
    .await;
    let g = build(configuration(&server.url, policy(path()))).await;
    for file in [false, true] {
        let mut input=b"--x\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmovie\r\n--x\r\nContent-Disposition: form-data; name=\"seconds\"\r\n\r\n4\r\n--x\r\nContent-Disposition: form-data; name=\"size\"\r\n\r\n720x1280\r\n--x\r\nContent-Disposition: form-data; name=\"input_reference\"".to_vec();
        if file {
            input.extend_from_slice(b"; filename=\"reference.png\"");
        }
        input.extend_from_slice(b"\r\nContent-Type: image/png\r\n\r\n\0\xff\x01\x02\r\n--x--\r\n");
        let r = Request::post("/videos")
            .header("authorization", format!("Bearer 7.{}", "a".repeat(64)))
            .header("content-type", "multipart/form-data; boundary=x")
            .body(Full::new(Bytes::from(input)))
            .unwrap();
        let r = g.handle(r).await;
        assert_eq!(r.status(), if file { 200 } else { 400 });
        body(r).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    stop(&g).await;
}

#[path = "video_billing/itemized.rs"]
mod itemized;
