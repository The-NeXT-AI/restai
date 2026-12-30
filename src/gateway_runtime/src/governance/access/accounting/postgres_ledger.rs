//! Explicit opt-in: only an isolated loopback database named *_test.
use super::super::PostgresLedger;
use super::*;
use serde_json::json;
use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};

pub(super) struct TestDb {
    rt: tokio::runtime::Runtime,
    conn: PgConnection,
    pub(super) db: Database,
    id: String,
}
impl TestDb {
    pub(super) fn create() -> Self {
        let url = std::env::var("RESTAI_LEDGER_TEST_URL").expect("set RESTAI_LEDGER_TEST_URL");
        let opts: PgConnectOptions = url.parse().unwrap();
        assert!(
            matches!(opts.get_host(), "127.0.0.1" | "::1" | "[::1]")
                && opts.get_database().is_some_and(|s| s.ends_with("_test"))
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut conn = rt.block_on(PgConnection::connect_with(&opts)).unwrap();
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            rt.block_on(
                sqlx::raw_sql(include_str!("../../../../sql/postgres-ledger.sql"))
                    .execute(&mut conn),
            )
            .unwrap();
        });
        let id:String=rt.block_on(sqlx::query_scalar("INSERT INTO restai_ledger.roots(ledger_id) VALUES(gen_random_uuid()::text) RETURNING ledger_id").fetch_one(&mut conn)).unwrap();
        let db = Some((
            PostgresLedger {
                ledger_id: id.clone(),
                url_secret: "TEST_DB".into(),
                lease_quanta: 50,
                lease_tokens: 20,
            },
            url,
        ));
        Self { rt, conn, id, db }
    }
    pub(super) fn balances(&mut self) -> (i64, i64, i64, i64) {
        self.rt
            .block_on(
                sqlx::query_as(
                    "SELECT spent_quanta::bigint,held_quanta::bigint,available_quanta::bigint,
            (SELECT count(*) FROM restai_ledger.receipts WHERE ledger_id=$1)
            FROM restai_ledger.accounts WHERE ledger_id=$1 AND account_id=1",
                )
                .bind(&self.id)
                .fetch_one(&mut self.conn),
            )
            .unwrap()
    }
    fn credit(&mut self, amount: i64) -> sqlx::Result<bool> {
        self.rt.block_on(
            sqlx::query_scalar("SELECT restai_ledger.credit($1,1,'USD',$2::bigint,'payment-123')")
                .bind(&self.id)
                .bind(amount)
                .fetch_one(&mut self.conn),
        )
    }
}

fn until(mut check: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "writer did not converge"
        );
        thread::sleep(Duration::from_millis(5));
    }
}
fn stop(a: &Accounting) {
    a.stop();
    until(|| a.status().closed);
    assert!(a.status().healthy);
}
fn limited() -> AccountingConfig {
    let mut c = tests::config();
    c.accounts[0].initial_quanta = 100;
    c.accounts[0].daily_tokens = Some(40);
    c
}
#[test]
#[ignore = "requires isolated RESTAI_LEDGER_TEST_URL"]
fn concurrent_nodes_conserve_balance_and_share_refills() {
    let mut fixture = TestDb::create();
    let start = || Accounting::start_with(&limited(), fixture.db.clone()).unwrap();
    let (a, b) = thread::scope(|s| {
        let other = s.spawn(start);
        (start(), other.join().unwrap())
    });
    assert_eq!(fixture.balances(), (0, 100, 0, 0));
    let extra = Accounting::start_with(&limited(), fixture.db.clone()).unwrap();
    assert!(extra.reserve(0, QUANTUM, 1).is_err());
    let pay = |a: &Arc<Accounting>| {
        let mut r = a.reserve(0, 50 * QUANTUM, 20).unwrap();
        r.dispatched();
        assert!(a.reserve(0, QUANTUM, 1).is_err());
        let usage = TokenCounts {
            input: Some(8),
            output: Some(2),
            ..Default::default()
        };
        r.final_usage(usage, 35 * QUANTUM).unwrap();
        assert!(r.final_usage(usage, 35 * QUANTUM).is_err());
    };
    thread::scope(|s| {
        s.spawn(|| pay(&a));
        s.spawn(|| pay(&b));
    });
    until(|| a.status().settled == 1 && b.status().settled == 1);
    stop(&a);
    stop(&b);
    assert_eq!(fixture.balances(), (70, 0, 30, 2));
    let mut reservation = None;
    until(|| {
        reservation = extra.reserve(0, 30 * QUANTUM, 20).ok();
        reservation.is_some()
    });
    drop(reservation); // UNSENT
    stop(&extra);
    assert_eq!(fixture.balances(), (70, 0, 30, 3));
    assert!(fixture.credit(70).unwrap());
    assert!(!fixture.credit(70).unwrap());
    assert!(fixture.credit(71).is_err());
    assert_eq!(fixture.balances(), (70, 0, 100, 3));
    let mut mismatch = limited();
    mismatch.accounts[0].initial_quanta += 1;
    assert!(Accounting::start_with(&mismatch, fixture.db.clone()).is_err());
    let c = Accounting::start_with(&limited(), fixture.db.clone()).unwrap();
    assert_eq!(fixture.balances(), (70, 50, 50, 3));
    assert!(c.reserve(0, QUANTUM, 21).is_err());
    stop(&c);
}

