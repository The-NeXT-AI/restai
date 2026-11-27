#![cfg(feature = "protocol-openai")]
mod support;
use http::{Response, StatusCode};
use http_body_util::BodyExt;
use restai_embed::{telemetry::ReportQueue, *};
use serde_json::{Value, json};
use std::sync::Arc;
use support::*;

#[tokio::test]
async fn retrieval_rewrites_fixed_model_and_observes_native_and_converted_usage() {
    for (client, upstream, submitted, reply, counted) in [
        (
            "dashscope-embeddings",
            "dashscope-embeddings",
            json!({"model":"untrusted","input":{"contents":[{"text":"test"}]}}),
            json!({"output":{"embeddings":[]},"usage":{"input_tokens":21}}),
            Some(21),
        ),
        (
            "dashscope-rerank",
            "dashscope-rerank",
            json!({"model":"untrusted","input":{"query":"a","documents":["b"]}}),
            json!({"output":{"results":[]}}),
            None,
        ),
        (
            "openai-embeddings",
            "cohere-embeddings",
            json!({"model":"untrusted","input":"test","input_type":"search_query"}),
            json!({"embeddings":{"float":[[0.5]]},"meta":{"billed_units":{"input_tokens":31}}}),
            Some(31),
        ),
    ] {
        let server = mock(move |r| {
            let reply = reply.clone();
            async move {
                let input: Value =
                    serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes())
                        .unwrap();
                assert_eq!(input["model"], "trusted");
                Response::builder()
                    .header("content-type", "application/json")
                    .body(json_body(reply))
                    .unwrap()
            }
        })
        .await;
        let mut c = config(&server.url);
        let route = &mut c.routes[0];
        route.client_protocol = client.into();
        route.upstream_protocol = upstream.into();
        route.upstream_model = Some("trusted".into());
        c.observability.enabled = true;
        c.observability.usage = true;
        let reports = Arc::new(ReportQueue::new(8).unwrap());
        let g = EmbeddedGateway::builder(c)
            .registry(plugin::Registry::builtins())
            .auth(AuthPolicy::HostManaged)
            .observer(reports.clone())
            .build()
            .await
            .unwrap();
        let response = g.handle(request_at("/custom", submitted)).await;
        let status = response.status();
        let response = text(response).await;
        assert_eq!(status, StatusCode::OK, "{client} -> {upstream}: {response}");
        let report = reports.pop().unwrap();
        assert_eq!(report.input_tokens, counted);
        assert_eq!(report.usage_complete, counted.is_some());
    }
}
