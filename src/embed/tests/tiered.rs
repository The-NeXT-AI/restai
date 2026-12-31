#![cfg(feature = "protocol-openai")]
mod support;
use http::Response;
use http_body_util::BodyExt;
use restai_embed::{routing::*, *};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::*;

const EXAMPLE: &str = include_str!("../../core/examples/tiered-routing.toml");
fn config(a: &Server, b: &Server, d: &Server) -> GatewayConfig {
    let file = EXAMPLE
        .replace("http://127.0.0.1:8891", &a.url)
        .replace("http://127.0.0.1:8892", &b.url)
        .replace("http://127.0.0.1:8893", &d.url);
    let mut c = GatewayConfig::from_toml(&file).unwrap();
    c.javascript.clear();
    c.routing.policies[0]
        .options
        .as_object_mut()
        .unwrap()
        .remove("plugin");
    c
}
fn request_chat() -> http::Request<http_body_util::Full<bytes::Bytes>> {
    request_at(
        "/v1/chat/completions",
        json!({"model":"chat","messages":[{"role":"user","content":"hello"}]}),
    )
}
fn ok(name: &str) -> Response<MockBody> {
    Response::new(json_body(
        json!({"model":"chat","id":"r","choices":[{"index":0,"message":{"role":"assistant","content":name},"finish_reason":"stop"}]}),
    ))
}
async fn upstream(name: &'static str) -> Server {
    mock(move |_| async move { ok(name) }).await
}
async fn read(g: &EmbeddedGateway) -> String {
    let r = g.handle(request_chat()).await;
    let status = r.status();
    let body = text(r).await;
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<Value>(&body).unwrap()["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .into()
}
fn builder(c: GatewayConfig, r: plugin::Registry) -> Builder {
    EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(r)
}

#[cfg(feature = "javascript")]
#[tokio::test]
async fn isolated_js_example_honors_subset_and_reload() {
    let (a, b, d) = (
        upstream("a").await,
        upstream("b").await,
        upstream("d").await,
    );
    let mut c = config(&a, &b, &d);
    let template = GatewayConfig::from_toml(EXAMPLE).unwrap();
    c.javascript = template.javascript;
    c.routing.policies = template.routing.policies;
    c.routing.policies[0].options["plugin"]["options"]["basis_points"] = json!(10000);
    let g = builder(c.clone(), plugin::Registry::builtins())
        .base_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/examples"))
        .build()
        .await
        .unwrap();
    assert_eq!(read(&g).await, "b");
    c.routing.policies[0].options["plugin"]["options"]["basis_points"] = json!(0);
    g.control().reload(c.clone()).await.unwrap();
    assert_eq!(read(&g).await, "a");
    c.javascript[0].allow_env.push("SECRET".into());
    assert!(g.control().reload(c).await.is_err());
    assert_eq!(read(&g).await, "a");
    assert_eq!(d.accepted.load(Ordering::Relaxed), 0);
    g.control().shutdown(Duration::from_secs(1)).await;
}

#[derive(Clone, Default)]
struct Audit(Arc<Mutex<Vec<TrafficEvent>>>, Arc<AtomicUsize>);
struct Policy(Audit, String);
impl TrafficPolicyFactory for Audit {
    fn name(&self) -> &str {
        "audit"
    }
    fn capabilities(&self) -> &[Capability] {
        &[
            Capability::Order,
            Capability::Subset,
            Capability::RetryLimit,
            Capability::Observe,
            Capability::Reject,
        ]
    }
    fn prepare(&self, scope: &PolicyScope<'_>, opts: &Value) -> Result<Arc<dyn TrafficPolicy>> {
        assert_eq!(scope.tiers, [0, 0, 1]);
        Ok(Arc::new(Policy(
            self.clone(),
            opts.as_str().unwrap().to_string(),
        )))
    }
}
impl TrafficPolicy for Policy {
    fn plan(&self, input: &PlanInput<'_>, out: &mut PlanBuilder) -> Result<Decision> {
        self.0.1.fetch_add(1, Ordering::Relaxed);
        let index = |id| input.candidates.iter().position(|c| c.id == id).unwrap();
        match self.1.as_str() {
            #[cfg(feature = "protocol-anthropic")]
            "compose" => {
                assert_eq!(input.model, "chat");
                assert_eq!(input.candidates[index("stable")].protocol, "anthropic");
                out.push(index("stable"))?;
            }
            "deny" => return Ok(Decision::Reject(RejectKind::Throttled)),
            "skip" => out.push(index("backup"))?,
            "broken" => out.push(63)?,
            "panic" => panic!("policy failed"),
            "empty" => {}
            "duplicate" => {
                out.push(0)?;
                let _ = out.push(0);
            }
            "cap" | "route" => {
                if self.1 == "cap" {
                    out.max_attempts(1)?
                }
                for id in ["stable", "canary", "backup"] {
                    out.push(index(id))?
                }
            }
            _ => unreachable!(),
        }
        Ok(Decision::Apply)
    }
    fn observe(&self, e: &TrafficEvent) {
        self.0.0.lock().unwrap().push(e.clone())
    }
}
fn install(c: &mut GatewayConfig, mode: &str) -> (plugin::Registry, Audit) {
    let audit = Audit::default();
    let mut r = plugin::Registry::builtins();
    r.register_traffic_policy(Arc::new(audit.clone())).unwrap();
    c.routing.policies[0].options["plugin"] = json!({"name":"audit","api_version":1,"on_error":"reject",
        "capabilities":["order","subset","retry_limit","observe","reject"],"options":mode});
    (r, audit)
}
#[tokio::test]
async fn invalid_plans_and_reloads_fail_closed() {
    let server = upstream("never").await;
    let mut c = config(&server, &server, &server);
    let (registry, _) = install(&mut c, "deny");
    let g = builder(c.clone(), registry).build().await.unwrap();
    assert_eq!(g.handle(request_chat()).await.status(), 429);
    for mode in ["skip", "broken", "duplicate", "empty", "panic"] {
        c.routing.policies[0].options["plugin"]["options"] = json!(mode);
        g.control().reload(c.clone()).await.unwrap();
        assert_eq!(g.handle(request_chat()).await.status(), 503, "{mode}");
    }
    for (pointer, value) in [
        ("/tiers/1/members", json!(["stable"])),
        ("/tiers/0/members", json!(["canary"])),
        ("/tiers/1/balance", json!("unknown")),
        ("/plugin/on_error", json!("builtin")),
        ("/plugin/api_version", json!(2)),
    ] {
        let mut bad = c.clone();
        *bad.routing.policies[0]
            .options
            .pointer_mut(pointer)
            .unwrap() = value;
        assert!(g.control().reload(bad).await.is_err(), "{pointer}");
    }
    assert_eq!(server.accepted.load(Ordering::Relaxed), 0);
    g.control().shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn temporary_rate_limit_switches_domains_once_and_preserves_plan() {
    for mode in ["route", "cap", "wildcard"] {
        let a = mock(|r| async move {
            assert_eq!(r.headers()["authorization"], "Bearer first");
            Response::builder()
                .status(429)
                .header("retry-after", "60")
                .body(json_body(json!({"error":{"code":"rate_limit_exceeded"}})))
                .unwrap()
        })
        .await;
        let b = upstream("same-domain").await;
        let d = mock(|r| async move {
            assert_eq!(r.headers()["authorization"], "Bearer last");
            let body = r.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["messages"][0]["content"],
                "hello"
            );
            ok("independent")
        })
        .await;
        let mut c = config(&a, &b, &d);
        let wildcard = mode == "wildcard";
        if wildcard {
            c.routing.models[0].model = "*".into();
            for d in &mut c.routing.deployments {
                d.model = None;
            }
        }
        let (registry, audit) = install(&mut c, if wildcard { "route" } else { mode });
        c.routing.policies[0].options["on_temporary_429"] = json!("next_deployment");
        c.routing.models[0].retry =
            Some(serde_json::from_value(json!({"enabled":true,"max_retries":2})).unwrap());
        for id in ["first", "last"] {
            c.routing.quotas.push(QuotaConfig {
                id: id.into(),
                max_inflight: 1,
                rate: None,
                tokens_per_minute: None,
            });
        }
        for (i, dep) in c.routing.deployments.iter_mut().enumerate() {
            let id = if i == 2 { "last" } else { "first" };
            dep.quota = Some(id.into());
            dep.api_key_env = Some(id.into());
        }
        let g = builder(c, registry)
            .secrets(Arc::new(MapSecrets(
                [
                    ("first".into(), "first".into()),
                    ("last".into(), "last".into()),
                ]
                .into(),
            )))
            .build()
            .await
            .unwrap();
        if mode != "cap" {
            assert_eq!(read(&g).await, "independent");
        } else {
            assert_eq!(g.handle(request_chat()).await.status(), 429);
            assert_eq!(d.accepted.load(Ordering::Relaxed), 0);
        }
        assert_eq!(b.accepted.load(Ordering::Relaxed), 0);
        assert_eq!(audit.1.load(Ordering::Relaxed), 1);
        until(|| {
            audit
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.stage == TrafficStage::RequestEnd)
        })
        .await;
        let stages = audit
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.stage)
            .collect::<Vec<_>>();
        assert_eq!(stages.len(), if mode == "cap" { 3 } else { 4 });
        assert!(
            audit
                .0
                .lock()
                .unwrap()
                .iter()
                .all(|event| event.model.as_ref() == "chat")
        );
        assert_eq!(stages[0], TrafficStage::Decision);
        g.control().shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn streaming_leases_spill_only_after_shared_capacity_and_return_on_cancel() {
    let server = mock(|_| async move {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
            ))
            .unwrap()
    })
    .await;
    let mut c = config(&server, &server, &server);
    let (registry, audit) = install(&mut c, "route");
    c.routing.quotas.push(QuotaConfig {
        id: "account".into(),
        max_inflight: 1,
        rate: None,
        tokens_per_minute: None,
    });
    for d in c.routing.deployments.iter_mut().take(2) {
        d.quota = Some("account".into())
    }
    c.routing.deployments[2].max_inflight = 1;
    let g = builder(c, registry).build().await.unwrap();
    let stream = || {
        request_at(
            "/v1/chat/completions",
            json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"hello"}]}),
        )
    };
    let mut manual = stream();
    manual
        .headers_mut()
        .insert("x-restai-upstream", "backup".parse().unwrap());
    assert_eq!(g.handle(manual).await.status(), 400);
    let first = g.handle(stream()).await;
    let second = g.handle(stream()).await;
    assert_eq!(first.status(), 200);
    assert_eq!(second.status(), 200);
    assert_eq!(g.handle(stream()).await.status(), 503);
    drop(first);
    let recovered = g.handle(stream()).await;
    assert_eq!(recovered.status(), 200);
    assert!(text(recovered).await.contains("[DONE]"));
    drop(second);
    until(|| {
        audit
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.stage == TrafficStage::RequestEnd)
            .count()
            == 4
    })
    .await;
    let selected = audit
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.stage == TrafficStage::Decision)
        .map(|e| e.deployment.as_deref().unwrap_or("-").to_string())
        .collect::<Vec<_>>();
    assert_eq!(selected, ["stable", "backup", "-", "stable"]);
    assert_eq!(audit.1.load(Ordering::Relaxed), 4);
    g.control().shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn pure_order_policy_can_fall_back_on_execution_failure_only() {
    let server = upstream("healthy").await;
    let mut c = config(&server, &server, &server);
    let (registry, _) = install(&mut c, "panic");
    let policy = &mut c.routing.policies[0].options["plugin"];
    policy["on_error"] = json!("builtin");
    policy["capabilities"] = json!(["order"]);
    let g = builder(c.clone(), registry).build().await.unwrap();
    assert_eq!(read(&g).await, "healthy");
    for mode in ["duplicate", "deny", "broken", "cap"] {
        c.routing.policies[0].options["plugin"]["options"] = json!(mode);
        g.control().reload(c.clone()).await.unwrap();
        assert_eq!(g.handle(request_chat()).await.status(), 503, "{mode}");
    }
    g.control().shutdown(Duration::from_secs(1)).await;
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn wildcard_traffic_filter_conversion_and_deployment_auth_share_the_dispatch() {
    use futures_util::future::BoxFuture;
    struct Redact;
    impl plugin::Module for Redact {
        fn name(&self) -> &str {
            "redact"
        }
        fn create(&self) -> Box<dyn plugin::Filter> {
            Box::new(Redact)
        }
    }
    impl plugin::Filter for Redact {
        fn on_request(&mut self, _: &mut plugin::RequestContext, body: &mut Value) -> Result<()> {
            body["messages"][0]["content"] = json!("redacted");
            Ok(())
        }
        fn on_response(&mut self, _: &mut plugin::RequestContext, body: &mut Value) -> Result<()> {
            body["choices"][0]["message"]["content"] = json!("restored");
            Ok(())
        }
    }
    #[derive(Default)]
    struct Auth(Mutex<Vec<String>>);
    impl plugin::HttpPolicy for Auth {
        fn prepare_deployment<'a>(
            &'a self,
            ctx: &'a plugin::HttpContext<'_>,
            deployment: &'a str,
            url: &'a str,
            _: &'a http::HeaderMap,
            body: &'a buffer::BufferChain,
        ) -> Option<BoxFuture<'a, Result<plugin::PreparedInference>>> {
            assert_eq!(deployment, "stable");
            assert_eq!(ctx.upstream_protocol, "anthropic");
            assert!(url.ends_with("/v1/messages"));
            Some(Box::pin(async move {
                let bytes: Vec<_> = body.segments().flatten().copied().collect();
                let mut value: Value = serde_json::from_slice(&bytes)?;
                assert_eq!(value["model"], "chat");
                assert!(value.to_string().contains("redacted"));
                value["metadata"] = json!({"user_id":"prepared"});
                let mut headers = http::HeaderMap::new();
                headers.insert("x-api-key", "per-request".parse().unwrap());
                Ok(plugin::PreparedInference {
                    headers,
                    body: serde_json::to_vec(&value)?.into(),
                })
            }))
        }
        fn upstream_deployment(&self, id: &str) {
            self.0.lock().unwrap().push(id.into())
        }
    }
    let a = mock(|r| async move {
        assert_eq!(r.headers()["x-api-key"], "per-request");
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["metadata"]["user_id"], "prepared");
        Response::new(json_body(json!({
            "id":"msg_one","type":"message","role":"assistant","model":"chat",
            "content":[{"type":"text","text":"raw"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":5,"output_tokens":1}
        })))
    })
    .await;
    let unused = upstream("unused").await;
    let mut c = config(&a, &unused, &unused);
    c.routing.models[0].model = "*".into();
    for d in &mut c.routing.deployments {
        d.model = None;
    }
    c.routing.deployments[0].protocol = "anthropic".into();
    c.routing.deployments[0].url = format!("{}/v1/messages", a.url);
    c.routes[0].filters.push("redact".into());
    let (mut registry, audit) = install(&mut c, "compose");
    registry.register_module(Arc::new(Redact)).unwrap();
    let auth = Arc::new(Auth::default());
    registry
        .register_http_policy(&c.routes[0].path, auth.clone())
        .unwrap();
    let g = builder(c, registry).build().await.unwrap();
    let r = g
        .handle(request_at(
            "/v1/chat/completions",
            json!({"model":"chat","max_tokens":10,"messages":[{"role":"user","content":"secret"}]}),
        ))
        .await;
    let status = r.status();
    let result = text(r).await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap()["choices"][0]["message"]["content"],
        "restored"
    );
    assert_eq!(*auth.0.lock().unwrap(), ["stable"]);
    assert_eq!(audit.1.load(Ordering::Relaxed), 1);
    assert_eq!(unused.accepted.load(Ordering::Relaxed), 0);
    g.control().shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn trusted_priority_order_rotates_only_authorized_keys_at_the_same_url() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let same = mock(move |r| {
        let key = r.headers()["authorization"].to_str().unwrap().to_owned();
        seen.lock().unwrap().push(key.clone());
        async move {
            if key == "Bearer canary" {
                Response::builder()
                    .status(401)
                    .body(json_body(json!({})))
                    .unwrap()
            } else {
                ok("rotated")
            }
        }
    })
    .await;
    let other = upstream("never").await;
    let mut c = config(&same, &same, &other);
    c.routing.policies.clear();
    c.routing.models[0].strategy = "priority".into();
    let mut secrets = MapSecrets(Default::default());
    for d in &mut c.routing.deployments {
        secrets.0.insert(d.id.clone(), d.id.clone());
        d.api_key_env = Some(d.id.clone());
    }
    let g = builder(c, plugin::Registry::builtins())
        .secrets(Arc::new(secrets))
        .build()
        .await
        .unwrap();
    let request = |ids: &[&str], rotate| {
        let mut req = request_chat();
        req.extensions_mut().insert(CredentialOrder {
            deployments: ids.iter().map(|id| id.to_string()).collect(),
            rotate,
        });
        req
    };
    for ids in [&[][..], &["missing"], &["canary", "canary"]] {
        assert!(!g.handle(request(ids, true)).await.status().is_success());
    }
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(
        g.handle(request(&["canary", "stable"], false))
            .await
            .status(),
        401
    );
    assert_eq!(
        g.handle(request(&["canary", "backup"], true))
            .await
            .status(),
        401
    );
    assert_eq!(other.accepted.load(Ordering::Relaxed), 0);
    let response = g.handle(request(&["canary", "stable"], true)).await;
    assert_eq!(response.status(), 200);
    assert!(text(response).await.contains("rotated"));
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "Bearer canary",
            "Bearer canary",
            "Bearer canary",
            "Bearer stable"
        ]
    );
    g.control().shutdown(Duration::from_secs(1)).await;
}

