#![cfg(feature = "protocol-openai")]
mod support;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use support::*;
static NEXT: AtomicU64 = AtomicU64::new(1);
fn cfg(a: &str, b: &str) -> GatewayConfig {
    let mut c = GatewayConfig::from_toml(&format!(
        r#"
[[routes]]
path="/v1/chat/completions"
client_protocol="openai"
upstream_protocol="openai"
upstream_url="{a}"
[[routing.deployments]]
id="a"
protocol="openai"
url="{a}"
model="upstream"
max_inflight=1024
failure_threshold=1
cooldown_ms=60000
[[routing.deployments]]
id="b"
protocol="openai"
url="{b}"
model="upstream"
max_inflight=1024
failure_threshold=1
cooldown_ms=60000
[[routing.models]]
path="/v1/chat/completions"
model="alias"
deployments=["a","b"]
strategy="sticky"
[[routing.policies]]
name="sticky"
selector="weighted"
binding="api_key_model"
migrate_on=["circuit_open","deployment_invalid"]
"#
    ))
    .unwrap();
    let path = std::env::temp_dir()
        .join(format!(
            "restai-binding-e2e-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
        .join("bindings.sqlite3");
    c.routing.binding = Some(routing::BindingConfig {
        path,
        capacity: 2,
        ..Default::default()
    });
    c
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .auth(AuthPolicy::ApiKey {
            secret: "gateway-key".into(),
        })
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "gateway-key".into(),
            "viewer-secret".into(),
        )]))))
        .build()
        .await
        .unwrap()
}
fn call(model: &str, manual: Option<&str>, stream: bool) -> Request<Full<Bytes>> {
    let mut request = request_at(
        "/v1/chat/completions",
        json!({"model":model,"messages":[{"role":"user","content":"hello"}],"max_tokens":8,"stream":stream}),
    );
    request
        .headers_mut()
        .insert("authorization", "Bearer viewer-secret".parse().unwrap());
    if let Some(m) = manual {
        request
            .headers_mut()
            .insert("x-restai-upstream", m.parse().unwrap());
    }
    request
}
async fn server(name: &'static str) -> Server {
    mock(move|r|async move {
        assert!(!r.headers().contains_key("x-restai-upstream"));
        let v:Value=serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();assert_eq!(v["model"],"upstream");
        if v["stream"]==true {
            let event=json!({"choices":[{"delta":{"content":name}}]});
            let text=format!("data: {event}\n\ndata: [DONE]\n\n");
            Response::builder().header("content-type","text/event-stream").body(full(text)).unwrap()
        }else{Response::new(json_body(json!({"id":"r","model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":name},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}})))}
    }).await
}
async fn text(g: &EmbeddedGateway, model: &str, manual: Option<&str>) -> String {
    let r = g.handle(call(model, manual, false)).await;
    let status = r.status();
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).unwrap();
    v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .into()
}
#[tokio::test]
async fn api_key_binding_manual_override_sse_reload_and_restart() {
    let a = server("a").await;
    let b = server("b").await;
    let mut c = cfg(&a.url, &b.url);
    let mut other = c.routing.models[0].clone();
    other.model = "other".into();
    c.routing.models.push(other);
    let g = build(c.clone()).await;
    assert_eq!(text(&g, "alias", None).await, "a");
    assert_eq!(text(&g, "alias", None).await, "a");
    assert_eq!(text(&g, "alias", Some("b")).await, "b");
    assert_eq!(text(&g, "alias", None).await, "a");
    let r = g.handle(call("alias", None, true)).await;
    assert_eq!(r.status(), 200);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("[DONE]"));
    text(&g, "other", None).await;
    let status = g.control().binding_cache_status().unwrap().unwrap();
    assert_eq!(status.entries, 2);
    assert!(status.hits >= 4);
    let mut next = c.clone();
    next.routing.models[0].deployments.reverse();
    g.control().reload(next).await.unwrap();
    assert_eq!(text(&g, "alias", None).await, "a");
    let mut bad = call("alias", None, false);
    bad.headers_mut()
        .insert("authorization", "Bearer wrong".parse().unwrap());
    assert_eq!(g.handle(bad).await.status(), 401);
    assert_eq!(
        g.handle(call("alias", Some("missing"), false))
            .await
            .status(),
        400
    );
    g.control().shutdown(Duration::from_secs(1)).await;
    drop(g);
    let next = build(c).await;
    assert_eq!(text(&next, "alias", None).await, "a");
}
#[tokio::test]
async fn missing_trusted_host_identity_is_rejected_without_binding() {
    let a = server("a").await;
    let b = server("b").await;
    let mut c = cfg(&a.url, &b.url);
    c.routing.binding.as_mut().unwrap().host_managed_identity = true;
    let g = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .build()
        .await
        .unwrap();
    assert_eq!(g.handle(call("alias", None, false)).await.status(), 401);
    let mut one = call("alias", None, false);
    one.extensions_mut().insert(RoutingIdentity {
        tenant_id: 1,
        credential_id: 1,
    });
    assert_eq!(g.handle(one).await.status(), 200);
    let mut two = call("alias", None, false);
    two.extensions_mut().insert(RoutingIdentity {
        tenant_id: 1,
        credential_id: 2,
    });
    assert_eq!(g.handle(two).await.status(), 200);
    assert_eq!(
        g.control().binding_cache_status().unwrap().unwrap().entries,
        2
    );
}

