use super::*;
use restai_embed::{
    billing_sdk::Pricing,
    telemetry::{ReportQueue, RequestReport},
};
use std::{
    pin::Pin,
    task::{Context, Poll},
};

fn byok_config(url: &str) -> GatewayConfig {
    let mut c = cfg(url);
    c.routes[0].api_key_env = None;
    c.routes[0].byok = true;
    c.observability.enabled = true;
    c.observability.usage = true;
    c.byok = Some(Arc::new(ByokConfig {
        header: "x-restai-upstream-key".into(),
        prices: vec![ByokPrice {
            protocol: "typesafe-systemone".into(),
            origin: None,
            model: "jev-latest".into(),
            pricing: Pricing {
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
        }],
    }));
    c
}
async fn build_byok(c: GatewayConfig) -> (EmbeddedGateway, Arc<ReportQueue>) {
    let q = Arc::new(ReportQueue::new(128).unwrap());
    let g = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::ApiKey {
            secret: "gateway".into(),
        })
        // There is deliberately no TypeSafe/static provider secret available.
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "gateway".into(),
            "gateway-secret".into(),
        )]))))
        .observer(q.clone())
        .build()
        .await
        .unwrap();
    (g, q)
}
fn call(key: &str) -> Request<Full<Bytes>> {
    let mut r = request(input());
    r.headers_mut()
        .insert("x-restai-upstream-key", key.parse().unwrap());
    r
}
fn report(q: &ReportQueue) -> RequestReport {
    q.pop().expect("one request report")
}
fn assert_no_key(report: &RequestReport, keys: &[&str]) {
    let json = serde_json::to_string(report).unwrap();
    for key in keys {
        assert!(!json.contains(key), "credential leaked to report");
    }
}

#[tokio::test]
async fn concurrent_keys_are_request_local_and_native_bytes_and_cost_are_preserved() {
    const RAW: &[u8] = br#"{ "model":"resolved-version", "answers":{"q":{"type":"noul","noul":0.98}},"usage":{"input_tokens":120,"output_tokens":12},"extension":[1,2] }"#;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let server = mock(move |r| {
        let count = seen.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            let auth = r.headers()["authorization"].to_str().unwrap().to_owned();
            assert!(auth == "Bearer client-key-a" || auth == "Bearer client-key-b");
            for name in [
                "x-restai-upstream-key",
                "cookie",
                "x-api-key",
                "x-goog-api-key",
                "x-private",
            ] {
                assert!(!r.headers().contains_key(name));
            }
            assert_eq!(r.headers()["typesafe-danger-zone-long-context"], "true");
            let actual: Value =
                serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
            assert_eq!(actual["model"], "jev-latest");
            assert_eq!(
                actual["state"]["key_tag"],
                if auth.ends_with("-a") { "a" } else { "b" }
            );
            tokio::task::yield_now().await;
            Response::builder()
                .status(201)
                .header("content-type", "application/json; charset=utf-8")
                .body(full(RAW))
                .unwrap()
        }
    })
    .await;
    for threshold in [1, usize::MAX] {
        let mut c = byok_config(&server.url);
        c.json_offload_threshold_bytes = threshold;
        let (g, q) = build_byok(c).await;
        let make = |key, tag| {
            let mut j = input();
            j["state"]["key_tag"] = json!(tag);
            let mut r = request(j);
            r.headers_mut()
                .insert("x-restai-upstream-key", http::HeaderValue::from_static(key));
            r.headers_mut()
                .insert("typesafe-danger-zone-long-context", "true".parse().unwrap());
            r.headers_mut().insert("cookie", "private".parse().unwrap());
            r
        };
        let (a, b) = tokio::join!(
            g.handle(make("client-key-a", "a")),
            g.handle(make("client-key-b", "b"))
        );
        for response in [a, b] {
            assert_eq!(response.status(), StatusCode::CREATED);
            assert_eq!(
                response.headers()["content-type"],
                "application/json; charset=utf-8"
            );
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                RAW
            );
        }
        for _ in 0..2 {
            let r = report(&q);
            assert!(r.byok && r.usage_complete);
            assert_eq!((r.input_tokens, r.output_tokens), (Some(120), Some(12)));
            assert_eq!(r.upstream_model.as_deref(), Some("jev-latest"));
            assert_eq!(r.estimated_cost.as_deref(), Some("0.000144"));
            assert_eq!(r.cost_currency.as_deref(), Some("USD"));
            assert_eq!(r.phase, "completed");
            assert_no_key(&r, &["client-key-a", "client-key-b", "gateway-secret"]);
        }
        assert_eq!(g.control().status().tasks.requests, 0);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

