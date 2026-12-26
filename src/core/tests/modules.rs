//! Run for every feature combination, including a core with no builtin codecs.
use restai::{
    config::{Config, Route},
    plugin::Registry,
    protocol::{BuiltinAdapter, Delta, ProtocolAdapter, WireProtocol},
    sse::Event,
};

const PROTOCOLS: [WireProtocol; 3] = [
    WireProtocol::Openai,
    WireProtocol::Anthropic,
    WireProtocol::Gemini,
];

fn route(protocol: WireProtocol) -> Route {
    Route {
        path: if protocol == WireProtocol::Gemini {
            "/v1beta/models/test:generateContent".into()
        } else {
            "/test".into()
        },
        client_protocol: protocol.name().into(),
        upstream_protocol: protocol.name().into(),
        upstream_url: "http://127.0.0.1:9/v1beta/models/test:generateContent".into(),
        upstream_model: None,
        api_key_env: None,
        byok: false,
        stream: None,
        filters: Vec::new(),
        portal_models: false,
    }
}

#[test]
fn builtin_registry_contains_exactly_the_compiled_modules() {
    let registry = Registry::builtins();
    for protocol in PROTOCOLS {
        assert_eq!(
            registry.adapter(protocol.name()).is_ok(),
            protocol.is_enabled()
        );
        let config = Config {
            routes: vec![route(protocol)],
            ..Config::default()
        };
        assert_eq!(config.validate(&registry).is_ok(), protocol.is_enabled());
    }
    assert_eq!(
        registry.adapter("gemini-interactions").is_ok(),
        WireProtocol::Gemini.is_enabled()
    );
    assert!(registry.adapter("not-a-protocol").is_err());
}

#[test]
fn an_empty_registry_does_not_implicitly_import_any_protocol() {
    for protocol in PROTOCOLS {
        assert!(Registry::default().adapter(protocol.name()).is_err());
    }
}

#[test]
fn disabled_facades_fail_closed_without_panicking_or_creating_a_working_codec() {
    for protocol in PROTOCOLS.into_iter().filter(|p| !p.is_enabled()) {
        let adapter = BuiltinAdapter(protocol);
        assert!(adapter.builtin_protocol().is_none());
        assert!(adapter.decode_request_slice(b"{}", "/test").is_err());
        assert!(adapter.decode_response_slice(b"{}").is_err());
        let error = Registry::builtins().adapter(protocol.name()).err().unwrap();
        assert!(
            error
                .to_string()
                .contains(&format!("enable protocol-{}", protocol.name()))
        );
        assert!(
            adapter
                .stream_decoder(1024)
                .decode(Event::data("{}"))
                .is_err()
        );
        assert!(adapter.stream_decoder(1024).finish().is_err());
        assert!(
            adapter
                .stream_encoder("test", true, 1024)
                .encode(Delta::End)
                .is_err()
        );
    }
}

// A third-party protocol can operate without compiling any builtin module.
struct Private;
impl ProtocolAdapter for Private {
    fn name(&self) -> &str {
        "private"
    }
    fn decode_request(
        &self,
        _value: serde_json::Value,
    ) -> restai::Result<restai::protocol::GenerateRequest> {
        Err(restai::Error::Unsupported("test adapter".into()))
    }
    fn encode_request(
        &self,
        _request: &restai::protocol::GenerateRequest,
    ) -> restai::Result<serde_json::Value> {
        Ok(serde_json::json!({"private":true}))
    }
    fn decode_response(
        &self,
        _value: serde_json::Value,
    ) -> restai::Result<restai::protocol::Completion> {
        Err(restai::Error::Unsupported("test adapter".into()))
    }
    fn encode_response(
        &self,
        _response: &restai::protocol::Completion,
    ) -> restai::Result<serde_json::Value> {
        Ok(serde_json::json!({"private":true}))
    }
    fn stream_decoder(&self, _max: usize) -> Box<dyn restai::protocol::StreamDecoder> {
        Box::new(Private)
    }
    fn stream_encoder(
        &self,
        _model: &str,
        _usage: bool,
        _max: usize,
    ) -> Box<dyn restai::protocol::StreamEncoder> {
        Box::new(Private)
    }
}
impl restai::protocol::StreamDecoder for Private {
    fn decode(&mut self, _event: Event) -> restai::Result<Vec<Delta>> {
        Ok(vec![Delta::End])
    }
    fn finish(&mut self) -> restai::Result<Vec<Delta>> {
        Ok(Vec::new())
    }
}
impl restai::protocol::StreamEncoder for Private {
    fn encode(&mut self, _delta: Delta) -> restai::Result<Vec<Event>> {
        Ok(vec![Event::data("private")])
    }
}
#[test]
fn third_party_module_and_default_transport_work_without_builtins() {
    let mut registry = Registry::default();
    registry
        .register_adapter(std::sync::Arc::new(Private))
        .unwrap();
    assert!(
        registry
            .register_adapter(std::sync::Arc::new(Private))
            .is_err()
    );
    let mut r = route(WireProtocol::Openai);
    r.client_protocol = "private".into();
    r.upstream_protocol = "private".into();
    let config = Config {
        routes: vec![r],
        ..Config::default()
    };
    let gateway = restai::gateway::Gateway::new(config, registry.clone()).unwrap();
    drop(gateway);
    let adapter = registry.adapter("private").unwrap();
    let headers = adapter.upstream_headers(Some("secret")).unwrap();
    assert_eq!(headers[http::header::AUTHORIZATION], "Bearer secret");
    assert!(headers[http::header::AUTHORIZATION].is_sensitive());
    assert!(adapter.path_metadata("/test").unwrap().is_none());
    assert!(
        adapter
            .stream_decoder(1024)
            .decode(Event::data("anything"))
            .is_ok()
    );
}

