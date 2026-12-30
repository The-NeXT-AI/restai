mod support;
use bytes::{Buf, Bytes};
use http::{Request, Response, StatusCode};
use http_body::Frame;
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::*;

#[tokio::test]
async fn explicit_auth_and_registry_are_required_without_implicit_builtins() {
    let c = config("http://127.0.0.1:9/unused");
    assert!(
        EmbeddedGateway::builder(c.clone())
            .registry(registry())
            .build()
            .await
            .is_err()
    );
    assert!(
        EmbeddedGateway::builder(c)
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .is_err()
    );
}
#[tokio::test]
async fn native_request_and_empty_registry_custom_protocol_work_in_pure_core_build() {
    let server = reply_server().await;
    let g = gateway(config(&server.url)).await;
    assert!(g.control().has_protocol("private"));
    assert!(!g.control().has_protocol("not-installed"));
    assert_eq!(
        g.control().capabilities().unwrap().configured_protocols,
        vec!["private"]
    );
    let response = g.handle(request(false)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let data: serde_json::Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(data["model"], "client-model");
    assert_eq!(data["text"], "hello");
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_and_control_are_send_sync_on_host_multithread_runtime() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<EmbeddedGateway>();
    send_sync::<GatewayControl>();
    let server = reply_server().await;
    let g = gateway(config(&server.url)).await;
    let jobs: Vec<_> = (0..8)
        .map(|_| {
            let g = g.clone();
            tokio::spawn(async move { text(g.handle(request(false)).await).await })
        })
        .collect();
    for job in jobs {
        assert!(job.await.unwrap().contains("hello"));
    }
}
#[tokio::test]
async fn no_builtin_health_route_is_installed_and_wrong_methods_are_rejected() {
    let g = gateway(config("http://127.0.0.1:9/unused")).await;
    assert_eq!(
        g.handle(request_at("/healthz", json!({}))).await.status(),
        StatusCode::NOT_FOUND
    );
    let r = Request::get("/custom")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = g.handle(r).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()["allow"], "POST");
}
#[tokio::test]
async fn injected_credentials_are_snapshotted_never_forward_client_auth_and_fail_closed() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let server = mock(move |r| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push((
                r.headers()["authorization"].to_str().unwrap().to_owned(),
                r.headers().contains_key("cookie"),
            ));
            Response::new(json_body(json!({"text":"ok"})))
        }
    })
    .await;
    let mut c = config(&server.url);
    c.routes[0].api_key_env = Some("upstream-ref".into());
    let secrets = MapSecrets(HashMap::from([
        ("upstream-ref".into(), "upstream-secret".into()),
        ("gateway-ref".into(), "host-key".into()),
    ]));
    assert!(!format!("{secrets:?}").contains("secret"));
    struct Dispatch(AtomicUsize);
    impl plugin::HttpPolicy for Dispatch {
        fn upstream_headers(&self, client: &http::HeaderMap, outbound: &http::HeaderMap) {
            assert_eq!(client["cookie"], "private-cookie");
            assert_eq!(outbound["authorization"], "Bearer upstream-secret");
            assert!(!outbound.contains_key("cookie"));
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let dispatch = Arc::new(Dispatch(AtomicUsize::new(0)));
    let mut plugins = registry();
    plugins
        .register_http_policy("/custom", dispatch.clone())
        .unwrap();
    let g = EmbeddedGateway::builder(c)
        .registry(plugins)
        .secrets(Arc::new(secrets))
        .auth(AuthPolicy::ApiKey {
            secret: "gateway-ref".into(),
        })
        .build()
        .await
        .unwrap();
    assert_eq!(
        g.handle(request(false)).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let mut r = request(false);
    r.headers_mut()
        .insert("authorization", "Bearer host-key".parse().unwrap());
    r.headers_mut()
        .insert("cookie", "private-cookie".parse().unwrap());
    assert_eq!(g.handle(r).await.status(), StatusCode::OK);
    assert_eq!(dispatch.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![("Bearer upstream-secret".into(), false)]
    );
}
type Finishes = Vec<(state::Phase, HashMap<String, serde_json::Value>)>;
struct Finish(Arc<Mutex<Finishes>>);
impl Observer for Finish {
    fn on_finish(&self, c: &plugin::RequestContext) {
        self.0
            .lock()
            .unwrap()
            .push((c.state.phase(), c.metadata.clone()));
    }
}
#[tokio::test]
async fn native_output_holds_budget_permits_context_and_snapshot_until_consumed() {
    let server = reply_server().await;
    let mut c = config(&server.url);
    c.max_inflight = 1;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let g = EmbeddedGateway::builder(c.clone())
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .observer(Arc::new(Finish(observed.clone())))
        .build()
        .await
        .unwrap();
    let mut r = request(false);
    r.extensions_mut().insert(HostContext {
        metadata: HashMap::from([("tenant".into(), json!("trusted"))]),
    });
    let mut body = g.handle(r).await.into_body();
    let mut data = body
        .frame()
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .ok()
        .unwrap();
    drop(body);
    assert!(g.control().status().buffered_body_bytes > 0);
    assert_eq!(
        g.clone().handle(request(false)).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    g.control().reload(c).await.unwrap();
    assert_eq!(g.control().status().live_generations, 2);
    assert!(
        observed
            .lock()
            .unwrap()
            .iter()
            .all(|(_, metadata)| !metadata.contains_key("tenant"))
    );
    data.advance(data.remaining());
    drop(data);
    assert_eq!(g.control().status().buffered_body_bytes, 0);
    assert_eq!(g.control().status().live_generations, 1);
    let done = observed.lock().unwrap();
    let completed: Vec<_> = done
        .iter()
        .filter(|(_, m)| m.contains_key("tenant"))
        .collect();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].0, state::Phase::Completed);
    assert_eq!(completed[0].1["tenant"], "trusted");
}
#[tokio::test]
async fn byte_clones_keep_admission_and_buffer_budget_until_last_owner_drop() {
    let server = reply_server().await;
    let mut c = config(&server.url);
    c.max_inflight = 1;
    let g = gateway(c).await;
    let mut body = g.handle(request(false)).await.into_body().into_bytes_body();
    let bytes = body
        .frame()
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .ok()
        .unwrap();
    let clone = bytes.clone();
    drop(bytes);
    drop(body);
    assert!(g.control().status().buffered_body_bytes > 0);
    assert_eq!(
        g.handle(request(false)).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(clone);
    assert_eq!(g.control().status().buffered_body_bytes, 0);
    assert_eq!(g.handle(request(false)).await.status(), StatusCode::OK);
}
#[tokio::test]
async fn partial_and_unpolled_native_output_finalize_cancelled_exactly_once() {
    let server = reply_server().await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let g = EmbeddedGateway::builder(config(&server.url))
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .observer(Arc::new(Finish(observed.clone())))
        .build()
        .await
        .unwrap();
    drop(g.handle(request(false)).await);
    let mut body = g.handle(request(false)).await.into_body();
    let mut data = body
        .frame()
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .ok()
        .unwrap();
    data.advance(1);
    drop(body);
    drop(data);
    let done = observed.lock().unwrap();
    assert_eq!(done.len(), 2);
    assert!(done.iter().all(|(p, _)| *p == state::Phase::Cancelled));
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn sse_is_incremental_and_clone_reload_share_the_same_execution_limit() {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = release.clone();
    let server = mock(move |_| {
        let gate = gate.clone();
        async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(async_stream::try_stream! {
                    yield Frame::data(Bytes::from_static(b"data: first\n\n"));
                    let _permit=gate.acquire().await.unwrap();
                    yield Frame::data(Bytes::from_static(b"data: second\n\ndata: [DONE]\n\n"));
                }))
                .unwrap()
        }
    })
    .await;
    let mut c = config(&server.url);
    c.max_inflight = 1;
    let g = gateway(c.clone()).await;
    let mut body = g.handle(request(true)).await.into_body().into_bytes_body();
    let first = tokio::time::timeout(Duration::from_millis(500), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .ok()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("data:"));
    drop(first);
    g.control().reload(c).await.unwrap();
    assert_eq!(
        g.clone().handle(request(true)).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    release.add_permits(1);
    let tail = body.collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&tail).contains("[DONE]"));
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn failed_reload_preserves_registry_generation_and_existing_service() {
    let server = reply_server().await;
    let c = config(&server.url);
    let g = gateway(c.clone()).await;
    let mut invalid = c.clone();
    invalid.routes[0].upstream_protocol = "missing".into();
    assert!(g.control().reload(invalid).await.is_err());
    assert_eq!(g.control().status().generation, 1);
    assert!(g.control().has_protocol("private"));
    let mut changed = c.clone();
    changed.max_reading += 1;
    assert!(g.control().reload(changed).await.is_err());
    assert!(text(g.handle(request(false)).await).await.contains("hello"));
}
#[tokio::test]
async fn reload_reuses_transport_and_buffer_config_without_resetting_instance() {
    let server = reply_server().await;
    let c = config(&server.url);
    let g = gateway(c.clone()).await;
    text(g.handle(request(false)).await).await;
    g.control().reload(c.clone()).await.unwrap();
    text(g.handle(request(false)).await).await;
    assert_eq!(server.accepted.load(Ordering::SeqCst), 1);
    let mut next = c;
    next.connect_timeout_secs += 1;
    g.control().reload(next).await.unwrap();
    text(g.handle(request(false)).await).await;
    assert_eq!(server.accepted.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn generation_cap_rejects_reload_until_old_output_is_released() {
    let server = reply_server().await;
    let c = config(&server.url);
    let g = EmbeddedGateway::builder(c.clone())
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .limits(InstanceLimits {
            max_live_generations: 2,
            ..InstanceLimits::default()
        })
        .build()
        .await
        .unwrap();
    let old = g.handle(request(false)).await;
    g.control().reload(c.clone()).await.unwrap();
    assert!(g.control().reload(c.clone()).await.is_err());
    assert_eq!(g.control().status().generation, 2);
    drop(old);
    assert_eq!(g.control().reload(c).await.unwrap().generation, 3);
}
#[tokio::test]
async fn shutdown_reports_retained_output_and_does_not_close_another_instance() {
    let server = reply_server().await;
    let a = gateway(config(&server.url)).await;
    let b = gateway(config(&server.url)).await;
    // Workspace feature unification can enable runtime JavaScript through core
    // without enabling this facade's local `javascript` feature. Assert against
    // the actual runtime capability, not an unrelated package-local cfg.
    let javascript_enabled = a.control().capabilities().unwrap().javascript_enabled;
    let held = a.handle(request(false)).await;
    let report = a.control().shutdown(Duration::ZERO).await;
    assert!(!report.fully_drained);
    assert_eq!(report.status.tasks.requests, 1);
    let rejected = a.handle(request(false)).await;
    assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(text(rejected).await.contains("capacity"));
    assert_eq!(b.handle(request(false)).await.status(), StatusCode::OK);
    drop(held);
    let report = a.control().shutdown(Duration::from_secs(1)).await;
    assert!(report.status.native_idle());
    assert_eq!(report.status.state, InstanceStatus::Stopped);
    assert_eq!(
        report.status.javascript_cleanup_untracked,
        javascript_enabled
    );
    assert_eq!(report.fully_drained, !javascript_enabled);
}
#[tokio::test]
async fn body_budget_rejection_recovers_after_partial_upload_cancellation() {
    let server = reply_server().await;
    let mut c = config(&server.url);
    c.max_buffered_body_bytes = 64;
    c.max_reading = 2;
    let g = gateway(c).await;
    let upload = stream(async_stream::try_stream! {
        yield Frame::data(Bytes::from_static(b"{\"model\":\"partial-partial-partial-partial"));
        futures_util::future::pending::<()>().await;
    });
    let g2 = g.clone();
    let task = tokio::spawn(async move {
        g2.handle(
            Request::post("/custom")
                .header("content-type", "application/json")
                .body(upload)
                .unwrap(),
        )
        .await
    });
    until(|| g.control().status().buffered_body_bytes > 0).await;
    assert_eq!(
        g.handle(request(false)).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    task.abort();
    let _ = task.await;
    assert_eq!(g.control().status().buffered_body_bytes, 0);
    assert_eq!(g.handle(request(false)).await.status(), StatusCode::OK);
}
#[tokio::test]
async fn slow_upload_does_not_reserve_execution_and_dropping_future_cancels() {
    let server = reply_server().await;
    let mut c = config(&server.url);
    c.max_inflight = 1;
    c.max_reading = 2;
    let g = gateway(c).await;
    let upload = stream(async_stream::try_stream! {
        yield Frame::data(Bytes::from_static(b"{\"model\":\"partial"));
        futures_util::future::pending::<()>().await;
    });
    let g2 = g.clone();
    let task = tokio::spawn(async move {
        g2.handle(
            Request::post("/custom")
                .header("content-type", "application/json")
                .body(upload)
                .unwrap(),
        )
        .await
    });
    until(|| g.control().status().buffered_body_bytes > 0).await;
    assert_eq!(g.handle(request(false)).await.status(), StatusCode::OK);
    task.abort();
    let _ = task.await;
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn errors_are_sanitized_and_never_automatically_retried() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = mock(move |_| {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            Response::builder()
                .status(429)
                .header("retry-after", "2")
                .body(full("SECRET upstream detail"))
                .unwrap()
        }
    })
    .await;
    let g = gateway(config(&server.url)).await;
    let response = g.handle(request(false)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "2");
    assert!(!text(response).await.contains("SECRET"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
#[cfg(feature = "tower")]
#[tokio::test]
async fn tower_service_clones_do_not_multiply_admission() {
    use ::tower::ServiceExt;
    let server = reply_server().await;
    let mut c = config(&server.url);
    c.max_inflight = 1;
    let g = gateway(c).await;
    let service = g.tower_service();
    let held = service.clone().oneshot(request(false)).await.unwrap();
    assert_eq!(
        service.oneshot(request(false)).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(held);
}
#[cfg(feature = "axum")]
#[tokio::test]
async fn axum_mount_strips_prefix_once_and_preserves_host_routes() {
    use ::tower::ServiceExt;
    let server = reply_server().await;
    let g = gateway(config(&server.url)).await;
    let app = ::axum::Router::new()
        .route("/healthz", ::axum::routing::get(|| async { "host health" }))
        .nest("/ai", restai_embed::axum::router(g));
    let response = app
        .clone()
        .oneshot(request_at("/ai/custom", json!({"model":"m"})))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("hello"));
    let response = app
        .clone()
        .oneshot(
            Request::get("/healthz")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(text(response).await, "host health");
    assert_eq!(
        app.oneshot(request_at("/ai/healthz", json!({})))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn input_body_need_not_be_unpin_and_has_no_sync_requirement() {
    struct PinnedBody {
        bytes: std::cell::RefCell<Option<Bytes>>,
        _not_unpin: std::marker::PhantomPinned,
    }
    impl http_body::Body for PinnedBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<std::result::Result<Frame<Bytes>, Self::Error>>> {
            std::task::Poll::Ready(
                self.as_ref()
                    .get_ref()
                    .bytes
                    .borrow_mut()
                    .take()
                    .map(|b| Ok(Frame::data(b))),
            )
        }
    }
    let server = reply_server().await;
    let g = gateway(config(&server.url)).await;
    let r = Request::post("/custom")
        .header("content-type", "application/json")
        .body(PinnedBody {
            bytes: std::cell::RefCell::new(Some(Bytes::from_static(br#"{"model":"pinned"}"#))),
            _not_unpin: std::marker::PhantomPinned,
        })
        .unwrap();
    assert_eq!(g.handle(r).await.status(), StatusCode::OK);
}
#[tokio::test]
async fn returned_body_keeps_instance_alive_after_last_gateway_handle_is_dropped() {
    let server = reply_server().await;
    let g = gateway(config(&server.url)).await;
    let response = g.handle(request(false)).await;
    drop(g);
    assert!(text(response).await.contains("hello"));
}
