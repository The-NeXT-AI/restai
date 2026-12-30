use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{
    accept_hdr_async, connect_async,
    tungstenite::{
        Error as WsError, Message,
        client::IntoClientRequest,
        handshake::server::{Request as WsRequest, Response as WsResponse},
    },
};

fn route(url: &str) -> String {
    format!(
        r#"
[[routes]]
path = "/v1/responses"
client_protocol = "openai-responses-ws"
upstream_protocol = "openai-responses-ws"
upstream_url = "{url}"
upstream_model = "codex-test"
"#
    )
}

fn request(center: &Gateway, key: &str) -> WsRequest {
    let mut req = format!("ws://{}/v1/responses", center.address)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {key}").parse().unwrap());
    req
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

async fn exercise(native_tls: bool) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let chat = upstream().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    let mut ingress = None;
    let (tls, url) = if native_tls {
        native(&center, &edge)
    } else {
        let (addr, ca, task) = tls_ingress(center.address, "127.0.0.1").await;
        ingress = Some(task);
        fs::write(edge.directory.join("center.pem"), ca).unwrap();
        (String::new(), format!("wss://{addr}{TUNNEL}"))
    };
    let connections = if native_tls { 2 } else { 1 };
    let dedicated = if native_tls {
        "websocket_connections = 1\n"
    } else {
        ""
    };
    let cfg = reverse_center(&center, connections, 1) + dedicated + &tls + &route("peer:b");
    center.write(&cfg);
    let base = format!(
        "upstream_ca_file = \"center.pem\"\n{}{}api_key_env = \"TEST_UPSTREAM\"\n",
        reverse_edge(&edge, &center, &chat, connections)
            .replace(&format!("ws://{}{TUNNEL}", center.address), &url),
        route(&format!(
            "ws://{}/v1/responses",
            listener.local_addr().unwrap()
        ))
    );
    edge.write(&base);
    center.start(&client).await;
    edge.start(&client).await;
    wait_ok(&client, &center).await;
    for (key, status) in [
        ("wrong", StatusCode::UNAUTHORIZED),
        ("public-client-key", StatusCode::NOT_FOUND),
    ] {
        // Dedicated channels can register later than the chat channel.
        loop {
            match connect_async(request(&center, key)).await {
                Err(WsError::Http(r)) if r.status() == status => break,
                Err(WsError::Http(r)) if r.status() == 503 && native_tls => {
                    sleep(Duration::from_millis(30)).await
                }
                _ => panic!("unexpected handshake, expected {status}"),
            }
        }
    }
    edge.write(&base.replace(
        "share = true",
        "share = true\nshare_responses_ws_model = \"codex-test\"",
    ));
    edge.reload().await;
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(socket, |req: &WsRequest, res: WsResponse| {
            assert_eq!(req.headers()["authorization"], "Bearer upstream-key");
            assert_eq!(req.uri().path(), "/v1/responses");
            Ok(res)
        })
        .await
        .unwrap();
        for i in 0..2 {
            let data = ws.next().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(data.to_text().unwrap()).unwrap();
            assert_eq!(v["model"], "codex-test");
            assert_eq!(v["type"], "response.create");
            if i == 0 {
                assert_eq!(v["generate"], false);
            } else {
                assert_eq!(v["previous_response_id"], "resp_0");
                assert_eq!(v["input"][0]["output"].as_str().unwrap().len(), 100_000);
                ws.send(Message::Text(
                    json!({"type":"response.output_text.delta","delta":"ok"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
            ws.send(Message::Text(
                json!({"type":"response.completed","response":{"id":format!("resp_{i}")}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        }
        let _ = ws.next().await;
    });
    let (mut ws, _) = connect_async(request(&center, "public-client-key"))
        .await
        .unwrap();
    assert_eq!(
        call(&client, &center, "b/local").await.status(),
        if native_tls { 200 } else { 503 }
    );
    assert!(
        matches!(connect_async(request(&center,"public-client-key")).await,Err(WsError::Http(r)) if r.status()==503)
    );
    for event in [
        json!({"type":"response.create","model":"codex-test","generate":false,"input":[]}),
        json!({"type":"response.create","model":"codex-test","previous_response_id":"resp_0","input":[{"type":"function_call_output","call_id":"call_1","output":"x".repeat(100_000)}]}),
    ] {
        ws.send(Message::Text(event.to_string().into()))
            .await
            .unwrap();
        if event["generate"] == false {
            assert!(
                ws.next()
                    .await
                    .unwrap()
                    .unwrap()
                    .to_text()
                    .unwrap()
                    .contains("resp_0")
            );
            // A polling-only change must not tear down the existing H2 session.
            center.write(&cfg.replace("catalog_poll_secs = 1", "catalog_poll_secs = 2"));
            center.reload().await;
        } else {
            assert!(
                ws.next()
                    .await
                    .unwrap()
                    .unwrap()
                    .to_text()
                    .unwrap()
                    .contains("output_text.delta")
            );
            assert!(
                ws.next()
                    .await
                    .unwrap()
                    .unwrap()
                    .to_text()
                    .unwrap()
                    .contains("resp_1")
            );
        }
    }
    if native_tls {
        edge.write(&base);
        edge.reload().await;
        assert!(matches!(
            ws.next().await,
            None | Some(Ok(Message::Close(_))) | Some(Err(_))
        ));
        assert!(
            matches!(connect_async(request(&center,"public-client-key")).await,Err(WsError::Http(r)) if r.status()==StatusCode::NOT_FOUND)
        );
    } else {
        ws.close(None).await.unwrap();
    }
    server.await.unwrap();
    wait_ok(&client, &center).await;
    if let Some(ingress) = ingress {
        ingress.abort();
    }
}

#[tokio::test]
async fn native_tls_codex_session() {
    timeout(WAIT * 2, exercise(true)).await.unwrap();
}

#[tokio::test]
async fn wss_codex_session() {
    timeout(WAIT * 2, exercise(false)).await.unwrap();
}

// Optional protocol smoke test. Only the local mock below serves model events.
// Use an empty CLI home, fake credentials and an isolated working directory.
#[tokio::test]
#[ignore = "requires codex on PATH"]
async fn codex_cli_loopback() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let (mut center, mut edge) = (Gateway::new(), Gateway::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_, url) = native(&center, &edge);
    let cfg = include_str!("../../examples/federation-codex-center.toml")
        .replace("127.0.0.1:8080", &center.address.to_string())
        .replace("0.0.0.0:9443", url.strip_prefix("tls://").unwrap())
        .replace("center-chain.pem", "cert.pem")
        .replace("center-key.pem", "key.pem")
        .replace("RESTAI_API_KEY", "TEST_CLIENT")
        .replace("EDGE_FEDERATION_TOKEN", "TEST_A_TO_B")
        .replace("EDGE_TUNNEL_TOKEN", "TEST_TUNNEL")
        .replace("your-responses-model", "codex-test");
    assert!(!cfg.contains("0.0.0.0"));
    center.write(&cfg);
    let cfg = include_str!("../../examples/federation-codex-edge.toml")
        .replace("127.0.0.1:8081", &edge.address.to_string())
        .replace(
            "# upstream_ca_file = \"private-ca.pem\"",
            "upstream_ca_file = \"center.pem\"",
        )
        .replace("tls://center.example.com:9443", &url)
        .replace("EDGE_API_KEY", "TEST_CLIENT")
        .replace("EDGE_FEDERATION_TOKEN", "TEST_A_TO_B")
        .replace("EDGE_TUNNEL_TOKEN", "TEST_TUNNEL")
        .replace("your-responses-model", "codex-test")
        .replace("OPENAI_API_KEY", "TEST_UPSTREAM")
        .replace(
            "wss://api.openai.com/v1/responses",
            &format!("ws://{}/v1/responses", listener.local_addr().unwrap()),
        );
    assert!(!cfg.contains("api.openai.com"));
    edge.write(&cfg);
    center.start(&client).await;
    edge.start(&client).await;
    let home = Gateway::new();
    fs::write(
        home.directory.join("config.toml"),
        format!(
            r#"
model_provider = "restai"
model = "codex-test"
web_search = "disabled"
check_for_update_on_startup = false
[analytics]
enabled = false
[features]
apps = false
plugins = false
[model_providers.restai]
name = "RestAI"
base_url = "http://{}/v1"
env_key = "TEST_CLIENT"
wire_api = "responses"
supports_websockets = true
"#,
            center.address
        ),
    )
    .unwrap();
    let mock = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        while let Some(Ok(Message::Text(data))) = ws.next().await {
            let event: Value = serde_json::from_str(&data).unwrap();
            assert_eq!(event["type"], "response.create");
            assert_eq!(event["model"], "codex-test");
            let warmup = event["generate"] == false;
            let id = if warmup { "resp_warmup" } else { "resp_test" };
            let mut send = vec![
                json!({"type":"response.created","response":{"id":id,"status":"in_progress","output":[]}}),
            ];
            if !warmup {
                let item = json!({"type":"message","id":"msg_test","role":"assistant","status":"completed","content":[{"type":"output_text","text":"RESTAI_WS_OK","annotations":[]}]});
                send.push(json!({"type":"response.output_item.done","output_index":0,"item":item}));
            }
            send.push(json!({"type":"response.completed","response":{"id":id,"status":"completed","output":[]}}));
            for mut v in send {
                if let Some(stream) = event.get("stream_id") {
                    v["stream_id"] = stream.clone();
                }
                ws.send(Message::Text(v.to_string().into())).await.unwrap();
            }
            if !warmup {
                let _ = ws.next().await;
                return;
            }
        }
        panic!("CLI did not submit a generation");
    });
    sleep(Duration::from_secs(1)).await;
    let mut cli = Command::new("codex");
    cli.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("CODEX_HOME", &home.directory)
        .env("HOME", &home.directory)
        .env("TEST_CLIENT", "public-client-key")
        .current_dir(&home.directory)
        .args([
            "exec",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "ping",
        ]);
    let stdout = home.directory.join("out.txt");
    let stderr = home.directory.join("err.txt");
    let mut child = cli
        .stdin(std::process::Stdio::null())
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let deadline = tokio::time::Instant::now() + WAIT * 2;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Codex timed out: {}", fs::read_to_string(&stderr).unwrap());
        }
        sleep(Duration::from_millis(40)).await;
    };
    assert!(
        status.success() && fs::read_to_string(stdout).unwrap().contains("RESTAI_WS_OK"),
        "{}",
        fs::read_to_string(stderr).unwrap()
    );
    timeout(WAIT, mock).await.unwrap().unwrap();
}

#[tokio::test]
async fn native_listener_requires_alpn_and_tunnel_identity() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::{
        self,
        pki_types::{CertificateDer, pem::PemObject},
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let (mut center, edge) = (Gateway::new(), Gateway::new());
    let (tls, url) = native(&center, &edge);
    center.write(&(reverse_center(&center, 1, 1) + &tls));
    center.start(&client).await;
    let addr = url.strip_prefix("tls://").unwrap();
    let cert = CertificateDer::from_pem_file(edge.directory.join("center.pem")).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let dial = |cfg| async move {
        let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect("127.0.0.1".try_into().unwrap(), socket)
            .await
    };
    config.alpn_protocols = vec![b"h2".to_vec()];
    assert!(dial(config.clone()).await.is_err());
    config.alpn_protocols = vec![b"restai-federation-h2-v1".to_vec()];
    for (node, token, permitted) in [
        ("b", "peer-a-to-b", false),
        ("c", "test-only-tunnel-token", false),
        ("b", "test-only-tunnel-token", true),
    ] {
        let mut socket = dial(config.clone()).await.unwrap();
        let mut hello = vec![255, 1, 0, token.len() as u8];
        hello.extend_from_slice(&[b'0'; 32]);
        hello.extend_from_slice(node.as_bytes());
        hello.extend_from_slice(token.as_bytes());
        socket.write_all(&hello).await.unwrap();
        socket.flush().await.unwrap();
        let ack = timeout(WAIT, socket.read_u8()).await.unwrap();
        assert_eq!(matches!(ack, Ok(1)), permitted);
    }
}

#[tokio::test]
async fn rejects_invalid_federation_transport_configs() {
    let (center, edge) = (Gateway::new(), Gateway::new());
    let base = reverse_center(&center, 1, 1);
    let edge_config = include_str!("../../examples/federation-codex-edge.toml");
    for cfg in [
        base.clone() + "websocket_connections = 1\n",
        base.clone() + &route("peer:missing"),
        base.clone() + &route("peer:b") + "api_key_env = \"TEST_UPSTREAM\"\n",
        edge_config.replace("tls://center.example.com:9443", "tls://center.example.com"),
        edge_config.replace(
            "tls://center.example.com:9443",
            "tls://center.example.com:9443/other",
        ),
        edge_config.replace(
            "tls://center.example.com:9443",
            "tcp://center.example.com:9443",
        ),
        edge_config.replace(
            "share_responses_ws_model = \"your-responses-model\"",
            "share_responses_ws_model = \"other\"",
        ),
    ] {
        edge.write(&cfg);
        assert!(
            restai::runtime::load_config(edge.directory.join("restai.toml"))
                .await
                .is_err(),
            "{cfg}"
        );
    }
}
