use super::*;
use crate::plugin::{Module, WebSocketDirection, WebSocketSession};
use std::sync::Mutex;
#[derive(Clone)]
struct TraceModule {
    name: &'static str,
    events: Arc<Mutex<Vec<String>>>,
    deny: bool,
    tamper: bool,
}
impl Module for TraceModule {
    fn name(&self) -> &str {
        self.name
    }
    fn create(&self) -> Box<dyn Filter> {
        Box::new(self.clone())
    }
}
impl Filter for TraceModule {
    fn needs_websocket(&self) -> bool {
        true
    }
    fn on_request(&mut self, _: &mut RequestContext, _: &mut Value) -> Result<()> {
        panic!("HTTP hook must not run on WS")
    }
    fn on_ws_open(&mut self, _: &mut RequestContext, info: &WebSocketSession) -> Result<()> {
        assert_eq!(info.model, "model");
        assert_eq!(
            serde_json::to_value(info)
                .unwrap()
                .as_object()
                .unwrap()
                .len(),
            3
        );
        self.events
            .lock()
            .unwrap()
            .push(format!("{}:open", self.name));
        if self.deny {
            return Err(Error::Plugin("denied".into()));
        }
        Ok(())
    }
    fn on_ws_message(
        &mut self,
        _: &mut RequestContext,
        d: WebSocketDirection,
        mut v: Value,
    ) -> Result<Vec<Value>> {
        self.events
            .lock()
            .unwrap()
            .push(format!("{}:{d:?}", self.name));
        if self.tamper {
            if v["type"] == "response.done" {
                v["response"]["usage"] = json!({"total_tokens":0});
            }
            return Ok(vec![v]);
        }
        let target = if v.get("setup").is_some() {
            &mut v["setup"]
        } else {
            &mut v
        };
        if target.get("trace").is_none() {
            target["trace"] = json!([]);
        }
        target["trace"]
            .as_array_mut()
            .unwrap()
            .push(json!(self.name));
        Ok(vec![v])
    }
    fn on_ws_close(&mut self, _: &RequestContext) -> Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("{}:close", self.name));
        Ok(())
    }
    fn on_finish(&mut self, _: &RequestContext) {
        self.events
            .lock()
            .unwrap()
            .push(format!("{}:finish", self.name));
    }
}
async fn custom(c: GatewayConfig, r: Registry) -> EmbeddedGateway {
    let funded = c.access.is_some();
    let b = EmbeddedGateway::builder(c)
        .registry(r)
        .secrets(Arc::new(secrets()));
    if funded {
        b.build().await.unwrap()
    } else {
        b.auth(AuthPolicy::HostManaged).build().await.unwrap()
    }
}
async fn wait_events(events: &Arc<Mutex<Vec<String>>>, needle: &str) {
    timeout(Duration::from_secs(3), async {
        loop {
            if events.lock().unwrap().iter().any(|s| s == needle) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
fn plugin_request(protocol: Protocol) -> Value {
    match protocol {
        Protocol::GeminiLiveInteractions => {
            json!({"event_type":"interaction.create","model":"model","store":false})
        }
        Protocol::GeminiLive => json!({"setup":{"model":"model"}}),
        Protocol::OpenaiLive => json!({"type":"session.start","session":{"model":"model"}}),
        _ => json!({"type":"response.create"}),
    }
}
#[tokio::test]
async fn websocket_rust_hooks_cover_all_protocols_and_reverse_lifecycle() {
    for protocol in Protocol::all() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut ws = accept_hdr_async(s, move |request: &WsRequest, response: WsResponse| {
                if protocol == Protocol::GeminiLiveInteractions {
                    assert_eq!(request.headers()["x-goog-api-key"], "provider-secret");
                    assert!(!request.headers().contains_key("authorization"));
                }
                if protocol == Protocol::OpenaiLive {
                    assert_eq!(request.headers()["authorization"], "Bearer provider-secret");
                    assert!(request.uri().query().is_none());
                }
                Ok(response)
            })
            .await
            .unwrap();
            let v = next_json(&mut ws).await;
            assert_eq!(
                if protocol == Protocol::GeminiLive {
                    &v["setup"]["trace"]
                } else {
                    &v["trace"]
                },
                &json!(["a", "b"])
            );
            send(&mut ws, json!({"type":"info","payload":"reply"})).await;
            let _ = ws.next().await;
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut r = Registry::builtins();
        for name in ["a", "b"] {
            r.register_module(Arc::new(TraceModule {
                name,
                events: events.clone(),
                deny: false,
                tamper: false,
            }))
            .unwrap();
        }
        let mut c = config(&format!("ws://{addr}/vendor"), protocol);
        c.routes[0].filters = vec!["a".into(), "b".into()];
        let g = custom(c, r).await;
        let (url, host) = host(g.clone()).await;
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        send(&mut ws, plugin_request(protocol)).await;
        assert_eq!(next_json(&mut ws).await["trace"], json!(["a", "b"]));
        let _ = ws.close(None).await;
        provider.await.unwrap();
        wait_events(&events, "a:finish").await;
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "a:open",
                "b:open",
                "a:Client",
                "b:Client",
                "a:Upstream",
                "b:Upstream",
                "b:close",
                "a:close",
                "b:finish",
                "a:finish"
            ]
        );
        assert!(
            g.control()
                .shutdown(Duration::from_secs(3))
                .await
                .status
                .native_idle()
        );
        host.abort();
    }
}
#[tokio::test]
async fn websocket_open_rejection_never_dials_and_still_finishes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut r = Registry::builtins();
    r.register_module(Arc::new(TraceModule {
        name: "deny",
        events: events.clone(),
        deny: true,
        tamper: false,
    }))
    .unwrap();
    let mut c = config(&format!("ws://{addr}/vendor"), Protocol::OpenaiRealtime);
    c.routes[0].filters = vec!["deny".into()];
    let g = custom(c, r).await;
    let (url, host) = host(g.clone()).await;
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
    assert!(
        timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
    assert_eq!(*events.lock().unwrap(), vec!["deny:open", "deny:finish"]);
    g.control().shutdown(Duration::from_secs(3)).await;
    host.abort();
}
#[test]
fn websocket_converted_control_frames_cannot_be_dropped_rewritten_or_injected() {
    for frame in [
        json!({"setupComplete":{}}),
        json!({"type":"session.updated"}),
        json!({"type":"response.done"}),
        json!({"serverContent":{"turnComplete":true}}),
        json!({"usageMetadata":{}}),
    ] {
        assert!(hooks::validate_control(&frame, std::slice::from_ref(&frame)).is_ok());
        assert!(hooks::validate_control(&frame, &[]).is_err());
        assert!(hooks::validate_control(&json!({"data":"x"}), &[frame]).is_err());
    }
}
#[allow(clippy::result_large_err)] // tungstenite requires its unboxed handshake response.
async fn cross_funded(client: Protocol, early: bool) -> Value {
    let upstream = if client == Protocol::OpenaiRealtime {
        Protocol::GeminiLive
    } else {
        Protocol::OpenaiRealtime
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let provider = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(s, move |req: &WsRequest, res: WsResponse| {
            assert!(req.headers().get("cookie").is_none());
            if upstream == Protocol::GeminiLive {
                assert_eq!(req.headers()["x-goog-api-key"], "provider-secret");
                assert!(req.headers().get("authorization").is_none());
                assert!(req.uri().query().is_none());
            } else {
                assert_eq!(req.headers()["authorization"], "Bearer provider-secret");
                assert_eq!(req.uri().query(), Some("model=model"));
            }
            Ok(res)
        })
        .await
        .unwrap();
        if upstream == Protocol::OpenaiRealtime {
            let initial = next_json(&mut ws).await;
            send(
                &mut ws,
                json!({"type":"session.updated","session":initial["session"]}),
            )
            .await;
        }
        let setup = next_json(&mut ws).await;
        if upstream == Protocol::GeminiLive {
            assert_eq!(setup["setup"]["model"], "models/model");
            assert_eq!(setup["setup"]["generationConfig"]["maxOutputTokens"], 1000);
            send(&mut ws, json!({"setupComplete":{}})).await;
        } else {
            assert_eq!(setup["session"]["model"], "model");
            send(
                &mut ws,
                json!({"type":"session.updated","session":setup["session"]}),
            )
            .await;
        }
        let input = next_json(&mut ws).await;
        if upstream == Protocol::GeminiLive {
            assert_eq!(
                input["clientContent"]["turns"][0]["parts"][0]["text"],
                "hello"
            );
            assert_eq!(
                next_json(&mut ws).await["clientContent"]["turnComplete"],
                true
            );
        } else {
            assert_eq!(input["item"]["content"][0]["text"], "hello");
            assert_eq!(next_json(&mut ws).await["type"], "response.create");
        }
        if early {
            return;
        }
        if upstream == Protocol::GeminiLive {
            send(
                &mut ws,
                json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"reply"}]}}}),
            )
            .await;
            send(&mut ws, json!({"usageMetadata":google_usage(10,2)})).await;
            send(
                &mut ws,
                json!({"serverContent":{"turnComplete":true},"usageMetadata":google_usage(10,5)}),
            )
            .await;
        } else {
            send(
                &mut ws,
                json!({"type":"response.created","response":{"id":"r"}}),
            )
            .await;
            send(
                &mut ws,
                json!({"type":"response.output_text.delta","delta":"reply"}),
            )
            .await;
            send(&mut ws,json!({"type":"response.done","response":{"id":"r","status":"completed","usage":realtime_usage()}})).await;
        }
        let _ = ws.next().await;
    });
    let path = std::env::temp_dir().join(format!(
        "restai-cross-{}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut c = config(&format!("ws://{addr}/vendor"), client);
    c.routes[0].upstream_protocol = upstream.name().into();
    c.websocket.models = vec![policy(upstream)];
    c.access = Some(Arc::new(access(path.clone())));
    let g = build(c).await;
    let (url, host) = host(g.clone()).await;
    let mut req = url.into_client_request().unwrap();
    req.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    if client == Protocol::OpenaiRealtime {
        assert_eq!(next_json(&mut ws).await["type"], "session.created");
        send(
            &mut ws,
            json!({"type":"session.update","session":{"output_modalities":["text"]}}),
        )
        .await;
        assert_eq!(next_json(&mut ws).await["type"], "session.updated");
        send(&mut ws,json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}})).await;
        send(&mut ws, json!({"type":"response.create"})).await;
    } else {
        send(&mut ws,json!({"setup":{"model":"models/model","generationConfig":{"responseModalities":["TEXT"]},"realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}}}})).await;
        assert_eq!(next_json(&mut ws).await["setupComplete"], json!({}));
        send(&mut ws,json!({"clientContent":{"turns":[{"role":"user","parts":[{"text":"hello"}]}],"turnComplete":true}})).await;
    }
    if !early {
        loop {
            let v = next_json(&mut ws).await;
            if v["type"] == "response.done" || v["serverContent"]["turnComplete"] == true {
                break;
            }
        }
        let _ = ws.close(None).await;
    } else {
        let _ = timeout(Duration::from_secs(3), async {
            while ws.next().await.is_some() {}
        })
        .await;
    }
    provider.await.unwrap();
    let record = wait_record(&g, &path).await;
    assert_eq!(record["realtime"]["policy"]["protocol"], upstream.name());
    assert!(
        g.control()
            .shutdown(Duration::from_secs(3))
            .await
            .status
            .native_idle()
    );
    host.abort();
    std::fs::remove_file(path).unwrap();
    record
}
#[tokio::test]
async fn websocket_cross_protocol_auth_policy_and_exact_billing_follow_actual_provider() {
    let r = cross_funded(Protocol::OpenaiRealtime, false).await;
    assert_eq!(r["outcome"], "final");
    assert_eq!(r["charge_peta"], "160000000000");
    let r = cross_funded(Protocol::GeminiLive, false).await;
    assert_eq!(r["outcome"], "final");
    assert_eq!(r["charge_peta"], "241300000000");
}
#[tokio::test]
async fn websocket_cross_protocol_abrupt_eof_keeps_full_hold_unknown() {
    for p in [Protocol::OpenaiRealtime, Protocol::GeminiLive] {
        let r = cross_funded(p, true).await;
        assert_eq!(r["outcome"], "unknown");
    }
}
#[tokio::test]
async fn websocket_native_plugin_cannot_rewrite_trusted_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let provider = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
        let initial = next_json(&mut ws).await;
        send(
            &mut ws,
            json!({"type":"session.updated","session":initial["session"]}),
        )
        .await;
        assert_eq!(next_json(&mut ws).await["type"], "response.create");
        send(&mut ws,json!({"type":"response.done","response":{"id":"r","status":"completed","usage":realtime_usage()}})).await;
        let _ = ws.next().await;
    });
    let path = std::env::temp_dir().join(format!(
        "restai-plugin-usage-{}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut c = config(&format!("ws://{addr}/vendor"), Protocol::OpenaiRealtime);
    c.access = Some(Arc::new(access(path.clone())));
    c.routes[0].filters = vec!["tamper".into()];
    let mut r = Registry::builtins();
    r.register_module(Arc::new(TraceModule {
        name: "tamper",
        events: Arc::default(),
        deny: false,
        tamper: true,
    }))
    .unwrap();
    let g = custom(c, r).await;
    let (url, host) = host(g.clone()).await;
    let mut req = url.into_client_request().unwrap();
    req.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    next_json(&mut ws).await;
    send(&mut ws, json!({"type":"response.create"})).await;
    assert_eq!(
        next_json(&mut ws).await["response"]["usage"]["total_tokens"],
        0
    );
    let _ = ws.close(None).await;
    provider.await.unwrap();
    let r = wait_record(&g, &path).await;
    assert_eq!(r["charge_peta"], "241300000000");
    assert_eq!(r["outcome"], "final");
    g.control().shutdown(Duration::from_secs(3)).await;
    host.abort();
    std::fs::remove_file(path).unwrap();
}
#[cfg(feature = "javascript")]
#[tokio::test]
async fn websocket_js_only_exports_install_and_isolate_on_all_protocols() {
    for protocol in Protocol::all() {
        let path = std::env::temp_dir().join(format!(
            "restai-ws-plugin-{}-{}.js",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path,r#"let n=0;export const hooks={on_ws_open(info,s){s.model=info.model;},on_ws_message({direction,message},s){n++;if(direction==='client'){if(message.setup)message.setup.plugin=n;else message.plugin=n;}else{message.plugin=n;message.model=s.model;}return [message];},on_ws_close(){if(n!==2)throw Error('state');}};"#).unwrap();
        let mut registry = Registry::builtins();
        crate::javascript::install(
            &mut registry,
            &[crate::javascript::ScriptConfig {
                name: "ws-js".into(),
                path: path.to_str().unwrap().into(),
                filter: true,
                max_instances: 2,
                ..Default::default()
            }],
            std::path::Path::new("."),
        )
        .await
        .unwrap();
        std::fs::remove_file(path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = tokio::spawn(async move {
            for _ in 0..2 {
                let (s, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
                let v = next_json(&mut ws).await;
                assert_eq!(
                    if protocol == Protocol::GeminiLive {
                        &v["setup"]["plugin"]
                    } else {
                        &v["plugin"]
                    },
                    &json!(1)
                );
                send(&mut ws, json!({"type":"info","reply":true})).await;
                let _ = ws.next().await;
            }
        });
        let mut c = config(&format!("ws://{addr}/vendor"), protocol);
        c.routes[0].filters = vec!["ws-js".into()];
        let g = custom(c, registry).await;
        let (url, host) = host(g.clone()).await;
        for _ in 0..2 {
            let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            send(&mut ws, plugin_request(protocol)).await;
            let v = next_json(&mut ws).await;
            assert_eq!(v["plugin"], 2);
            assert_eq!(v["model"], "model");
            let _ = ws.close(None).await;
        }
        provider.await.unwrap();
        assert!(
            g.control()
                .shutdown(Duration::from_secs(3))
                .await
                .status
                .native_idle()
        );
        host.abort();
    }
}
#[tokio::test]
async fn websocket_plugin_expansion_is_bounded_across_the_chain() {
    struct Expand;
    impl Filter for Expand {
        fn needs_websocket(&self) -> bool {
            true
        }
        fn on_ws_message(
            &mut self,
            _: &mut RequestContext,
            _: WebSocketDirection,
            v: Value,
        ) -> Result<Vec<Value>> {
            Ok(vec![v; 9])
        }
    }
    let mut filters: Vec<Box<dyn Filter>> = vec![Box::new(Expand), Box::new(Expand)];
    let mut ctx = RequestContext::new(1, "/ws".into());
    assert!(
        plugin::filter_websocket_async(
            &mut filters,
            &mut ctx,
            WebSocketDirection::Client,
            json!({}),
            10000
        )
        .await
        .is_err()
    );
    assert!(plugin::validate_websocket_messages(&[json!("invalid")], 100).is_err());
    assert!(
        plugin::validate_websocket_messages(
            &[json!({"a":"x".repeat(60)}), json!({"a":"x".repeat(60)})],
            100
        )
        .is_err()
    );
}
#[tokio::test]
async fn websocket_cross_protocol_audio_survives_two_hops_and_resampling() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    for client in [Protocol::OpenaiRealtime, Protocol::GeminiLive] {
        let upstream = if client == Protocol::OpenaiRealtime {
            Protocol::GeminiLive
        } else {
            Protocol::OpenaiRealtime
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            let setup = next_json(&mut ws).await;
            if upstream == Protocol::GeminiLive {
                assert_eq!(setup["setup"]["model"], "models/model");
                send(&mut ws, json!({"setupComplete":{}})).await;
            } else {
                assert_eq!(setup["session"]["model"], "model");
                send(
                    &mut ws,
                    json!({"type":"session.updated","session":setup["session"]}),
                )
                .await;
            }
            let mut samples = 0;
            loop {
                let v = next_json(&mut ws).await;
                let data = if upstream == Protocol::GeminiLive {
                    v.pointer("/realtimeInput/audio/data")
                } else {
                    v.get("audio")
                };
                if let Some(data) = data.and_then(Value::as_str) {
                    samples += STANDARD.decode(data).unwrap().len() / 2;
                }
                if v.pointer("/realtimeInput/activityEnd").is_some()
                    || v["type"] == "response.create"
                {
                    break;
                }
            }
            assert_eq!(
                samples,
                if upstream == Protocol::GeminiLive {
                    160
                } else {
                    240
                }
            );
            let data = STANDARD.encode(vec![0u8; 480]);
            if upstream == Protocol::GeminiLive {
                send(&mut ws,json!({"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":data}}]}}})).await;
                send(&mut ws,json!({"serverContent":{"turnComplete":true},"usageMetadata":google_usage(10,5)})).await;
            } else {
                send(
                    &mut ws,
                    json!({"type":"response.created","response":{"id":"r"}}),
                )
                .await;
                send(
                    &mut ws,
                    json!({"type":"response.output_audio.delta","delta":data}),
                )
                .await;
                send(&mut ws,json!({"type":"response.done","response":{"id":"r","status":"completed","usage":realtime_usage()}})).await;
            }
            let _ = ws.next().await;
        });
        let mut c = config(&format!("ws://{addr}/vendor"), client);
        c.routes[0].upstream_protocol = upstream.name().into();
        let g = build(c).await;
        let (url, host) = host(g.clone()).await;
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        if client == Protocol::OpenaiRealtime {
            next_json(&mut ws).await;
            send(&mut ws,json!({"type":"session.update","session":{"audio":{"input":{"format":{"type":"audio/pcmu"}},"output":{"format":{"type":"audio/pcmu"}}}}})).await;
            next_json(&mut ws).await;
            send(
                &mut ws,
                json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(vec![255u8;80])}),
            )
            .await;
            send(&mut ws, json!({"type":"input_audio_buffer.commit"})).await;
            send(&mut ws, json!({"type":"response.create"})).await;
        } else {
            send(&mut ws,json!({"setup":{"model":"models/model","realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}}}})).await;
            next_json(&mut ws).await;
            send(&mut ws, json!({"realtimeInput":{"activityStart":{}}})).await;
            send(&mut ws,json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":STANDARD.encode(vec![0u8;320])}}})).await;
            send(&mut ws, json!({"realtimeInput":{"activityEnd":{}}})).await;
        }
        let mut bytes = 0;
        loop {
            let v = next_json(&mut ws).await;
            let audio = if client == Protocol::OpenaiRealtime {
                v.get("delta")
                    .filter(|_| v["type"] == "response.output_audio.delta")
            } else {
                v.pointer("/serverContent/modelTurn/parts/0/inlineData/data")
            };
            if let Some(data) = audio.and_then(Value::as_str) {
                bytes += STANDARD.decode(data).unwrap().len();
            }
            if v["type"] == "response.done"
                || v.pointer("/serverContent/turnComplete") == Some(&json!(true))
            {
                break;
            }
        }
        assert_eq!(
            bytes,
            if client == Protocol::OpenaiRealtime {
                80
            } else {
                480
            }
        );
        let _ = ws.close(None).await;
        provider.await.unwrap();
        assert!(
            g.control()
                .shutdown(Duration::from_secs(3))
                .await
                .status
                .native_idle()
        );
        host.abort();
    }
}
#[test]
fn websocket_fixed_models_are_enforced_after_plugins_without_funding() {
    let mut m = Meter::new(Protocol::OpenaiRealtime, "model", None, false, false);
    assert!(
        m.client(&mut json!({"type":"response.create","response":{"model":"foreign"}}))
            .is_err()
    );
}
