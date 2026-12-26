#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
mod support;
use restai_embed::{
    kernel as sdk,
    telemetry::{ReportQueue, RequestReport},
    *,
};
#[path = "../../kernel/tests/support/protocol_fixtures.rs"]
mod fixtures;
use bytes::Bytes;
use fixtures::*;
use http::{Request, Response};
use http_body::Frame;
use http_body_util::{BodyExt, Full};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::*;

fn price(protocol: &str, model: &str) -> ByokPrice {
    ByokPrice {
        protocol: protocol.into(),
        origin: None,
        model: model.into(),
        pricing: billing_sdk::Pricing {
            currency: "USD".into(),
            input_per_million: Some("1".into()),
            output_per_million: Some("2".into()),
            cached_input_per_million: None,
            cache_creation_per_million: None,
            cache_writes: None,
            context_tiers: None,
            media_tiers: None,
            max_units: None,
            minimum_units: None,
        },
    }
}
fn cfg(url: &str, client: &str, upstream: &str, streaming: bool) -> GatewayConfig {
    let path = fixture(client)["path"].as_str().unwrap().to_owned();
    let path = if streaming {
        path
    } else {
        path.replace(":streamGenerateContent", ":generateContent")
    };
    let endpoint = match upstream {
        "openai" => "/v1/chat/completions",
        "openai-responses" => "/v1/responses",
        "anthropic" => "/v1/messages",
        "gemini" => "/v1beta/models/fixture-model:generateContent",
        _ => "/v1beta/interactions",
    };
    GatewayConfig {
        byok: Some(Arc::new(ByokConfig {
            prices: vec![price(upstream, "fixture-model")],
            ..Default::default()
        })),
        observability: telemetry::ObservabilityConfig {
            enabled: true,
            usage: true,
            ..Default::default()
        },
        routes: vec![Route {
            path,
            client_protocol: client.into(),
            upstream_protocol: upstream.into(),
            upstream_url: format!("{url}{endpoint}"),
            upstream_model: (upstream != "gemini").then(|| "fixture-model".into()),
            api_key_env: None,
            byok: true,
            stream: None,
            filters: vec![],
            portal_models: false,
        }],
        ..Default::default()
    }
}
fn call(c: &GatewayConfig, streaming: bool, key: Option<&str>) -> Request<Full<Bytes>> {
    let mut body = fixture(&c.routes[0].client_protocol)["request"].clone();
    body["stream"] = json!(streaming);
    let mut r = request_at(&c.routes[0].path, body);
    if let Some(key) = key {
        r.headers_mut()
            .insert("authorization", format!("Bearer {key}").parse().unwrap());
    }
    r
}
async fn build(c: GatewayConfig) -> (EmbeddedGateway, Arc<ReportQueue>) {
    let reports = Arc::new(ReportQueue::new(128).unwrap());
    let g = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .observer(reports.clone())
        .build()
        .await
        .unwrap();
    (g, reports)
}
fn report(reports: &ReportQueue) -> RequestReport {
    let r = reports.pop().expect("one final request report");
    assert!(r.byok);
    let serialized = serde_json::to_string(&r).unwrap();
    assert!(!serialized.contains("provider-secret"));
    assert!(!serialized.contains("private-cookie"));
    assert!(
        reports.is_empty(),
        "one report per request, never per event"
    );
    r
}
async fn matrix(streaming: bool) {
    for upstream in NAMES {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let server = mock(move |req| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::Relaxed);
                let header = match upstream { "anthropic" => "x-api-key", "gemini" | "gemini-interactions" => "x-goog-api-key", _ => "authorization" };
                let expected = if header == "authorization" { "Bearer provider-secret" } else { "provider-secret" };
                assert_eq!(req.headers()[header], expected);
                for other in ["authorization", "x-api-key", "x-goog-api-key", "x-restai-upstream-key", "cookie", "x-client-private"] {
                    if other != header { assert!(!req.headers().contains_key(other), "{other} leaked to {upstream}"); }
                }
                let input: Value = serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
                if upstream == "openai" && streaming { assert_eq!(input["stream_options"]["include_usage"], true); }
                if streaming {
                    let bytes = wire(&events(&fixture(upstream), false));
                    Response::builder().header("content-type", "text/event-stream").body(stream(async_stream::try_stream! {
                        for chunk in bytes.chunks(3) { yield Frame::data(Bytes::copy_from_slice(chunk)); }
                    })).unwrap()
                } else { Response::new(json_body(fixture(upstream)["response"].clone())) }
            }
        }).await;
        for client in NAMES {
            let c = cfg(&server.url, client, upstream, streaming);
            let mut req = call(&c, streaming, Some("provider-secret"));
            req.headers_mut()
                .insert("cookie", "private-cookie".parse().unwrap());
            req.headers_mut()
                .insert("x-client-private", "private".parse().unwrap());
            let (g, reports) = build(c).await;
            let response = g.handle(req).await;
            assert_eq!(response.status(), 200, "{client}->{upstream}");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            if streaming {
                let decoded = decode(client, parse_chunks([bytes.as_ref()]).unwrap()).unwrap();
                assert_projected_snapshot(
                    &snapshot(decoded),
                    false,
                    client == "openai-responses" && client != upstream,
                );
            } else {
                let completion = protocol::builtin_adapter(client)
                    .unwrap()
                    .decode_response(serde_json::from_slice(&bytes).unwrap())
                    .unwrap();
                assert_eq!(completion.usage.input, 11);
                assert_eq!(completion.usage.output, 7);
            }
            let r = report(&reports);
            assert!(r.usage_complete, "{client}->{upstream}: {r:?}");
            assert_eq!((r.input_tokens, r.output_tokens), (Some(11), Some(7)));
            assert_eq!(
                r.estimated_cost.as_deref(),
                Some("0.000025"),
                "{client}->{upstream}: {r:?}"
            );
            assert_eq!(r.cost_currency.as_deref(), Some("USD"));
        }
        assert_eq!(hits.load(Ordering::Relaxed), NAMES.len());
    }
}
#[tokio::test]
async fn byok_json_all_25_protocol_pairs_record_cost() {
    matrix(false).await;
}
#[tokio::test]
async fn byok_sse_all_25_protocol_pairs_record_cost() {
    matrix(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_request_keys_are_isolated_and_never_cached() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let server = mock(move |req| {
        let seen = captured.clone();
        async move {
            seen.lock()
                .unwrap()
                .push(req.headers()["authorization"].to_str().unwrap().to_owned());
            tokio::task::yield_now().await;
            Response::new(json_body(fixture("openai")["response"].clone()))
        }
    })
    .await;
    let c = cfg(&server.url, "openai", "openai", false);
    let (g, reports) = build(c.clone()).await;
    let mut tasks = Vec::new();
    for id in 0..24 {
        let g = g.clone();
        let req = call(&c, false, Some(&format!("provider-secret-{id}")));
        tasks.push(tokio::spawn(async move {
            assert_eq!(g.handle(req).await.status(), 200);
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let mut observed = seen.lock().unwrap().clone();
    observed.sort();
    let mut expected: Vec<_> = (0..24)
        .map(|id| format!("Bearer provider-secret-{id}"))
        .collect();
    expected.sort();
    assert_eq!(observed, expected);
    assert_eq!(reports.len(), 24);
    assert_eq!(
        g.handle(call(&c, false, None)).await.status(),
        401,
        "prior key must not become a fallback"
    );
}

#[tokio::test]
async fn missing_duplicate_and_malformed_keys_are_rejected_before_body_or_network() {
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let server = mock(move |_| {
        count.fetch_add(1, Ordering::Relaxed);
        async { Response::new(json_body(fixture("openai")["response"].clone())) }
    })
    .await;
    let c = cfg(&server.url, "openai", "openai", false);
    let (g, reports) = build(c.clone()).await;
    for value in [
        "Bearer ",
        "Basic provider-secret",
        "Bearer a,b",
        "Bearer a b",
        &format!("Bearer {}", "x".repeat(4097)),
    ] {
        let mut req = call(&c, false, None);
        req.headers_mut()
            .insert("authorization", value.parse().unwrap());
        let response = g.handle(req).await;
        assert_eq!(response.status(), 401);
        assert!(!text(response).await.contains("provider-secret"));
    }
    let mut req = call(&c, false, Some("provider-secret"));
    req.headers_mut()
        .append("authorization", "Bearer second-secret".parse().unwrap());
    assert_eq!(g.handle(req).await.status(), 401);
    struct NoPoll;
    impl http_body::Body for NoPoll {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<std::result::Result<Frame<Bytes>, Self::Error>>> {
            panic!("unauthenticated body polled")
        }
    }
    assert_eq!(
        g.handle(
            Request::post(&c.routes[0].path)
                .header("content-type", "application/json")
                .body(NoPoll)
                .unwrap()
        )
        .await
        .status(),
        401
    );
    assert_eq!(hits.load(Ordering::Relaxed), 0);
    while let Some(r) = reports.pop() {
        assert!(r.estimated_cost.is_none());
        assert!(!r.usage_complete);
    }
}

#[tokio::test]
async fn separate_gateway_auth_and_raw_byok_headers_do_not_cross_boundaries() {
    for header in ["x-restai-upstream-key", "x-api-key", "x-goog-api-key"] {
        let server = mock(|r| async move {
            assert_eq!(r.headers()["authorization"], "Bearer provider-secret");
            assert!(!r.headers().contains_key("x-restai-upstream-key"));
            assert!(!r.headers().contains_key("x-api-key"));
            assert!(!r.headers().contains_key("x-goog-api-key"));
            Response::new(json_body(fixture("openai")["response"].clone()))
        })
        .await;
        let mut c = cfg(&server.url, "openai", "openai", false);
        Arc::make_mut(c.byok.as_mut().unwrap()).header = header.into();
        let reports = Arc::new(ReportQueue::new(8).unwrap());
        let g = EmbeddedGateway::builder(c.clone())
            .registry(plugin::Registry::builtins())
            .observer(reports.clone())
            .auth(AuthPolicy::ApiKey {
                secret: "gateway-ref".into(),
            })
            .secrets(Arc::new(MapSecrets(HashMap::from([(
                "gateway-ref".into(),
                "gateway-only".into(),
            )]))))
            .build()
            .await
            .unwrap();
        let mut req = call(&c, false, Some("gateway-only"));
        req.headers_mut().insert(
            http::header::HeaderName::from_bytes(header.as_bytes()).unwrap(),
            "provider-secret".parse().unwrap(),
        );
        assert_eq!(g.handle(req).await.status(), 200);
        assert_eq!(report(&reports).estimated_cost.as_deref(), Some("0.000025"));
        assert_eq!(
            g.handle(call(&c, false, Some("gateway-only")))
                .await
                .status(),
            401
        );
    }
}

#[tokio::test]
async fn openai_stream_usage_is_delivered_by_default_when_client_did_not_request_it() {
    let server = mock(|r| async move {
        let input: Value =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input["stream_options"]["include_usage"], true);
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full(wire(&events(&fixture("openai"), false))))
            .unwrap()
    })
    .await;
    let c = cfg(&server.url, "openai", "openai", true);
    let (g, reports) = build(c.clone()).await;
    let mut input = fixture("openai")["request"].clone();
    input["stream_options"]["include_usage"] = json!(false);
    let mut req = request_at(&c.routes[0].path, input);
    req.headers_mut()
        .insert("authorization", "Bearer provider-secret".parse().unwrap());
    let output = text(g.handle(req).await).await;
    assert!(output.contains("[DONE]"));
    let mut usage = None;
    for event in parse_chunks([output.as_bytes()]).unwrap() {
        if event.data != "[DONE]" {
            let json: Value = serde_json::from_slice(&event.data).unwrap();
            if let Some(u) = json.get("usage").filter(|u| !u.is_null()) {
                assert!(json["choices"].as_array().is_some_and(Vec::is_empty));
                usage = Some(u.clone());
            }
        }
    }
    let usage = usage.expect("usage chunk delivered without client opt-in");
    assert_eq!(usage["prompt_tokens"], 11);
    assert_eq!(usage["completion_tokens"], 7);
    assert_eq!(usage["total_tokens"], 18);
    assert_eq!(report(&reports).estimated_cost.as_deref(), Some("0.000025"));
}

#[tokio::test]
async fn cross_protocol_stream_delivers_usage_by_default_when_client_did_not_request_it() {
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full(wire(&events(&fixture("anthropic"), false))))
            .unwrap()
    })
    .await;
    let c = cfg(&server.url, "openai", "anthropic", true);
    let (g, reports) = build(c.clone()).await;
    let mut input = fixture("openai")["request"].clone();
    input.as_object_mut().unwrap().remove("stream_options");
    let mut req = request_at(&c.routes[0].path, input);
    req.headers_mut()
        .insert("authorization", "Bearer provider-secret".parse().unwrap());
    let output = text(g.handle(req).await).await;
    assert!(output.contains("[DONE]"));
    let mut usage = None;
    // Converted streams may interleave SSE comments (heartbeats) with empty data.
    for event in parse_chunks([output.as_bytes()]).unwrap() {
        if event.data != "[DONE]" && !event.data.is_empty() {
            let json: Value = serde_json::from_slice(&event.data).unwrap();
            if let Some(u) = json.get("usage").filter(|u| !u.is_null()) {
                usage = Some(u.clone());
            }
        }
    }
    let usage = usage.expect("converted stream carries usage without client opt-in");
    assert_eq!(usage["prompt_tokens"], 11);
    assert_eq!(usage["completion_tokens"], 7);
    assert_eq!(report(&reports).estimated_cost.as_deref(), Some("0.000025"));
}

