use super::*;
use crate::{AuthPolicy, EmbeddedGateway, GatewayConfig, MapSecrets};
use std::{collections::HashMap, future::Future};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::{
    accept_hdr_async, connect_async,
    tungstenite::handshake::server::{Request as WsRequest, Response as WsResponse},
};
type Ws = WebSocketStream<TcpStream>;
const ID: &str = "e6d57c2a-7b05-4f02-9150-001122334455";
fn config(url: &str, asr: bool) -> GatewayConfig {
    let protocol = if asr {
        "dashscope-asr-ws"
    } else {
        "dashscope-tts-ws"
    };
    GatewayConfig {
        routes: vec![Route {
            path: "/ws".into(),
            client_protocol: protocol.into(),
            upstream_protocol: protocol.into(),
            upstream_url: url.into(),
            upstream_model: Some("fixed".into()),
            api_key_env: Some("upstream".into()),
            byok: false,
            stream: None,
            filters: vec![],
            portal_models: false,
        }],
        ..Default::default()
    }
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "upstream".into(),
            "vendor-secret".into(),
        )]))))
        .build()
        .await
        .unwrap()
}
#[allow(clippy::result_large_err)]
async fn mock<F, Fut>(f: F) -> (String, JoinHandle<()>)
where
    F: FnOnce(Ws) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let ws = accept_hdr_async(socket, |r: &WsRequest, s: WsResponse| {
            assert_eq!(r.headers()["authorization"], "Bearer vendor-secret");
            assert!(r.headers().get("cookie").is_none());
            assert!(r.headers().get("x-client-secret").is_none());
            assert!(r.uri().query().is_none());
            Ok(s)
        })
        .await
        .unwrap();
        f(ws).await;
    });
    (url, task)
}
async fn host(g: EmbeddedGateway) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let g = g.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let g = g.clone();
                    async move { Ok::<_, Infallible>(g.handle(request).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    (url, task)
}
async fn next<S>(ws: &mut WebSocketStream<S>) -> Message
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}
async fn json<S>(ws: &mut WebSocketStream<S>) -> Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    serde_json::from_slice(&next(ws).await.into_data()).unwrap()
}
async fn event<S>(ws: &mut WebSocketStream<S>, kind: &str)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ws.send(Message::Text(
        json!({"header":{"event":kind,"task_id":ID},"payload":{}})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
}
async fn command<S>(ws: &mut WebSocketStream<S>, action: &str, input: Value)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ws.send(Message::Text(json!({"header":{"action":action,"task_id":ID,"streaming":"duplex"},"payload":{"input":input}}).to_string().into())).await.unwrap();
}
async fn run<S>(ws: &mut WebSocketStream<S>, asr: bool)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let v = json!({"header":{"action":"run-task","task_id":ID,"streaming":"duplex"},"payload":{
        "task_group":"audio","task":if asr {"asr"} else {"tts"},"function":if asr {"recognition"} else {"SpeechSynthesizer"},
        "model":"attacker-model","parameters":{"format":"pcm","sample_rate":16000,"voice":"v","intermediate_result_enabled":true},"input":{}}});
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}
async fn stop(g: &EmbeddedGateway) {
    let report = g.control().shutdown(Duration::from_secs(3)).await;
    assert!(report.status.native_idle(), "{:?}", report.status);
}
#[tokio::test]
async fn asr_two_hop_streams_intermediate_result_before_finish_and_preserves_tokens() {
    let (upstream,vendor)=mock(|mut ws|async move {
        let request=json(&mut ws).await; assert_eq!(request["payload"]["model"],"fixed");
        assert_eq!(request["payload"]["parameters"]["intermediate_result_enabled"],true);
        event(&mut ws,"task-started").await;
        assert_eq!(next(&mut ws).await.into_data().as_ref(),&[0,0]);
        ws.send(Message::Text(json!({"header":{"event":"result-generated","task_id":ID},"payload":{"output":{"sentence":{
            "sentence_id":1,"begin_time":0,"text":"hel","sentence_end":false}}}}).to_string().into())).await.unwrap();
        // Waiting for finish here proves the partial did not require buffering the full task.
        assert_eq!(json(&mut ws).await["header"]["action"],"finish-task");
        ws.send(Message::Text(json!({"header":{"event":"task-finished","task_id":ID},"payload":{"usage":{
            "duration":1,"input_tokens":2,"output_tokens":1,"total_tokens":3}}}).to_string().into())).await.unwrap();
        let _=ws.next().await;
    }).await;
    let g = build(config(&upstream, true)).await;
    let (url, host) = host(g.clone()).await;
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("cookie", "private".parse().unwrap());
    request
        .headers_mut()
        .insert("authorization", "Bearer client-secret".parse().unwrap());
    let (mut ws, response) = connect_async(request).await.unwrap();
    assert_eq!(response.status(), 101);
    run(&mut ws, true).await;
    assert_eq!(json(&mut ws).await["header"]["event"], "task-started");
    ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
        .await
        .unwrap();
    assert_eq!(
        json(&mut ws).await["payload"]["output"]["sentence"]["text"],
        "hel"
    );
    command(&mut ws, "finish-task", json!({})).await;
    let final_ = json(&mut ws).await;
    assert_eq!(final_["payload"]["usage"]["total_tokens"], 3);
    assert!(matches!(next(&mut ws).await, Message::Close(_)));
    vendor.await.unwrap();
    stop(&g).await;
    host.abort();
}
#[tokio::test]
async fn tts_two_hop_returns_audio_before_second_text_chunk_and_finish() {
    let (upstream,vendor)=mock(|mut ws|async move {
        let request=json(&mut ws).await; assert_eq!(request["payload"]["model"],"fixed");
        event(&mut ws,"task-started").await;
        assert_eq!(json(&mut ws).await["payload"]["input"]["text"],"hello");
        ws.send(Message::Binary(Bytes::from_static(&[0]))).await.unwrap();
        assert_eq!(json(&mut ws).await["payload"]["input"]["text"]," world");
        ws.send(Message::Binary(Bytes::from_static(&[1,2,3]))).await.unwrap();
        assert_eq!(json(&mut ws).await["header"]["action"],"finish-task");
        ws.send(Message::Text(json!({"header":{"event":"task-finished","task_id":ID},"payload":{"usage":{"characters":11}}}).to_string().into())).await.unwrap();
        let _=ws.next().await;
    }).await;
    let g = build(config(&upstream, false)).await;
    let (url, host) = host(g.clone()).await;
    let (mut ws, _) = connect_async(url).await.unwrap();
    run(&mut ws, false).await;
    json(&mut ws).await;
    command(&mut ws, "continue-task", json!({"text":"hello"})).await;
    assert_eq!(next(&mut ws).await.into_data().as_ref(), &[0]);
    command(&mut ws, "continue-task", json!({"text":" world"})).await;
    assert_eq!(next(&mut ws).await.into_data().as_ref(), &[1, 2, 3]);
    command(&mut ws, "finish-task", json!({})).await;
    assert_eq!(json(&mut ws).await["payload"]["usage"]["characters"], 11);
    assert!(matches!(next(&mut ws).await, Message::Close(_)));
    vendor.await.unwrap();
    stop(&g).await;
    host.abort();
}
#[tokio::test]
async fn native_speech_holds_capacity_and_shutdown_releases_it() {
    let (upstream, vendor) = mock(|mut ws| async move {
        let _ = ws.next().await;
    })
    .await;
    let mut c = config(&upstream, true);
    c.max_inflight = 1;
    let g = build(c).await;
    let (url, host) = host(g.clone()).await;
    let (mut ws, _) = connect_async(&url).await.unwrap();
    let error = connect_async(&url).await.unwrap_err();
    assert!(matches!(error,tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status()==503));
    stop(&g).await;
    let result = timeout(Duration::from_secs(2), ws.next()).await.unwrap();
    assert!(result.is_none() || matches!(result, Some(Ok(Message::Close(_))) | Some(Err(_))));
    vendor.await.unwrap();
    host.abort();
}
#[tokio::test]
async fn invalid_native_handshakes_are_rejected_before_upstream_connect() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", provider.local_addr().unwrap());
    let g = build(config(&upstream, true)).await;
    let (url, host) = host(g.clone()).await;
    for kind in ["origin", "query", "subprotocol", "body", "duplicate"] {
        let uri = if kind == "query" {
            format!("{url}?api_key=secret")
        } else {
            url.clone()
        };
        let mut req = uri.into_client_request().unwrap();
        match kind {
            "origin" => {
                req.headers_mut()
                    .insert("origin", "https://evil.example".parse().unwrap());
            }
            "subprotocol" => {
                req.headers_mut()
                    .insert("sec-websocket-protocol", "secret".parse().unwrap());
            }
            "body" => {
                req.headers_mut()
                    .insert("content-length", "1".parse().unwrap());
            }
            "duplicate" => {
                req.headers_mut()
                    .append("authorization", "Bearer a".parse().unwrap());
                req.headers_mut()
                    .append("authorization", "Bearer b".parse().unwrap());
            }
            _ => {}
        }
        assert!(
            matches!(
                connect_async(req).await.unwrap_err(),
                tokio_tungstenite::tungstenite::Error::Http(_)
            ),
            "{kind}"
        );
    }
    assert!(
        timeout(Duration::from_millis(30), provider.accept())
            .await
            .is_err()
    );
    stop(&g).await;
    host.abort();
}
#[tokio::test]
async fn malformed_client_command_closes_without_sending_a_provider_task() {
    let (upstream, vendor) = mock(|mut ws| async move {
        assert!(matches!(next(&mut ws).await, Message::Close(_)));
    })
    .await;
    let g = build(config(&upstream, true)).await;
    let (url, host) = host(g.clone()).await;
    let (mut ws, _) = connect_async(url).await.unwrap();
    ws.send(Message::Text("{bad".into())).await.unwrap();
    assert!(matches!(next(&mut ws).await, Message::Close(_)));
    vendor.await.unwrap();
    stop(&g).await;
    host.abort();
}
#[tokio::test]
async fn task_failure_is_sanitized_and_does_not_retry() {
    let (upstream,vendor)=mock(|mut ws|async move {
        json(&mut ws).await;
        ws.send(Message::Text(json!({"header":{"event":"task-failed","task_id":ID,"error_message":"Bearer vendor-secret private"},"payload":{}}).to_string().into())).await.unwrap();
        let _=ws.next().await;
    }).await;
    let g = build(config(&upstream, true)).await;
    let (url, host) = host(g.clone()).await;
    let (mut ws, _) = connect_async(url).await.unwrap();
    run(&mut ws, true).await;
    let close = next(&mut ws).await;
    assert!(matches!(close, Message::Close(_)));
    assert!(!format!("{close:?}").contains("vendor-secret"));
    vendor.await.unwrap();
    stop(&g).await;
    host.abort();
}
#[test]
fn native_speech_requires_matching_task_protocol_and_rejects_http_reverse_bridge() {
    for asr in [true, false] {
        let c = config("wss://vendor.example/ws", asr);
        let base = c.legacy(&AuthPolicy::HostManaged);
        assert!(base.validate(&Registry::builtins()).is_ok());
        let mut c = base.clone();
        c.routes[0].upstream_protocol = "openai-transcriptions".into();
        c.routes[0].upstream_url = "https://vendor.example/ws".into();
        assert!(c.validate(&Registry::builtins()).is_err());
        let mut c = base.clone();
        c.routes[0].upstream_protocol = if asr {
            "dashscope-tts-ws"
        } else {
            "dashscope-asr-ws"
        }
        .into();
        assert!(c.validate(&Registry::builtins()).is_err());
    }
}

