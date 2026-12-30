use super::*;

fn group(cloud: &Upstream) -> String {
    format!(
        r#"
[[providers]]
name = "cloud"
upstream_protocol = "openai"
upstream_url = "http://{}/upstream"
api_key_env = "TEST_UPSTREAM"

[[routes]]
path = "{CHAT}"
client_protocol = "openai"
routing_only = true

[[routing.deployments]]
id = "gpu"
provider = "peer:b"
model = "local"

[[routing.deployments]]
id = "backup"
provider = "cloud"
model = "fallback"

[[routing.models]]
path = "{CHAT}"
model = "pool"
deployments = ["gpu", "backup"]
strategy = "priority"

[[routing.models]]
path = "{CHAT}"
model = "gpu-only"
deployments = ["gpu"]
"#,
        cloud.address
    )
}

async fn assert_model(response: reqwest::Response, expected: &str) {
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["model"], expected);
    assert_eq!(json["auth"], "Bearer upstream-key");
}

#[tokio::test]
async fn reverse_group_reserves_real_capacity_and_never_replays() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let (gpu, cloud) = (upstream().await, upstream().await);
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    let config = reverse_center(&center, 1, 1) + &group(&cloud);
    center.write(&config);
    edge.write(&reverse_edge(&edge, &center, &gpu, 1));
    center.start(&client).await;
    assert_eq!(models(&client, &center).await, ["pool"]);
    assert_eq!(call(&client, &center, "unlisted").await.status(), 404);
    assert_eq!(call(&client, &center, "gpu-only").await.status(), 503);
    assert_model(call(&client, &center, "pool").await, "fallback").await;
    edge.start(&client).await;
    wait_models(&client, &center, &["b/local", "gpu-only", "pool"]).await;
    wait_ok(&client, &center).await;
    assert_model(call(&client, &center, "pool").await, "local").await;

    let mut stream = inference(&client, &center, CHAT, "public-client-key", "pool", true).await;
    assert!(
        stream
            .chunk()
            .await
            .unwrap()
            .unwrap()
            .starts_with(b"data: {\"model\":\"local\"}")
    );
    assert_eq!(call(&client, &center, "b/local").await.status(), 503);
    assert_eq!(call(&client, &center, "gpu-only").await.status(), 503);
    assert_model(call(&client, &center, "pool").await, "fallback").await;
    assert_eq!(cloud.requests.load(Ordering::Relaxed), 2);
    edge.stop();
    assert!(stream.chunk().await.is_err());
    wait_models(&client, &center, &["pool"]).await;
    assert_eq!(cloud.requests.load(Ordering::Relaxed), 2);
    assert_eq!(call(&client, &center, "b/local").await.status(), 503);
    assert_model(call(&client, &center, "pool").await, "fallback").await;
    assert_eq!(cloud.requests.load(Ordering::Relaxed), 3);
}

fn direct(center: &Gateway, edge: &Gateway, cloud: &Upstream) -> String {
    format!(
        r#"{}
[[federation.peers]]
id = "b"
url = "{}"
import = true
import_model_alias_prefix = "b/"
expose_imports = false
dial_token_env = "TEST_A_TO_B"
{}"#,
        center.config("a"),
        edge.url(""),
        group(cloud)
    )
}

fn shared(edge: &Gateway, gpu: &Upstream, model: &str) -> String {
    format!(
        r#"{}
[[federation.peers]]
id = "a"
share = true
share_models = ["{model}"]
accept_token_env = "TEST_A_TO_B"
{}"#,
        edge.config("b"),
        fixed(gpu, model)
    )
}