#[tokio::test]
async fn truncated_stream_has_no_complete_cost_record() {
    let server = mock(|_| async {
        let mut es = events(&fixture("openai"), false);
        es.pop(); // Usage without terminal [DONE].
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full(wire(&es)))
            .unwrap()
    })
    .await;
    let c = cfg(&server.url, "openai", "openai", true);
    let req = call(&c, true, Some("provider-secret"));
    let (g, reports) = build(c).await;
    let _ = g.handle(req).await.into_body().collect().await;
    let r = report(&reports);
    assert!(!r.usage_complete);
    assert!(r.estimated_cost.is_none());
}

#[tokio::test]
async fn missing_usage_or_price_is_unknown_not_zero_and_upstream_errors_are_sanitized() {
    for scenario in ["no-usage", "no-price", "invalid-usage", "rejected"] {
        let server = mock(move |_| async move {
            let mut body = fixture("openai")["response"].clone();
            if scenario == "no-usage" {
                body.as_object_mut().unwrap().remove("usage");
            }
            if scenario == "invalid-usage" {
                body["usage"]["completion_tokens"] = json!("invalid");
            }
            if scenario == "rejected" {
                return Response::builder()
                    .status(401)
                    .body(full("provider-secret rejected"))
                    .unwrap();
            }
            Response::new(json_body(body))
        })
        .await;
        let mut c = cfg(&server.url, "openai", "openai", false);
        if scenario == "no-price" {
            Arc::make_mut(c.byok.as_mut().unwrap()).prices.clear();
        }
        let req = call(&c, false, Some("provider-secret"));
        let (g, reports) = build(c).await;
        let response = g.handle(req).await;
        assert_eq!(
            response.status(),
            if scenario == "rejected" { 401 } else { 200 }
        );
        assert!(!text(response).await.contains("provider-secret"));
        let r = report(&reports);
        assert!(r.estimated_cost.is_none(), "{scenario}: {r:?}");
        assert_eq!(r.usage_complete, scenario == "no-price");
    }
}