#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
mod native {
    use super::*;
    use restai::protocol::{Completion, Content, GenerateRequest, Message, StopReason, Usage};
    use std::sync::Arc;

    fn check(adapter: Arc<dyn ProtocolAdapter>, protocol: WireProtocol) {
        let mut registry = Registry::default();
        registry.register_adapter(adapter.clone()).unwrap();
        assert_eq!(
            registry
                .adapter(protocol.name())
                .unwrap()
                .builtin_protocol(),
            Some(protocol)
        );
        for other in PROTOCOLS.into_iter().filter(|p| *p != protocol) {
            assert!(registry.adapter(other.name()).is_err());
        }
        let path = route(protocol).path;
        let canonical = GenerateRequest {
            openai_options: None,
            generation_options: Default::default(),
            reasoning: None,
            model: "test".into(),
            messages: vec![Message {
                role: "user".into(),
                content: vec![Content::Text("hello 世界".into())],
            }],
            stream: false,
            max_tokens: Some(32),
            temperature: Some(0.2),
            top_p: None,
            stop: Vec::new(),
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            output_format: None,
            legacy_function_calls: false,
            verbosity: None,
            include_usage: true,
        };
        let request = adapter.encode_request(&canonical).unwrap();
        let facade = BuiltinAdapter(protocol);
        assert_eq!(request, facade.encode_request(&canonical).unwrap());
        let mut bytes = restai::json::to_vec(&request).unwrap();
        let (metadata, decoded) = adapter.decode_request_buffer(&mut bytes, &path).unwrap();
        assert_eq!(metadata.model, "test");
        assert!(!metadata.stream);
        assert_eq!(decoded.messages[0].content, canonical.messages[0].content);
        let sliced = facade
            .decode_request_slice(&restai::json::to_vec(&request).unwrap(), &path)
            .unwrap();
        assert_eq!(sliced.messages[0].content, canonical.messages[0].content);
        let completion = Completion {
            openai_metadata: None,
            id: "id".into(),
            model: "test".into(),
            content: vec![Content::Text("reply 世界".into())],
            reason: StopReason::Stop,
            usage: Usage::new(5, 2),
        };
        let response = adapter.encode_response(&completion).unwrap();
        let mut bytes = restai::json::to_vec(&response).unwrap();
        let decoded = adapter.decode_response_buffer(&mut bytes).unwrap();
        assert_eq!(decoded.content, completion.content);
        assert_eq!(decoded.usage, completion.usage);
        assert_eq!(
            facade
                .decode_response_slice(&restai::json::to_vec(&response).unwrap())
                .unwrap()
                .content,
            completion.content
        );
        let mut decoder = adapter.stream_decoder(4096);
        let mut encoder = adapter.stream_encoder("test", true, 4096);
        let mut deltas = Vec::new();
        for delta in [
            Delta::Start {
                id: "id".into(),
                model: "test".into(),
                usage: Usage::default(),
            },
            Delta::Text("reply 世界".into()),
            Delta::Usage(completion.usage),
            Delta::Finish(StopReason::Stop),
            Delta::End,
        ] {
            for event in encoder.encode(delta).unwrap() {
                deltas.extend(decoder.decode(event).unwrap());
            }
        }
        deltas.extend(decoder.finish().unwrap());
        assert!(decoder.is_complete());
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, Delta::Text(text) if text == "reply 世界"))
        );
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, Delta::Usage(u) if *u == completion.usage))
        );
        assert!(matches!(deltas.last(), Some(Delta::End)));
        let headers = adapter.upstream_headers(Some("secret")).unwrap();
        let key = match protocol {
            WireProtocol::Openai => "authorization",
            WireProtocol::Anthropic => "x-api-key",
            WireProtocol::Gemini => "x-goog-api-key",
        };
        assert!(headers[key].is_sensitive());
        assert_eq!(
            headers[key],
            if protocol == WireProtocol::Openai {
                "Bearer secret"
            } else {
                "secret"
            }
        );
        assert!(adapter.upstream_headers(Some("bad\r\nkey")).is_err());
        let body = adapter.error_body(http::StatusCode::BAD_GATEWAY, "sanitized");
        assert!(body.to_string().contains("sanitized"));
        let _ = restai::gateway::Gateway::new(
            Config {
                routes: vec![route(protocol)],
                ..Config::default()
            },
            registry,
        )
        .unwrap();
    }

    #[cfg(feature = "protocol-openai")]
    #[test]
    fn independently_register_openai() {
        check(
            Arc::new(restai::protocol::openai::Adapter),
            WireProtocol::Openai,
        );
    }
    #[cfg(feature = "protocol-anthropic")]
    #[test]
    fn independently_register_anthropic() {
        check(
            Arc::new(restai::protocol::anthropic::Adapter),
            WireProtocol::Anthropic,
        );
    }
    #[cfg(feature = "protocol-gemini")]
    #[test]
    fn independently_register_gemini() {
        let adapter = restai::protocol::gemini::Adapter;
        check(Arc::new(adapter), WireProtocol::Gemini);
        let url = reqwest::Url::parse("https://example.com/v1beta/models/m:generateContent?test=1")
            .unwrap();
        let urls = adapter.upstream_urls(url.clone(), None).unwrap();
        assert!(urls[0].path().ends_with(":generateContent"));
        assert!(urls[1].path().ends_with(":streamGenerateContent"));
        assert!(urls[1].query_pairs().any(|(k, v)| k == "alt" && v == "sse"));
        assert!(adapter.upstream_urls(url, Some("not-allowed")).is_err());
        assert!(
            adapter
                .validate_client_path("/v1/chat/completions")
                .is_err()
        );
        let meta = adapter
            .path_metadata("/v1beta/models/m:streamGenerateContent")
            .unwrap()
            .unwrap();
        assert!(meta.stream);
        assert_eq!(meta.model, "m");
    }

    #[tokio::test]
    async fn single_module_gateway_preserves_json_and_sse_wire_and_uses_prepared_urls() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_util::sync::CancellationToken;
        for protocol in PROTOCOLS.into_iter().filter(|p| p.is_enabled()) {
            for streaming in [false, true] {
                let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let upstream_address = upstream.local_addr().unwrap();
                // Arbitrary valid JSON / SSE demonstrates the native opaque path
                // is still byte-exact, even for unknown provider fields and CRLF.
                let payload: &'static [u8] = if streaming {
                    b": keepalive\r\ndata: {\"vendor\":1}\r\n\r\n"
                } else {
                    b" { \"vendor\" : 1.2300e+04 } "
                };
                let mock = tokio::spawn(async move {
                    let (mut socket, _) = upstream.accept().await.unwrap();
                    let mut input = Vec::new();
                    let header_end = loop {
                        if let Some(i) = input.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                        let mut bytes = [0u8; 4096];
                        let n = socket.read(&mut bytes).await.unwrap();
                        assert_ne!(n, 0);
                        input.extend_from_slice(&bytes[..n]);
                        assert!(input.len() < 8192);
                    };
                    let headers = String::from_utf8(input[..header_end].to_vec())
                        .unwrap()
                        .to_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    while input.len() - header_end < length {
                        let mut bytes = [0u8; 4096];
                        let n = socket.read(&mut bytes).await.unwrap();
                        assert_ne!(n, 0);
                        input.extend_from_slice(&bytes[..n]);
                    }
                    let expected = if protocol == WireProtocol::Gemini && streaming {
                        "post /v1beta/models/test:streamgeneratecontent?alt=sse http/1.1\r\n"
                    } else {
                        "post /v1beta/models/test:generatecontent http/1.1\r\n"
                    };
                    assert!(headers.starts_with(expected), "{headers}");
                    assert_eq!(
                        headers.contains("anthropic-version: 2023-06-01"),
                        protocol == WireProtocol::Anthropic
                    );
                    let mime = if streaming {
                        "text/event-stream"
                    } else {
                        "application/json"
                    };
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len()).as_bytes()).await.unwrap();
                    socket.write_all(payload).await.unwrap();
                });
                let mut r = route(protocol);
                r.upstream_url =
                    format!("http://{upstream_address}/v1beta/models/test:generateContent");
                r.stream = Some(streaming);
                let path = r.path.clone();
                let mut registry = Registry::default();
                registry
                    .register_adapter(Registry::builtins().adapter(protocol.name()).unwrap())
                    .unwrap();
                let gateway = restai::gateway::Gateway::new(
                    Config {
                        routes: vec![r],
                        ..Config::default()
                    },
                    registry,
                )
                .unwrap();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let stop = CancellationToken::new();
                let token = stop.clone();
                let server = tokio::spawn(async move {
                    gateway.serve(listener, token).await.unwrap();
                });
                let response = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap()
                    .post(format!("http://{address}{path}"))
                    .json(&serde_json::json!({"model":"test","messages":[{"role":"user","content":"hello"}]}))
                    .send().await.unwrap();
                assert!(response.status().is_success());
                assert_eq!(response.bytes().await.unwrap().as_ref(), payload);
                mock.await.unwrap();
                stop.cancel();
                tokio::time::timeout(Duration::from_secs(3), server)
                    .await
                    .unwrap()
                    .unwrap();
            }
        }
    }

    #[cfg(all(feature = "protocol-openai", feature = "protocol-anthropic"))]
    #[test]
    fn fused_native_token_conversion_keeps_the_original_allocation_budget() {
        use std::hint::black_box;
        let mut decoder = restai::protocol::anthropic::Adapter.stream_decoder(4096);
        let mut encoder = restai::protocol::openai::Adapter.stream_encoder("client", false, 4096);
        let mut output = Vec::with_capacity(1);
        for value in [
            serde_json::json!({"type":"message_start","message":{"id":"m","model":"t"}}),
            serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ] {
            decoder
                .transcode_into(
                    Event::json(value["type"].as_str(), &value).unwrap(),
                    encoder.as_mut(),
                    &mut output,
                )
                .unwrap();
            output.clear();
        }
        let event = Event::json(Some("content_block_delta"), &serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello 世界"}})).unwrap();
        let mut token = || {
            decoder
                .transcode_into(event.clone(), encoder.as_mut(), &mut output)
                .unwrap();
            for event in output.drain(..) {
                black_box(event.encode().unwrap());
            }
        };
        for _ in 0..100 {
            token();
        }
        let n = 1000;
        let allocations = allocation_counter::measure(|| {
            for _ in 0..n {
                token();
            }
        });
        // Pre-refactor release baseline: 3 allocations / 217 bytes per event,
        // including input Event clone and SSE buffer-chain encoding. Leave a
        // small byte allowance for platform-specific capacity, not extra allocs.
        assert!(allocations.count_total <= 3 * n, "{allocations:?}");
        assert!(allocations.bytes_total <= 256 * n, "{allocations:?}");
    }

    #[test]
    fn enabled_modules_keep_borrowed_fused_stream_conversion() {
        for from in PROTOCOLS.into_iter().filter(|p| p.is_enabled()) {
            for to in PROTOCOLS.into_iter().filter(|p| p.is_enabled()) {
                let a = Registry::builtins().adapter(from.name()).unwrap();
                let b = Registry::builtins().adapter(to.name()).unwrap();
                let mut source = a.stream_encoder("test", true, 4096);
                let mut decoder = a.stream_decoder(4096);
                let mut target = b.stream_encoder("test", true, 4096);
                let mut output = Vec::new();
                for d in [
                    Delta::Start {
                        id: "id".into(),
                        model: "test".into(),
                        usage: Usage::default(),
                    },
                    Delta::Text("borrowed 世界".into()),
                    Delta::Finish(StopReason::Stop),
                    Delta::End,
                ] {
                    for event in source.encode(d).unwrap() {
                        decoder
                            .transcode_into(event, target.as_mut(), &mut output)
                            .unwrap();
                    }
                }
                for delta in decoder.finish().unwrap() {
                    output.extend(target.encode(delta).unwrap());
                }
                assert!(!output.is_empty());
                assert!(output.iter().any(|e| {
                    std::str::from_utf8(&e.data)
                        .unwrap_or("")
                        .contains("borrowed 世界")
                }));
                let mut verifier = b.stream_decoder(4096);
                for event in output {
                    verifier.decode(event).unwrap();
                }
                verifier.finish().unwrap();
                assert!(verifier.is_complete());
            }
        }
    }
}
