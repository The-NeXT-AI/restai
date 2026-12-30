#![cfg(feature = "protocol-openai")]

use bytes::Bytes;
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
    process::{Child, Command},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};

const CHAT: &str = "/v1/chat/completions";
const PEER_CHAT: &str = "/_restai/federation/v1/chat/completions";
const CATALOG: &str = "/_restai/federation/v1/catalog";
const WAIT: Duration = Duration::from_secs(12);
#[path = "federation/provider_groups.rs"]
mod provider_groups;
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Gateway {
    directory: PathBuf,
    address: SocketAddr,
    child: Option<Child>,
}
impl Gateway {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "restai-peer-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let address = StdListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        Self {
            directory,
            address,
            child: None,
        }
    }
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }
    fn config(&self, node: &str) -> String {
        format!(
            r#"listen = "{}"
workers = 2
gateway_api_key_env = "TEST_CLIENT"
upstream_header_timeout_secs = 2

[federation]
node_id = "{node}"
catalog_poll_secs = 1
catalog_max_stale_secs = 3
"#,
            self.address
        )
    }
    fn write(&self, config: &str) {
        let staging = self.directory.join("next.toml");
        fs::write(&staging, config).unwrap();
        fs::rename(staging, self.directory.join("restai.toml")).unwrap();
    }
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_restai"));
        command
            .current_dir(&self.directory)
            .env("RUST_LOG", "restai_gateway_runtime::gateway::engine=info")
            .env("TEST_CLIENT", "public-client-key")
            .env("TEST_UPSTREAM", "upstream-key")
            .env("TEST_A_TO_B", "peer-a-to-b")
            .env("TEST_TUNNEL", "test-only-tunnel-token")
            .env("TEST_PROXY_PASSWORD", "proxy-test-password")
            .env("TEST_B_TO_A", "peer-b-to-a")
            .env("TEST_A_TO_C", "peer-a-to-c")
            .env("TEST_PEPPER", "federation-test-only-pepper-32-bytes")
            .env("TEST_SERVICE_SECRET", "a".repeat(64))
            .env("TEST_RESTRICTED_SECRET", "b".repeat(64))
            .env("TEST_SERVICE_KEY", format!("7.{}", "a".repeat(64)));
        command
    }
    async fn start(&mut self, client: &reqwest::Client) {
        let log = fs::File::create(self.directory.join("server.log")).unwrap();
        self.child = Some(
            self.command()
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        timeout(WAIT, async {
            loop {
                assert!(self.child.as_mut().unwrap().try_wait().unwrap().is_none());
                if client
                    .get(self.url("/healthz"))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn reload(&self) {
        let mut command = self.command();
        let result =
            tokio::task::spawn_blocking(move || command.args(["-s", "reload"]).output().unwrap())
                .await
                .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop();
        if std::thread::panicking() {
            eprintln!(
                "{}: {}",
                self.address,
                fs::read_to_string(self.directory.join("server.log")).unwrap_or_default()
            );
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}

const ERROR_STREAM: &str =
    "data: {\"error\":{\"message\":\"test-private-detail\"}}\n\ndata: [DONE]\n\n";

struct Upstream {
    address: SocketAddr,
    fail_primary: Arc<AtomicBool>,
    release: Arc<Semaphore>,
    requests: Arc<AtomicU64>,
    task: JoinHandle<()>,
}
impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn upstream() -> Upstream {
    type Body = UnsyncBoxBody<Bytes, Infallible>;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fail_primary = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Semaphore::new(0));
    let requests = Arc::new(AtomicU64::new(0));
    let count = requests.clone();
    let (failure, gate) = (fail_primary.clone(), release.clone());
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = connections.join_next(), if !connections.is_empty() => {},
                accepted = listener.accept() => {
                    let (socket, _) = accepted.unwrap();
                    let (failure, gate, count) = (failure.clone(), gate.clone(), count.clone());
                    connections.spawn(async move {
                        let service = service_fn(move |request: Request<Incoming>| {
                            let (failure, gate, count) = (failure.clone(), gate.clone(), count.clone());
                            async move {
                                count.fetch_add(1, Ordering::Relaxed);
                                let auth = request.headers().get("authorization")
                                    .map(|h| h.to_str().unwrap().to_owned());
                                let data = request.into_body().collect().await.unwrap().to_bytes();
                                let request: Value = serde_json::from_slice(&data).unwrap();
                                let model = request["model"].as_str().unwrap().to_owned();
                                let response = if model == "b-primary" && failure.load(Ordering::Relaxed) {
                                    Response::builder().status(StatusCode::SERVICE_UNAVAILABLE)
                                        .body(Full::new(Bytes::new()).boxed_unsync()).unwrap()
                                } else if request["stream"] == true && request["user"] == "simulate-error" {
                                    Response::builder().header("content-type", "text/event-stream")
                                        .body(Full::new(Bytes::from_static(ERROR_STREAM.as_bytes())).boxed_unsync()).unwrap()
                                } else if let Some(options) = request.get("chat_template_kwargs") {
                                    let content = json!({
                                        "model": model,
                                        "options": options,
                                        "context_management": request["context_management"],
                                    }).to_string();
                                    if request["stream"] == true {
                                        let chunk = json!({
                                            "id": "chatcmpl-policy", "object": "chat.completion.chunk",
                                            "model": model,
                                            "choices": [{"index": 0, "delta": {"role": "assistant", "content": content},
                                                "finish_reason": "stop"}],
                                        });
                                        Response::builder().header("content-type", "text/event-stream")
                                            .body(Full::new(Bytes::from(format!("data: {chunk}\n\ndata: [DONE]\n\n")))
                                                .boxed_unsync()).unwrap()
                                    } else {
                                        let completion = json!({
                                            "id": "chatcmpl-policy", "object": "chat.completion", "model": model,
                                            "choices": [{"index": 0, "message": {"role": "assistant", "content": content},
                                                "finish_reason": "stop"}],
                                        });
                                        Response::builder().header("content-type", "application/json")
                                            .body(Full::new(Bytes::from(completion.to_string())).boxed_unsync()).unwrap()
                                    }
                                } else if request["stream"] == true {
                                    let stream = async_stream::stream! {
                                        yield Ok::<_, Infallible>(Frame::data(Bytes::from(format!(
                                            "data: {{\"model\":\"{model}\"}}\n\n"
                                        ))));
                                        gate.acquire().await.unwrap().forget();
                                        yield Ok(Frame::data(Bytes::from_static(b"data: [DONE]\n\n")));
                                    };
                                    Response::builder().header("content-type", "text/event-stream")
                                        .body(StreamBody::new(stream).boxed_unsync()).unwrap()
                                } else {
                                    let mut response = json!({"model":model,"auth":auth});
                                    if request["user"] == "large-response" {
                                        response["content"] = Value::String("x".repeat(128 * 1024));
                                    }
                                    if let Some(options) = request.get("prompt_cache_options") {
                                        response["prompt_cache_options"] = options.clone();
                                        response["input"] = request["input"].clone();
                                    }
                                    let body: Body = Full::new(Bytes::from(
                                        serde_json::to_vec(&response).unwrap()
                                    )).boxed_unsync();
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
        fail_primary,
        release,
        requests,
        task,
    }
}
fn fixed(upstream: &Upstream, model: &str) -> String {
    format!(
        r#"
[[routes]]
path = "{CHAT}"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "http://{}/upstream"
upstream_model = "{model}"
api_key_env = "TEST_UPSTREAM"
"#,
        upstream.address
    )
}
fn owner_config(b: &Gateway, a: &Gateway, upstream: &Upstream, model: &str, share: bool) -> String {
    let upstream = upstream.address;
    format!(
        r#"{}
[federation.deployment_providers]
primary = "primary-provider"
backup = "private-provider"

[[federation.peers]]
id = "a"
url = "{}"
import = true
import_model_prefix = "a."
dial_token_env = "TEST_B_TO_A"
share = {share}
share_providers = ["primary-provider"]
accept_token_env = "TEST_A_TO_B"

[[routes]]
path = "{CHAT}"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "http://{upstream}/upstream"

[[routing.deployments]]
id = "primary"
protocol = "openai"
url = "http://{upstream}/upstream"
model = "b-primary"
api_key_env = "TEST_UPSTREAM"
failure_threshold = 1
cooldown_ms = 60000

[[routing.deployments]]
id = "backup"
protocol = "openai"
url = "http://{upstream}/upstream"
model = "b-backup"
api_key_env = "TEST_UPSTREAM"

[[routing.models]]
path = "{CHAT}"
model = "{model}"
deployments = ["primary", "backup"]
strategy = "priority"

[[routing.models]]
path = "{CHAT}"
model = "b.private"
deployments = ["backup"]

[[routing.models]]
path = "{CHAT}"
model = "*"
deployments = ["backup"]
"#,
        b.config("b"),
        a.url("")
    )
}
async fn models(client: &reqwest::Client, gateway: &Gateway) -> Vec<String> {
    let value: Value = client
        .get(gateway.url("/v1/models"))
        .bearer_auth("public-client-key")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    value["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().into())
        .collect()
}
async fn wait_models(client: &reqwest::Client, gateway: &Gateway, expected: &[&str]) {
    timeout(WAIT, async {
        loop {
            let current = models(client, gateway).await;
            if current == expected {
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "model synchronization timed out at {} for {expected:?}",
            gateway.address
        )
    });
}
async fn inference(
    client: &reqwest::Client,
    gateway: &Gateway,
    entry: &str,
    key: &str,
    model: &str,
    stream: bool,
) -> reqwest::Response {
    client
        .post(gateway.url(entry))
        .bearer_auth(key)
        .json(&json!({"model":model,"messages":[],"stream":stream}))
        .send()
        .await
        .unwrap()
}
async fn call(client: &reqwest::Client, gateway: &Gateway, model: &str) -> reqwest::Response {
    inference(client, gateway, CHAT, "public-client-key", model, false).await
}

#[tokio::test]
async fn independent_peers_sync_route_and_revoke_over_real_http() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let (mut a, mut b, mut c) = (Gateway::new(), Gateway::new(), Gateway::new());
    let a_config = format!(
        r#"{}
[[federation.peers]]
id = "b"
url = "{}"
import = true
import_model_prefix = "b."
dial_token_env = "TEST_A_TO_B"
share = true
share_models = "all"
accept_token_env = "TEST_B_TO_A"

[[federation.peers]]
id = "c"
url = "{}"
import = true
import_model_alias_prefix = "c/"
dial_token_env = "TEST_A_TO_C"
{}"#,
        a.config("a"),
        b.url(""),
        c.url(""),
        fixed(&upstream, "a.a")
    );
    a.write(&a_config);
    b.write(&owner_config(&b, &a, &upstream, "b.a", true));
    c.write(&format!(
        r#"{}
[[federation.peers]]
id = "a"
share = true
share_models = ["c.a"]
accept_token_env = "TEST_A_TO_C"
{}"#,
        c.config("c"),
        fixed(&upstream, "c.a")
    ));
    a.start(&client).await;
    b.start(&client).await;
    c.start(&client).await;
    wait_models(&client, &a, &["a.a", "b.a", "c/c.a"]).await;
    wait_models(&client, &b, &["a.a", "b.a", "b.private"]).await;
    wait_models(&client, &c, &["c.a"]).await;

    let catalog = client
        .get(b.url(CATALOG))
        .bearer_auth("peer-a-to-b")
        .send()
        .await
        .unwrap();
    assert_eq!(catalog.status(), StatusCode::OK);
    let etag = catalog.headers()["etag"].clone();
    assert_eq!(
        catalog.json::<Value>().await.unwrap()["models"],
        json!([{"id":"b.a","operation":"openai-chat-completions"}])
    );
    assert_eq!(
        client
            .get(b.url(CATALOG))
            .bearer_auth("peer-a-to-b")
            .header("if-none-match", etag)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    for (gateway, public, actual) in [
        (&a, "b.a", "b-primary"),
        (&b, "a.a", "a.a"),
        (&a, "c/c.a", "c.a"),
    ] {
        let value: Value = call(&client, gateway, public)
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(value, json!({"model":actual,"auth":"Bearer upstream-key"}));
    }
    assert_eq!(
        call(&client, &a, "b.private").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&client, &b, "a.unpublished").await.status(),
        StatusCode::NOT_FOUND
    );
    for model in ["a.a", "b.private"] {
        assert_eq!(
            inference(&client, &b, PEER_CHAT, "peer-a-to-b", model, false)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        inference(&client, &b, CHAT, "peer-a-to-b", "b.a", false)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let mut stream = inference(&client, &a, CHAT, "public-client-key", "b.a", true)
        .await
        .error_for_status()
        .unwrap();
    let first = stream.chunk().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("b-primary"));
    b.write(&owner_config(&b, &a, &upstream, "b.c", true));
    b.reload().await;
    assert_eq!(
        inference(&client, &b, PEER_CHAT, "peer-a-to-b", "b.a", false)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    wait_models(&client, &a, &["a.a", "b.c", "c/c.a"]).await;
    upstream.release.add_permits(1);
    assert_eq!(stream.text().await.unwrap(), "data: [DONE]\n\n");

    upstream.fail_primary.store(true, Ordering::Relaxed);
    assert!(!call(&client, &a, "b.c").await.status().is_success());
    assert!(!call(&client, &a, "b.c").await.status().is_success());
    let own: Value = call(&client, &b, "b.c")
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(own["model"], "b-backup");

    let combined = owner_config(&b, &a, &upstream, "b.c", true).replace(
        "share_providers = [\"primary-provider\"]",
        "share_providers = [\"primary-provider\"]\nshare_models = [\"b.c\"]",
    );
    b.write(&combined);
    b.reload().await;
    let shared: Value = call(&client, &a, "b.c")
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(shared["model"], "b-backup");

    b.write(&owner_config(&b, &a, &upstream, "b.c", false));
    b.reload().await;
    assert_eq!(
        inference(&client, &b, PEER_CHAT, "peer-a-to-b", "b.c", false)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    wait_models(&client, &a, &["a.a", "c/c.a"]).await;
    assert_eq!(call(&client, &b, "a.a").await.status(), StatusCode::OK);

    c.stop();
    wait_models(&client, &a, &["a.a"]).await;
    assert_eq!(
        call(&client, &a, "c/c.a").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(call(&client, &a, "a.a").await.status(), StatusCode::OK);
}

#[tokio::test]
async fn importer_and_owner_both_enforce_model_access() {
    const SERVICE_SECRET: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CLIENT_SECRET: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let (mut importer, mut owner) = (Gateway::new(), Gateway::new());
    let node = |gateway: &Gateway, id: &str| {
        gateway
            .config(id)
            .replace("gateway_api_key_env = \"TEST_CLIENT\"\n", "")
    };
    let access = r#"
[access]
pepper_secret = "TEST_PEPPER"

[[access.tenants]]
id = 1
max_reading = 16
max_inflight = 16
"#;
    owner.write(&format!(
        r#"{}
[[federation.peers]]
id = "a"
share = true
share_providers = ["lab"]
accept_token_env = "TEST_A_TO_B"
service_key_env = "TEST_SERVICE_KEY"

[[providers]]
name = "lab"
upstream_protocol = "openai"
upstream_url = "http://{}/upstream"
api_key_env = "TEST_UPSTREAM"

[[routes]]
path = "{CHAT}"
client_protocol = "openai"
models = ["lab/clean", "lab/private"]
{access}
[[access.keys]]
id = 7
tenant_id = 1
secret_ref = "TEST_SERVICE_SECRET"
routes = ["{CHAT}"]
models = ["lab/clean"]
"#,
        node(&owner, "b"),
        upstream.address
    ));
    importer.write(&format!(
        r#"{}
[[federation.peers]]
id = "b"
url = "{}"
import = true
import_model_prefix = "lab/"
dial_token_env = "TEST_A_TO_B"
{access}
[[access.keys]]
id = 8
tenant_id = 1
secret_ref = "TEST_SERVICE_SECRET"
routes = ["{CHAT}"]
models = ["lab/clean"]

[[access.keys]]
id = 9
tenant_id = 1
secret_ref = "TEST_RESTRICTED_SECRET"
routes = ["{CHAT}"]
models = ["lab/other"]
"#,
        node(&importer, "a"),
        owner.url("")
    ));
    owner.start(&client).await;
    importer.start(&client).await;
    let fetch_models = |key: String| {
        let request = client.get(importer.url("/v1/models")).bearer_auth(key);
        async move {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let allowed = format!("8.{SERVICE_SECRET}");
    timeout(WAIT, async {
        loop {
            let models = fetch_models(allowed.clone()).await;
            if models["data"].as_array().unwrap().len() == 1 {
                assert_eq!(models["data"][0]["id"], "lab/clean");
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let denied = format!("9.{CLIENT_SECRET}");
    assert_eq!(fetch_models(denied.clone()).await["data"], json!([]));
    assert_eq!(
        inference(&client, &importer, CHAT, &allowed, "lab/clean", false)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        inference(&client, &importer, CHAT, &denied, "lab/clean", false)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        inference(
            &client,
            &owner,
            PEER_CHAT,
            "peer-a-to-b",
            "lab/private",
            false
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        inference(&client, &owner, CHAT, "peer-a-to-b", "lab/clean", false)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn native_responses_federation_preserves_breakpoints_and_enforces_peer_scope() {
    let client = reqwest::Client::builder().timeout(WAIT).build().unwrap();
    let upstream = upstream().await;
    let mut owner = Gateway::new();
    let mut importer = Gateway::new();
    let endpoint = "/_restai/federation/v1/responses";
    owner.write(&format!(
        r#"{}
[[federation.peers]]
id = "a"
share = true
share_models = ["luna"]
share_responses_models = ["luna"]
accept_token_env = "TEST_A_TO_B"
{}
[[routes]]
path = "/v1/responses"
client_protocol = "openai-responses"
upstream_protocol = "openai-responses"
upstream_url = "http://{}/upstream"
upstream_model = "luna"
api_key_env = "TEST_UPSTREAM"
"#,
        owner.config("b"),
        fixed(&upstream, "luna"),
        upstream.address
    ));
    importer.write(&format!(
        r#"{}
[[routes]]
path = "/models/device/v1/responses"
client_protocol = "openai-responses"
upstream_protocol = "openai-responses"
upstream_url = "{}"
upstream_model = "luna"
api_key_env = "TEST_A_TO_B"
"#,
        importer.config("a"),
        owner.url(endpoint)
    ));
    owner.start(&client).await;
    importer.start(&client).await;
    let mut payload = json!({
        "model":"luna", "store":false, "stream":false,
        "prompt_cache_options":{"mode":"explicit"},
        "input":[{"role":"developer","content":[{
            "type":"input_text","text":"stable facts","prompt_cache_breakpoint":{"mode":"explicit"}
        }]}]
    });
    let response = client
        .post(importer.url("/models/device/v1/responses"))
        .bearer_auth("public-client-key")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await.unwrap()
    );
    let response: Value = client
        .post(importer.url("/models/device/v1/responses"))
        .bearer_auth("public-client-key")
        .json(&payload)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        response["prompt_cache_options"],
        payload["prompt_cache_options"]
    );
    assert_eq!(response["input"], payload["input"]);
    for (token, model, expected) in [
        ("wrong-peer", "luna", StatusCode::UNAUTHORIZED),
        ("peer-a-to-b", "private-luna", StatusCode::NOT_FOUND),
    ] {
        payload["model"] = json!(model);
        let result = client
            .post(owner.url(endpoint))
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(
            result.status(),
            expected,
            "{}",
            result.text().await.unwrap()
        );
    }
    payload["model"] = json!("luna");
    payload["previous_response_id"] = json!("resp_external");
    let result = client
        .post(owner.url(endpoint))
        .bearer_auth("peer-a-to-b")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(
        result.status(),
        StatusCode::BAD_REQUEST,
        "{}",
        result.text().await.unwrap()
    );
}

const TUNNEL: &str = "/_restai/federation/v1/tunnel";
const PROXIED_CENTER: &str = "center.restai-test.invalid";

// Model the deployment HTTPS ingress. TLS ends here; no WSS framing is
// interpreted by this proxy, which forwards to the center's HTTP listener.
async fn tls_ingress(center: SocketAddr, host: &str) -> (SocketAddr, String, JoinHandle<()>) {
    use tokio::net::TcpStream;
    use tokio_rustls::rustls::{self, pki_types::PrivatePkcs8KeyDer};
    let keys = rcgen::generate_simple_self_signed(vec![host.into()]).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![keys.cert.der().clone()],
        PrivatePkcs8KeyDer::from(keys.signing_key.serialize_der()).into(),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let proxy = tokio::spawn(async move {
        let mut sockets = JoinSet::new();
        loop {
            tokio::select! {
                _ = sockets.join_next(), if !sockets.is_empty() => {},
                accepted = listener.accept() => {
                    let (socket, _) = accepted.unwrap();
                    let acceptor = acceptor.clone();
                    sockets.spawn(async move {
                        if let Ok(mut socket) = acceptor.accept(socket).await
                            && let Ok(mut center) = TcpStream::connect(center).await
                        {
                            let _ = tokio::io::copy_bidirectional(&mut socket, &mut center).await;
                        }
                    });
                }
            }
        }
    });
    (address, keys.cert.pem(), proxy)
}

async fn forward_proxy(
    ingress: SocketAddr,
    scheme: &str,
    auth: bool,
) -> (SocketAddr, Arc<AtomicU64>, JoinHandle<()>) {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicU64::new(0));
    let accepted = connections.clone();
    let http = scheme == "http";
    let task = tokio::spawn(async move {
        let mut sockets = JoinSet::new();
        loop {
            tokio::select! {
                Some(result) = sockets.join_next(), if !sockets.is_empty() => { result.unwrap(); }
                incoming = listener.accept() => {
                    let (mut socket, _) = incoming.unwrap();
                    let accepted = accepted.clone();
                    sockets.spawn(async move {
                        if http {
                            let target = format!("{PROXIED_CENTER}:{}", ingress.port());
                            let mut reader = BufReader::new(&mut socket);
                            let mut line = String::new();
                            reader.read_line(&mut line).await.unwrap();
                            assert_eq!(line, format!("CONNECT {target} HTTP/1.1\r\n"));
                            let mut headers = Vec::new();
                            loop {
                                line.clear();
                                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                                if line == "\r\n" {
                                    break;
                                }
                                headers.push(line.trim_end().to_owned());
                            }
                            let mut expected = vec![format!("host: {target}")];
                            if auth {
                                expected.push("proxy-authorization: Basic ZWRnZTpwcm94eS10ZXN0LXBhc3N3b3Jk".into());
                            }
                            assert_eq!(headers, expected);
                            socket.write_all(b"HTTP/1.").await.unwrap();
                            tokio::task::yield_now().await;
                            socket.write_all(b"1 200 Connection Established\r\n\r\n").await.unwrap();
                        } else {
                            let method = if auth { 2 } else { 0 };
                            let mut greeting = [0; 3];
                            socket.read_exact(&mut greeting).await.unwrap();
                            assert_eq!(greeting, [5, 1, method]);
                            socket.write_all(&[5, method]).await.unwrap();
                            if auth {
                                let expected = b"\x01\x04edge\x13proxy-test-password";
                                let mut credentials = [0; 26];
                                socket.read_exact(&mut credentials).await.unwrap();
                                assert_eq!(&credentials, expected);
                                socket.write_all(&[1, 0]).await.unwrap();
                            }
                            let mut expected = vec![5, 1, 0, 3, PROXIED_CENTER.len() as u8];
                            expected.extend(PROXIED_CENTER.bytes());
                            expected.extend(ingress.port().to_be_bytes());
                            let mut connect = vec![0; expected.len()];
                            socket.read_exact(&mut connect).await.unwrap();
                            assert_eq!(connect, expected);
                            socket.write_all(b"\x05\x00\x00\x03\x01p\x00\x00").await.unwrap();
                        }
                        let mut upstream = TcpStream::connect(ingress).await.unwrap();
                        accepted.fetch_add(1, Ordering::Relaxed);
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut upstream).await;
                    });
                }
            }
        }
    });
    (address, connections, task)
}

fn native(center: &Gateway, edge: &Gateway) -> (String, String) {
    let keys = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    fs::write(center.directory.join("cert.pem"), keys.cert.pem()).unwrap();
    fs::write(
        center.directory.join("key.pem"),
        keys.signing_key.serialize_pem(),
    )
    .unwrap();
    fs::write(edge.directory.join("center.pem"), keys.cert.pem()).unwrap();
    let addr = StdListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    (
        format!(
            r#"
[federation.tls]
listen = "{addr}"
cert_file = "cert.pem"
key_file = "key.pem"
"#
        ),
        format!("tls://{addr}"),
    )
}

async fn secure_transport(
    center: &Gateway,
    edge: &Gateway,
    native_tls: bool,
) -> (String, String, Option<JoinHandle<()>>) {
    if native_tls {
        let (tls, url) = native(center, edge);
        (tls, url, None)
    } else {
        let (addr, ca, task) = tls_ingress(center.address, "127.0.0.1").await;
        fs::write(edge.directory.join("center.pem"), ca).unwrap();
        (String::new(), format!("wss://{addr}{TUNNEL}"), Some(task))
    }
}

fn reverse_center(center: &Gateway, data: usize, streams: usize) -> String {
    format!(
        r#"{}
[[federation.peers]]
id = "b"
import = true
import_model_alias_prefix = "b/"
dial_token_env = "TEST_A_TO_B"
[federation.peers.reverse]
token_env = "TEST_TUNNEL"
data_connections = {data}
streams_per_connection = {streams}
"#,
        center.config("a")
    )
}

fn reverse_edge(edge: &Gateway, center: &Gateway, upstream: &Upstream, data: usize) -> String {
    format!(
        r#"{}
[federation.reverse]
center_url = "ws://{}{TUNNEL}"
token_env = "TEST_TUNNEL"
data_connections = {data}
[[federation.peers]]
id = "a"
share = true
share_models = ["local"]
accept_token_env = "TEST_A_TO_B"
{}"#,
        edge.config("b"),
        center.address,
        fixed(upstream, "local")
    )
}

// One data channel makes connection loss visible immediately. No retries
// after readiness, including between the small and multi-window responses.
async fn fixed_length_tunnel(native_tls: bool) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    let (tls, url, ingress) = secure_transport(&center, &edge, native_tls).await;
    center.write(&(reverse_center(&center, 1, 16) + &tls));
    edge.write(&format!(
        "upstream_ca_file = \"center.pem\"\n{}",
        reverse_edge(&edge, &center, &upstream, 1)
            .replace(&format!("ws://{}{TUNNEL}", center.address), &url)
    ));
    center.start(&client).await;
    edge.start(&client).await;
    let expected = wait_ok(&client, &center).await.bytes().await.unwrap();
    assert!(expected.len() < 256);
    let before = upstream.requests.load(Ordering::Relaxed);
    for n in 0..1500 {
        let response = call(&client, &center, "b/local").await;
        assert_eq!(response.status(), StatusCode::OK, "serial request {n}");
        assert_eq!(response.bytes().await.unwrap(), expected);
    }
    let content = "x".repeat(128 * 1024);
    for _ in 0..4 {
        let mut calls = Vec::new();
        for lane in 0..16 {
            let client = &client;
            let center = &center;
            let expected = &expected;
            let content = &content;
            calls.push(async move {
                if lane % 2 == 0 {
                    let response = call(client, center, "b/local").await;
                    assert_eq!(
                        response.error_for_status().unwrap().bytes().await.unwrap(),
                        *expected
                    );
                } else {
                    let response = client
                        .post(center.url(CHAT))
                        .bearer_auth("public-client-key")
                        .json(&json!({"model":"b/local", "messages":[], "user":"large-response"}))
                        .send()
                        .await
                        .unwrap()
                        .error_for_status()
                        .unwrap();
                    assert_eq!(
                        response.json::<Value>().await.unwrap()["content"].as_str(),
                        Some(content.as_str())
                    );
                }
            });
        }
        futures_util::future::join_all(calls).await;
    }
    assert_eq!(
        upstream.requests.load(Ordering::Relaxed) - before,
        1500 + 4 * 16
    );
    if let Some(ingress) = ingress {
        ingress.abort();
    }
}

#[tokio::test]
async fn native_tls_reuses_one_channel_for_fixed_length_responses() {
    fixed_length_tunnel(true).await;
}

#[tokio::test]
async fn wss_reuses_one_channel_for_fixed_length_responses() {
    fixed_length_tunnel(false).await;
}

#[tokio::test]
async fn one_reverse_peer_syncs_a_large_catalog_with_distinct_deployments() {
    use std::fmt::Write;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    let names: Vec<_> = (0..8193)
        .map(|i| format!("m{i:05}-{}", "x".repeat(224)))
        .collect();
    let mut config = reverse_edge(&edge, &center, &upstream, 1)
        .replace("workers = 2", "workers = 1")
        .replace(
            r#"share_models = ["local"]"#,
            &format!("share_models = {}", json!(names)),
        );
    for (i, name) in names.iter().enumerate() {
        writeln!(
            config,
            r#"
[[routing.deployments]]
id = "d{i}"
protocol = "openai"
url = "http://{}/upstream"
model = "b-backup"
api_key_env = "TEST_UPSTREAM"
[[routing.models]]
path = "{CHAT}"
model = "{name}"
deployments = ["d{i}"]"#,
            upstream.address
        )
        .unwrap();
    }
    center.write(&reverse_center(&center, 1, 128));
    edge.write(&config);
    center.start(&client).await;
    edge.start(&client).await;
    let catalog = client
        .get(edge.url(CATALOG))
        .bearer_auth("peer-a-to-b")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(catalog.len() > 2 * 1024 * 1024);
    let last = format!("b/{}", names.last().unwrap());
    timeout(WAIT, async {
        loop {
            let imported = models(&client, &center).await;
            if imported.len() == names.len() {
                assert!(imported.contains(&last));
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    // The control connection can publish the catalog before the independent
    // reverse data slot finishes connecting. Exercise the last model on it.
    wait_for_model(&client, &center, &last).await;
}

async fn wait_ok(client: &reqwest::Client, center: &Gateway) -> reqwest::Response {
    wait_for_model(client, center, "b/local").await
}

async fn wait_for_model(
    client: &reqwest::Client,
    center: &Gateway,
    model: &str,
) -> reqwest::Response {
    timeout(WAIT, async {
        loop {
            let response = call(client, center, model).await;
            if response.status() == StatusCode::OK {
                return response;
            }
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("reverse federation data pool did not become available")
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn federation_syncs_request_fields_for_the_selected_upstream() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let messages_route = |model: &str| {
        format!(
            r#"
[[routes]]
path = "/v1/messages"
client_protocol = "anthropic"
upstream_protocol = "openai"
upstream_url = "http://{}/upstream"
upstream_model = "{model}"
api_key_env = "TEST_UPSTREAM"
"#,
            upstream.address,
        )
    };
    let (mut center, mut edge, mut other) = (Gateway::new(), Gateway::new(), Gateway::new());
    center.write(&format!(
        r#"{}
[[federation.peers]]
id = "c"
url = "{}"
import = true
import_model_alias_prefix = "c/"
dial_token_env = "TEST_A_TO_C"
{}
[request_fields."/v1/messages"]
forward = ["chat_template_kwargs"]
drop = ["/center_only"]
"#,
        reverse_center(&center, 1, 4).replacen(
            "[federation]",
            "strict_protocol_conversion = true\njson_offload_threshold_bytes = 1\n[federation]",
            1,
        ),
        other.url(""),
        messages_route("center-local"),
    ));
    let edge_config = |messages_model: &str| {
        format!(
            r#"{}
{}
[request_fields."/v1/messages"]
forward = ["chat_template_kwargs"]
drop = ["/context_management"]
"#,
            reverse_edge(&edge, &center, &upstream, 1),
            messages_route(messages_model),
        )
    };
    let shared_config = edge_config("local");
    let different_config = edge_config("other-upstream");
    edge.write(&shared_config);
    other.write(&format!(
        r#"{}
[[federation.peers]]
id = "a"
share = true
share_models = ["local"]
accept_token_env = "TEST_A_TO_C"
{}
{}
[request_fields."/v1/messages"]
forward = ["chat_template_kwargs"]
drop = ["/other_only"]
"#,
        other.config("c"),
        fixed(&upstream, "local"),
        messages_route("local"),
    ));
    center.start(&client).await;
    edge.start(&client).await;
    other.start(&client).await;
    wait_models(&client, &center, &["b/local", "c/local", "center-local"]).await;

    let messages = |gateway: &Gateway, model: &str, stream: bool, extra: &str| {
        let mut body = json!({
            "model": model, "max_tokens": 32, "stream": stream,
            "messages": [{"role": "user", "content": "hello"}],
            "chat_template_kwargs": {"enable_thinking": false}
        });
        body[extra] = json!({"edits": []});
        client
            .post(gateway.url("/v1/messages"))
            .bearer_auth("public-client-key")
            .json(&body)
            .send()
    };
    for (gateway, requested, field, target) in [
        (&center, "b/local", "context_management", "local"),
        (&center, "c/local", "other_only", "local"),
        (&edge, "local", "context_management", "local"),
        (&center, "center-local", "center_only", "center-local"),
    ] {
        let response: Value = messages(gateway, requested, false, field)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response["model"], requested);
        let content: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            content,
            json!({
                "model": target, "options": {"enable_thinking": false}, "context_management": null,
            })
        );
    }
    let stream = messages(&center, "b/local", true, "context_management")
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        stream.contains("event: message_start") && stream.contains("event: message_stop"),
        "{stream}"
    );

    let requests = upstream.requests.load(Ordering::Relaxed);
    for (model, field) in [
        ("c/local", "context_management"),
        ("center-local", "context_management"),
        ("b/local", "center_only"),
        ("b/local", "other_only"),
    ] {
        let response = messages(&center, model, false, field).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(upstream.requests.load(Ordering::Relaxed), requests);

    let catalog = |extended: bool| {
        let mut request = client.get(edge.url(CATALOG)).bearer_auth("peer-a-to-b");
        if extended {
            request = request.header("x-restai-federation-request-fields", "1");
        }
        request.send()
    };
    let legacy = catalog(false).await.unwrap().error_for_status().unwrap();
    let current = catalog(true).await.unwrap().error_for_status().unwrap();
    assert_ne!(legacy.headers()["etag"], current.headers()["etag"]);
    assert!(
        legacy.json::<Value>().await.unwrap()["models"][0]
            .get("request_fields")
            .is_none()
    );
    assert_eq!(
        current.json::<Value>().await.unwrap()["models"][0]["request_fields"]["/v1/messages"]["policy"]
            ["drop"],
        json!(["/context_management"]),
    );

    edge.write(&different_config);
    edge.reload().await;
    timeout(WAIT, async {
        loop {
            let response = messages(&center, "b/local", false, "context_management")
                .await
                .unwrap();
            if response.status() == StatusCode::BAD_REQUEST {
                break;
            }
            assert_eq!(response.status(), StatusCode::OK);
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("federation did not withdraw the rule after the upstream changed");
    messages(&edge, "local", false, "context_management")
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

#[tokio::test]
async fn reverse_ws_multiplexes_sse_bounds_capacity_and_recovers_without_replay() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    center.write(&reverse_center(&center, 1, 2));
    edge.write(&reverse_edge(&edge, &center, &upstream, 1));
    center.start(&client).await;
    assert_eq!(
        call(&client, &center, "b/local").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    edge.start(&client).await;
    wait_models(&client, &center, &["b/local"]).await;
    let json = wait_ok(&client, &center)
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(json["model"], "local");
    assert_eq!(json["auth"], "Bearer upstream-key");
    assert_eq!(
        client.post(center.url(CHAT)).bearer_auth("public-client-key")
            .json(&json!({"model":"b/local", "messages":[{"role":"user", "content":"x".repeat(512 * 1024)}]}))
            .send().await.unwrap().status(),
        StatusCode::OK,
    );
    assert_eq!(
        call(&client, &center, "b/private").await.status(),
        StatusCode::NOT_FOUND
    );

    let start = || inference(&client, &center, CHAT, "public-client-key", "b/local", true);
    let (a, b) = tokio::join!(start(), start());
    let (mut a, mut b) = (a.error_for_status().unwrap(), b.error_for_status().unwrap());
    let (a_first, b_first) = tokio::join!(a.chunk(), b.chunk());
    for first in [a_first, b_first] {
        assert_eq!(first.unwrap().unwrap(), "data: {\"model\":\"local\"}\n\n");
    }
    assert_eq!(
        call(&client, &center, "b/local").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    // The catalog control channel still works when all data slots are busy.
    assert_eq!(models(&client, &center).await, ["b/local"]);
    drop(a);
    wait_ok(&client, &center).await;
    upstream.release.add_permits(1);
    assert_eq!(b.chunk().await.unwrap().unwrap(), "data: [DONE]\n\n");
    assert!(b.chunk().await.unwrap().is_none());

    let mut pending = start().await.error_for_status().unwrap();
    assert!(pending.chunk().await.unwrap().is_some());
    let calls = upstream.requests.load(Ordering::Relaxed);
    edge.stop();
    // The test deliberately kills the edge abruptly; wait() completed, so
    // the control file left by the old process is safe to remove.
    fs::remove_file(edge.directory.join("restai.toml.control.json")).unwrap();
    assert!(pending.chunk().await.is_err());
    wait_models(&client, &center, &[]).await;
    assert_eq!(
        call(&client, &center, "b/local").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    edge.start(&client).await;
    wait_models(&client, &center, &["b/local"]).await;
    assert_eq!(
        upstream.requests.load(Ordering::Relaxed),
        calls,
        "dropped inference was replayed"
    );
    wait_ok(&client, &center).await;
}

#[tokio::test]
async fn reverse_ws_authenticates_node_and_uses_distinct_slots() {
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Error as WsError, client::IntoClientRequest},
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    center.write(&reverse_center(&center, 2, 1));
    let (ingress, ca, proxy) = tls_ingress(center.address, "127.0.0.1").await;
    fs::write(edge.directory.join("center-ca.pem"), ca).unwrap();
    let edge_config = reverse_edge(&edge, &center, &upstream, 2).replace(
        &format!("ws://{}", center.address),
        &format!("wss://{ingress}"),
    );
    edge.write(&format!(
        "upstream_ca_file = \"center-ca.pem\"\n{edge_config}"
    ));
    center.start(&client).await;
    let request = |node: &'static str, token: &'static str, slot: &'static str| {
        let mut req = format!("ws://{}{TUNNEL}", center.address)
            .into_client_request()
            .unwrap();
        let h = req.headers_mut();
        h.insert("authorization", token.parse().unwrap());
        h.insert(
            "sec-websocket-protocol",
            "restai-federation-h2-v1".parse().unwrap(),
        );
        h.insert("x-restai-node", node.parse().unwrap());
        h.insert(
            "x-restai-tunnel-session",
            "00000000000000000000000000000000".parse().unwrap(),
        );
        h.insert("x-restai-tunnel-slot", slot.parse().unwrap());
        req
    };
    for (node, token, slot, status) in [
        (
            "unknown",
            "Bearer test-only-tunnel-token",
            "control",
            StatusCode::UNAUTHORIZED,
        ),
        (
            "b",
            "Bearer peer-a-to-b",
            "control",
            StatusCode::UNAUTHORIZED,
        ),
        (
            "b",
            "Bearer test-only-tunnel-token",
            "0",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        assert!(
            matches!(connect_async(request(node, token, slot)).await, Err(WsError::Http(r)) if r.status() == status)
        );
    }
    edge.start(&client).await;
    wait_models(&client, &center, &["b/local"]).await;
    assert!(
        matches!(connect_async(request("b", "Bearer test-only-tunnel-token", "control")).await,
        Err(WsError::Http(r)) if r.status() == StatusCode::CONFLICT)
    );
    wait_ok(&client, &center).await;
    let mut first = inference(&client, &center, CHAT, "public-client-key", "b/local", true)
        .await
        .error_for_status()
        .unwrap();
    // Each WSS admits one stream. Wait for the second channel if its initial dial raced control.
    let mut second = timeout(WAIT, async {
        loop {
            let r = inference(&client, &center, CHAT, "public-client-key", "b/local", true).await;
            if r.status() == StatusCode::OK {
                break r;
            }
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert!(first.chunk().await.unwrap().is_some());
    assert!(second.chunk().await.unwrap().is_some());
    assert_eq!(
        call(&client, &center, "b/local").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Revoking the node closes already-established channels, not just future dials.
    center.write(&reverse_center(&center, 2, 1).replace("TEST_TUNNEL", "TEST_B_TO_A"));
    center.reload().await;
    assert!(first.chunk().await.is_err());
    assert!(second.chunk().await.is_err());
    wait_models(&client, &center, &[]).await;
    proxy.abort();
}

#[tokio::test]
async fn reverse_wss_uses_explicit_http_and_socks5_proxies_after_reload() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    center.write(&reverse_center(&center, 1, 2));
    let (ingress, ca, tls_task) = tls_ingress(center.address, PROXIED_CENTER).await;
    fs::write(edge.directory.join("center-ca.pem"), ca).unwrap();
    let config = reverse_edge(&edge, &center, &upstream, 1).replace(
        &format!("ws://{}", center.address),
        &format!("wss://{PROXIED_CENTER}:{}", ingress.port()),
    );
    center.start(&client).await;
    // Leave the previous proxy up during each reload. The new connection must
    // use the new endpoint and still authenticate the original center hostname.
    let mut proxies = Vec::new();
    for (scheme, auth) in [
        ("http", false),
        ("http", true),
        ("socks5", true),
        ("socks5", false),
    ] {
        let (proxy, connections, task) = forward_proxy(ingress, scheme, auth).await;
        let credentials = if auth {
            "proxy_username = 'edge'\nproxy_password_env = 'TEST_PROXY_PASSWORD'\n"
        } else {
            ""
        };
        let config = config.replace(
            "[federation.reverse]\n",
            &format!("[federation.reverse]\nproxy_url = '{scheme}://{proxy}'\n{credentials}"),
        );
        edge.write(&format!("upstream_ca_file = 'center-ca.pem'\n{config}"));
        if proxies.is_empty() {
            edge.start(&client).await;
        } else {
            edge.reload().await;
        }
        timeout(WAIT, async {
            while connections.load(Ordering::Relaxed) < 2 {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{scheme} proxy did not receive control and data connections"));
        wait_models(&client, &center, &["b/local"]).await;
        let json = wait_ok(&client, &center)
            .await
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(json["model"], "local");
        proxies.push(task);
    }
    for proxy in proxies {
        proxy.abort();
    }
    tls_task.abort();
}

#[tokio::test]
async fn reverse_chat_error_before_done_is_forwarded_and_logged_as_failure() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let upstream = upstream().await;
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    center.write(&reverse_center(&center, 1, 2));
    edge.write(&reverse_edge(&edge, &center, &upstream, 1));
    center.start(&client).await;
    edge.start(&client).await;
    wait_models(&client, &center, &["b/local"]).await;
    wait_ok(&client, &center).await;
    let response = client
        .post(center.url(CHAT))
        .bearer_auth("public-client-key")
        .json(&json!({"model":"b/local","messages":[],"stream":true,"user":"simulate-error"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), ERROR_STREAM);
    let log = fs::read_to_string(center.directory.join("server.log")).unwrap();
    let failure = log
        .lines()
        .find(|line| line.contains("upstream_error_event"))
        .expect("missing integrity warning");
    assert!(failure.contains("done=true") && failure.contains("finished=0"));
    let id = failure
        .split_whitespace()
        .find(|field| field.starts_with("request_id="))
        .unwrap();
    assert!(
        log.lines()
            .any(|line| line.contains(&format!("{id} route={CHAT} phase=Failed"))),
        "{log}"
    );
    assert!(!log.contains("test-private-detail"));
}

#[path = "federation/responses_ws.rs"]
mod responses_ws;