#[tokio::test]
async fn cached_tokens_use_configured_rates_and_reload_reprices_only_new_requests() {
    let server = mock(|_| async {
        let mut body = fixture("openai")["response"].clone();
        body["usage"] = json!({"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":4}});
        Response::new(json_body(body))
    }).await;
    let mut c = cfg(&server.url, "openai", "openai", false);
    Arc::make_mut(c.byok.as_mut().unwrap()).prices[0]
        .pricing
        .cached_input_per_million = Some("0.5".into());
    let (g, reports) = build(c.clone()).await;
    assert_eq!(
        g.handle(call(&c, false, Some("provider-secret")))
            .await
            .status(),
        200
    );
    let r = report(&reports);
    assert_eq!(r.cached_input_tokens, Some(4));
    assert_eq!(r.estimated_cost.as_deref(), Some("0.000012"));
    Arc::make_mut(c.byok.as_mut().unwrap()).prices[0]
        .pricing
        .output_per_million = Some("4".into());
    g.control().reload(c.clone()).await.unwrap();
    assert_eq!(
        g.handle(call(&c, false, Some("new-provider-secret")))
            .await
            .status(),
        200
    );
    assert_eq!(report(&reports).estimated_cost.as_deref(), Some("0.000016"));
}

#[tokio::test]
async fn model_routing_prices_the_selected_upstream_not_the_client_alias() {
    let server = mock(|req| async move {
        assert_eq!(req.headers()["authorization"], "Bearer provider-secret");
        let v: Value =
            serde_json::from_slice(&req.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["model"], "actual-model");
        Response::new(json_body(fixture("openai")["response"].clone()))
    })
    .await;
    let mut c = cfg(&server.url, "openai", "openai", false);
    Arc::make_mut(c.byok.as_mut().unwrap()).prices[0].model = "actual-model".into();
    // The path is model-routed, so the caller-key channel is the deployment.
    c.routes[0].byok = false;
    c.routing.deployments = vec![routing::DeploymentConfig {
        id: "d".into(),
        protocol: "openai".into(),
        url: c.routes[0].upstream_url.clone(),
        model: Some("actual-model".into()),
        metering_model: Some("unrelated-billing-alias".into()),
        api_key_env: None,
        byok: true,
        weight: 1,
        max_inflight: 8,
        failure_threshold: 3,
        cooldown_ms: 1000,
        rate: None,
        tokens: None,
        quota: None,
    }];
    c.routing.models = vec![routing::ModelRoute {
        path: c.routes[0].path.clone(),
        model: "fixture-model".into(),
        deployments: vec!["d".into()],
        retry: None,
        strategy: "priority".into(),
    }];
    let req = call(&c, false, Some("provider-secret"));
    let (g, reports) = build(c).await;
    assert_eq!(g.handle(req).await.status(), 200);
    let r = report(&reports);
    assert_eq!(r.deployment.as_deref(), Some("d"));
    assert_eq!(r.upstream_model.as_deref(), Some("actual-model"));
    assert_eq!(r.estimated_cost.as_deref(), Some("0.000025"));
}

