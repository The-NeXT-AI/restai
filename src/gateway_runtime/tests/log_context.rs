#![cfg(all(feature = "protocol-openai", feature = "otel"))]
//! Private log context moves must preserve trace correlation and distinct body milestones.
use bytes::{Buf, Bytes};
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use restai_gateway_runtime::{config::Config, logging::*, native, plugin::Registry, telemetry};
use serde_json::Value;
use std::{
    convert::Infallible,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    directory: PathBuf,
    url: String,
    trace: Arc<Mutex<Option<String>>>,
    server: tokio::task::JoinHandle<()>,
}
impl Fixture {
    async fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "restai-log-context-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let trace = Arc::new(Mutex::new(None));
        let observed = trace.clone();
        let server = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    Some(_) = connections.join_next(), if !connections.is_empty() => {},
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let trace = observed.clone();
                        connections.spawn(async move {
                            let service = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                                let trace = trace.clone();
                                async move {
                                    let infer = req.uri().path() == "/infer";
                                    if infer { *trace.lock().unwrap() = req.headers().get("traceparent").map(|v| v.to_str().unwrap().to_owned()); }
                                    drop(req.into_body().collect().await.unwrap());
                                    let payload = if infer {
                                        Bytes::from_static(br#"{"choices":[{"message":{"content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#)
                                    } else { Bytes::new() };
                                    Ok::<_, Infallible>(Response::builder().header("content-type", if infer {"application/json"} else {"application/x-protobuf"}).body(Full::new(payload)).unwrap())
                                }
                            });
                            let _ = hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(socket), service).await;
                        });
                    }
                }
            }
        });
        Self {
            directory,
            url,
            trace,
            server,
        }
    }
    fn config(&self) -> Config {
        let mut c: Config = toml::from_str(&format!(
            r#"
[[routes]]
path = "/chat"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "{}/infer"
[observability]
enabled = true
trace_context = true
usage = true
[observability.otel]
enabled = true
endpoint = "{}"
[observability.otel.traces]
sample_ratio = 1.0
incoming_context = "trusted"
"#,
            self.url, self.url
        ))
        .unwrap();
        c.logging.access.enabled = true;
        c.logging.access.output.targets = vec![LogTarget::File {
            path: self.directory.join("access.jsonl"),
            max_bytes: 100000,
            interval_secs: 0,
            keep: 0,
        }];
        c
    }
    fn records(&self) -> Vec<Value> {
        std::fs::read_to_string(self.directory.join("access.jsonl"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
fn request(path: &str) -> Request<Full<Bytes>> {
    Request::post(path)
        .header("content-type", "application/json")
        .header(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .body(Full::new(Bytes::from_static(
            br#"{"model":"test","messages":[],"stream":false}"#,
        )))
        .unwrap()
}
#[tokio::test(flavor = "current_thread")]
async fn moved_log_context_keeps_origin_trace_and_distinct_delivery_lifetimes() {
    for consume in [true, false] {
        let f = Fixture::new().await;
        let c = f.config();
        let g =
            native::prepare(c.clone(), Registry::builtins(), native::resources(&c), None).unwrap();
        let reports = Arc::new(telemetry::ReportQueue::new(4).unwrap());
        let response = g
            .clone()
            .handle(request("/chat"), Some(reports.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        let mut output = body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .ok()
            .unwrap();
        assert!(output.remaining() > 0);
        if consume {
            output.advance(output.remaining());
        }
        // Deliver EOF while the caller may still retain unconsumed output.
        assert!(body.frame().await.is_none());
        drop(body);
        drop(output);
        assert!(g.flush_telemetry(Duration::from_secs(3)).await);
        assert!(g.logs().flush(Duration::from_secs(3)).await);
        let report = reports.pop().unwrap();
        assert!(reports.is_empty());
        let log = &f.records()[0];
        assert_eq!(log["request_id"], report.request_id);
        assert_eq!(log["time_unix_ms"], report.started_unix_nanos / 1_000_000);
        assert_eq!(log["phase"], "completed"); // Frame delivered, regardless of Buf consumption.
        assert_eq!(
            report.phase,
            if consume { "completed" } else { "cancelled" }
        );
        assert!(report.usage_complete);
        assert_eq!(report.input_tokens, Some(1));
        assert_eq!(report.output_tokens, Some(2));
        let trace = report.trace.unwrap();
        assert_eq!(
            trace.trace_id,
            [
                0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e,
                0x47, 0x36
            ]
        );
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(log["trace_id"], hex(&trace.trace_id));
        assert_eq!(log["span_id"], hex(&trace.span_id));
        let upstream = f.trace.lock().unwrap().clone().unwrap();
        assert_eq!(&upstream[3..35], hex(&trace.trace_id));
        assert_ne!(&upstream[36..52], hex(&trace.span_id)); // CLIENT, not SERVER span.
    }
}
#[tokio::test(flavor = "current_thread")]
async fn moved_log_context_correlates_early_rejection_without_a_lifecycle() {
    let f = Fixture::new().await;
    let c = f.config();
    let g = native::prepare(c.clone(), Registry::builtins(), native::resources(&c), None).unwrap();
    let reports = Arc::new(telemetry::ReportQueue::new(4).unwrap());
    let response = g
        .clone()
        .handle(request("/missing"), Some(reports.clone()))
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    let mut body = response.into_body();
    while let Some(frame) = body.frame().await {
        if let Ok(mut data) = frame.unwrap().into_data() {
            data.advance(data.remaining());
        }
    }
    drop(body);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    assert!(g.logs().flush(Duration::from_secs(3)).await);
    let report = reports.pop().unwrap();
    assert_eq!(report.status, 404);
    assert_eq!(report.error, Some("route_not_found"));
    let log = &f.records()[0];
    assert_eq!(log["status"], 404);
    assert_eq!(log["phase"], "completed"); // The 404 response was fully delivered.
    assert_eq!(log["request_id"], report.request_id);
    assert_eq!(log["time_unix_ms"], report.started_unix_nanos / 1_000_000);
    assert!(log["trace_id"].is_string() && log["span_id"].is_string());
    assert!(f.trace.lock().unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn report_model_reuse_preserves_client_alias_and_usage() {
    for upstream in [Some("test"), Some("provider-model"), None] {
        let f = Fixture::new().await;
        let mut c = f.config();
        c.routes[0].upstream_model = upstream.map(str::to_owned);
        let g =
            native::prepare(c.clone(), Registry::builtins(), native::resources(&c), None).unwrap();
        let reports = Arc::new(telemetry::ReportQueue::new(4).unwrap());
        let response = g
            .clone()
            .handle(request("/chat"), Some(reports.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        while let Some(frame) = body.frame().await {
            if let Ok(mut data) = frame.unwrap().into_data() {
                data.advance(data.remaining());
            }
        }
        drop(body);
        assert!(g.flush_telemetry(Duration::from_secs(3)).await);
        assert!(g.logs().flush(Duration::from_secs(3)).await);
        let report = reports.pop().unwrap();
        assert!(reports.is_empty());
        assert_eq!(report.client_model.as_deref(), Some("test"));
        assert_eq!(
            report.upstream_model.as_deref(),
            Some(upstream.unwrap_or("test"))
        );
        assert_eq!(
            report.metering_model.as_deref(),
            Some(upstream.unwrap_or("test"))
        );
        if upstream == Some("test") {
            assert!(Arc::ptr_eq(
                report.client_model.as_ref().unwrap(),
                report.upstream_model.as_ref().unwrap()
            ));
        } else if upstream == Some("provider-model") {
            assert!(!Arc::ptr_eq(
                report.client_model.as_ref().unwrap(),
                report.upstream_model.as_ref().unwrap()
            ));
        }
        assert_eq!(report.phase, "completed");
        assert!(report.usage_complete);
        assert_eq!(
            (report.input_tokens, report.output_tokens),
            (Some(1), Some(2))
        );
    }
}
