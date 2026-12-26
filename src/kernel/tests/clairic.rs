#![cfg(feature = "protocol-cloudflare")]
use restai_kernel::{billing::BillingRecord, protocol::builtin_adapter};

#[test]
fn native_operation_is_json_only_and_usage_is_not_a_prepaid_bound() {
    let adapter = builtin_adapter("cloudflare-clairic").unwrap();
    let spec = adapter.operation().unwrap();
    assert_eq!(spec.method(), "POST");
    assert!(spec.model_in_body());
    assert!(!spec.upload());
    assert!(adapter.metering_capabilities().trusted_usage);
    assert!(!adapter.metering_capabilities().bounded_text_tools);
}

#[test]
fn observes_direct_or_wrapped_usage_without_counting_breakdowns_twice() {
    let adapter = builtin_adapter("cloudflare-clairic").unwrap();
    let mut record = BillingRecord::default();
    for body in [
        br#"{"usage":{"input_tokens":655,"output_tokens":0,"state_tokens":61,"schema_tokens":472,"passes":3}}"#.as_slice(),
        br#"{"success":true,"result":{"usage":{"input_tokens":655,"output_tokens":0}}}"#,
    ] {
        adapter.observe_usage(&mut record, body).unwrap();
        assert_eq!(record.input_tokens, Some(655));
        assert_eq!(record.output_tokens, Some(0));
        assert_eq!(record.total_tokens(), Some(655));
    }
}

#[test]
fn invalid_or_ambiguous_usage_never_overwrites_prior_observation() {
    let valid = BillingRecord {
        input_tokens: Some(10),
        output_tokens: Some(2),
        ..Default::default()
    };
    for body in [
        br#"{"success":false,"result":{"usage":{"input_tokens":7,"output_tokens":0}}}"#.as_slice(),
        br#"{"result":{"usage":{"input_tokens":7,"output_tokens":0}},"res\u0075lt":{}}"#,
        br#"{"result":{},"usage":{"input_tokens":7,"output_tokens":0}}"#,
        br#"{"usage":{"input_tokens":7,"input_tokens":8,"output_tokens":0}}"#,
        br#"{"usage":{"input_tokens":7,"output_tokens":0},"us\u0061ge":null}"#,
        br#"{"usage":{"input_tokens":7}}"#,
        br#"{"usage":{"input_tokens":-7,"output_tokens":0}}"#,
        br#"{"usage":{"input_tokens":7,"output_tokens":0,"total_tokens":8}}"#,
        br#"{"errors":[{"code":42}],"result":{"usage":{"input_tokens":7,"output_tokens":0}}}"#,
        br#"{"result":{"error":"failed","usage":{"input_tokens":7,"output_tokens":0}}}"#,
        br#"{"usage":{"input_tokens":18446744073709551615,"output_tokens":1}}"#,
    ] {
        let mut usage = valid.clone();
        assert!(
            usage.observe("cloudflare-clairic", body).is_err(),
            "{}",
            String::from_utf8_lossy(body)
        );
        assert_eq!(usage, valid);
    }
    let mut usage = BillingRecord::default();
    usage
        .observe("cloudflare-clairic", br#"{"result":{"answers":{}}}"#)
        .unwrap();
    assert_eq!(usage.total_tokens(), None);
}

#[test]
fn embedded_media_item_and_size_limits_apply_together() {
    use bytes::Bytes;
    let check = |images: usize, pdfs: usize| {
        let b = serde_json::json!({"model":"clairic","fields":{"x":{"type":"text"}},
            "images":vec!["data:image/png;base64,AA==";images],
            "documents":vec!["data:application/pdf;base64,AA==";pdfs]});
        restai_kernel::protocol::operations::clairic::rewrite_json(
            Bytes::from(b.to_string()),
            "clairic",
            &Bytes::from_static(br#""clairic""#),
            1 << 24,
        )
    };
    assert!(check(5, 0).is_ok());
    assert!(check(31, 1).is_ok());
    assert!(check(32, 1).is_err());
    assert!(check(33, 0).is_err());
    let b = serde_json::json!({"fields":{"x":{"type":"text"}},"images":[{"content_type":"image/jpeg","base64":"AAAA".repeat(1_398_102)}]});
    assert!(
        restai_kernel::protocol::operations::clairic::rewrite_json(
            Bytes::from(b.to_string()),
            "clairic",
            &Bytes::from_static(br#""clairic""#),
            1 << 24
        )
        .is_err()
    );
}
