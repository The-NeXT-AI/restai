mod support;
use bytes::Bytes;
use http::{Request, Response};
use http_body::Frame;
use http_body_util::BodyExt;
use restai_embed::{logging::*, *};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};
use support::*;
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "restai-embed-log-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn logging(d: &Directory) -> LoggingConfig {
    let output = |name| LogOutput {
        flush_interval_ms: 1,
        targets: vec![LogTarget::File {
            path: d.path(name),
            max_bytes: 100000,
            interval_secs: 0,
            keep: 2,
        }],
        ..Default::default()
    };
    LoggingConfig {
        access: AccessLogConfig {
            enabled: true,
            output: output("access"),
            ..Default::default()
        },
        error: ErrorLogConfig {
            enabled: true,
            output: output("error"),
            ..Default::default()
        },
    }
}
fn records(d: &Directory, name: &str) -> Vec<Value> {
    std::fs::read_to_string(d.path(name))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
async fn wait_records(d: &Directory, name: &str, count: usize) {
    until(|| records(d, name).len() >= count).await;
}
#[tokio::test]
async fn shared_pipeline_records_success_and_rejections_without_a_global_subscriber() {
    let d = Directory::new();
    let upstream = reply_server().await;
    let mut c = config(&upstream.url);
    c.logging = logging(&d);
    let g = gateway(c).await;
    let request = Request::post("/custom?api_key=secret")
        .header("authorization", "Bearer secret")
        .header("content-type", "application/json")
        .body(http_body_util::Full::new(Bytes::from_static(
            b"{\"model\":\"test\"}",
        )))
        .unwrap();
    let response = g.handle(request).await;
    assert_eq!(response.status(), 200);
    let id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(text(response).await.contains("hello"));
    let response = g
        .handle(
            Request::get("/missing")
                .body(http_body_util::Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), 404);
    drop(text(response).await);
    wait_records(&d, "access", 2).await;
    wait_records(&d, "error", 1).await;
    let a = records(&d, "access");
    assert_eq!(a.len(), 2);
    assert_eq!(a[0]["request_id"], id);
    assert_eq!(a[0]["status"], 200);
    assert_eq!(a[0]["uri"], "/custom");
    assert_eq!(a[1]["status"], 404);
    assert!(a[0]["request_bytes"].as_u64().unwrap() > 0);
    assert!(a[0]["body_bytes_sent"].as_u64().unwrap() > 0);
    assert!(
        !std::fs::read_to_string(d.path("access"))
            .unwrap()
            .contains("secret")
    );
    assert!(
        g.control()
            .metrics()
            .contains("restai_log_sink_dropped_total")
    );
}
#[tokio::test]
async fn cancelling_a_pending_request_records_499() {
    let d = Directory::new();
    let upstream = mock(|_| async { std::future::pending::<Response<MockBody>>().await }).await;
    let mut c = config(&upstream.url);
    c.logging = logging(&d);
    let g = gateway(c).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(30), g.handle(request(false)))
            .await
            .is_err()
    );
    wait_records(&d, "access", 1).await;
    assert_eq!(records(&d, "access")[0]["status"], 499);
    assert_eq!(records(&d, "access")[0]["phase"], "cancelled");
}
#[tokio::test]
async fn stream_errors_and_cancellation_are_not_reported_as_success() {
    let d = Directory::new();
    let upstream = mock(|_| async { Response::builder().header("content-type", "text/event-stream").body(stream(async_stream::try_stream! { yield Frame::data(Bytes::from_static(b"data: hello\n\n")); tokio::time::sleep(Duration::from_millis(20)).await; Err::<(), Error>(Error::Timeout("fixture stream"))?; })).unwrap() }).await;
    let mut c = config(&upstream.url);
    c.logging = logging(&d);
    let g = gateway(c).await;
    let response = g.handle(request(true)).await;
    assert_eq!(response.status(), 200);
    if let Ok(output) = response.into_body().collect().await {
        // Custom adapter conversion can encode a body failure as an SSE error.
        assert!(String::from_utf8_lossy(&output.to_bytes()).contains("error"));
    }
    let response = g.handle(request(true)).await;
    drop(response);
    wait_records(&d, "access", 2).await;
    let a = records(&d, "access");
    assert_eq!(a[0]["phase"], "failed");
    assert_eq!(a[1]["phase"], "cancelled");
}
#[tokio::test]
async fn reload_reuses_sinks_and_invalid_reload_preserves_previous_generation() {
    let d = Directory::new();
    let upstream = reply_server().await;
    let mut c = config(&upstream.url);
    c.logging = logging(&d);
    let g = gateway(c.clone()).await;
    drop(text(g.handle(request(false)).await).await);
    c.logging.access.format = AccessFormat::Combined;
    g.control().reload(c.clone()).await.unwrap();
    drop(text(g.handle(request(false)).await).await);
    c.logging.access.output.queue_capacity += 1;
    assert!(g.control().reload(c).await.is_err());
    drop(text(g.handle(request(false)).await).await);
    until(|| {
        std::fs::read_to_string(d.path("access"))
            .unwrap()
            .lines()
            .count()
            == 3
    })
    .await;
    let output = std::fs::read_to_string(d.path("access")).unwrap();
    let lines: Vec<_> = output.lines().collect();
    assert!(lines[0].starts_with('{'));
    assert!(lines[1].contains("request_id="));
    assert!(lines[2].contains("request_id="));
}
#[tokio::test]
async fn embedded_relative_log_paths_are_rejected() {
    let mut c = config("http://127.0.0.1:9/unused");
    let d = Directory::new();
    c.logging = logging(&d);
    if let LogTarget::File { path, .. } = &mut c.logging.access.output.targets[0] {
        *path = "relative.log".into();
    }
    assert!(
        EmbeddedGateway::builder(c)
            .registry(registry())
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn in_band_sse_errors_are_logged_as_failed_even_when_http_body_completes() {
    struct RejectEvent;
    impl plugin::Filter for RejectEvent {
        fn on_event(
            &mut self,
            _: &mut plugin::RequestContext,
            _: sse::Event,
        ) -> Result<Vec<sse::Event>> {
            Err(Error::Protocol("fixture rejection".into()))
        }
    }
    impl plugin::Module for RejectEvent {
        fn name(&self) -> &str {
            "reject-event"
        }
        fn create(&self) -> Box<dyn plugin::Filter> {
            Box::new(RejectEvent)
        }
    }
    let d = Directory::new();
    let upstream = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(full("data: hello\n\ndata: [DONE]\n\n"))
            .unwrap()
    })
    .await;
    let mut c = config(&upstream.url);
    c.logging = logging(&d);
    c.routes[0].filters.push("reject-event".into());
    let mut r = registry();
    r.register_module(std::sync::Arc::new(RejectEvent)).unwrap();
    let g = EmbeddedGateway::builder(c)
        .registry(r)
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap();
    let response = g.handle(request(true)).await;
    assert_eq!(response.status(), 200);
    let output = text(response).await;
    assert!(output.contains("error"));
    wait_records(&d, "access", 1).await;
    let a = records(&d, "access");
    assert_eq!(a[0]["phase"], "failed");
    assert_eq!(a[0]["status"], 200);
    wait_records(&d, "error", 1).await;
}
