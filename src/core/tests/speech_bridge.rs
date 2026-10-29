#![cfg(feature = "protocol-openai")]
use futures_util::{SinkExt, StreamExt};
use restai::{
    config::{Config, Route},
    gateway::Gateway,
    plugin::Registry,
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    time::{Duration, timeout},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;
#[tokio::test]
async fn standalone_http_speech_uses_ws_backend_without_upgrade() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = provider.local_addr().unwrap();
    let vendor = tokio::spawn(async move {
        let (socket, _) = provider.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        let run: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        let id = run["header"]["task_id"].as_str().unwrap();
        assert_eq!(run["payload"]["model"], "fixed");
        ws.send(Message::Text(
            json!({"header":{"event":"task-started","task_id":id},"payload":{}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        for expected in ["continue-task", "finish-task"] {
            let v: Value =
                serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
            assert_eq!(v["header"]["action"], expected);
            assert_eq!(v["header"]["task_id"], id);
        }
        ws.send(Message::Binary(vec![0, 1, 2, 3].into()))
            .await
            .unwrap();
        ws.send(Message::Text(
            json!({"header":{"event":"task-finished","task_id":id},"payload":{}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener.local_addr().unwrap();
    let c = Config {
        routes: vec![Route {
            path: "/v1/audio/speech".into(),
            client_protocol: "openai-speech".into(),
            upstream_protocol: "dashscope-tts-ws".into(),
            upstream_url: format!("ws://{addr}/inference"),
            upstream_model: Some("fixed".into()),
            api_key_env: None,
            byok: false,
            stream: None,
            filters: vec![],
            portal_models: false,
        }],
        ..Default::default()
    };
    let g = Gateway::new(c, Registry::builtins()).unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(g.serve(listener, stop.clone()));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let r = client
        .post(format!("http://{addr2}/v1/audio/speech"))
        .header("content-type", "application/json")
        .body(r#"{"input":"hi","voice":"provider-voice","response_format":"pcm"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("upgrade").is_none());
    assert_eq!(r.bytes().await.unwrap().as_ref(), &[0, 1, 2, 3]);
    vendor.await.unwrap();
    drop(client);
    stop.cancel();
    timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
#[test]
fn speech_bridge_example_validates_without_secrets_or_network() {
    let c = Config::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/speech-bridge.toml"),
    )
    .unwrap();
    c.validate(&Registry::builtins()).unwrap();
    assert_eq!(c.speech_bridge.max_audio_seconds, 300);
    assert_eq!(c.routes.len(), 2);
}

#[test]
fn speech_billing_example_validates_without_secrets_or_network() {
    let c = Config::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/speech-bridge-billing.toml"),
    )
    .unwrap();
    c.validate(&Registry::builtins()).unwrap();
    let a = c.access.as_ref().unwrap().accounting.as_ref().unwrap();
    assert!(a.models.is_empty());
    assert_eq!(a.speech_models.len(), 2);
    assert_eq!(
        a.speech_models[0].pricing.unit,
        restai::billing::speech::Unit::Seconds
    );
    assert_eq!(
        a.speech_models[1].pricing.unit,
        restai::billing::speech::Unit::Characters
    );
}

#[test]
fn native_speech_examples_validate_offline_without_keys_or_journal() {
    for file in ["speech-websocket.toml", "speech-websocket-billing.toml"] {
        let c = Config::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("examples")
                .join(file),
        )
        .unwrap();
        c.validate(&Registry::builtins()).unwrap();
        assert_eq!(c.routes[0].client_protocol, "dashscope-asr-ws");
        assert_eq!(c.routes[1].client_protocol, "dashscope-tts-ws");
    }
}
#[tokio::test]
async fn standalone_native_speech_upgrade_keeps_connection_capacity_until_shutdown() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = provider.local_addr().unwrap();
    let vendor = tokio::spawn(async move {
        let (socket, _) = provider.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        let run: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        assert_eq!(run["payload"]["model"], "fixed");
        let id = run["header"]["task_id"].as_str().unwrap();
        ws.send(Message::Text(
            json!({"header":{"event":"task-started","task_id":id},"payload":{}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let c = Config {
        max_connections: 1,
        routes: vec![Route {
            path: "/asr".into(),
            client_protocol: "dashscope-asr-ws".into(),
            upstream_protocol: "dashscope-asr-ws".into(),
            upstream_url: format!("ws://{addr}"),
            upstream_model: Some("fixed".into()),
            api_key_env: None,
            byok: false,
            stream: None,
            filters: vec![],
            portal_models: false,
        }],
        ..Default::default()
    };
    let gateway = Gateway::new(c, Registry::builtins()).unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(gateway.serve(listener, stop.clone()));
    let (mut ws, response) = tokio_tungstenite::connect_async(format!("ws://{gateway_addr}/asr"))
        .await
        .unwrap();
    assert_eq!(response.status(), 101);
    ws.send(Message::Text(json!({"header":{"action":"run-task","task_id":"e6d57c2a-7b05-4f02-9150-001122334455","streaming":"duplex"},
        "payload":{"task_group":"audio","task":"asr","function":"recognition","parameters":{"format":"pcm","sample_rate":16000},"input":{}}}).to_string().into())).await.unwrap();
    let started = timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&started.into_data()).unwrap()["header"]["event"],
        "task-started"
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(100))
        .build()
        .unwrap();
    assert!(
        client
            .get(format!("http://{gateway_addr}/healthz"))
            .send()
            .await
            .is_err(),
        "speech upgrade must retain the standalone connection permit"
    );
    stop.cancel();
    let closed = timeout(Duration::from_secs(2), ws.next()).await.unwrap();
    assert!(closed.is_none() || matches!(closed, Some(Ok(Message::Close(_))) | Some(Err(_))));
    timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(3), vendor)
        .await
        .unwrap()
        .unwrap();
}
