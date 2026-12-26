#![cfg(feature = "protocol-openai")]
mod support;
use http::Response;
use restai_embed::{telemetry::ReportQueue, *};
use serde_json::{Value, json};
use std::sync::Arc;
use support::*;

fn component(meter: &str, unit: &str, amount: &str, per: &str) -> Value {
    json!({"id":meter,"meter":meter,"unit":unit,"scope":"request","maxAssets":4,"maximum":"1000000","minimum":"0","quantum":"1","rates":[{"amount":amount,"per":per,"when":{}}]})
}
fn tariff(profile: &str, components: Vec<Value>) -> Value {
    json!({"profile":profile,"version":9,"currency":"USD","components":components})
}
fn prices(url: &str, protocol: &str, cost: Value, sale: Value) -> GatewayConfig {
    let mut c = config(url);
    let r = &mut c.routes[0];
    r.upstream_model = Some("trusted".into());
    r.upstream_protocol = protocol.into();
    r.client_protocol = protocol.into();
    c.observability.enabled = true;
    c.observability.usage = true;
    c.observability.billing = serde_json::from_value(
        json!([{"protocol":protocol,"model":"trusted","origin":url,"cost":cost,"sale":sale}]),
    )
    .unwrap();
    c
}
async fn build(c: GatewayConfig) -> Result<(EmbeddedGateway, Arc<ReportQueue>)> {
    let q = Arc::new(ReportQueue::new(16)?);
    let g = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .observer(q.clone())
        .build()
        .await?;
    Ok((g, q))
}
fn chat_price() -> Value {
    tariff(
        "text-totals",
        ["usage.input.tokens", "usage.output.tokens"]
            .iter()
            .map(|m| component(m, "token", "1", "1000000"))
            .collect(),
    )
}
#[tokio::test]
async fn static_route_json_and_sse_match_without_rewriting_replies() {
    let json_reply =
        r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":10,"total_tokens":110}}"#;
    let stream_reply = format!("data: {json_reply}\n\ndata: [DONE]\n\n");
    for (stream, raw, ct) in [
        (false, json_reply, "application/json"),
        (true, stream_reply.as_str(), "text/event-stream"),
    ] {
        let server = mock({
            let reply = raw.to_string();
            move |_| {
                let reply = reply.clone();
                async move {
                    Response::builder()
                        .header("content-type", ct)
                        .body(full(reply))
                        .unwrap()
                }
            }
        })
        .await;
        let mut sale = chat_price();
        sale["components"][1]["rates"][0]["amount"] = json!("3");
        let c = prices(&server.url, "openai", chat_price(), sale);
        let (g, q) = build(c).await.unwrap();
        let response=g.handle(request_at("/custom",json!({"model":"alias","messages":[{"role":"user","content":"secret prompt"}],"stream":stream}))).await;
        assert_eq!(text(response).await, raw);
        let report = serde_json::to_value(q.pop().unwrap()).unwrap();
        assert_eq!(
            report["billing_preview"]["cost"]["amount"], "0.00011",
            "{report}"
        );
        assert_eq!(report["billing_preview"]["sale"]["amount"], "0.00013");
        assert!(report["estimated_cost"].is_null());
        assert!(!report.to_string().contains("secret prompt"));
    }
}

#[tokio::test]
async fn rerank_units_are_not_token_prices_and_media_missing_proof_is_unknown() {
    let image = tariff(
        "image-count",
        vec![component("image.output.count", "image", "0.03", "1")],
    );
    let pixels = tariff(
        "image-pixels",
        vec![component("image.output.pixels", "pixel", "0.02", "1000000")],
    );
    let units = tariff(
        "search-units",
        vec![component("rerank.search_units", "search_unit", "0.02", "1")],
    );
    let tokens = tariff(
        "rerank-tokens",
        vec![component("usage.input.tokens", "token", "1", "1000000")],
    );
    for (protocol, submitted, reply, cost, sale, amount) in [
        (
            "openai-images",
            json!({"model":"alias","prompt":"a"}),
            json!({"data":[{"url":"https://example.invalid/p1"},{"url":"https://example.invalid/p2"}]}),
            image,
            pixels,
            "0.06",
        ),
        (
            "cohere-rerank",
            json!({"model":"alias","query":"a","documents":["b"]}),
            json!({"results":[],"meta":{"billed_units":{"search_units":2}}}),
            units,
            tokens,
            "0.04",
        ),
    ] {
        let original = reply.clone();
        let server = mock(move |_| {
            let reply = reply.clone();
            async move {
                Response::builder()
                    .header("content-type", "application/json")
                    .body(json_body(reply))
                    .unwrap()
            }
        })
        .await;
        let (g, q) = build(prices(&server.url, protocol, cost, sale))
            .await
            .unwrap();
        let r = g.handle(request_at("/custom", submitted)).await;
        assert_eq!(
            serde_json::from_str::<Value>(&text(r).await).unwrap(),
            original
        );
        let report = serde_json::to_value(q.pop().unwrap()).unwrap();
        let preview = &report["billing_preview"];
        assert_eq!(preview["cost"]["amount"], amount, "{report}");
        assert_eq!(preview["sale"]["status"], "unknown");
        assert!(preview["sale"].get("amount").is_none());
        assert!(!report.to_string().contains("example.invalid"));
    }
}

