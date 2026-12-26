#![allow(dead_code)]
use bytes::Bytes;
use futures_util::Stream;
use http::{Request, Response};
use http_body::Frame;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::Incoming;
use restai_embed::{
    protocol::{
        Completion, Content, Delta, GenerateRequest, ProtocolAdapter, StopReason, StreamDecoder,
        StreamEncoder, Usage,
    },
    *,
};
use serde_json::{Value, json};
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub type MockBody = UnsyncBoxBody<Bytes, Error>;
pub fn full(data: impl Into<Bytes>) -> MockBody {
    Full::new(data.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}
pub fn json_body(data: Value) -> MockBody {
    full(serde_json::to_vec(&data).unwrap())
}
pub fn stream(s: impl Stream<Item = Result<Frame<Bytes>>> + Send + 'static) -> MockBody {
    StreamBody::new(Box::pin(s)).boxed_unsync()
}
pub struct Server {
    pub url: String,
    pub accepted: Arc<AtomicUsize>,
    stop: CancellationToken,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
pub async fn mock<F, Fut>(f: F) -> Server
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response<MockBody>> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let cancelled = stop.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let f = Arc::new(f);
    tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = cancelled.cancelled() => break,
                Some(_) = connections.join_next(), if !connections.is_empty() => {},
                result = listener.accept() => {
                    let (socket, _) = result.unwrap();
                    count.fetch_add(1, Ordering::SeqCst);
                    let f = f.clone();
                    connections.spawn(async move {
                        let service = hyper::service::service_fn(move |r| {
                            let f = f.clone(); async move { Ok::<_, std::convert::Infallible>(f(r).await) }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(socket), service).await;
                    });
                }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    });
    Server {
        url,
        accepted,
        stop,
    }
}
#[derive(Default)]
pub struct Private;
impl ProtocolAdapter for Private {
    fn name(&self) -> &str {
        "private"
    }
    fn decode_request(&self, v: Value) -> Result<GenerateRequest> {
        Ok(GenerateRequest {
            openai_options: None,
            generation_options: Default::default(),
            reasoning: None,
            model: v["model"].as_str().unwrap_or("test").into(),
            messages: vec![],
            stream: v["stream"].as_bool().unwrap_or(false),
            max_tokens: Some(32),
            temperature: None,
            top_p: None,
            stop: vec![],
            tools: vec![],
            tool_choice: None,
            parallel_tool_calls: None,
            output_format: None,
            legacy_function_calls: false,
            verbosity: None,
            include_usage: false,
        })
    }
    fn encode_request(&self, r: &GenerateRequest) -> Result<Value> {
        Ok(json!({"model":r.model,"stream":r.stream}))
    }
    fn decode_response(&self, v: Value) -> Result<Completion> {
        Ok(Completion {
            openai_metadata: None,
            id: "test".into(),
            model: v["model"].as_str().unwrap_or("upstream").into(),
            content: vec![Content::Text(v["text"].as_str().unwrap_or("ok").into())],
            reason: StopReason::Stop,
            usage: Usage::default(),
        })
    }
    fn encode_response(&self, r: &Completion) -> Result<Value> {
        let text = r
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<String>();
        Ok(json!({"model":r.model,"text":text}))
    }
    fn stream_decoder(&self, _: usize) -> Box<dyn StreamDecoder> {
        Box::new(Decoder(false))
    }
    fn stream_encoder(&self, _: &str, _: bool, _: usize) -> Box<dyn StreamEncoder> {
        Box::new(Encoder)
    }
}
struct Decoder(bool);
impl StreamDecoder for Decoder {
    fn decode(&mut self, e: sse::Event) -> Result<Vec<Delta>> {
        if e.data == "[DONE]" {
            self.0 = true;
            Ok(vec![Delta::Finish(StopReason::Stop), Delta::End])
        } else {
            Ok(vec![Delta::Text(
                String::from_utf8_lossy(&e.data).into_owned(),
            )])
        }
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        if self.0 {
            Ok(vec![])
        } else {
            Err(Error::Protocol("truncated test stream".into()))
        }
    }
    fn is_complete(&self) -> bool {
        self.0
    }
}
struct Encoder;
impl StreamEncoder for Encoder {
    fn encode(&mut self, d: Delta) -> Result<Vec<sse::Event>> {
        Ok(match d {
            Delta::Text(t) => vec![sse::Event::data(t)],
            Delta::End => vec![sse::Event::data("[DONE]")],
            _ => vec![],
        })
    }
}
pub fn registry() -> plugin::Registry {
    let mut r = plugin::Registry::default();
    r.register_adapter(Arc::new(Private)).unwrap();
    r
}
pub fn route(url: &str) -> Route {
    Route {
        path: "/custom".into(),
        client_protocol: "private".into(),
        upstream_protocol: "private".into(),
        upstream_url: url.into(),
        upstream_model: None,
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    }
}
pub fn config(url: &str) -> GatewayConfig {
    GatewayConfig {
        routes: vec![route(url)],
        ..GatewayConfig::default()
    }
}
pub async fn gateway(config: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(config)
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap()
}
pub fn request(stream: bool) -> Request<Full<Bytes>> {
    request_at("/custom", json!({"model":"client-model","stream":stream}))
}
pub fn request_at(path: &str, data: Value) -> Request<Full<Bytes>> {
    Request::post(path)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(serde_json::to_vec(&data).unwrap())))
        .unwrap()
}
pub async fn text<B>(response: Response<B>) -> String
where
    B: http_body::Body,
    B::Error: std::fmt::Debug,
{
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}
pub async fn until(mut f: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}
pub async fn reply_server() -> Server {
    mock(|_| async { Response::new(json_body(json!({"text":"hello"}))) }).await
}
