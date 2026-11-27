#![cfg(feature = "protocol-cloudflare")]
mod support;
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use restai_embed::{telemetry::ReportQueue, *};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};
use support::*;

const PATH: &str = "/v1/clairic";
const UPSTREAM: &str = "/client/v4/accounts/test/ai/run/@cf/cloudflare/clairic";
const PROVIDER: &str = "cloudflare-clairic";
const OUTPUT: &[u8] = br#"{ "success":true,"result":{"model":"clairic-27b","answers":{"total":{"type":"number","value":null,"confidence":0.9,"p_null":0.99}},"truncated":false,"usage":{"input_tokens":655,"output_tokens":9,"passes":3,"state_tokens":61,"image_tokens":25,"schema_tokens":12}},"errors":[] }"#;

fn cfg(url: &str) -> GatewayConfig {
    let mut config = config(&format!("{url}{UPSTREAM}"));
    let route = &mut config.routes[0];
    route.path = PATH.into();
    route.client_protocol = PROVIDER.into();
    route.upstream_protocol = PROVIDER.into();
    route.upstream_model = Some("clairic".into());
    route.api_key_env = Some("provider".into());
    config
}

async fn build(config: GatewayConfig, reports: Arc<ReportQueue>) -> EmbeddedGateway {
    EmbeddedGateway::builder(config)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::ApiKey {
            secret: "gateway".into(),
        })
        .secrets(Arc::new(MapSecrets(
            [
                ("provider".into(), "provider-secret".into()),
                ("gateway".into(), "gateway-secret".into()),
            ]
            .into_iter()
            .collect(),
        )))
        .observer(reports)
        .build()
        .await
        .unwrap()
}

fn request(data: Value) -> Request<Full<Bytes>> {
    let mut r = request_at(PATH, data);
    r.headers_mut()
        .insert("authorization", "Bearer gateway-secret".parse().unwrap());
    r
}

#[tokio::test]
async fn native_json_preserves_inputs_answers_and_usage_in_static_and_byok_modes() {
    for (byok, usage, priced) in [
        (false, false, false),
        (false, true, false),
        (true, true, false),
        (false, true, true),
        (true, true, true),
    ] {
        let body = json!({
            "model": "client-alias",
            "fields": {"total": {"type":"number","unit":"USD"},"due":{"type":"date"}},
            "images": [{"content_type":"image/png","base64":"AA==","rotation":90}],
            "documents": ["data:application/pdf;base64,AA=="],
            "reference_date": "2026-11-11",
            "options": {"return_state_text": true},
        });
        let mut expected = body.clone();
        expected["model"] = json!("clairic");
        let server = mock(move |r| {
            let expected = expected.clone();
            async move {
                assert_eq!(r.uri().path(), UPSTREAM);
                assert_eq!(r.method(), "POST");
                assert_eq!(
                    r.headers()["authorization"],
                    if byok {
                        "Bearer caller-secret"
                    } else {
                        "Bearer provider-secret"
                    }
                );
                for name in [
                    "x-restai-upstream-key",
                    "cookie",
                    "typesafe-danger-zone-images",
                ] {
                    assert!(!r.headers().contains_key(name));
                }
                let actual: Value =
                    serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes())
                        .unwrap();
                assert_eq!(actual, expected);
                Response::builder()
                    .header("content-type", "application/json; charset=utf-8")
                    .body(full(Bytes::from_static(OUTPUT)))
                    .unwrap()
            }
        })
        .await;
        let mut config = cfg(&server.url);
        config.observability.enabled = true;
        config.observability.usage = usage;
        config.json_offload_threshold_bytes = if byok { 1 } else { 1024 };
        let price = serde_json::from_value(json!({
            "currency": "USD", "input_per_million": "0.24", "output_per_million": "0"
        }))
        .unwrap();
        if byok {
            config.routes[0].api_key_env = None;
            config.routes[0].byok = true;
            config.byok = Some(Arc::new(ByokConfig {
                header: "x-restai-upstream-key".into(),
                prices: if priced {
                    vec![ByokPrice {
                        protocol: PROVIDER.into(),
                        model: "clairic".into(),
                        origin: Some(server.url.clone()),
                        pricing: price,
                    }]
                } else {
                    vec![]
                },
            }));
        } else if priced {
            config
                .observability
                .operation_prices
                .push(restai_embed::telemetry::OperationPrice {
                    protocol: PROVIDER.into(),
                    model: "clairic".into(),
                    origin: server.url.clone(),
                    pricing: price,
                });
        }
        let reports = Arc::new(ReportQueue::new(16).unwrap());
        let g = build(config, reports.clone()).await;
        let mut req = request(body);
        for (name, value) in [
            ("x-restai-upstream-key", "caller-secret"),
            ("cookie", "session=private"),
            ("typesafe-danger-zone-images", "true"),
        ] {
            req.headers_mut().insert(name, value.parse().unwrap());
        }
        let response = g.handle(req).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "application/json; charset=utf-8"
        );
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            OUTPUT
        );
        let report = reports.pop().unwrap();
        assert_eq!(report.byok, byok);
        assert_eq!(report.usage_complete, usage);
        assert_eq!(report.input_tokens, usage.then_some(655));
        assert_eq!(report.output_tokens, usage.then_some(9));
        assert_eq!(
            report.estimated_cost.as_deref(),
            priced.then_some("0.0001572")
        );
        assert_eq!(report.cost_currency.as_deref(), priced.then_some("USD"));
    }
}

