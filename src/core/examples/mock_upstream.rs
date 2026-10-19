//! Offline Anthropic-compatible fixture, never calls an external AI service.
use bytes::Bytes;
use futures_util::Stream;
use http::{Request, Response};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    body::{Frame, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{convert::Infallible, pin::Pin, time::Duration};
type Body = UnsyncBoxBody<Bytes, Infallible>;
async fn reply(req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
    if req.uri().path() == "/healthz" {
        return Ok(Response::new(
            Full::new(Bytes::from_static(b"ok")).boxed_unsync(),
        ));
    }
    if req.uri().path() == "/policy" {
        return Ok(Response::builder()
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(br#"{"allowed":true}"#)).boxed_unsync())
            .expect("policy response"));
    }
    #[cfg(feature = "protocol-gemini")]
    let interactions = req.uri().path() == "/v1beta/interactions";
    let custom = req.uri().path() == "/custom";
    let bytes = req
        .into_body()
        .collect()
        .await
        .expect("fixture body")
        .to_bytes();
    let req: Value = restai::json::from_slice(&bytes).expect("fixture JSON");
    #[cfg(feature = "protocol-gemini")]
    if interactions {
        use restai::protocol::{Completion, Content, Delta, ProtocolAdapter, StopReason, Usage};
        let adapter = restai::protocol::interactions::Adapter;
        let usage = Usage {
            input: 5,
            output: 2,
        };
        let model = req["model"].as_str().unwrap_or("mock-model").to_owned();
        if req["stream"] == true {
            let mut encoder = adapter.stream_encoder(&model, true, 16384);
            let deltas = vec![
                Delta::Start {
                    id: "int_demo".into(),
                    model: model.clone(),
                    usage: Usage::default(),
                },
                Delta::Text("hello ".into()),
                Delta::Text("world".into()),
                Delta::Usage(usage),
                Delta::Finish(StopReason::Stop),
                Delta::End,
            ];
            let stream = async_stream::stream! {
                for delta in deltas {
                    for event in encoder.encode(delta).expect("mock interaction event") {
                        let data = format!("event: {}\ndata: {}\n\n", event.event.unwrap_or_default(), String::from_utf8(event.data.to_vec()).expect("JSON UTF8"));
                        yield Ok(Frame::data(Bytes::from(data)));
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            let stream: Pin<Box<dyn Stream<Item = Result<Frame<Bytes>, Infallible>> + Send>> =
                Box::pin(stream);
            return Ok(Response::builder()
                .header("content-type", "text/event-stream")
                .body(StreamBody::new(stream).boxed_unsync())
                .expect("mock Interactions SSE"));
        }
        let value = adapter
            .encode_response(&Completion {
                id: "int_demo".into(),
                model,
                content: vec![Content::Text("hello world".into())],
                reason: StopReason::Stop,
                usage,
            })
            .expect("mock interaction response");
        return Ok(Response::builder()
            .header("content-type", "application/json")
            .body(
                Full::new(Bytes::from(restai::json::to_vec(&value).expect("JSON"))).boxed_unsync(),
            )
            .expect("mock Interactions JSON"));
    }
    if custom {
        if req["stream"] == true {
            let events = [
                json!({"kind":"start","id":"private-demo","model":"mock-model"}),
                json!({"kind":"text","text":"hello "}),
                json!({"kind":"text","text":"world"}),
                json!({"kind":"usage","meter":{"in":5,"out":2,"cost":"0.0012","currency":"USD"}}),
                json!({"kind":"finish"}),
                json!({"kind":"end"}),
            ];
            let stream = async_stream::stream! {for value in events {
                yield Ok(Frame::data(Bytes::from(format!("event: {}\ndata: {}\n\n",value["kind"].as_str().expect("kind"),value))));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }};
            let stream: Pin<Box<dyn Stream<Item = Result<Frame<Bytes>, Infallible>> + Send>> =
                Box::pin(stream);
            return Ok(Response::builder()
                .header("content-type", "text/event-stream")
                .body(StreamBody::new(stream).boxed_unsync())
                .expect("custom stream"));
        }
        let body = json!({"request_id":"private-demo","model":"mock-model","answer":"hello world","meter":{"in":5,"out":2,"cost":"0.0012","currency":"USD"}});
        return Ok(Response::builder()
            .header("content-type", "application/json")
            .body(
                Full::new(Bytes::from(
                    restai::json::to_vec(&body).expect("custom JSON"),
                ))
                .boxed_unsync(),
            )
            .expect("custom response"));
    }
    if req["stream"] == true {
        let events = vec![
            json!({"type":"message_start","message":{"id":"msg_demo","type":"message","role":"assistant","model":"mock-model","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello "}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"world"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ];
        let stream = async_stream::stream! {for v in events{let data=format!("event: {}\ndata: {}\n\n",v["type"].as_str().expect("type"),v);yield Ok(Frame::data(Bytes::from(data)));tokio::time::sleep(Duration::from_millis(100)).await;}};
        let stream: Pin<Box<dyn Stream<Item = Result<Frame<Bytes>, Infallible>> + Send>> =
            Box::pin(stream);
        Ok(Response::builder()
            .header("content-type", "text/event-stream")
            .body(StreamBody::new(stream).boxed_unsync())
            .expect("response"))
    } else {
        let v = json!({"id":"msg_demo","type":"message","role":"assistant","model":"mock-model","content":[{"type":"text","text":"hello world"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":2}});
        Ok(Response::builder()
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(v.to_string())).boxed_unsync())
            .expect("response"))
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    let address = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:9090".into());
    let listener = tokio::net::TcpListener::bind(address).await?;
    println!("offline mock upstream: http://{}", listener.local_addr()?);
    loop {
        let (socket, _) = listener.accept().await?;
        tokio::spawn(async move {
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(socket), service_fn(reply))
                .await;
        });
    }
}
