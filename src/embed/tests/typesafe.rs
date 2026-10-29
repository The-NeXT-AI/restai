#![cfg(feature = "protocol-typesafe")]
mod support;
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::*;
const PATH: &str = "/v1/systemone";
fn cfg(url: &str) -> GatewayConfig {
    let mut c = config(&format!("{url}{PATH}"));
    c.routes[0].path = PATH.into();
    c.routes[0].client_protocol = "typesafe-systemone".into();
    c.routes[0].upstream_protocol = "typesafe-systemone".into();
    c.routes[0].upstream_model = Some("jev-latest".into());
    c.routes[0].api_key_env = Some("provider".into());
    c
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::ApiKey {
            secret: "gateway".into(),
        })
        .secrets(Arc::new(MapSecrets(HashMap::from([
            ("provider".into(), "provider-secret".into()),
            ("gateway".into(), "gateway-secret".into()),
        ]))))
        .build()
        .await
        .unwrap()
}
fn input() -> Value {
    json!({"model":"alias","state":{"ticket":"Please refund the duplicate charge."},"questions":{
        "department":{"type":"choice","criteria":{"billing":"Payments","technical":"Bugs"}},
        "urgency":{"type":"score","criteria":["low","high"]},
        "refund":{"type":"noul","instructions":"Is a refund requested?"}
    },"future_option":{"opaque":true}})
}
fn reply() -> Value {
    json!({"model":"jev-resolved-version","answers":{
        "department":{"type":"choice","choice":"billing","confidence":0.9,"probabilities":{"billing":0.99,"technical":0.01}},
        "urgency":{"type":"score","score":0.2,"confidence":0.8,"legend":{"0":"low","1":"high"},"probabilities":{"0":0.8,"1":0.2}},
        "refund":{"type":"noul","noul":0.98}
    },"usage":{"input_tokens":120,"output_tokens":12},"future_metadata":["preserved"]})
}
fn request(data: Value) -> Request<Full<Bytes>> {
    let mut r = request_at(PATH, data);
    r.headers_mut()
        .insert("authorization", "Bearer gateway-secret".parse().unwrap());
    r
}
async fn value(r: Response<GatewayBody>) -> Value {
    serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap()
}
#[tokio::test]
async fn native_json_keeps_typed_answers_usage_and_separates_credentials() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let server = mock(move |r| {
        let calls = seen.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(r.uri().path(), PATH);
            assert_eq!(r.method(), "POST");
            assert_eq!(r.headers()["authorization"], "Bearer provider-secret");
            for name in [
                "cookie",
                "x-private",
                "x-restai-upstream-key",
                "typesafe-danger-zone-images",
            ] {
                assert!(!r.headers().contains_key(name), "{name}");
            }
            assert_eq!(r.headers()["typesafe-danger-zone-long-context"], "true");
            let body = r.into_body().collect().await.unwrap().to_bytes();
            let actual: Value = serde_json::from_slice(&body).unwrap();
            let mut expected = input();
            expected["model"] = json!("jev-latest");
            assert_eq!(actual, expected);
            Response::builder()
                .header("content-type", "application/json")
                .body(json_body(reply()))
                .unwrap()
        }
    })
    .await;
    let g = build(cfg(&server.url)).await;
    let mut r = request(input());
    for (name, v) in [
        ("cookie", "session=private"),
        ("x-private", "not-for-provider"),
        ("x-restai-upstream-key", "client-key"),
        ("typesafe-danger-zone-long-context", "true"),
    ] {
        r.headers_mut().insert(name, v.parse().unwrap());
    }
    let response = g.handle(r).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("x-request-id"));
    assert_eq!(value(response).await, reply());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(g.control().status().tasks.requests, 0);
    let mut r = request(input());
    r.headers_mut().remove("authorization");
    assert_eq!(g.handle(r).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn multipart_image_rewrites_first_json_part_and_preserves_image() {
    let server = mock(|r| async {
        assert_eq!(r.headers()["typesafe-danger-zone-images"],"true");
        let ct = r.headers()["content-type"].to_str().unwrap().to_owned();
        let b = protocol::operations::multipart::boundary(&ct).unwrap();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        let parts = protocol::operations::multipart::parse(&body,b).unwrap();
        assert_eq!(parts.len(),2);
        assert_eq!(parts[0].name,"request");
        let j: Value = serde_json::from_slice(&body[parts[0].data.clone()]).unwrap();
        assert_eq!(j["model"],"jev-latest");
        assert_eq!(j["assets"]["photo"]["part"],"photo");
        assert_eq!(&body[parts[1].data.clone()],b"\0\xff\x01");
        Response::builder().header("content-type","application/json").body(json_body(json!({"model":"jev-preview","answers":{"box":{"type":"box","box":{"top":0.1,"bottom":0.8,"left":0.2,"right":0.9},"confidence":null}},"usage":{"input_tokens":285,"output_tokens":20}}))).unwrap()
    }).await;
    let g = build(cfg(&server.url)).await;
    let r = Request::post(PATH)
        .header("authorization","Bearer gateway-secret")
        .header("typesafe-danger-zone-images","true")
        .header("content-type","multipart/form-data; boundary=test")
        .body(Full::new(Bytes::from_static(b"--test\r\nContent-Disposition: form-data; name=\"request\"\r\nContent-Type: application/json\r\n\r\n{\"state\":\"photo\",\"questions\":{\"box\":{\"type\":\"box\"}},\"assets\":{\"photo\":{\"type\":\"image\",\"part\":\"photo\"}}}\r\n--test\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"photo.png\"\r\nContent-Type: image/png\r\n\r\n\0\xff\x01\r\n--test--\r\n"))).unwrap();
    let response = g.handle(r).await;
    assert_eq!(response.status(), StatusCode::OK);
    let out = value(response).await;
    assert_eq!(out["answers"]["box"]["box"]["top"], 0.1);
    assert_eq!(out["usage"]["input_tokens"], 285);
}
#[tokio::test]
async fn malformed_streaming_compressed_and_ambiguous_opt_ins_never_dispatch() {
    let server = mock(|_| async { panic!("invalid requests must not dispatch") }).await;
    let g = build(cfg(&server.url)).await;
    let mut invalid = vec![
        request(json!({})),
        request(json!({"state":"text","questions":{}})),
    ];
    let mut j = input();
    j["stream"] = json!(true);
    invalid.push(request(j));
    for (name, v) in [
        ("content-encoding", "gzip"),
        ("typesafe-danger-zone-images", "false"),
        ("typesafe-danger-zone-long-context", "true, true"),
    ] {
        let mut r = request(input());
        r.headers_mut().insert(name, v.parse().unwrap());
        invalid.push(r);
    }
    let mut r = request(input());
    r.headers_mut()
        .append("typesafe-danger-zone-images", "true".parse().unwrap());
    r.headers_mut()
        .append("typesafe-danger-zone-images", "true".parse().unwrap());
    invalid.push(r);
    let mut r = request(input());
    *r.uri_mut() = "/v1/systemone?api_key=private".parse().unwrap();
    invalid.push(r);
    for r in invalid {
        let response = g.handle(r).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(value(response).await["detail"].is_string());
    }
    let mut r = request(input());
    *r.method_mut() = http::Method::GET;
    let response = g.handle(r).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()["allow"], "POST");
    drop(response);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn upstream_detail_errors_keep_status_retry_after_and_redact_credentials() {
    for (status, detail) in [
        (429, json!("rate limited provider-secret gateway-secret")),
        (
            422,
            json!([{"loc":["body","questions"],"msg":"invalid question","input":"private state"}]),
        ),
        (
            529,
            json!({"message":"temporarily overloaded","metadata":"private"}),
        ),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let server = mock(move |_| {
            let detail = detail.clone();
            let calls = seen.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .header("retry-after", "2")
                    .body(json_body(json!({"detail":detail})))
                    .unwrap()
            }
        })
        .await;
        let g = build(cfg(&server.url)).await;
        let response = g.handle(request(input())).await;
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.headers()["retry-after"], "2");
        let out = value(response).await;
        let message = out["detail"].as_str().unwrap();
        assert!(
            !message.contains("provider-secret")
                && !message.contains("gateway-secret")
                && !message.contains("private")
        );
        assert!(!message.contains("upstream returned HTTP"), "{message}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
#[tokio::test]
async fn body_size_and_fixed_model_insertion_share_existing_limits() {
    let server = mock(|_| async { panic!("oversized request must not dispatch") }).await;
    let mut c = cfg(&server.url);
    c.max_request_bytes = 256;
    let g = build(c).await;
    let mut j = input();
    j["state"] = json!("x".repeat(300));
    assert_eq!(
        g.handle(request(j)).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn dropping_native_response_releases_lifecycle() {
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "application/json")
            .body(json_body(reply()))
            .unwrap()
    })
    .await;
    let mut c = cfg(&server.url);
    c.max_inflight = 1;
    let g = build(c).await;
    let response = g.handle(request(input())).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(g.control().status().tasks.requests, 1);
    let busy = g.handle(request(input())).await;
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(busy);
    drop(response);
    assert_eq!(g.control().status().tasks.requests, 0);
    assert_eq!(value(g.handle(request(input())).await).await, reply());
}

#[tokio::test]
async fn strict_token_metering_is_not_silently_enabled() {
    let mut c = cfg("http://127.0.0.1:1");
    c.access = Some(Arc::new(access::AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![access::TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 8,
            max_inflight: 1,
            tokens_per_minute: Some(100),
        }],
        keys: vec![access::KeyConfig {
            id: 7,
            tenant_id: 1,
            secret_ref: "tenant".into(),
            rate: None,
            routes: vec![PATH.into()],
            models: vec!["jev-latest".into()],
        }],
        token_models: vec![access::TokenModelConfig {
            model: "jev-latest".into(),
            max_input_tokens: 1000,
            max_output_tokens: 100,
        }],
        accounting: None,
    }));
    let error = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .build()
        .await
        .err()
        .expect("System One has no strict metering proof");
    assert!(
        error.to_string().contains("bounded-request/trusted-usage"),
        "{error}"
    );
}

