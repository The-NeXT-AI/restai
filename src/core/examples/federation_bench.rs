//! Loopback benchmark helpers. See docs/benchmarks/federation/run.py.
//! The CLI pair uses the stock restai binary. For the controlled pair, both
//! listeners run on one reactor in a separate center process with no relay.
#![forbid(unsafe_code)]
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Request, Response,
    body::{Frame, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use restai_gateway_runtime::native::{self, PreparedGateway};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        self,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};
use tokio_tungstenite::tungstenite::Message;

fn acceptor() -> TlsAcceptor {
    let cert = CertificateDer::from_pem_file("cert.pem").unwrap();
    let key = PrivateKeyDer::from_pem_file("key.pem").unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    TlsAcceptor::from(Arc::new(config))
}
async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: S,
    gw: Arc<PreparedGateway>,
) {
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(
            TokioIo::new(io),
            service_fn(move |r| gw.clone().handle(r, None)),
        )
        .with_upgrades()
        .await;
}
async fn listen(port: &str) -> TcpListener {
    TcpListener::bind(format!("127.0.0.1:{port}"))
        .await
        .unwrap()
}
async fn take(listener: &TcpListener) -> TcpStream {
    let s = listener.accept().await.unwrap().0;
    s.set_nodelay(true).unwrap();
    s
}
async fn inline(port: &str, wss: bool) {
    let (config, registry) = restai::runtime::load_config("center.toml").await.unwrap();
    assert!(config.listen.ip().is_loopback());
    let api = TcpListener::bind(config.listen).await.unwrap();
    let tunnel = listen(port).await;
    let resources = native::resources(&config);
    let gateway = native::prepare(config, registry, resources, None).unwrap();
    let tls = acceptor();
    loop {
        let gw = gateway.clone();
        tokio::select! {
            s=take(&api)=>{tokio::spawn(serve(s,gw));}
            s=take(&tunnel)=>{
                let tls=tls.clone();
                tokio::spawn(async move{
                    if wss {
                        if let Ok(io)=tls.accept(s).await{serve(io,gw).await;}
                    } else {
                        let _=gw.accept_federation_tls(s).await;
                    }
                });
            }
        }
    }
}
async fn proxy(port: &str, dest: &str) {
    let tls = acceptor();
    let ingress = listen(port).await;
    loop {
        let s = take(&ingress).await;
        let tls = tls.clone();
        let dest = format!("127.0.0.1:{dest}");
        tokio::spawn(async move {
            if let Ok(mut io) = tls.accept(s).await {
                let mut out = TcpStream::connect(dest).await.unwrap();
                out.set_nodelay(true).unwrap();
                let _ = tokio::io::copy_bidirectional(&mut io, &mut out).await;
            }
        });
    }
}
const DELTA: &str = "data: {\"id\":\"chatcmpl-b\",\"object\":\"chat.completion.chunk\",\"model\":\"bench\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"abcdef\"}}]}\n\n";
const DONE: &str = "data: [DONE]\n\n";
const WS_DELTA: &str =
    r#"{"type":"response.output_text.delta","delta":"abcdef","output_index":0,"content_index":0}"#;

