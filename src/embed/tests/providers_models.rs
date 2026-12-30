#![cfg(feature = "protocol-openai")]
mod support;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use support::*;

fn config_for(url: &str, models: &[&str]) -> restai_gateway_runtime::config::Config {
    serde_json::from_value(json!({
        "routes": [{"path":"/v1/chat/completions", "client_protocol":"openai", "models":models}],
        "providers": [{"name":"provider", "upstream_protocol":"openai", "upstream_url":url, "api_key_env":"provider-key"}]
    })).unwrap()
}
fn credentials() -> Arc<MapSecrets> {
    Arc::new(MapSecrets(HashMap::from([
        ("provider-key".into(), "upstream-secret".into()),
        ("gateway-key".into(), "viewer-secret".into()),
        ("other-key".into(), "other-secret".into()),
        ("pepper".into(), "p".repeat(32)),
        ("client".into(), "a".repeat(64)),
    ])))
}
async fn build(c: GatewayConfig, auth: AuthPolicy) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .auth(auth)
        .registry(plugin::Registry::builtins())
        .secrets(credentials())
        .build()
        .await
        .unwrap()
}
fn get(token: Option<&str>) -> Request<Full<Bytes>> {
    let mut r = Request::get("/v1/models")
        .body(Full::new(Bytes::new()))
        .unwrap();
    if let Some(token) = token {
        r.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    r
}
async fn value(r: Response<GatewayBody>) -> Value {
    serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap()
}
fn ids(v: &Value) -> Vec<&str> {
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect()
}
fn completion(model: &str) -> Value {
    json!({"id":"r", "model":model, "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}})
}

#[tokio::test]
async fn peer_visibility_reloads_atomically_and_group_429_is_not_replayed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let calls = Arc::new(AtomicUsize::new(0));
    let peer = mock({
        let calls = calls.clone();
        move |req| {
            let calls = calls.clone();
            async move {
                assert_eq!(req.headers()["authorization"], "Bearer upstream-secret");
                assert!(!req.headers().contains_key("x-restai-upstream-key"));
                let response = Response::builder().header("content-type", "application/json");
                match req.uri().path() {
                    "/_restai/federation/v1/catalog" => response
                        .body(json_body(json!({
                            "node_id":"gpu",
                            "models":[{"id":"org/qwen","operation":"openai-chat-completions"}]
                        })))
                        .unwrap(),
                    "/_restai/federation/v1/chat/completions" => {
                        let body: Value = serde_json::from_slice(
                            &req.into_body().collect().await.unwrap().to_bytes(),
                        )
                        .unwrap();
                        assert_eq!(body["model"], "org/qwen");
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            response
                                .status(429)
                                .header("retry-after", "0")
                                .body(json_body(json!({"error":{"message":"busy"}})))
                                .unwrap()
                        } else {
                            response.body(json_body(completion("org/qwen"))).unwrap()
                        }
                    }
                    other => panic!("unexpected path {other}"),
                }
            }
        }
    })
    .await;
    let cloud = mock(|_| async { panic!("no fallback after dispatch") }).await;
    let config = format!(
        r#"
[inference_retry.defaults]
enabled = true
max_retries = 2
[[providers]]
name = "cloud"
upstream_protocol = "openai"
upstream_url = "{}/chat"
api_key_env = "other-key"
[[routes]]
client_protocol = "openai"
path = "/v1/chat/completions"
models = ["cloud/org/qwen"]
[federation]
node_id = "center"
[[federation.peers]]
id = "gpu"
url = "{}"
import = true
expose_imports = false
import_model_alias_prefix = "lab/"
import_model_prefix = "org/"
dial_token_env = "provider-key"
[[routing.deployments]]
id = "edge"
provider = "peer:gpu"
model = "org/qwen"
[[routing.deployments]]
id = "backup"
provider = "cloud"
model = "org/qwen"
[[routing.models]]
path = "/v1/chat/completions"
model = "org/qwen"
deployments = ["edge", "backup"]
strategy = "priority"
[[routing.models]]
path = "/v1/chat/completions"
model = "edge-only"
deployments = ["edge"]
"#,
        cloud.url, peer.url
    );
    assert!(GatewayConfig::from_toml(&config).is_err());
    let gateway = EmbeddedGateway::builder_from_toml(&config)
        .unwrap()
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .secrets(credentials())
        .build()
        .await
        .unwrap();
    let control = gateway.control();
    let call = |model: &str| {
        request_at(
            "/v1/chat/completions",
            json!({
                "model":model,"messages":[{"role":"user","content":"hello"}]
            }),
        )
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ids(&value(gateway.handle(get(None)).await).await).contains(&"edge-only") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        ids(&value(gateway.handle(get(None)).await).await),
        ["cloud/org/qwen", "edge-only", "org/qwen"]
    );
    assert_eq!(gateway.handle(call("lab/org/qwen")).await.status(), 404);
    assert_eq!(gateway.handle(call("org/qwen")).await.status(), 429);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(cloud.accepted.load(Ordering::SeqCst), 0);
    control.reload(control.config().unwrap()).await.unwrap();
    let public = config.replace("expose_imports = false", "expose_imports = true");
    assert!(
        control
            .reload_toml(&public.replace("priority", "invalid"))
            .await
            .is_err()
    );
    assert_eq!(gateway.handle(call("lab/org/qwen")).await.status(), 404);
    control.reload_toml(&public).await.unwrap();
    assert!(ids(&value(gateway.handle(get(None)).await).await).contains(&"lab/org/qwen"));
    assert_eq!(gateway.handle(call("lab/org/qwen")).await.status(), 200);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn discovery_is_authenticated_deduplicated_and_never_calls_upstreams() {
    let server = mock(|_| async { panic!("discovery must not dispatch upstream") }).await;
    let mut c = config_for(&server.url, &["provider/model-b", "provider/model-a"]);
    let mut other = c.routes[0].clone();
    other.path = "/other".into();
    c.routes.push(other);
    let mut rule = c.routing.models[0].clone();
    rule.path = "/other".into();
    c.routing.models.push(rule);
    c.observability.enabled = true;
    let g = build(
        c.into(),
        AuthPolicy::ApiKey {
            secret: "gateway-key".into(),
        },
    )
    .await;
    for token in [None, Some("wrong")] {
        let r = g.handle(get(token)).await;
        assert_eq!(r.status(), 401);
        assert_eq!(r.headers()["www-authenticate"], "Bearer");
    }
    let mut duplicate = get(Some("viewer-secret"));
    duplicate
        .headers_mut()
        .append("authorization", "Bearer viewer-secret".parse().unwrap());
    assert_eq!(g.handle(duplicate).await.status(), 401);
    let r = g.handle(get(Some("viewer-secret"))).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/json");
    assert_eq!(r.headers()["cache-control"], "no-store");
    assert!(r.headers().contains_key("x-request-id"));
    let v = value(r).await;
    assert_eq!(v["object"], "list");
    assert_eq!(ids(&v), ["provider/model-a", "provider/model-b"]);
    assert_eq!(v["data"][0]["object"], "model");
    assert_eq!(v["data"][0]["owned_by"], "provider");
    assert_eq!(v["data"][0]["created"], 0);
    for secret in [
        "upstream-secret",
        "viewer-secret",
        "provider-key",
        &server.url,
    ] {
        assert!(!v.to_string().contains(secret));
    }
    let r = g
        .handle(
            Request::post("/v1/models")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status(), 405);
    assert_eq!(r.headers()["allow"], "GET");
    assert_eq!(server.accepted.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(g.control().metrics().contains("route=\"/v1/models\""));
}

#[tokio::test]
async fn shorthand_dispatches_real_model_names_and_snapshotted_provider_credentials() {
    let server = mock(|req| async move {
        assert_eq!(req.headers()["authorization"], "Bearer upstream-secret");
        let v: Value =
            serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let model = v["model"].as_str().unwrap();
        assert!(["model-a", "org/model-b"].contains(&model));
        Response::new(json_body(completion(model)))
    })
    .await;
    let g = build(
        config_for(&server.url, &["provider/model-a", "provider/org/model-b"]).into(),
        AuthPolicy::HostManaged,
    )
    .await;
    for model in ["provider/model-a", "provider/org/model-b"] {
        let r = g
            .handle(request_at(
                "/v1/chat/completions",
                json!({"model":model,"messages":[],"max_tokens":8}),
            ))
            .await;
        assert_eq!(r.status(), 200);
        value(r).await;
    }
    assert_eq!(
        g.handle(request_at(
            "/v1/chat/completions",
            json!({"model":"not-registered","messages":[]})
        ))
        .await
        .status(),
        404
    );
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn multiple_providers_can_use_distinct_protocols_and_secrets() {
    let openai = mock(|req| async move {
        assert_eq!(req.headers()["authorization"], "Bearer upstream-secret");
        let v: Value =
            serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["model"], "model-a");
        Response::new(json_body(completion("model-a")))
    })
    .await;
    let anthropic = mock(|req| async move {
        assert_eq!(req.headers()["x-api-key"], "other-secret");
        let v: Value = serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["model"], "model-b");
        Response::new(json_body(json!({"id":"r","model":"model-b","content":[{"type":"text","text":"other-provider"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}})))
    }).await;
    let c: restai_gateway_runtime::config::Config = serde_json::from_value(json!({
        "routes":[{"path":"/v1/chat/completions","client_protocol":"openai","models":["a/model-a","b/model-b"]}],
        "providers":[
            {"name":"a","upstream_protocol":"openai","upstream_url":openai.url,"api_key_env":"provider-key"},
            {"name":"b","upstream_protocol":"anthropic","upstream_url":anthropic.url,"api_key_env":"other-key"}
        ]
    })).unwrap();
    let g = build(c.into(), AuthPolicy::HostManaged).await;
    assert_eq!(
        ids(&value(g.handle(get(None)).await).await),
        ["a/model-a", "b/model-b"]
    );
    for model in ["a/model-a", "b/model-b"] {
        let r = g
            .handle(request_at(
                "/v1/chat/completions",
                json!({"model":model,"messages":[{"role":"user","content":"hi"}],"max_tokens":8}),
            ))
            .await;
        assert_eq!(r.status(), 200);
        let _ = value(r).await;
    }
}

#[tokio::test]
async fn model_catalog_tracks_reload_and_failed_candidates_leave_the_old_catalog() {
    let c = config_for("http://127.0.0.1:1", &["provider/a", "provider/b"]);
    let g = build(c.into(), AuthPolicy::HostManaged).await;
    assert_eq!(
        ids(&value(g.handle(get(None)).await).await),
        ["provider/a", "provider/b"]
    );
    let next: GatewayConfig = config_for("http://127.0.0.1:1", &["provider/c"]).into();
    g.control().reload(next.clone()).await.unwrap();
    assert_eq!(ids(&value(g.handle(get(None)).await).await), ["provider/c"]);
    let mut invalid = next;
    invalid.routing.models[0].deployments = vec!["missing".into()];
    assert!(g.control().reload(invalid).await.is_err());
    assert_eq!(ids(&value(g.handle(get(None)).await).await), ["provider/c"]);
}

#[tokio::test]
async fn catalog_filters_by_route_and_metering_identity_without_spending_inference_rpm() {
    let mut c = config_for(
        "http://127.0.0.1:1",
        &["provider/a", "provider/b", "provider/c"],
    );
    let mut other = c.routes[0].clone();
    other.path = "/other".into();
    c.routes.push(other);
    c.routing.models[1].path = "/other".into();
    c.routing.deployments[2].metering_model = Some("priced-c".into());
    let mut fallback = c.routing.models[0].clone();
    fallback.model = "fallback-alias".into();
    fallback.deployments = vec![
        c.routing.deployments[0].id.clone(),
        c.routing.deployments[2].id.clone(),
    ];
    c.routing.models.push(fallback);
    c.access = Some(Arc::new(serde_json::from_value(json!({
        "pepper_secret":"pepper", "tenants":[{"id":1,"max_reading":1,"max_inflight":1,"rate":{"requests":1,"period_ms":60000}}],
        "keys":[{"id":7,"tenant_id":1,"secret_ref":"client","routes":["/v1/chat/completions"],"models":["provider/b","priced-c"]}]
    })).unwrap()));
    let g = EmbeddedGateway::builder(c.into())
        .secrets(credentials())
        .registry(plugin::Registry::builtins())
        .build()
        .await
        .unwrap();
    assert_eq!(g.handle(get(None)).await.status(), 401);
    for _ in 0..3 {
        let r = g.handle(get(Some(&format!("7.{}", "a".repeat(64))))).await;
        assert_eq!(r.status(), 200);
        assert_eq!(ids(&value(r).await), ["fallback-alias", "provider/c"]);
    }
    let r = g
        .handle({
            let mut r = request_at(
                "/v1/chat/completions",
                json!({"model":"unknown","messages":[]}),
            );
            r.headers_mut().insert(
                "authorization",
                format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
            );
            r
        })
        .await;
    assert_eq!(r.status(), 404); // Metadata calls did not exhaust the tenant's one inference RPM.
}

#[tokio::test]
async fn legacy_fixed_models_are_listed_but_unbounded_passthrough_models_are_not_invented() {
    let c: restai_gateway_runtime::config::Config = serde_json::from_value(json!({"routes":[
        {"path":"/fixed","client_protocol":"openai","upstream_protocol":"openai","upstream_url":"http://127.0.0.1:1","upstream_model":"fixed-model"},
        {"path":"/opaque","client_protocol":"openai","upstream_protocol":"openai","upstream_url":"http://127.0.0.1:1"}
    ]})).unwrap();
    let g = build(c.into(), AuthPolicy::HostManaged).await;
    let v = value(g.handle(get(None)).await).await;
    assert_eq!(ids(&v), ["fixed-model"]);
    assert_eq!(v["data"][0]["owned_by"], "restai");
}

#[tokio::test]
async fn catalog_obeys_response_and_shared_byte_limits_with_output_ownership() {
    let mut c: GatewayConfig = config_for("http://127.0.0.1:1", &["provider/a"]).into();
    c.max_buffered_body_bytes = 150;
    let g = build(c, AuthPolicy::HostManaged).await;
    let held = g.handle(get(None)).await;
    assert_eq!(held.status(), 200);
    let length = g.control().status().buffered_body_bytes;
    assert!(length > 0);
    let blocked = g.handle(get(None)).await;
    assert_eq!(blocked.status(), 503);
    drop(blocked);
    let data = held
        .into_body()
        .into_bytes_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert!(g.control().status().buffered_body_bytes > 0); // The data frame still owns the reservation.
    drop(data);
    assert_eq!(g.control().status().buffered_body_bytes, 0);
    let r = g.handle(get(None)).await;
    assert_eq!(r.status(), 200);
    drop(r);
    assert_eq!(g.control().status().buffered_body_bytes, 0);
    let mut c: GatewayConfig = config_for("http://127.0.0.1:1", &["provider/a"]).into();
    c.max_response_bytes = 32;
    let g = build(c, AuthPolicy::HostManaged).await;
    assert_eq!(g.handle(get(None)).await.status(), 413);
    assert_eq!(g.control().status().buffered_body_bytes, 0);
}

#[tokio::test]
async fn catalog_never_polls_request_bodies() {
    struct NoPoll;
    impl http_body::Body for NoPoll {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Bytes>, Self::Error>>>
        {
            panic!("metadata must not read request bodies")
        }
    }
    let g = build(
        config_for("http://127.0.0.1:1", &["provider/a"]).into(),
        AuthPolicy::HostManaged,
    )
    .await;
    assert_eq!(
        g.handle(Request::get("/v1/models").body(NoPoll).unwrap())
            .await
            .status(),
        200
    );
}

#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn gemini_provider_template_routes_model_in_the_url_and_lists_public_aliases() {
    let server = mock(|req| async move {
        assert_eq!(req.uri().path(), "/v1beta/models/model-g:generateContent");
        assert_eq!(req.headers()["x-goog-api-key"], "upstream-secret");
        let v: Value = serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(v.get("model").is_none());
        Response::new(json_body(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"gemini-response"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}})))
    }).await;
    let config = GatewayConfig::from_toml(&format!(
        r#"
[[providers]]
name = "gemini"
upstream_protocol = "gemini"
upstream_url = "{}/v1beta/models/{{model}}:generateContent"
api_key_env = "provider-key"
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
models = ["gemini/model-g"]
"#,
        server.url
    ))
    .unwrap();
    let g = build(config, AuthPolicy::HostManaged).await;
    assert_eq!(
        ids(&value(g.handle(get(None)).await).await),
        ["gemini/model-g"]
    );
    let r = g.handle(request_at("/v1/chat/completions", json!({"model":"gemini/model-g","messages":[{"role":"user","content":"hi"}],"max_tokens":8}))).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        value(r).await["choices"][0]["message"]["content"],
        "gemini-response"
    );
}