#[tokio::test]
async fn reload_keeps_inflight_price_snapshots_and_non_byok_routes_keep_static_auth() {
    let server = mock(|req| async move {
        let authorization = req.headers()["authorization"].to_str().unwrap();
        assert!(
            [
                "Bearer provider-secret",
                "Bearer new-provider-secret",
                "Bearer static-only"
            ]
            .contains(&authorization)
        );
        assert!(!req.headers().contains_key("x-restai-upstream-key"));
        Response::new(json_body(fixture("openai")["response"].clone()))
    })
    .await;
    let mut c = cfg(&server.url, "openai", "openai", false);
    let mut static_route = c.routes[0].clone();
    static_route.path = "/static".into();
    static_route.api_key_env = Some("static-ref".into());
    static_route.byok = false;
    c.routes.push(static_route);
    let reports = Arc::new(ReportQueue::new(16).unwrap());
    let g = EmbeddedGateway::builder(c.clone())
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .observer(reports.clone())
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "static-ref".into(),
            "static-only".into(),
        )]))))
        .build()
        .await
        .unwrap();
    let old = g.handle(call(&c, false, Some("provider-secret"))).await;
    assert_eq!(old.status(), 200);
    assert!(reports.is_empty(), "old report belongs to held response");
    let next = Arc::make_mut(c.byok.as_mut().unwrap());
    next.header = "x-restai-upstream-key".into();
    next.prices[0].pricing.output_per_million = Some("4".into());
    g.control().reload(c.clone()).await.unwrap();
    assert_eq!(
        g.handle(call(&c, false, Some("provider-secret")))
            .await
            .status(),
        401
    );
    assert!(reports.pop().unwrap().estimated_cost.is_none());
    let mut new = call(&c, false, None);
    new.headers_mut().insert(
        "x-restai-upstream-key",
        "new-provider-secret".parse().unwrap(),
    );
    assert_eq!(g.handle(new).await.status(), 200);
    assert_eq!(report(&reports).estimated_cost.as_deref(), Some("0.000039"));
    drop(old);
    assert_eq!(report(&reports).estimated_cost.as_deref(), Some("0.000025"));
    let mut static_req = call(&c, false, Some("provider-secret"));
    *static_req.uri_mut() = "/static".parse().unwrap();
    assert_eq!(g.handle(static_req).await.status(), 200);
    let r = reports.pop().unwrap();
    assert!(!r.byok);
    assert!(r.estimated_cost.is_none());
    // Failed configuration publication must leave the previous BYOK policy intact.
    Arc::make_mut(c.byok.as_mut().unwrap()).header = "cookie".into();
    assert!(g.control().reload(c.clone()).await.is_err());
    let mut req = call(&c, false, None);
    req.headers_mut().insert(
        "x-restai-upstream-key",
        "new-provider-secret".parse().unwrap(),
    );
    assert_eq!(g.handle(req).await.status(), 200);
}