type Body = UnsyncBoxBody<Bytes, Infallible>;
fn completion(size: usize) -> Bytes {
    Bytes::from(json!({"model":"bench","id":"chatcmpl-b","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"x".repeat(size)},"finish_reason":"stop"}]}).to_string())
}
async fn mock(http: &str, ws: &str) {
    let api = listen(http).await;
    let sessions = listen(ws).await;
    let tiny = completion(256);
    let small = completion(1024);
    let large = completion(131072);
    loop {
        tokio::select! {
            s=take(&api)=>{
                let (tiny,small,large)=(tiny.clone(),small.clone(),large.clone());
                tokio::spawn(async move{
                    let service=service_fn(move |req:Request<Incoming>|{
                        let (tiny,small,large)=(tiny.clone(),small.clone(),large.clone());
                        async move{
                            let data=req.into_body().collect().await.unwrap().to_bytes();
                            let req:Value=serde_json::from_slice(&data).unwrap();
                            let (kind,body):(_,Body)=if req["stream"]==true {
                                let stream=async_stream::stream!{
                                    let start=tokio::time::Instant::now();
                                    for i in 0..32 {
                                        if i>0 {tokio::time::sleep_until(start+Duration::from_millis(i*5)).await;}
                                        yield Ok(Frame::data(Bytes::from_static(DELTA.as_bytes())));
                                    }
                                    yield Ok(Frame::data(Bytes::from_static(DONE.as_bytes())));
                                };
                                ("text/event-stream",StreamBody::new(stream).boxed_unsync())
                            } else {
                                ("application/json",Full::new(match req["user"].as_str(){Some("big")=>large,Some("tiny")=>tiny,_=>small}).boxed_unsync())
                            };
                            Ok::<_,Infallible>(Response::builder().header("content-type",kind).body(body).unwrap())
                        }
                    });
                    let _=hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(s),service).await;
                });
            }
            s=take(&sessions)=>{
                tokio::spawn(async move{
                    let mut ws=tokio_tungstenite::accept_async(s).await.unwrap();
                    let mut n=0;
                    while let Some(Ok(Message::Text(_)))=ws.next().await{
                        n+=1;
                        for _ in 0..8 {ws.send(Message::Text(WS_DELTA.into())).await.unwrap();}
                        ws.send(Message::Text(json!({"type":"response.completed","response":{"id":format!("resp_{n}")}}).to_string().into())).await.unwrap();
                    }
                });
            }
        }
    }
}

struct Lane {
    client: reqwest::Client,
    url: String,
    body: Bytes,
    expected: Bytes,
    ws: Option<tokio_tungstenite::WebSocketStream<TcpStream>>,
}
impl Lane {
    async fn new(port: &str, case: &str) -> Self {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let addr = format!("127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let input = "i".repeat(1024);
        let (ws, body, expected) = if case == "ws" {
            let mut req = format!("ws://{addr}/v1/responses")
                .into_client_request()
                .unwrap();
            req.headers_mut()
                .insert("authorization", "Bearer client".parse().unwrap());
            let sock = TcpStream::connect(&addr).await.unwrap();
            sock.set_nodelay(true).unwrap();
            let (ws, _) = tokio_tungstenite::client_async(req, sock).await.unwrap();
            (
                Some(ws),
                json!({"type":"response.create","model":"bench","input":input}),
                Bytes::new(),
            )
        } else {
            let sse = case == "sse";
            let data = json!({"model":"edge/bench","user":case,"stream":sse,"messages":[{"role":"user","content":input}]});
            let expected = if sse {
                Bytes::from(DELTA.repeat(32) + DONE)
            } else {
                completion(match case {
                    "big" => 131072,
                    "tiny" => 256,
                    _ => 1024,
                })
            };
            (None, data, expected)
        };
        Self {
            client,
            url: format!("http://{addr}/v1/chat/completions"),
            body: body.to_string().into(),
            expected,
            ws,
        }
    }
    async fn turn(&mut self) -> (u64, u64) {
        let start = Instant::now();
        let mut first = 0;
        if let Some(ws) = &mut self.ws {
            ws.send(Message::Text(self.body.clone().try_into().unwrap()))
                .await
                .unwrap();
            for i in 0..9 {
                let event = ws.next().await.unwrap().unwrap();
                if i == 0 {
                    first = start.elapsed().as_nanos() as u64;
                }
                if i < 8 {
                    assert_eq!(event.to_text().unwrap(), WS_DELTA);
                } else {
                    assert!(event.to_text().unwrap().contains("response.completed"));
                }
            }
        } else {
            let mut r = self
                .client
                .post(&self.url)
                .bearer_auth("client")
                .header("content-type", "application/json")
                .body(self.body.clone())
                .send()
                .await
                .unwrap();
            if !r.status().is_success() {
                panic!("{} {}", r.status(), r.text().await.unwrap());
            }
            let mut n = 0;
            while let Some(chunk) = r.chunk().await.unwrap() {
                if n == 0 {
                    first = start.elapsed().as_nanos() as u64;
                }
                assert!(
                    self.expected[n..].starts_with(&chunk),
                    "unexpected payload at {n}"
                );
                n += chunk.len();
            }
            assert_eq!(n, self.expected.len());
        }
        (first, start.elapsed().as_nanos() as u64)
    }
}
async fn load(port: &str, case: &str, c: usize, ms: u64) {
    let mut lanes = futures_util::future::join_all((0..c).map(|_| Lane::new(port, case))).await;
    let warm = Instant::now() + Duration::from_millis(300);
    futures_util::future::join_all(lanes.iter_mut().map(|l| async move {
        while Instant::now() < warm {
            l.turn().await;
        }
    }))
    .await;
    println!("ready");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "go");
    let start = Instant::now();
    let end = start + Duration::from_millis(ms);
    let batches = futures_util::future::join_all(lanes.iter_mut().map(|l| async move {
        let mut samples = vec![];
        while Instant::now() < end {
            samples.push(l.turn().await);
        }
        samples
    }))
    .await;
    let elapsed = start.elapsed().as_secs_f64();
    let (mut first, mut total): (Vec<_>, Vec<_>) = batches.into_iter().flatten().unzip();
    let n = total.len();
    first.sort_unstable();
    total.sort_unstable();
    let pct = |x: &[u64], p: usize| x[(n * p).div_ceil(100) - 1] as f64 / 1e6;
    println!(
        "{}",
        json!({"seconds":elapsed,"n":n,"rate":n as f64/elapsed,
        "p50_ms":pct(&total,50),"p95_ms":pct(&total,95),"p99_ms":pct(&total,99),
        "first50_ms":pct(&first,50),"first95_ms":pct(&first,95)})
    );
    std::io::stdin().read_line(&mut line).unwrap();
}
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<_> = std::env::args().collect();
    match a[1].as_str() {
        "mock" => mock(&a[2], &a[3]).await,
        "proxy" => proxy(&a[2], &a[3]).await,
        "inline" => inline(&a[2], a[3] == "wss").await,
        "load" => load(&a[2], &a[3], a[4].parse().unwrap(), a[5].parse().unwrap()).await,
        "cert" => {
            let keys = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
            std::fs::write("cert.pem", keys.cert.pem()).unwrap();
            std::fs::write("key.pem", keys.signing_key.serialize_pem()).unwrap();
        }
        _ => panic!("unknown helper"),
    }
}