#[tokio::test]
async fn portal_catalog_uses_existing_model_and_route_grants_without_funding_inference() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let resolutions = Arc::new(AtomicUsize::new(0));
    let calls = resolutions.clone();
    let portal = mock(move |req| {
        let calls = calls.clone();
        async move {
            assert_eq!(req.headers()["authorization"], "Bearer portal-service-secret-for-catalog-testing");
            match req.uri().path() {
                "/api/billing/gateway/resolve" => {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let v: Value = serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
                    if v["key"] != "rk_7.valid-long-secret" {
                        return Response::builder().status(401).body(json_body(json!({}))).unwrap();
                    }
                    Response::new(json_body(json!({
                        "key_id":"7","tenant_id":"1","account_id":"account-1","currency":"USD","version":1,
                        "routes":["/v1/chat/completions"],
                        "models":[{"model":"provider/b","price_version":"1","max_input_tokens":16,"max_output_tokens":16,"pricing":{"currency":"USD","input_per_million":"1","output_per_million":"2"}}],
                        "valid_for_ms":5000
                    })))
                }
                "/api/billing/gateway/changes" => Response::new(json_body(json!({"events":[], "cursor":"0"}))),
                path => panic!("discovery must not fund inference or settle usage: {path}"),
            }
        }
    }).await;
    let directory = std::env::temp_dir().join(format!(
        "restai-model-catalog-portal-{}",
        std::process::id()
    ));
    std::fs::create_dir(&directory).unwrap();
    let mut c = config_for(
        "http://127.0.0.1:1",
        &["provider/a", "provider/b", "provider/c"],
    );
    let mut other = c.routes[0].clone();
    other.path = "/other".into();
    c.routes.push(other);
    c.routing.models[2].path = "/other".into();
    c.routing.deployments[2].metering_model = Some("provider/b".into());
    c.portal = Some(Arc::new(portal::PortalConfig {
        url: portal.url.clone(),
        service_token_env: "portal-service".into(),
        journal: directory.join("usage.jsonl"),
        ..Default::default()
    }));
    let mut secrets = credentials().as_ref().clone();
    secrets.0.insert(
        "portal-service".into(),
        "portal-service-secret-for-catalog-testing".into(),
    );
    let g = EmbeddedGateway::builder(c.into())
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(secrets))
        .build()
        .await
        .unwrap();
    assert_eq!(g.handle(get(None)).await.status(), 401);
    assert_eq!(
        g.handle(get(Some("rk_7.invalid-long-secret")))
            .await
            .status(),
        401
    );
    for _ in 0..2 {
        let r = g.handle(get(Some("rk_7.valid-long-secret"))).await;
        assert_eq!(r.status(), 200);
        assert_eq!(ids(&value(r).await), ["provider/b"]);
    }
    assert_eq!(resolutions.load(Ordering::SeqCst), 2); // One rejected Key, one cached valid Key.
    let status = g.control().status().accounting.unwrap();
    assert_eq!(status.pending, 0);
    assert_eq!(status.settled, 0);
    assert_eq!(status.unknown, 0);
    let report = g
        .control()
        .shutdown(std::time::Duration::from_secs(2))
        .await;
    assert!(report.status.accounting.unwrap().closed);
    drop(g);
    assert_eq!(
        std::fs::read_to_string(directory.join("usage.jsonl")).unwrap(),
        ""
    );
    std::fs::remove_dir_all(directory).unwrap();
}
