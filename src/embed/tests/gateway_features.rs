#![cfg(feature = "protocol-openai")]
mod support;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use restai_embed::{access::*, routing::*, telemetry::*};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::*;
fn reply() -> Value {
    json!({"id":"r","model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}})
}
fn cfg(url: &str) -> GatewayConfig {
    let mut c = config(url);
    c.routes[0].client_protocol = "openai".into();
    c.routes[0].upstream_protocol = "openai".into();
    c.max_upstream_inflight = Some(8);
    c
}
fn call(stream: bool) -> Request<Full<Bytes>> {
    request_at(
        "/custom",
        json!({"model":"alias","messages":[{"role":"user","content":"hi"}],"max_tokens":8,"stream":stream,"stream_options":{"include_usage":true}}),
    )
}
fn deployment(id: &str, url: &str, protocol: &str) -> DeploymentConfig {
    DeploymentConfig {
        id: id.into(),
        url: url.into(),
        protocol: protocol.into(),
        model: if protocol == "gemini" {
            None
        } else {
            Some("upstream".into())
        },
        metering_model: None,
        tokens: None,
        quota: None,
        api_key_env: None,
        byok: false,
        weight: 1,
        max_inflight: 8,
        failure_threshold: 1,
        cooldown_ms: 60_000,
        rate: None,
    }
}
fn route(c: &mut GatewayConfig, ds: Vec<DeploymentConfig>) {
    c.routing = RoutingConfig {
        binding: None,
        policies: Vec::new(),
        quotas: Vec::new(),
        models: vec![ModelRoute {
            path: "/custom".into(),
            model: "alias".into(),
            deployments: ds.iter().map(|d| d.id.clone()).collect(),
            retry: None,
            strategy: "priority".into(),
        }],
        deployments: ds,
    };
}
async fn gateway(c: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .build()
        .await
        .unwrap()
}
#[tokio::test]
async fn model_alias_rewrites_to_deployment_and_unknown_model_never_dispatches() {
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let server = mock(move |req| {
        let n = n.clone();
        async move {
            n.fetch_add(1, Ordering::Relaxed);
            let v: Value =
                serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(v["model"], "upstream");
            Response::new(json_body(reply()))
        }
    })
    .await;
    let mut c = cfg(&server.url);
    route(&mut c, vec![deployment("a", &server.url, "openai")]);
    let g = gateway(c).await;
    assert_eq!(g.handle(call(false)).await.status(), 200);
    let unknown = request_at("/custom", json!({"model":"missing"}));
    assert_eq!(g.handle(unknown).await.status(), 404);
    assert_eq!(count.load(Ordering::Relaxed), 1);
}
#[tokio::test]
async fn failure_is_not_replayed_but_next_request_falls_back_and_reload_keeps_circuit() {
    let failures = Arc::new(AtomicUsize::new(0));
    let f = failures.clone();
    let bad = mock(move |_| {
        f.fetch_add(1, Ordering::Relaxed);
        async {
            Response::builder()
                .status(503)
                .body(full("secret failure"))
                .unwrap()
        }
    })
    .await;
    let successes = Arc::new(AtomicUsize::new(0));
    let n = successes.clone();
    let good = mock(move |_| {
        n.fetch_add(1, Ordering::Relaxed);
        async { Response::new(json_body(reply())) }
    })
    .await;
    let mut c = cfg(&good.url);
    route(
        &mut c,
        vec![
            deployment("bad", &bad.url, "openai"),
            deployment("good", &good.url, "openai"),
        ],
    );
    c.observability.enabled = true;
    let g = gateway(c.clone()).await;
    let r = g.handle(call(false)).await;
    assert_eq!(r.status(), 503);
    drop(r);
    assert_eq!(successes.load(Ordering::Relaxed), 0);
    assert_eq!(failures.load(Ordering::Relaxed), 1);
    g.control().reload(c).await.unwrap();
    assert_eq!(g.handle(call(false)).await.status(), 200);
    assert_eq!(g.control().deployment_status()[0].circuit, "open");
    assert!(g.control().metrics().contains("deployment=\"bad\""));
    assert!(g.control().ready());
}
#[tokio::test]
async fn deployment_capacity_falls_back_and_body_ownership_spans_reload() {
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    let mut a = deployment("a", &server.url, "openai");
    a.max_inflight = 1;
    let mut b = deployment("b", &server.url, "openai");
    b.max_inflight = 1;
    route(&mut c, vec![a, b]);
    let g = gateway(c.clone()).await;
    let held = g.handle(call(false)).await;
    g.control().reload(c).await.unwrap();
    let other = g.handle(call(false)).await;
    assert_eq!(other.status(), 200);
    assert_eq!(g.handle(call(false)).await.status(), 503);
    assert_eq!(
        g.control()
            .deployment_status()
            .iter()
            .map(|s| s.inflight)
            .sum::<usize>(),
        2
    );
    drop(held);
    assert_eq!(g.handle(call(false)).await.status(), 200);
    drop(other);
}
#[tokio::test]
async fn deployment_credentials_are_snapshotted_from_injected_provider() {
    let server = mock(|req| async move {
        assert_eq!(req.headers()["authorization"], "Bearer deployment-secret");
        Response::new(json_body(reply()))
    })
    .await;
    let mut c = cfg(&server.url);
    let mut d = deployment("a", &server.url, "openai");
    d.api_key_env = Some("deploy-key".into());
    route(&mut c, vec![d]);
    let g = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "deploy-key".into(),
            "deployment-secret".into(),
        )]))))
        .build()
        .await
        .unwrap();
    let mut r = call(false);
    r.headers_mut()
        .insert("authorization", "Bearer client-secret".parse().unwrap());
    assert_eq!(g.handle(r).await.status(), 200);
}
#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn a_model_route_can_choose_another_wire_protocol() {
    let server=mock(|req|async move{let v:Value=serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();assert_eq!(v["model"],"upstream");assert_eq!(v["max_tokens"],8);Response::new(json_body(json!({"id":"a","model":"upstream","content":[{"type":"text","text":"cross-provider"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})))}).await;
    let mut c = cfg(&server.url);
    route(
        &mut c,
        vec![deployment("anthropic", &server.url, "anthropic")],
    );
    let g = gateway(c).await;
    let r = g.handle(call(false)).await;
    assert_eq!(r.status(), 200);
    let v: Value =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "cross-provider");
}
#[tokio::test]
async fn reports_include_early_auth_route_and_method_rejections_without_polling_bodies() {
    struct NoPoll;
    impl http_body::Body for NoPoll {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Bytes>, Self::Error>>>
        {
            panic!("rejected body polled")
        }
    }
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    c.observability.enabled = true;
    let q = Arc::new(ReportQueue::new(8).unwrap());
    let g = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::ApiKey {
            secret: "key".into(),
        })
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "key".into(),
            "expected".into(),
        )]))))
        .registry(plugin::Registry::builtins())
        .observer(q.clone())
        .build()
        .await
        .unwrap();
    for (path, method, status) in [
        ("/custom", "POST", 401),
        ("/custom", "GET", 405),
        ("/unknown", "POST", 404),
    ] {
        let r = g
            .handle(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(NoPoll)
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status(), status);
        assert!(r.headers().contains_key("x-request-id"));
        let report = q.pop().unwrap();
        assert_eq!(report.status, status);
        assert_eq!(report.phase, "failed");
    }
    let text = g.control().metrics();
    assert!(text.contains("status_class=\"4xx\"} 2"));
    assert!(text.contains("route=\"__unmatched__\""));
    assert_eq!(server.accepted.load(Ordering::Relaxed), 0);
}
#[tokio::test]
async fn trace_and_provider_id_are_correlated_and_metrics_do_not_label_user_metadata() {
    let parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let server = mock(move |req| async move {
        let child = req.headers()["traceparent"].to_str().unwrap();
        assert_eq!(&child[3..35], &parent[3..35]);
        assert_ne!(&child[36..52], &parent[36..52]);
        assert!(!req.headers().contains_key("baggage"));
        Response::builder()
            .header("x-request-id", "provider-123")
            .body(json_body(reply()))
            .unwrap()
    })
    .await;
    let mut c = cfg(&server.url);
    c.observability.enabled = true;
    c.observability.trace_context = true;
    c.observability.usage = true;
    let q = Arc::new(ReportQueue::new(8).unwrap());
    let g = EmbeddedGateway::builder(c.clone())
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .observer(q.clone())
        .build()
        .await
        .unwrap();
    let mut r = call(false);
    r.headers_mut()
        .insert("traceparent", parent.parse().unwrap());
    r.headers_mut()
        .insert("baggage", "secret=customer".parse().unwrap());
    r.extensions_mut().insert(HostContext {
        metadata: HashMap::from([
            ("tenant_id".into(), json!(999)),
            ("secret".into(), json!("must-not-be-a-label")),
        ]),
    });
    let r = g.handle(r).await;
    let request_id = r.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    r.into_body().collect().await.unwrap();
    let report = q.pop().unwrap();
    assert_eq!(report.request_id, request_id);
    assert_eq!(report.upstream_request_id.as_deref(), Some("provider-123"));
    assert_eq!(report.input_tokens, Some(3));
    assert_eq!(report.output_tokens, Some(2));
    assert_eq!(report.tenant_id, None);
    assert!(report.upstream_headers_micros.is_some());
    assert!(report.first_upstream_byte_micros.is_some());
    g.control().reload(c).await.unwrap();
    let metrics = g.control().metrics();
    assert!(metrics.contains("kind=\"input\"} 3"));
    assert!(!metrics.contains("must-not-be-a-label"));
    assert!(metrics.contains("status_class=\"2xx\"} 1"));
}
#[tokio::test]
async fn cancelled_sse_is_reported_once_and_releases_metric_active_gauge() {
    let server=mock(|_|async{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::stream!{yield Ok(http_body::Frame::data(Bytes::from_static(b"data: pending\n\n")));std::future::pending::<()>().await;})).unwrap()}).await;
    let mut c = cfg(&server.url);
    c.observability.enabled = true;
    let q = Arc::new(ReportQueue::new(8).unwrap());
    let g = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .observer(q.clone())
        .build()
        .await
        .unwrap();
    let mut body = g.handle(call(true)).await.into_body();
    body.frame().await.unwrap().unwrap();
    drop(body);
    let report = q.pop().unwrap();
    assert_eq!(report.phase, "cancelled");
    assert_eq!(report.status, 200);
    assert!(q.pop().is_none());
    assert!(
        g.control()
            .metrics()
            .contains("restai_active_requests{route=\"/custom\"} 0")
    );
}
fn quota() -> AccessConfig {
    AccessConfig {
        edge_rate: None,
        edge_buckets: 16,
        pepper_secret: "pepper".into(),
        tenants: vec![TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 8,
            max_inflight: 8,
            tokens_per_minute: Some(32),
        }],
        keys: vec![KeyConfig {
            id: 7,
            tenant_id: 1,
            secret_ref: "client".into(),
            rate: None,
            routes: vec!["/custom".into()],
            models: vec!["alias".into()],
        }],
        token_models: vec![TokenModelConfig {
            model: "alias".into(),
            max_input_tokens: 8,
            max_output_tokens: 8,
        }],
        accounting: None,
    }
}
fn authed(stream: bool) -> Request<Full<Bytes>> {
    let mut r = call(stream);
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    r
}
async fn quota_gateway(mut c: GatewayConfig, p: AccessConfig) -> EmbeddedGateway {
    c.access = Some(Arc::new(p));
    EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([
            ("pepper".into(), "p".repeat(32)),
            ("client".into(), "a".repeat(64)),
        ]))))
        .build()
        .await
        .unwrap()
}
#[tokio::test]
async fn tpm_without_money_refunds_actual_usage_and_preserves_debt_across_reload() {
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    c.access = Some(Arc::new(quota()));
    let g = quota_gateway(c.clone(), quota()).await;
    for _ in 0..4 {
        let r = g.handle(authed(false)).await;
        assert_eq!(r.status(), 200);
        r.into_body().collect().await.unwrap();
    }
    assert!(g.control().status().accounting.is_none());
    g.control().reload(c).await.unwrap();
    assert_eq!(g.handle(authed(false)).await.status(), 429);
}
#[tokio::test]
async fn tpm_cancel_without_final_usage_never_refunds_sent_reservation() {
    let server=mock(|_|async{Response::builder().header("content-type","text/event-stream").body(stream(async_stream::stream!{yield Ok(http_body::Frame::data(Bytes::from_static(b"data: {\"id\":\"c\",\"model\":\"alias\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n")));std::future::pending::<()>().await;})).unwrap()}).await;
    let g = quota_gateway(cfg(&server.url), quota()).await;
    for _ in 0..2 {
        let r = g.handle(authed(true)).await;
        assert_eq!(r.status(), 200);
        let mut body = r.into_body();
        body.frame().await.unwrap().unwrap();
        drop(body);
    }
    assert_eq!(g.handle(authed(true)).await.status(), 429);
}
#[tokio::test]
async fn metered_stream_forces_usage_upstream_and_delivers_it_to_client_by_default() {
    let server=mock(|req|async move{let v:Value=serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();assert_eq!(v["stream_options"]["include_usage"],true);Response::builder().header("content-type","text/event-stream").body(full("data: {\"id\":\"c\",\"model\":\"alias\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n")).unwrap()}).await;
    let g = quota_gateway(cfg(&server.url), quota()).await;
    let mut r = authed(true);
    *r.body_mut()=Full::new(Bytes::from_static(br#"{"model":"alias","messages":[{"role":"user","content":"hi"}],"max_tokens":8,"stream":true}"#));
    let r = g.handle(r).await;
    assert_eq!(r.status(), 200);
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(text.contains("hi"));
    assert!(text.contains("[DONE]"));
    assert!(text.contains("\"prompt_tokens\":3"));
    assert!(text.contains("\"completion_tokens\":2"));
}
#[tokio::test]
async fn malformed_new_configuration_rolls_back_without_resetting_metrics_or_live_requests() {
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    c.observability.enabled = true;
    route(&mut c, vec![deployment("a", &server.url, "openai")]);
    let g = gateway(c.clone()).await;
    let held = g.handle(call(false)).await;
    c.routing.models[0].deployments = vec!["not-installed".into()];
    assert!(g.control().reload(c).await.is_err());
    assert_eq!(g.control().status().generation, 1);
    assert_eq!(g.control().deployment_status()[0].inflight, 1);
    drop(held);
    assert_eq!(g.handle(call(false)).await.status(), 200);
}

#[tokio::test]
async fn optional_usage_observation_preserves_unknown_and_malformed_raw_sse() {
    for payload in [
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"opaque\"}}]}\n\ndata: [DONE]\n\n",
        "data: not-json\n\n",
        "data: {\"usage\":{\"prompt_tokens\":\"invalid\"}}\n\n",
    ] {
        let server = mock(move |_| async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(full(payload))
                .unwrap()
        })
        .await;
        let mut c = cfg(&server.url);
        c.observability.enabled = true;
        c.observability.usage = true;
        let g = gateway(c).await;
        let res = g.handle(call(true)).await;
        assert_eq!(res.status(), 200);
        assert_eq!(
            res.into_body().collect().await.unwrap().to_bytes().as_ref(),
            payload.as_bytes()
        );
    }
}
#[tokio::test]
async fn request_hooks_select_the_post_hook_model() {
    struct Change;
    struct Hook;
    impl plugin::Module for Change {
        fn name(&self) -> &str {
            "change"
        }
        fn create(&self) -> Box<dyn plugin::Filter> {
            Box::new(Hook)
        }
    }
    impl plugin::Filter for Hook {
        fn on_request(&mut self, _: &mut plugin::RequestContext, v: &mut Value) -> Result<()> {
            v["model"] = json!("alias");
            Ok(())
        }
        fn needs_response_json(&self) -> bool {
            false
        }
        fn needs_sse_events(&self) -> bool {
            false
        }
    }
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    c.routes[0].filters = vec!["change".into()];
    route(&mut c, vec![deployment("a", &server.url, "openai")]);
    let mut registry = plugin::Registry::builtins();
    registry.register_module(Arc::new(Change)).unwrap();
    let g = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(registry)
        .build()
        .await
        .unwrap();
    let r = request_at(
        "/custom",
        json!({"model":"before-hook","messages":[{"role":"user","content":"hi"}],"max_tokens":8}),
    );
    assert_eq!(g.handle(r).await.status(), 200);
}
#[tokio::test]
async fn authorization_filters_deployments_before_admission() {
    let denied = mock(|_| async { panic!("unauthorized deployment reached") }).await;
    let allowed = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&allowed.url);
    let mut a = deployment("denied", &denied.url, "openai");
    a.metering_model = Some("other-provider:upstream".into());
    let mut b = deployment("allowed", &allowed.url, "openai");
    b.metering_model = Some("approved-provider:upstream".into());
    route(&mut c, vec![a, b]);
    let mut p = quota();
    p.keys[0].models = vec!["approved-provider:upstream".into()];
    p.token_models[0].model = "approved-provider:upstream".into();
    let g = quota_gateway(c, p).await;
    assert_eq!(g.handle(authed(false)).await.status(), 200);
    assert_eq!(denied.accepted.load(Ordering::Relaxed), 0);
}
#[tokio::test]
async fn deployment_tpm_falls_back_and_is_shared_across_handles_and_reload() {
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    let mut a = deployment("a", &server.url, "openai");
    a.tokens = Some(DeploymentTokenLimit {
        tokens_per_minute: 24,
        max_input_tokens: 8,
        max_output_tokens: 8,
    });
    let mut b = deployment("b", &server.url, "openai");
    b.tokens = a.tokens.clone();
    route(&mut c, vec![a, b]);
    let q = Arc::new(ReportQueue::new(16).unwrap());
    let g = EmbeddedGateway::builder(c.clone())
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .observer(q.clone())
        .build()
        .await
        .unwrap();
    for _ in 0..2 {
        let r = g.handle(call(false)).await;
        assert_eq!(r.status(), 200);
        r.into_body().collect().await.unwrap();
        assert_eq!(q.pop().unwrap().deployment.as_deref(), Some("a"));
    }
    g.control().reload(c).await.unwrap();
    let r = g.handle(call(false)).await;
    assert_eq!(r.status(), 200);
    r.into_body().collect().await.unwrap();
    assert_eq!(q.pop().unwrap().deployment.as_deref(), Some("b"));
    let r = g.handle(call(false)).await;
    assert_eq!(r.status(), 200);
    r.into_body().collect().await.unwrap();
    assert_eq!(g.handle(call(false)).await.status(), 429);
    assert!(g.control().status().accounting.is_none());
}
#[tokio::test]
async fn asynchronous_file_reports_are_bounded_flushed_and_not_financial_records() {
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    c.observability.enabled = true;
    let path = std::env::temp_dir().join(format!(
        "restai-telemetry-{}-{}.jsonl",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::SeqCst)
    ));
    c.observability.report_file = Some(path.clone());
    c.observability.report_flush_interval_ms = 1;
    let g = gateway(c).await;
    let res = g.handle(call(false)).await;
    let id = res.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    res.into_body().collect().await.unwrap().to_bytes();
    let _ = g
        .control()
        .shutdown(std::time::Duration::from_secs(1))
        .await;
    let lines = std::fs::read_to_string(&path).unwrap();
    let record: Value = serde_json::from_str(lines.lines().next().unwrap()).unwrap();
    assert_eq!(record["request_id"], id);
    assert_eq!(record["phase"], "completed");
    assert!(record.get("charge_peta").is_none());
    assert!(record.get("messages").is_none());
    assert!(!lines.contains("authorization"));
    let _ = std::fs::remove_file(path);
}
static TEMP: AtomicUsize = AtomicUsize::new(0);

