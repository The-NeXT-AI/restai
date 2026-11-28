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
            .env("TEST_CLIENT", "public-client-key")
            .env("TEST_UPSTREAM", "upstream-key")
            .env("TEST_A_TO_B", "peer-a-to-b")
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

struct Upstream {
    address: SocketAddr,
    fail_primary: Arc<AtomicBool>,
    release: Arc<Semaphore>,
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
    let (failure, gate) = (fail_primary.clone(), release.clone());
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = connections.join_next(), if !connections.is_empty() => {},
                accepted = listener.accept() => {
                    let (socket, _) = accepted.unwrap();
                    let (failure, gate) = (failure.clone(), gate.clone());
                    connections.spawn(async move {
                        let service = service_fn(move |request: Request<Incoming>| {
                            let (failure, gate) = (failure.clone(), gate.clone());
                            async move {
                                let auth = request.headers().get("authorization")
                                    .map(|h| h.to_str().unwrap().to_owned());
                                let data = request.into_body().collect().await.unwrap().to_bytes();
                                let request: Value = serde_json::from_slice(&data).unwrap();
                                let model = request["model"].as_str().unwrap().to_owned();
                                let response = if model == "b-primary" && failure.load(Ordering::Relaxed) {
                                    Response::builder().status(StatusCode::SERVICE_UNAVAILABLE)
                                        .body(Full::new(Bytes::new()).boxed_unsync()).unwrap()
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
