#![cfg(feature = "protocol-openai")]
//! Real CLI logging with two network workers, independent RUST_LOG filtering,
//! configuration-relative paths and transactional live reload.
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};
static NEXT: AtomicU64 = AtomicU64::new(0);
const BINARY: &str = env!("CARGO_BIN_EXE_restai");
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "restai-cli-log-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn config(address: std::net::SocketAddr, format: &str, level: &str) -> String {
    format!(
        r#"listen = "{address}"
workers = 2
[[routes]]
path = "/chat"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "http://127.0.0.1:1/unavailable"
[logging.access]
enabled = true
format = "{format}"
[logging.access.output]
flush_interval_ms = 5
[[logging.access.output.targets]]
type = "file"
path = "logs/access.log"
max_bytes = 100000
interval_secs = 0
keep = 2
[logging.error]
enabled = true
level = "{level}"
[logging.error.output]
flush_interval_ms = 5
[[logging.error.output.targets]]
type = "file"
path = "logs/error.log"
max_bytes = 100000
interval_secs = 0
keep = 2
"#
    )
}
async fn until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}
fn records(d: &Directory, name: &str) -> Vec<Value> {
    fs::read_to_string(d.path(name))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
#[tokio::test]
async fn cli_logs_local_endpoints_errors_and_reload_without_exposing_secrets() {
    let d = Directory::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let path = d.path("restai.toml");
    fs::write(&path, config(address, "json", "info")).unwrap();
    let checked = Command::new(BINARY)
        .args(["-c", path.to_str().unwrap(), "--check"])
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    assert!(!d.path("logs").exists());
    let mut child = Process(
        Command::new(BINARY)
            .args(["-c", path.to_str().unwrap()])
            .env("RUST_LOG", "off")
            .current_dir(std::env::temp_dir())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    until(|| {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "gateway exited at startup"
        );
        d.path("restai.toml.control.json").exists()
    })
    .await;
    let client = reqwest::Client::new();
    let base = format!("http://{address}");
    let response = client
        .get(format!("{base}/healthz?key=TOPSECRET"))
        .header("authorization", "Bearer TOPSECRET")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    drop(response.bytes().await.unwrap());
    assert_eq!(
        client
            .get(format!("{base}/readyz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let response = client
        .get(format!("{base}/missing?key=TOPSECRET"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    drop(response.bytes().await.unwrap());
    until(|| records(&d, "logs/access.log").len() >= 3).await;
    until(|| {
        records(&d, "logs/error.log").iter().any(|r| {
            r["message"]
                .as_str()
                .is_some_and(|s| s.contains("restai starting"))
        })
    })
    .await;
    let a = records(&d, "logs/access.log");
    let health = a.iter().find(|r| r["request_id"] == id).unwrap();
    assert_eq!(health["uri"], "/healthz");
    assert_eq!(health["phase"], "completed");
    let raw = fs::read_to_string(d.path("logs/access.log")).unwrap();
    assert!(!raw.contains("TOPSECRET"));
    fs::write(&path, config(address, "combined", "warn")).unwrap();
    let reload_path = path.clone();
    let reload = tokio::task::spawn_blocking(move || {
        Command::new(BINARY)
            .args(["-c", reload_path.to_str().unwrap(), "-s", "reload"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        reload.status.success(),
        "{}",
        String::from_utf8_lossy(&reload.stderr)
    );
    drop(
        client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    );
    until(|| {
        fs::read_to_string(d.path("logs/access.log"))
            .unwrap()
            .lines()
            .any(|l| l.contains("request_time=") && l.contains("phase=completed"))
    })
    .await;
    // An invalid log sink is rejected; the accepted combined generation stays live.
    let invalid = config(address, "json", "warn")
        .replace("path = \"logs/error.log\"", "path = \"logs/access.log\"");
    fs::write(&path, invalid).unwrap();
    let reload_path = path.clone();
    let reload = tokio::task::spawn_blocking(move || {
        Command::new(BINARY)
            .args(["-c", reload_path.to_str().unwrap(), "-s", "reload"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(!reload.status.success());
    assert_eq!(
        client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}