fn access(model: &str) -> crate::access::AccessConfig {
    use crate::access::*;
    AccessConfig {
        edge_rate: None,
        edge_buckets: 16,
        pepper_secret: "pepper".into(),
        tenants: vec![TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 2,
            max_inflight: 1,
            tokens_per_minute: None,
        }],
        keys: vec![KeyConfig {
            id: 1,
            tenant_id: 1,
            secret_ref: "client".into(),
            rate: None,
            routes: vec!["/ws".into()],
            models: vec![model.into()],
        }],
        token_models: vec![],
        accounting: None,
    }
}
async fn authorized_build(c: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([
            ("upstream".into(), "vendor-secret".into()),
            ("pepper".into(), "p".repeat(32)),
            ("client".into(), "a".repeat(64)),
        ]))))
        .build()
        .await
        .unwrap()
}
fn authorized(url: &str) -> http::Request<()> {
    let mut req = url.into_client_request().unwrap();
    req.headers_mut().insert(
        "authorization",
        format!("Bearer 1.{}", "a".repeat(64)).parse().unwrap(),
    );
    req
}
#[tokio::test]
async fn native_tenant_key_and_model_allowlist_are_checked_before_dialing() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", provider.local_addr().unwrap());
    for model in ["fixed", "other"] {
        let mut c = config(&upstream, true);
        c.access = Some(Arc::new(access(model)));
        let g = authorized_build(c).await;
        let (url, host) = host(g.clone()).await;
        let req = if model == "other" {
            authorized(&url)
        } else {
            url.into_client_request().unwrap()
        };
        let error = connect_async(req).await.unwrap_err();
        assert!(
            matches!(error,tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status()==if model=="other" {403} else {401})
        );
        stop(&g).await;
        host.abort();
    }
    assert!(
        timeout(Duration::from_millis(30), provider.accept())
            .await
            .is_err()
    );
}
struct Journal(std::path::PathBuf);
impl Journal {
    fn new() -> Self {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        Self(std::env::temp_dir().join(format!(
            "restai-speech-ws-{}-{}.jsonl",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )))
    }
}
impl Drop for Journal {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn funded_config(url: &str, asr: bool, journal: &Journal) -> GatewayConfig {
    use crate::{
        access::*,
        billing::speech::{Pricing, Unit},
    };
    let mut c = config(url, asr);
    let mut a = access("fixed");
    a.tenants[0].account_id = Some(42);
    a.accounting = Some(AccountingConfig {
        reconciliation_file: None,
        journal: journal.0.clone(),
        prewarm_accounts: vec![42],
        accounts: vec![AccountConfig {
            id: 42,
            currency: "CNY".into(),
            initial_quanta: 1_000_000_000,
            grant_quanta: 500_000_000,
            daily_spend_quanta: None,
            monthly_spend_quanta: None,
            daily_tokens: Some(1000),
            monthly_tokens: None,
        }],
        models: vec![],
        video_models: vec![],
        speech_models: vec![SpeechModelConfig {
            tariff: None,
            route: "/ws".into(),
            pricing: Pricing {
                model: "fixed".into(),
                unit: if asr { Unit::Seconds } else { Unit::Characters },
                currency: "CNY".into(),
                price_version: 7,
                per_unit: "0.001".into(),
                max_units: 100,
                billing_increment: 1,
                minimum_units: 0,
            },
        }],
        tariffs: Vec::new(),
        max_video_tasks: 10,
        max_pending: 32,
        batch_records: 16,
        flush_interval_ms: 1,
        credit_block_requests: 1,
    });
    c.access = Some(Arc::new(a));
    c
}
async fn record(g: &EmbeddedGateway, journal: &Journal) -> Value {
    timeout(Duration::from_secs(5), async {
        loop {
            if g.control()
                .status()
                .accounting
                .is_some_and(|a| a.pending == 0)
            {
                let text = std::fs::read_to_string(&journal.0).unwrap();
                for line in text.lines().rev() {
                    let v: Value = serde_json::from_str(line).unwrap();
                    if v["event"] == "Batch" {
                        for record in v["records"].as_array().unwrap().iter().rev() {
                            if record["speech"].is_object() {
                                return record.clone();
                            }
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn funded_native_asr_and_tts_settle_real_terminal_usage() {
    for asr in [true, false] {
        let journal = Journal::new();
        let (upstream, vendor) = mock(move |mut ws| async move {
            json(&mut ws).await;
            event(&mut ws, "task-started").await;
            if asr {
                assert!(matches!(next(&mut ws).await, Message::Binary(_)));
            } else {
                assert_eq!(json(&mut ws).await["payload"]["input"]["text"], "hello");
                ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
                    .await
                    .unwrap();
            }
            assert_eq!(json(&mut ws).await["header"]["action"], "finish-task");
            let usage = if asr {
                json!({"duration":2,"input_tokens":84,"output_tokens":4,"total_tokens":88})
            } else {
                json!({"characters":5})
            };
            ws.send(Message::Text(
                json!({"header":{"event":"task-finished","task_id":ID},"payload":{"usage":usage}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await;
        })
        .await;
        let g = authorized_build(funded_config(&upstream, asr, &journal)).await;
        let (url, host) = host(g.clone()).await;
        let (mut ws, _) = connect_async(authorized(&url)).await.unwrap();
        run(&mut ws, asr).await;
        json(&mut ws).await;
        if asr {
            ws.send(Message::Binary(vec![0; 32002].into()))
                .await
                .unwrap();
        } else {
            command(&mut ws, "continue-task", json!({"text":"hello"})).await;
            next(&mut ws).await;
        }
        command(&mut ws, "finish-task", json!({})).await;
        assert_eq!(json(&mut ws).await["header"]["event"], "task-finished");
        let r = record(&g, &journal).await;
        assert_eq!(r["outcome"], "final");
        let units = if asr { 2 } else { 5 };
        assert_eq!(r["speech"]["usage"]["final_units"], units);
        // 1s plus one PCM sample has a one-second lower bound. The supplier's
        // final two seconds still drive the unchanged actual charge below.
        assert_eq!(r["speech"]["usage"]["coverage_floor"], 1);
        assert_eq!(
            r["charge_peta"],
            (u128::from(units as u64) * 1_000_000_000_000).to_string()
        );
        assert_eq!(r["reserved_tokens"], 0);
        vendor.await.unwrap();
        stop(&g).await;
        host.abort();
    }
}
#[tokio::test]
async fn itemized_native_asr_settles_terminal_tokens_without_duration() {
    let journal = Journal::new();
    let (upstream, vendor) = mock(|mut ws| async move {
        json(&mut ws).await;
        event(&mut ws, "task-started").await;
        assert!(matches!(next(&mut ws).await, Message::Binary(_)));
        assert_eq!(json(&mut ws).await["header"]["action"], "finish-task");
        let terminal = json!({
            "header":{"event":"task-finished","task_id":ID},
            "payload":{"usage":{"input_tokens":84,"output_tokens":4,"total_tokens":88}}
        });
        ws.send(Message::Text(terminal.to_string().into()))
            .await
            .unwrap();
        let _ = ws.next().await;
    })
    .await;
    let mut c = funded_config(&upstream, true, &journal);
    let access = Arc::make_mut(c.access.as_mut().unwrap());
    access.tenants[0].tokens_per_minute = Some(240);
    let policy = &mut access.accounting.as_mut().unwrap().speech_models[0];
    policy.pricing.per_unit.clear();
    let component = |meter: &str, maximum: &str, amount: &str| {
        json!({
            "id":meter,"meter":meter,"unit":"token","minimum":"0","maximum":maximum,
            "quantum":"1","scope":"request","maxAssets":1,
            "rates":[{"when":{},"amount":amount,"per":"1000000"}]
        })
    };
    policy.tariff = Some(
        serde_json::from_value(json!({
            "version":7,"currency":"CNY","profile":"speech-tokens","components":[
                component("usage.input.tokens","200","4"),
                component("usage.output.tokens","40","8")
            ]
        }))
        .unwrap(),
    );
    let g = authorized_build(c).await;
    let (url, host) = host(g.clone()).await;
    let (mut ws, _) = connect_async(authorized(&url)).await.unwrap();
    run(&mut ws, true).await;
    json(&mut ws).await;
    ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
        .await
        .unwrap();
    command(&mut ws, "finish-task", json!({})).await;
    assert_eq!(json(&mut ws).await["header"]["event"], "task-finished");
    let r = record(&g, &journal).await;
    assert_eq!(r["outcome"], "final");
    assert_eq!(r["reserved_tokens"], 240);
    assert_eq!(r["charge_peta"], "368000000000");
    assert_eq!(
        r["speech"]["statement"]["lines"].as_array().unwrap().len(),
        2
    );
    vendor.await.unwrap();
    stop(&g).await;
    host.abort();
}

#[tokio::test]
async fn funded_native_disconnect_and_missing_usage_remain_unknown() {
    for missing in [true, false] {
        let journal = Journal::new();
        let (upstream, vendor) = mock(move |mut ws| async move {
            json(&mut ws).await;
            event(&mut ws, "task-started").await;
            next(&mut ws).await;
            if missing {
                json(&mut ws).await;
                event(&mut ws, "task-finished").await;
            }
            let _ = ws.next().await;
        })
        .await;
        let g = authorized_build(funded_config(&upstream, true, &journal)).await;
        let (url, host) = host(g.clone()).await;
        let (mut ws, _) = connect_async(authorized(&url)).await.unwrap();
        run(&mut ws, true).await;
        json(&mut ws).await;
        ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
            .await
            .unwrap();
        if missing {
            command(&mut ws, "finish-task", json!({})).await;
            assert!(matches!(next(&mut ws).await, Message::Close(_)));
        } else {
            ws.close(None).await.unwrap();
        }
        let r = record(&g, &journal).await;
        assert_eq!(r["outcome"], "unknown");
        assert_eq!(r["speech"]["usage"]["complete"], false);
        vendor.await.unwrap();
        stop(&g).await;
        host.abort();
    }
}
#[tokio::test]
async fn live_run_and_started_deadlines_cannot_be_extended_by_ping() {
    for run_task in [false, true] {
        let (upstream, vendor) = mock(move |mut ws| async move {
            if run_task {
                json(&mut ws).await;
            }
            let _ = ws.next().await;
        })
        .await;
        let mut c = config(&upstream, true);
        c.upstream_header_timeout_secs = 1;
        let g = build(c).await;
        let (url, host) = host(g.clone()).await;
        let (mut ws, _) = connect_async(url).await.unwrap();
        if run_task {
            run(&mut ws, true).await;
        }
        ws.send(Message::Ping(Bytes::new())).await.unwrap();
        loop {
            if matches!(next(&mut ws).await, Message::Close(_)) {
                break;
            }
        }
        vendor.await.unwrap();
        stop(&g).await;
        host.abort();
    }
}
#[tokio::test]
async fn native_session_limits_and_wrong_task_close_without_partial_success() {
    for mode in ["traffic", "wrong-task", "premature-eof"] {
        let (upstream, vendor) = mock(move |mut ws| async move {
            if mode == "traffic" {
                assert!(matches!(next(&mut ws).await, Message::Close(_)));
                return;
            }
            json(&mut ws).await;
            if mode == "wrong-task" {
                ws.send(Message::Text(
                    json!({"header":{"event":"task-started","task_id":"other"},"payload":{}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            } else if mode == "premature-eof" {
                ws.close(None).await.unwrap();
                return;
            }
            let _ = ws.next().await;
        })
        .await;
        let mut c = config(&upstream, true);
        if mode == "traffic" {
            c.speech_bridge.max_messages = 1;
        }
        let g = build(c).await;
        let (url, host) = host(g.clone()).await;
        let (mut ws, _) = connect_async(url).await.unwrap();
        run(&mut ws, true).await;
        assert!(matches!(next(&mut ws).await, Message::Close(_)));
        vendor.await.unwrap();
        stop(&g).await;
        host.abort();
    }
}

#[tokio::test]
async fn native_tenant_execution_capacity_is_held_even_before_run_task() {
    let (upstream, vendor) = mock(|mut ws| async move {
        let _ = ws.next().await;
    })
    .await;
    let mut c = config(&upstream, true);
    c.access = Some(Arc::new(access("fixed")));
    let g = authorized_build(c).await;
    let (url, host) = host(g.clone()).await;
    let (mut first, _) = connect_async(authorized(&url)).await.unwrap();
    let error = connect_async(authorized(&url)).await.unwrap_err();
    assert!(matches!(error,tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status()==429));
    first.close(None).await.unwrap();
    vendor.await.unwrap();
    stop(&g).await;
    host.abort();
}

#[tokio::test]
async fn upgraded_speech_keeps_old_generation_pinned_until_connection_ends() {
    let (upstream, vendor) = mock(|mut ws| async move {
        let _ = ws.next().await;
    })
    .await;
    let c = config(&upstream, true);
    let g = build(c.clone()).await;
    let (url, host) = host(g.clone()).await;
    let (mut ws, _) = connect_async(url).await.unwrap();
    let report = g.control().reload(c).await.unwrap();
    assert_eq!(report.live_generations, 2);
    assert_eq!(g.control().status().live_generations, 2);
    ws.close(None).await.unwrap();
    vendor.await.unwrap();
    timeout(Duration::from_secs(2), async {
        while g.control().status().live_generations != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    stop(&g).await;
    host.abort();
}
#[tokio::test]
async fn shutdown_cancels_a_provider_handshake_that_never_replies() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", provider.local_addr().unwrap());
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
    let vendor = tokio::spawn(async move {
        let (socket, _) = provider.accept().await.unwrap();
        accepted_tx.send(()).unwrap();
        let mut ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(socket, Role::Server, None).await;
        // Consume the HTTP bytes as an invalid WS frame only after shutdown.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = ws.next().await;
    });
    let g = build(config(&upstream, true)).await;
    let (url, host) = host(g.clone()).await;
    let client = tokio::spawn(connect_async(url));
    accepted_rx.await.unwrap();
    stop(&g).await;
    assert!(client.await.unwrap().is_err());
    vendor.await.unwrap();
    host.abort();
}
