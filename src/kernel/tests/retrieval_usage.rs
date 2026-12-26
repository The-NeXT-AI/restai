#![cfg(feature = "protocol-openai")]
use restai_kernel::{billing::BillingRecord, protocol::builtin_adapter};

#[test]
fn uses_only_supplier_billed_text_counts() {
    for (protocol, bytes, count) in [
        (
            "openai-embeddings",
            br#"{"usage":{"prompt_tokens":5,"total_tokens":5}}"#.as_slice(),
            5,
        ),
        (
            "cohere-embeddings",
            br#"{"meta":{"billed_units":{"input_tokens":6},"tokens":{"input_tokens":32}}}"#,
            6,
        ),
        (
            "dashscope-embeddings",
            br#"{"usage":{"input_tokens":7,"image_tokens":0}}"#,
            7,
        ),
    ] {
        let mut usage = BillingRecord::default();
        let adapter = builtin_adapter(protocol).unwrap();
        assert!(adapter.metering_capabilities().trusted_usage);
        assert!(!adapter.metering_capabilities().bounded_text_tools);
        adapter.observe_usage(&mut usage, bytes).unwrap();
        assert_eq!(usage.input_tokens, Some(count));
        assert_eq!(usage.output_tokens, Some(0));
    }
}

#[test]
fn incompatible_and_ambiguous_units_do_not_produce_a_text_charge() {
    for (protocol, bytes) in [
        (
            "cohere-embeddings",
            br#"{"meta":{"billed_units":{"input_tokens":7,"images":1}}}"#.as_slice(),
        ),
        (
            "cohere-embeddings",
            br#"{"meta":{"billed_units":{"input_tokens":7,"input_tokens":9}}}"#,
        ),
        (
            "openai-embeddings",
            br#"{"usage":{"prompt_tokens":7,"total_tokens":10}}"#,
        ),
        (
            "dashscope-embeddings",
            br#"{"usage":{"input_tokens":7,"image_tokens":8}}"#,
        ),
        (
            "dashscope-embeddings",
            br#"{"output":{"embeddings":[{"index":0,"type":"fused"}]},"usage":{"total_tokens":7}}"#,
        ),
        (
            "dashscope-embeddings",
            br#"{"usage":{"prompt_tokens":8,"total_tokens":7}}"#,
        ),
    ] {
        let mut usage = BillingRecord::default();
        assert!(usage.observe(protocol, bytes).is_err());
        assert_eq!(usage.total_tokens(), None);
    }
    let mut usage = BillingRecord::default();
    usage
        .observe(
            "cohere-embeddings",
            br#"{"meta":{"tokens":{"input_tokens":7}}}"#,
        )
        .unwrap();
    assert_eq!(usage.total_tokens(), None);
}

#[test]
fn dashscope_retrieval_requires_fixed_model_in_body() {
    for name in ["dashscope-embeddings", "dashscope-rerank"] {
        let spec = builtin_adapter(name).unwrap().operation().unwrap();
        assert!(spec.model_in_body());
    }
    assert!(
        !builtin_adapter("dashscope-tts-ws")
            .unwrap()
            .operation()
            .unwrap()
            .model_in_body()
    );
}

#[test]
fn embedding_conversion_does_not_publish_partial_usage_as_a_total() {
    use restai_kernel::protocol::operations::convert_json_response;
    use serde_json::json;
    let spec = |protocol| builtin_adapter(protocol).unwrap().operation().unwrap();
    let openai = spec("openai-embeddings");
    let dashscope = spec("dashscope-embeddings");
    let cohere = spec("cohere-embeddings");
    let dashscope_usage = json!({"output":{"embeddings":[{"index":0,"embedding":[0.1]}]},"usage":{"input_tokens":12,"image_tokens":20,"total_tokens":32}});
    let response =
        convert_json_response(dashscope, openai, &dashscope_usage, &json!({}), "fixed").unwrap();
    assert!(response.get("usage").is_none());
    let cohere_usage = json!({"embeddings":{"float":[[0.1]]},"meta":{"billed_units":{"input_tokens":12,"images":1}}});
    assert!(convert_json_response(cohere, openai, &cohere_usage, &json!({}), "fixed").is_err());
}
