use super::*;
use crate::kernel::billing::realtime::{Modality, Pricing};
use crate::{
    AuthPolicy, EmbeddedGateway, GatewayConfig, MapSecrets, access::*, websocket::ModelPolicy,
};
use std::{collections::HashMap, path::PathBuf, sync::atomic::AtomicUsize};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::handshake::server::{Request as WsRequest, Response as WsResponse},
};
static TEMP: AtomicUsize = AtomicUsize::new(0);

#[tokio::test]
async fn websocket_proxy_auth_and_invalid_upgrade() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    for secure in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://user:pass@{}", listener.local_addr().unwrap());
        let mut config = Config::default();
        let uri = if secure {
            config.upstream_proxy.https = Some(proxy);
            "wss://socket.invalid/v1/responses"
        } else {
            config.upstream_proxy.http = Some(proxy);
            "ws://socket.invalid/v1/responses"
        };
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
            }
            let response = if secure {
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n"
            } else {
                // A proxy cannot turn an unverified 101 into a socket.
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: incorrect\r\n\r\n"
            };
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            headers
        });
        let mut request = uri.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("authorization", "Bearer origin".parse().unwrap());
        let result = connect_websocket(request, WebSocketConfig::default(), &config).await;
        assert!(result.is_err());
        let headers = tokio::time::timeout(Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
        assert!(headers.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("proxy-authorization")
                    && value.trim() == "Basic dXNlcjpwYXNz"
            })
        }));
        let headers = headers.to_ascii_lowercase();
        if secure {
            assert!(headers.starts_with("connect socket.invalid:443 "));
            assert!(!headers.contains("bearer origin"));
        } else {
            assert!(headers.starts_with("get http://socket.invalid/v1/responses "));
            assert!(headers.contains("\r\nauthorization: bearer origin\r\n"));
        }
    }
}