#[tokio::test]
async fn multiple_models_and_deployments_share_provider_account_concurrency_and_tokens() {
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    let mut a = deployment("a", &server.url, "openai");
    a.tokens = Some(DeploymentTokenLimit {
        tokens_per_minute: 1000,
        max_input_tokens: 8,
        max_output_tokens: 8,
    });
    a.quota = Some("account".into());
    let mut b = deployment("b", &server.url, "openai");
    b.tokens = a.tokens.clone();
    b.quota = a.quota.clone();
    route(&mut c, vec![a, b]);
    c.routing.quotas = vec![QuotaConfig {
        id: "account".into(),
        max_inflight: 1,
        rate: None,
        tokens_per_minute: Some(24),
    }];
    let g = gateway(c.clone()).await;
    let held = g.handle(call(false)).await;
    assert_eq!(held.status(), 200);
    assert_eq!(g.handle(call(false)).await.status(), 503);
    held.into_body().collect().await.unwrap().to_bytes();
    g.control().reload(c).await.unwrap();
    let next = g.handle(call(false)).await;
    assert_eq!(next.status(), 200);
    next.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(g.handle(call(false)).await.status(), 429);
}
#[tokio::test]
async fn custom_async_protocol_routes_an_envelope_with_exactly_one_decode() {
    use protocol::{Completion, GenerateRequest, ProtocolAdapter, StreamDecoder, StreamEncoder};
    struct Envelope(Arc<AtomicUsize>);
    impl ProtocolAdapter for Envelope {
        fn name(&self) -> &str {
            "envelope"
        }
        fn asynchronous(&self) -> bool {
            true
        }
        fn decode_request(&self, mut v: Value) -> Result<GenerateRequest> {
            self.0.fetch_add(1, Ordering::Relaxed);
            protocol::openai::Adapter.decode_request(v["payload"].take())
        }
        fn encode_request(&self, r: &GenerateRequest) -> Result<Value> {
            protocol::openai::Adapter.encode_request(r)
        }
        fn decode_response(&self, v: Value) -> Result<Completion> {
            protocol::openai::Adapter.decode_response(v)
        }
        fn encode_response(&self, r: &Completion) -> Result<Value> {
            protocol::openai::Adapter.encode_response(r)
        }
        fn stream_decoder(&self, max: usize) -> Box<dyn StreamDecoder> {
            protocol::openai::Adapter.stream_decoder(max)
        }
        fn stream_encoder(&self, model: &str, usage: bool, max: usize) -> Box<dyn StreamEncoder> {
            protocol::openai::Adapter.stream_encoder(model, usage, max)
        }
    }
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    c.routes[0].client_protocol = "envelope".into();
    route(&mut c, vec![deployment("a", &server.url, "openai")]);
    let count = Arc::new(AtomicUsize::new(0));
    let mut registry = plugin::Registry::builtins();
    registry
        .register_adapter(Arc::new(Envelope(count.clone())))
        .unwrap();
    let g = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(registry)
        .build()
        .await
        .unwrap();
    let r = request_at(
        "/custom",
        json!({"payload":{"model":"alias","messages":[{"role":"user","content":"hi"}],"max_tokens":8}}),
    );
    let r = g.handle(r).await;
    assert_eq!(r.status(), 200);
    r.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(count.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn metrics_cannot_reuse_gateway_secret_even_through_an_alias() {
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    c.observability.enabled = true;
    c.observability.metrics_path = Some("/metrics".into());
    c.observability.metrics_key_env = Some("metrics".into());
    let result = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::ApiKey {
            secret: "api".into(),
        })
        .secrets(Arc::new(MapSecrets(HashMap::from([
            ("api".into(), "same".into()),
            ("metrics".into(), "same".into()),
        ]))))
        .registry(plugin::Registry::builtins())
        .build()
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn expanded_deployments_do_not_reduce_entry_route_reading_capacity() {
    use http_body::Frame;
    use http_body_util::StreamBody;
    use std::time::Duration;
    use tokio::sync::oneshot;
    for routed in [false, true] {
        let server = mock(|_| async { Response::new(json_body(reply())) }).await;
        let mut c = cfg(&server.url);
        // A second, unused entry preserves route isolation: 4 / 2 = 2 readers.
        c.max_reading = 4;
        let mut second = c.routes[0].clone();
        second.path = "/other".into();
        c.routes.push(second);
        if routed {
            route(
                &mut c,
                (0..8)
                    .map(|i| deployment(&format!("d{i}"), &server.url, "openai"))
                    .collect(),
            );
        }
        let g = gateway(c).await;
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let (tx, rx) = oneshot::channel();
            let clone = g.clone();
            let body = StreamBody::new(async_stream::stream! {
                let _ = tx.send(());
                futures_util::future::pending::<()>().await;
                yield Ok::<_, std::convert::Infallible>(Frame::data(Bytes::new()));
            });
            tasks.push(tokio::spawn(async move {
                clone
                    .handle(
                        Request::post("/custom")
                            .header("content-type", "application/json")
                            .body(body)
                            .unwrap(),
                    )
                    .await
            }));
            let admitted = tokio::time::timeout(Duration::from_secs(1), rx).await;
            if !matches!(admitted, Ok(Ok(()))) {
                for task in tasks {
                    task.abort();
                    let _ = task.await;
                }
                panic!("reader rejected after deployment expansion: routed={routed}");
            }
        }
        assert_eq!(g.handle(call(false)).await.status(), 503);
        let response = g
            .handle(request_at(
                "/other",
                json!({"model":"alias","messages":[{"role":"user","content":"hi"}]}),
            ))
            .await;
        assert_eq!(response.status(), 200);
        drop(response);
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        assert_eq!(g.handle(call(false)).await.status(), 200);
        let _ = g.control().shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn failed_output_refunds_known_tenant_deployment_and_shared_tpm() {
    struct FailOutput;
    impl plugin::Module for FailOutput {
        fn name(&self) -> &str {
            "fail-output"
        }
        fn create(&self) -> Box<dyn plugin::Filter> {
            Box::new(Self)
        }
    }
    impl plugin::Filter for FailOutput {
        fn needs_request_json(&self) -> bool {
            false
        }
        fn needs_sse_events(&self) -> bool {
            false
        }
        fn on_response(&mut self, _: &mut plugin::RequestContext, _: &mut Value) -> Result<()> {
            Err(Error::Plugin("output failed".into()))
        }
    }
    for limited in 0..3 {
        let sent = Arc::new(AtomicUsize::new(0));
        let count = sent.clone();
        let server = mock(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { Response::new(json_body(reply())) }
        })
        .await;
        let mut c = cfg(&server.url);
        c.routes[0].filters = vec!["fail-output".into()];
        let mut registry = plugin::Registry::builtins();
        registry.register_module(Arc::new(FailOutput)).unwrap();
        let mut builder;
        if limited == 0 {
            let mut p = quota();
            p.tenants[0].tokens_per_minute = Some(21);
            c.access = Some(Arc::new(p));
            builder = EmbeddedGateway::builder(c).secrets(Arc::new(MapSecrets(HashMap::from([
                ("pepper".into(), "p".repeat(32)),
                ("client".into(), "a".repeat(64)),
            ]))));
        } else {
            let mut d = deployment("a", &server.url, "openai");
            d.tokens = Some(DeploymentTokenLimit {
                tokens_per_minute: if limited == 1 { 21 } else { 1000 },
                max_input_tokens: 8,
                max_output_tokens: 8,
            });
            if limited == 2 {
                d.quota = Some("shared".into());
            }
            route(&mut c, vec![d]);
            if limited == 2 {
                c.routing.quotas = vec![QuotaConfig {
                    id: "shared".into(),
                    max_inflight: 8,
                    rate: None,
                    tokens_per_minute: Some(21),
                }];
            }
            builder = EmbeddedGateway::builder(c).auth(AuthPolicy::HostManaged);
        }
        builder = builder.registry(registry);
        let g = builder.build().await.unwrap();
        for _ in 0..2 {
            let r = if limited == 0 {
                authed(false)
            } else {
                call(false)
            };
            assert_eq!(g.handle(r).await.status(), 502);
        }
        let r = if limited == 0 {
            authed(false)
        } else {
            call(false)
        };
        assert_eq!(g.handle(r).await.status(), 429);
        assert_eq!(sent.load(Ordering::SeqCst), 2);
        if limited != 0 {
            let deployments = g.control().deployment_status();
            assert_eq!(deployments[0].circuit, "closed");
            assert_eq!(deployments[0].failures, 0);
        }
        let _ = g
            .control()
            .shutdown(std::time::Duration::from_secs(1))
            .await;
    }
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn invalid_provider_json_still_opens_its_circuit() {
    for usage in [false, true] {
        let server = mock(|_| async { Response::new(full("{invalid json")) }).await;
        let mut c = cfg(&server.url);
        c.routes[0].client_protocol = "anthropic".into();
        c.observability.enabled = usage;
        c.observability.usage = usage;
        route(&mut c, vec![deployment("a", &server.url, "openai")]);
        let g = gateway(c).await;
        let response = g
            .handle(request_at(
                "/custom",
                json!({"model":"alias","messages":[{"role":"user","content":"hi"}],"max_tokens":8}),
            ))
            .await;
        assert_eq!(response.status(), 502);
        drop(response);
        let deployments = g.control().deployment_status();
        assert_eq!(deployments[0].circuit, "open");
        assert_eq!(deployments[0].failures, 1);
        let _ = g
            .control()
            .shutdown(std::time::Duration::from_secs(1))
            .await;
    }
}

#[tokio::test]
async fn failed_reload_does_not_register_candidate_deployment_or_quota_debt() {
    let server = mock(|_| async { Response::new(json_body(reply())) }).await;
    let mut c = cfg(&server.url);
    let g = gateway(c.clone()).await;
    let mut d = deployment("unpublished", &server.url, "openai");
    d.quota = Some("unpublished-account".into());
    route(&mut c, vec![d]);
    c.routing.quotas = vec![QuotaConfig {
        id: "unpublished-account".into(),
        max_inflight: 1,
        rate: None,
        tokens_per_minute: None,
    }];
    c.observability.enabled = true;
    c.observability.report_file = Some(
        std::env::temp_dir()
            .join(format!(
                "restai-missing-parent-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .join("report.jsonl"),
    );
    assert!(g.control().reload(c.clone()).await.is_err());
    assert!(g.control().deployment_status().is_empty());
    c.observability.report_file = None;
    c.routing.quotas[0].max_inflight = 2;
    c.routing.deployments[0].rate = Some(RateConfig {
        requests: 1,
        period_ms: 60_000,
        burst_extra: 0,
        worker_slices: 0,
    });
    g.control().reload(c.clone()).await.unwrap();
    let response = g.handle(call(false)).await;
    assert_eq!(response.status(), 200);
    text(response).await;
    // A successful publication must retain debt even after its snapshot is removed.
    let mut empty = c.clone();
    empty.routing = RoutingConfig::default();
    g.control().reload(empty).await.unwrap();
    g.control().reload(c.clone()).await.unwrap();
    assert_eq!(g.handle(call(false)).await.status(), 503);
    c.routing.quotas[0].max_inflight = 3;
    assert!(g.control().reload(c).await.is_err());
}

#[tokio::test]
async fn local_rate_limited_primary_preserves_shared_rpm_for_backup_http_request() {
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let n = primary_calls.clone();
    let primary = mock(move |_| {
        n.fetch_add(1, Ordering::SeqCst);
        async { Response::new(json_body(reply())) }
    })
    .await;
    let backup_calls = Arc::new(AtomicUsize::new(0));
    let n = backup_calls.clone();
    let backup = mock(move |_| {
        n.fetch_add(1, Ordering::SeqCst);
        async { Response::new(json_body(reply())) }
    })
    .await;
    let mut c = cfg(&primary.url);
    let mut a = deployment("a", &primary.url, "openai");
    a.quota = Some("account".into());
    a.rate = Some(RateConfig {
        requests: 1,
        period_ms: 60_000,
        burst_extra: 0,
        worker_slices: 0,
    });
    let mut b = deployment("b", &backup.url, "openai");
    b.quota = Some("account".into());
    route(&mut c, vec![a, b]);
    c.routing.quotas = vec![QuotaConfig {
        id: "account".into(),
        max_inflight: 8,
        tokens_per_minute: None,
        rate: Some(RateConfig {
            requests: 2,
            period_ms: 60_000,
            burst_extra: 1,
            worker_slices: 0,
        }),
    }];
    let g = gateway(c).await;
    for _ in 0..2 {
        let response = g.handle(call(false)).await;
        assert_eq!(response.status(), 200);
        text(response).await;
    }
    assert_eq!(g.handle(call(false)).await.status(), 503);
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
}
