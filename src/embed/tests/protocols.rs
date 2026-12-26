mod support;
#[cfg(feature = "protocol-openai")]
use support::*;
#[cfg(feature = "protocol-openai")]
mod openai_tests {
    use super::*;
    use bytes::{Buf, Bytes};
    use http::{Response, StatusCode};
    use http_body::Frame;
    use http_body_util::BodyExt;
    use restai_embed::*;
    use serde_json::json;
    #[cfg(feature = "protocol-anthropic")]
    use std::sync::Mutex;
    use std::{sync::Arc, time::Duration};
    fn native(url: &str) -> GatewayConfig {
        let mut c = config(url);
        c.routes[0].path = "/v1/chat/completions".into();
        c.routes[0].client_protocol = "openai".into();
        c.routes[0].upstream_protocol = "openai".into();
        c
    }
    fn req(stream: bool) -> http::Request<http_body_util::Full<Bytes>> {
        request_at(
            "/v1/chat/completions",
            json!({"model":"alias","messages":[{"role":"user","content":"hi"}],"stream":stream}),
        )
    }
    async fn g(c: GatewayConfig) -> EmbeddedGateway {
        let mut r = plugin::Registry::default();
        r.register_adapter(Arc::new(protocol::openai::Adapter))
            .unwrap();
        EmbeddedGateway::builder(c)
            .registry(r)
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .unwrap()
    }
    #[tokio::test]
    async fn inference_stream_waits_beyond_configured_idle_and_lifetime() {
        let server = mock(move |_| async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(stream(async_stream::try_stream! {
                    tokio::time::sleep(Duration::from_millis(2200)).await;
                    yield Frame::data(Bytes::from_static(b"data: [DONE]\n\n"));
                }))
                .unwrap()
        })
        .await;
        let mut c = native(&server.url);
        c.stream_idle_timeout_secs = 2;
        c.heartbeat_secs = 1;
        c.max_stream_secs = 1;
        let gateway = g(c).await;
        let response = gateway.handle(req(true)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            b"data: [DONE]\n\n"[..]
        );
    }
    #[tokio::test]
    async fn inference_waits_beyond_configured_header_and_body_timeouts() {
        let server = mock(move |_| async move {
            tokio::time::sleep(Duration::from_millis(1100)).await;
            Response::builder()
                .header("content-type", "application/json")
                .header("content-length", "11")
                .body(stream(async_stream::try_stream! {
                    yield Frame::data(Bytes::from_static(b"{\"ok\":"));
                    tokio::time::sleep(Duration::from_millis(1100)).await;
                    yield Frame::data(Bytes::from_static(b"true}"));
                }))
                .unwrap()
        })
        .await;
        let mut c = native(&server.url);
        c.upstream_header_timeout_secs = 1;
        c.body_timeout_secs = 1;
        let gateway = g(c).await;
        let response = gateway.handle(req(false)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            b"{\"ok\":true}"[..]
        );
    }
    #[tokio::test]
    async fn opaque_known_length_json_streams_first_chunk_without_waiting_for_tail() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let wait = gate.clone();
        let server=mock(move |_|{let wait=wait.clone();async move {
            Response::builder().header("content-length","11").body(stream(async_stream::try_stream! {
                yield Frame::data(Bytes::from_static(b"{\"ok\":"));
                let _p=wait.acquire().await.unwrap();yield Frame::data(Bytes::from_static(b"true}"));
            })).unwrap()
        }}).await;
        let g = g(native(&server.url)).await;
        let response = tokio::time::timeout(Duration::from_millis(500), g.handle(req(false)))
            .await
            .unwrap();
        assert_eq!(response.headers()["content-length"], "11");
        let mut body = response.into_body();
        let mut first = tokio::time::timeout(Duration::from_millis(500), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .ok()
            .unwrap();
        assert_eq!(first.chunk(), b"{\"ok\":");
        first.advance(first.remaining());
        drop(first);
        assert_eq!(g.control().status().buffered_body_bytes, 0);
        gate.add_permits(1);
        let tail = body.collect().await.unwrap().to_bytes();
        assert_eq!(tail, b"true}"[..]);
    }
    #[tokio::test]
    async fn transparent_sse_is_byte_exact_and_backpressure_does_not_pre_read() {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p = polls.clone();
        let server = mock(move |_| {
            let p = p.clone();
            async move {
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(stream(async_stream::try_stream! {
                        p.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
                        yield Frame::data(Bytes::from_static(b"data: {\"half\":"));
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        yield Frame::data(Bytes::from_static(b"1}\n\ndata: [DONE]\n\n"));
                    }))
                    .unwrap()
            }
        })
        .await;
        let g = g(native(&server.url)).await;
        let response = g.handle(req(true)).await;
        let data = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(data, b"data: {\"half\":1}\n\ndata: [DONE]\n\n"[..]);
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn known_length_truncation_becomes_transport_error_after_headers() {
        // Raw TCP deliberately violates Content-Length rather than asking Hyper
        // to generate an invalid response.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut input = [0; 4096];
            let _ = socket.read(&mut input).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 30\r\nconnection: close\r\n\r\n{\"ok\":true}").await.unwrap();
        });
        let g = g(native(&url)).await;
        let response = g.handle(req(false)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.into_body().collect().await.is_err());
        server.await.unwrap();
        assert_eq!(g.control().status().tasks.requests, 0);
    }
    #[cfg(feature = "protocol-anthropic")]
    #[tokio::test]
    async fn native_cross_protocol_json_and_billing_reuse_sdk_contracts() {
        struct Billing(Arc<Mutex<Option<restai_embed::billing_sdk::BillingRecord>>>);
        impl plugin::Module for Billing {
            fn name(&self) -> &str {
                "bill"
            }
            fn create(&self) -> Box<dyn plugin::Filter> {
                Box::new(Billing(self.0.clone()))
            }
        }
        impl plugin::Filter for Billing {
            fn needs_request_json(&self) -> bool {
                false
            }
            fn needs_response_json(&self) -> bool {
                false
            }
            fn needs_sse_events(&self) -> bool {
                false
            }
            fn needs_billing(&self) -> bool {
                true
            }
            fn on_finish(&mut self, c: &plugin::RequestContext) {
                *self.0.lock().unwrap() = Some(c.billing.clone());
            }
        }
        let seen = Arc::new(Mutex::new(None));
        let upstream = seen.clone();
        let server=mock(move|r|{let seen=upstream.clone();async move{
            let body=r.into_body().collect().await.unwrap().to_bytes();let request:serde_json::Value=serde_json::from_slice(&body).unwrap();
            assert_eq!(request["model"],"provider-model");assert_eq!(request["max_tokens"],32);
            *seen.lock().unwrap()=Some(request);
            Response::new(json_body(json!({"id":"msg","type":"message","role":"assistant","model":"provider-model",
                "content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":1}})))
        }}).await;
        let mut c = native(&server.url);
        c.routes[0].upstream_protocol = "anthropic".into();
        c.routes[0].upstream_model = Some("provider-model".into());
        c.routes[0].filters = vec!["bill".into()];
        c.json_offload_threshold_bytes = 1;
        let billing = Arc::new(Mutex::new(None));
        let mut registry = plugin::Registry::builtins();
        registry
            .register_module(Arc::new(Billing(billing.clone())))
            .unwrap();
        let g = EmbeddedGateway::builder(c)
            .registry(registry)
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .unwrap();
        let response=g.handle(request_at("/v1/chat/completions",json!({"model":"alias","messages":[{"role":"user","content":"hi"}],"max_tokens":32}))).await;
        let result: serde_json::Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(result["choices"][0]["message"]["content"], "hello");
        assert_eq!(result["model"], "alias");
        assert!(seen.lock().unwrap().is_some());
        let record = billing.lock().unwrap().clone().unwrap();
        assert_eq!(record.total_tokens(), Some(6));
        assert_eq!(g.control().status().tasks.json_jobs, 0);
    }
    #[cfg(all(feature = "protocol-gemini", feature = "axum"))]
    #[tokio::test]
    async fn gemini_url_metadata_survives_host_mount() {
        use ::tower::ServiceExt;
        let server=mock(|r|async move{assert!(r.uri().path().ends_with(":generateContent"));
            Response::new(json_body(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"hello"}]},"finishReason":"STOP"}]})))
        }).await;
        let mut c = native(&format!(
            "{}/v1beta/models/upstream:generateContent",
            server.url
        ));
        c.routes[0].path = "/v1beta/models/client:generateContent".into();
        c.routes[0].client_protocol = "gemini".into();
        c.routes[0].upstream_protocol = "gemini".into();
        let g = EmbeddedGateway::builder(c)
            .registry(plugin::Registry::builtins())
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .unwrap();
        let app = ::axum::Router::new().nest("/ai", restai_embed::axum::router(g));
        let response = app
            .oneshot(request_at(
                "/ai/v1beta/models/client:generateContent",
                json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(text(response).await.contains("hello"));
    }
}