fn policy(protocol: Protocol) -> ModelPolicy {
    ModelPolicy {
        metered_plan: None,
        model: "model".into(),
        protocol,
        price_version: 1,
        max_input_tokens: 1000,
        max_output_tokens: 1000,
        max_responses: if protocol == Protocol::GeminiLive {
            1
        } else {
            2
        },
        pricing: Pricing {
            currency: "USD".into(),
            input_per_million: [(Modality::Text, "2".into()), (Modality::Audio, "8".into())].into(),
            cached_input_per_million: [
                (Modality::Text, "0.2".into()),
                (Modality::Audio, "0.5".into()),
            ]
            .into(),
            output_per_million: [(Modality::Text, "4".into()), (Modality::Audio, "16".into())]
                .into(),
        },
    }
}
fn response_usage() -> Value {
    json!({"input_tokens":10,"output_tokens":5,"total_tokens":15,"input_tokens_details":{"cached_tokens":2}})
}
fn realtime_usage() -> Value {
    json!({"input_tokens":30,"output_tokens":7,"total_tokens":37,
    "input_token_details":{"text_tokens":10,"audio_tokens":20,"cached_tokens":5,
        "cached_tokens_details":{"text_tokens":4,"audio_tokens":1}},"output_token_details":{"text_tokens":3,"audio_tokens":4}})
}
fn google_usage(input: u64, output: u64) -> Value {
    json!({"promptTokenCount":input,"responseTokenCount":output,"totalTokenCount":input+output,
    "promptTokensDetails":[{"modality":"AUDIO","tokenCount":input}],"responseTokensDetails":[{"modality":"AUDIO","tokenCount":output}]})
}
fn meter(protocol: Protocol) -> Meter {
    Meter::new(protocol, "model", Some(policy(protocol)), true, true)
}
#[test]
fn meter_replay_is_idempotent_and_context_is_charged_each_response() {
    let mut m = meter(Protocol::OpenaiResponsesWs);
    let mut create = json!({"type":"response.create","input":"hello"});
    m.client(&mut create).unwrap();
    let done = json!({"type":"response.completed","response":{"id":"r1","usage":response_usage()}});
    m.server(&done).unwrap();
    m.server(&done).unwrap();
    assert_eq!(m.completed, 1);
    m.client(&mut json!({"type":"response.create","input":"next","previous_response_id":"r1"}))
        .unwrap();
    m.server(&json!({"type":"response.completed","response":{"id":"r2","usage":response_usage()}}))
        .unwrap();
    assert_eq!(m.usage.input.text, 20);
    assert_eq!(m.completed, 2);
    assert!(m.complete());
    assert_eq!(
        policy(Protocol::OpenaiResponsesWs)
            .pricing
            .cost(&m.usage)
            .unwrap(),
        72_800_000_000
    );
    assert!(
        m.client(&mut json!({"type":"response.create","input":"over budget"}))
            .is_err()
    );
}
#[test]
fn terminal_conflict_unknown_usage_and_unowned_state_fail_closed() {
    let mut m = meter(Protocol::OpenaiResponsesWs);
    assert!(
        m.client(
            &mut json!({"type":"response.create","input":"x","previous_response_id":"other-tenant"})
        )
        .is_err()
    );
    assert!(
        m.client(
            &mut json!({"type":"response.create","input":"x","tools":[{"type":"web_search"}]})
        )
        .is_err()
    );
    assert!(m.client(&mut json!({"type":"response.create","input":[{"role":"user","content":[{"type":"input_image","image_url":"https://example.invalid"}]}]})).is_err());
    m.client(&mut json!({"type":"response.create","input":"x"}))
        .unwrap();
    assert!(!m.complete());
    assert!(
        m.server(&json!({"type":"response.completed","response":{"id":"r","usage":null}}))
            .is_err()
    );
    assert!(!m.complete());
    m.server(&json!({"type":"response.completed","response":{"id":"r","usage":response_usage()}}))
        .unwrap();
    let mut conflict = response_usage();
    conflict["input_tokens"] = json!(11);
    conflict["total_tokens"] = json!(16);
    assert!(
        m.server(&json!({"type":"response.completed","response":{"id":"r","usage":conflict}}))
            .is_err()
    );
    assert!(!m.complete());
}
#[test]
fn gemini_periodic_snapshots_are_not_summed_and_early_eof_is_unknown() {
    let mut m = meter(Protocol::GeminiLive);
    m.client(&mut json!({"setup":{"model":"models/model"}}))
        .unwrap();
    m.client(&mut json!({"clientContent":{"turns":[{"role":"user","parts":[{"text":"hello"}]}],"turnComplete":true}})).unwrap();
    m.server(&json!({"usageMetadata":google_usage(10,2)}))
        .unwrap();
    assert!(!m.complete());
    m.server(&json!({"usageMetadata":google_usage(10,4)}))
        .unwrap();
    assert!(!m.complete());
    m.server(&json!({"serverContent":{"turnComplete":true},"usageMetadata":google_usage(10,5)}))
        .unwrap();
    assert!(m.complete());
    assert_eq!(m.usage.input.audio, 10);
    assert_eq!(m.usage.output.audio, 5);
    assert_eq!(m.completed, 1);
    assert!(
        m.client(&mut json!({"clientContent":{"turnComplete":true}}))
            .is_err()
    );
}
#[test]
fn realtime_disables_auto_responses_and_extra_transcription_fees() {
    let m = meter(Protocol::OpenaiRealtime);
    let initial = m.initial().unwrap().unwrap();
    assert_eq!(
        initial.pointer("/session/audio/input/turn_detection"),
        Some(&Value::Null)
    );
    let mut m = m;
    assert!(m.client(&mut json!({"type":"session.update","session":{"audio":{"input":{"transcription":{"model":"transcribe"}}}}})).is_err());
    m.client(&mut json!({"type":"input_audio_buffer.append","audio":"AAAA"}))
        .unwrap();
    assert!(!m.complete());
    m.client(&mut json!({"type":"response.create"})).unwrap();
    assert!(m.client(&mut json!({"type":"response.create"})).is_err());
    m.server(&json!({"type":"response.done","response":{"id":"r","status":"cancelled","usage":realtime_usage()}})).unwrap();
    assert!(m.complete());
    assert_eq!(m.usage.output.audio, 4);
}
fn config(url: &str, protocol: Protocol) -> GatewayConfig {
    let mut c = GatewayConfig::default();
    c.routes.push(crate::Route {
        path: "/ws".into(),
        client_protocol: protocol.name().into(),
        upstream_protocol: protocol.name().into(),
        upstream_url: url.into(),
        upstream_model: Some("model".into()),
        api_key_env: Some("upstream".into()),
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    });
    if !matches!(
        protocol,
        Protocol::OpenaiLive | Protocol::GeminiLiveInteractions
    ) {
        c.websocket.models.push(policy(protocol));
    }
    c.stream_idle_timeout_secs = 5;
    c.max_stream_secs = 10;
    c.heartbeat_secs = 1;
    c
}
fn access(path: PathBuf) -> AccessConfig {
    AccessConfig {
        edge_rate: None,
        edge_buckets: 16,
        pepper_secret: "pepper".into(),
        tenants: vec![TenantConfig {
            id: 1,
            account_id: Some(42),
            rate: None,
            max_reading: 4,
            max_inflight: 2,
            tokens_per_minute: Some(10000),
        }],
        keys: vec![KeyConfig {
            id: 7,
            tenant_id: 1,
            secret_ref: "key".into(),
            rate: None,
            routes: vec!["/ws".into()],
            models: vec!["model".into()],
        }],
        token_models: vec![],
        accounting: Some(AccountingConfig {
            reconciliation_file: None,
            prewarm_accounts: vec![42],
            journal: path,
            accounts: vec![AccountConfig {
                id: 42,
                currency: "USD".into(),
                initial_quanta: 1_000_000_000,
                grant_quanta: 100_000_000,
                daily_spend_quanta: None,
                monthly_spend_quanta: None,
                daily_tokens: Some(100000),
                monthly_tokens: None,
            }],
            models: vec![ModelConfig {
                model: "model".into(),
                price_version: 1,
                max_input_tokens: 1000,
                max_output_tokens: 1000,
                pricing: crate::kernel::Pricing {
                    currency: "USD".into(),
                    input_per_million: Some("2".into()),
                    output_per_million: Some("4".into()),
                    cached_input_per_million: Some("0.2".into()),
                    cache_creation_per_million: None,
                    cache_writes: None,
                    context_tiers: None,
                    media_tiers: None,
                    max_units: None,
                    minimum_units: None,
                },
            }],
            speech_models: vec![],
            video_models: vec![],
            tariffs: Vec::new(),
            max_video_tasks: 10,
            max_pending: 16,
            batch_records: 8,
            flush_interval_ms: 1,
            credit_block_requests: 1,
        }),
    }
}
fn secrets() -> MapSecrets {
    MapSecrets(HashMap::from([
        ("pepper".into(), "p".repeat(32)),
        ("key".into(), "a".repeat(64)),
        ("upstream".into(), "provider-secret".into()),
    ]))
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    let funded = c.access.is_some();
    let b = EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .secrets(Arc::new(secrets()));
    if funded {
        b.build().await.unwrap()
    } else {
        b.auth(AuthPolicy::HostManaged).build().await.unwrap()
    }
}
async fn host(g: EmbeddedGateway) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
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
    (format!("ws://{addr}/ws"), task)
}
async fn next_json<S>(ws: &mut WebSocketStream<S>) -> Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let message = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_slice(&message.into_data()).unwrap()
}
async fn send<S>(ws: &mut WebSocketStream<S>, v: Value)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}
async fn wait_record(g: &EmbeddedGateway, path: &PathBuf) -> Value {
    timeout(Duration::from_secs(5), async {
        loop {
            if g.control()
                .status()
                .accounting
                .is_some_and(|a| a.pending == 0 && a.settled + a.unknown > 0)
            {
                let data = std::fs::read_to_string(path).unwrap();
                for line in data.lines() {
                    let v: Value = serde_json::from_str(line).unwrap();
                    if v["event"] == "Batch" {
                        return v["records"][0].clone();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}
// tungstenite's handshake callback fixes the error type to an unboxed HTTP response.
#[allow(clippy::result_large_err)]
async fn funded_roundtrip(protocol: Protocol, drop_early: bool) -> (Value, PathBuf) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(socket, move |req: &WsRequest, res: WsResponse| {
            assert!(req.headers().get("cookie").is_none());
            assert!(req.headers().get("x-client-secret").is_none());
            if protocol == Protocol::GeminiLive {
                assert_eq!(req.headers()["x-goog-api-key"], "provider-secret");
            } else {
                assert_eq!(req.headers()["authorization"], "Bearer provider-secret");
            }
            if protocol == Protocol::OpenaiRealtime {
                assert_eq!(req.uri().query(), Some("model=model"));
            }
            Ok(res)
        })
        .await
        .unwrap();
        if protocol == Protocol::OpenaiRealtime {
            let initial = next_json(&mut ws).await;
            assert_eq!(
                initial["session"]["audio"]["input"]["turn_detection"],
                Value::Null
            );
            send(
                &mut ws,
                json!({"type":"session.updated","session":initial["session"]}),
            )
            .await;
        }
        let request = next_json(&mut ws).await;
        if protocol == Protocol::GeminiLive {
            assert_eq!(request["setup"]["model"], "models/model");
            assert_eq!(
                request["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
                true
            );
            send(&mut ws, json!({"setupComplete":{}})).await;
            let _ = next_json(&mut ws).await;
        } else if protocol == Protocol::OpenaiResponsesWs {
            assert_eq!(request["model"], "model");
            assert_eq!(request["store"], false);
        }
        if drop_early {
            drop(ws);
            return;
        }
        match protocol {
            Protocol::OpenaiLive | Protocol::GeminiLiveInteractions => unreachable!("Live does not use token accounting"),
            Protocol::OpenaiResponsesWs=>send(&mut ws,json!({"type":"response.completed","response":{"id":"response-1","usage":response_usage()}})).await,
            Protocol::OpenaiRealtime=>send(&mut ws,json!({"type":"response.done","response":{"id":"response-1","status":"completed","usage":realtime_usage()}})).await,
            Protocol::GeminiLive=>{
                send(&mut ws,json!({"usageMetadata":google_usage(10,2)})).await;
                send(&mut ws,json!({"serverContent":{"turnComplete":true},"usageMetadata":google_usage(10,5)})).await;
            }
        }
        let _ = ws.next().await;
    });
    let path = std::env::temp_dir().join(format!(
        "restai-ws-{}-{}.jsonl",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut c = config(&format!("ws://{addr}/vendor"), protocol);
    c.access = Some(Arc::new(access(path.clone())));
    let g = build(c).await;
    let (url, host) = host(g.clone()).await;
    let mut req = url.into_client_request().unwrap();
    req.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    req.headers_mut()
        .insert("cookie", "private-cookie".parse().unwrap());
    req.headers_mut()
        .insert("x-client-secret", "private".parse().unwrap());
    let (mut ws, response) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(response.status(), 101);
    match protocol {
        Protocol::OpenaiLive | Protocol::GeminiLiveInteractions => {
            unreachable!("Live does not use token accounting")
        }
        Protocol::OpenaiResponsesWs => {
            send(&mut ws, json!({"type":"response.create","input":"hi"})).await
        }
        Protocol::OpenaiRealtime => {
            let _ = next_json(&mut ws).await;
            send(&mut ws, json!({"type":"response.create"})).await;
        }
        Protocol::GeminiLive => {
            send(&mut ws, json!({"setup":{"model":"models/model"}})).await;
            let _ = next_json(&mut ws).await;
            send(&mut ws,json!({"clientContent":{"turns":[{"role":"user","parts":[{"text":"hi"}]}],"turnComplete":true}})).await;
        }
    }
    if drop_early {
        let _ = timeout(Duration::from_secs(3), ws.next()).await;
    } else {
        let _ = next_json(&mut ws).await;
        if protocol == Protocol::GeminiLive {
            let _ = next_json(&mut ws).await;
        }
        let _ = ws.close(None).await;
    }
    let record = wait_record(&g, &path).await;
    upstream.await.unwrap();
    let report = g.control().shutdown(Duration::from_secs(3)).await;
    assert!(report.status.native_idle(), "{:?}", report.status);
    host.abort();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("provider-secret"));
    assert!(!text.contains("private-cookie"));
    (record, path)
}
#[tokio::test]
async fn responses_ws_uses_real_upgrade_and_durable_exact_charge() {
    let (r, path) = funded_roundtrip(Protocol::OpenaiResponsesWs, false).await;
    assert_eq!(r["outcome"], "final");
    assert_eq!(r["charge_peta"], "36400000000");
    assert_eq!(r["realtime"]["observed"]["cached"]["text"], 2);
    assert_eq!(r["usage"]["input"], 10);
    std::fs::remove_file(path).unwrap();
}
#[tokio::test]
async fn realtime_audio_and_cached_modalities_settle_not_as_text() {
    let (r, path) = funded_roundtrip(Protocol::OpenaiRealtime, false).await;
    assert_eq!(r["outcome"], "final");
    assert_eq!(r["charge_peta"], "241300000000");
    assert_eq!(r["realtime"]["observed"]["output"]["audio"], 4);
    std::fs::remove_file(path).unwrap();
}
#[tokio::test]
async fn gemini_live_periodic_usage_commits_only_final_snapshot() {
    let (r, path) = funded_roundtrip(Protocol::GeminiLive, false).await;
    assert_eq!(r["outcome"], "final");
    assert_eq!(r["charge_peta"], "160000000000");
    assert_eq!(r["usage"]["input"], 10);
    assert_eq!(r["usage"]["output"], 5);
    std::fs::remove_file(path).unwrap();
}
#[tokio::test]
async fn abrupt_upstream_close_keeps_full_hold_unknown() {
    let (r, path) = funded_roundtrip(Protocol::OpenaiResponsesWs, true).await;
    assert_eq!(r["outcome"], "unknown");
    assert!(r["charge_peta"].is_null());
    assert_eq!(r["reserved_tokens"], 2000);
    assert!(r["reserved_quanta"].as_u64().unwrap() > 0);
    std::fs::remove_file(path).unwrap();
}
#[tokio::test]
async fn auth_origin_and_model_rejections_never_dial_upstream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut c = config(&format!("ws://{addr}/vendor"), Protocol::OpenaiResponsesWs);
    let mut p = access(std::env::temp_dir().join("unused"));
    p.accounting = None;
    p.tenants[0].account_id = None;
    p.tenants[0].tokens_per_minute = None;
    c.access = Some(Arc::new(p));
    let g = build(c).await;
    let (url, task) = host(g.clone()).await;
    for (auth, origin, suffix, status) in [
        (false, false, "", 401),
        (true, true, "", 403),
        (true, false, "?model=wrong", 400),
    ] {
        let mut req = format!("{url}{suffix}").into_client_request().unwrap();
        if auth {
            req.headers_mut().insert(
                "authorization",
                format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
            );
        }
        if origin {
            req.headers_mut()
                .insert("origin", "https://untrusted.example".parse().unwrap());
        }
        let error = tokio_tungstenite::connect_async(req).await.unwrap_err();
        assert!(
            matches!(error,tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status().as_u16()==status),
            "{error:?}"
        );
    }
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    task.abort();
    assert!(
        g.control()
            .shutdown(Duration::from_secs(1))
            .await
            .status
            .native_idle()
    );
}

#[test]
fn config_rejects_missing_prices_conflicting_bindings_and_insecure_transport() {
    let mut c = config("ws://127.0.0.1:9/vendor", Protocol::OpenaiRealtime)
        .legacy(&AuthPolicy::HostManaged);
    c.access = Some(Arc::new(access(
        std::env::temp_dir().join("not-opened-ws-validation"),
    )));
    assert!(c.validate(&Registry::builtins()).is_ok());
    let mut x = c.clone();
    x.websocket.models.clear();
    assert!(x.validate(&Registry::builtins()).is_err());
    let mut x = c.clone();
    x.websocket.models[0].price_version = 2;
    assert!(x.validate(&Registry::builtins()).is_err());
    let mut x = c.clone();
    x.websocket.models[0].pricing.currency = "EUR".into();
    assert!(x.validate(&Registry::builtins()).is_err());
    let mut x = c.clone();
    x.routes[0].upstream_url = "ws://example.com/vendor".into();
    assert!(x.validate(&Registry::builtins()).is_err());
    let mut x = c.clone();
    x.routes[0].upstream_url = "wss://example.com/vendor?api_key=secret".into();
    assert!(x.validate(&Registry::builtins()).is_err());
    let mut x = c.clone();
    x.routes[0].upstream_protocol = "gemini-live".into();
    assert!(x.validate(&Registry::builtins()).is_err());
    let mut x = c.clone();
    x.websocket.allowed_origins.push("*".into());
    assert!(x.validate(&Registry::builtins()).is_err());
    let mut x = c.clone();
    x.websocket.models[0]
        .pricing
        .input_per_million
        .insert(Modality::Audio, "99999999999999999".into());
    assert!(x.validate(&Registry::builtins()).is_err());
}

#[test]
fn openai_live_does_not_shrink_existing_default_admission_limits() {
    use crate::integrations::native;
    let mut c = config("ws://127.0.0.1:9/vendor", Protocol::OpenaiRealtime)
        .legacy(&AuthPolicy::HostManaged);
    c.routes[0].api_key_env = None;
    let before =
        native::prepare(c.clone(), Registry::builtins(), native::resources(&c), None).unwrap();
    c.routes.push(crate::Route {
        path: "/v1/live/sessions".into(),
        client_protocol: "openai-live".into(),
        upstream_protocol: "openai-live".into(),
        upstream_url: "wss://api.openai.com/v1/live/sessions".into(),
        upstream_model: Some("gpt-live-1".into()),
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    });
    let after =
        native::prepare(c.clone(), Registry::builtins(), native::resources(&c), None).unwrap();
    assert_eq!(before.reading_limit, after.reading_limit);
    assert_eq!(before.route_limit, after.route_limit);
    assert_eq!(before.upstream_limit, after.upstream_limit);
}

#[test]
fn server_usage_violations_never_get_a_completion_refund() {
    let mut m = meter(Protocol::OpenaiResponsesWs);
    m.client(&mut json!({"type":"response.create","input":"x"}))
        .unwrap();
    let mut bad = response_usage();
    bad["input_tokens"] = json!(1001);
    bad["total_tokens"] = json!(1006);
    assert!(
        m.server(&json!({"type":"response.completed","response":{"id":"r","usage":bad}}))
            .is_err()
    );
    assert!(!m.complete());
    let mut m = meter(Protocol::GeminiLive);
    m.client(&mut json!({"setup":{}})).unwrap();
    m.client(&mut json!({"clientContent":{"turnComplete":true}}))
        .unwrap();
    m.server(&json!({"usageMetadata":google_usage(10,5)}))
        .unwrap();
    assert!(
        m.server(&json!({"usageMetadata":google_usage(10,4)}))
            .is_err()
    );
    assert!(!m.complete());
}
#[test]
fn requested_output_caps_are_not_silently_increased() {
    let mut m = meter(Protocol::OpenaiResponsesWs);
    let mut v = json!({"type":"response.create","input":"hi","max_output_tokens":3});
    m.client(&mut v).unwrap();
    assert_eq!(v["max_output_tokens"], 3);
    let mut m = meter(Protocol::OpenaiRealtime);
    let mut v = json!({"type":"response.create","response":{"max_output_tokens":2}});
    m.client(&mut v).unwrap();
    assert_eq!(v["response"]["max_output_tokens"], 2);
}
#[tokio::test]
async fn websocket_shutdown_releases_instance_generation_and_keeps_unfinished_hold() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = provider.local_addr().unwrap();
    let (ready, received) = tokio::sync::oneshot::channel();
    let upstream = tokio::spawn(async move {
        let (socket, _) = provider.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _ = next_json(&mut ws).await;
        let _ = ready.send(());
        let _ = ws.next().await;
    });
    let path = std::env::temp_dir().join(format!(
        "restai-ws-shutdown-{}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut c = config(&format!("ws://{addr}/ws"), Protocol::OpenaiResponsesWs);
    c.access = Some(Arc::new(access(path.clone())));
    let g = build(c).await;
    let (url, task) = host(g.clone()).await;
    let mut req = url.into_client_request().unwrap();
    req.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    send(&mut ws, json!({"type":"response.create","input":"hi"})).await;
    received.await.unwrap();
    assert!(!g.control().status().native_idle());
    let report = g.control().shutdown(Duration::from_millis(20)).await;
    assert!(!report.fully_drained || report.status.tasks.is_idle());
    let _ = timeout(Duration::from_secs(2), ws.next()).await;
    let record = wait_record(&g, &path).await;
    assert_eq!(record["outcome"], "unknown");
    timeout(Duration::from_secs(3), async {
        while !g.control().status().native_idle() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(g.control().status().buffered_body_bytes, 0);
    upstream.await.unwrap();
    task.abort();
    timeout(Duration::from_secs(2), async {
        while path.with_extension("accounting.lock").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    std::fs::remove_file(path).unwrap();
}
#[tokio::test]
async fn final_realtime_evidence_is_replayed_and_tampered_charge_is_rejected() {
    let (record, path) = funded_roundtrip(Protocol::OpenaiRealtime, false).await;
    assert_eq!(record["outcome"], "final");
    timeout(Duration::from_secs(2), async {
        while path.with_extension("accounting.lock").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let mut c = config("ws://127.0.0.1:9/ws", Protocol::OpenaiRealtime);
    c.access = Some(Arc::new(access(path.clone())));
    let reopened = build(c.clone()).await;
    assert!(
        reopened
            .control()
            .shutdown(Duration::from_secs(2))
            .await
            .status
            .native_idle()
    );
    drop(reopened);
    timeout(Duration::from_secs(2), async {
        while path.with_extension("accounting.lock").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let data = std::fs::read_to_string(&path).unwrap();
    let data = data
        .lines()
        .map(|line| {
            let mut v: Value = serde_json::from_str(line).unwrap();
            if v["event"] == "Batch" {
                v["records"][0]["charge_peta"] = json!("1");
            }
            v.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&path, data).unwrap();
    let result = EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .secrets(Arc::new(secrets()))
        .build()
        .await;
    assert!(
        result.is_err(),
        "replay must reprice exact modality evidence, not trust an inconsistent scalar charge"
    );
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn same_responses_endpoint_keeps_http_json_sse_and_websocket_independent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(
                    |mut req: Request<hyper::body::Incoming>| async move {
                        if req.headers().contains_key(header::UPGRADE) {
                            let response = create_response_with_body(&req, || {
                                http_body_util::Full::new(Bytes::new())
                            })
                            .unwrap();
                            let upgrade = hyper::upgrade::on(&mut req);
                            tokio::spawn(async move {
                                let io = hyper_util::rt::TokioIo::new(upgrade.await.unwrap());
                                let mut ws =
                                    WebSocketStream::from_raw_socket(io, Role::Server, None).await;
                                let _ = next_json(&mut ws).await;
                                send(&mut ws,json!({"type":"response.completed","response":{"id":"ws","output":[]}})).await;
                                let _ = ws.next().await;
                            });
                            return Ok::<_, Infallible>(response);
                        }
                        let input: Value = serde_json::from_slice(
                            &req.into_body().collect().await.unwrap().to_bytes(),
                        )
                        .unwrap();
                        let (ct, body) = if input["stream"] == true {
                            ("text/event-stream","event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"sse\",\"status\":\"completed\",\"output\":[]}}\n\n".to_owned())
                        } else {
                            ("application/json",json!({"id":"http","object":"response","status":"completed","output":[]}).to_string())
                        };
                        Ok(Response::builder()
                            .header("content-type", ct)
                            .body(http_body_util::Full::new(Bytes::from(body)))
                            .unwrap())
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    let mut c = config(
        &format!("http://{addr}/responses"),
        Protocol::OpenaiResponsesWs,
    );
    c.routes[0].client_protocol = "openai-responses".into();
    c.routes[0].upstream_protocol = "openai-responses".into();
    c.websocket.responses_paths.push("/ws".into());
    let g = build(c).await;
    let (url, task) = host(g.clone()).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    for stream in [false, true] {
        let response = http
            .post(url.replace("ws://", "http://"))
            .header("connection", "close")
            .json(&json!({"model":"model","input":"hi","stream":stream}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        assert!(text.contains(if stream { "sse" } else { "http" }));
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    send(&mut ws, json!({"type":"response.create","input":"hi"})).await;
    assert_eq!(next_json(&mut ws).await["response"]["id"], "ws");
    let _ = ws.close(None).await;
    timeout(Duration::from_secs(2), async {
        while !g.control().status().native_idle() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    timeout(Duration::from_secs(2), upstream)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(
        g.control()
            .shutdown(Duration::from_secs(2))
            .await
            .status
            .native_idle()
    );
}

#[test]
fn realtime_session_output_defaults_survive_updates_and_provider_cap_violations_are_unknown() {
    let mut m = meter(Protocol::OpenaiRealtime);
    m.client(&mut json!({"type":"session.update","session":{"max_output_tokens":3}}))
        .unwrap();
    let mut update = json!({"type":"session.update","session":{"instructions":"continue"}});
    m.client(&mut update).unwrap();
    assert_eq!(update["session"]["max_output_tokens"], 3);
    let mut create = json!({"type":"response.create"});
    m.client(&mut create).unwrap();
    assert_eq!(create["response"]["max_output_tokens"], 3);
    assert!(
        m.server(&json!({"type":"response.done","response":{"id":"r","usage":realtime_usage()}}))
            .is_err()
    );
    assert!(!m.complete());
    let mut m = meter(Protocol::OpenaiRealtime);
    assert!(
        m.server(&json!({"type":"response.created","response":{"id":"rogue"}}))
            .is_err()
    );
    assert!(!m.complete());
    let mut m = meter(Protocol::GeminiLive);
    assert!(m.client(&mut json!({"setup":{"systemInstruction":{"parts":[{"fileData":{"fileUri":"files/other-tenant"}}]}}})).is_err());
}
#[tokio::test]
async fn multiple_connections_cannot_duplicate_a_shared_wallet_hold() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = provider.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        let (socket, _) = provider.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(
            timeout(Duration::from_millis(50), provider.accept())
                .await
                .is_err()
        );
        let _ = ws.next().await;
    });
    let path = std::env::temp_dir().join(format!(
        "restai-ws-wallet-{}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut c = config(&format!("ws://{addr}/ws"), Protocol::OpenaiResponsesWs);
    let mut a = access(path.clone());
    let account = &mut a.accounting.as_mut().unwrap().accounts[0];
    account.initial_quanta = 30_000_000;
    account.grant_quanta = 30_000_000;
    c.access = Some(Arc::new(a));
    let g = build(c).await;
    let (url, task) = host(g.clone()).await;
    let request = || {
        let mut req = url.clone().into_client_request().unwrap();
        req.headers_mut().insert(
            "authorization",
            format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
        );
        req
    };
    let (mut first, _) = tokio_tungstenite::connect_async(request()).await.unwrap();
    let second = tokio_tungstenite::connect_async(request()).await;
    assert!(
        matches!(second, Err(tokio_tungstenite::tungstenite::Error::Http(_))),
        "a second full hold must not be granted from the remaining wallet"
    );
    let _ = first.close(None).await;
    timeout(Duration::from_secs(2), upstream)
        .await
        .unwrap()
        .unwrap();
    let report = g.control().shutdown(Duration::from_secs(2)).await;
    assert!(report.status.native_idle());
    task.abort();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("\"outcome\":\"unknown\""),
        "neither connection sent a billable request"
    );
    std::fs::remove_file(path).unwrap();
}

#[path = "cross_tests.rs"]
mod cross;

#[test]
fn v3_session_uses_disjoint_modality_plan_and_retains_unknown_on_interruption() {
    use crate::kernel::billing::metering::{Plan, modality_measurements};
    let meters = ["text", "audio", "image", "video"]
        .into_iter()
        .flat_map(|m| {
            [
                "input.uncached_tokens",
                "input.cache_read_tokens",
                "output.tokens",
            ]
            .into_iter()
            .map(move |s| format!("{m}.{s}"))
        })
        .collect::<Vec<_>>();
    let plan:Plan=serde_json::from_value(json!({"schema":3,"currency":"USD","components":meters.iter().map(|meter|json!({"id":meter,"meter":meter,"unit":"token","rates":[{"when":{},"amount":if meter.starts_with("audio.") {"2"} else {"1"},"per":"1000000"}],"quantum":"1","scope":"request","minimum":"0","maximum":"1000","maxAssets":1})).collect::<Vec<_>>()})).unwrap();
    let mut p = policy(Protocol::OpenaiRealtime);
    p.metered_plan = Some(plan.clone());
    let mut meter = Meter::new(Protocol::OpenaiRealtime, "model", Some(p), true, true);
    meter
        .client(&mut json!({"type":"response.create"}))
        .unwrap();
    assert!(!meter.complete());
    let terminal = json!({"type":"response.done","response":{"id":"r1","usage":realtime_usage()}});
    meter.server(&terminal).unwrap();
    meter.server(&terminal).unwrap();
    assert_eq!(meter.completed, 1);
    assert!(meter.complete());
    let normalized = modality_measurements(&meter.usage).unwrap();
    assert_eq!(
        normalized
            .iter()
            .find(|m| m.meter == "audio.input.uncached_tokens")
            .unwrap()
            .quantity
            .as_deref(),
        Some("19")
    );
    assert_eq!(plan.rate(&normalized).unwrap().0, 61_000_000_000);
    meter
        .client(&mut json!({"type":"input_audio_buffer.append","audio":"AAAA"}))
        .unwrap();
    assert!(!meter.complete()); // completed response != completed session
}

#[test]
fn nonfunded_request_scoped_errors_do_not_end_other_lanes() {
    let mut responses = Meter::new(Protocol::OpenaiResponsesWs, "model", None, false, false);
    let mut realtime = Meter::new(Protocol::OpenaiRealtime, "model", None, false, false);
    let error =
        json!({"type":"error","error":{"type":"invalid_request_error","message":"bad request"}});
    realtime.server(&error).unwrap();
    let mut scoped = error.clone();
    scoped["stream_id"] = json!("a");
    responses.server(&scoped).unwrap();
    responses
        .server(&json!({"type":"response.completed","stream_id":"b","response":{"id":"r"}}))
        .unwrap();
    assert!(responses.server(&error).is_err());
    assert!(meter(Protocol::OpenaiResponsesWs).server(&scoped).is_err());
}

#[test]
fn gemini_background_reasoning_awaits_idle_and_final_snapshot() {
    let mut m = meter(Protocol::GeminiLive);
    m.client(&mut json!({"setup":{"model":"models/model"}}))
        .unwrap();
    m.client(&mut json!({"clientContent":{"turns":[{"role":"user","parts":[{"text":"hello"}]}],"turnComplete":true}})).unwrap();
    m.server(&json!({"serverContent":{"interactionStatus":"IN_PROGRESS","turnComplete":true},"usageMetadata":google_usage(10,2)})).unwrap();
    assert!(!m.complete());
    m.server(&json!({"serverContent":{"modelTurn":{"parts":[{"text":"answer"}]}}}))
        .unwrap();
    m.server(&json!({"serverContent":{"interactionStatus":"IDLE","turnComplete":true}}))
        .unwrap();
    assert!(!m.complete());
    m.server(&json!({"usageMetadata":google_usage(10,5)}))
        .unwrap();
    assert!(m.complete());
    assert_eq!(m.completed, 1);
    assert_eq!(m.usage.output.audio, 5);
}

#[test]
fn live_interactions_requires_a_single_authorized_handshake() {
    let meter = |tenant| {
        Meter::new(
            Protocol::GeminiLiveInteractions,
            "model",
            None,
            false,
            tenant,
        )
    };
    let mut shared = meter(true);
    for mut event in [
        json!({"event_type":"interaction.connect","id":"foreign"}),
        json!({"event_type":"interaction.create","model":"model","store":true}),
        json!({"event_type":"interaction.create","model":"other","store":false}),
        json!({"event_type":"interaction.update","tools":[]}),
    ] {
        assert!(shared.client(&mut event).is_err());
    }
    shared
        .client(&mut json!({"event_type":"interaction.create","model":"model","store":false}))
        .unwrap();
    shared
        .client(&mut json!({"event_type":"interaction.update","tools":[]}))
        .unwrap();
    assert!(
        shared
            .client(&mut json!({"event_type":"interaction.update","model":"other"}))
            .is_err()
    );
    let mut host = meter(false);
    let mut attach = json!({"event_type":"interaction.connect","id":"session"});
    host.client(&mut attach).unwrap();
    assert!(host.client(&mut attach).is_err());
}