// Invalid credentials must be rejected before a slow/private body is polled.
struct Unread;
impl http_body::Body for Unread {
    type Data = Bytes;
    type Error = std::convert::Infallible;
    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<http_body::Frame<Bytes>, Self::Error>>> {
        panic!("unauthorized body was polled")
    }
}
#[tokio::test]
async fn invalid_keys_never_read_a_body_dispatch_or_reuse_a_previous_key() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let server = mock(move |r| {
        let calls = seen.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(r.headers()["authorization"], "Bearer good-request-key");
            Response::builder()
                .header("content-type", "application/json")
                .body(json_body(reply()))
                .unwrap()
        }
    })
    .await;
    let (g, q) = build_byok(byok_config(&server.url)).await;
    assert_eq!(
        value(g.handle(call("good-request-key")).await).await,
        reply()
    );
    drop(report(&q));
    let mut cases = vec![request(input())];
    for key in ["", "bad key", "a,b", "Bearer client-key", &"x".repeat(4097)] {
        cases.push(call(key));
    }
    let mut r = call("one");
    r.headers_mut()
        .append("x-restai-upstream-key", "two".parse().unwrap());
    cases.push(r);
    let mut r = call("valid");
    r.headers_mut().remove("authorization");
    cases.push(r);
    let mut r = call("valid");
    r.headers_mut()
        .insert("authorization", "Bearer wrong-gateway".parse().unwrap());
    cases.push(r);
    for r in cases {
        let (parts, _) = r.into_parts();
        let response = g.handle(Request::from_parts(parts, Unread)).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        drop(response);
        let r = report(&q);
        assert!(!r.usage_complete);
        assert!(r.estimated_cost.is_none());
        assert_no_key(&r, &["good-request-key", "wrong-gateway"]);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(g.control().status().tasks.requests, 0);
}

#[tokio::test]
async fn supported_key_headers_always_become_supplier_bearer_only() {
    let server = mock(|r| async move {
        assert_eq!(
            r.headers()["authorization"],
            "Bearer per-request-typesafe-key"
        );
        for name in ["x-api-key", "x-goog-api-key", "x-restai-upstream-key"] {
            assert!(!r.headers().contains_key(name));
        }
        Response::builder()
            .header("content-type", "application/json")
            .body(json_body(reply()))
            .unwrap()
    })
    .await;
    for name in [
        "x-api-key",
        "x-goog-api-key",
        "x-restai-upstream-key",
        "authorization",
    ] {
        let mut c = byok_config(&server.url);
        Arc::make_mut(c.byok.as_mut().unwrap()).header = name.into();
        let q = Arc::new(ReportQueue::new(4).unwrap());
        let builder = EmbeddedGateway::builder(c)
            .registry(plugin::Registry::builtins())
            .observer(q.clone());
        let g = if name == "authorization" {
            builder.auth(AuthPolicy::HostManaged).build().await.unwrap()
        } else {
            builder
                .auth(AuthPolicy::ApiKey {
                    secret: "gateway".into(),
                })
                .secrets(Arc::new(MapSecrets(HashMap::from([(
                    "gateway".into(),
                    "gateway-secret".into(),
                )]))))
                .build()
                .await
                .unwrap()
        };
        let mut r = request(input());
        r.headers_mut().insert(
            http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            if name == "authorization" {
                "Bearer per-request-typesafe-key"
            } else {
                "per-request-typesafe-key"
            }
            .parse()
            .unwrap(),
        );
        assert_eq!(value(g.handle(r).await).await, reply());
        assert!(report(&q).usage_complete);
    }
}

#[tokio::test]
async fn image_multipart_uses_client_key_and_retains_image_opt_in_and_usage() {
    let server = mock(|r| async move {
        assert_eq!(r.headers()["authorization"], "Bearer image-client-key");
        assert_eq!(r.headers()["typesafe-danger-zone-images"], "true");
        assert!(!r.headers().contains_key("x-restai-upstream-key"));
        let ct = r.headers()["content-type"].to_str().unwrap().to_owned();
        let boundary = protocol::operations::multipart::boundary(&ct).unwrap();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        let parts = protocol::operations::multipart::parse(&b, boundary).unwrap();
        assert_eq!(parts.len(), 2);
        let j: Value = serde_json::from_slice(&b[parts[0].data.clone()]).unwrap();
        assert_eq!(j["model"], "jev-latest");
        assert_eq!(&b[parts[1].data.clone()], b"\0\xff\x01");
        Response::builder()
            .header("content-type", "application/json")
            .body(json_body(reply()))
            .unwrap()
    })
    .await;
    let (g, q) = build_byok(byok_config(&server.url)).await;
    let r=Request::post(PATH).header("authorization","Bearer gateway-secret").header("x-restai-upstream-key","image-client-key").header("typesafe-danger-zone-images","true").header("content-type","multipart/form-data; boundary=x")
        .body(Full::new(Bytes::from_static(b"--x\r\nContent-Disposition: form-data; name=\"request\"\r\nContent-Type: application/json\r\n\r\n{\"state\":\"photo\",\"questions\":{\"q\":{\"type\":\"box\"}},\"assets\":{\"photo\":{\"type\":\"image\",\"part\":\"photo\"}}}\r\n--x\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"photo.png\"\r\nContent-Type: image/png\r\n\r\n\0\xff\x01\r\n--x--\r\n"))).unwrap();
    assert_eq!(value(g.handle(r).await).await, reply());
    let r = report(&q);
    assert!(r.usage_complete);
    assert_eq!(r.estimated_cost.as_deref(), Some("0.000144"));
}