#[cfg(all(feature = "protocol-openai", feature = "protocol-anthropic"))]
#[tokio::test]
async fn anthropic_sse_converts_incrementally_through_native_and_bytes_adapters() {
    use bytes::Bytes;
    use http::Response;
    use http_body::Frame;
    use http_body_util::BodyExt;
    use restai_embed::*;
    use serde_json::json;
    let server=mock(|_|async{
        let events=[
            json!({"type":"message_start","message":{"id":"msg","model":"provider","usage":{"input_tokens":5,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ];
        let packets=events.into_iter().map(|v|Ok(Frame::data(Bytes::from(format!("event: {}\ndata: {v}\n\n",v["type"].as_str().unwrap())))));
        Response::builder().header("content-type","text/event-stream").body(stream(futures_util::stream::iter(packets))).unwrap()
    }).await;
    let mut c = config(&server.url);
    c.routes[0].client_protocol = "openai".into();
    c.routes[0].upstream_protocol = "anthropic".into();
    let g = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap();
    for bytes_adapter in [false, true] {
        let response = g
            .handle(request_at(
                "/custom",
                json!({"model":"alias","messages":[{"role":"user","content":"hi"}],"max_tokens":32,
            "stream":true,"stream_options":{"include_usage":true}}),
            ))
            .await;
        assert_eq!(response.status(), http::StatusCode::OK);
        let bytes = if bytes_adapter {
            response
                .into_body()
                .into_bytes_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
        } else {
            response.into_body().collect().await.unwrap().to_bytes()
        };
        let mut decoder = sse::Decoder::new(1024 * 1024);
        let events = decoder.push_bytes(bytes).unwrap();
        decoder.finish().unwrap();
        assert_eq!(events.last().unwrap().data, "[DONE]");
        let chunks: Vec<serde_json::Value> = events
            .iter()
            .filter(|e| e.data != b"[DONE]"[..])
            .map(|e| serde_json::from_slice(&e.data).unwrap())
            .collect();
        assert!(
            chunks
                .iter()
                .any(|v| v["choices"][0]["delta"]["content"] == "你好")
        );
        assert!(chunks.iter().any(|v| v["usage"]["total_tokens"] == 7));
    }
}
