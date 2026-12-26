#![cfg(feature = "protocol-openai")]
mod support;
use bytes::{Buf, Bytes};
use http::{Request, Response, StatusCode};
use http_body::Frame;
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::*;
fn operation(url: &str, source: &str, target: &str) -> GatewayConfig {
    let mut c = config(url);
    c.routes[0].client_protocol = source.into();
    c.routes[0].upstream_protocol = target.into();
    c.routes[0].upstream_model = Some("fixed-model".into());
    c
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .build()
        .await
        .unwrap()
}
async fn bytes(response: Response<GatewayBody>) -> Bytes {
    response.into_body().collect().await.unwrap().to_bytes()
}

#[tokio::test]
async fn image_generation_selects_an_explicit_model_and_preserves_the_default() {
    let server = mock(|r| async {
        let path = r.uri().path().to_owned();
        let input: Value =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        Response::new(json_body(json!({"path": path, "model": input["model"]})))
    })
    .await;
    let c = GatewayConfig::from_toml(&format!(
        r#"
[[routes]]
path = "/v1/images/generations"
client_protocol = "openai-images"
upstream_protocol = "openai-images"
upstream_url = "{root}/legacy"
upstream_model = "legacy-image"

[[routing.deployments]]
id = "legacy"
protocol = "openai-images"
url = "{root}/legacy"
model = "legacy-image"

[[routing.deployments]]
id = "direct"
protocol = "openai-images"
url = "{root}/direct"
model = "direct-flare"

[[routing.models]]
path = "/v1/images/generations"
model = "*"
deployments = ["legacy"]

[[routing.models]]
path = "/v1/images/generations"
model = "flare"
deployments = ["direct"]
"#,
        root = server.url
    ))
    .unwrap();
    let mut unpinned = c.clone();
    unpinned.routing.deployments[1].model = None;
    assert!(
        EmbeddedGateway::builder(unpinned)
            .registry(plugin::Registry::builtins())
            .auth(AuthPolicy::HostManaged)
            .build()
            .await
            .is_err()
    );
    let g = build(c).await;
    for (payload, expected) in [
        (
            json!({"model": "flare", "prompt": "Square"}),
            json!({"path": "/direct", "model": "direct-flare"}),
        ),
        (
            json!({"prompt": "Square"}),
            json!({"path": "/legacy", "model": "legacy-image"}),
        ),
        (
            json!({"model": "previous-alias", "prompt": "Square"}),
            json!({"path": "/legacy", "model": "legacy-image"}),
        ),
    ] {
        let response = g
            .handle(request_at("/v1/images/generations", payload))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes(response).await).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn native_speech_binary_preserves_status_type_and_fixed_model() {
    let server = mock(|r| async {
        assert_eq!(r.method(), "POST");
        let input: Value =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input["model"], "fixed-model");
        assert_eq!(input["stream"], true);
        Response::builder()
            .status(201)
            .header("content-type", "audio/mpeg")
            .body(full(Bytes::from_static(b"\0\xff\x01\x02")))
            .unwrap()
    })
    .await;
    let g = build(operation(&server.url, "openai-speech", "openai-speech")).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"model":"alias","input":"hi","voice":"voice","stream":true}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["content-type"], "audio/mpeg");
    assert_eq!(bytes(response).await, b"\0\xff\x01\x02"[..]);
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn unknown_length_binary_keeps_admission_while_output_is_held_even_after_eof() {
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "video/mp4")
            .body(stream(
                async_stream::try_stream! { yield Frame::data(Bytes::from_static(b"video")); },
            ))
            .unwrap()
    })
    .await;
    let mut c = operation(&server.url, "openai-speech", "openai-speech");
    c.max_inflight = 1;
    let g = build(c).await;
    let mut body = g
        .handle(request_at("/custom", json!({"input":"hi"})))
        .await
        .into_body();
    let mut output = body
        .frame()
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .ok()
        .unwrap();
    assert!(body.frame().await.is_none());
    drop(body);
    assert_eq!(g.control().status().tasks.requests, 1);
    let busy = g.handle(request_at("/custom", json!({"input":"hi"}))).await;
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(busy);
    output.advance(output.remaining());
    drop(output);
    assert_eq!(g.control().status().tasks.requests, 0);
}
#[tokio::test]
async fn multipart_transcription_preserves_file_bytes_and_inserts_fixed_model() {
    let server = mock(|r| async {
        let ct = r.headers()["content-type"].to_str().unwrap().to_owned();
        let boundary = protocol::operations::multipart::boundary(&ct).unwrap();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        let parts = protocol::operations::multipart::parse(&body, boundary).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            &body[parts
                .iter()
                .find(|p| p.name == "file")
                .unwrap()
                .data
                .clone()],
            b"\0\xff\x01"
        );
        assert_eq!(
            &body[parts
                .iter()
                .find(|p| p.name == "model")
                .unwrap()
                .data
                .clone()],
            b"fixed-model"
        );
        Response::new(json_body(json!({"text":"transcribed"})))
    })
    .await;
    let g = build(operation(
        &server.url,
        "openai-transcriptions",
        "openai-transcriptions",
    ))
    .await;
    let r = Request::post("/custom").header("content-type", "multipart/form-data; boundary=test")
        .body(Full::new(Bytes::from_static(b"--test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n\0\xff\x01\r\n--test--\r\n"))).unwrap();
    let out = g.handle(r).await;
    assert_eq!(out.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes(out).await).unwrap()["text"],
        "transcribed"
    );
}
#[tokio::test]
async fn operation_native_sse_keeps_unknown_events_and_does_not_reject_stream_true() {
    const SSE: &[u8] = b"event: image_generation.partial_image\ndata: {\"opaque\":true}\n\n";
    let server = mock(|_| async {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(stream(
                async_stream::try_stream! { yield Frame::data(Bytes::from_static(SSE)); },
            ))
            .unwrap()
    })
    .await;
    let g = build(operation(&server.url, "openai-images", "openai-images")).await;
    let response = g
        .handle(request_at("/custom", json!({"prompt":"hi","stream":true})))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(bytes(response).await, SSE);
}
#[tokio::test]
async fn videos_create_list_get_delete_content_are_explicit_and_never_replayed() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let server = mock(move |r| {
        let seen = seen.clone();
        async move {
            seen.lock()
                .unwrap()
                .push((r.method().to_string(), r.uri().to_string()));
            if r.uri().path().ends_with("/content") {
                Response::builder()
                    .header("content-type", "video/mp4")
                    .body(full("asset"))
                    .unwrap()
            } else {
                Response::new(json_body(json!({"id":"video_1","status":"queued"})))
            }
        }
    })
    .await;
    let mut c = operation(
        &format!("{}/v1/videos", server.url),
        "openai-videos",
        "openai-videos",
    );
    c.routes[0].path = "/v1/videos".into();
    let mut resource = c.routes[0].clone();
    resource.path = "/v1/videos/{id}".into();
    resource.upstream_url = format!("{}/v1/videos/{{id}}", server.url);
    resource.client_protocol = "openai-video-get".into();
    resource.upstream_protocol = "openai-video-get".into();
    c.routes.push(resource.clone());
    resource.path.push_str("/content");
    resource.upstream_url.push_str("/content");
    resource.client_protocol = "openai-video-content".into();
    resource.upstream_protocol = "openai-video-content".into();
    c.routes.push(resource);
    let g = build(c).await;
    let response = g
        .handle(request_at("/v1/videos", json!({"prompt":"draw"})))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    bytes(response).await;
    for (method, path) in [
        ("GET", "/v1/videos?limit=2"),
        ("GET", "/v1/videos/video_1"),
        ("DELETE", "/v1/videos/video_1"),
        ("GET", "/v1/videos/video_1/content?variant=video"),
    ] {
        let r = Request::builder()
            .method(method)
            .uri(path)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = g.handle(r).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        bytes(response).await;
    }
    assert_eq!(calls.lock().unwrap().len(), 5);
    for path in [
        "/v1/videos?api_key=secret",
        "/v1/videos/video_1/content?url=https://evil",
        "/v1/videos/../secrets",
        "/v1/videos/a%2Fb",
    ] {
        let r = Request::get(path).body(Full::new(Bytes::new())).unwrap();
        let response = g.handle(r).await;
        assert!(
            response.status().is_client_error(),
            "{path}: {}",
            response.status()
        );
    }
    assert_eq!(calls.lock().unwrap().len(), 5);
}
#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn imagen_conversion_preserves_accompanying_metadata() {
    let server = mock(|r| async {
        let input:Value=serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input["instances"][0]["prompt"], "draw");
        assert!(input.get("model").is_none());
        Response::builder().header("content-type","application/json").body(json_body(json!({"predictions":[{"mimeType":"image/png","bytesBase64Encoded":"aGVsbG8=","safetyAttributes":{"safe":true}}]}))).unwrap()
    }).await;
    let mut c = operation(&server.url, "openai-images", "imagen-images");
    c.json_offload_threshold_bytes = 1;
    let g = build(c).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"prompt":"draw","response_format":"url","output_format":"webp","quality":"high","style":"natural","user":"private"}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let out: Value = serde_json::from_slice(&bytes(response).await).unwrap();
    assert_eq!(out["data"][0]["b64_json"], "aGVsbG8=");
    assert_eq!(out["output_format"], "png");
    assert!(out["data"][0].get("url").is_none());
    assert_eq!(
        out["restai"]["provider_metadata"]["predictions"][0]["safetyAttributes"]["safe"],
        true
    );
}
#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn gemini_speech_converts_inline_pcm_to_wav() {
    let server = mock(|r| async {
        let input:Value=serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input["generationConfig"]["responseModalities"],json!(["AUDIO"]));
        Response::new(json_body(json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"audio/L16;codec=pcm;rate=24000","data":"AQACAA=="}}]}}]})))
    }).await;
    let g = build(operation(&server.url, "openai-speech", "gemini-speech")).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"input":"speak","voice":"target-voice","response_format":"wav"}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "audio/wav");
    let out = bytes(response).await;
    assert_eq!(&out[..4], b"RIFF");
    assert_eq!(&out[44..], b"\x01\0\x02\0");
    let response = g
        .handle(request_at(
            "/custom",
            json!({
                "input":"speak","voice":"target-voice","sample_rate":48000
            }),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "audio/wav");
    let out = bytes(response).await;
    assert_eq!(&out[24..28], &48000u32.to_le_bytes());
    assert_eq!(out.len(), 44 + 4 * 2);
}
#[tokio::test]
async fn native_responses_preserves_provider_tools_and_original_json_bytes() {
    const OUTPUT:&[u8]=b"{ \"object\":\"response\", \"output\":[{\"type\":\"web_search_call\",\"id\":\"ws_1\"}], \"opaque\":true }";
    let server = mock(|r| async {
        let input: Value =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input["tools"][0]["type"], "web_search");
        Response::new(full(Bytes::from_static(OUTPUT)))
    })
    .await;
    let g = build(operation(
        &server.url,
        "openai-responses",
        "openai-responses",
    ))
    .await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"model":"alias","input":"hi","tools":[{"type":"web_search"}]}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(bytes(response).await, OUTPUT);
}
#[cfg(feature = "protocol-anthropic")]
#[tokio::test]
async fn responses_anthropic_json_and_sse_use_the_same_kernel_contract() {
    let server=mock(|r| async {
        let input:Value=serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(input["max_tokens"],32);
        assert_eq!(input["messages"][0]["content"][0]["text"],"hi");
        if input["stream"] == true {
            let events=[("message_start",json!({"type":"message_start","message":{"id":"msg_1","model":"fixed-model","usage":{"input_tokens":2,"output_tokens":0}}})),
                ("content_block_start",json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
                ("content_block_delta",json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}})),
                ("content_block_stop",json!({"type":"content_block_stop","index":0})),
                ("message_delta",json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}})),
                ("message_stop",json!({"type":"message_stop"}))];
            let mut s=String::new();
            for (kind,v) in events { s.push_str(&format!("event: {kind}\ndata: {v}\n\n")); }
            Response::builder().header("content-type","text/event-stream").body(full(s)).unwrap()
        } else { Response::new(json_body(json!({"id":"msg_1","type":"message","model":"fixed-model","role":"assistant","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}))) }
    }).await;
    let g = build(operation(&server.url, "openai-responses", "anthropic")).await;
    for streaming in [false, true] {
        let response = g
            .handle(request_at(
                "/custom",
                json!({"model":"alias","input":"hi","max_output_tokens":32,"stream":streaming}),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let output = bytes(response).await;
        if streaming {
            let mut parser = sse::Decoder::new(16384);
            let events = parser.push(&output).unwrap();
            let mut decoder = protocol::builtin_adapter("openai-responses")
                .unwrap()
                .stream_decoder(16384);
            let mut text = String::new();
            for event in events {
                for delta in decoder.decode(event).unwrap() {
                    if let protocol::Delta::Text(t) = delta {
                        text.push_str(&t);
                    }
                }
            }
            decoder.finish().unwrap();
            assert_eq!(text, "hello");
        } else {
            let out: Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(out["output"][0]["content"][0]["text"], "hello");
            assert_eq!(out["usage"]["total_tokens"], 5);
        }
    }
}
#[tokio::test]
async fn upstream_error_is_sanitized_and_preserves_retry_after() {
    let server = mock(|_| async {
        Response::builder()
            .status(429)
            .header("retry-after", "3")
            .body(full("secret provider key and private details"))
            .unwrap()
    })
    .await;
    let g = build(operation(&server.url, "openai-speech", "openai-speech")).await;
    let response = g.handle(request_at("/custom", json!({"input":"hi"}))).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "3");
    assert!(
        !String::from_utf8(bytes(response).await.to_vec())
            .unwrap()
            .contains("secret provider")
    );
}
#[tokio::test]
async fn unauthorized_upload_is_not_read_or_dispatched() {
    let server = reply_server().await;
    let c = operation(
        &server.url,
        "openai-transcriptions",
        "openai-transcriptions",
    );
    let g = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::ApiKey {
            secret: "private".into(),
        })
        .secrets(Arc::new(MapSecrets(HashMap::from([(
            "private".into(),
            "gateway-secret".into(),
        )]))))
        .build()
        .await
        .unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let p = polls.clone();
    let body = http_body_util::StreamBody::new(async_stream::stream! {
        p.fetch_add(1,Ordering::SeqCst);
        yield Ok::<_,Error>(Frame::data(Bytes::from_static(b"private audio")));
    });
    let response = g
        .handle(
            Request::post("/custom")
                .header("content-type", "multipart/form-data; boundary=x")
                .body(body)
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}
fn tenant_config(path: &str) -> access::AccessConfig {
    access::AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: vec![access::TenantConfig {
            id: 1,
            account_id: None,
            rate: None,
            max_reading: 8,
            max_inflight: 1,
            tokens_per_minute: None,
        }],
        keys: vec![access::KeyConfig {
            id: 7,
            tenant_id: 1,
            secret_ref: "key".into(),
            rate: None,
            routes: vec![path.into()],
            models: vec!["fixed-model".into()],
        }],
        token_models: vec![],
        accounting: None,
    }
}
fn secrets() -> Arc<MapSecrets> {
    Arc::new(MapSecrets(HashMap::from([
        ("pepper".into(), "p".repeat(32)),
        ("key".into(), "a".repeat(64)),
    ])))
}
#[tokio::test]
async fn resource_and_strict_token_accounting_configs_fail_closed() {
    let mut resource = operation(
        "http://127.0.0.1:1/videos/{id}",
        "openai-video-get",
        "openai-video-get",
    );
    resource.routes[0].path = "/videos/{id}".into();
    resource.access = Some(Arc::new(tenant_config("/videos/{id}")));
    assert!(
        EmbeddedGateway::builder(resource)
            .registry(plugin::Registry::builtins())
            .secrets(secrets())
            .build()
            .await
            .is_err()
    );
    let mut c = operation("http://127.0.0.1:1", "openai-speech", "openai-speech");
    let mut p = tenant_config("/custom");
    p.tenants[0].tokens_per_minute = Some(100);
    c.access = Some(Arc::new(p));
    assert!(
        EmbeddedGateway::builder(c)
            .registry(plugin::Registry::builtins())
            .secrets(secrets())
            .build()
            .await
            .is_err()
    );
}
#[tokio::test]
async fn tenant_video_listing_and_response_state_references_are_not_shared() {
    let server = reply_server().await;
    for adapter in ["openai-videos", "openai-responses"] {
        let mut c = operation(&server.url, adapter, adapter);
        c.access = Some(Arc::new(tenant_config("/custom")));
        let g = EmbeddedGateway::builder(c)
            .registry(plugin::Registry::builtins())
            .secrets(secrets())
            .build()
            .await
            .unwrap();
        let mut r = if adapter == "openai-videos" {
            Request::get("/custom")
                .body(Full::new(Bytes::new()))
                .unwrap()
        } else {
            request_at(
                "/custom",
                json!({"model":"fixed-model","input":"hi","previous_response_id":"resp_other_tenant"}),
            )
        };
        r.headers_mut().insert(
            "authorization",
            format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
        );
        assert!(g.handle(r).await.status().is_client_error());
    }
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn response_cancel_and_video_remix_do_not_inject_model_into_resource_action() {
    for adapter in ["openai-response-cancel", "openai-video-remix"] {
        let server = mock(|r| async {
            assert_eq!(r.method(), "POST");
            assert_eq!(r.uri().path(), "/resources/resource_1/action");
            let input: Value =
                serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
            assert!(input.get("model").is_none());
            Response::new(json_body(json!({"status":"ok"})))
        })
        .await;
        let mut c = operation(
            &format!("{}/resources/{{id}}/action", server.url),
            adapter,
            adapter,
        );
        c.routes[0].path = "/resources/{id}/action".into();
        let g = build(c).await;
        let response = g
            .handle(request_at(
                "/resources/resource_1/action",
                json!({"prompt":"new scene"}),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        bytes(response).await;
    }
}
#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn native_veo_create_and_poll_never_fetches_asset_url_or_retries_job() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server=mock(move|r|{let count=count.clone();async move{
        count.fetch_add(1,Ordering::SeqCst);
        if r.method()=="POST" {
            let input:Value=serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
            assert_eq!(input["instances"][0]["prompt"],"movie");
            assert!(input.get("model").is_none());
            Response::new(json_body(json!({"name":"models/mock/operations/job_1","done":false})))
        } else {
            assert_eq!(r.uri().path(),"/v1beta/models/mock/operations/job_1");
            Response::new(json_body(json!({"done":true,"response":{"generatedVideos":[{"video":{"uri":"https://not-fetched.invalid/video.mp4"}}]}})))
        }
    }}).await;
    let mut c = operation(
        &format!("{}/v1beta/models/mock:predictLongRunning", server.url),
        "veo-videos",
        "veo-videos",
    );
    let mut get = c.routes[0].clone();
    get.path = "/jobs/{id}".into();
    get.upstream_url = format!("{}/v1beta/models/mock/operations/{{id}}", server.url);
    get.client_protocol = "veo-video-get".into();
    get.upstream_protocol = "veo-video-get".into();
    c.routes.push(get);
    let g = build(c).await;
    let response = g
        .handle(request_at(
            "/custom",
            json!({"instances":[{"prompt":"movie"}]}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    bytes(response).await;
    let response = g
        .handle(
            Request::get("/jobs/job_1")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    bytes(response).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn tenant_image_edit_references_are_rejected_before_any_dispatch() {
    let server = mock(|_| async { Response::new(json_body(json!({"data":[]}))) }).await;
    let mut c = operation(&server.url, "openai-image-edits", "openai-image-edits");
    c.access = Some(Arc::new(tenant_config("/custom")));
    let g = EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .secrets(secrets())
        .build()
        .await
        .unwrap();
    for input in [
        json!({"prompt":"edit","images":[{"file_id":"file_other_tenant"}]}),
        json!({"prompt":"edit","image":{"file_id":"file_other_tenant"}}),
        json!({"prompt":"edit","mask":{"file_id":"file_other_tenant"}}),
    ] {
        let mut r = request_at("/custom", input);
        r.headers_mut().insert(
            "authorization",
            format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
        );
        assert_eq!(g.handle(r).await.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    let mut r = request_at(
        "/custom",
        json!({"prompt":"edit",
        "images":[{"image_url":"https://example.com/image.png"}],
        "metadata":{"file_id":"business-id"}}),
    );
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    let response = g.handle(r).await;
    assert_eq!(response.status(), StatusCode::OK);
    bytes(response).await;
    assert_eq!(server.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn operation_error_keeps_provider_message_and_status() {
    let server = mock(|_| async {
        Response::builder()
            .status(422)
            .body(json_body(
                json!({"error":{"message":"The selected voice is unavailable"}}),
            ))
            .unwrap()
    })
    .await;
    let g = build(operation(&server.url, "openai-speech", "openai-speech")).await;
    let response = g.handle(request_at("/custom", json!({"input":"hi"}))).await;
    assert_eq!(response.status(), 422);
    let body: Value = serde_json::from_slice(&bytes(response).await).unwrap();
    assert_eq!(
        body["error"]["message"],
        "The selected voice is unavailable"
    );
    assert_eq!(g.control().status().buffered_body_bytes, 0);
}

#[tokio::test]
async fn realtime_calls_preserve_sdp_and_only_expose_the_call_path() {
    let server = mock(|r| async move {
        let body = r.into_body().collect().await.unwrap().to_bytes();
        let parts = protocol::operations::multipart::parse(&body, "test").unwrap();
        assert_eq!(&body[parts[0].data.clone()], b"v=0\r\n");
        let session: Value = serde_json::from_slice(&body[parts[1].data.clone()]).unwrap();
        assert_eq!(session, json!({"type":"realtime","model":"fixed-model"}));
        Response::builder()
            .status(201)
            .header(
                "location",
                "https://provider.example/v1/realtime/calls/rtc_1",
            )
            .header("content-type", "application/sdp")
            .body(full("v=0\r\na=answer\r\n"))
            .unwrap()
    })
    .await;
    let g = build(operation(
        &server.url,
        "openai-realtime-calls",
        "openai-realtime-calls",
    ))
    .await;
    let r=Request::post("/custom").header("content-type","multipart/form-data; boundary=test")
        .body(Full::new(Bytes::from_static(b"--test\r\nContent-Disposition: form-data; name=\"sdp\"\r\nContent-Type: application/sdp\r\n\r\nv=0\r\n\r\n--test--\r\n"))).unwrap();
    let out = g.handle(r).await;
    assert_eq!(out.status(), 201);
    assert_eq!(out.headers()["location"], "/v1/realtime/calls/rtc_1");
    assert_eq!(out.headers()["content-type"], "application/sdp");
    assert_eq!(bytes(out).await, "v=0\r\na=answer\r\n");
}

#[cfg(feature = "protocol-gemini")]
#[tokio::test]
async fn multipart_image_edit_uses_inline_data_without_forwarding_filenames() {
    let server = mock(|r| async move {
        assert_eq!(r.headers()["content-type"], "application/json");
        let body = r.into_body().collect().await.unwrap().to_bytes();
        let wire: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            wire["contents"][0]["parts"],
            json!([{"inlineData":{"mimeType":"image/png","data":"iVBORw0KGgo="}},{"text":"blue"}])
        );
        Response::new(json_body(
            json!({"candidates":[{"content":{"parts":[wire["contents"][0]["parts"][0]]}}]}),
        ))
    })
    .await;
    for threshold in [1, 65536] {
        let mut config = operation(&server.url, "openai-image-edits", "gemini-images");
        config.json_offload_threshold_bytes = threshold;
        let g = build(config).await;
        let r=Request::post("/custom").header("content-type","multipart/form-data; boundary=test")
            .body(Full::new(Bytes::from_static(b"--test\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"private.png\"\r\nContent-Type: image/png\r\n\r\n\x89PNG\r\n\x1a\n\r\n--test\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nblue\r\n--test\r\nContent-Disposition: form-data; name=\"input_fidelity\"\r\n\r\nhigh\r\n--test--\r\n"))).unwrap();
        let out = g.handle(r).await;
        assert_eq!(out.status(), 200);
        let v: Value = serde_json::from_slice(&bytes(out).await).unwrap();
        assert_eq!(v["data"][0]["b64_json"], "iVBORw0KGgo=");
    }
}