#[tokio::test]
async fn old_provider_and_import_can_add_a_group_then_roll_back() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let (gpu, cloud) = (upstream().await, upstream().await);
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    let upgraded = direct(&center, &edge, &cloud)
        .replace(
            "expose_imports = false",
            r#"share = true
share_providers = ["cloud"]
accept_token_env = "TEST_B_TO_A""#,
        )
        .replace("routing_only = true", "models = ['cloud/fallback']");
    let (legacy, _) = upgraded.split_once("[[routing.deployments]]").unwrap();
    edge.write(&shared(&edge, &gpu, "local"));
    edge.start(&client).await;
    center.write(legacy);
    center.start(&client).await;
    for (n, config) in [legacy, upgraded.as_str(), legacy].into_iter().enumerate() {
        if n > 0 {
            center.write(config);
            center.reload().await;
        }
        let mut expected = vec!["b/local", "cloud/fallback"];
        if n == 1 {
            expected.extend(["gpu-only", "pool"]);
        }
        wait_models(&client, &center, &expected).await;
        assert_model(call(&client, &center, "b/local").await, "local").await;
        assert_model(call(&client, &center, "cloud/fallback").await, "fallback").await;
        let pool = call(&client, &center, "pool").await;
        if n == 1 {
            assert_model(pool, "local").await;
        } else {
            assert_eq!(pool.status(), 404);
        }
        let catalog: Value = client
            .get(center.url(CATALOG))
            .bearer_auth("peer-b-to-a")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            catalog["models"],
            json!([{"id":"cloud/fallback","operation":"openai-chat-completions"}])
        );
    }
    assert_eq!(gpu.requests.load(Ordering::Relaxed), 4);
    assert_eq!(cloud.requests.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn direct_private_peer_refresh_reload_and_no_reexport() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let (gpu, cloud) = (upstream().await, upstream().await);
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    let cfg = direct(&center, &edge, &cloud).replace(
        "expose_imports = false",
        r#"expose_imports = false
share = true
share_models = "all"
share_providers = ["cloud"]
accept_token_env = "TEST_B_TO_A""#,
    );
    center.write(&cfg);
    edge.write(&shared(&edge, &gpu, "local"));
    edge.start(&client).await;
    center.start(&client).await;
    wait_models(&client, &center, &["gpu-only", "pool"]).await;
    assert_eq!(call(&client, &center, "b/local").await.status(), 404);
    assert_model(call(&client, &center, "pool").await, "local").await;
    let catalog: Value = client
        .get(center.url(CATALOG))
        .bearer_auth("peer-b-to-a")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(catalog["models"], json!([]));
    for name in ["pool", "gpu-only", "b/local"] {
        assert_eq!(
            inference(&client, &center, PEER_CHAT, "peer-b-to-a", name, false)
                .await
                .status(),
            404
        );
    }
    assert_eq!(gpu.requests.load(Ordering::Relaxed), 1);
    assert_eq!(cloud.requests.load(Ordering::Relaxed), 0);

    center.write(&cfg.replace("expose_imports = false", "expose_imports = true"));
    center.reload().await;
    wait_models(&client, &center, &["b/local", "gpu-only", "pool"]).await;
    assert_model(call(&client, &center, "b/local").await, "local").await;
    edge.write(&shared(&edge, &gpu, "other"));
    edge.reload().await;
    wait_models(&client, &center, &["b/other", "pool"]).await;
    assert_eq!(call(&client, &center, "gpu-only").await.status(), 503);
    assert_model(call(&client, &center, "pool").await, "fallback").await;
    assert_eq!(gpu.requests.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn candidate_grants_apply_to_listing_and_failover() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let (gpu, cloud) = (upstream().await, upstream().await);
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    let cfg = direct(&center, &edge, &cloud).replace("gateway_api_key_env = \"TEST_CLIENT\"\n", "");
    center.write(&format!(
        r#"{cfg}
[access]
pepper_secret = "TEST_PEPPER"
[[access.tenants]]
id = 1
max_reading = 16
max_inflight = 16
[[access.keys]]
id = 8
tenant_id = 1
secret_ref = "TEST_SERVICE_SECRET"
routes = ["{CHAT}"]
models = ["b/local"]
[[access.keys]]
id = 9
tenant_id = 1
secret_ref = "TEST_RESTRICTED_SECRET"
routes = ["{CHAT}"]
models = ["cloud/fallback"]
"#
    ));
    center.start(&client).await;
    let local = format!("8.{}", "a".repeat(64));
    let remote = format!("9.{}", "b".repeat(64));
    let list = |key: &str| {
        let req = client.get(center.url("/v1/models")).bearer_auth(key);
        async move {
            req.send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert!(list(&local).await.is_empty());
    assert_eq!(
        inference(&client, &center, CHAT, &local, "pool", false)
            .await
            .status(),
        503
    );
    assert_eq!(cloud.requests.load(Ordering::Relaxed), 0);
    edge.write(&shared(&edge, &gpu, "local"));
    edge.start(&client).await;
    timeout(WAIT, async {
        while list(&local).await != ["gpu-only", "pool"] {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(list(&remote).await, ["pool"]);
    assert_model(
        inference(&client, &center, CHAT, &local, "pool", false).await,
        "local",
    )
    .await;
    assert_model(
        inference(&client, &center, CHAT, &remote, "pool", false).await,
        "fallback",
    )
    .await;
    assert_eq!(
        inference(&client, &center, CHAT, &remote, "gpu-only", false)
            .await
            .status(),
        403
    );
    assert_eq!(gpu.requests.load(Ordering::Relaxed), 1);
    assert_eq!(cloud.requests.load(Ordering::Relaxed), 1);
}
