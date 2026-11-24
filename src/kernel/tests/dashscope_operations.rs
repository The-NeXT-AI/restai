#![cfg(feature = "protocol-openai")]
use restai_kernel::protocol::operations::*;
use serde_json::json;
fn spec(name: &str) -> Spec {
    specs().into_iter().find(|s| s.name == name).unwrap()
}
#[test]
fn native_single_embedding_preserves_text_vector_and_known_usage() {
    let client = spec("openai-embeddings");
    let upstream = spec("dashscope-embeddings");
    let input = json!({"model":"alias","input":["你好"],"dimensions":2});
    assert_eq!(
        convert_json_request(client, upstream, &input, "fixed").unwrap(),
        json!({"model":"fixed","input":{"contents":[{"text":"你好"}]},"parameters":{"dimension":2}})
    );
    let out=convert_json_response(upstream,client,&json!({"output":{"embeddings":[{"index":0,"embedding":[0.2,-0.3]}]},"usage":{"input_tokens":7}}),&input,"fixed").unwrap();
    assert_eq!(out["data"][0]["embedding"], json!([0.2, -0.3]));
    assert_eq!(out["usage"]["total_tokens"], 7);
    for bad in [
        json!({"input":["one","two"]}),
        json!({"input":[1,2]}),
        json!({"input":"a","encoding_format":"base64"}),
        json!({"input":"a","unknown":true}),
    ] {
        assert!(convert_json_request(client, upstream, &bad, "fixed").is_err());
    }
    assert!(
        convert_json_response(
            upstream,
            client,
            &json!({"output":{"embeddings":[{"index":1,"embedding":[1]}]}}),
            &input,
            "fixed"
        )
        .is_err()
    );
    let unknown = convert_json_response(
        upstream,
        client,
        &json!({"output":{"embeddings":[{"index":0,"embedding":[1]}]}}),
        &input,
        "fixed",
    )
    .unwrap();
    assert!(unknown.get("usage").is_none());
}
#[test]
fn native_rerank_preserves_document_order_and_rejects_invalid_indexes() {
    let client = spec("cohere-rerank");
    let upstream = spec("dashscope-rerank");
    let input = json!({"query":"q","documents":[{"id":"a","text":"A"},"B"],"top_n":1});
    assert_eq!(
        convert_json_request(client, upstream, &input, "fixed").unwrap(),
        json!({"model":"fixed","input":{"query":"q","documents":["A","B"]},"parameters":{"top_n":1}})
    );
    let response = json!({"output":{"results":[{"index":1,"relevance_score":0.9}]},"usage":{"input_tokens":8}});
    let out = convert_json_response(upstream, client, &response, &input, "fixed").unwrap();
    assert_eq!(out["results"][0]["index"], 1);
    assert_eq!(out["meta"]["billed_units"]["input_tokens"], 8);
    assert!(
        convert_json_request(
            client,
            upstream,
            &json!({"query":"q","documents":[{}]}),
            "fixed"
        )
        .is_err()
    );
    assert!(
        convert_json_request(
            client,
            upstream,
            &json!({"query":"q","documents":["a"],"top_n":2}),
            "fixed"
        )
        .is_err()
    );
    assert!(
        convert_json_response(
            upstream,
            client,
            &json!({"output":{"results":[{"index":3,"relevance_score":0.9}]}}),
            &input,
            "fixed"
        )
        .is_err()
    );
}
