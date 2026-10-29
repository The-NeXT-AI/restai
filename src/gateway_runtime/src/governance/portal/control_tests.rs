use super::*;
fn scope(revision: u64, limits: RuntimeLimits) -> Scope {
    Scope {
        id: "key:1".into(),
        policy: VersionedLimits { revision, limits },
    }
}
#[test]
fn new_and_removed_policies_preserve_minute_debt_and_ignore_old_resolves() {
    let g = Arc::new(Governor::default());
    let one = RuntimeLimits {
        requests_per_minute: Some(1),
        ..Default::default()
    };
    drop(
        g.acquire(vec![scope(1, one.clone())], false, false, true, 0, 10)
            .unwrap(),
    );
    assert!(
        g.acquire(vec![scope(1, one.clone())], false, false, true, 0, 10)
            .is_err()
    );
    let two = RuntimeLimits {
        requests_per_minute: Some(2),
        ..Default::default()
    };
    drop(
        g.acquire(vec![scope(2, two.clone())], false, false, true, 0, 10)
            .unwrap(),
    );
    assert!(
        g.acquire(vec![scope(2, two)], false, false, true, 0, 10)
            .is_err()
    );
    assert!(
        g.acquire(vec![scope(1, one)], false, false, true, 0, 10)
            .is_err()
    );
    drop(
        g.acquire(
            vec![scope(3, RuntimeLimits::default())],
            false,
            false,
            true,
            0,
            10,
        )
        .unwrap(),
    );
    assert_eq!(g.buckets.lock().unwrap()["key:1"].requests, 3);
    assert!(
        g.acquire(
            vec![scope(
                4,
                RuntimeLimits {
                    requests_per_minute: Some(3),
                    ..Default::default()
                }
            )],
            false,
            false,
            true,
            0,
            10
        )
        .is_err()
    );
}
#[test]
fn reading_transitions_and_failed_multiscope_admission_do_not_leak_slots() {
    let g = Arc::new(Governor::default());
    let limits = RuntimeLimits {
        max_reading: Some(1),
        max_inflight: Some(1),
        ..Default::default()
    };
    let mut p = g
        .acquire(vec![scope(1, limits.clone())], true, false, false, 0, 10)
        .unwrap();
    assert!(
        g.acquire(vec![scope(1, limits.clone())], true, false, false, 0, 10)
            .is_err()
    );
    g.transition(&mut p).unwrap();
    let mut q = g
        .acquire(vec![scope(1, limits.clone())], true, false, false, 0, 10)
        .unwrap();
    assert!(g.transition(&mut q).is_err());
    drop(p);
    g.transition(&mut q).unwrap();
    drop(q);
    assert_eq!(g.buckets.lock().unwrap()["key:1"].inflight, 0);
    assert_eq!(g.buckets.lock().unwrap()["key:1"].reading, 0);
}
#[test]
fn tpm_is_conservative_across_policy_changes_and_refuses_capacity_growth() {
    let g = Arc::new(Governor::default());
    let limits = RuntimeLimits {
        tokens_per_minute: Some(10),
        ..Default::default()
    };
    drop(
        g.acquire(vec![scope(1, limits.clone())], false, false, false, 8, 1)
            .unwrap(),
    );
    assert!(
        g.acquire(vec![scope(2, limits)], false, false, false, 3, 1)
            .is_err()
    );
    let mut other = scope(3, RuntimeLimits::default());
    other.id = "key:2".into();
    assert!(g.acquire(vec![other], false, false, false, 0, 1).is_err());
    assert_eq!(g.buckets.lock().unwrap()["key:1"].tokens, 8);
}
#[test]
fn concurrent_workers_share_one_runtime_limit() {
    let g = Arc::new(Governor::default());
    let passed = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..16 {
            let g = g.clone();
            let passed = &passed;
            s.spawn(move || {
                if let Ok(p) = g.acquire(
                    vec![scope(
                        1,
                        RuntimeLimits {
                            requests_per_minute: Some(4),
                            ..Default::default()
                        },
                    )],
                    false,
                    false,
                    true,
                    0,
                    16,
                ) {
                    passed.fetch_add(1, Relaxed);
                    drop(p);
                }
            });
        }
    });
    assert_eq!(passed.load(Relaxed), 4);
}

#[test]
fn rejected_token_budget_does_not_spend_supplier_rpm_or_concurrency() {
    let g = Arc::new(Governor::default());
    let key = scope(
        1,
        RuntimeLimits {
            tokens_per_minute: Some(1),
            ..Default::default()
        },
    );
    let provider = Scope {
        id: "provider:lab".into(),
        policy: VersionedLimits {
            revision: 1,
            limits: RuntimeLimits {
                requests_per_minute: Some(1),
                max_inflight: Some(1),
                ..Default::default()
            },
        },
    };
    assert!(g.acquire_attempt(vec![key, provider], 2, 10).is_err());
    let bank = g.buckets.lock().unwrap();
    assert_eq!(bank["provider:lab"].requests, 0);
    assert_eq!(bank["provider:lab"].inflight, 0);
}

#[test]
fn canonical_media_policy_does_not_guess_from_arbitrary_tool_schema_strings() {
    let request:crate::protocol::GenerateRequest=serde_json::from_value(serde_json::json!({"model":"m","messages":[{"role":"user","content":[{"type":"media","value":{"kind":"image","mime_type":"image/png","source":{"type":"url","url":"https://example.test/image.png"}}}]}]})).unwrap();
    assert!(check_modalities(&request, &["text".into()]).is_err());
    assert!(check_modalities(&request, &["image".into()]).is_ok());
}

#[test]
fn permission_cache_keys_are_scoped_to_full_key_and_trusted_source_ip() {
    let fingerprint = hmac::Key::new(hmac::HMAC_SHA256, b"test-only-cache-key");
    let a = cache_digest(&fingerprint, "rk_7.secret", Some("127.0.0.1"));
    assert_eq!(
        a,
        cache_digest(&fingerprint, "rk_7.secret", Some("127.0.0.1"))
    );
    assert_ne!(
        a,
        cache_digest(&fingerprint, "rk_7.secret", Some("127.0.0.2"))
    );
    assert_ne!(
        a,
        cache_digest(&fingerprint, "rk_7.other", Some("127.0.0.1"))
    );
    assert_ne!(a, cache_digest(&fingerprint, "rk_7.secret", None));
}