#[tokio::test]
async fn invalid_or_missing_usage_preserves_native_output_without_fabricating_cost() {
    for raw in [
        br#"{"model":"jev","answers":{}}"#.as_slice(),
        br#"{"usage":{"input_tokens":120}}"#,
        br#"{"usage":null}"#,
        br#"{"usage":{"input_tokens":-1,"output_tokens":12}}"#,
        br#"{"usage":{"input_tokens":"120","output_tokens":12}}"#,
        br#"{"usage":{"input_tokens":120,"input_tokens":1,"output_tokens":12}}"#,
        br#"{"usage":{"input_tokens":120,"output_tokens":12},"us\u0061ge":{}}"#,
        br#"{"usage":{"input_tokens":120,"output_tokens":12}"#,
    ] {
        let server = mock(move |_| async move {
            Response::builder()
                .header("content-type", "application/json")
                .body(full(raw))
                .unwrap()
        })
        .await;
        for threshold in [1, usize::MAX] {
            let mut c = byok_config(&server.url);
            c.json_offload_threshold_bytes = threshold;
            let (g, q) = build_byok(c).await;
            let response = g.handle(call("usage-key")).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                raw
            );
            let r = report(&q);
            assert!(r.byok);
            assert!(!r.usage_complete);
            assert!(r.estimated_cost.is_none() && r.cost_currency.is_none());
        }
    }
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "text/plain")
            .body(json_body(reply()))
            .unwrap()
    })
    .await;
    let (g, q) = build_byok(byok_config(&server.url)).await;
    drop(value(g.handle(call("wrong-content-type")).await).await);
    let r = report(&q);
    assert!(!r.usage_complete);
    assert_eq!(r.error, Some("invalid_optional_usage"));
    assert!(r.estimated_cost.is_none());
}

#[tokio::test]
async fn no_price_means_unknown_cost_but_zero_usage_is_a_real_zero() {
    for (priced, usage, expected) in [
        (false, json!({"input_tokens":120,"output_tokens":12}), None),
        (true, json!({"input_tokens":0,"output_tokens":0}), Some("0")),
    ] {
        let server = mock(move |_| {
            let usage = usage.clone();
            async move {
                Response::builder()
                    .header("content-type", "application/json")
                    .body(json_body(
                        json!({"model":"resolved","answers":{},"usage":usage}),
                    ))
                    .unwrap()
            }
        })
        .await;
        let mut c = byok_config(&server.url);
        if !priced {
            Arc::make_mut(c.byok.as_mut().unwrap()).prices.clear();
        }
        let (g, q) = build_byok(c).await;
        drop(value(g.handle(call("zero-key")).await).await);
        let r = report(&q);
        assert!(r.usage_complete);
        assert_eq!(r.estimated_cost.as_deref(), expected);
    }
}