#[tokio::test]
async fn missing_model_is_inserted_and_cloudflare_errors_are_sanitized() {
    let server = mock(|r| async {
        let input: Value = serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input, json!({"model":"clairic","state":"invoice","fields":{"id":{"type":"text"}}}));
        Response::builder().status(429).header("content-type", "application/json").header("retry-after", "1")
            .body(json_body(json!({"success":false,"errors":[{"code":123,"message":"Rate limited: provider-secret"}]}))).unwrap()
    }).await;
    let g = build(cfg(&server.url), Arc::new(ReportQueue::new(16).unwrap())).await;
    let response = g
        .handle(request(
            json!({"state":"invoice","fields":{"id":{"type":"text"}}}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "1");
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["success"], false);
    let message = body["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains("Rate limited") && message.contains("[REDACTED]"));
    assert!(!message.contains("provider-secret"));
}

#[tokio::test]
async fn invalid_non_json_streaming_and_remote_media_requests_do_not_dispatch() {
    let server = mock(|_| async { panic!("invalid request must not dispatch") }).await;
    let g = build(cfg(&server.url), Arc::new(ReportQueue::new(16).unwrap())).await;
    for input in [
        json!({"state":"invoice", "fields":{}}),
        json!({"fields":{"id":{"type":"text"}}}),
        json!({"state":{},"fields":{"id":{"type":"text"}}}),
        json!({"state":"invoice","fields":{"id":{"type":"text"}},"stream":true}),
        json!({"images":["https://example.com/image.png"],"fields":{"id":{"type":"text"}}}),
        json!({"documents":[{"url":"https://example.com/a.pdf"}],"fields":{"id":{"type":"text"}}}),
    ] {
        assert_eq!(
            g.handle(request(input)).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let mut req = request(json!({"state":"invoice","fields":{"id":{"type":"text"}}}));
    req.headers_mut().insert(
        "content-type",
        "multipart/form-data; boundary=test".parse().unwrap(),
    );
    assert_eq!(g.handle(req).await.status(), StatusCode::BAD_REQUEST);
    let mut req = request(json!({"state":"invoice","fields":{"id":{"type":"text"}}}));
    *req.method_mut() = http::Method::GET;
    let response = g.handle(req).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()["allow"], "POST");
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}
