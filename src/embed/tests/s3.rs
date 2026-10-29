#![cfg(feature = "protocol-openai")]
mod support;
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use restai_embed::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::*;
#[derive(Default)]
struct Objects {
    objects: HashMap<String, (Bytes, String)>,
    parts: HashMap<u32, Bytes>,
    video_key: String,
    mime: String,
    calls: Vec<String>,
    aborts: usize,
}
struct S3 {
    server: Server,
    state: Arc<Mutex<Objects>>,
}
async fn s3(fail_complete: bool, part_gate: Option<Arc<tokio::sync::Semaphore>>) -> S3 {
    let state = Arc::new(Mutex::new(Objects::default()));
    let data = state.clone();
    let server=mock(move|r|{let data=data.clone();let gate=part_gate.clone();async move{
        let method=r.method().to_string();let uri=r.uri().to_string();let path=r.uri().path().to_owned();
        let params:HashMap<_,_>=reqwest::Url::parse(&format!("http://s3{uri}")).unwrap().query_pairs().map(|(k,v)|(k.into_owned(),v.into_owned())).collect();
        data.lock().unwrap().calls.push(format!("{method} {uri}"));
        if params.contains_key("X-Amz-Signature") {
            assert!(!r.headers().contains_key("authorization"));
            assert_eq!(params["X-Amz-Algorithm"],"AWS4-HMAC-SHA256");
            if method=="PUT" {
                assert_eq!(params["X-Amz-SignedHeaders"],"content-length;content-type;host;if-none-match");
                assert_eq!(r.headers()["if-none-match"],"*");
                let mime=r.headers()["content-type"].to_str().unwrap().to_owned();
                let body=r.into_body().collect().await.unwrap().to_bytes();
                let mut data=data.lock().unwrap();
                if data.objects.contains_key(&path){return Response::builder().status(412).body(full("")).unwrap();}
                data.objects.insert(path,(body,mime));
                return Response::new(full(""));
            }
        } else {assert!(r.headers()["authorization"].to_str().unwrap().starts_with("AWS4-HMAC-SHA256 Credential=TESTACCESSKEY/"));assert!(r.headers().contains_key("x-amz-content-sha256"));}
        if method=="GET" {
            let object=data.lock().unwrap().objects.get(&path).cloned();
            return match object {Some((body,mime))=>Response::builder().header("content-type",mime).body(full(body)).unwrap(),None=>Response::builder().status(404).body(full("object not found")).unwrap()};
        }
        if method=="POST" && params.contains_key("uploads"){
            let mut data=data.lock().unwrap();data.video_key=path;data.mime=r.headers()["content-type"].to_str().unwrap().into();drop(data);
            return Response::new(full("<InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><UploadId>job+id/with=encoding</UploadId></InitiateMultipartUploadResult>"));
        }
        assert_eq!(params["uploadId"],"job+id/with=encoding");
        if method=="PUT" {
            let number=params["partNumber"].parse::<u32>().unwrap();
            if let Some(gate)=gate {let _permit=gate.acquire().await.unwrap();}
            let Ok(body)=r.into_body().collect().await else {return Response::builder().status(400).body(full("incomplete cancelled part")).unwrap();};let body=body.to_bytes();data.lock().unwrap().parts.insert(number,body);
            return Response::builder().header("etag",format!("\"part-{number}\"" )).body(full("")).unwrap();
        }
        if method=="DELETE" {data.lock().unwrap().aborts+=1;return Response::builder().status(204).body(full("")).unwrap();}
        assert_eq!(method,"POST");assert_eq!(r.headers()["if-none-match"],"*");
        let body=r.into_body().collect().await.unwrap().to_bytes();let xml=String::from_utf8(body.to_vec()).unwrap();assert!(xml.contains("CompleteMultipartUpload"));
        if fail_complete {return Response::new(full(" \r\n<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InternalError</Code><Message>private S3 details</Message></Error>"));}
        let mut data=data.lock().unwrap();let mut bytes=Vec::new();for n in 1..=data.parts.len()as u32 {assert!(xml.contains(&format!("&quot;part-{n}&quot;")));bytes.extend_from_slice(&data.parts[&n]);}
        let mime=data.mime.clone();data.objects.insert(path,(Bytes::from(bytes),mime));drop(data);
        Response::new(full(" \r\n<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUploadResult><ETag>\"completed\"</ETag></CompleteMultipartUploadResult>"))
    }}).await;
    S3 { server, state }
}
fn route(path: &str, adapter: &str, url: &str, model: &str) -> Route {
    Route {
        path: path.into(),
        client_protocol: adapter.into(),
        upstream_protocol: adapter.into(),
        upstream_url: url.into(),
        upstream_model: Some(model.into()),
        api_key_env: None,
        byok: false,
        stream: None,
        filters: vec![],
        portal_models: false,
    }
}
fn config(s3: &S3, provider: &Server) -> GatewayConfig {
    GatewayConfig {
        max_request_bytes: 4096,
        max_response_bytes: 4096,
        media_storage: Some(Arc::new(storage::S3Config {
            endpoint: s3.server.url.clone(),
            bucket: "private-media".into(),
            access_key_id_secret: "s3_id".into(),
            secret_access_key_secret: "s3_key".into(),
            allow_http: true,
            audio_routes: vec!["/transcribe".into()],
            video_routes: vec!["/videos/{id}/content".into()],
            part_bytes: 5 * 1024 * 1024,
            max_audio_bytes: 8 * 1024 * 1024,
            max_video_bytes: 12 * 1024 * 1024,
            ..Default::default()
        })),
        routes: vec![
            route(
                "/audio/uploads",
                "s3-audio-upload",
                &s3.server.url,
                "media-audio",
            ),
            route(
                "/transcribe",
                "openai-transcriptions",
                &provider.url,
                "fixed-transcription",
            ),
            route(
                "/videos/{id}/content",
                "openai-video-content",
                &format!("{}/videos/{{id}}/content", provider.url),
                "fixed-video",
            ),
        ],
        ..GatewayConfig::default()
    }
}
fn secrets() -> Arc<MapSecrets> {
    Arc::new(MapSecrets(HashMap::from([
        ("s3_id".into(), "TESTACCESSKEY".into()),
        ("s3_key".into(), "synthetic-private-test-key".into()),
        ("gateway".into(), "gateway-test-only".into()),
        ("pepper".into(), "p".repeat(32)),
        ("client1".into(), "a".repeat(64)),
        ("client2".into(), "b".repeat(64)),
    ])))
}
async fn build(c: GatewayConfig) -> EmbeddedGateway {
    EmbeddedGateway::builder(c)
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::HostManaged)
        .secrets(secrets())
        .build()
        .await
        .unwrap()
}
async fn upload(g: &EmbeddedGateway, body: Bytes) -> Value {
    let response=g.handle(request_at("/audio/uploads",json!({"content_type":"audio/wav","content_length":body.len(),"filename":"recording.wav"}))).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let data: Value = serde_json::from_str(&text(response).await).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut request = client.put(data["upload"]["url"].as_str().unwrap());
    for (k, v) in data["upload"]["headers"].as_object().unwrap() {
        request = request.header(k, v.as_str().unwrap());
    }
    assert!(
        request
            .body(body)
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    data
}
#[tokio::test]
async fn audio_upload_goes_directly_to_s3_then_transcription_streams_without_json_size_limit() {
    let audio = Bytes::from(vec![0x5a; 2 * 1024 * 1024]);
    let expected = audio.clone();
    let provider = mock(move |r| {
        let expected = expected.clone();
        async move {
            assert!(!r.headers().contains_key("authorization"));
            assert!(!r.headers().contains_key("x-amz-date"));
            let ct = r.headers()["content-type"].to_str().unwrap().to_owned();
            let body = r.into_body().collect().await.unwrap().to_bytes();
            let boundary = protocol::operations::multipart::boundary(&ct).unwrap();
            let parts = protocol::operations::multipart::parse(&body, boundary).unwrap();
            assert_eq!(
                &body[parts
                    .iter()
                    .find(|p| p.name == "file")
                    .unwrap()
                    .data
                    .clone()],
                expected.as_ref()
            );
            assert_eq!(
                &body[parts
                    .iter()
                    .find(|p| p.name == "model")
                    .unwrap()
                    .data
                    .clone()],
                b"fixed-transcription"
            );
            Response::builder()
                .header("content-type", "application/json")
                .body(json_body(json!({"text":"transcribed"})))
                .unwrap()
        }
    })
    .await;
    let s3 = s3(false, None).await;
    let g = build(config(&s3, &provider)).await;
    let issued = upload(&g, audio).await;
    assert_eq!(s3.state.lock().unwrap().calls.len(), 1);
    assert_eq!(provider.accepted.load(Ordering::SeqCst), 0);
    let response=g.handle(request_at("/transcribe",json!({"model":"not-authorized-alias","file":{"object":issued["object"]},"language":"zh","response_format":"json"}))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("transcribed"));
    assert_eq!(s3.state.lock().unwrap().calls.len(), 2);
    assert_eq!(g.control().status().buffered_body_bytes, 0);
    let response = g
        .handle(request_at(
            "/transcribe",
            json!({"file":{"object":issued["object"]},"url":"http://not-fetchable.invalid"}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(s3.state.lock().unwrap().calls.len(), 2);
}
#[tokio::test]
async fn video_is_bounded_multipart_s3_then_returns_direct_private_download_url() {
    let video = Bytes::from(vec![0x41; 5 * 1024 * 1024 + 123]);
    let expected = video.clone();
    let provider = mock(move |r| {
        let video = video.clone();
        async move {
            assert_eq!(r.uri().path(), "/videos/video_1/content");
            Response::builder()
                .header("content-type", "video/mp4")
                .body(full(video))
                .unwrap()
        }
    })
    .await;
    let s3 = s3(false, None).await;
    let g = build(config(&s3, &provider)).await;
    let response = g
        .handle(
            Request::get("/videos/video_1/content")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let out: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(out["storage"], "s3");
    assert_eq!(out["size"], expected.len() as u64);
    assert!(
        out["uri"]
            .as_str()
            .unwrap()
            .starts_with("s3://private-media/restai/host/video/")
    );
    assert!(!out.to_string().contains("synthetic-private-test-key"));
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(out["download_url"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(response.bytes().await.unwrap(), expected);
    assert_eq!(s3.state.lock().unwrap().parts.len(), 2);
    assert_eq!(s3.state.lock().unwrap().aborts, 0);
    assert_eq!(g.control().status().buffered_body_bytes, 0);
}
#[tokio::test]
async fn completion_http_200_with_embedded_error_is_not_a_success_and_aborts() {
    let provider = mock(|_| async {
        Response::builder()
            .header("content-type", "video/mp4")
            .body(full("video"))
            .unwrap()
    })
    .await;
    let s3 = s3(true, None).await;
    let g = build(config(&s3, &provider)).await;
    let response = g
        .handle(
            Request::get("/videos/video_1/content")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let out = text(response).await;
    assert!(!out.contains("download_url"));
    assert!(!out.contains("private S3 details"));
    until(|| s3.state.lock().unwrap().aborts == 1).await;
    assert!(s3.state.lock().unwrap().objects.is_empty());
    assert_eq!(
        s3.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.starts_with("POST") && !c.contains("uploads="))
            .count(),
        1
    );
}
#[tokio::test]
async fn cancellation_aborts_the_upload_and_releases_budget_and_slots() {
    let provider = mock(|_| async {
        Response::builder()
            .header("content-type", "video/mp4")
            .body(full(Bytes::from(vec![0x51; 5 * 1024 * 1024 + 3])))
            .unwrap()
    })
    .await;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let s3 = s3(false, Some(gate.clone())).await;
    let g = build(config(&s3, &provider)).await;
    let handle = g.clone();
    let task = tokio::spawn(async move {
        handle
            .handle(
                Request::get("/videos/video_1/content")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
    });
    until(|| {
        s3.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c.contains("partNumber=1"))
    })
    .await;
    assert_eq!(g.control().status().buffered_body_bytes, 5 * 1024 * 1024);
    task.abort();
    let _ = task.await;
    until(|| s3.state.lock().unwrap().aborts == 1).await;
    until(|| g.control().status().native_idle()).await;
    gate.add_permits(1);
    assert_eq!(g.control().status().buffered_body_bytes, 0);
    let report = g.control().shutdown(Duration::from_secs(1)).await;
    assert!(report.status.native_idle());
    assert_eq!(
        report.fully_drained,
        !report.status.javascript_cleanup_untracked
    );
}
#[tokio::test]
async fn invalid_reference_rejects_before_any_storage_or_provider_io_and_missing_storage_fails_install()
 {
    let provider = reply_server().await;
    let s3 = s3(false, None).await;
    let g = build(config(&s3, &provider)).await;
    for file in [
        json!({"object":"forged.token"}),
        json!({"s3_uri":"s3://private-media/other-tenant/file"}),
        json!({"url":"http://127.0.0.1:1/private"}),
    ] {
        let response = g
            .handle(request_at("/transcribe", json!({"file":file})))
            .await;
        assert!(response.status().is_client_error());
    }
    assert!(s3.state.lock().unwrap().calls.is_empty());
    assert_eq!(provider.accepted.load(Ordering::SeqCst), 0);
    let mut c = config(&s3, &provider);
    c.media_storage = None;
    assert!(
        EmbeddedGateway::builder(c)
            .registry(plugin::Registry::builtins())
            .auth(AuthPolicy::HostManaged)
            .secrets(secrets())
            .build()
            .await
            .is_err()
    );
}
#[tokio::test]
async fn unauthorized_ticket_endpoint_does_not_poll_request_body_or_s3() {
    let provider = reply_server().await;
    let s3 = s3(false, None).await;
    let g = EmbeddedGateway::builder(config(&s3, &provider))
        .registry(plugin::Registry::builtins())
        .auth(AuthPolicy::ApiKey {
            secret: "gateway".into(),
        })
        .secrets(secrets())
        .build()
        .await
        .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let p = count.clone();
    let body = http_body_util::StreamBody::new(
        async_stream::stream! {p.fetch_add(1,Ordering::SeqCst);yield Ok::<_,Error>(http_body::Frame::data(Bytes::from_static(b"{}")));},
    );
    let response = g
        .handle(
            Request::post("/audio/uploads")
                .header("content-type", "application/json")
                .body(body)
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(s3.state.lock().unwrap().calls.is_empty());
}
#[tokio::test]
async fn store_configuration_rejects_insecure_endpoint_ambiguous_binding_and_low_budget() {
    let provider = reply_server().await;
    let s3 = s3(false, None).await;
    for which in 0..4 {
        let mut c = config(&s3, &provider);
        let s = Arc::make_mut(c.media_storage.as_mut().unwrap());
        match which {
            0 => s.allow_http = false,
            1 => s.audio_routes.push("/transcribe".into()),
            2 => s.endpoint.push_str("/private?token=not-allowed"),
            _ => c.max_buffered_body_bytes = 1024,
        };
        assert!(
            EmbeddedGateway::builder(c)
                .registry(plugin::Registry::builtins())
                .auth(AuthPolicy::HostManaged)
                .secrets(secrets())
                .build()
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn tenant_object_reference_cannot_cross_tenants_and_survives_equivalent_reload() {
    let provider = reply_server().await;
    let s3 = s3(false, None).await;
    let mut c = config(&s3, &provider);
    c.routes.retain(|r| r.path != "/videos/{id}/content");
    Arc::make_mut(c.media_storage.as_mut().unwrap())
        .video_routes
        .clear();
    let routes = vec!["/audio/uploads".into(), "/transcribe".into()];
    let models = vec!["media-audio".into(), "fixed-transcription".into()];
    c.access = Some(Arc::new(access::AccessConfig {
        edge_rate: None,
        edge_buckets: 4096,
        pepper_secret: "pepper".into(),
        tenants: (1..=2)
            .map(|id| access::TenantConfig {
                id,
                account_id: None,
                rate: None,
                max_reading: 4,
                max_inflight: 4,
                tokens_per_minute: None,
            })
            .collect(),
        keys: vec![
            access::KeyConfig {
                id: 7,
                tenant_id: 1,
                secret_ref: "client1".into(),
                rate: None,
                routes: routes.clone(),
                models: models.clone(),
            },
            access::KeyConfig {
                id: 8,
                tenant_id: 2,
                secret_ref: "client2".into(),
                rate: None,
                routes,
                models,
            },
        ],
        token_models: vec![],
        accounting: None,
    }));
    let g = EmbeddedGateway::builder(c.clone())
        .registry(plugin::Registry::builtins())
        .secrets(secrets())
        .build()
        .await
        .unwrap();
    let mut r = request_at(
        "/audio/uploads",
        json!({"content_type":"audio/wav","content_length":4}),
    );
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    let response = g.handle(r).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let issued: Value = serde_json::from_str(&text(response).await).unwrap();
    assert!(issued["uri"].as_str().unwrap().contains("/tenant-1/audio/"));
    g.control().reload(c).await.unwrap();
    let mut r = request_at("/transcribe", json!({"file":{"object":issued["object"]}}));
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 8.{}", "b".repeat(64)).parse().unwrap(),
    );
    assert_eq!(g.handle(r).await.status(), StatusCode::FORBIDDEN);
    assert!(s3.state.lock().unwrap().calls.is_empty());
    assert_eq!(provider.accepted.load(Ordering::SeqCst), 0);
    let mut request = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .put(issued["upload"]["url"].as_str().unwrap());
    for (k, v) in issued["upload"]["headers"].as_object().unwrap() {
        request = request.header(k, v.as_str().unwrap());
    }
    assert!(
        request
            .body("1234")
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    let mut r = request_at("/transcribe", json!({"file":{"object":issued["object"]}}));
    r.headers_mut().insert(
        "authorization",
        format!("Bearer 7.{}", "a".repeat(64)).parse().unwrap(),
    );
    let response = g.handle(r).await;
    assert_eq!(response.status(), StatusCode::OK);
    text(response).await;
    assert_eq!(s3.state.lock().unwrap().calls.len(), 2);
}
#[tokio::test]
async fn oversize_video_does_not_create_an_s3_upload_and_raw_audio_uploads_are_disabled_on_bound_route()
 {
    let provider = mock(|_| async {
        Response::builder()
            .header("content-type", "video/mp4")
            .body(full("long video"))
            .unwrap()
    })
    .await;
    let s3 = s3(false, None).await;
    let mut c = config(&s3, &provider);
    Arc::make_mut(c.media_storage.as_mut().unwrap()).max_video_bytes = 2;
    let g = build(c).await;
    let response = g
        .handle(
            Request::get("/videos/video_1/content")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(s3.state.lock().unwrap().calls.is_empty());
    let count = Arc::new(AtomicUsize::new(0));
    let p = count.clone();
    let body = http_body_util::StreamBody::new(
        async_stream::stream! {p.fetch_add(1,Ordering::SeqCst);yield Ok::<_,Error>(http_body::Frame::data(Bytes::from_static(b"inline audio is forbidden")));},
    );
    let response = g
        .handle(
            Request::post("/transcribe")
                .header("content-type", "multipart/form-data; boundary=x")
                .body(body)
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn chunked_video_without_content_length_still_finishes_as_s3_link() {
    let provider=mock(|_|async{Response::builder().header("content-type","video/webm").body(stream(async_stream::try_stream!{yield http_body::Frame::data(Bytes::from_static(b"first-"));yield http_body::Frame::data(Bytes::from_static(b"second"));})).unwrap()}).await;
    let s3 = s3(false, None).await;
    let g = build(config(&s3, &provider)).await;
    let response = g
        .handle(
            Request::get("/videos/video_1/content")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let out: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(out["size"], 12);
    assert_eq!(out["content_type"], "video/webm");
    let key = reqwest::Url::parse(out["download_url"].as_str().unwrap())
        .unwrap()
        .path()
        .to_owned();
    assert_eq!(
        s3.state.lock().unwrap().objects[&key].0,
        b"first-second"[..]
    );
}
#[tokio::test]
async fn s3_capacity_rejects_second_video_before_fetching_it_and_releases_after_cancel() {
    let count = Arc::new(AtomicUsize::new(0));
    let p = count.clone();
    let provider = mock(move |_| {
        p.fetch_add(1, Ordering::SeqCst);
        async {
            Response::builder()
                .header("content-type", "video/mp4")
                .body(full("video"))
                .unwrap()
        }
    })
    .await;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let s3 = s3(false, Some(gate.clone())).await;
    let mut c = config(&s3, &provider);
    Arc::make_mut(c.media_storage.as_mut().unwrap()).max_inflight = 1;
    let g = build(c).await;
    let gateway = g.clone();
    let task = tokio::spawn(async move {
        gateway
            .handle(
                Request::get("/videos/video_1/content")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
    });
    until(|| {
        s3.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c.contains("partNumber=1"))
    })
    .await;
    let response = g
        .handle(
            Request::get("/videos/video_2/content")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(response);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    task.abort();
    let _ = task.await;
    until(|| s3.state.lock().unwrap().aborts == 1).await;
    gate.add_permits(1);
    until(|| g.control().status().native_idle()).await;
}
#[tokio::test]
async fn signed_upload_cannot_overwrite_and_changed_s3_object_is_not_sent_to_provider() {
    let provider = reply_server().await;
    let s3 = s3(false, None).await;
    let g = build(config(&s3, &provider)).await;
    let issued = upload(&g, Bytes::from_static(b"1234")).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut put = client.put(issued["upload"]["url"].as_str().unwrap());
    for (k, v) in issued["upload"]["headers"].as_object().unwrap() {
        put = put.header(k, v.as_str().unwrap());
    }
    assert_eq!(
        put.body("abcd").send().await.unwrap().status(),
        StatusCode::PRECONDITION_FAILED
    );
    let path = reqwest::Url::parse(issued["upload"]["url"].as_str().unwrap())
        .unwrap()
        .path()
        .to_owned();
    s3.state
        .lock()
        .unwrap()
        .objects
        .insert(path, (Bytes::from_static(b"changed"), "audio/wav".into()));
    let response = g
        .handle(request_at(
            "/transcribe",
            json!({"file":{"object":issued["object"]}}),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(provider.accepted.load(Ordering::SeqCst), 0);
}
