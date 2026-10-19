mod support;
use bytes::Bytes;
use http::Response;
use http_body::Frame;
use protocol::{
    Completion, GenerateRequest, ProtocolAdapter, StreamDecoder, StreamEncoder, WireProtocol,
};
use restai_embed::*;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use support::*;

struct Gate {
    entered: AtomicBool,
    released: Mutex<bool>,
    ready: Condvar,
}
impl Gate {
    fn new() -> Self {
        Self {
            entered: AtomicBool::new(false),
            released: Mutex::new(false),
            ready: Condvar::new(),
        }
    }
    fn block(&self) {
        self.entered.store(true, Ordering::SeqCst);
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.ready.wait(released).unwrap();
        }
    }
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.ready.notify_all();
    }
}
struct Release(Arc<Gate>);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}
struct Blocking {
    name: &'static str,
    gate: Option<Arc<Gate>>,
}
impl ProtocolAdapter for Blocking {
    fn name(&self) -> &str {
        self.name
    }
    // Trusted test adapters advertise the synchronous builtin capability to
    // exercise the JSON offload path, without requiring any compiled provider.
    fn builtin_protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Openai)
    }
    fn decode_request(&self, v: Value) -> Result<GenerateRequest> {
        if let Some(gate) = &self.gate {
            gate.block();
        }
        Private.decode_request(v)
    }
    fn encode_request(&self, v: &GenerateRequest) -> Result<Value> {
        Private.encode_request(v)
    }
    fn decode_response(&self, v: Value) -> Result<Completion> {
        Private.decode_response(v)
    }
    fn encode_response(&self, v: &Completion) -> Result<Value> {
        Private.encode_response(v)
    }
    fn stream_decoder(&self, n: usize) -> Box<dyn StreamDecoder> {
        Private.stream_decoder(n)
    }
    fn stream_encoder(&self, m: &str, u: bool, n: usize) -> Box<dyn StreamEncoder> {
        Private.stream_encoder(m, u, n)
    }
}
#[tokio::test]
async fn cancelled_blocking_json_keeps_cpu_and_byte_budget_until_real_completion() {
    let server = reply_server().await;
    let gate = Arc::new(Gate::new());
    let _release = Release(gate.clone());
    let mut registry = plugin::Registry::default();
    registry
        .register_adapter(Arc::new(Blocking {
            name: "blocking",
            gate: Some(gate.clone()),
        }))
        .unwrap();
    registry
        .register_adapter(Arc::new(Blocking {
            name: "target",
            gate: None,
        }))
        .unwrap();
    let mut c = config(&server.url);
    c.json_offload_threshold_bytes = 1;
    c.routes[0].client_protocol = "blocking".into();
    c.routes[0].upstream_protocol = "target".into();
    let g = EmbeddedGateway::builder(c)
        .registry(registry)
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap();
    let clone = g.clone();
    let task = tokio::spawn(async move { clone.handle(request(false)).await });
    until(|| gate.entered.load(Ordering::SeqCst)).await;
    task.abort();
    let _ = task.await;
    let report = g.control().shutdown(Duration::ZERO).await;
    assert_eq!(report.status.tasks.requests, 0);
    assert_eq!(report.status.tasks.json_jobs, 1);
    assert!(report.status.buffered_body_bytes > 0);
    assert!(!report.fully_drained);
    gate.release();
    until(|| g.control().status().native_idle()).await;
    assert!(
        g.control()
            .shutdown(Duration::from_secs(1))
            .await
            .status
            .native_idle()
    );
}
#[tokio::test]
async fn terminal_sse_drain_is_tracked_separately_and_cancelled_on_shutdown() {
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(stream(async_stream::try_stream! {
                yield Frame::data(Bytes::from_static(b"data: first\n\ndata: [DONE]\n\n"));
                futures_util::future::pending::<()>().await;
            }))
            .unwrap()
    })
    .await;
    let mut c = config(&server.url);
    c.upstream_drain_timeout_ms = 1000;
    let g = gateway(c).await;
    assert!(text(g.handle(request(true)).await).await.contains("[DONE]"));
    assert_eq!(g.control().status().tasks.requests, 0);
    assert_eq!(g.control().status().tasks.upstream_drains, 1);
    let _ = g.control().shutdown(Duration::ZERO).await;
    until(|| g.control().status().tasks.upstream_drains == 0).await;
    assert!(g.control().status().native_idle());
}
#[tokio::test]
async fn route_and_origin_scopes_survive_reload_and_other_origins_keep_serving() {
    let a = reply_server().await;
    let b = reply_server().await;
    let mut c = config(&a.url);
    c.max_inflight = 3;
    c.max_route_inflight = Some(1);
    c.max_upstream_inflight = Some(1);
    let mut second = route(&a.url);
    second.path = "/second".into();
    c.routes.push(second);
    let mut third = route(&b.url);
    third.path = "/third".into();
    c.routes.push(third);
    let g = gateway(c.clone()).await;
    let held = g.handle(request(false)).await;
    g.control().reload(c).await.unwrap();
    assert_eq!(
        g.handle(request_at("/custom", json!({"model":"m"})))
            .await
            .status(),
        http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        g.handle(request_at("/second", json!({"model":"m"})))
            .await
            .status(),
        http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        g.handle(request_at("/third", json!({"model":"m"})))
            .await
            .status(),
        http::StatusCode::OK
    );
    drop(held);
    assert_eq!(
        g.handle(request_at("/second", json!({"model":"m"})))
            .await
            .status(),
        http::StatusCode::OK
    );
}
struct SlowSecrets {
    calls: std::sync::atomic::AtomicUsize,
}
impl SecretProvider for SlowSecrets {
    fn resolve<'a>(&'a self, _: &'a str) -> futures_util::future::BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                futures_util::future::pending::<()>().await;
            }
            Ok("secret".into())
        })
    }
}
#[tokio::test]
async fn shutdown_cancels_reload_preparation_without_publishing_a_candidate() {
    let server = reply_server().await;
    let mut c = config(&server.url);
    c.routes[0].api_key_env = Some("ref".into());
    let g = EmbeddedGateway::builder(c.clone())
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .secrets(Arc::new(SlowSecrets {
            calls: std::sync::atomic::AtomicUsize::new(0),
        }))
        .build()
        .await
        .unwrap();
    let control = g.control();
    let reload = tokio::spawn(async move { control.reload(c).await });
    until(|| g.control().status().tasks.reloads == 1).await;
    let _ = g.control().shutdown(Duration::ZERO).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), reload)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(g.control().status().generation, 1);
    assert!(g.control().status().native_idle());
}
