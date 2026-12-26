use super::*;
use crate::{AuthPolicy, EmbeddedGateway, GatewayConfig, MapSecrets};
use http_body_util::{BodyExt, Full};
use std::{collections::HashMap, future::Future};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::handshake::server::{Request as WsRequest, Response as WsResponse},
};
type Ws = WebSocketStream<TcpStream>;
fn config(url: &str, asr: bool) -> GatewayConfig {
    GatewayConfig {
        routes: vec![Route {
            path: "/speech".into(),
            client_protocol: if asr {
                "openai-transcriptions"
            } else {
                "openai-speech"
            }
            .into(),
            upstream_protocol: if asr {
                "dashscope-asr-ws"
            } else {
                "dashscope-tts-ws"
            }
            .into(),
            upstream_url: url.into(),
            upstream_model: Some("fixed-vendor-model".into()),
            api_key_env: Some("PROVIDER_KEY".into()),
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
            "PROVIDER_KEY".into(),
            "vendor-secret".into(),
        )]))))
        .build()
        .await
        .unwrap()
}
#[allow(clippy::result_large_err)] // tungstenite callback fixes its error response type
async fn mock<F, Fut>(f: F) -> (String, JoinHandle<()>)
where
    F: FnOnce(Ws) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let u = format!("ws://{}", l.local_addr().unwrap());
    let h = tokio::spawn(async move {
        let (socket, _) = l.accept().await.unwrap();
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
    (u, h)
}
async fn next(ws: &mut Ws) -> Message {
    timeout(Duration::from_secs(4), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}
async fn json(ws: &mut Ws) -> Value {
    serde_json::from_slice(&next(ws).await.into_data()).unwrap()
}
async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}
fn event(id: &str, kind: &str) -> Value {
    json!({"header":{"task_id":id,"event":kind},"payload":{}})
}
async fn start(ws: &mut Ws, asr: bool) -> String {
    let run = json(ws).await;
    assert_eq!(run["header"]["action"], "run-task");
    assert_eq!(run["payload"]["model"], "fixed-vendor-model");
    assert_eq!(run["payload"]["task"], if asr { "asr" } else { "tts" });
    assert_eq!(run["payload"]["parameters"]["format"], "pcm");
    let id = run["header"]["task_id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 36);
    send(ws, event(&id, "task-started")).await;
    id
}
async fn tts_input(ws: &mut Ws, id: &str) {
    let text = json(ws).await;
    assert_eq!(text["header"]["action"], "continue-task");
    assert_eq!(text["header"]["task_id"], id);
    assert_eq!(text["payload"]["input"]["text"], "hello");
    let finish = json(ws).await;
    assert_eq!(finish["header"]["action"], "finish-task");
    assert_eq!(finish["header"]["task_id"], id);
}
fn request() -> Request<Full<Bytes>> {
    Request::post("/speech")
        .header("content-type", "application/json")
        .header("authorization", "Bearer client-secret")
        .header("cookie", "client-cookie")
        .header("x-client-secret", "private")
        .body(Full::new(Bytes::from_static(
            br#"{"model":"alias","input":"hello","voice":"longanyang","response_format":"wav"}"#,
        )))
        .unwrap()
}
async fn body(r: Response<crate::GatewayBody>) -> Bytes {
    r.into_body().collect().await.unwrap().to_bytes()
}
#[test]
fn speech_public_errors_are_allowlisted_not_raw_protocol_messages() {
    for (reason, expected) in [
        ("speech upstream task failed", "speech_upstream_task_failed"),
        (
            "speech task lacks final supplier usage",
            "speech_missing_final_usage",
        ),
        ("speech usage regressed", "speech_upstream_usage_invalid"),
        ("ASR sentence text", "speech_upstream_event_invalid"),
    ] {
        let error = Error::Protocol(reason.into());
        assert_eq!(public_error(&error), Some(expected));
    }
    for reason in [
        "Bearer private-provider-secret",
        "speech upstream task failed: private-provider-secret",
        "https://vendor.example/?api_key=private-provider-secret",
        "private recognized transcript",
    ] {
        let error = Error::Protocol(reason.into());
        assert_eq!(public_error(&error), None);
    }
}
#[tokio::test]
async fn task_failure_has_a_fixed_public_reason_without_vendor_message() {
    let (url, vendor) = mock(|mut ws| async move {
        let run = json(&mut ws).await;
        let id = run["header"]["task_id"].as_str().unwrap();
        let mut failed = event(id, "task-failed");
        failed["header"]["error_message"] = json!("Bearer PRIVATE upstream text");
        failed["header"]["error_code"] = json!("PRIVATE");
        send(&mut ws, failed).await;
        let _ = ws.next().await;
    })
    .await;
    let g = build(config(&url, false)).await;
    let response = g.handle(request()).await;
    assert_eq!(response.status(), 502);
    assert!(response.headers().contains_key("x-request-id"));
    let bytes = body(response).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["error"]["message"], "speech_upstream_task_failed");
    assert!(!String::from_utf8_lossy(&bytes).contains("PRIVATE"));
    vendor.await.unwrap();
}
#[tokio::test]
async fn unrecognized_protocol_errors_keep_the_generic_public_message() {
    let error = Error::Protocol("speech provider detail with PRIVATE content".into());
    let response = error_response(&error, None);
    assert_eq!(response.status(), 502);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["error"]["message"], "upstream or gateway failure");
    assert!(!String::from_utf8_lossy(&bytes).contains("PRIVATE"));
}
#[tokio::test]
async fn tts_ws_audio_returns_http_wav_and_keeps_output_lease() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from_static(&[1])))
            .await
            .unwrap();
        ws.send(Message::Binary(Bytes::from_static(&[2, 3, 4])))
            .await
            .unwrap();
        send(&mut ws, event(&id, "task-finished")).await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = config(&url, false);
    c.max_inflight = 1;
    let g = build(c).await;
    let out = g.handle(request()).await;
    assert_eq!(out.status(), 200);
    assert_eq!(out.headers()["content-type"], "audio/wav");
    assert_eq!(g.control().status().tasks.requests, 1);
    let busy = g.handle(request()).await;
    assert_eq!(busy.status(), 503);
    drop(busy);
    let bytes = body(out).await;
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[44..], &[1, 2, 3, 4]);
    assert_eq!(g.control().status().tasks.requests, 0);
    vendor.await.unwrap();
}
#[tokio::test]
async fn tts_maps_rate_and_instruction_without_forwarding_arbitrary_parameters() {
    for threshold in [usize::MAX, 1] {
        let (url, vendor) = mock(|mut ws| async move {
            let run = json(&mut ws).await;
            assert_eq!(run["payload"]["model"], "fixed-vendor-model");
            assert_eq!(
                run["payload"]["parameters"],
                json!({
                    "format":"pcm","sample_rate":24000,"voice":"longanyang",
                    "rate":1.5,"instruction":"Speak cheerfully",
                    "text_type":"PlainText","enable_ssml":false
                })
            );
            let id = run["header"]["task_id"].as_str().unwrap().to_owned();
            send(&mut ws, event(&id, "task-started")).await;
            tts_input(&mut ws, &id).await;
            ws.send(Message::Binary(Bytes::from_static(&[1, 2])))
                .await
                .unwrap();
            send(&mut ws, event(&id, "task-finished")).await;
            let _ = ws.next().await;
        })
        .await;
        let mut c = config(&url, false);
        c.json_offload_threshold_bytes = threshold;
        c.operation_defaults
            .entry("/speech".into())
            .or_default()
            .voices
            .insert("alloy".into(), "longanyang".into());
        let g = build(c).await;
        let r = request().map(|_| {
            Full::new(Bytes::from_static(
                br#"{
                    "model":"alias","input":"hello","voice":"alloy","response_format":"wav",
                    "instructions":"Speak cheerfully","speed":1.5,
                    "metadata":{"nested":[true,null]},"parameters":{"format":"mp3"}
                }"#,
            ))
        });
        let out = g.handle(r).await;
        assert_eq!(out.status(), 200);
        assert_eq!(out.headers()["content-type"], "audio/wav");
        assert_eq!(&body(out).await[44..], &[1, 2]);
        vendor.await.unwrap();
    }
}
#[cfg(feature = "protocol-gemini")]
fn gemini_request() -> Request<Full<Bytes>> {
    Request::post("/speech")
        .header("content-type", "application/json")
        .header("authorization", "Bearer client-secret")
        .header("cookie", "client-cookie")
        .body(Full::new(Bytes::from_static(
            br#"{
            "model":"public/alias",
            "contents":[{"role":"user","parts":[{"text":"hello"}]}],
            "generationConfig":{"responseModalities":["AUDIO"],"speechConfig":{
                "voiceConfig":{"prebuiltVoiceConfig":{"voiceName":"longanyang"}}
            }}
        }"#,
        )))
        .unwrap()
}
#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn gemini_tts_bridges_ws_audio_with_bounded_inline_and_offloaded_encoding() {
    for threshold in [usize::MAX, 1] {
        let (url, vendor) = mock(|mut ws| async move {
            let run = json(&mut ws).await;
            assert_eq!(run["payload"]["model"], "fixed-vendor-model");
            assert_eq!(run["payload"]["parameters"]["voice"], "longanyang");
            assert_eq!(run["payload"]["parameters"]["sample_rate"], 24000);
            let id = run["header"]["task_id"].as_str().unwrap().to_owned();
            send(&mut ws, event(&id, "task-started")).await;
            tts_input(&mut ws, &id).await;
            ws.send(Message::Binary(Bytes::from_static(&[1])))
                .await
                .unwrap();
            ws.send(Message::Binary(Bytes::from_static(&[2, 3, 4])))
                .await
                .unwrap();
            send(&mut ws, event(&id, "task-finished")).await;
            let _ = ws.next().await;
        })
        .await;
        let mut c = config(&url, false);
        c.routes[0].client_protocol = "gemini-speech".into();
        c.json_offload_threshold_bytes = threshold;
        let g = build(c).await;
        let out = g.handle(gemini_request()).await;
        assert_eq!(out.status(), 200);
        assert_eq!(out.headers()["content-type"], "application/json");
        assert_eq!(out.headers()["cache-control"], "private, no-store");
        let bytes = body(out).await;
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            crate::protocol::operations::speech_bytes(&value, 4, false).unwrap(),
            [1, 2, 3, 4]
        );
        assert_eq!(g.control().status().tasks.requests, 0);
        vendor.await.unwrap();
    }
}
#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn gemini_tts_does_not_return_partial_audio_without_a_terminal_event() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
            .await
            .unwrap();
        ws.close(None).await.unwrap();
    })
    .await;
    let mut c = config(&url, false);
    c.routes[0].client_protocol = "gemini-speech".into();
    let g = build(c).await;
    assert_eq!(g.handle(gemini_request()).await.status(), 502);
    vendor.await.unwrap();
}
#[tokio::test]
async fn asr_wav_upload_uses_binary_audio_and_replaces_partial_results() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, true).await;
        assert_eq!(
            next(&mut ws).await.into_data(),
            Bytes::from_static(&[0, 1, 2, 3])
        );
        let mut v = event(&id, "result-generated");
        v["payload"]["output"] =
            json!({"sentence":{"begin_time":0,"text":"hel","sentence_end":false}});
        send(&mut ws, v).await;
        assert_eq!(json(&mut ws).await["header"]["action"], "finish-task");
        let mut v = event(&id, "result-generated");
        v["payload"]["output"] =
            json!({"sentence":{"begin_time":0,"text":"hello","sentence_end":true}});
        send(&mut ws, v.clone()).await;
        send(&mut ws, v).await;
        send(&mut ws, event(&id, "task-finished")).await;
        let _ = ws.next().await;
    })
    .await;
    let g = build(config(&url, true)).await;
    let mut wav = crate::protocol::operations::speech_ws::wav_header(4, 16000)
        .unwrap()
        .to_vec();
    wav.extend_from_slice(&[0, 1, 2, 3]);
    let mut b =
        b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.wav\"\r\n\r\n"
            .to_vec();
    b.extend_from_slice(&wav);
    b.extend_from_slice(
        b"\r\n--b\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nhint\
        \r\n--b\r\nContent-Disposition: form-data; name=\"temperature\"\r\n\r\n0.7\
        \r\n--b--\r\n",
    );
    let r = Request::post("/speech")
        .header("content-type", "multipart/form-data; boundary=b")
        .body(Full::new(Bytes::from(b)))
        .unwrap();
    let out = g.handle(r).await;
    assert_eq!(out.status(), 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(out).await).unwrap(),
        json!({"text":"hello"})
    );
    vendor.await.unwrap();
}
#[tokio::test]
async fn upstream_eof_without_terminal_returns_502_not_partial_audio() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
            .await
            .unwrap();
        ws.close(None).await.unwrap();
    })
    .await;
    let g = build(config(&url, false)).await;
    assert_eq!(g.handle(request()).await.status(), 502);
    vendor.await.unwrap();
}
#[tokio::test]
async fn provider_failure_is_sanitized_and_never_retried() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        let mut v = event(&id, "task-failed");
        v["header"]["error_message"] = json!("vendor-secret private text");
        send(&mut ws, v).await;
    })
    .await;
    let g = build(config(&url, false)).await;
    let out = g.handle(request()).await;
    assert_eq!(out.status(), 502);
    let bytes = body(out).await;
    assert!(!String::from_utf8_lossy(&bytes).contains("vendor-secret"));
    vendor.await.unwrap();
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn output_limit_is_enforced_before_returning_success() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from(vec![0; 64])))
            .await
            .unwrap();
    })
    .await;
    let mut c = config(&url, false);
    c.max_response_bytes = 32;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 502);
    vendor.await.unwrap();
}
#[tokio::test]
async fn frame_limit_and_total_traffic_are_independent() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from(vec![0; 2000])))
            .await
            .unwrap();
    })
    .await;
    let mut c = config(&url, false);
    c.max_event_bytes = 1024;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 502);
    vendor.await.unwrap();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
            .await
            .unwrap();
    })
    .await;
    let mut c = config(&url, false);
    c.speech_bridge.max_messages = 4;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 502);
    vendor.await.unwrap();
}
#[tokio::test]
async fn invalid_input_is_rejected_before_upstream_connection() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let g = build(config(&format!("ws://{}", l.local_addr().unwrap()), false)).await;
    let r = Request::post("/speech")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from_static(
            br#"{"input":"hello","voice":"v","response_format":"aac"}"#,
        )))
        .unwrap();
    assert_eq!(g.handle(r).await.status(), 400);
    assert!(
        timeout(Duration::from_millis(50), l.accept())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn missing_started_event_times_out_and_releases_capacity() {
    let (url, vendor) = mock(|mut ws| async move {
        let _ = json(&mut ws).await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = config(&url, false);
    c.upstream_header_timeout_secs = 1;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 504);
    vendor.await.unwrap();
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn dropped_request_future_closes_ws_without_background_task() {
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ready_tx.send(()).unwrap();
        assert!(timeout(Duration::from_secs(2), ws.next()).await.is_ok());
    })
    .await;
    let g = build(config(&url, false)).await;
    let copy = g.clone();
    let h = tokio::spawn(async move { copy.handle(request()).await });
    ready_rx.await.unwrap();
    h.abort();
    let _ = h.await;
    vendor.await.unwrap();
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn shutdown_cancels_inflight_speech_and_releases_task() {
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ready_tx.send(()).unwrap();
        let _ = ws.next().await;
    })
    .await;
    let g = build(config(&url, false)).await;
    let copy = g.clone();
    let h = tokio::spawn(async move { copy.handle(request()).await });
    ready_rx.await.unwrap();
    g.control().shutdown(Duration::from_millis(5)).await;
    drop(h.await.unwrap());
    vendor.await.unwrap();
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[test]
fn speech_configuration_fails_closed_for_unsafe_combinations() {
    let reg = Registry::builtins();
    let base = config("wss://vendor.example/api-ws/v1/inference", false);
    let valid = |g: GatewayConfig| {
        let c: Config = Config {
            routes: g.routes,
            ..Default::default()
        };
        c.validate(&reg)
    };
    assert!(valid(base.clone()).is_ok());
    for url in [
        "http://vendor.example/ws",
        "ws://vendor.example/ws",
        "wss://vendor.example/ws?api_key=secret",
        "wss://user:pass@vendor.example/ws",
        "wss://vendor.example/ws#secret",
    ] {
        let mut c = base.clone();
        c.routes[0].upstream_url = url.into();
        assert!(valid(c).is_err(), "{url}");
    }
    let mut c = base.clone();
    c.routes[0].client_protocol = "openai-transcriptions".into();
    assert!(valid(c).is_err());
    let mut c = base.clone();
    c.routes[0].client_protocol = "dashscope-tts-ws".into();
    assert!(valid(c).is_ok()); // Explicit native task WS is now supported.
    let mut c = base.clone();
    c.routes[0].stream = Some(false);
    assert!(valid(c).is_err());
    let mut c = base;
    c.routes[0].upstream_model = None;
    assert!(valid(c).is_err());
}
#[tokio::test]
async fn real_http_client_to_gateway_to_ws_has_no_downstream_upgrade() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from_static(&[1, 2, 3, 4])))
            .await
            .unwrap();
        send(&mut ws, event(&id, "task-finished")).await;
        let _ = ws.next().await;
    })
    .await;
    let g = build(config(&url, false)).await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/speech", l.local_addr().unwrap());
    let host = tokio::spawn(async move {
        let (socket, _) = l.accept().await.unwrap();
        let service = hyper::service::service_fn(move |request| {
            let g = g.clone();
            async move { Ok::<_, Infallible>(g.handle(request).await) }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
            .await;
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let r = client
        .post(url)
        .header("content-type", "application/json")
        .body(r#"{"input":"hello","voice":"longanyang","response_format":"pcm"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("upgrade").is_none());
    assert_eq!(r.headers()["content-type"], "application/octet-stream");
    assert_eq!(r.bytes().await.unwrap(), Bytes::from_static(&[1, 2, 3, 4]));
    vendor.await.unwrap();
    drop(client);
    host.abort();
    let _ = host.await;
}
#[tokio::test]
async fn wrong_task_and_malformed_json_never_escape_as_success_or_client_error() {
    for malformed in [true, false] {
        let (url, vendor) = mock(move |mut ws| async move {
            let id = start(&mut ws, false).await;
            tts_input(&mut ws, &id).await;
            if malformed {
                ws.send(Message::Text("{bad".into())).await.unwrap();
            } else {
                send(&mut ws, event("different-task", "task-finished")).await;
            }
        })
        .await;
        let g = build(config(&url, false)).await;
        assert_eq!(g.handle(request()).await.status(), 502);
        vendor.await.unwrap();
    }
}
#[test]
fn speech_bridge_does_not_allow_financial_or_tpm_bypass() {
    use crate::access::{AccessConfig, KeyConfig, TenantConfig};
    let mut c = Config {
        routes: config("wss://vendor.example/ws", false).routes,
        ..Default::default()
    };
    c.access = Some(Arc::new(AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "PEPPER".into(),
        tenants: vec![TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 1,
            max_inflight: 1,
            tokens_per_minute: Some(100),
        }],
        keys: vec![KeyConfig {
            id: 1,
            tenant_id: 1,
            secret_ref: "CLIENT".into(),
            rate: None,
            routes: vec!["/speech".into()],
            models: vec!["fixed-vendor-model".into()],
        }],
        token_models: vec![crate::access::TokenModelConfig {
            model: "fixed-vendor-model".into(),
            max_input_tokens: 100,
            max_output_tokens: 100,
        }],
        accounting: None,
    }));
    let err = c.validate(&Registry::builtins()).unwrap_err();
    assert!(err.to_string().contains("token TPM"), "{err}");
    Arc::make_mut(c.access.as_mut().unwrap()).tenants[0].tokens_per_minute = None;
    assert!(c.validate(&Registry::builtins()).is_ok());
}
#[test]
fn speech_configuration_rejects_filters_ca_and_invalid_limits() {
    let reg = Registry::builtins();
    let base = Config {
        routes: config("wss://vendor.example/ws", false).routes,
        ..Default::default()
    };
    let mut c = base.clone();
    c.routes[0].filters.push("unused".into());
    assert!(c.validate(&reg).is_err());
    let mut c = base.clone();
    c.upstream_ca_file = Some("ca.pem".into());
    assert!(c.validate(&reg).is_err());
    let mut c = base.clone();
    c.speech_bridge.max_audio_seconds = 0;
    assert!(c.validate(&reg).is_err());
    let mut c = base.clone();
    c.speech_bridge.max_messages = 0;
    assert!(c.validate(&reg).is_err());
    let mut c = base;
    c.speech_bridge.max_text_bytes = 0;
    assert!(c.validate(&reg).is_err());
}

#[tokio::test]
async fn offloaded_request_and_response_keep_cpu_jobs_bounded_and_release_them() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from(vec![0; 8192])))
            .await
            .unwrap();
        send(&mut ws, event(&id, "task-finished")).await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = config(&url, false);
    c.json_offload_threshold_bytes = 1;
    let g = build(c).await;
    let r = g.handle(request()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(body(r).await.len(), 8192 + 44);
    assert_eq!(g.control().status().tasks.json_jobs, 0);
    assert_eq!(g.control().status().tasks.requests, 0);
    vendor.await.unwrap();
}
#[tokio::test]
async fn response_audio_duration_limit_applies_independently_of_byte_limit() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from(vec![0; 48002])))
            .await
            .unwrap();
    })
    .await;
    let mut c = config(&url, false);
    c.speech_bridge.max_audio_seconds = 1;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 502);
    vendor.await.unwrap();
}
#[tokio::test]
async fn no_application_events_after_input_times_out_even_with_open_socket() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = config(&url, false);
    c.stream_idle_timeout_secs = 1;
    c.heartbeat_secs = 1;
    // Existing generic config requires heartbeat < idle, even for HTTP routes.
    c.stream_idle_timeout_secs = 2;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 504);
    vendor.await.unwrap();
}
#[tokio::test]
async fn aggregate_traffic_bytes_and_shared_memory_are_enforced() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        for _ in 0..10 {
            if ws
                .send(Message::Binary(Bytes::from(vec![0; 100])))
                .await
                .is_err()
            {
                break;
            }
        }
    })
    .await;
    let mut c = config(&url, false);
    c.speech_bridge.max_session_bytes = 1024;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 502);
    vendor.await.unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut c = config(&format!("ws://{}", l.local_addr().unwrap()), false);
    c.max_buffered_body_bytes = 1024;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 503);
    assert!(
        timeout(Duration::from_millis(50), l.accept())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn total_task_timeout_is_not_reset_by_provider_progress() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        loop {
            if ws
                .send(Message::Binary(Bytes::from_static(&[0, 0])))
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    let mut c = config(&url, false);
    c.max_stream_secs = 1;
    let g = build(c).await;
    assert_eq!(g.handle(request()).await.status(), 504);
    timeout(Duration::from_secs(2), vendor)
        .await
        .unwrap()
        .unwrap();
}
fn access_policy(model: &str) -> crate::access::AccessConfig {
    use crate::access::{AccessConfig, KeyConfig, TenantConfig};
    AccessConfig {
        edge_rate: None,
        edge_buckets: 16,
        pepper_secret: "pepper".into(),
        tenants: vec![TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 2,
            max_inflight: 2,
            tokens_per_minute: None,
        }],
        keys: vec![KeyConfig {
            id: 1,
            tenant_id: 1,
            secret_ref: "client".into(),
            rate: None,
            routes: vec!["/speech".into()],
            models: vec![model.into()],
        }],
        token_models: vec![],
        accounting: None,
    }
}
async fn with_access(url: &str, model: &str) -> EmbeddedGateway {
    let mut c = config(url, false);
    c.access = Some(Arc::new(access_policy(model)));
    EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .secrets(Arc::new(MapSecrets(HashMap::from([
            ("PROVIDER_KEY".into(), "vendor-secret".into()),
            ("pepper".into(), "p".repeat(32)),
            ("client".into(), "a".repeat(64)),
        ]))))
        .build()
        .await
        .unwrap()
}
#[tokio::test]
async fn tenant_authentication_and_model_allowlist_run_before_dialing() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", l.local_addr().unwrap());
    let g = with_access(&url, "fixed-vendor-model").await;
    assert_eq!(g.handle(request()).await.status(), 401);
    let g = with_access(&url, "different-model").await;
    let mut r = request();
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 1.{}", "a".repeat(64)).parse().unwrap(),
    );
    assert_eq!(g.handle(r).await.status(), 403);
    assert!(
        timeout(Duration::from_millis(50), l.accept())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn tenant_non_token_mode_can_call_speech_without_fabricating_usage() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from_static(&[0, 0])))
            .await
            .unwrap();
        send(&mut ws, event(&id, "task-finished")).await;
        let _ = ws.next().await;
    })
    .await;
    let g = with_access(&url, "fixed-vendor-model").await;
    let mut r = request();
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 1.{}", "a".repeat(64)).parse().unwrap(),
    );
    let out = g.handle(r).await;
    assert_eq!(out.status(), 200);
    assert_eq!(body(out).await.len(), 46);
    vendor.await.unwrap();
}