#[tokio::test]
async fn disabled_or_nonmatching_price_has_no_wire_impact() {
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "application/json")
            .body(full(
                r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":10}}"#,
            ))
            .unwrap()
    })
    .await;
    for binding in [None, Some("another-model"), Some("trusted")] {
        let mut c = prices(&server.url, "openai", chat_price(), Value::Null);
        if let Some(model) = binding {
            c.observability.billing[0].model = model.into();
            c.observability.billing[0].origin = "https://other.invalid".into();
        } else {
            c.observability.billing.clear();
        }
        let (g, q) = build(c).await.unwrap();
        let response = g
            .handle(request_at(
                "/custom",
                json!({"model":"alias","messages":[{"role":"user","content":"a"}]}),
            ))
            .await;
        assert_eq!(response.status(), 200);
        drop(text(response).await);
        let report = serde_json::to_value(q.pop().unwrap()).unwrap();
        assert!(report.get("billing_preview").is_none());
        assert_eq!(report["input_tokens"], 100);
    }
}
#[tokio::test]
async fn invalid_binding_cannot_be_activated() {
    for issue in [
        "wrong-profile",
        "usage-off",
        "credentials",
        "duplicate",
        "zero-version",
        "missing-price",
    ] {
        let mut c = prices(
            "https://example.invalid",
            "openai",
            chat_price(),
            Value::Null,
        );
        let b = &mut c.observability.billing[0];
        match issue {
            "usage-off" => c.observability.usage = false,
            "credentials" => b.origin = "https://user:secret@example.invalid".into(),
            "duplicate" => {
                let mut copy = b.clone();
                copy.origin = "https://example.invalid:443/".into();
                c.observability.billing.push(copy);
            }
            "zero-version" => b.cost.as_mut().unwrap().version = 0,
            "missing-price" => b.cost = None,
            _ => b.protocol = "openai-images".into(),
        }
        assert!(build(c).await.is_err(), "{issue}");
    }
}

#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn claude_ttl_evidence_survives_conversion_and_hidden_stream_usage() {
    let mut write = component("text.input.cache_write_tokens", "token", "2.5", "1000000");
    write["scope"] = json!("asset");
    write["maxAssets"] = json!(2);
    write["rates"] = json!([{"when":{"ttlSeconds":300},"amount":"2.5","per":"1000000"},
                            {"when":{"ttlSeconds":3600},"amount":"4","per":"1000000"}]);
    let cost = tariff(
        "anthropic-ttl",
        vec![
            component("text.input.uncached_tokens", "token", "2", "1000000"),
            component("text.input.cache_read_tokens", "token", "0.2", "1000000"),
            write,
            component("text.output.tokens", "token", "8", "1000000"),
        ],
    );
    let usage = json!({"input_tokens":1000,"cache_read_input_tokens":6000,"cache_creation_input_tokens":3000,
                     "cache_creation":{"ephemeral_5m_input_tokens":2000,"ephemeral_1h_input_tokens":1000},"output_tokens":500});
    let message = json!({"id":"msg_1","model":"trusted","role":"assistant","type":"message","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":usage});
    let mut start = message.clone();
    start["usage"]["output_tokens"] = json!(0);
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    let events = [
        json!({"type":"message_start","message":start}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":500}}),
        json!({"type":"message_stop"}),
    ];
    let wire = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect::<String>();
    for client in ["openai", "anthropic"] {
        for stream in [false, true] {
            let payload = if stream {
                wire.clone()
            } else {
                message.to_string()
            };
            let server = mock(move |_| {
                let reply = payload.clone();
                async move {
                    Response::builder()
                        .header(
                            "content-type",
                            if stream {
                                "text/event-stream"
                            } else {
                                "application/json"
                            },
                        )
                        .body(full(reply))
                        .unwrap()
                }
            })
            .await;
            let mut c = prices(&server.url, "anthropic", cost.clone(), chat_price());
            c.routes[0].client_protocol = client.into();
            let (g, q) = build(c).await.unwrap();
            let response=g.handle(request_at("/custom",json!({"model":"alias","max_tokens":1000,"messages":[{"role":"user","content":"test"}],"stream":stream}))).await;
            let status = response.status();
            let reply = text(response).await;
            assert_eq!(status, 200, "{reply}");
            assert!(reply.contains("hello"));
            let report = serde_json::to_value(q.pop().unwrap()).unwrap();
            assert_eq!(
                report["billing_preview"]["cost"]["amount"], "0.0162",
                "{client} stream={stream}: {report}"
            );
            assert_eq!(report["billing_preview"]["sale"]["amount"], "0.0105");
        }
    }
}