#[tokio::test]
async fn shared_tenant_multipart_cannot_bypass_resource_ownership_checks() {
    let server = mock(|_| async { panic!("shared resource reference must not dispatch") }).await;
    let mut c = cfg(&server.url);
    c.access = Some(Arc::new(access::AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![access::TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 8,
            max_inflight: 1,
            tokens_per_minute: None,
        }],
        keys: vec![access::KeyConfig {
            id: 7,
            tenant_id: 1,
            secret_ref: "tenant".into(),
            rate: None,
            routes: vec![PATH.into()],
            models: vec!["jev-latest".into()],
        }],
        token_models: vec![],
        accounting: None,
    }));
    let g = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([
            ("provider".into(), "provider-secret".into()),
            ("pepper".into(), "p".repeat(32)),
            ("tenant".into(), "a".repeat(64)),
        ]))))
        .build()
        .await
        .unwrap();
    let r = Request::post(PATH)
        .header("authorization", format!("Bearer 7.{}", "a".repeat(64)))
        .header("content-type", "multipart/form-data; boundary=x")
        .body(Full::new(Bytes::from_static(b"--x\r\nContent-Disposition: form-data; name=\"request\"\r\nContent-Type: application/json\r\n\r\n{\"state\":\"text\",\"questions\":{\"q\":{\"type\":\"noul\"}},\"previous_response_id\":\"other-tenant\"}\r\n--x--\r\n"))).unwrap();
    let response = g.handle(r).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        value(response).await["detail"]
            .as_str()
            .unwrap()
            .contains("ownership authorization")
    );
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}

#[path = "typesafe/byok.rs"]
mod byok;
