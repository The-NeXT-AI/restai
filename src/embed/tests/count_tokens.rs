#![cfg(feature = "protocol-openai")]
mod support;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use serde_json::{Value, json};
#[cfg(feature = "local-tokenizers")]
use std::time::Duration;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::*;
fn config_for(url: &str, protocol: &str) -> GatewayConfig {
    GatewayConfig::from_toml(&format!(
        r#"
[[providers]]
name="p"
upstream_protocol="{protocol}"
upstream_url="{url}"
api_key_env="upstream"
[[routes]]
path="/v1/chat/completions"
client_protocol="openai"
models=["p/actual"]
"#
    ))
    .unwrap()
}
fn secrets() -> Arc<MapSecrets> {
    Arc::new(MapSecrets(HashMap::from([
        ("upstream".into(), "provider-secret".into()),
        ("gateway".into(), "client-secret".into()),
        ("pepper".into(), "p".repeat(32)),
        ("client".into(), "a".repeat(64)),
    ])))
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    let native = c.access.is_some() || c.portal.is_some();
    let builder = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(secrets());
    let builder = if native {
        builder
    } else {
        builder.auth(AuthPolicy::ApiKey {
            secret: "gateway".into(),
        })
    };
    builder.build().await.unwrap()
}
fn call(path: &str, value: Value) -> Request<Full<Bytes>> {
    let mut r = request_at(path, value);
    r.headers_mut()
        .insert("authorization", "Bearer client-secret".parse().unwrap());
    r
}
fn chat() -> Value {
    json!({"model":"p/actual","messages":[{"role":"user","content":"hello world"}]})
}
async fn value(r: Response<GatewayBody>) -> Value {
    serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[cfg(all(feature = "protocol-anthropic", feature = "protocol-gemini"))]
#[tokio::test]
async fn all_five_frontend_count_contracts_convert_to_anthropic_without_inference() {
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let server = mock(move |req| {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.uri().path(), "/v1/messages/count_tokens");
            assert_eq!(req.headers()["x-api-key"], "provider-secret");
            assert!(!req.headers().contains_key("authorization"));
            assert!(req.headers().contains_key("anthropic-version"));
            let input: Value =
                serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(input["model"], "actual");
            assert!(input.get("max_tokens").is_none());
            let content = &input["messages"][0]["content"];
            assert_eq!(
                content.as_str().or_else(|| content[0]["text"].as_str()),
                Some("hello world")
            );
            Response::new(json_body(json!({"input_tokens":9})))
        }
    })
    .await;
    let g = build(config_for(
        &format!("{}/v1/messages", server.url),
        "anthropic",
    ))
    .await;
    for (path, body, field, object) in [
        (
            "/v1/chat/completions/count_tokens",
            chat(),
            "input_tokens",
            Some("chat.completion.input_tokens"),
        ),
        ("/v1/messages/count_tokens", chat(), "input_tokens", None),
        (
            "/v1/responses/input_tokens",
            json!({"model":"p/actual","input":"hello world"}),
            "input_tokens",
            Some("response.input_tokens"),
        ),
        (
            "/v1beta/models/p%2Factual:countTokens",
            json!({"contents":[{"role":"user","parts":[{"text":"hello world"}]}]}),
            "totalTokens",
            None,
        ),
        (
            "/v1beta/interactions/count_tokens",
            json!({"model":"p/actual","input":"hello world"}),
            "input_tokens",
            None,
        ),
    ] {
        let r = g.handle(call(path, body)).await;
        assert_eq!(r.status(), 200, "{path}");
        assert_eq!(r.headers()["x-restai-token-count-source"], "upstream");
        assert!(r.headers().contains_key("x-request-id"));
        let v = value(r).await;
        assert_eq!(v[field], 9, "{path}");
        if let Some(object) = object {
            assert_eq!(v["object"], object);
        }
    }
    assert_eq!(hits.load(Ordering::SeqCst), 5);
}
#[tokio::test]
async fn openai_chat_count_uses_responses_input_tokens_not_a_generation_call() {
    let server = mock(|req| async move {
        assert_eq!(req.uri().path(), "/v1/responses/input_tokens");
        assert_eq!(req.headers()["authorization"], "Bearer provider-secret");
        let input: Value =
            serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input["model"], "actual");
        assert!(input.get("messages").is_none());
        assert_eq!(input["input"][0]["content"][0]["text"], "hello world");
        Response::new(json_body(
            json!({"object":"response.input_tokens","input_tokens":11}),
        ))
    })
    .await;
    let g = build(config_for(
        &format!("{}/v1/chat/completions", server.url),
        "openai",
    ))
    .await;
    let r = g
        .handle(call("/v1/chat/completions/count_tokens", chat()))
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(value(r).await["input_tokens"], 11);
}
#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn gemini_count_uses_full_generate_request_and_removes_stream_transport_flags() {
    let server = mock(|req| async move {
        assert_eq!(req.uri().path(), "/v1beta/models/actual:countTokens");
        assert!(req.uri().query().is_none());
        assert_eq!(req.headers()["x-goog-api-key"], "provider-secret");
        let input: Value =
            serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input["generateContentRequest"]["model"], "models/actual");
        assert_eq!(
            input["generateContentRequest"]["contents"][0]["parts"][0]["text"],
            "hello world"
        );
        Response::new(json_body(
            json!({"totalTokens":7,"cachedContentTokenCount":0}),
        ))
    })
    .await;
    let g = build(config_for(
        &format!("{}/v1beta/models/{{model}}:generateContent", server.url),
        "gemini",
    ))
    .await;
    let r = g
        .handle(call("/v1/chat/completions/count_tokens", chat()))
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(value(r).await["input_tokens"], 7);
}
#[tokio::test]
async fn malformed_duplicate_or_unknown_models_never_dispatch() {
    let server = mock(|_| async { panic!("invalid count must not dispatch") }).await;
    let g = build(config_for(
        &format!("{}/v1/chat/completions", server.url),
        "openai",
    ))
    .await;
    let r = g
        .handle(
            Request::post("/v1/chat/completions/count_tokens")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(b"not-json")))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status(), 401);
    for body in [
        json!({"model":"unknown","messages":[]}),
        json!({"model":1}),
        json!([]),
    ] {
        assert!(
            g.handle(call("/v1/chat/completions/count_tokens", body))
                .await
                .status()
                .is_client_error()
        );
    }
    let mut r = call("/v1/chat/completions/count_tokens", chat());
    *r.body_mut() = Full::new(Bytes::from_static(
        br#"{"model":"p/actual","model":"p/actual","messages":[]}"#,
    ));
    assert_eq!(g.handle(r).await.status(), 400);
    let r = g
        .handle(
            Request::get("/v1/chat/completions/count_tokens")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status(), 405);
    assert_eq!(r.headers()["allow"], "POST");
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn upstream_errors_and_invalid_counts_are_sanitized_and_never_retried() {
    let hits = Arc::new(AtomicUsize::new(0));
    let n = hits.clone();
    let server = mock(move |_| {
        let n = n.clone();
        async move {
            if n.fetch_add(1, Ordering::SeqCst) == 0 {
                Response::builder()
                    .status(429)
                    .header("retry-after", "3")
                    .body(full("provider-secret private prompt"))
                    .unwrap()
            } else {
                Response::new(json_body(json!({"input_tokens":-1})))
            }
        }
    })
    .await;
    let g = build(config_for(
        &format!("{}/v1/chat/completions", server.url),
        "openai",
    ))
    .await;
    let r = g
        .handle(call("/v1/chat/completions/count_tokens", chat()))
        .await;
    assert_eq!(r.status(), 429);
    assert_eq!(r.headers()["retry-after"], "3");
    let v = value(r).await;
    assert!(!v.to_string().contains("provider-secret"));
    assert!(!v.to_string().contains("private prompt"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        g.handle(call("/v1/chat/completions/count_tokens", chat()))
            .await
            .status(),
        502
    );
}
#[tokio::test]
async fn count_permissions_use_inference_route_and_metering_model_without_consuming_rpm() {
    let server = mock(|_| async {
        Response::new(json_body(
            json!({"object":"response.input_tokens","input_tokens":5}),
        ))
    })
    .await;
    let mut c = config_for(&format!("{}/v1/chat/completions", server.url), "openai");
    c.access=Some(Arc::new(serde_json::from_value(json!({"pepper_secret":"pepper","tenants":[{"id":1,"max_reading":1,"max_inflight":1,"rate":{"requests":1,"period_ms":60000}}],"keys":[{"id":7,"tenant_id":1,"secret_ref":"client","routes":["/v1/chat/completions"],"models":["p/actual"]}]})).unwrap()));
    let g = build(c.clone()).await;
    for _ in 0..3 {
        let mut r = call("/v1/chat/completions/count_tokens", chat());
        r.headers_mut().insert(
            "authorization",
            format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
        );
        assert_eq!(g.handle(r).await.status(), 200);
    }
    let mut r = call("/v1/chat/completions", chat());
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    assert_ne!(g.handle(r).await.status(), 429);
    Arc::make_mut(c.access.as_mut().unwrap()).keys[0].models = vec!["not-allowed".into()];
    let denied = build(c).await;
    let mut r = call("/v1/chat/completions/count_tokens", chat());
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    assert_eq!(denied.handle(r).await.status(), 403);
}
#[cfg(feature = "local-tokenizers")]
fn local_config() -> GatewayConfig {
    let mut c = config_for("http://127.0.0.1:1/v1/chat/completions", "openai");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tokenizers/tiny/tokenizer.json");
    c.token_counting.tokenizers =
        serde_json::from_value(json!([{"id":"tiny","path":path,"models":["p/actual"]}])).unwrap();
    c
}
#[cfg(feature = "local-tokenizers")]
#[tokio::test]
async fn hf_tokenizer_uses_chat_template_and_disables_padding_and_truncation() {
    let g = build(local_config()).await;
    let r = g
        .handle(call("/v1/chat/completions/count_tokens", chat()))
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers()["x-restai-token-count-source"],
        "local-tokenizer"
    );
    assert_eq!(value(r).await["input_tokens"], 4);
    let mut c = local_config();
    c.token_counting.tokenizers[0].add_generation_prompt = false;
    let g = build(c).await;
    assert_eq!(
        value(
            g.handle(call("/v1/chat/completions/count_tokens", chat()))
                .await
        )
        .await["input_tokens"],
        3
    );
}
#[cfg(all(
    feature = "local-tokenizers",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