fn price(boot: [u8; 16]) -> Event {
    Event::PriceBook {
        boot,
        models: vec![serde_json::from_value(json!({
        "model":"text","price_version":1,"max_input_tokens":10,"max_output_tokens":5,
        "pricing":{"currency":"USD","input_per_million":"0.001","output_per_million":"0.002"}
    })).unwrap()],
        tariffs: vec![],
        speech_models: vec![],
        video_models: vec![],
    }
}
fn sample() -> CompletionRecord {
    CompletionRecord {
        reconcile_output_cap: Some(5),
        funded_input: None,
        rating: None,
        realtime: None,
        speech: None,
        boot: [1; 16],
        sequence: 1,
        grant_id: 1,
        tenant_id: 1,
        credential_id: 7,
        account_id: 1,
        model_index: 0,
        price_version: 1,
        reserved_quanta: 20,
        reserved_tokens: 15,
        charge_peta: None,
        usage: Default::default(),
        outcome: Outcome::Unknown,
    }
}
#[test]
#[ignore = "requires isolated RESTAI_LEDGER_TEST_URL"]
fn outbox_recovery_before_and_after_commit_and_cross_node_resolution() {
    let mut db = TestDb::create();
    let cfg = limited();
    let open = || Ledger::open_with(&cfg, db.db.clone()).unwrap();
    let mut l = open();
    l.append(&price([1; 16])).unwrap();
    l.append(&Event::Grant {
        id: 1,
        boot: [1; 16],
        account: 1,
        day: 1,
        month: 1,
        money: 40,
        tokens: 30,
    })
    .unwrap();
    let mut other = Ledger::open_with(&limited(), db.db.clone()).unwrap();
    other.append(&price([2; 16])).unwrap();
    l.stage_batch(&[sample()]).unwrap();
    drop(l); // died before COMMIT
    let mut l = open();
    assert_eq!(l.last_batch, 1);
    let mut paid = sample();
    paid.sequence = 2;
    paid.outcome = Outcome::Final;
    paid.usage = TokenCounts {
        input: Some(4),
        output: Some(2),
        ..Default::default()
    };
    paid.charge_peta = Some(8 * QUANTUM);
    l.stage_batch(&[paid.clone()]).unwrap();
    l.append(&Event::Batch {
        id: 2,
        records: vec![paid.clone()],
    })
    .unwrap();
    drop(l); // COMMIT succeeded but the outbox ACK was lost
    let mut l = open();
    assert_eq!(l.last_batch, 2);
    let receipt = cfg.journal.with_extension("proof");
    std::fs::write(&receipt,serde_json::to_vec(&json!([{
        "event_id":format!("{:032x}:1",u128::from_be_bytes([1;16])),"receipt_id":"one","grant_id":1,
        "account_id":1,"model":"text","currency":"USD","price_version":1,
        "result":{"outcome":"FINAL","input":4,"output":2,"total":6,"cached":0,"created":0}
    }])).unwrap()).unwrap();
    assert_eq!(other.reconcile(&receipt).unwrap(), (1, 1));
    assert_eq!(l.reconcile(&receipt).unwrap(), (0, 0));
    assert_eq!(l.grants[&1].spent, 16);
    assert_eq!(l.grants[&1].unknown, 0);
    paid.charge_peta = Some(9 * QUANTUM);
    l.stage_batch(&[paid]).unwrap();
    drop(l);
    assert!(Ledger::open_with(&cfg, db.db.clone()).is_err());
    assert_eq!(db.balances(), (16, 12, 72, 2));
}