#[derive(Default)]
struct Events(Mutex<Vec<TrafficStage>>, AtomicUsize);
impl Observer for Events {
    fn reports_enabled(&self) -> bool {
        true
    }
    fn traffic_enabled(&self) -> bool {
        true
    }
    fn on_traffic(&self, event: &TrafficEvent) {
        self.0.lock().unwrap().push(event.stage);
    }
    fn on_report(&self, report: telemetry::RequestReport) {
        if report.deployment.is_some() && report.status == 200 {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }
}
#[tokio::test]
async fn scoped_observer_receives_traffic_and_final_report() {
    struct Factory;
    impl Observer for Factory {
        fn for_request(&self, extensions: &http::Extensions) -> Option<Arc<dyn Observer>> {
            Some(extensions.get::<Arc<Events>>()?.clone())
        }
    }
    let a = upstream("ok").await;
    let c = config(&a, &a, &a);
    let g = builder(c, plugin::Registry::builtins())
        .observer(Arc::new(Factory))
        .build()
        .await
        .unwrap();
    let mut req = request_chat();
    let events = Arc::new(Events::default());
    req.extensions_mut().insert(events.clone());
    assert!(text(g.handle(req).await).await.contains("ok"));
    let _ = read(&g).await;
    assert_eq!(
        *events.0.lock().unwrap(),
        [
            TrafficStage::Decision,
            TrafficStage::AttemptEnd,
            TrafficStage::RequestEnd
        ]
    );
    assert_eq!(events.1.load(Ordering::Relaxed), 1);
    g.control().shutdown(Duration::from_secs(1)).await;
}

#[cfg(feature = "javascript")]
#[tokio::test]
async fn final_json_shares_js_state_and_rejects_before_dispatch() {
    let a = mock(|req| async move {
        let body = req.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["messages"][0]["content"], "masked!");
        ok("echo")
    })
    .await;
    let mut c = config(&a, &a, &a);
    let file = std::env::temp_dir().join(format!("restai-final-filter-{}.js", std::process::id()));
    std::fs::write(
        &file,
        r#"export const hooks={
        on_request(b,s) {s.value=b.messages[0].content;b.messages[0].content='masked';return b;},
        on_upstream_request(b,s) {
            if(s.value==='reject') throw Error('deny');
            if(s.value==='model') b.model='changed';
            if(s.value==='stream') b.stream=true;
            if(s.value==='limit') b.max_tokens=999;
            b.max_tool_calls=1;
            b.messages[0].content+='!';return b;
        },
        on_response(b,s){b.choices[0].message.content=s.value;return b;}
    };"#,
    )
    .unwrap();
    c.routes[0].filters = vec!["final".into()];
    c.javascript = vec![javascript::ScriptConfig {
        name: "final".into(),
        path: file.file_name().unwrap().to_str().unwrap().into(),
        filter: true,
        ..Default::default()
    }];
    let g = builder(c, plugin::Registry::builtins())
        .base_dir(file.parent().unwrap())
        .build()
        .await
        .unwrap();
    std::fs::remove_file(file).unwrap();
    for msg in ["reject", "model", "stream", "limit"] {
        let r = g
            .handle(request_at(
                "/v1/chat/completions",
                json!({"model":"chat","messages":[{"role":"user","content":msg}]}),
            ))
            .await;
        assert!(!r.status().is_success());
    }
    assert_eq!(a.accepted.load(Ordering::Relaxed), 0);
    assert_eq!(read(&g).await, "hello");
    g.control().shutdown(Duration::from_secs(1)).await;
}
#[tokio::test]
async fn credential_rejections_use_the_existing_deployment_circuit() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let same = mock(move |r| {
        let key = r.headers()["authorization"].to_str().unwrap().to_owned();
        seen.lock().unwrap().push(key.clone());
        async move {
            if key == "Bearer canary" {
                Response::builder()
                    .status(401)
                    .body(json_body(json!({})))
                    .unwrap()
            } else {
                ok("rotated")
            }
        }
    })
    .await;
    let other = upstream("never").await;
    let mut c = config(&same, &same, &other);
    c.routing.policies.clear();
    c.routing.models[0].strategy = "priority".into();
    let mut secrets = MapSecrets(Default::default());
    for d in &mut c.routing.deployments {
        secrets.0.insert(d.id.clone(), d.id.clone());
        d.api_key_env = Some(d.id.clone());
    }
    struct Auth;
    impl plugin::HttpPolicy for Auth {
        fn credential_auth_failures(&self) -> bool {
            true
        }
        fn allow_deployment_replay(&self) -> bool {
            true
        }
    }
    let mut registry = plugin::Registry::builtins();
    registry
        .register_http_policy(&c.routes[0].path, Arc::new(Auth))
        .unwrap();
    for d in &mut c.routing.deployments {
        d.failure_threshold = 1;
        d.cooldown_ms = 60_000;
    }
    let g = builder(c, registry)
        .secrets(Arc::new(secrets))
        .build()
        .await
        .unwrap();
    let request = |ids: &[&str], rotate| {
        let mut req = request_chat();
        req.extensions_mut().insert(CredentialOrder {
            deployments: ids.iter().map(|id| id.to_string()).collect(),
            rotate,
        });
        req
    };

    for expected in [vec![401, 200], vec![200]] {
        let attempts = CredentialAttempts::default();
        let mut r = request(&["canary", "stable"], true);
        r.extensions_mut().insert(attempts.clone());
        let reply = g.handle(r).await;
        assert_eq!(reply.status(), 200);
        assert!(text(reply).await.contains("rotated"));
        assert_eq!(
            attempts
                .take()
                .iter()
                .map(|a| a.status.unwrap().as_u16())
                .collect::<Vec<_>>(),
            expected
        );
    }
    assert_eq!(
        *calls.lock().unwrap(),
        ["Bearer canary", "Bearer stable", "Bearer stable"]
    );
}
#[test]
fn normalized_usage_includes_cache_tiers_and_reasoning() {
    let mut b = billing_sdk::BillingRecord::default();
    b.observe("openai",br#"{"usage":{"prompt_tokens":10,"completion_tokens":5,"completion_tokens_details":{"reasoning_tokens":3}}}"#).unwrap();
    assert_eq!(b.reasoning_tokens(), Some(3));
    assert_eq!(b.total_tokens(), Some(15));
    #[cfg(feature = "protocol-anthropic")]
    {
        let mut b = billing_sdk::BillingRecord::default();
        b.observe("anthropic",br#"{"usage":{"input_tokens":1,"cache_creation_input_tokens":6,"cache_creation":{"ephemeral_5m_input_tokens":2,"ephemeral_1h_input_tokens":4}}}"#).unwrap();
        assert_eq!(b.cache_write_tokens(300), Some(2));
        assert_eq!(b.cache_write_tokens(3600), Some(4));
    }
}