#[tokio::test]
async fn wav_header_does_not_count_toward_pcm_duration_but_does_count_toward_http_limit() {
    for (limit, expected) in [(48044, 200), (48043, 502)] {
        let (url, vendor) = mock(|mut ws| async move {
            let id = start(&mut ws, false).await;
            tts_input(&mut ws, &id).await;
            ws.send(Message::Binary(Bytes::from(vec![0; 48000])))
                .await
                .unwrap();
            let _ = ws
                .send(Message::Text(
                    event(&id, "task-finished").to_string().into(),
                ))
                .await;
            let _ = ws.next().await;
        })
        .await;
        let mut c = config(&url, false);
        c.speech_bridge.max_audio_seconds = 1;
        c.max_response_bytes = limit;
        let g = build(c).await;
        let r = g.handle(request()).await;
        assert_eq!(r.status().as_u16(), expected);
        if expected == 200 {
            assert_eq!(body(r).await.len(), 48044);
        }
        vendor.await.unwrap();
    }
}
mod billing_tests;

#[tokio::test]
async fn tts_preview_prices_terminal_tokens_and_characters_separately() {
    let (url, vendor) = mock(|mut ws| async move {
        let id = start(&mut ws, false).await;
        tts_input(&mut ws, &id).await;
        ws.send(Message::Binary(Bytes::from_static(&[1, 2, 3, 4])))
            .await
            .unwrap();
        let mut terminal = event(&id, "task-finished");
        terminal["payload"]["usage"] =
            json!({"characters":5,"input_tokens":180,"output_tokens":24,"total_tokens":204});
        send(&mut ws, terminal).await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = config(&url, false);
    c.observability.enabled = true;
    c.observability.usage = true;
    let component = |meter: &str, unit: &str, amount: &str, per: &str| {
        json!({"id":meter,"meter":meter,"unit":unit,"scope":"request",
        "maxAssets":1,"maximum":"10000","minimum":"0","quantum":"1","rates":[{"when":{},"amount":amount,"per":per}]})
    };
    c.observability.billing=serde_json::from_value(json!([{
        "protocol":"dashscope-tts-ws","model":"fixed-vendor-model","origin":url,
        "cost":{"profile":"speech-tokens","currency":"CNY","version":1,"components":[
            component("usage.input.tokens","token","4","1000000"),component("usage.output.tokens","token","8","1000000")]},
        "sale":{"profile":"tts-characters","currency":"CNY","version":2,"components":[
            component("text.input.characters","character","2","10000")]}
    }])).unwrap();
    let q = Arc::new(crate::telemetry::ReportQueue::new(8).unwrap());
    let g = EmbeddedGateway::builder(c)
        .registry(Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "PROVIDER_KEY".into(),
            "vendor-secret".into(),
        )]))))
        .observer(q.clone())
        .build()
        .await
        .unwrap();
    let bytes = body(g.handle(request()).await).await;
    assert_eq!(&bytes[44..], &[1, 2, 3, 4]);
    vendor.await.unwrap();
    let report = serde_json::to_value(q.pop().unwrap()).unwrap();
    assert_eq!(
        report["billing_preview"]["cost"]["amount"], "0.000912",
        "{report}"
    );
    assert_eq!(report["billing_preview"]["sale"]["amount"], "0.001");
}