#[test]
#[ignore = "requires isolated RESTAI_LEDGER_TEST_URL"]
fn journal_and_database_authorities_never_overlap() {
    let db = TestDb::create();
    let cfg = limited();
    drop(Ledger::open(&cfg).unwrap());
    let original = std::fs::read(&cfg.journal).unwrap();
    assert!(Ledger::open_with(&cfg, db.db.clone()).is_err());
    assert_eq!(std::fs::read(&cfg.journal).unwrap(), original);
    let cfg = limited();
    drop(Ledger::open_with(&cfg, db.db.clone()).unwrap());
    assert!(Ledger::open(&cfg).is_err());
    assert!(Ledger::open_with(&cfg, TestDb::create().db).is_err());
}

#[test]
#[ignore = "requires isolated RESTAI_LEDGER_TEST_URL"]
fn duplicate_receipt_rolls_back_the_entire_database_batch() {
    let mut db = TestDb::create();
    let cfg = limited();
    let mut ledger = Ledger::open_with(&cfg, db.db.clone()).unwrap();
    assert!(Ledger::open_with(&cfg, db.db.clone()).is_err());
    ledger.append(&price([1; 16])).unwrap();
    ledger
        .append(&Event::Grant {
            id: 1,
            boot: [1; 16],
            account: 1,
            day: 1,
            month: 1,
            money: 80,
            tokens: 40,
        })
        .unwrap();
    let mut r = sample();
    r.outcome = Outcome::Final;
    r.usage = TokenCounts {
        input: Some(4),
        output: Some(2),
        ..Default::default()
    };
    r.charge_peta = Some(8 * QUANTUM);
    ledger
        .append(&Event::Batch {
            id: 1,
            records: vec![r.clone()],
        })
        .unwrap();
    let mut fresh = r.clone();
    fresh.sequence = 2;
    // Both records fit the grant. The database unique receipt must abort
    // both the new debit and the attempted replay of the previous one.
    assert!(
        ledger
            .append(&Event::Batch {
                id: 2,
                records: vec![fresh.clone(), r]
            })
            .is_err()
    );
    drop(ledger);
    assert_eq!(db.balances(), (8, 72, 20, 1));
    let mut l = Ledger::open_with(&cfg, db.db.clone()).unwrap();
    assert_eq!(l.last_batch, 1);
    l.append(&Event::Batch {
        id: 2,
        records: vec![fresh],
    })
    .unwrap();
    assert_eq!(db.balances(), (16, 64, 20, 2));
}

#[test]
fn remote_ledger_requires_verified_tls_without_echoing_secrets() {
    let cfg = PostgresLedger {
        ledger_id: "native".into(),
        url_secret: "PG_URL".into(),
        lease_quanta: 100,
        lease_tokens: 10,
    };
    let result = postgres::Store::connect(
        cfg,
        "postgresql://test:private@example.invalid:5432/test?sslmode=prefer",
    );
    let err = result.err().unwrap().to_string();
    assert!(err.contains("verify-full"));
    assert!(!err.contains("private"));
}

#[test]
#[ignore = "requires isolated RESTAI_LEDGER_TEST_URL"]
fn smaller_refill_after_failed_lease_uses_remaining_balance() {
    let mut db = TestDb::create();
    let a = Accounting::start_with(&limited(), db.db.clone()).unwrap();
    let mut r = a.reserve(0, 40 * QUANTUM, 1).unwrap();
    r.dispatched();
    r.final_usage(
        TokenCounts {
            input: Some(1),
            output: Some(0),
            ..Default::default()
        },
        40 * QUANTUM,
    )
    .unwrap();
    drop(r);
    until(|| a.status().pending == 0);
    assert!(a.reserve(0, 70 * QUANTUM, 1).is_err());
    until(|| {
        matches!(
            a.reserve(0, 70 * QUANTUM, 1),
            Err(Rejection::InsufficientBalance)
        )
    });
    until(|| match a.reserve(0, 20 * QUANTUM, 1) {
        Ok(_) => true,
        Err(Rejection::GrantNotReady) => false,
        Err(e) => panic!("unexpected rejection: {e:?}"),
    });
    stop(&a);
    assert_eq!(db.balances(), (40, 0, 60, 2));
}