#[tokio::test]
async fn byok_keys_are_isolated_and_never_persisted_as_plaintext() {
    let server=mock(|r|async move {
        let name=if r.uri().path()=="/a" {"a"}else{"b"};
        assert!(matches!(r.headers()["authorization"].to_str().unwrap(),"Bearer provider-user-one"|"Bearer provider-user-two"));
        assert!(!r.headers().contains_key("x-restai-upstream-key"));
        Response::new(json_body(json!({"id":"r","model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":name},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}})))
    }).await;
    let mut c = cfg(&format!("{}/a", server.url), &format!("{}/b", server.url));
    let database = c.routing.binding.as_ref().unwrap().path.clone();
    for d in &mut c.routing.deployments {
        d.byok = true;
    }
    c.byok = Some(Arc::new(ByokConfig {
        header: "x-restai-upstream-key".into(),
        prices: vec![],
    }));
    c.observability.enabled = true;
    c.observability.usage = true;
    let g = build(c).await;
    for (provider, expected) in [
        ("provider-user-one", "a"),
        ("provider-user-two", "b"),
        ("provider-user-one", "a"),
    ] {
        let mut r = call("alias", None, false);
        r.headers_mut()
            .insert("x-restai-upstream-key", provider.parse().unwrap());
        let response = g.handle(r).await;
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], expected);
    }
    assert_eq!(
        g.control().binding_cache_status().unwrap().unwrap().entries,
        2
    );
    g.control().shutdown(Duration::from_secs(1)).await;
    drop(g);
    let bytes = std::fs::read(database).unwrap();
    for secret in ["provider-user-one", "provider-user-two", "viewer-secret"] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
    }
}

#[tokio::test]
async fn shared_gateway_token_does_not_override_host_binding_identity() {
    let a = server("a").await;
    let b = server("b").await;
    let mut c = cfg(&a.url, &b.url);
    c.routing.binding.as_mut().unwrap().host_managed_identity = true;
    let g = build(c).await;
    assert_eq!(g.handle(call("alias", None, false)).await.status(), 401);
    for (credential_id, expected) in [(1, "a"), (2, "b"), (1, "a")] {
        let mut req = call("alias", None, false);
        req.extensions_mut().insert(RoutingIdentity {
            tenant_id: 1,
            credential_id,
        });
        let response = g.handle(req).await;
        assert_eq!(response.status(), 200);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["choices"][0]["message"]["content"], expected);
    }
}
