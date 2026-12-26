use restai_kernel::protocol::counting::*;
use serde_json::json;
#[test]
fn endpoint_contracts_have_exact_paths_models_and_response_shapes() {
    for (path, protocol, inference) in [
        (
            "/v1/messages/count_tokens",
            CountProtocol::Anthropic,
            "/v1/messages",
        ),
        (
            "/v1/responses/input_tokens",
            CountProtocol::Responses,
            "/v1/responses",
        ),
        (
            "/v1/chat/completions/count_tokens",
            CountProtocol::Openai,
            "/v1/chat/completions",
        ),
        (
            "/v1beta/interactions/count_tokens",
            CountProtocol::Interactions,
            "/v1beta/interactions",
        ),
    ] {
        let endpoint = CountEndpoint::parse(path).unwrap().unwrap();
        assert_eq!(endpoint.protocol, protocol);
        assert_eq!(endpoint.inference_path, inference);
        assert_eq!(
            endpoint.request_model(&json!({"model":"p/m"})).unwrap(),
            "p/m"
        );
        assert_eq!(protocol.response(3)["input_tokens"], 3);
    }
    let endpoint = CountEndpoint::parse("/v1beta/models/provider%2Fmodel:countTokens")
        .unwrap()
        .unwrap();
    assert_eq!(
        endpoint.request_model(&json!({"contents":[]})).unwrap(),
        "provider/model"
    );
    assert_eq!(CountProtocol::Gemini.response(4), json!({"totalTokens":4}));
    assert_eq!(
        CountProtocol::Responses.response(5),
        json!({"object":"response.input_tokens","input_tokens":5})
    );
    assert!(CountEndpoint::parse("/v1beta/models/%ff:countTokens").is_err());
    assert!(CountEndpoint::parse("/v1beta/models/%:countTokens").is_err());
    assert!(CountEndpoint::parse("/other").unwrap().is_none());
    assert!(
        endpoint
            .request_model(&json!({"contents":[],"generateContentRequest":{}}))
            .is_err()
    );
    assert!(
        endpoint
            .request_model(&json!({"generateContentRequest":{"model":"models/other"}}))
            .is_err()
    );
}
#[test]
fn official_upstream_urls_never_change_origins_or_keep_stream_flags() {
    for (protocol, url, expected) in [
        (
            "anthropic",
            "https://vendor.example/v1/messages",
            "/v1/messages/count_tokens",
        ),
        (
            "openai",
            "https://vendor.example/v1/chat/completions",
            "/v1/responses/input_tokens",
        ),
        (
            "openai-responses",
            "https://vendor.example/v1/responses",
            "/v1/responses/input_tokens",
        ),
        (
            "gemini",
            "https://vendor.example/v1beta/models/a:streamGenerateContent?alt=sse&other=x",
            "/v1beta/models/a:countTokens",
        ),
    ] {
        let input = url::Url::parse(url).unwrap();
        let output = upstream_url(protocol, &input).unwrap();
        assert_eq!(output.origin(), input.origin());
        assert_eq!(output.path(), expected);
        assert!(!output.query_pairs().any(|(k, _)| k == "alt"));
    }
    assert!(
        upstream_url(
            "openai",
            &url::Url::parse("https://vendor.example/custom").unwrap()
        )
        .is_err()
    );
    assert_eq!(
        upstream_tokens("anthropic", &json!({"input_tokens":12})).unwrap(),
        12
    );
    assert_eq!(
        upstream_tokens("gemini", &json!({"totalTokens":0})).unwrap(),
        0
    );
    for value in [
        json!({}),
        json!({"input_tokens":null}),
        json!({"input_tokens":-1}),
        json!({"input_tokens":2.5}),
        json!({"input_tokens":"3"}),
    ] {
        assert!(upstream_tokens("anthropic", &value).is_err());
    }
}
#[cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
#[test]
fn stateless_projection_matrix_uses_existing_protocol_codecs_without_requiring_output_caps() {
    let inputs = [
        (
            CountProtocol::Openai,
            json!({"model":"public","messages":[{"role":"user","content":"hello world"}]}),
        ),
        (
            CountProtocol::Responses,
            json!({"model":"public","input":"hello world"}),
        ),
        (
            CountProtocol::Anthropic,
            json!({"model":"public","messages":[{"role":"user","content":"hello world"}]}),
        ),
        (
            CountProtocol::Gemini,
            json!({"contents":[{"role":"user","parts":[{"text":"hello world"}]}]}),
        ),
        (
            CountProtocol::Interactions,
            json!({"model":"public","input":"hello world"}),
        ),
    ];
    for (source, input) in inputs {
        let canonical = canonical(source, &input, "actual").unwrap();
        assert_eq!(canonical.model, "actual");
        for target in ["anthropic", "gemini", "openai", "openai-responses"] {
            let output = upstream_request(source, &input, target, "actual").unwrap();
            if target == "gemini" {
                assert_eq!(output["generateContentRequest"]["model"], "models/actual");
            } else {
                assert_eq!(output["model"], "actual");
                assert!(output.get("max_tokens").is_none());
            }
        }
    }
}
#[cfg(feature = "protocol-openai")]
#[test]
fn local_or_cross_protocol_counting_never_silently_ignores_provider_state_or_media() {
    assert!(
        canonical(
            CountProtocol::Responses,
            &json!({"model":"m","input":"hi","previous_response_id":"private"}),
            "m"
        )
        .is_err()
    );
    let native = upstream_request(
        CountProtocol::Responses,
        &json!({"model":"alias","input":"hi","previous_response_id":"private"}),
        "openai",
        "actual",
    )
    .unwrap();
    assert_eq!(native["previous_response_id"], "private");
}

#[cfg(all(feature = "protocol-openai", feature = "protocol-anthropic"))]
#[test]
fn count_projection_matches_default_and_strict_conversion_policy() {
    let input = json!({"model":"client","messages":[{"role":"user","content":"hello"}],
        "n":3,"prediction":{"type":"content","content":"secret"},"extension":true});
    let counted = upstream_request(CountProtocol::Openai, &input, "anthropic", "actual").unwrap();
    assert_eq!(counted["messages"][0]["content"][0]["text"], "hello");
    assert_eq!(counted["model"], "actual");
    assert!(!counted.to_string().contains("secret"));
    assert!(
        upstream_request_with_policy(CountProtocol::Openai, &input, "anthropic", "actual", true)
            .is_err()
    );
}
