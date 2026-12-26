use super::*;

fn setup(path: PathBuf, tokens: bool) -> AccessConfig {
    let mut p = policy(path);
    let a = p.accounting.as_mut().unwrap();
    let price = &mut a.video_models[0].pricing;
    price.rates[0].per_second.clear();
    let (profile, meter, unit, maximum, amount, per) = if tokens {
        a.accounts[0].daily_tokens = Some(40000);
        for tenant in &mut p.tenants {
            tenant.tokens_per_minute = Some(30000);
        }
        (
            "video-tokens",
            "video.output.tokens",
            "token",
            "30000",
            "50",
            "1000000",
        )
    } else {
        (
            "video-duration",
            "video.output.duration",
            "millisecond",
            "8000",
            "0.1",
            "1000",
        )
    };
    price.tariff=Some(serde_json::from_value(json!({"price":{
        "version":1,"currency":"USD","profile":profile,"components":[{
            "id":"video","meter":meter,"unit":unit,"maximum":maximum,"minimum":"0","quantum":"1",
            "scope":"request","maxAssets":1,
            "rates":[{"when":{"resolution":"720x1280"},"amount":amount,"per":per}]
        }]
    }})).unwrap());
    p
}

#[tokio::test]
async fn itemized_duration_price_is_pinned_across_restart_and_duplicate_polls() {
    let file = path();
    let provider = mock(|r| async move {
        Response::new(json_body(if r.method() == "POST" {
            queued("video_1")
        } else {
            completed("video_1", 2)
        }))
    })
    .await;
    let mut p = setup(file.clone(), false);
    let g = build(configuration(&provider.url, p.clone())).await;
    let response = g.handle(create()).await;
    assert_eq!(response.status(), 200);
    let id = response.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    drop(body(response).await);
    stop(&g).await;
    let price = &mut p.accounting.as_mut().unwrap().video_models[0].pricing;
    price.price_version = 2;
    let t = price.tariff.as_mut().unwrap();
    t.price.version = 2;
    t.price.components[0].rates[0].amount = "0.2".into();
    let g = build(configuration(&provider.url, p.clone())).await;
    let poll = || g.handle(request("GET", "/videos/video_1", 7, None));
    let (a, b) = tokio::join!(poll(), poll());
    for reply in [a, b] {
        assert_eq!(reply.status(), 200);
        drop(body(reply).await);
    }
    let job = g.control().video_task(&id).await.unwrap();
    assert_eq!(job.reserved_quanta, 400_000_000);
    assert_eq!(job.charge_peta.as_deref(), Some("200000000000000"));
    let s = job.statement.unwrap();
    assert_eq!(s.version, 1);
    assert_eq!(s.amount, "0.2");
    assert_eq!(s.lines[0].actual_quantity.as_deref(), Some("2000"));
    stop(&g).await;
    let wal = events(&file);
    assert_eq!(
        wal.iter()
            .filter(|e| e["change"]["statement"].is_object())
            .count(),
        1
    );
    let c = configuration(&provider.url, p);
    let g = build(c.clone()).await;
    assert_eq!(
        g.control()
            .video_task(&id)
            .await
            .unwrap()
            .statement
            .as_deref(),
        Some(s.as_ref())
    );
    stop(&g).await;

    // An altered reservation must disagree with its original boot price book,
    // even if the replacement price rounds to the same wallet amount.
    let mut changed = events(&file);
    let event = changed
        .iter_mut()
        .find(|e| e["change"]["kind"] == "Reserve")
        .unwrap();
    event["change"]["job"]["quote"]["sale"]["tariff"]["price"]["components"][0]["id"] =
        json!("renamed");
    let wal = changed
        .into_iter()
        .map(|v| v.to_string() + "\n")
        .collect::<String>();
    std::fs::write(&file, wal).unwrap();
    assert!(try_build(c).await.is_err());
}

#[tokio::test]
async fn itemized_video_tokens_stay_frozen_until_usage_and_restore_quota_on_replay() {
    let file = path();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let provider = mock(move |r| {
        let counter = count.clone();
        async move {
            let mut v = if r.method() == "POST" {
                queued("video_1")
            } else {
                completed("video_1", 4)
            };
            if r.method() == "GET" {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                if n == 1 {
                    v = completed("video_1", 2); // Cannot revise an existing terminal duration.
                }
                if n > 0 {
                    v["usage"] = json!({"completion_tokens":20000,"total_tokens":20000});
                }
            }
            Response::new(json_body(v))
        }
    })
    .await;
    let config = configuration(&provider.url, setup(file.clone(), true));
    let g = build(config.clone()).await;
    let keyed = || {
        let mut r = create();
        r.headers_mut()
            .insert("idempotency-key", "token-sale".parse().unwrap());
        r
    };
    let r = g.handle(keyed()).await;
    assert_eq!(r.status(), 200);
    let id = r.headers()["x-restai-video-reservation"]
        .to_str()
        .unwrap()
        .to_owned();
    drop(body(r).await);
    let replay = g.handle(keyed()).await;
    assert_eq!(replay.headers()["x-restai-idempotent-replay"], "true");
    drop(body(replay).await);
    for n in 0..4 {
        let r = g.handle(request("GET", "/videos/video_1", 7, None)).await;
        assert_eq!(r.status(), if n == 1 { 409 } else { 200 });
        drop(body(r).await);
        let job = g.control().video_task(&id).await.unwrap();
        assert_eq!(job.reserved_tokens, 30000);
        if n < 2 {
            assert!(job.charge_peta.is_none() && job.statement.is_none());
        } else {
            assert_eq!(job.charge_peta.as_deref(), Some("1000000000000000"));
            assert_eq!(job.statement.unwrap().lines[0].billable_quantity, "20000");
        }
    }
    stop(&g).await;
    let g = build(config).await;
    assert_eq!(g.control().status().accounting.unwrap().video_settled, 1);
    // With 20,000 tokens left a second 30,000-token hold cannot be admitted.
    assert!(!g.handle(create()).await.status().is_success());
    stop(&g).await;
    assert_eq!(
        events(&file)
            .iter()
            .filter(|e| e["change"]["statement"].is_object())
            .count(),
        1
    );
}