#[tokio::test]
async fn mixed_channel_path_bills_caller_key_only_on_the_byok_deployment() {
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let server = mock(move |req| {
        let count = count.clone();
        async move {
            let authorization = req.headers()["authorization"].to_str().unwrap();
            // Exactly one deployment owns each request: the caller key never
            // reaches the static pool, and the static key never covers a
            // caller-keyed request.
            assert!(["Bearer provider-secret", "Bearer static-pool-key"].contains(&authorization));
            count.fetch_add(1, Ordering::Relaxed);
            Response::new(json_body(fixture("openai")["response"].clone()))
        }
    })
    .await;
    let mut c = cfg(&server.url, "openai", "openai", false);
    Arc::make_mut(c.byok.as_mut().unwrap()).header = "x-restai-upstream-key".into();
    c.routes[0].byok = false;
    c.routing.deployments = vec![
        routing::DeploymentConfig {
            id: "caller-keyed".into(),
            protocol: "openai".into(),
            url: c.routes[0].upstream_url.clone(),
            model: Some("fixture-model".into()),
            metering_model: None,
            api_key_env: None,
            byok: true,
            weight: 1,
            max_inflight: 8,
            failure_threshold: 3,
            cooldown_ms: 1000,
            rate: None,
            tokens: None,
            quota: None,
        },
        routing::DeploymentConfig {
            id: "static-pool".into(),
            protocol: "openai".into(),
            url: c.routes[0].upstream_url.clone(),
            model: Some("fixture-model".into()),
            metering_model: None,
            api_key_env: Some("pool-ref".into()),
            byok: false,
            weight: 1,
            max_inflight: 8,
            failure_threshold: 3,
            cooldown_ms: 1000,
            rate: None,
            tokens: None,
            quota: None,
        },
    ];
    c.routing.models = vec![routing::ModelRoute {
        path: c.routes[0].path.clone(),
        model: "fixture-model".into(),
        deployments: vec!["caller-keyed".into(), "static-pool".into()],
        retry: None,
        strategy: "fixed".into(),
    }];
    // fixed strategies come from routing.policies; pin the caller channel first.
    c.routing.policies = vec![routing::RoutingPolicyConfig {
        name: "pin-caller".into(),
        selector: "fixed".into(),
        options: serde_json::json!({"deployment": "caller-keyed"}),
        binding: None,
        migrate_on: vec![],
    }];
    c.routing.models[0].strategy = "pin-caller".into();
    let reports = Arc::new(ReportQueue::new(16).unwrap());
    let g = EmbeddedGateway::builder(c.clone())
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .observer(reports.clone())
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "pool-ref".into(),
            "static-pool-key".into(),
        )]))))
        .build()
        .await
        .unwrap();

    // A missing key on a fixed caller-keyed channel is a caller failure.
    assert_eq!(g.handle(call(&c, false, None)).await.status(), 401);
    let refused = reports.pop().expect("refused request report");
    assert!(!refused.byok);

    // With the key, the pinned caller-keyed channel bills it and reports BYOK.
    let mut keyed = call(&c, false, None);
    keyed
        .headers_mut()
        .insert("x-restai-upstream-key", "provider-secret".parse().unwrap());
    assert_eq!(g.handle(keyed).await.status(), 200);
    assert_eq!(report(&reports).deployment.as_deref(), Some("caller-keyed"));

    // Re-pin to the static channel: same path, no key offered, gateway key used.
    c.routing.policies[0]
        .options
        .as_object_mut()
        .unwrap()
        .insert("deployment".into(), serde_json::json!("static-pool"));
    g.control().reload(c.clone()).await.unwrap();
    assert_eq!(g.handle(call(&c, false, None)).await.status(), 200);
    let static_report = reports.pop().expect("static channel report");
    assert!(!static_report.byok);
    assert_eq!(static_report.deployment.as_deref(), Some("static-pool"));
    assert_eq!(hits.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn wildcard_rule_routes_unlisted_models_to_the_byok_channel() {
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let captured = seen.clone();
    let server = mock(move |req| {
        let captured = captured.clone();
        async move {
            let auth = req.headers()["authorization"].to_str().unwrap().to_owned();
            let body = req.into_body().collect().await.unwrap().to_bytes();
            let model = serde_json::from_slice::<Value>(&body).unwrap()["model"]
                .as_str()
                .unwrap()
                .to_owned();
            captured.lock().unwrap().push((auth, model));
            Response::new(json_body(fixture("openai")["response"].clone()))
        }
    })
    .await;
    let mut c = cfg(&server.url, "openai", "openai", false);
    Arc::make_mut(c.byok.as_mut().unwrap()).header = "x-restai-upstream-key".into();
    c.routes[0].byok = false;
    let channel = |id: &str, byok: bool| routing::DeploymentConfig {
        id: id.into(),
        protocol: "openai".into(),
        url: c.routes[0].upstream_url.clone(),
        model: None,
        metering_model: None,
        api_key_env: (!byok).then(|| "pool-ref".into()),
        byok,
        weight: 1,
        max_inflight: 8,
        failure_threshold: 3,
        cooldown_ms: 1000,
        rate: None,
        tokens: None,
        quota: None,
    };
    c.routing.deployments = vec![
        channel("wildcard-caller", true),
        channel("static-pool", false),
    ];
    c.routing.models = vec![
        // The fixed pool keeps serving its listed model with or without a key.
        routing::ModelRoute {
            path: c.routes[0].path.clone(),
            model: "fixture-model".into(),
            deployments: vec!["static-pool".into()],
            retry: None,
            strategy: "weighted".into(),
        },
        // Every unlisted model belongs to the caller-keyed channel.
        routing::ModelRoute {
            path: c.routes[0].path.clone(),
            model: "*".into(),
            deployments: vec!["wildcard-caller".into()],
            retry: None,
            strategy: "weighted".into(),
        },
    ];
    let reports = Arc::new(ReportQueue::new(16).unwrap());
    let g = EmbeddedGateway::builder(c)
        .auth(AuthPolicy::HostManaged)
        .registry(plugin::Registry::builtins())
        .observer(reports.clone())
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "pool-ref".into(),
            "static-pool-key".into(),
        )]))))
        .build()
        .await
        .unwrap();

    // Unlisted model without a key: the only candidate is caller-keyed.
    let mut unlisted = call_keyless("unlisted-vendor/model-x");
    assert_eq!(g.handle(unlisted.clone()).await.status(), 401);
    let refused = reports.pop().expect("refused report");
    assert!(!refused.byok);
    assert!(seen.lock().unwrap().is_empty());

    // Unlisted model with the key: wildcard channel, caller model preserved.
    unlisted
        .headers_mut()
        .insert("x-restai-upstream-key", "provider-secret".parse().unwrap());
    assert_eq!(g.handle(unlisted).await.status(), 200);
    let keyed = reports.pop().expect("keyed report");
    assert!(keyed.byok);
    assert_eq!(keyed.deployment.as_deref(), Some("wildcard-caller"));
    assert_eq!(
        keyed.client_model.as_deref(),
        Some("unlisted-vendor/model-x")
    );
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        &(
            "Bearer provider-secret".into(),
            "unlisted-vendor/model-x".into()
        )
    );

    // Listed model ignores the wildcard rule: static pool, static credential,
    // and an offered caller key is never consumed by the static channel.
    let mut listed = call_keyless("fixture-model");
    listed
        .headers_mut()
        .insert("x-restai-upstream-key", "provider-secret".parse().unwrap());
    assert_eq!(g.handle(listed).await.status(), 200);
    let listed_report = reports.pop().expect("listed report");
    assert!(!listed_report.byok);
    assert_eq!(listed_report.deployment.as_deref(), Some("static-pool"));
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        &("Bearer static-pool-key".into(), "fixture-model".into())
    );
}

