use super::*;
use crate::{
    config::Config,
    gateway::engine::body::{frames, full},
};
use bytes::Bytes;
use http::{Request, Response};
use http_body::Frame;
use http_body_util::{BodyExt, Full};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "restai-logs-{}-{}",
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
fn target(path: PathBuf) -> LogTarget {
    LogTarget::File {
        path,
        max_bytes: 100000,
        interval_secs: 86400,
        keep: 2,
    }
}
fn configured(directory: &Directory) -> LoggingConfig {
    LoggingConfig {
        access: AccessLogConfig {
            enabled: true,
            output: LogOutput {
                targets: vec![target(directory.path("access.log"))],
                ..Default::default()
            },
            ..Default::default()
        },
        error: ErrorLogConfig {
            enabled: true,
            output: LogOutput {
                targets: vec![target(directory.path("error.log"))],
                ..Default::default()
            },
            ..Default::default()
        },
    }
}
fn records(path: PathBuf) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
#[test]
fn strict_configuration_defaults_and_validation() {
    let defaults: LoggingConfig = toml::from_str("").unwrap();
    assert!(!defaults.access.enabled && !defaults.error.enabled);
    assert!(toml::from_str::<LoggingConfig>("[access]\nunknown = true").is_err());
    let d = Directory::new();
    let mut c = Config {
        logging: configured(&d),
        ..Default::default()
    };
    assert!(c.logging.validate(&c).is_ok());
    c.logging.access.output.targets.clear();
    assert!(c.logging.validate(&c).is_err());
    c.logging = configured(&d);
    c.logging.error.output.queue_capacity = 0;
    assert!(c.logging.validate(&c).is_err());
    c.logging = configured(&d);
    c.logging.error.output.targets = c.logging.access.output.targets.clone();
    assert!(c.logging.validate(&c).is_err());
    c.logging = configured(&d);
    c.observability.report_file = Some(d.path("access.log.1"));
    assert!(c.logging.validate(&c).is_err());
    c.observability.report_file = None;
    c.logging.access.output.targets = vec![LogTarget::Syslog {
        address: "127.0.0.1:514".parse().unwrap(),
        facility: 24,
        tag: "restai".into(),
    }];
    assert!(c.logging.validate(&c).is_err());
}
#[cfg(unix)]
#[test]
fn hard_link_and_symlink_aliases_cannot_corrupt_journals() {
    let d = Directory::new();
    let mut c = Config {
        logging: configured(&d),
        ..Default::default()
    };
    let journal = d.path("journal");
    std::fs::write(&journal, "money").unwrap();
    c.observability.report_file = Some(journal.clone());
    std::fs::hard_link(&journal, d.path("access.log.1")).unwrap();
    assert!(c.logging.validate(&c).is_err());
    std::fs::remove_file(d.path("access.log.1")).unwrap();
    std::os::unix::fs::symlink(&journal, d.path("access.log")).unwrap();
    assert!(c.logging.validate(&c).is_err());
}
#[cfg(unix)]
#[test]
fn symlink_parent_dotdot_alias_is_detected_before_files_exist() {
    let d = Directory::new();
    std::fs::create_dir_all(d.path("actual/child")).unwrap();
    std::os::unix::fs::symlink(d.path("actual/child"), d.path("link")).unwrap();
    let mut c = Config {
        logging: configured(&d),
        ..Default::default()
    };
    c.logging.access.output.targets = vec![target(d.path("link/../journal"))];
    c.observability.report_file = Some(d.path("actual/journal"));
    assert!(c.logging.validate(&c).is_err());
}
#[test]
fn size_rotation_preserves_records_and_limits_retention() {
    let d = Directory::new();
    let p = d.path("access.log");
    let mut w = file::RotatingFile::new(p.clone(), 6, 0, 2).unwrap();
    for line in [b"first\n", b"other\n", b"third\n", b"final\n"] {
        w.write(line).unwrap();
    }
    w.flush().unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "final\n");
    assert_eq!(
        std::fs::read_to_string(config::backup(&p, 1)).unwrap(),
        "third\n"
    );
    assert_eq!(
        std::fs::read_to_string(config::backup(&p, 2)).unwrap(),
        "other\n"
    );
    assert!(!config::backup(&p, 3).exists());
}
#[test]
fn oversized_records_are_not_split_and_keep_zero_discards_archives() {
    let d = Directory::new();
    let p = d.path("access.log");
    let mut w = file::RotatingFile::new(p.clone(), 1, 0, 0).unwrap();
    w.write(b"oversized\n").unwrap();
    w.flush().unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "oversized\n");
    w.write(b"new\n").unwrap();
    w.flush().unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "new\n");
    assert!(!config::backup(&p, 1).exists());
}
#[test]
fn elapsed_time_rotation() {
    let d = Directory::new();
    let p = d.path("access.log");
    let mut w = file::RotatingFile::new(p.clone(), 0, 1, 1).unwrap();
    w.write(b"before\n").unwrap();
    std::thread::sleep(Duration::from_millis(1050));
    w.write(b"after\n").unwrap();
    w.flush().unwrap();
    assert_eq!(
        std::fs::read_to_string(config::backup(&p, 1)).unwrap(),
        "before\n"
    );
    assert_eq!(std::fs::read_to_string(p).unwrap(), "after\n");
}
#[cfg(unix)]
#[test]
fn external_rename_and_copytruncate_are_detected() {
    let d = Directory::new();
    let p = d.path("access.log");
    let mut w = file::RotatingFile::new(p.clone(), 1000, 0, 2).unwrap();
    w.write(b"before\n").unwrap();
    w.flush().unwrap();
    std::fs::rename(&p, d.path("external")).unwrap();
    w.refresh().unwrap();
    w.write(b"after\n").unwrap();
    w.flush().unwrap();
    assert_eq!(
        std::fs::read_to_string(d.path("external")).unwrap(),
        "before\n"
    );
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "after\n");
    std::fs::write(&p, "").unwrap();
    w.refresh().unwrap();
    w.write(b"truncated\n").unwrap();
    w.flush().unwrap();
    assert_eq!(std::fs::read_to_string(p).unwrap(), "truncated\n");
}
#[tokio::test]
async fn access_logs_count_frames_redact_secrets_and_emit_once() {
    let d = Directory::new();
    let c = configured(&d);
    let bank = StateBank::default();
    let logs = Logs::prepare(&c, &bank).unwrap();
    let mut req = Request::post("/chat?api_key=secret")
        .header("authorization", "Bearer secret")
        .header("cookie", "secret")
        .body(Full::new(Bytes::from_static(b"payload")))
        .unwrap();
    req.extensions_mut().insert(crate::access::TransportPeer(
        "127.0.0.1:1234".parse().unwrap(),
    ));
    let log = logs.begin_request(&req, 42).unwrap();
    assert_eq!(
        log.request_body(req.into_body())
            .collect()
            .await
            .unwrap()
            .to_bytes(),
        "payload"
    );
    let response = log.response(Response::new(full(Bytes::from_static(b"hello"))));
    assert_eq!(response.headers()["x-request-id"], "42");
    let body = response.into_body().collect().await.unwrap();
    drop(body);
    assert!(logs.flush(Duration::from_secs(1)).await);
    let records = records(d.path("access.log"));
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r["request_id"], 42);
    assert_eq!(r["uri"], "/chat");
    assert_eq!(r["request_bytes"], 7);
    assert_eq!(r["body_bytes_sent"], 5);
    assert_eq!(r["phase"], "completed");
    assert_eq!(r["remote_addr"], "127.0.0.1");
    assert!(
        !std::fs::read_to_string(d.path("access.log"))
            .unwrap()
            .contains("secret")
    );
    assert!(records::empty(&d.path("error.log")));
}
mod records {
    pub fn empty(path: &std::path::Path) -> bool {
        std::fs::read(path).unwrap().is_empty()
    }
}
#[tokio::test]
async fn cancellation_empty_bodies_stream_errors_and_level_filtering() {
    let d = Directory::new();
    let c = configured(&d);
    let logs = Logs::prepare(&c, &StateBank::default()).unwrap();
    let request = Request::get("/sse").body(()).unwrap();
    drop(logs.begin_request(&request, 1).unwrap());
    drop(
        logs.begin_request(&request, 2)
            .unwrap()
            .response(Response::new(full(Bytes::new()))),
    );
    drop(
        logs.begin_request(&request, 3)
            .unwrap()
            .response(Response::new(full(Bytes::from_static(b"unread")))),
    );
    let body = frames(
        async_stream::try_stream! { yield Frame::data(crate::gateway::engine::body::Output::from(Bytes::from_static(b"data: a\n\n"))); Err(crate::Error::Timeout("test stream"))?; },
    );
    let response = logs
        .begin_request(&request, 4)
        .unwrap()
        .response(Response::new(body));
    assert!(response.into_body().collect().await.is_err());
    let response = logs.begin_request(&request, 5).unwrap().response(
        Response::builder()
            .status(503)
            .body(full(Bytes::new()))
            .unwrap(),
    );
    drop(response);
    logs.error(LogLevel::Info, "test", "filtered", None, None);
    logs.error(LogLevel::Error, "test", "logged", None, None);
    assert!(logs.flush(Duration::from_secs(1)).await);
    let a = records(d.path("access.log"));
    assert_eq!(a.len(), 5);
    assert_eq!(
        a.iter()
            .map(|r| r["phase"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["cancelled", "completed", "cancelled", "failed", "completed"]
    );
    assert_eq!(a[0]["status"], 499);
    let e = records(d.path("error.log"));
    assert_eq!(e.len(), 5);
    assert!(!e.iter().any(|r| r["message"] == "filtered"));
}
#[tokio::test]
async fn syslog_rfc5424_and_fanout() {
    let d = Directory::new();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_nonblocking(true).unwrap();
    let mut c = configured(&d);
    c.error.output.targets.push(LogTarget::Syslog {
        address: udp.local_addr().unwrap(),
        facility: 16,
        tag: "restai-test".into(),
    });
    let logs = Logs::prepare(&c, &StateBank::default()).unwrap();
    logs.error(
        LogLevel::Error,
        "test",
        "line\nwith\"quotes",
        Some(99),
        Some(502),
    );
    assert!(logs.flush(Duration::from_secs(1)).await);
    let mut buffer = [0; 20000];
    let n = udp.recv(&mut buffer).unwrap();
    let packet = std::str::from_utf8(&buffer[..n]).unwrap();
    assert!(packet.starts_with("<131>1 - - restai-test "));
    assert!(packet.contains("\\n"));
    let json: Value = serde_json::from_str(&packet[packet.find('{').unwrap()..]).unwrap();
    assert_eq!(json["request_id"], 99);
    assert_eq!(records(d.path("error.log"))[0], json);
}
#[tokio::test]
async fn workers_are_reused_and_live_rotation_changes_are_rejected() {
    let d = Directory::new();
    let c = configured(&d);
    let bank = StateBank::default();
    let a = Logs::prepare(&c, &bank).unwrap();
    let b = Logs::prepare(&c, &bank).unwrap();
    assert!(std::sync::Arc::ptr_eq(&a.access[0], &b.access[0]));
    let mut changed = c.clone();
    changed.access.output.queue_capacity += 1;
    assert!(Logs::prepare(&changed, &bank).is_err());
    changed = c.clone();
    changed.access.output.targets = vec![target(d.path("access.log.1"))];
    assert!(Logs::prepare(&changed, &bank).is_err());
    a.error(LogLevel::Error, "a", "first", None, None);
    b.error(LogLevel::Error, "b", "second", None, None);
    assert!(b.flush(Duration::from_secs(1)).await);
    assert_eq!(records(d.path("error.log")).len(), 2);
}
#[test]
fn text_escape_preserves_utf8_and_prevents_line_injection() {
    assert_eq!(escaped("你好\n\"\\"), "你好\\x0a\\x22\\x5c");
    assert_eq!(bounded("你好", 4), "你");
}

#[tokio::test]
async fn deferred_formats_are_frozen_per_record_across_shared_worker_reload() {
    let d = Directory::new();
    let config = configured(&d);
    let bank = StateBank::default();
    let old = Logs::prepare(&config, &bank).unwrap();
    let mut changed = config;
    changed.access.format = AccessFormat::Combined;
    changed.error.format = ErrorFormat::Text;
    let new = Logs::prepare(&changed, &bank).unwrap();
    assert!(Arc::ptr_eq(&old.access[0], &new.access[0]));
    assert!(Arc::ptr_eq(&old.error[0], &new.error[0]));
    let request = Request::get("/chat?secret=hidden").body(()).unwrap();
    drop(
        old.begin_request(&request, 41)
            .unwrap()
            .response(Response::new(full(Bytes::new()))),
    );
    drop(
        new.begin_request(&request, 42)
            .unwrap()
            .response(Response::new(full(Bytes::new()))),
    );
    old.error(LogLevel::Error, "old", "json", Some(41), Some(500));
    let mut target = "new\n\"".to_owned();
    let mut message = "line\n\"\\你好".to_owned();
    new.error(LogLevel::Error, &target, &message, Some(42), Some(501));
    target.clear();
    message.clear();
    assert!(new.flush(Duration::from_secs(1)).await);
    let access = std::fs::read_to_string(d.path("access.log")).unwrap();
    let lines: Vec<_> = access.lines().collect();
    assert_eq!(lines.len(), 2);
    let first: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(first["request_id"], 41);
    assert_eq!(first["protocol"], "HTTP/1.1");
    assert!(lines[1].contains("\"GET /chat HTTP/1.1\" 200 0"));
    assert!(lines[1].contains("request_id=42"));
    assert!(!access.contains("secret"));
    let error = std::fs::read_to_string(d.path("error.log")).unwrap();
    let lines: Vec<_> = error.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        serde_json::from_str::<Value>(lines[0]).unwrap()["message"],
        "json"
    );
    assert!(lines[1].contains("new\\x0a\\x22: line\\x0a\\x22\\x5c你好"));
    assert!(lines[1].ends_with("request_id=42 status=501"));
}
#[tokio::test]
async fn producer_copies_bounded_error_fields_but_does_not_encode_trace_ids() {
    let d = Directory::new();
    let mut config = configured(&d);
    if let LogTarget::File { max_bytes, .. } = &mut config.error.output.targets[0] {
        *max_bytes = 1024 * 1024 * 1024;
    }
    let logs = Logs::prepare(&config, &StateBank::default()).unwrap();
    let trace = crate::telemetry::TraceContext {
        trace_id: [0xab; 16],
        span_id: [0xcd; 8],
        parent_span_id: None,
        sampled: true,
    };
    let run = || {
        logs.error_context(
            LogLevel::Error,
            "test",
            "snapshot",
            Some(7),
            Some(500),
            Some(trace),
        )
    };
    run();
    let allocations = allocation_counter::measure(|| {
        for _ in 0..1000 {
            run();
        }
    });
    // Two bounded field copies; a single sink moves its record into the queue
    // without an Arc allocation or frontend JSON/hex encoding.
    assert_eq!(allocations.count_total, 2000);
    assert!(logs.flush(Duration::from_secs(2)).await);
    let errors = records(d.path("error.log"));
    assert_eq!(errors.len(), 1001);
    assert_eq!(errors[0]["trace_id"], "ab".repeat(16));
    assert_eq!(errors[0]["span_id"], "cd".repeat(8));
}

#[tokio::test(flavor = "current_thread")]
async fn access_and_report_share_origin_but_keep_their_own_terminal_clock() {
    let d = Directory::new();
    let logs = Logs::prepare(&configured(&d), &StateBank::default()).unwrap();
    let request = Request::new(Full::new(Bytes::new()));
    let log = logs.begin_request(&request, 901).unwrap();
    let origin = log.state().origin().unwrap();
    let report = crate::telemetry::Observation::new_at(
        901,
        "/test".into(),
        None,
        None,
        0,
        None,
        false,
        Some(origin),
    );
    assert_eq!(
        report.report.started_unix_nanos / 1_000_000,
        origin
            .1
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    );
    drop(report);
    tokio::time::sleep(Duration::from_millis(2)).await;
    drop(log);
    assert!(logs.flush(Duration::from_secs(2)).await);
    let access = records(d.path("access.log"));
    assert_eq!(
        access[0]["time_unix_ms"].as_u64().unwrap(),
        origin
            .1
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    );
    assert!(access[0]["request_time"].as_f64().unwrap() >= 0.002);
}
