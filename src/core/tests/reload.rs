#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
//! Exercise the actual binary and control command; no external APIs or keys.
use bytes::Bytes;
use futures_util::StreamExt;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    body::{Frame, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    fs,
    net::{SocketAddr, TcpListener as StdListener},
    path::PathBuf,
    process::{Child, Command, Output},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const BINARY: &str = env!("CARGO_BIN_EXE_restai");
const WAIT: Duration = Duration::from_secs(10);
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Instance {
    directory: PathBuf,
    address: SocketAddr,
    child: Option<Child>,
}
impl Instance {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "restai-reload-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&directory).unwrap();
        let listener = StdListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        Self {
            directory,
            address,
            child: None,
        }
    }
    fn config(&self, upstream: SocketAddr, model: &str) -> String {
        format!(
            r#"listen = "{}"
workers = 2
max_connections = 32
max_inflight = 2
shutdown_timeout_secs = 1
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "http://{upstream}/upstream"
upstream_model = "{model}"
"#,
            self.address
        )
    }
    fn write(&self, config: &str) {
        // Simulate editors that publish via atomic replacement.
        let temporary = self.directory.join("next.toml");
        fs::write(&temporary, config).unwrap();
        fs::rename(temporary, self.directory.join("restai.toml")).unwrap();
    }
    fn command(&self) -> Command {
        let mut command = Command::new(BINARY);
        command
            .current_dir(&self.directory)
            .env_remove("RESTAI_RELOAD_TEST_KEY_A")
            .env_remove("RESTAI_RELOAD_TEST_KEY_B")
            .env_remove("RESTAI_RELOAD_TEST_MISSING_KEY");
        command
    }
    async fn start(&mut self) {
        self.start_with(&[]).await;
    }
    async fn start_with(&mut self, args: &[&str]) {
        let log = fs::File::create(self.directory.join("server.log")).unwrap();
        self.child = Some(
            self.command()
                .args(args)
                .env("RESTAI_RELOAD_TEST_KEY_A", "gateway-key-a")
                .env("RESTAI_RELOAD_TEST_KEY_B", "gateway-key-b")
                .env("RESTAI_RELOAD_TEST_METRICS", "gateway-key-a")
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        let client = client();
        timeout(WAIT, async {
            loop {
                if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                    panic!(
                        "gateway exited: {status}: {}",
                        fs::read_to_string(self.directory.join("server.log")).unwrap()
                    );
                }
                if client
                    .get(format!("http://{}/healthz", self.address))
                    .send()
                    .await
                    .is_ok()
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn reload(&self) -> Output {
        let mut command = self.command();
        command.args(["-s", "reload"]);
        timeout(
            WAIT,
            tokio::task::spawn_blocking(move || command.output().unwrap()),
        )
        .await
        .unwrap()
        .unwrap()
    }
    async fn reload_ok(&self) {
        let output = self.reload().await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("configuration reloaded"));
    }
    async fn reload_error(&self, expected: &str) {
        let output = self.reload().await;
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{error}");
        assert!(error.contains("previous configuration retained"), "{error}");
    }
    async fn request(&self, client: &reqwest::Client, stream: bool) -> reqwest::Response {
        client
            .post(format!("http://{}/v1/chat/completions", self.address))
            .json(&json!({"model":"client-model", "messages":[], "stream": stream}))
            .send()
            .await
            .unwrap()
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            // Test cleanup, not evidence of graceful shutdown (covered in runtime tests).
            let _ = child.kill();
            let _ = child.wait();
        }
        if std::thread::panicking() {
            eprintln!(
                "gateway log: {}",
                fs::read_to_string(self.directory.join("server.log")).unwrap_or_default()
            );
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap()
}
type Body = UnsyncBoxBody<Bytes, Infallible>;
struct Upstream {
    address: SocketAddr,
    release: Arc<Semaphore>,
    accepts: Arc<AtomicU64>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}
impl Drop for Upstream {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
    }
}
async fn upstream() -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicU64::new(0));
    let count = accepts.clone();
    let release = Arc::new(Semaphore::new(0));
    let gate = release.clone();
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _ = stopping.cancelled() => break,
                Some(_) = connections.join_next(), if !connections.is_empty() => {},
                accepted = listener.accept() => {
                    let (socket, _) = accepted.unwrap();
                    count.fetch_add(1, Ordering::SeqCst);
                    let gate = gate.clone();
                    connections.spawn(async move {
                        let service = service_fn(move |request: Request<Incoming>| {
                            let gate = gate.clone();
                            async move {
                                let upstream_host = request.headers().get("host")
                                    .map(|v| v.to_str().unwrap().to_owned());
                                let authorization = request.headers().get("authorization")
                                    .map(|v| v.to_str().unwrap().to_owned());
                                let data = request.into_body().collect().await.unwrap().to_bytes();
                                let value: Value = serde_json::from_slice(&data).unwrap();
                                let model = value["model"].as_str().unwrap().to_owned();
                                let response = if value["stream"] == true {
                                    let output = async_stream::stream! {
                                        yield Ok::<_, Infallible>(Frame::data(Bytes::from(format!("data: {{\"model\":\"{model}\"}}\n\n"))));
                                        gate.acquire().await.unwrap().forget();
                                        yield Ok(Frame::data(Bytes::from(format!("data: {{\"model\":\"{model}\"}}\n\ndata: [DONE]\n\n"))));
                                    };
                                    Response::builder().header("content-type", "text/event-stream")
                                        .body(StreamBody::new(output).boxed_unsync()).unwrap()
                                } else {
                                    let bytes = serde_json::to_vec(&json!({"model":model,"authorization":authorization,"upstream_host":upstream_host})).unwrap();
                                    let body: Body = Full::new(Bytes::from(bytes)).boxed_unsync();
                                    Response::builder().header("content-type", "application/json").body(body).unwrap()
                                };
                                Ok::<_, Infallible>(response)
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(socket), service).await;
                    });
                }
            }
        }
    });
    Upstream {
        address,
        release,
        accepts,
        stop,
        task,
    }
}
struct KeepAlive(BufReader<TcpStream>);
impl KeepAlive {
    async fn connect(address: SocketAddr) -> Self {
        Self(BufReader::new(TcpStream::connect(address).await.unwrap()))
    }
    async fn model(&mut self) -> String {
        timeout(WAIT, self.read_model()).await.unwrap()
    }
    async fn read_model(&mut self) -> String {
        let body = r#"{"model":"client-model","messages":[],"stream":false}"#;
        self.0.get_mut().write_all(format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len(),
        ).as_bytes()).await.unwrap();
        let mut status = String::new();
        self.0.read_line(&mut status).await.unwrap();
        assert!(status.contains("200"), "{status}");
        let mut size = None;
        loop {
            let mut line = String::new();
            assert_ne!(self.0.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                size = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut bytes = vec![0; size.expect("JSON responses must have a content length")];
        self.0.read_exact(&mut bytes).await.unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["model"]
            .as_str()
            .unwrap()
            .into()
    }
}

#[tokio::test]
async fn default_path_reload_updates_keepalive_preserves_sse_and_global_admission() {
    timeout(Duration::from_secs(30), async {
        let upstream = upstream().await;
        let mut instance = Instance::new();
        let original = instance.config(upstream.address, "old-model");
        instance.write(&original);
        instance.start().await;
        let pid = instance.child.as_ref().unwrap().id();
        let mut connection = KeepAlive::connect(instance.address).await;
        assert_eq!(connection.model().await, "old-model");
        let http = client();
        let mut old = instance.request(&http, true).await.bytes_stream();
        let first = old.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("old-model"));
        instance.write(&original.replace("old-model", "new-model"));
        instance.reload_ok().await;
        assert_eq!(instance.child.as_ref().unwrap().id(), pid);
        assert_eq!(connection.model().await, "new-model");
        let mut new = instance.request(&http, true).await.bytes_stream();
        let first = new.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("new-model"));
        // One stream in each generation must still exhaust the SAME limit of two.
        assert_eq!(
            instance.request(&http, false).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        upstream.release.add_permits(2);
        for (stream, model) in [(&mut old, "old-model"), (&mut new, "new-model")] {
            let mut output = String::new();
            while let Some(bytes) = stream.next().await {
                output.push_str(&String::from_utf8_lossy(&bytes.unwrap()));
            }
            assert!(output.contains(model), "{output}");
            assert!(output.contains("[DONE]"), "{output}");
        }
        assert_eq!(connection.model().await, "new-model");
        for bad in [
            "workers = ".to_string(),
            original
                .replace("old-model", "rejected")
                .replace("workers = 2", "workers = 3"),
            original.replace("max_connections = 32", "max_connections = 33"),
            original.replace("max_inflight = 2", "max_inflight = 3"),
            format!("max_reading = 1\n{original}"),
            format!("max_buffered_body_bytes = 64\n{original}"),
            original.replace(&instance.address.to_string(), "127.0.0.1:0"),
            format!("{original}api_key_env = \"RESTAI_RELOAD_TEST_MISSING_KEY\"\n"),
            original.replace(
                "upstream_protocol = \"openai\"",
                "upstream_protocol = \"missing\"",
            ),
        ] {
            instance.write(&bad);
            instance
                .reload_error("previous configuration retained")
                .await;
            assert_eq!(connection.model().await, "new-model");
        }
        fs::remove_file(instance.directory.join("restai.toml")).unwrap();
        instance
            .reload_error("previous configuration retained")
            .await;
        instance.write(&original.replace("old-model", "recovered"));
        instance.reload_ok().await;
        assert_eq!(connection.model().await, "recovered");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reload_reads_secrets_in_server_not_control_client() {
    let upstream = upstream().await;
    let mut instance = Instance::new();
    let original = format!(
        "gateway_api_key_env = \"RESTAI_RELOAD_TEST_KEY_A\"\n{}api_key_env = \"RESTAI_RELOAD_TEST_KEY_A\"\n",
        instance.config(upstream.address, "auth-model")
    );
    instance.write(&original);
    instance.start().await;
    let http = client();
    let url = format!("http://{}/v1/chat/completions", instance.address);
    let request = json!({"model":"client-model", "messages":[]});
    let response = http
        .post(&url)
        .bearer_auth("gateway-key-a")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["authorization"],
        "Bearer gateway-key-a"
    );
    instance.write(&original.replace("KEY_A", "KEY_B"));
    instance.reload_ok().await;
    assert_eq!(
        http.post(&url)
            .bearer_auth("gateway-key-a")
            .json(&request)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let response = http
        .post(&url)
        .bearer_auth("gateway-key-b")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["authorization"],
        "Bearer gateway-key-b"
    );
}

#[cfg(feature = "javascript")]
#[tokio::test]
async fn reload_reinstalls_javascript_and_rolls_back_invalid_exports() {
    let upstream = upstream().await;
    let mut instance = Instance::new();
    let base = instance
        .config(upstream.address, "unused")
        .replace("upstream_model = \"unused\"\n", "");
    let (global, route) = base.split_once("[[routes]]").unwrap();
    let config = format!(
        "{global}[[javascript]]\nname = \"rewrite\"\npath = \"rewrite.js\"\nfilter = true\n[[routes]]{route}filters = [\"rewrite\"]\n"
    );
    let script = instance.directory.join("rewrite.js");
    fs::write(
        &script,
        "export const hooks={on_request(value){value.model='script-a';return value;}};",
    )
    .unwrap();
    instance.write(&config);
    instance.start().await;
    let mut connection = KeepAlive::connect(instance.address).await;
    assert_eq!(connection.model().await, "script-a");
    fs::write(
        &script,
        "export const hooks={on_request(value){value.model='script-b';return value;}};",
    )
    .unwrap();
    instance.reload_ok().await;
    assert_eq!(connection.model().await, "script-b");
    fs::write(
        &script,
        "throw new Error('bad script'); export const hooks={};",
    )
    .unwrap();
    instance
        .reload_error("previous configuration retained")
        .await;
    assert_eq!(connection.model().await, "script-b");
}

#[tokio::test]
async fn reload_without_running_instance_fails_without_starting_server() {
    let instance = Instance::new();
    let output = instance.reload().await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no running instance found"));
    assert!(!instance.directory.join("restai.toml.control.json").exists());
}

#[tokio::test]
async fn explicit_path_reloads_from_another_working_directory() {
    let upstream = upstream().await;
    let mut instance = Instance::new();
    let config = instance.config(upstream.address, "explicit-a");
    let path = instance.directory.join("custom.toml");
    fs::write(&path, &config).unwrap();
    instance.start_with(&["-c", "custom.toml"]).await;
    let mut connection = KeepAlive::connect(instance.address).await;
    assert_eq!(connection.model().await, "explicit-a");
    fs::write(&path, config.replace("explicit-a", "explicit-b")).unwrap();
    let output = tokio::task::spawn_blocking(move || {
        Command::new(BINARY)
            .current_dir(std::env::temp_dir())
            .args(["-c", path.to_str().unwrap(), "-s", "reload"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(connection.model().await, "explicit-b");
}

#[test]
fn default_check_needs_neither_secrets_nor_control_file() {
    let instance = Instance::new();
    instance.write(&format!(
        "{}api_key_env = \"RESTAI_RELOAD_TEST_MISSING_KEY\"\n",
        instance.config("127.0.0.1:9".parse().unwrap(), "unused")
    ));
    let output = instance.command().arg("-t").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("configuration is valid"));
    assert!(!instance.directory.join("restai.toml.control.json").exists());
}

#[tokio::test]
async fn reload_replaces_routes_upstreams_and_request_limits() {
    let original_upstream = upstream().await;
    let next_upstream = upstream().await;
    let mut instance = Instance::new();
    instance.write(&instance.config(original_upstream.address, "route-a"));
    instance.start().await;
    let http = client();
    let before: Value = instance.request(&http, false).await.json().await.unwrap();
    assert_eq!(
        before["upstream_host"],
        original_upstream.address.to_string()
    );
    let config = instance
        .config(next_upstream.address, "route-b")
        .replace("/v1/chat/completions", "/new-route");
    instance.write(&format!("max_request_bytes = 128\n{config}"));
    instance.reload_ok().await;
    assert_eq!(
        instance.request(&http, false).await.status(),
        StatusCode::NOT_FOUND
    );
    let url = format!("http://{}/new-route", instance.address);
    let response = http
        .post(&url)
        .json(&json!({"model":"client", "messages":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let after: Value = response.json().await.unwrap();
    assert_eq!(after["model"], "route-b");
    assert_eq!(after["upstream_host"], next_upstream.address.to_string());
    assert_eq!(
        http.post(&url)
            .json(&json!({"model":"client", "messages":[], "extra":"x".repeat(256)}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn reload_reuses_worker_transport_until_connect_settings_change() {
    let upstream = upstream().await;
    let mut instance = Instance::new();
    let original = instance.config(upstream.address, "pool-model");
    instance.write(&original);
    instance.start().await;
    let mut connection = KeepAlive::connect(instance.address).await;
    assert_eq!(connection.model().await, "pool-model");
    instance.reload_ok().await;
    assert_eq!(connection.model().await, "pool-model");
    let changed = original.replace("pool-model", "next-model");
    instance.write(&changed);
    instance.reload_ok().await;
    assert_eq!(connection.model().await, "next-model");
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 1);
    instance.write(&format!("connect_timeout_secs=3\n{changed}"));
    instance.reload_ok().await;
    assert_eq!(connection.model().await, "next-model");
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unread_log_pipe_does_not_stall_the_binary() {
    let upstream = upstream().await;
    let mut instance = Instance::new();
    instance.write(
        &instance
            .config(upstream.address, "logging-model")
            .replace("workers = 2", "workers = 1"),
    );
    instance.child = Some(
        instance
            .command()
            .env("RUST_LOG", "restai=info")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let http = client();
    timeout(WAIT, async {
        loop {
            if http
                .get(format!("http://{}/healthz", instance.address))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    timeout(Duration::from_secs(30), async {
        for _ in 0..2000 {
            let response = instance.request(&http, false).await;
            assert_eq!(response.status(), StatusCode::OK);
            response.bytes().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        http.get(format!("http://{}/healthz", instance.address))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    #[cfg(unix)]
    {
        let pid = instance.child.as_ref().unwrap().id().to_string();
        assert!(
            Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap()
                .success()
        );
        timeout(Duration::from_secs(3), async {
            loop {
                if let Some(status) = instance.child.as_mut().unwrap().try_wait().unwrap() {
                    assert!(status.success(), "graceful shutdown failed: {status}");
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("blocked log sink must not deadlock process-exit stdout flushing");
        instance.child.take();
    }
}

#[tokio::test]
async fn failed_multiworker_reload_does_not_commit_new_routing_policies() {
    let upstream = upstream().await;
    let mut instance = Instance::new();
    let base = format!(
        "gateway_api_key_env = \"RESTAI_RELOAD_TEST_KEY_A\"\n{}",
        instance.config(upstream.address, "old-model")
    );
    instance.write(&base);
    instance.start().await;
    let routing = |requests: u64| {
        format!(
            r#"
[[routing.deployments]]
id = "unpublished"
protocol = "openai"
url = "http://{}/upstream"
model = "new-model"
rate = {{ requests = {requests}, period_ms = 60000 }}
[[routing.models]]
path = "/v1/chat/completions"
model = "client-model"
deployments = ["unpublished"]
"#,
            upstream.address
        )
    };
    instance.write(&format!(
        "{base}{}{}",
        routing(1),
        r#"
[observability]
enabled = true
metrics_path = "/metrics"
metrics_key_env = "RESTAI_RELOAD_TEST_METRICS"
"#
    ));
    instance
        .reload_error("metrics credentials cannot equal gateway credentials")
        .await;
    instance.write(&format!("{base}{}", routing(2)));
    instance.reload_ok().await;
    instance.write(&format!("{base}{}", routing(3)));
    instance
        .reload_error("deployment rate changes require a new instance")
        .await;
}

#[test]
fn public_listener_check_rejects_implicit_anonymous_access() {
    let instance = Instance::new();
    let base = instance
        .config("127.0.0.1:9".parse().unwrap(), "unused")
        .replacen(
            &format!("listen = \"{}\"", instance.address),
            "listen = \"0.0.0.0:8080\"",
            1,
        );
    instance.write(&base);
    let rejected = instance.command().arg("--check").output().unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("allow_unauthenticated"));
    instance.write(&format!("allow_unauthenticated = true\n{base}"));
    let accepted = instance.command().arg("--check").output().unwrap();
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
}

#[tokio::test]
async fn provider_shorthand_and_model_discovery_reload_together_over_real_http() {
    let upstream = upstream().await;
    let mut instance = Instance::new();
    let initial = format!(
        r#"
listen = "{}"
workers = 2
shutdown_timeout_secs = 1
gateway_api_key_env = "RESTAI_RELOAD_TEST_KEY_A"
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
models = ["provider/model-a", "provider/model-b"]
[[providers]]
name = "provider"
upstream_protocol = "openai"
upstream_url = "http://{}/upstream"
api_key_env = "RESTAI_RELOAD_TEST_KEY_B"
"#,
        instance.address, upstream.address
    );
    instance.write(&initial);
    // --check uses the same normalized file path but never requires credentials.
    let checked = instance.command().arg("--check").output().unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    instance.start().await;
    let http = client();
    let catalog = format!("http://{}/v1/models", instance.address);
    assert_eq!(
        http.get(&catalog).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let r = http
        .get(&catalog)
        .bearer_auth("gateway-key-a")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["data"].as_array().unwrap().len(), 2);
    assert_eq!(v["data"][0]["id"], "provider/model-a");
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 0);
    let response = http
        .post(format!("http://{}/v1/chat/completions", instance.address))
        .bearer_auth("gateway-key-a")
        .json(&json!({"model":"provider/model-b","messages":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let v: Value = response.json().await.unwrap();
    assert_eq!(v["model"], "model-b");
    assert_eq!(v["authorization"], "Bearer gateway-key-b");
    instance.write(&initial.replace("provider/model-b", "provider/model-c"));
    instance.reload_ok().await;
    let v: Value = http
        .get(&catalog)
        .bearer_auth("gateway-key-a")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["data"][1]["id"], "provider/model-c");
    instance.write(&initial.replace("provider/model-b", "missing/model-d"));
    instance.reload_error("unknown provider").await;
    let v: Value = http
        .get(&catalog)
        .bearer_auth("gateway-key-a")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["data"][1]["id"], "provider/model-c");
}

#[cfg(feature = "local-tokenizers")]
#[tokio::test]
async fn tokenizer_count_http_reload_reloads_artifact_contents_and_bad_files_roll_back() {
    let mut instance = Instance::new();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../embed/tests/fixtures/tokenizers/tiny");
    fs::copy(
        fixture.join("tokenizer.json"),
        instance.directory.join("tokenizer.json"),
    )
    .unwrap();
    fs::copy(
        fixture.join("tokenizer_config.json"),
        instance.directory.join("tokenizer_config.json"),
    )
    .unwrap();
    let config = format!(
        r#"
listen="{}"
workers=2
shutdown_timeout_secs=1
gateway_api_key_env="RESTAI_RELOAD_TEST_KEY_A"
[[providers]]
name="local"
upstream_protocol="openai"
upstream_url="http://127.0.0.1:1/v1/chat/completions"
[[routes]]
path="/v1/chat/completions"
client_protocol="openai"
models=["local/actual"]
[[token_counting.tokenizers]]
id="tiny"
path="tokenizer.json"
models=["local/actual"]
"#,
        instance.address
    );
    instance.write(&config);
    let checked = instance.command().arg("--check").output().unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    instance.start().await;
    let http = client();
    let url = format!(
        "http://{}/v1/chat/completions/count_tokens",
        instance.address
    );
    let request =
        json!({"model":"local/actual","messages":[{"role":"user","content":"hello world"}]});
    let response = http
        .post(&url)
        .bearer_auth("gateway-key-a")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["x-restai-token-count-source"],
        "local-tokenizer"
    );
    assert_eq!(response.json::<Value>().await.unwrap()["input_tokens"], 4);
    fs::write(instance.directory.join("tokenizer_config.json"),r#"{"chat_template":"{% for m in messages %}{{m.role}} {{m.content}} {% endfor %}assistant hello"}"#).unwrap();
    instance.reload_ok().await;
    assert_eq!(
        http.post(&url)
            .bearer_auth("gateway-key-a")
            .json(&request)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["input_tokens"],
        5
    );
    fs::write(
        instance.directory.join("tokenizer.json"),
        "invalid tokenizer",
    )
    .unwrap();
    instance
        .reload_error("invalid Hugging Face tokenizer")
        .await;
    assert_eq!(
        http.post(&url)
            .bearer_auth("gateway-key-a")
            .json(&request)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["input_tokens"],
        5
    );
    let checked = instance.command().arg("--check").output().unwrap();
    assert!(!checked.status.success());
}