#[tokio::test]
async fn local_tokenizer_counts_the_same_stateless_prompt_for_all_protocols() {
    let g = build(local_config()).await;
    for (path, input, field) in [
        ("/v1/chat/completions/count_tokens", chat(), "input_tokens"),
        ("/v1/messages/count_tokens", chat(), "input_tokens"),
        (
            "/v1/responses/input_tokens",
            json!({"model":"p/actual","input":"hello world"}),
            "input_tokens",
        ),
        (
            "/v1beta/models/p/actual:countTokens",
            json!({"generateContentRequest":{"model":"models/p/actual","contents":[{"parts":[{"text":"hello world"}]}]}}),
            "totalTokens",
        ),
        (
            "/v1beta/interactions/count_tokens",
            json!({"model":"p/actual","input":"hello world"}),
            "input_tokens",
        ),
    ] {
        let r = g.handle(call(path, input)).await;
        assert_eq!(r.status(), 200, "{path}");
        assert_eq!(value(r).await[field], 4, "{path}");
    }
}
#[cfg(feature = "local-tokenizers")]
#[tokio::test]
async fn tokenizer_reload_is_atomic_and_missing_artifacts_keep_the_old_snapshot() {
    let c = local_config();
    let g = build(c.clone()).await;
    let mut next = c.clone();
    next.token_counting.tokenizers[0].add_generation_prompt = false;
    g.control().reload(next).await.unwrap();
    assert_eq!(
        value(
            g.handle(call("/v1/chat/completions/count_tokens", chat()))
                .await
        )
        .await["input_tokens"],
        3
    );
    let mut bad = c;
    bad.token_counting.tokenizers[0].path = std::path::PathBuf::from("/nonexistent/tokenizer.json");
    assert!(g.control().reload(bad).await.is_err());
    assert_eq!(
        value(
            g.handle(call("/v1/chat/completions/count_tokens", chat()))
                .await
        )
        .await["input_tokens"],
        3
    );
}
#[cfg(feature = "local-tokenizers")]
#[tokio::test]
async fn local_counts_reject_multimodal_hidden_state_and_bounded_template_expansion() {
    let g = build(local_config()).await;
    for (path, input) in [
        (
            "/v1/chat/completions/count_tokens",
            json!({"model":"p/actual","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://private.example/image"}}]}]}),
        ),
        (
            "/v1/responses/input_tokens",
            json!({"model":"p/actual","input":"hi","previous_response_id":"private"}),
        ),
    ] {
        assert_eq!(g.handle(call(path, input)).await.status(), 400);
    }
    let mut c = local_config();
    c.token_counting.max_render_bytes = 1024;
    let g = build(c).await;
    let r = g
        .handle(call(
            "/v1/chat/completions/count_tokens",
            json!({"model":"p/actual","messages":[{"role":"user","content":"hello ".repeat(500)}]}),
        ))
        .await;
    assert_eq!(r.status(), 400);
    drop(r);
    let report = g.control().shutdown(Duration::from_secs(1)).await;
    assert!(report.status.native_idle());
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn count_byok_uses_only_the_explicit_upstream_credential() {
    let server = mock(|req| async move {
        assert_eq!(req.uri().path(), "/v1/messages/count_tokens");
        assert_eq!(req.headers()["x-api-key"], "byok-provider-secret");
        assert!(!req.headers().contains_key("authorization"));
        assert!(!req.headers().contains_key("x-restai-upstream-key"));
        Response::new(json_body(json!({"input_tokens":6})))
    })
    .await;
    let mut c = config_for(&format!("{}/v1/messages", server.url), "anthropic");
    c.routes[0].api_key_env = None;
    c.routing.deployments[0].api_key_env = None;
    c.routing.deployments[0].byok = true;
    c.observability.enabled = true;
    c.observability.usage = true;
    c.byok = Some(Arc::new(ByokConfig {
        header: "x-restai-upstream-key".into(),
        ..Default::default()
    }));
    let g = build(c).await;
    assert_eq!(
        g.handle(call("/v1/chat/completions/count_tokens", chat()))
            .await
            .status(),
        401
    );
    let mut r = call("/v1/chat/completions/count_tokens", chat());
    r.headers_mut().insert(
        "x-restai-upstream-key",
        "byok-provider-secret".parse().unwrap(),
    );
    let r = g.handle(r).await;
    assert_eq!(r.status(), 200);
    assert_eq!(value(r).await["input_tokens"], 6);
}

