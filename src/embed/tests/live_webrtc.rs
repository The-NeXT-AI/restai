#![cfg(feature = "protocol-openai")]
mod support;

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use restai_embed::{
    AuthPolicy, EmbeddedGateway, GatewayConfig, LiveWebRtcConfig, MapSecrets, plugin::Registry,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use support::{json_body, mock, text};

const ISSUE: &str = "/v1/live/client_secrets";
const SESSION: &str = "/v1/live/sessions";
const ORIGIN: &str = "https://app.example.test";
const OFFER: &str = "v=0\r\ns=offer\r\n";
const ANSWER: &str = "v=0\r\ns=answer\r\n";

async fn gateway(url: &str) -> EmbeddedGateway {
    let route = restai_embed::Route {
        path: "/v1/chat/completions".into(),
        client_protocol: "openai".into(),
        upstream_protocol: "openai".into(),
        upstream_url: url.into(),
        upstream_model: Some("chat".into()),
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    };
    let config = GatewayConfig {
        routes: vec![route],
        live_webrtc: Some(LiveWebRtcConfig {
            model: "gpt-live-1".into(),
            issuer_key_env: "issuer".into(),
            api_key_env: "openai".into(),
            upstream_url: format!("{url}{SESSION}"),
            max_ttl_secs: 60,
            allowed_origins: vec![ORIGIN.into()],
        }),
        ..GatewayConfig::default()
    };
    let secrets = MapSecrets(
        [
            ("issuer".into(), "issuer-secret".into()),
            ("openai".into(), "provider-secret".into()),
            ("gateway".into(), "other-route-key".into()),
        ]
        .into(),
    );
    EmbeddedGateway::builder(config)
        .registry(Registry::builtins())
        .auth(AuthPolicy::ApiKey {
            secret: "gateway".into(),
        })
        .secrets(Arc::new(secrets))
        .build()
        .await
        .unwrap()
}

fn post(path: &str, mime: &str, bearer: &str) -> http::request::Builder {
    Request::post(path)
        .header("content-type", mime)
        .header("authorization", format!("Bearer {bearer}"))
}

async fn issue(gateway: &EmbeddedGateway, ttl: u64) -> String {
    let response = gateway
        .handle(
            post(ISSUE, "application/json", "issuer-secret")
                .body(Full::new(Bytes::from(
                    json!({"model":"gpt-live-1","ttl_secs":ttl}).to_string(),
                )))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(value["model"], "gpt-live-1");
    assert_eq!(value["session_path"], SESSION);
    assert!(value["expires_at"].as_u64().unwrap() > 0);
    value["value"].as_str().unwrap().into()
}

fn offer(key: &str, origin: &str, sdp: &'static str) -> Request<Full<Bytes>> {
    post(SESSION, "application/sdp", key)
        .header("origin", origin)
        .body(Full::new(Bytes::from_static(sdp.as_bytes())))
        .unwrap()
}

#[tokio::test]
async fn browser_grant_creates_one_pinned_session_across_concurrent_requests() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = mock({
        let calls = calls.clone();
        move |request| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::Relaxed);
                assert_eq!(request.method(), "POST");
                assert_eq!(request.uri().path(), SESSION);
                assert_eq!(request.headers()["authorization"], "Bearer provider-secret");
                assert!(!request.headers().contains_key("origin"));
                let body: Value = serde_json::from_slice(&request.into_body().collect().await.unwrap().to_bytes()).unwrap();
                assert_eq!(body, json!({
                    "session":{"model":"gpt-live-1","delegation":{"type":"client"},"client":{"data_channel":{"allowed_client_events":["session.close"]}}},
                    "transport":{"type":"webrtc","sdp":OFFER},
                }));
                Response::builder().status(201).header("content-type", "application/json")
                    .body(json_body(json!({"session":{"id":"live_test"},"transport":{"type":"webrtc","sdp":ANSWER},"debug":"provider metadata"}))).unwrap()
            }
        }
    }).await;
    let gateway = gateway(&provider.url).await;
    let options = Request::builder()
        .method("OPTIONS")
        .uri(SESSION)
        .header("origin", ORIGIN)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization,content-type",
        )
        .body(Full::new(Bytes::new()))
        .unwrap();
    let preflight = gateway.handle(options).await;
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(preflight.headers()["access-control-allow-origin"], ORIGIN);
    assert_eq!(
        preflight.headers()["access-control-allow-headers"],
        "Authorization, Content-Type"
    );

    let key = issue(&gateway, 60).await;
    assert_eq!(
        gateway
            .handle(offer(&key, "https://other.example.test", OFFER))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        gateway
            .handle(offer(&key, ORIGIN, "not an offer"))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let response = gateway
        .handle(
            post("/v1/chat/completions", "application/json", &key)
                .body(Full::new(Bytes::from_static(b"{}")))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let (first, second) = tokio::join!(
        gateway.handle(offer(&key, ORIGIN, OFFER)),
        gateway.handle(offer(&key, ORIGIN, OFFER))
    );
    let (accepted, rejected) = if first.status() == StatusCode::CREATED {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(accepted.status(), StatusCode::CREATED);
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(accepted.headers()["access-control-allow-origin"], ORIGIN);
    assert_eq!(accepted.headers()["content-type"], "application/sdp");
    assert_eq!(text(accepted).await, ANSWER);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn issuance_requires_authorized_model_and_expired_or_dispatched_grants_fail_closed() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = mock({
        let calls = calls.clone();
        move |_| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::Relaxed);
                Response::builder()
                    .status(500)
                    .body(json_body(json!({"error":"private upstream detail"})))
                    .unwrap()
            }
        }
    })
    .await;
    let gateway = gateway(&provider.url).await;
    for (key, body, expected) in [
        (
            "other-route-key",
            json!({"model":"gpt-live-1"}),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "issuer-secret",
            json!({"model":"other"}),
            StatusCode::FORBIDDEN,
        ),
        (
            "issuer-secret",
            json!({"model":"gpt-live-1","ttl_secs":61}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = gateway
            .handle(
                post(ISSUE, "application/json", key)
                    .body(Full::new(Bytes::from(body.to_string())))
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), expected);
    }
    let expiring = issue(&gateway, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(1050)).await;
    assert_eq!(
        gateway
            .handle(offer(&expiring, ORIGIN, OFFER))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let key = issue(&gateway, 60).await;
    let failed = gateway.handle(offer(&key, ORIGIN, OFFER)).await;
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    assert!(!text(failed).await.contains("private upstream detail"));
    assert_eq!(
        gateway.handle(offer(&key, ORIGIN, OFFER)).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}
