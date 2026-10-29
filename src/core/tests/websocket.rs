#![cfg(feature = "protocol-openai")]
use futures_util::{SinkExt, StreamExt};
use restai::{
    config::{Config, Route},
    gateway::Gateway,
    plugin::Registry,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{accept_async, connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;
#[tokio::test]
async fn standalone_upgrade_pins_connection_capacity_and_obeys_shutdown() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = provider.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        let (socket, _) = provider.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        let event = ws.next().await.unwrap().unwrap();
        let event: Value = serde_json::from_slice(&event.into_data()).unwrap();
        assert_eq!(event["model"], "fixed");
        ws.send(Message::Text(
            json!({"type":"response.completed","response":{"id":"local","output":[]}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let config = Config {
        max_connections: 1,
        routes: vec![Route {
            path: "/v1/responses".into(),
            client_protocol: "openai-responses-ws".into(),
            upstream_protocol: "openai-responses-ws".into(),
            upstream_url: format!("ws://{addr}/responses"),
            upstream_model: Some("fixed".into()),
            api_key_env: None,
            byok: false,
            stream: None,
            filters: vec![],
            portal_models: false,
        }],
        ..Default::default()
    };
    let gateway = Gateway::new(config, Registry::builtins()).unwrap();
    let stop = CancellationToken::new();
    let serving = tokio::spawn(gateway.serve(listener, stop.clone()));
    let (mut ws, response) = connect_async(format!("ws://{gateway_addr}/v1/responses"))
        .await
        .unwrap();
    assert_eq!(response.status(), 101);
    ws.send(Message::Text(
        json!({"type":"response.create","input":"hi"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let event = timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&event.into_data()).unwrap()["type"],
        "response.completed"
    );
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    assert!(
        http.get(format!("http://{gateway_addr}/healthz"))
            .send()
            .await
            .is_err(),
        "upgraded socket must retain max_connections permit"
    );
    stop.cancel();
    let close = timeout(Duration::from_secs(2), ws.next()).await.unwrap();
    assert!(close.is_none() || matches!(close, Some(Ok(Message::Close(_)))));
    timeout(Duration::from_secs(2), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(2), upstream)
        .await
        .unwrap()
        .unwrap();
}