#[tokio::test]
async fn custom_count_urls_are_explicit_and_cannot_exfiltrate_provider_credentials() {
    let server = mock(|req| async move {
        assert_eq!(req.uri().path(), "/custom/count");
        Response::new(json_body(
            json!({"input_tokens":2,"object":"response.input_tokens"}),
        ))
    })
    .await;
    let mut c = config_for(&format!("{}/inference", server.url), "openai");
    c.token_counting
        .upstream_urls
        .insert("p/actual".into(), format!("{}/custom/count", server.url));
    let g = build(c.clone()).await;
    assert_eq!(
        g.handle(call("/v1/chat/completions/count_tokens", chat()))
            .await
            .status(),
        200
    );
    c.token_counting
        .upstream_urls
        .insert("p/actual".into(), "https://untrusted.example/count".into());
    assert!(g.control().reload(c).await.is_err());
    assert_eq!(
        g.handle(call("/v1/chat/completions/count_tokens", chat()))
            .await
            .status(),
        200
    );
}

#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn shared_tenant_cannot_count_another_users_gemini_cached_resource() {
    let server =
        mock(|_| async { panic!("shared resource reference must not leave gateway") }).await;
    let mut c = config_for(
        &format!("{}/v1beta/models/{{model}}:generateContent", server.url),
        "gemini",
    );
    c.access=Some(Arc::new(serde_json::from_value(json!({"pepper_secret":"pepper","tenants":[{"id":1,"max_reading":1,"max_inflight":1}],"keys":[{"id":7,"tenant_id":1,"secret_ref":"client","routes":["/v1/chat/completions"],"models":["p/actual"]}]})).unwrap()));
    let g = build(c).await;
    let mut r = call(
        "/v1beta/models/p/actual:countTokens",
        json!({"generateContentRequest":{"model":"models/p/actual","contents":[{"parts":[{"text":"hi"}]}],"cachedContent":"cachedContents/private"}}),
    );
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    assert_eq!(g.handle(r).await.status(), 400);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn upstream_count_error_keeps_provider_message_and_retry_after() {
    let server = mock(|_| async {
        Response::builder()
            .status(400)
            .header("retry-after", "4")
            .body(json_body(
                json!({"error":{"message":"Token counting is unavailable for this model"}}),
            ))
            .unwrap()
    })
    .await;
    let g = build(config_for(
        &format!("{}/v1/chat/completions", server.url),
        "openai",
    ))
    .await;
    let response = g
        .handle(call("/v1/chat/completions/count_tokens", chat()))
        .await;
    assert_eq!(response.status(), 400);
    assert_eq!(response.headers()["retry-after"], "4");
    assert_eq!(
        value(response).await["error"]["message"],
        "Token counting is unavailable for this model"
    );
    assert_eq!(g.control().status().buffered_body_bytes, 0);
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn messages_count_uses_selected_version_and_beta() {
    for version in ["2023-06-01", "2026-10-21"] {
        let server = mock(move |req| async move {
            assert_eq!(req.uri().path(), "/v1/messages/count_tokens");
            assert_eq!(req.headers()["anthropic-version"], version);
            assert_eq!(req.headers()["anthropic-beta"], "example-2026-10-21");
            Response::new(json_body(json!({"input_tokens":7})))
        })
        .await;
        let g = build(config_for(
            &format!("{}/v1/messages", server.url),
            "anthropic",
        ))
        .await;
        let mut req = call("/v1/messages/count_tokens", chat());
        req.headers_mut()
            .insert("anthropic-version", version.parse().unwrap());
        req.headers_mut()
            .insert("anthropic-beta", "example-2026-10-21".parse().unwrap());
        let response = g.handle(req).await;
        assert_eq!(response.status(), 200);
        assert_eq!(value(response).await["input_tokens"], 7);
    }
}
