use super::*;
use crate::billing::video::*;
use serde_json::{Value, json};
static TEMP: AtomicU64 = AtomicU64::new(0);
fn config() -> AccountingConfig {
    AccountingConfig {
        reconciliation_file: None,
        prewarm_accounts: vec![1],
        journal: std::env::temp_dir().join(format!(
            "restai-video-ledger-{}-{}.jsonl",
            std::process::id(),
            TEMP.fetch_add(1, Relaxed)
        )),
        accounts: vec![AccountConfig {
            id: 1,
            currency: "USD".into(),
            initial_quanta: 100,
            grant_quanta: 100,
            daily_spend_quanta: None,
            monthly_spend_quanta: None,
            daily_tokens: None,
            monthly_tokens: None,
        }],
        models: vec![],
        speech_models: vec![],
        video_models: vec![],
        tariffs: Vec::new(),
        max_video_tasks: 16,
        max_pending: 32,
        batch_records: 32,
        flush_interval_ms: 1,
        credit_block_requests: 1,
    }
}
fn quote() -> VideoQuote {
    VideoPricing {
        tariff: None,
        model: "m".into(),
        provider: VideoProvider::Openai,
        currency: "USD".into(),
        price_version: 1,
        max_seconds: 4,
        max_videos: 1,
        rates: vec![VideoRate {
            resolution: "720x1280".into(),
            audio: None,
            per_second: "0.00000001".into(),
        }],
        refund_failed: false,
        refund_rejected: false,
    }
    .quote_dimensions(4, 1, "720x1280", None)
    .unwrap()
}
fn result(state: &str, seconds: u64) -> VideoResult {
    VideoResult::decode(VideoProvider::Openai,"m",&json!({"id":"v1","status":state,"model":"m","seconds":seconds.to_string(),"size":"720x1280"})).unwrap()
}
async fn reserve(a: &Arc<Accounting>) -> video::VideoJob {
    a.reserve_video(
        0,
        1,
        7,
        "scope".into(),
        quote(),
        Some(("key".into(), "hash".into())),
        "legacy",
        |_| Ok(()),
    )
    .await
    .unwrap()
    .0
}
async fn wait(mut predicate: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !predicate() {
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}
async fn stop(a: &Accounting) {
    a.stop();
    wait(|| a.status().closed).await;
    assert!(a.status().healthy);
}
#[tokio::test]
async fn video_holds_and_refunds_conserve_the_shared_token_wallet() {
    let c = config();
    let a = Accounting::start(&c).unwrap();
    let job = reserve(&a).await;
    assert!(matches!(
        a.reserve(0, 61 * QUANTUM, 1),
        Err(Rejection::GrantNotReady)
    ));
    let completed = a
        .video_observe(&job.reservation_id, result("completed", 2))
        .await
        .unwrap();
    assert_eq!(completed.charge_peta.as_deref(), Some("20000000"));
    let token = a.reserve(0, 80 * QUANTUM, 0).unwrap();
    drop(token);
    wait(|| a.status().pending == 0).await;
    assert_eq!(a.status().video_tasks, 1);
    assert_eq!(a.status().video_settled, 1);
    assert_eq!(a.status().video_unsettled, 0);
    for _ in 0..3 {
        a.video_observe(&job.reservation_id, result("completed", 2))
            .await
            .unwrap();
    }
    stop(&a).await;
    drop(a);
    let l = Ledger::open(&c).unwrap();
    let (day, month) = day_month();
    assert_eq!(l.available(1, day, month).unwrap().0, 80);
    assert_eq!(l.grants.values().map(|g| g.spent).sum::<u64>(), 20);
}
#[tokio::test]
async fn replay_rejects_modified_video_charge_instead_of_recrediting() {
    let c = config();
    let a = Accounting::start(&c).unwrap();
    let job = reserve(&a).await;
    a.video_observe(&job.reservation_id, result("completed", 2))
        .await
        .unwrap();
    stop(&a).await;
    drop(a);
    let input = std::fs::read_to_string(&c.journal).unwrap();
    let mut lines = Vec::new();
    for line in input.lines() {
        let mut e: Value = serde_json::from_str(line).unwrap();
        if e["change"]["charge_peta"].is_string() {
            e["change"]["charge_peta"] = json!("0");
        }
        lines.push(serde_json::to_string(&e).unwrap());
    }
    std::fs::write(&c.journal, format!("{}\n", lines.join("\n"))).unwrap();
    assert!(Accounting::start(&c).is_err());
}
#[tokio::test]
async fn day_rollover_and_restart_do_not_refund_a_pending_video() {
    let c = config();
    let a = Accounting::start(&c).unwrap();
    let job = reserve(&a).await;
    stop(&a).await;
    drop(a);
    let l = Ledger::open(&c).unwrap();
    let (day, month) = day_month();
    assert_eq!(l.available(1, day + 1, month + 1).unwrap().0, 60);
    drop(l);
    let a = Accounting::start(&c).unwrap();
    assert_eq!(a.status().video_unsettled, 1);
    let recovered = a.inspect_video(&job.reservation_id).await.unwrap();
    assert!(recovered.charge_peta.is_none());
    assert_eq!(recovered.quote, job.quote);
    stop(&a).await;
}
#[tokio::test]
async fn administrator_cannot_release_more_than_the_video_hold_or_change_settlement() {
    let c = config();
    let a = Accounting::start(&c).unwrap();
    let job = reserve(&a).await;
    assert!(
        a.reconcile_video(&job.reservation_id, "40000001", "supplier evidence")
            .await
            .is_err()
    );
    assert!(
        a.reconcile_video(&job.reservation_id, "0", "")
            .await
            .is_err()
    );
    a.reconcile_video(
        &job.reservation_id,
        "0",
        "supplier statement confirms no dispatch",
    )
    .await
    .unwrap();
    assert!(
        a.reconcile_video(&job.reservation_id, "1", "different evidence")
            .await
            .is_err()
    );
    assert_eq!(a.status().video_settled, 1);
    stop(&a).await;
}
#[tokio::test]
#[ignore = "subprocess helper invoked by video crash recovery test"]
async fn crash_video_child() {
    let mut c = config();
    c.journal = std::env::var_os("RESTAI_VIDEO_CRASH_JOURNAL")
        .expect("parent journal")
        .into();
    let a = Accounting::start(&c).unwrap();
    let job = reserve(&a).await;
    a.video_observe(&job.reservation_id, result("queued", 4))
        .await
        .unwrap();
    std::process::exit(0);
}
#[tokio::test]
async fn process_exit_preserves_video_identity_and_only_releases_proven_old_boot_difference() {
    let c = config();
    let module = module_path!().split_once("::").unwrap().1;
    let test = format!("{module}::crash_video_child");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test, "--ignored", "--nocapture"])
        .env("RESTAI_VIDEO_CRASH_JOURNAL", &c.journal)
        .spawn()
        .unwrap();
    let pid = child.id();
    let status = child.wait_with_output().unwrap().status;
    assert!(status.success());
    let lock = c.journal.with_extension("accounting.lock");
    assert_eq!(
        std::fs::read_to_string(&lock).unwrap().trim(),
        pid.to_string()
    );
    std::fs::remove_file(lock).unwrap();
    let a = Accounting::start(&c).unwrap();
    let job = a.video_lookup(1, 1, "scope", "v1").await.unwrap();
    assert_eq!(job.quote, quote());
    assert_eq!(a.status().video_unsettled, 1);
    a.video_observe(&job.reservation_id, result("completed", 2))
        .await
        .unwrap();
    stop(&a).await;
    drop(a);
    let l = Ledger::open(&c).unwrap();
    let (day, month) = day_month();
    assert_eq!(l.available(1, day, month).unwrap().0, 20);
    assert_eq!(l.grants.values().map(|g| g.spent).sum::<u64>(), 20);
    assert_eq!(
        l.grants
            .values()
            .map(|g| g.money - g.returned - g.spent)
            .sum::<u64>(),
        60
    );
}

#[cfg(feature = "postgres-ledger")]
#[test]
#[ignore = "requires isolated RESTAI_LEDGER_TEST_URL"]
fn postgres_ledger_video_submission_and_cross_node_poll_are_exactly_once() {
    let mut fixture = super::postgres_ledger::TestDb::create();
    let a = Accounting::start_with(&config(), fixture.db.clone()).unwrap();
    let b = Accounting::start_with(&config(), fixture.db.clone()).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (first, second) = tokio::join!(reserve(&a), reserve(&b));
        assert_eq!(first.reservation_id, second.reservation_id);
        let id = &first.reservation_id;
        let (one, two) = tokio::join!(
            b.video_observe(id, result("completed", 2)),
            a.video_observe(id, result("completed", 2))
        );
        assert_eq!(one.unwrap().charge_peta.as_deref(), Some("20000000"));
        assert_eq!(two.unwrap().charge_peta.as_deref(), Some("20000000"));
        assert!(a.video_observe(id, result("completed", 3)).await.is_err());
        stop(&a).await;
        stop(&b).await;
    });
    // The competing reservation is acknowledged as unsent.
    let (spent, held, available, _) = fixture.balances();
    assert_eq!((spent, held, available), (20, 0, 80));
}
