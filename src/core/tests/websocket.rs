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

#[tokio::test]
async fn openai_live_relays_native_audio_errors_and_fractional_final_usage() {
    use tokio_tungstenite::{accept_hdr_async, tungstenite::handshake::server};

    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = provider.local_addr().unwrap();
    let audio = r#"{ "type": "session.input_audio.append", "audio": "AAE=" }"#;
    let upstream = tokio::spawn(async move {
        let (socket, _) = provider.accept().await.unwrap();
        let mut ws = accept_hdr_async(
            socket,
            |request: &server::Request, response: server::Response| {
                assert_eq!(request.uri().path(), "/v1/live/sessions");
                assert!(request.uri().query().is_none());
                Ok(response)
            },
        )
        .await
        .unwrap();
        let start = ws.next().await.unwrap().unwrap();
        let start: Value = serde_json::from_slice(&start.into_data()).unwrap();
        assert_eq!(start["type"], "session.start");
        assert_eq!(start["session"]["model"], "gpt-live-1");
        assert_eq!(
            start["session"]["delegation"]["responses"]["model"],
            "backend"
        );
        for event in [
            json!({"type":"session.started","session":{"id":"live_test","model":"gpt-live-1"}}),
            json!({"type":"error","error":{"code":"example","message":"A command was rejected"}}),
        ] {
            ws.send(Message::Text(event.to_string().into()))
                .await
                .unwrap();
        }
        assert_eq!(
            ws.next()
                .await
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap()
                .as_str(),
            audio
        );
        for event in [
            json!({"type":"session.output_audio.delta","delta":"AAI="}),
            json!({"type":"session.input_transcript.delta","delta":"Hello"}),
            json!({"type":"session.usage.updated","usage":{"seconds":12}}),
        ] {
            ws.send(Message::Text(event.to_string().into()))
                .await
                .unwrap();
        }
        let close = ws.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&close.into_data()).unwrap()["type"],
            "session.close"
        );
        ws.send(Message::Text(
            r#"{"type":"session.closed","session":{"id":"live_test"},"usage":{"seconds":45.8}}"#
                .into(),
        ))
        .await
        .unwrap();
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let mut config = Config::default();
    config.routes.push(Route {
        path: "/v1/live/sessions".into(),
        client_protocol: "openai-live".into(),
        upstream_protocol: "openai-live".into(),
        upstream_url: format!("ws://{addr}/v1/live/sessions"),
        upstream_model: Some("gpt-live-1".into()),
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    });
    let mut invalid = config.clone();
    invalid.routes[0].upstream_url.push_str("?model=gpt-live-1");
    assert!(Gateway::new(invalid, Registry::builtins()).is_err());
    let gateway = Gateway::new(config, Registry::builtins()).unwrap();
    let stop = CancellationToken::new();
    let serving = tokio::spawn(gateway.serve(listener, stop.clone()));
    timeout(Duration::from_secs(5), async {
        let (mut ws, response) = connect_async(format!("ws://{gateway_addr}/v1/live/sessions"))
            .await.unwrap();
        assert_eq!(response.status(), 101);
        ws.send(Message::Text(json!({"type":"session.start","session":{
            "model":"gpt-live-1","delegation":{"type":"responses","responses":{"model":"backend"}}
        }}).to_string().into())).await.unwrap();
        for expected in ["session.started", "error", "session.output_audio.delta", "session.input_transcript.delta", "session.usage.updated", "session.closed"] {
            let message = ws.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_slice(&message.into_data()).unwrap();
            assert_eq!(event["type"], expected);
            match expected {
                "error" => ws.send(Message::Text(audio.into())).await.unwrap(),
                "session.usage.updated" => ws.send(Message::Text(r#"{"type":"session.close"}"#.into())).await.unwrap(),
                "session.closed" => assert_eq!(event["usage"]["seconds"], 45.8),
                _ => {}
            }
        }
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(Some(close)))) if close.code == tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal));
        upstream.await.unwrap();
    }).await.unwrap();
    stop.cancel();
    timeout(Duration::from_secs(2), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
