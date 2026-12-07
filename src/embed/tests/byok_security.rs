#![cfg(all(feature = "protocol-openai", feature = "protocol-anthropic"))]
mod support;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use restai_embed::{telemetry::ReportQueue, *};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::*;
const PATH: &str = "/v1/chat/completions";
static TEMP: AtomicUsize = AtomicUsize::new(0);
fn config_for(url: &str) -> GatewayConfig {
    let mut c = GatewayConfig::default();
    c.observability.enabled = true;
    c.observability.usage = true;
    c.byok = Some(Arc::new(ByokConfig {
        header: "x-restai-upstream-key".into(),
        ..Default::default()
    }));
    c.routes.push(Route {
        path: PATH.into(),
        client_protocol: "openai".into(),
        upstream_protocol: "openai".into(),
        upstream_url: format!("{url}/inference"),
        upstream_model: Some("actual".into()),
        api_key_env: None,
        byok: true,
        stream: None,
        filters: vec![],
        portal_models: false,
    });
    c
}
fn deployment(id: &str, url: &str, byok: bool, protocol: &str) -> routing::DeploymentConfig {
    serde_json::from_value(json!({"id":id,"protocol":protocol,"url":format!("{url}/v1/messages"),"model":"actual","byok":byok,"api_key_env":(!byok).then_some("static"),"failure_threshold":1})).unwrap()
}
fn routed(c: &mut GatewayConfig, deployments: Vec<routing::DeploymentConfig>) {
    c.routes[0].byok = false;
    c.routing.models = vec![routing::ModelRoute {
        path: PATH.into(),
        model: "public".into(),
        deployments: deployments.iter().map(|d| d.id.clone()).collect(),
        retry: None,
        strategy: "priority".into(),
    }];
    c.routing.deployments = deployments;
}
fn local_access(c: &mut GatewayConfig) {
    c.access = Some(Arc::new(access::AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![access::TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 8,
            max_inflight: 1,
            tokens_per_minute: None,
        }],
        keys: vec![access::KeyConfig {
            id: 7,
            tenant_id: 1,
            secret_ref: "local".into(),
            rate: None,
            routes: vec![PATH.into()],
            models: vec!["actual".into()],
        }],
        token_models: vec![],
        accounting: None,
    }));
}
fn secrets() -> Arc<MapSecrets> {
    Arc::new(MapSecrets(HashMap::from([
        ("static".into(), "platform-key".into()),
        ("local".into(), "a".repeat(64)),
        ("pepper".into(), "p".repeat(32)),
        (
            "RESTAI_PORTAL_TOKEN".into(),
            "portal-service-secret-for-byok-regression".into(),
        ),
    ])))
}
async fn build(c: GatewayConfig) -> (EmbeddedGateway, Arc<ReportQueue>) {
    let native = c.access.is_some() || c.portal.is_some();
    let q = Arc::new(ReportQueue::new(64).unwrap());
    let b = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(secrets())
        .observer(q.clone());
    let b = if native {
        b
    } else {
        b.auth(AuthPolicy::HostManaged)
    };
    (b.build().await.unwrap(), q)
}
fn call(path: &str, model: &str, key: Option<&str>, auth: Option<&str>) -> Request<Full<Bytes>> {
    let mut req = request_at(
        path,
        json!({"model":model,"messages":[{"role":"user","content":"hello"}],"max_tokens":8}),
    );
    if let Some(key) = key {
        req.headers_mut()
            .insert("x-restai-upstream-key", key.parse().unwrap());
    }
    if let Some(auth) = auth {
        req.headers_mut()
            .insert("authorization", format!("Bearer {auth}").parse().unwrap());
    }
    req
}
fn completion() -> Value {
    json!({"id":"c","model":"actual","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})
}
fn local_key() -> String {
    format!("7.{}", "a".repeat(64))
}

#[tokio::test]
async fn count_mixed_channels_never_replace_static_auth_with_a_caller_key() {
    let static_hits = Arc::new(AtomicUsize::new(0));
    let n = static_hits.clone();
    let static_server = mock(move |req| {
        let n = n.clone();
        async move {
            assert_eq!(req.uri().path(), "/v1/messages/count_tokens");
            assert_eq!(req.headers()["x-api-key"], "platform-key");
            assert!(!req.headers().contains_key("x-restai-upstream-key"));
            n.fetch_add(1, Ordering::SeqCst);
            Response::new(json_body(json!({"input_tokens":5})))
        }
    })
    .await;
    let caller_hits = Arc::new(AtomicUsize::new(0));
    let n = caller_hits.clone();
    let caller_server = mock(move |req| {
        let n = n.clone();
        async move {
            assert_eq!(req.headers()["x-api-key"], "caller-key");
            n.fetch_add(1, Ordering::SeqCst);
            Response::new(json_body(json!({"input_tokens":7})))
        }
    })
    .await;
    for caller_first in [false, true] {
        let mut c = config_for(&static_server.url);
        let mut ds = vec![
            deployment("static", &static_server.url, false, "anthropic"),
            deployment("caller", &caller_server.url, true, "anthropic"),
        ];
        if caller_first {
            ds.reverse();
        }
        routed(&mut c, ds);
        let (g, _) = build(c).await;
        for key in [None, Some("caller-key")] {
            let r = g
                .handle(call(&format!("{PATH}/count_tokens"), "public", key, None))
                .await;
            assert_eq!(r.status(), 200);
            text(r).await;
        }
    }
    assert_eq!(static_hits.load(Ordering::SeqCst), 3);
    assert_eq!(caller_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn direct_byok_checks_model_acl_and_holds_tenant_execution_across_reload() {
    let server = mock(|_| async { Response::new(json_body(completion())) }).await;
    let mut c = config_for(&server.url);
    c.routes[0].upstream_model = None;
    local_access(&mut c);
    let (g, _) = build(c.clone()).await;
    let auth = local_key();
    assert_eq!(
        g.handle(call(PATH, "forbidden", Some("caller-key"), Some(&auth)))
            .await
            .status(),
        403
    );
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    let held = g
        .handle(call(PATH, "actual", Some("caller-key"), Some(&auth)))
        .await;
    assert_eq!(held.status(), 200);
    assert_eq!(
        g.handle(call(PATH, "actual", Some("caller-key"), Some(&auth)))
            .await
            .status(),
        429
    );
    g.control().reload(c).await.unwrap();
    assert_eq!(
        g.handle(call(PATH, "actual", Some("caller-key"), Some(&auth)))
            .await
            .status(),
        429
    );
    text(held).await;
    assert_eq!(
        g.handle(call(PATH, "actual", Some("caller-key"), Some(&auth)))
            .await
            .status(),
        200
    );
}

#[tokio::test]
async fn direct_byok_enforces_local_token_caps_without_prepaid_accounting() {
    let server = mock(|_| async { Response::new(json_body(completion())) }).await;
    let mut c = config_for(&server.url);
    local_access(&mut c);
    let a = Arc::make_mut(c.access.as_mut().unwrap());
    a.tenants[0].tokens_per_minute = Some(16);
    a.token_models = vec![access::TokenModelConfig {
        model: "actual".into(),
        max_input_tokens: 2,
        max_output_tokens: 8,
    }];
    let (g, _) = build(c).await;
    let auth = local_key();
    for expected in [200, 200, 200, 429] {
        let r = g
            .handle(call(PATH, "actual", Some("caller-key"), Some(&auth)))
            .await;
        assert_eq!(r.status(), expected);
        text(r).await;
    }
}

#[tokio::test]
async fn local_access_can_select_and_meter_byok_deployments() {
    let server = mock(|req| async move {
        assert_eq!(req.headers()["authorization"], "Bearer caller-key");
        Response::new(json_body(completion()))
    })
    .await;
    let mut c = config_for(&server.url);
    routed(
        &mut c,
        vec![deployment("caller", &server.url, true, "openai")],
    );
    local_access(&mut c);
    let (g, _) = build(c).await;
    let auth = local_key();
    let r = g
        .handle(call(PATH, "public", Some("caller-key"), Some(&auth)))
        .await;
    assert_eq!(r.status(), 200);
    text(r).await;
    assert_eq!(
        g.handle(call(PATH, "public", None, Some(&auth)))
            .await
            .status(),
        401
    );
}

#[tokio::test]
async fn caller_rate_limit_does_not_open_the_shared_deployment_circuit() {
    let hits = Arc::new(AtomicUsize::new(0));
    let n = hits.clone();
    let server = mock(move |req| {
        let n = n.clone();
        async move {
            n.fetch_add(1, Ordering::SeqCst);
            if req.headers()["authorization"] == "Bearer key-a" {
                Response::builder()
                    .status(429)
                    .header("retry-after", "60")
                    .body(json_body(json!({"error":{"message":"account limit"}})))
                    .unwrap()
            } else {
                Response::new(json_body(completion()))
            }
        }
    })
    .await;
    let mut c = config_for(&server.url);
    routed(
        &mut c,
        vec![deployment("caller", &server.url, true, "openai")],
    );
    let (g, _) = build(c.clone()).await;
    let a = g.handle(call(PATH, "public", Some("key-a"), None)).await;
    assert_eq!(a.status(), 429);
    assert_eq!(a.headers()["retry-after"], "60");
    text(a).await;
    g.control().reload(c).await.unwrap();
    let b = g.handle(call(PATH, "public", Some("key-b"), None)).await;
    assert_eq!(b.status(), 200);
    text(b).await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

fn tools(url: &str) -> server_tools::ServerToolsConfig {
    server_tools::ServerToolsConfig {
        servers: vec![server_tools::McpServerConfig {
            id: "mock".into(),
            url: format!("{url}/mcp"),
            credential_ref: None,
            allowed_tools: vec!["search".into()],
            preauthorized_read_only: true,
            protocol_versions: vec!["2026-07-28".into()],
            allow_http: true,
            allow_private_network: true,
            max_inflight: 1,
        }],
        profiles: vec![server_tools::ToolProfile {
            id: "test".into(),
            servers: vec!["mock".into()],
            tenant_ids: vec![1],
            credential_ids: vec![7],
            ..Default::default()
        }],
        routes: vec![server_tools::ToolRoute {
            path: PATH.into(),
            profiles: vec!["test".into()],
            default_profile: Some("test".into()),
        }],
        ..Default::default()
    }
}
fn journal_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "restai-byok-security-{}-{}.jsonl",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::SeqCst)
    ))
}
async fn portal_server(
    models: Value,
    grants: Arc<AtomicUsize>,
    settles: Arc<AtomicUsize>,
) -> Server {
    mock(move |req| {let models=models.clone();let grants=grants.clone();let settles=settles.clone();async move {
        let path=req.uri().path().to_owned();
        let body:Value=if req.method()==http::Method::POST {serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap()}else{json!({})};
        let value=match path.as_str() {
            "/api/billing/gateway/resolve"=>json!({"key_id":"7","tenant_id":"1","account_id":"account-1","currency":"USD","version":1,"routes":[PATH],"models":models,"valid_for_ms":5000}),
            "/api/billing/gateway/catalog"=>json!({"version":"audit0001","providers":[],"models":[]}),
            "/api/billing/gateway/changes"=>json!({"events":[],"cursor":"0"}),
            "/api/billing/gateway/grants"=>{grants.fetch_add(1,Ordering::SeqCst);json!({"grant_id":"00000000-0000-4000-8000-000000000007","key_id":"7","account_id":"account-1","money_peta":"1000000000000000","tokens":"1000000","expires_at_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64+60000,"models":models})},
            "/api/billing/gateway/settle"=>{settles.fetch_add(1,Ordering::SeqCst);json!({"accepted":body["records"].as_array().unwrap().len(),"duplicates":0})},
            "/api/billing/gateway/returns"=>json!({"returned":true}),
            _=>panic!("unexpected portal request {path}"),
        };Response::new(json_body(value))
    }}).await
}
fn with_portal(c: &mut GatewayConfig, url: &str, journal: &std::path::Path) {
    c.portal = Some(Arc::new(portal::PortalConfig {
        url: url.into(),
        journal: journal.into(),
        ..Default::default()
    }));
}
async fn stop_portal(g: EmbeddedGateway, journal: &std::path::Path) {
    let stopped = g.control().shutdown(Duration::from_secs(5)).await;
    assert!(stopped.status.native_idle());
    drop(g);
    std::fs::remove_file(journal).unwrap();
}
#[tokio::test]
async fn direct_byok_portal_requires_both_model_permission_and_payment_mode() {
    let grants = Arc::new(AtomicUsize::new(0));
    let settles = Arc::new(AtomicUsize::new(0));
    let portal = portal_server(
        json!([{"model":"actual","byok":true}]),
        grants.clone(),
        settles.clone(),
    )
    .await;
    let server = mock(|_| async { Response::new(json_body(completion())) }).await;
    let mut c = config_for(&server.url);
    c.routes[0].upstream_model = None;
    let journal = journal_path();
    with_portal(&mut c, &portal.url, &journal);
    let (g, _) = build(c).await;
    assert_eq!(
        g.handle(call(
            PATH,
            "forbidden",
            Some("caller-key"),
            Some("portal-client-credential")
        ))
        .await
        .status(),
        403
    );
    let r = g
        .handle(call(
            PATH,
            "actual",
            Some("caller-key"),
            Some("portal-client-credential"),
        ))
        .await;
    assert_eq!(r.status(), 200);
    text(r).await;
    assert_eq!(grants.load(Ordering::SeqCst), 0);
    assert_eq!(settles.load(Ordering::SeqCst), 0);
    stop_portal(g, &journal).await;
}
#[tokio::test]
async fn server_tools_preserve_portal_payment_mode_in_both_directions() {
    for byok in [true, false] {
        let grants = Arc::new(AtomicUsize::new(0));
        let settles = Arc::new(AtomicUsize::new(0));
        let models = if byok {
            json!([{"model":"actual","byok":true}])
        } else {
            json!([{"model":"actual","max_input_tokens":8,"max_output_tokens":8,"price_version":"1","pricing":{"currency":"USD","input_per_million":"1","output_per_million":"2"}}])
        };
        let portal = portal_server(models, grants.clone(), settles.clone()).await;
        let server = mock(move |req| async move {
            assert_eq!(
                req.headers()["authorization"],
                if byok {
                    "Bearer caller-key"
                } else {
                    "Bearer platform-key"
                }
            );
            Response::builder()
                .header("content-type", "application/json")
                .body(json_body(completion()))
                .unwrap()
        })
        .await;
        let mut c = config_for(&server.url);
        routed(
            &mut c,
            vec![
                deployment("static", &server.url, false, "openai"),
                deployment("caller", &server.url, true, "openai"),
            ],
        );
        let journal = journal_path();
        with_portal(&mut c, &portal.url, &journal);
        let g = EmbeddedGateway::builder(c)
            .registry(plugin::Registry::builtins())
            .secrets(secrets())
            .server_tools(tools(&server.url))
            .build()
            .await
            .unwrap();
        // "none" skips MCP discovery but still executes the tool orchestration path.
        let make = |key: Option<&str>| {
            let mut req = call(PATH, "public", key, Some("portal-client-credential"));
            let body = json!({"model":"public","messages":[{"role":"user","content":"hi"}],"max_tokens":8,"tool_choice":"none"});
            *req.body_mut() = Full::new(Bytes::from(body.to_string()));
            req
        };
        if byok {
            assert_eq!(g.handle(make(None)).await.status(), 401);
            assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
        }
        let r = g.handle(make(Some("caller-key"))).await;
        assert_eq!(r.status(), 200);
        text(r).await;
        if !byok {
            until(|| settles.load(Ordering::SeqCst) > 0).await;
        }
        assert_eq!(grants.load(Ordering::SeqCst), usize::from(!byok));
        assert_eq!(settles.load(Ordering::SeqCst), usize::from(!byok));
        stop_portal(g, &journal).await;
    }
}

struct Rewrite;
impl plugin::Module for Rewrite {
    fn name(&self) -> &str {
        "rewrite"
    }
    fn create(&self) -> Box<dyn plugin::Filter> {
        Box::new(Rewrite)
    }
}
impl plugin::Filter for Rewrite {
    fn on_request(&mut self, _: &mut plugin::RequestContext, v: &mut Value) -> Result<()> {
        v["model"] = json!("other");
        Ok(())
    }
}
#[tokio::test]
async fn explicit_origin_and_original_model_bindings_prevent_cross_provider_rewrites() {
    let a = mock(|_| async { Response::new(json_body(completion())) }).await;
    let b = mock(|_| async { Response::new(json_body(completion())) }).await;
    let mut c = config_for(&a.url);
    routed(&mut c, vec![deployment("a", &a.url, true, "openai")]);
    c.routing
        .deployments
        .push(deployment("b", &b.url, true, "openai"));
    c.routing.models.push(routing::ModelRoute {
        path: PATH.into(),
        model: "other".into(),
        deployments: vec!["b".into()],
        retry: None,
        strategy: "priority".into(),
    });
    let (g, _) = build(c.clone()).await;
    let mut req = call(PATH, "public", Some("caller-key"), None);
    req.headers_mut()
        .insert("x-restai-upstream-origin", b.url.parse().unwrap());
    assert_eq!(g.handle(req).await.status(), 403);
    let mut req = call(PATH, "public", Some("caller-key"), None);
    req.headers_mut()
        .append("x-restai-upstream-origin", a.url.parse().unwrap());
    req.headers_mut()
        .append("x-restai-upstream-origin", a.url.parse().unwrap());
    assert_eq!(g.handle(req).await.status(), 403);
    c.routes[0].filters = vec!["rewrite".into()];
    let mut registry = plugin::Registry::builtins();
    registry.register_module(Arc::new(Rewrite)).unwrap();
    let g = EmbeddedGateway::builder(c)
        .registry(registry)
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap();
    assert_eq!(
        g.handle(call(PATH, "public", Some("caller-key"), None))
            .await
            .status(),
        403
    );
    assert_eq!(a.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(b.accepted.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn supplier_origin_prices_are_distinct_for_identical_protocol_and_model() {
    let a = mock(|_| async { Response::new(json_body(completion())) }).await;
    let b = mock(|_| async { Response::new(json_body(completion())) }).await;
    let mut c = config_for(&a.url);
    routed(&mut c, vec![deployment("a", &a.url, true, "openai")]);
    c.routing
        .deployments
        .push(deployment("b", &b.url, true, "openai"));
    c.routing.models.push(routing::ModelRoute {
        path: PATH.into(),
        model: "other".into(),
        deployments: vec!["b".into()],
        retry: None,
        strategy: "priority".into(),
    });
    let prices=[(&a.url,"1"),(&b.url,"10")].into_iter().map(|(origin,rate)|serde_json::from_value(json!({"protocol":"openai","model":"actual","origin":origin,"pricing":{"currency":"USD","input_per_million":rate,"output_per_million":rate}})).unwrap()).collect();
    Arc::make_mut(c.byok.as_mut().unwrap()).prices = prices;
    let (g, q) = build(c.clone()).await;
    for (model, expected) in [("public", "0.000003"), ("other", "0.00003")] {
        let res = g.handle(call(PATH, model, Some("caller-key"), None)).await;
        assert_eq!(res.status(), 200);
        text(res).await;
        assert_eq!(q.pop().unwrap().estimated_cost.as_deref(), Some(expected));
    }
    let rates = &mut Arc::make_mut(c.byok.as_mut().unwrap()).prices;
    rates.truncate(1);
    rates[0].origin = None;
    assert!(
        EmbeddedGateway::builder(c)
            .registry(plugin::Registry::builtins())
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .is_err(),
        "ambiguous legacy rate must not silently price another provider"
    );
}

#[tokio::test]
async fn counts_respect_portal_payment_mode_without_taking_funding() {
    for byok in [true, false] {
        let grants = Arc::new(AtomicUsize::new(0));
        let settles = Arc::new(AtomicUsize::new(0));
        let models = if byok {
            json!([{"model":"actual","byok":true}])
        } else {
            json!([{"model":"actual","max_input_tokens":8,"max_output_tokens":8,"price_version":"1","pricing":{"currency":"USD","input_per_million":"1","output_per_million":"2"}}])
        };
        let portal = portal_server(models, grants.clone(), settles.clone()).await;
        let server = mock(move |req| async move {
            assert_eq!(req.uri().path(), "/v1/messages/count_tokens");
            assert_eq!(
                req.headers()["x-api-key"],
                if byok { "caller-key" } else { "platform-key" }
            );
            Response::new(json_body(json!({"input_tokens":5})))
        })
        .await;
        let mut c = config_for(&server.url);
        let mut ds = vec![
            deployment("static", &server.url, false, "anthropic"),
            deployment("caller", &server.url, true, "anthropic"),
        ];
        if !byok {
            ds.reverse();
        } // The forbidden payment mode is deliberately first.
        routed(&mut c, ds);
        let journal = journal_path();
        with_portal(&mut c, &portal.url, &journal);
        let (g, _) = build(c).await;
        if byok {
            assert_eq!(
                g.handle(call(
                    &format!("{PATH}/count_tokens"),
                    "public",
                    None,
                    Some("portal-client-credential")
                ))
                .await
                .status(),
                401
            );
        }
        let response = g
            .handle(call(
                &format!("{PATH}/count_tokens"),
                "public",
                Some("caller-key"),
                Some("portal-client-credential"),
            ))
            .await;
        assert_eq!(response.status(), 200);
        text(response).await;
        assert_eq!(grants.load(Ordering::SeqCst), 0);
        assert_eq!(settles.load(Ordering::SeqCst), 0);
        stop_portal(g, &journal).await;
    }
}
#[tokio::test]
async fn direct_byok_rejects_a_portal_prepaid_only_model_without_charging_it() {
    let grants = Arc::new(AtomicUsize::new(0));
    let settles = Arc::new(AtomicUsize::new(0));
    let portal=portal_server(json!([{"model":"actual","max_input_tokens":8,"max_output_tokens":8,"price_version":"1","pricing":{"currency":"USD","input_per_million":"1","output_per_million":"2"}}]),grants.clone(),settles.clone()).await;
    let server = mock(|_| async { Response::new(json_body(completion())) }).await;
    let mut c = config_for(&server.url);
    let journal = journal_path();
    with_portal(&mut c, &portal.url, &journal);
    let (g, _) = build(c).await;
    assert_eq!(
        g.handle(call(
            PATH,
            "actual",
            Some("caller-key"),
            Some("portal-client-credential")
        ))
        .await
        .status(),
        403
    );
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(grants.load(Ordering::SeqCst), 0);
    assert_eq!(settles.load(Ordering::SeqCst), 0);
    stop_portal(g, &journal).await;
}