#[tokio::test]
async fn provider_errors_redact_the_request_key_keep_status_and_never_retry_or_price() {
    for status in [401, 429, 529] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let server=mock(move |_| {let calls=seen.clone();async move {calls.fetch_add(1,Ordering::SeqCst);Response::builder().status(status).header("content-type","application/json").header("retry-after","2").body(json_body(json!({"detail":"rejected request-secret gateway-secret","usage":{"input_tokens":120,"output_tokens":12}}))).unwrap()}}).await;
        let (g, q) = build_byok(byok_config(&server.url)).await;
        let response = g.handle(call("request-secret")).await;
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.headers()["retry-after"], "2");
        let j = value(response).await;
        let message = j["detail"].as_str().unwrap();
        assert!(
            message.contains("[REDACTED]")
                && !message.contains("request-secret")
                && !message.contains("gateway-secret")
        );
        let r = report(&q);
        assert!(!r.usage_complete);
        assert!(r.estimated_cost.is_none());
        assert_no_key(&r, &["request-secret", "gateway-secret"]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn full_supplier_usage_survives_output_cancel_and_price_reload_uses_the_accepted_snapshot() {
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "application/json")
            .body(json_body(reply()))
            .unwrap()
    })
    .await;
    let c = byok_config(&server.url);
    let (g, q) = build_byok(c.clone()).await;
    let held = g.handle(call("old-price-key")).await;
    assert_eq!(held.status(), StatusCode::OK);
    let mut next = c;
    let p = &mut Arc::make_mut(next.byok.as_mut().unwrap()).prices[0].pricing;
    p.input_per_million = Some("3".into());
    p.output_per_million = Some("4".into());
    g.control().reload(next).await.unwrap();
    drop(value(g.handle(call("new-price-key")).await).await);
    let new = report(&q);
    assert_eq!(new.estimated_cost.as_deref(), Some("0.000408"));
    drop(held);
    let old = report(&q);
    assert_eq!(old.phase, "cancelled");
    assert!(old.usage_complete);
    assert_eq!(old.estimated_cost.as_deref(), Some("0.000144"));
    assert_eq!(g.control().status().tasks.requests, 0);
}

#[tokio::test]
async fn oversized_and_truncated_bodies_never_become_complete_usage() {
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "application/json")
            .body(json_body(reply()))
            .unwrap()
    })
    .await;
    let mut c = byok_config(&server.url);
    c.max_response_bytes = 128;
    let (g, q) = build_byok(c).await;
    let response = g.handle(call("size-key")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    drop(response);
    let r = report(&q);
    assert!(!r.usage_complete);
    assert!(r.estimated_cost.is_none());
    let server=mock(|_|async {Response::builder().header("content-type","application/json").body(stream(async_stream::try_stream! {
        yield http_body::Frame::data(Bytes::from_static(br#"{"usage":{"input_tokens":120,"output_tokens":12}}"#));
        Err::<(),Error>(Error::Protocol("truncated supplier response".into()))?;
    })).unwrap()}).await;
    let (g, q) = build_byok(byok_config(&server.url)).await;
    let response = g.handle(call("truncated-key")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    drop(response);
    let r = report(&q);
    assert!(!r.usage_complete);
    assert!(r.estimated_cost.is_none());
}

#[tokio::test]
async fn cancelling_while_reading_supplier_body_releases_request_without_a_cost() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let signal = gate.clone();
    let server=mock(move |_| {let signal=signal.clone();async move {Response::builder().header("content-type","application/json").body(stream(async_stream::try_stream! {
        yield http_body::Frame::data(Bytes::from_static(br#"{"usage":{"input_tokens":120,"output_tokens":12}}"#));
        signal.notify_one();std::future::pending::<()>().await;
    })).unwrap()}}).await;
    let (g, q) = build_byok(byok_config(&server.url)).await;
    let mut pending = Box::pin(g.handle(call("cancelled-key")));
    tokio::select! { _=&mut pending=>panic!("must await supplier EOF"), _=gate.notified()=>{} }
    drop(pending);
    let r = report(&q);
    assert!(!r.usage_complete);
    assert!(r.estimated_cost.is_none());
    assert_eq!(r.phase, "cancelled");
    assert_eq!(g.control().status().tasks.requests, 0);
}

#[tokio::test]
async fn jev_preview_is_cost_only_and_keeps_legacy_byok_estimate() {
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "application/json")
            .body(json_body(reply()))
            .unwrap()
    })
    .await;
    for (version, status) in [("jev-resolved-version", "estimated"), ("other", "unknown")] {
        let mut c = byok_config(&server.url);
        let price = json!({"profile":"jev","version":3,"served_model":version,"currency":"USD","components":[{
            "id":"input","meter":"usage.input.tokens","unit":"token","scope":"request","quantum":"1","maxAssets":1,
            "minimum":"0","maximum":"4096","rates":[{"when":{},"amount":"0.05","per":"1000000"}]
        }]});
        c.observability.billing=serde_json::from_value(json!([{
            "protocol":"typesafe-systemone","origin":server.url,"model":"jev-latest","cost":price,"sale":price
        }])).unwrap();
        let (g, q) = build_byok(c).await;
        assert_eq!(value(g.handle(call("customer-key")).await).await, reply());
        let r = report(&q);
        assert_eq!(r.estimated_cost.as_deref(), Some("0.000144"));
        assert_no_key(&r, &["customer-key", "gateway-secret"]);
        let preview = serde_json::to_value(r.billing_preview.unwrap()).unwrap();
        assert_eq!(preview["cost"]["status"], status);
        if status == "estimated" {
            assert_eq!(preview["cost"]["amount"], "0.000006");
        }
        assert!(preview.get("sale").is_none());
    }
}
