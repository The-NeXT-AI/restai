use restai_kernel::billing::speech::*;
use restai_kernel::protocol::operations::speech_ws::{Backend, Session};
use serde_json::{Value, json};
fn price(unit: Unit) -> Pricing {
    Pricing {
        model: "m".into(),
        unit,
        currency: "CNY".into(),
        price_version: 1,
        per_unit: "0.000001234".into(),
        max_units: 1000,
        billing_increment: 1,
        minimum_units: 0,
    }
}
fn event(kind: &str) -> Value {
    json!({"header":{"task_id":"id","event":kind},"payload":{}})
}
fn asr(units: Option<Value>) -> Value {
    let mut v = event("result-generated");
    v["payload"]["output"] = json!({"sentence":{"begin_time":0,"text":"hi","sentence_end":true}});
    if let Some(units) = units {
        v["payload"]["usage"] = json!({"duration":units});
    }
    v
}
fn tts(kind: &str, units: Option<Value>) -> Value {
    let mut v = event(kind);
    if kind == "result-generated" {
        v["payload"]["output"] = json!({"type":"sentence-end"});
    }
    if let Some(units) = units {
        v["payload"]["usage"] = json!({"characters":units});
    }
    v
}
#[test]
fn exact_decimal_price_and_explicit_rounding_never_use_float() {
    let p = price(Unit::Characters);
    assert_eq!(p.cost(3).unwrap(), 3_702_000_000);
    let mut p = price(Unit::Seconds);
    p.per_unit = "0.001".into();
    p.minimum_units = 5;
    p.billing_increment = 10;
    assert_eq!(p.billed_units(0).unwrap(), 10);
    assert_eq!(p.billed_units(11).unwrap(), 20);
    assert_eq!(p.cost(11).unwrap(), 20_000_000_000_000);
    assert!(p.cost(1001).is_err());
    assert_eq!(p.upper_bound().unwrap(), 1_000_000_000_000_000);
}
#[test]
fn invalid_price_precision_bounds_and_currency_are_rejected() {
    for (key, value) in [
        ("per_unit", json!("-1")),
        ("per_unit", json!("0.0000000001")),
        ("max_units", json!(0)),
        ("billing_increment", json!(0)),
        ("minimum_units", json!(1001)),
        ("currency", json!("")),
        ("price_version", json!(0)),
    ] {
        let mut v = serde_json::to_value(price(Unit::Seconds)).unwrap();
        v[key] = value;
        let p: Pricing = serde_json::from_value(v).unwrap();
        assert!(p.validate().is_err(), "{key}");
    }
}
#[test]
fn explicit_zero_price_still_requires_real_usage_evidence() {
    let mut p = price(Unit::Characters);
    p.per_unit = "0".into();
    assert_eq!(p.cost(2).unwrap(), 0);
    assert!(Usage::default().final_cost(&p).is_err());
}
#[test]
fn tts_cumulative_snapshots_are_not_added_and_terminal_usage_is_required() {
    let mut m = Meter::new(Unit::Characters);
    m.observe(&tts("result-generated", Some(json!(3))), false)
        .unwrap();
    m.observe(&tts("result-generated", Some(json!(3))), true)
        .unwrap();
    m.observe(&tts("result-generated", Some(json!(5))), true)
        .unwrap();
    assert_eq!(m.usage().observed_units, Some(5));
    assert!(!m.usage().complete);
    m.observe(&tts("task-finished", Some(json!(7))), true)
        .unwrap();
    assert_eq!(m.usage().final_units, Some(7));
    assert_eq!(
        m.usage().final_cost(&price(Unit::Characters)).unwrap(),
        8_638_000_000
    );
}
#[test]
fn tts_early_snapshot_cannot_substitute_for_missing_terminal_characters() {
    let mut m = Meter::new(Unit::Characters);
    m.observe(&tts("result-generated", Some(json!(5))), true)
        .unwrap();
    m.observe(&tts("task-finished", None), true).unwrap();
    assert!(!m.usage().complete);
    assert!(m.usage().final_cost(&price(Unit::Characters)).is_err());
}
#[test]
fn asr_requires_post_input_snapshot_and_terminal_and_never_sums_durations() {
    let mut m = Meter::new(Unit::Seconds);
    m.observe(&asr(Some(json!(3))), false).unwrap();
    m.observe(&event("task-finished"), true).unwrap();
    assert!(!m.usage().complete);
    let mut m = Meter::new(Unit::Seconds);
    m.observe(&asr(Some(json!(3))), false).unwrap();
    m.observe(&asr(Some(json!(5))), true).unwrap();
    m.observe(&event("task-finished"), true).unwrap();
    assert_eq!(m.usage().final_units, Some(5));
    assert!(m.usage().complete);
}
#[test]
fn explicit_zero_usage_is_not_the_same_as_a_missing_field() {
    let mut m = Meter::new(Unit::Characters);
    m.observe(&tts("task-finished", Some(json!(0))), true)
        .unwrap();
    assert_eq!(m.usage().final_cost(&price(Unit::Characters)).unwrap(), 0);
    let mut m = Meter::new(Unit::Seconds);
    m.observe(&asr(None), true).unwrap();
    m.observe(&event("task-finished"), true).unwrap();
    assert!(!m.usage().complete);
}
#[test]
fn negative_fractional_string_null_and_regressed_usage_fail_closed() {
    for value in [json!(-1), json!(1.5), json!("3"), json!(null)] {
        let mut m = Meter::new(Unit::Seconds);
        assert!(m.observe(&asr(Some(value)), true).is_err());
    }
    let mut m = Meter::new(Unit::Characters);
    m.observe(&tts("result-generated", Some(json!(5))), true)
        .unwrap();
    assert!(
        m.observe(&tts("task-finished", Some(json!(4))), true)
            .is_err()
    );
}
#[test]
fn wrong_unit_and_tts_usage_at_partial_boundary_are_rejected() {
    let mut m = Meter::new(Unit::Seconds);
    assert!(
        m.observe(&tts("task-finished", Some(json!(3))), true)
            .is_err()
    );
    let mut v = tts("result-generated", Some(json!(3)));
    v["payload"]["output"]["type"] = json!("sentence-begin");
    let mut m = Meter::new(Unit::Characters);
    assert!(m.observe(&v, true).is_err());
}
#[test]
fn asr_partial_and_heartbeat_snapshots_are_progress_not_final_evidence() {
    for heartbeat in [false, true] {
        for input_finished in [false, true] {
            let mut m = Meter::new(Unit::Seconds);
            m.require_coverage(3);
            let mut v = asr(Some(json!(3)));
            v["payload"]["output"]["sentence"]["sentence_end"] = json!(heartbeat);
            if heartbeat {
                v["payload"]["output"]["sentence"]["heartbeat"] = json!(true);
            }
            m.observe(&v, input_finished).unwrap();
            assert_eq!(m.usage().observed_units, Some(3));
            assert!(!m.usage().observed_after_input);
            assert!(!m.usage().complete);
            m.observe(&event("task-finished"), true).unwrap();
            assert!(!m.usage().complete);
            assert!(m.usage().final_units.is_none());
            assert!(m.usage().final_cost(&price(Unit::Seconds)).is_err());
        }
    }
}
#[test]
fn asr_progress_is_cumulative_and_can_finish_with_trusted_final_usage() {
    for terminal_usage in [false, true] {
        let mut m = Meter::new(Unit::Seconds);
        m.require_coverage(5);
        for (duration, heartbeat) in [(1, false), (2, true), (2, false), (3, true)] {
            let mut v = asr(Some(json!(duration)));
            v["payload"]["output"]["sentence"]["sentence_end"] = json!(false);
            v["payload"]["output"]["sentence"]["heartbeat"] = json!(heartbeat);
            m.observe(&v, true).unwrap();
            assert!(!m.usage().complete);
        }
        let mut terminal = event("task-finished");
        if terminal_usage {
            terminal["payload"]["usage"] = json!({"duration":5});
        } else {
            m.observe(&asr(Some(json!(5))), true).unwrap();
        }
        m.observe(&terminal, true).unwrap();
        assert_eq!(m.usage().observed_units, Some(5));
        assert_eq!(m.usage().final_units, Some(5));
        assert!(m.usage().complete);
        assert_eq!(
            m.usage().final_cost(&price(Unit::Seconds)).unwrap(),
            price(Unit::Seconds).cost(5).unwrap()
        );
    }
}
#[test]
fn asr_progress_after_a_final_sentence_invalidates_stale_terminal_evidence() {
    for heartbeat in [false, true] {
        let mut m = Meter::new(Unit::Seconds);
        m.observe(&asr(Some(json!(5))), true).unwrap();
        assert!(m.usage().observed_after_input);
        let mut progress = asr(Some(json!(6)));
        progress["payload"]["output"]["sentence"]["sentence_end"] = json!(heartbeat);
        progress["payload"]["output"]["sentence"]["heartbeat"] = json!(heartbeat);
        m.observe(&progress, true).unwrap();
        assert!(!m.usage().observed_after_input);
        m.observe(&event("task-finished"), true).unwrap();
        assert!(!m.usage().complete);
        assert!(m.usage().final_units.is_none());
    }
}
#[test]
fn malformed_or_regressed_asr_progress_is_still_rejected() {
    for heartbeat in [false, true] {
        let progress = |duration: Value| {
            let mut v = asr(Some(duration));
            v["payload"]["output"]["sentence"]["sentence_end"] = json!(false);
            v["payload"]["output"]["sentence"]["heartbeat"] = json!(heartbeat);
            v
        };
        for units in [json!(-1), json!(1.5), json!("3"), json!(null)] {
            let mut m = Meter::new(Unit::Seconds);
            assert!(m.observe(&progress(units), true).is_err());
        }
        let mut m = Meter::new(Unit::Seconds);
        m.observe(&progress(json!(5)), false).unwrap();
        assert!(m.observe(&progress(json!(4)), true).is_err());
        assert!(!m.usage().complete);
    }
}
#[test]
fn escaped_duplicate_usage_cannot_override_supplier_evidence() {
    let mut s = Session::new(Backend::Cosyvoice, "id".into(), 1024);
    s.server(&event("task-started")).unwrap();
    s.input_finished().unwrap();
    assert!(s.server_json(br#"{"header":{"task_id":"id","event":"task-finished"},"payload":{"usage":{"characters":1,"\u0063haracters":0}}}"#).is_err());
}
#[test]
fn wire_parser_preserves_supplier_usage_without_text_audio_or_tokens() {
    let mut s = Session::new(Backend::Paraformer, "id".into(), 1024);
    s.server(&event("task-started")).unwrap();
    s.input_finished().unwrap();
    s.server_json(&serde_json::to_vec(&asr(Some(json!(5)))).unwrap())
        .unwrap();
    s.server_json(&serde_json::to_vec(&event("task-finished")).unwrap())
        .unwrap();
    assert!(s.billing_usage().complete);
    assert_eq!(s.billing_usage().final_units, Some(5));
    let evidence = serde_json::to_string(s.billing_usage()).unwrap();
    assert!(!evidence.contains("hi"));
    assert!(!evidence.contains("tokens"));
}
#[test]
fn stale_asr_snapshot_cannot_settle_audio_it_does_not_cover() {
    let mut m = Meter::new(Unit::Seconds);
    m.require_coverage(10);
    m.observe(&asr(Some(json!(3))), true).unwrap();
    m.observe(&event("task-finished"), true).unwrap();
    assert!(!m.usage().complete);
    let mut m = Meter::new(Unit::Seconds);
    m.require_coverage(10);
    m.observe(&asr(Some(json!(12))), true).unwrap();
    m.observe(&event("task-finished"), true).unwrap();
    assert_eq!(m.usage().final_units, Some(12));
}
#[test]
fn extra_usage_units_and_nonobject_usage_are_not_silently_dropped() {
    for usage in [
        json!({"duration":3,"extra_fee":1}),
        json!([]),
        json!("private"),
    ] {
        let mut v = asr(None);
        v["payload"]["usage"] = usage;
        let mut meter = Meter::new(Unit::Seconds);
        assert!(meter.observe(&v, true).is_err());
        let mut s = Session::new(Backend::Paraformer, "id".into(), 1024);
        s.server(&event("task-started")).unwrap();
        s.input_finished().unwrap();
        assert!(s.server_json(&serde_json::to_vec(&v).unwrap()).is_err());
    }
}