fn call_keyless(model: &str) -> Request<Full<Bytes>> {
    let mut body = fixture("openai")["request"].clone();
    body["model"] = json!(model);
    body["stream"] = json!(false);
    request_at("/v1/chat/completions", body)
}

#[tokio::test]
async fn byok_native_access_auth_preserves_tenant_and_model_permissions_without_debit() {
    let server = mock(|req| async move {
        assert_eq!(req.headers()["authorization"], "Bearer provider-secret");
        Response::new(json_body(fixture("openai")["response"].clone()))
    })
    .await;
    let mut c = cfg(&server.url, "openai", "openai", false);
    Arc::make_mut(c.byok.as_mut().unwrap()).header = "x-restai-upstream-key".into();
    c.access = Some(Arc::new(access::AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![access::TenantConfig {
            id: 3,
            account_id: None,
            rate: None,
            max_reading: 8,
            max_inflight: 8,
            tokens_per_minute: None,
        }],
        keys: vec![access::KeyConfig {
            id: 7,
            tenant_id: 3,
            secret_ref: "gateway-ref".into(),
            rate: None,
            routes: vec![c.routes[0].path.clone()],
            models: vec!["fixture-model".into()],
        }],
        token_models: vec![],
        accounting: None,
    }));
    let reports = Arc::new(ReportQueue::new(16).unwrap());
    let g = EmbeddedGateway::builder(c.clone())
        .registry(plugin::Registry::builtins())
        .observer(reports.clone())
        .secrets(Arc::new(MapSecrets(HashMap::from([
            (
                "pepper".into(),
                "pepper-for-byok-isolation-test-32-bytes".into(),
            ),
            ("gateway-ref".into(), "a".repeat(64)),
        ]))))
        .build()
        .await
        .unwrap();
    let mut req = call(&c, false, Some(&format!("7.{}", "a".repeat(64))));
    req.headers_mut()
        .insert("x-restai-upstream-key", "provider-secret".parse().unwrap());
    assert_eq!(g.handle(req).await.status(), 200);
    let r = report(&reports);
    assert_eq!(r.tenant_id, Some(3));
    assert_eq!(r.credential_id, Some(7));
    assert_eq!(r.estimated_cost.as_deref(), Some("0.000025"));
    assert!(g.control().metrics().contains("restai_ready 1"));
}
