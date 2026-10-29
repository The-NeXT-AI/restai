#![cfg(all(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
mod support;
use bytes::Bytes;
use http::Response;
use http_body::Frame;
use http_body_util::BodyExt;
use restai_embed::*;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use support::*;

fn response() -> Value {
    json!({"id":"c","model":"provider","choices":[{"index":0,"message":{"role":"assistant","reasoning_content":"思考😀","content":"回答"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":7,"total_tokens":10}})
}
fn stream_response() -> Vec<u8> {
    [json!({"id":"c","model":"provider","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"思考😀"},"finish_reason":null}]}),
        json!({"id":"c","model":"provider","choices":[{"index":0,"delta":{"content":"回答"},"finish_reason":null}]}),
        json!({"id":"c","model":"provider","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"id":"c","model":"provider","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":7,"total_tokens":10}})]
        .into_iter().flat_map(|v|format!("data: {v}\n\n").into_bytes()).chain(b"data: [DONE]\n\n".iter().copied()).collect()
}
#[tokio::test]
async fn all_four_provider_controls_and_reasoning_history_survive_native_http() {
    for (model, controls) in [
        (
            "deepseek",
            json!({"thinking":{"type":"enabled"},"reasoning_effort":"high"}),
        ),
        ("minimax", json!({"reasoning_split":true})),
        ("kimi", json!({"thinking":{"type":"enabled","keep":"all"}})),
        (
            "glm",
            json!({"thinking":{"type":"enabled","clear_thinking":false}}),
        ),
    ] {
        let seen = Arc::new(Mutex::new(None));
        let captured = seen.clone();
        let server = mock(move |req| {
            let captured = captured.clone();
            async move {
                let bytes = req.into_body().collect().await.unwrap().to_bytes();
                *captured.lock().unwrap() = Some(serde_json::from_slice::<Value>(&bytes).unwrap());
                Response::builder()
                    .header("content-type", "application/json")
                    .body(json_body(response()))
                    .unwrap()
            }
        })
        .await;
        let mut cfg = config(&format!("{}/v1/chat/completions", server.url));
        cfg.routes[0].path = "/v1/chat/completions".into();
        cfg.routes[0].client_protocol = "openai".into();
        cfg.routes[0].upstream_protocol = "openai".into();
        let g = EmbeddedGateway::builder(cfg)
            .registry(plugin::Registry::builtins())
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .unwrap();
        let mut body = json!({"model":model,"max_tokens":128,"messages":[{"role":"assistant","reasoning_content":"previous thought","content":"previous answer"},{"role":"user","content":"next"}]});
        body.as_object_mut()
            .unwrap()
            .extend(controls.as_object().unwrap().clone());
        let resp = g.handle(request_at("/v1/chat/completions", body)).await;
        assert_eq!(resp.status(), 200);
        let output: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            output["choices"][0]["message"]["reasoning_content"],
            "思考😀"
        );
        let wire = seen.lock().unwrap().clone().unwrap();
        assert_eq!(wire["messages"][0]["reasoning_content"], "previous thought");
        for (key, value) in controls.as_object().unwrap() {
            assert_eq!(&wire[key], value, "{model}/{key}");
        }
    }
}
#[tokio::test]
async fn messages_http_converts_chat_reasoning_for_json_and_fragmented_sse() {
    for streaming in [false, true] {
        let seen = Arc::new(Mutex::new(None));
        let captured = seen.clone();
        let server=mock(move|req|{let captured=captured.clone();async move {
            let bytes=req.into_body().collect().await.unwrap().to_bytes();*captured.lock().unwrap()=Some(serde_json::from_slice::<Value>(&bytes).unwrap());
            if streaming {Response::builder().header("content-type","text/event-stream").body(stream(async_stream::try_stream!{for chunk in stream_response().chunks(3){yield Frame::data(Bytes::copy_from_slice(chunk));tokio::task::yield_now().await;}})).unwrap()}
            else {Response::builder().header("content-type","application/json").body(json_body(response())).unwrap()}
        }}).await;
        let mut cfg = config(&format!("{}/v1/chat/completions", server.url));
        cfg.routes[0].path = "/v1/messages".into();
        cfg.routes[0].client_protocol = "anthropic".into();
        cfg.routes[0].upstream_protocol = "openai".into();
        let g = EmbeddedGateway::builder(cfg)
            .registry(plugin::Registry::builtins())
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .unwrap();
        let req = json!({"model":"alias","max_tokens":4096,"stream":streaming,"thinking":{"type":"enabled","budget_tokens":2048},"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"previous thought"},{"type":"text","text":"previous answer"}]},{"role":"user","content":"next"}]});
        let resp = g.handle(request_at("/v1/messages", req)).await;
        assert_eq!(resp.status(), 200);
        let output = resp.into_body().collect().await.unwrap().to_bytes();
        if streaming {
            let text = std::str::from_utf8(&output).unwrap();
            assert!(text.contains("thinking_delta"), "{text}");
            assert!(text.contains("思考😀"));
            assert!(text.contains("text_delta"));
            assert!(text.contains("message_stop"));
        } else {
            let value: Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(
                value["content"][0],
                json!({"type":"thinking","thinking":"思考😀"})
            );
            assert_eq!(value["content"][1]["text"], "回答");
        }
        let wire = seen.lock().unwrap().clone().unwrap();
        assert_eq!(wire["messages"][0]["reasoning_content"], "previous thought");
        assert_eq!(wire["thinking"]["budget_tokens"], 2048);
    }
}
