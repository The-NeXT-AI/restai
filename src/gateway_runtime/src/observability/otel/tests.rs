//! Real localhost HTTP and official OTLP protobuf decoding, not POST-count tests.
use super::*;
use opentelemetry_proto::tonic::{
    collector::{
        metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse},
        trace::v1::{
            ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
        },
    },
    metrics::v1::{Metric, metric::Data},
    trace::v1::Span,
};
use prost::Message;
use std::{
    net::TcpListener,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

#[derive(Clone, Debug)]
struct Received {
    path: String,
    headers: String,
    body: Vec<u8>,
}
const FIXED_SSE: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":100,\"completion_tokens_details\":{\"reasoning_tokens\":0}}}\n\ndata: [DONE]\n\n";
struct Mock {
    url: String,
    received: Arc<Mutex<Vec<Received>>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}
impl Mock {
    fn new(mode: &'static str) -> Self {
        use http_body_util::BodyExt;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let records = received.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let join = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener=tokio::net::TcpListener::from_std(listener).unwrap();
                let mut tasks=tokio::task::JoinSet::new();
                while !stopped.load(Ordering::SeqCst){
                    tokio::select! {
                        _=tokio::time::sleep(Duration::from_millis(2))=>{},
                        Some(_)=tasks.join_next(),if !tasks.is_empty()=>{},
                        accepted=listener.accept()=>{
                            let (socket,_)=accepted.unwrap();let records=records.clone();
                            tasks.spawn(async move {
                                let service=hyper::service::service_fn(move|request: http::Request<hyper::body::Incoming>|{
                                    let records=records.clone();async move {
                                        let path=request.uri().path().to_string();
                                        let mut headers=format!("{} {} HTTP/1.1\r\n",request.method(),request.uri());
                                        for (name,value) in request.headers(){headers.push_str(&format!("{}: {}\r\n",name,value.to_str().unwrap_or("")));}
                                        let body=request.into_body().collect().await.unwrap().to_bytes();
                                        records.lock().unwrap().push(Received{path:path.clone(),headers,body:body.to_vec()});
                                        type Body=http_body_util::combinators::UnsyncBoxBody<bytes::Bytes,std::convert::Infallible>;
                                        let response: http::Response<Body> = if path=="/infer" && mode=="sse" {
                                            let frames=[": ping\n\n", "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n", "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n", "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"},\"finish_reason\":null}]}\n\n", "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":100,\"total_tokens\":110,\"completion_tokens_details\":{\"reasoning_tokens\":0}}}\n\ndata: [DONE]\n\n"];
                                            let stream=async_stream::stream!{for frame in frames {tokio::time::sleep(Duration::from_millis(25)).await;yield Ok::<_,std::convert::Infallible>(http_body::Frame::data(bytes::Bytes::from_static(frame.as_bytes())));}};
                                            http::Response::builder().header("content-type","text/event-stream").body(http_body_util::StreamBody::new(stream).boxed_unsync()).unwrap()
                                        }else if path=="/infer" && matches!(mode,"sse_fixed"|"sse_fixed_split"|"sse_fixed_malformed"|"sse_fixed_stalled") {
                                            let mut builder=http::Response::builder().header("content-type","text/event-stream");
                                            let data=bytes::Bytes::from_static(FIXED_SSE);
                                            let body=if matches!(mode,"sse_fixed_split"|"sse_fixed_stalled") {
                                                builder=builder.header("content-length",data.len());
                                                let stream=async_stream::stream! {
                                                    yield Ok::<_,std::convert::Infallible>(http_body::Frame::data(data.slice(..20)));
                                                    if mode=="sse_fixed_stalled" {
                                                        std::future::pending::<()>().await;
                                                    }
                                                    tokio::time::sleep(Duration::from_millis(30)).await;
                                                    yield Ok(http_body::Frame::data(data.slice(20..)));
                                                };
                                                http_body_util::StreamBody::new(stream).boxed_unsync()
                                            } else {
                                                let data=if mode=="sse_fixed_malformed" { data.slice(..data.len()-2) } else { data };
                                                http_body_util::Full::new(data).boxed_unsync()
                                            };
                                            builder.body(body).unwrap()
                                        }else if path=="/infer" && mode=="json_chunked" {
                                            let payload=bytes::Bytes::from_static(br#"{"choices":[{"message":{"content":"hello"}}],"usage":{"prompt_tokens":10,"completion_tokens":100,"total_tokens":110}}"#);
                                            let stream=async_stream::stream! {
                                                for chunk in [payload.slice(..12), payload.slice(12..)] {
                                                    tokio::time::sleep(Duration::from_millis(1)).await;
                                                    yield Ok::<_,std::convert::Infallible>(http_body::Frame::data(chunk));
                                                }
                                            };
                                            http::Response::builder().header("content-type","application/json").body(http_body_util::StreamBody::new(stream).boxed_unsync()).unwrap()
                                        }else{
                                            let (status,content_type,body)=if path=="/infer" && mode=="json_error" {
                                                (503,"application/json",br#"{"error":{"message":"temporary upstream failure"}}"#.to_vec())
                                            }else if path=="/infer"{
                                                (200,"application/json",br#"{"id":"r","object":"chat.completion","model":"test","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":100,"total_tokens":110}}"#.to_vec())
                                            }else{
                                                if mode=="slow"{tokio::time::sleep(Duration::from_millis(100)).await;}
                                                let (status,body)=match mode{
                                                    "permanent"=>(400,vec![]),"retry"=>(503,vec![]),"oversize"=>(200,vec![b'X';65537]),
                                                    _ if path.ends_with("traces")=>(200,ExportTraceServiceResponse{partial_success:if mode=="partial"{Some(ExportTracePartialSuccess{rejected_spans:1,error_message:"rejected".into()})}else{None}}.encode_to_vec()),
                                                    _=>(200,ExportMetricsServiceResponse::default().encode_to_vec()),
                                                };(status,"application/x-protobuf",body)
                                            };
                                            http::Response::builder().status(status).header("content-type",content_type).body(http_body_util::Full::new(bytes::Bytes::from(body)).boxed_unsync()).unwrap()
                                        };
                                        Ok::<_,std::convert::Infallible>(response)
                                    }
                                });
                                let _=hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(socket),service).await;
                            });
                        }
                    }
                }
                tasks.abort_all();while tasks.join_next().await.is_some(){}
            });
        });
        Self {
            url,
            received,
            stop,
            join: Some(join),
        }
    }
    fn records(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
    fn spans(&self) -> Vec<Span> {
        self.records()
            .into_iter()
            .filter(|r| r.path.ends_with("traces"))
            .flat_map(|r| {
                ExportTraceServiceRequest::decode(r.body.as_slice())
                    .unwrap()
                    .resource_spans
            })
            .flat_map(|r| r.scope_spans)
            .flat_map(|s| s.spans)
            .collect()
    }
    fn metrics(&self) -> Vec<Metric> {
        self.records()
            .into_iter()
            .filter(|r| r.path.ends_with("metrics"))
            .flat_map(|r| {
                ExportMetricsServiceRequest::decode(r.body.as_slice())
                    .unwrap()
                    .resource_metrics
            })
            .flat_map(|r| r.scope_metrics)
            .flat_map(|s| s.metrics)
            .collect()
    }
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            j.join().unwrap();
        }
    }
}
fn config(mock: &Mock) -> crate::config::Config {
    let mut c: crate::config::Config = toml::from_str(&format!(
        r#"
[[routes]]
path = "/chat"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "{}/infer"
[observability]
enabled = true
trace_context = true
usage = true
[observability.otel]
enabled = true
endpoint = "{}"
export_timeout_ms = 400
shutdown_timeout_ms = 2000
[observability.otel.traces]
sample_ratio = 1.0
scheduled_delay_ms = 60000
[observability.otel.metrics]
export_interval_ms = 60000
[observability.otel.performance]
ttft_mode = "observe_stream"
generation_rates = true
"#,
        mock.url, mock.url
    ))
    .unwrap();
    c.observability.otel.traces.incoming_context = super::super::IncomingContext::Trusted;
    c
}
#[cfg(feature = "protocol-openai")]
async fn execute(c: crate::config::Config, stream: bool) -> Arc<crate::native::PreparedGateway> {
    use http_body_util::BodyExt;
    let resources = crate::native::resources(&c);
    let g =
        crate::native::prepare(c, crate::plugin::Registry::builtins(), resources, None).unwrap();
    let body=serde_json::to_vec(&serde_json::json!({"model":"test","messages":[{"role":"user","content":"NEVER_EXPORT_THIS_PROMPT"}],"stream":stream})).unwrap();
    let request = http::Request::post("/chat")
        .header("content-type", "application/json")
        .header(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .body(http_body_util::Full::new(bytes::Bytes::from(body)))
        .unwrap();
    let response = g.clone().handle(request, None).await.unwrap();
    let status = response.status();
    let data = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "response: {}", String::from_utf8_lossy(&data));
    assert!(!data.is_empty());
    drop(data);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    g
}
fn histogram(metrics: &[Metric], name: &str) -> (u64, f64) {
    let m = metrics
        .iter()
        .find(|m| m.name == format!("restai.gateway.{name}"))
        .unwrap_or_else(|| {
            panic!(
                "missing {name}: {:?}",
                metrics.iter().map(|m| &m.name).collect::<Vec<_>>()
            )
        });
    let Some(Data::Histogram(h)) = &m.data else {
        panic!("not a histogram: {name}")
    };
    (
        h.data_points.iter().map(|p| p.count).sum(),
        h.data_points.iter().filter_map(|p| p.sum).sum(),
    )
}
#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn sse_exports_real_traces_ttft_tps_and_histograms() {
    let mock = Mock::new("sse");
    let g = execute(config(&mock), true).await;
    let metrics = mock.metrics();
    let spans = mock.spans();
    assert_eq!(spans.len(), 2);
    let server = spans.iter().find(|s| s.kind == 2).unwrap();
    let client = spans.iter().find(|s| s.kind == 3).unwrap();
    assert_eq!(client.parent_span_id, server.span_id);
    assert_eq!(client.trace_id, server.trace_id);
    assert_eq!(
        server.trace_id,
        vec![
            0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e,
            0x47, 0x36
        ]
    );
    assert_ne!(client.span_id, server.span_id);
    let sent = mock
        .records()
        .into_iter()
        .find(|r| r.path == "/infer")
        .unwrap();
    let client_id = client
        .span_id
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    assert!(sent.headers.contains(&client_id));
    let (n, duration) = histogram(&metrics, "request.duration");
    assert_eq!(n, 1);
    let (_, ttft) = histogram(&metrics, "ttft");
    let (_, upstream_ttft) = histogram(&metrics, "upstream.ttft");
    let (_, ttfb) = histogram(&metrics, "upstream.ttfb");
    assert!(ttft > 0.05 && ttft < duration);
    assert!(upstream_ttft > ttfb);
    let (_, tps) = histogram(&metrics, "request.output.tps");
    assert!((tps * duration - 100.).abs() < 0.01);
    assert_eq!(histogram(&metrics, "upstream.output.tps").0, 1);
    assert_eq!(histogram(&metrics, "upstream.generation.tps_estimate").0, 1);
    for r in mock.records().iter().filter(|r| r.path.starts_with("/v1/")) {
        assert!(
            !r.body
                .windows(24)
                .any(|w| w == b"NEVER_EXPORT_THIS_PROMPT!")
        );
        assert!(!String::from_utf8_lossy(&r.body).contains("NEVER_EXPORT_THIS_PROMPT"));
    }
    assert_eq!(g.resources.otel.status().unwrap().pending_spans, 0);
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn unsampled_json_still_exports_metrics_without_fake_ttft() {
    let mock = Mock::new("json");
    let mut c = config(&mock);
    c.observability.otel.traces.sample_ratio = Some(0.);
    c.observability.otel.traces.incoming_context = super::super::IncomingContext::Ignore;
    let _g = execute(c, false).await;
    assert!(mock.spans().is_empty());
    let metrics = mock.metrics();
    assert_eq!(histogram(&metrics, "request.output.tps").0, 1);
    assert!(!metrics.iter().any(|m| m.name == "restai.gateway.ttft"));
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn partial_success_is_counted_and_not_retried() {
    let mock = Mock::new("partial");
    let mut c = config(&mock);
    c.observability.otel.metrics.enabled = false;
    let _g = execute(c, false).await;
    assert_eq!(
        mock.records()
            .iter()
            .filter(|r| r.path.ends_with("traces"))
            .count(),
        1
    );
    assert_eq!(_g.resources.otel.status().unwrap().traces.rejected_items, 1);
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn rejects_otel_reload_and_keeps_runtime_shared() {
    let mock = Mock::new("json");
    let c = config(&mock);
    let resources = crate::native::resources(&c);
    let registry = crate::plugin::Registry::builtins();
    let first =
        crate::native::prepare(c.clone(), registry.clone(), resources.clone(), None).unwrap();
    let next = crate::native::prepare(c.clone(), registry.clone(), resources.clone(), Some(&first))
        .unwrap();
    let mut changed = c;
    changed.observability.otel.traces.sample_ratio = Some(0.5);
    assert!(
        crate::native::prepare_candidate(changed, registry, resources.clone(), Some(&next))
            .is_err()
    );
    assert!(first.flush_telemetry(Duration::from_secs(3)).await);
    assert!(resources.otel.status().unwrap().shutdown_complete);
}
#[test]
fn explicit_configuration_validates_limits_and_tls() {
    let mock = Mock::new("json");
    let mut c = config(&mock);
    assert!(c.observability.validate(&c).is_ok());
    c.observability.otel.endpoint = Some("http://example.com".into());
    assert!(c.observability.validate(&c).is_err());
    c.observability.otel.allow_insecure = true;
    assert!(c.observability.validate(&c).is_ok());
    c.observability.otel.traces.sample_ratio = Some(f64::NAN);
    assert!(c.observability.validate(&c).is_err());
}

#[cfg(feature = "protocol-openai")]
async fn ready_gateway(c: crate::config::Config) -> Arc<crate::native::PreparedGateway> {
    let resources = crate::native::resources(&c);
    crate::native::prepare(c, crate::plugin::Registry::builtins(), resources, None).unwrap()
}
#[cfg(feature = "protocol-openai")]
async fn invoke(g: &Arc<crate::native::PreparedGateway>, stream: bool) {
    use http_body_util::BodyExt;
    let request=http::Request::post("/chat").header("content-type","application/json")
        .body(http_body_util::Full::new(bytes::Bytes::from(serde_json::to_vec(&serde_json::json!({"model":"test","messages":[{"role":"user","content":"hello"}],"stream":stream})).unwrap()))).unwrap();
    let response = g.clone().handle(request, None).await.unwrap();
    assert_eq!(response.status(), 200);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(!bytes.is_empty());
    drop(bytes);
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn collector_failures_do_not_fail_business_and_retries_are_bounded() {
    for (mode, expected_attempts) in [("permanent", 1), ("retry", 3), ("oversize", 1)] {
        let mock = Mock::new(mode);
        let mut c = config(&mock);
        c.observability.otel.metrics.enabled = false;
        c.observability.otel.export_timeout_ms = Some(1000);
        let g = ready_gateway(c).await;
        invoke(&g, false).await;
        assert!(!g.flush_telemetry(Duration::from_secs(2)).await);
        let status = g.resources.otel.status().unwrap();
        assert_eq!(status.traces.export_attempts, expected_attempts, "{mode}");
        assert_eq!(status.traces.failed_batches, 1);
        assert_eq!(status.pending_spans, 0);
        assert!(g.ready());
        assert!(g.metrics().contains("restai_otel_export_failed_total"));
    }
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn metrics_only_exports_tps_and_no_trace_batches() {
    let mock = Mock::new("json");
    let mut c = config(&mock);
    c.observability.otel.traces.enabled = false;
    let _g = execute(c, false).await;
    assert!(mock.spans().is_empty());
    assert_eq!(histogram(&mock.metrics(), "request.output.tps").0, 1);
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn early_rejection_has_one_server_span_and_no_upstream() {
    use http_body_util::BodyExt;
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let response = g
        .clone()
        .handle(
            http::Request::get("/unknown/user-id")
                .body(http_body_util::Empty::<bytes::Bytes>::new())
                .unwrap(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    drop(response.into_body().collect().await.unwrap());
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let spans = mock.spans();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, 2);
    assert!(!spans[0].name.contains("user-id"));
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn abandoned_candidate_is_not_pinned_in_resources() {
    let mock = Mock::new("json");
    let c = config(&mock);
    let resources = crate::native::resources(&c);
    let candidate = crate::native::prepare_candidate(
        c,
        crate::plugin::Registry::builtins(),
        resources.clone(),
        None,
    )
    .unwrap();
    assert!(resources.otel.status().is_some());
    drop(candidate);
    assert!(resources.otel.status().is_none());
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn embed_instances_do_not_share_provider_or_shutdown() {
    use http_body_util::BodyExt;
    let mock = Mock::new("json");
    let c = crate::GatewayConfig::from(config(&mock));
    let a = crate::EmbeddedGateway::builder(c.clone())
        .auth(crate::AuthPolicy::HostManaged)
        .registry(crate::plugin::Registry::builtins())
        .build()
        .await
        .unwrap();
    let b = crate::EmbeddedGateway::builder(c)
        .auth(crate::AuthPolicy::HostManaged)
        .registry(crate::plugin::Registry::builtins())
        .build()
        .await
        .unwrap();
    let done = a.control().shutdown(Duration::from_secs(2)).await;
    assert_eq!(done.fully_drained, !cfg!(feature = "javascript"));
    assert!(done.status.otel.as_ref().unwrap().shutdown_complete);
    let r = http::Request::post("/chat")
        .header("content-type", "application/json")
        .body(http_body_util::Full::new(bytes::Bytes::from_static(
            br#"{"model":"test","messages":[{"role":"user","content":"hello"}]}"#,
        )))
        .unwrap();
    let response = b.handle(r).await;
    assert_eq!(response.status(), 200);
    drop(response.into_body().collect().await.unwrap());
    let done = b.control().shutdown(Duration::from_secs(2)).await;
    assert_eq!(done.fully_drained, !cfg!(feature = "javascript"));
    assert!(done.status.otel.as_ref().unwrap().shutdown_complete);
    let service_ids = mock
        .records()
        .iter()
        .filter(|r| r.path.ends_with("metrics"))
        .flat_map(|r| {
            ExportMetricsServiceRequest::decode(r.body.as_slice())
                .unwrap()
                .resource_metrics
        })
        .filter_map(|r| r.resource)
        .flat_map(|r| r.attributes)
        .filter(|a| a.key == "service.instance.id")
        .filter_map(|a| a.value)
        .map(|a| format!("{:?}", a.value))
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(service_ids.len(), 2);
}
#[cfg(feature = "protocol-openai")]
#[test]
fn sdk_environment_is_ignored_in_isolated_child() {
    if std::env::var_os("RESTAI_OTEL_TEST_CHILD").is_some() {
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "observability::otel::tests::environment_child",
            "--nocapture",
        ])
        .env("RESTAI_OTEL_TEST_CHILD", "1")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://invalid.invalid:1")
        .env("OTEL_EXPORTER_OTLP_HEADERS", "x-injected=DO_NOT_FORWARD")
        .env("OTEL_RESOURCE_ATTRIBUTES", "private.data=DO_NOT_FORWARD")
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
        .env("OTEL_TRACES_SAMPLER", "always_off")
        .env("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT", "0")
        .env("OTEL_SPAN_EVENT_COUNT_LIMIT", "0")
        .env("OTEL_BSP_MAX_QUEUE_SIZE", "1")
        .env("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", "1")
        .env("OTEL_BSP_SCHEDULE_DELAY", "999999999")
        .env("OTEL_METRIC_EXPORT_INTERVAL", "999999999")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn environment_child() {
    if std::env::var_os("RESTAI_OTEL_TEST_CHILD").is_none() {
        return;
    }
    let mock = Mock::new("json");
    let _g = execute(config(&mock), false).await;
    assert_eq!(mock.spans().len(), 2);
    assert!(mock.spans().iter().all(|s| !s.attributes.is_empty()));
    assert!(!mock.metrics().is_empty());
    for request in mock.records().iter().filter(|r| r.path.starts_with("/v1/")) {
        assert!(!request.headers.to_ascii_lowercase().contains("x-injected"));
        assert!(!String::from_utf8_lossy(&request.body).contains("DO_NOT_FORWARD"));
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn span_budget_overflow_drops_without_growing_queue() {
    let mock = Mock::new("slow");
    let mut c = config(&mock);
    c.observability.otel.metrics.enabled = false;
    c.observability.otel.traces.max_pending_spans = 4;
    c.observability.otel.traces.max_export_batch_size = 2;
    let g = ready_gateway(c).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    for i in 0..200 {
        let mut o =
            crate::telemetry::Observation::new(i, "/chat".into(), None, None, 0, None, false);
        o.otel = Some(RequestObservation::new(
            runtime.clone(),
            "/chat".into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            i,
            "openai",
        ));
        o.finish(crate::state::Phase::Completed);
        drop(o);
        assert!(runtime.status().pending_spans <= 4);
    }
    // Terminals are asynchronous: wait for the consumer before asserting the
    // span budget result, rather than racing the worker's first scheduling.
    tokio::time::timeout(Duration::from_secs(2), async {
        while runtime.status().observation.pending_requests != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(runtime.status().dropped_spans > 0);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    assert_eq!(runtime.status().pending_spans, 0);
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn downstream_cancel_before_content_does_not_fabricate_ttft_or_tps() {
    use http_body_util::BodyExt;
    let mock = Mock::new("sse");
    let g = ready_gateway(config(&mock)).await;
    let request = http::Request::post("/chat")
        .header("content-type", "application/json")
        .body(http_body_util::Full::new(bytes::Bytes::from_static(
            br#"{"model":"test","messages":[{"role":"user","content":"hello"}],"stream":true}"#,
        )))
        .unwrap();
    let response = g.clone().handle(request, None).await.unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let first = body.frame().await.unwrap().unwrap();
    drop(first);
    drop(body);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    let metrics = mock.metrics();
    assert_eq!(histogram(&metrics, "request.duration").0, 1);
    assert!(!metrics.iter().any(|m| matches!(
        m.name.as_str(),
        "restai.gateway.ttft" | "restai.gateway.request.output.tps"
    )));
}
#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn exporter_credentials_use_embed_secret_provider_and_are_not_in_telemetry() {
    use http_body_util::BodyExt;
    let mock = Mock::new("json");
    let mut c = config(&mock);
    c.observability
        .otel
        .headers
        .insert("authorization".into(), "export-secret".into());
    let secrets = crate::MapSecrets(std::collections::HashMap::from([(
        "export-secret".into(),
        "Bearer EXPORTER_PRIVATE_SECRET".into(),
    )]));
    let g = crate::EmbeddedGateway::builder(c.into())
        .registry(crate::plugin::Registry::builtins())
        .auth(crate::AuthPolicy::HostManaged)
        .secrets(Arc::new(secrets))
        .build()
        .await
        .unwrap();
    let request = http::Request::post("/chat")
        .header("content-type", "application/json")
        .body(http_body_util::Full::new(bytes::Bytes::from_static(
            br#"{"model":"test","messages":[{"role":"user","content":"hello"}]}"#,
        )))
        .unwrap();
    let response = g.handle(request).await;
    assert_eq!(response.status(), 200);
    drop(response.into_body().collect().await.unwrap());
    let done = g.control().shutdown(Duration::from_secs(3)).await;
    assert_eq!(done.fully_drained, !cfg!(feature = "javascript"));
    assert!(done.status.otel.as_ref().unwrap().shutdown_complete);
    for r in mock.records().iter().filter(|r| r.path.starts_with("/v1/")) {
        assert!(r.headers.contains("Bearer EXPORTER_PRIVATE_SECRET"));
        assert!(!String::from_utf8_lossy(&r.body).contains("EXPORTER_PRIVATE_SECRET"));
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn websocket_upgrade_propagates_client_context_and_separates_session() {
    let collector = Mock::new("json");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}/realtime", listener.local_addr().unwrap());
    let captured = Arc::new(Mutex::new(String::new()));
    let seen = captured.clone();
    let task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        // Tungstenite fixes the callback error to an unboxed HTTP response.
        #[allow(clippy::result_large_err)]
        let capture = move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                            response: tokio_tungstenite::tungstenite::handshake::server::Response| {
            *seen.lock().unwrap() = request.headers().get("traceparent").unwrap().to_str().unwrap().to_string();
            Ok(response)
        };
        let _ws = tokio_tungstenite::accept_hdr_async(socket, capture)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
    });
    let mut c = config(&collector);
    c.routes[0].path = "/ws".into();
    c.routes[0].client_protocol = "openai-realtime".into();
    c.routes[0].upstream_protocol = "openai-realtime".into();
    c.routes[0].upstream_url = upstream;
    c.routes[0].upstream_model = Some("model".into());
    let g = ready_gateway(c).await;
    let request = http::Request::get("/ws?model=model")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    assert_eq!(g.clone().handle(request, None).await.unwrap().status(), 101);
    // The native request has no downstream Hyper upgrade object; the session
    // terminates with a real task failure, exercising its cancellation owner.
    task.await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while g.resources.tasks.status().requests != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let spans = collector.spans();
    let server = spans.iter().find(|s| s.kind == 2).unwrap();
    let client = spans.iter().find(|s| s.kind == 3).unwrap();
    let session = spans
        .iter()
        .find(|s| s.name == "restai.websocket.session")
        .unwrap();
    assert_eq!(client.parent_span_id, server.span_id);
    assert_eq!(session.parent_span_id, server.span_id);
    assert!(
        captured.lock().unwrap().contains(
            &client
                .span_id
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    );
    assert!(
        !collector
            .metrics()
            .iter()
            .any(|m| m.name == "restai.gateway.ttft")
    );
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn filtered_upstream_text_is_not_reported_as_downstream_ttft() {
    struct DropText;
    impl crate::plugin::Module for DropText {
        fn name(&self) -> &str {
            "drop-text"
        }
        fn create(&self) -> Box<dyn crate::plugin::Filter> {
            Box::new(DropText)
        }
    }
    impl crate::plugin::Filter for DropText {
        fn needs_request_json(&self) -> bool {
            false
        }
        fn needs_response_json(&self) -> bool {
            false
        }
        fn on_event(
            &mut self,
            _: &mut crate::plugin::RequestContext,
            event: crate::sse::Event,
        ) -> crate::Result<Vec<crate::sse::Event>> {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&event.data)
                && v.pointer("/choices/0/delta/content").is_some()
            {
                return Ok(vec![]);
            }
            Ok(vec![event])
        }
    }
    let mock = Mock::new("sse");
    let mut c = config(&mock);
    c.routes[0].filters.push("drop-text".into());
    let resources = crate::native::resources(&c);
    let mut registry = crate::plugin::Registry::builtins();
    registry.register_module(Arc::new(DropText)).unwrap();
    let g = crate::native::prepare(c, registry, resources, None).unwrap();
    invoke(&g, true).await;
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let metrics = mock.metrics();
    assert_eq!(histogram(&metrics, "upstream.ttft").0, 1);
    assert!(!metrics.iter().any(|m| m.name == "restai.gateway.ttft"));
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn trace_only_contains_performance_without_metrics_provider() {
    let mock = Mock::new("json");
    let mut c = config(&mock);
    c.observability.otel.metrics.enabled = false;
    let _g = execute(c, false).await;
    assert!(mock.metrics().is_empty());
    let spans = mock.spans();
    let server = spans.iter().find(|s| s.kind == 2).unwrap();
    let client = spans.iter().find(|s| s.kind == 3).unwrap();
    assert!(
        server
            .attributes
            .iter()
            .any(|a| a.key == "restai.performance.request_output_tps")
    );
    assert!(
        client
            .attributes
            .iter()
            .any(|a| a.key == "restai.performance.upstream_output_tps")
    );
    assert!(
        client
            .attributes
            .iter()
            .any(|a| a.key == "restai.performance.upstream_ttfb")
    );
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn speech_task_spans_terminate_on_success_failure_and_cancellation() {
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let mut report =
        crate::telemetry::Observation::new(1, "/chat".into(), None, None, 0, None, false);
    let request = RequestObservation::new(
        runtime,
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        1,
        "openai",
    );
    request.speech_task().unwrap().finish(true);
    request.speech_task().unwrap().finish(false);
    drop(request.speech_task().unwrap());
    report.otel = Some(request);
    report.finish(crate::state::Phase::Completed);
    drop(report);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let spans = mock.spans();
    let server = spans.iter().find(|s| s.kind == 2).unwrap();
    let tasks = spans
        .iter()
        .filter(|s| s.name == "restai.speech.task")
        .collect::<Vec<_>>();
    assert_eq!(tasks.len(), 3);
    for (outcome, error) in [("completed", false), ("failed", true), ("cancelled", true)] {
        let task = tasks.iter().find(|s| s.attributes.iter().any(|a| {
            a.key == "restai.outcome" && a.value.as_ref().is_some_and(|v| {
                matches!(&v.value, Some(opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(value)) if value == outcome)
            })
        })).unwrap();
        assert_eq!(task.kind, 1);
        assert_eq!(task.parent_span_id, server.span_id);
        assert!(task.end_time_unix_nano >= task.start_time_unix_nano);
        assert_eq!(task.status.as_ref().is_some_and(|s| s.code == 2), error);
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn default_ttft_mode_uses_existing_decoder_without_forcing_passthrough_parsing() {
    for usage in [true, false] {
        let mock = Mock::new("sse");
        let mut c = config(&mock);
        c.observability.usage = usage;
        c.observability.otel.performance.ttft_mode = super::super::TtftMode::ExistingDecoder;
        let _g = execute(c, true).await;
        let metrics = mock.metrics();
        if usage {
            assert_eq!(histogram(&metrics, "upstream.ttft").0, 1);
            assert_eq!(histogram(&metrics, "ttft").0, 1);
        } else {
            assert!(!metrics.iter().any(|m| matches!(
                m.name.as_str(),
                "restai.gateway.upstream.ttft" | "restai.gateway.ttft"
            )));
        }
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn observe_stream_keeps_ttft_with_or_without_usage_framing() {
    for usage in [true, false] {
        let mock = Mock::new("sse");
        let mut c = config(&mock);
        c.observability.usage = usage;
        let _g = execute(c, true).await;
        let metrics = mock.metrics();
        assert_eq!(histogram(&metrics, "upstream.ttft").0, 1);
        assert_eq!(histogram(&metrics, "ttft").0, 1);
        assert_eq!(
            metrics
                .iter()
                .any(|m| m.name == "restai.gateway.upstream.generation.tps_estimate"),
            usage
        );
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test]
async fn multiple_attempts_keep_request_and_upstream_token_totals_separate() {
    use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value;
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let mut report =
        crate::telemetry::Observation::new(1, "/chat".into(), None, None, 0, None, true);
    let request = RequestObservation::new(
        runtime,
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        1,
        "openai",
    );
    request.multiple();
    for (input, output) in [(10, 20), (30, 40)] {
        let call = request.begin(
            &http::Method::POST,
            &reqwest::Url::parse(&mock.url).unwrap(),
            "openai",
            false,
            4096,
        );
        call.headers(200);
        let record = crate::billing::BillingRecord {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..Default::default()
        };
        call.usage(&record, true);
        call.end(true);
    }
    report.report.input_tokens = Some(40);
    report.report.output_tokens = Some(60);
    report.report.usage_complete = true;
    report.otel = Some(request);
    report.finish(crate::state::Phase::Completed);
    drop(report);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let metrics = mock.metrics();
    let total = |name: &str| {
        let metric = metrics
            .iter()
            .find(|m| m.name == format!("restai.gateway.{name}"))
            .unwrap();
        let Some(Data::Sum(sum)) = &metric.data else {
            panic!("not a sum")
        };
        sum.data_points
            .iter()
            .map(|p| match p.value {
                Some(Value::AsInt(n)) => n,
                _ => panic!("not an integer"),
            })
            .sum::<i64>()
    };
    assert_eq!(total("tokens"), 100);
    assert_eq!(total("upstream.tokens"), 100);
    assert_eq!(histogram(&metrics, "request.output.tps").0, 1);
    assert_eq!(histogram(&metrics, "upstream.output.tps").0, 2);
    assert_eq!(mock.spans().iter().filter(|s| s.kind == 3).count(), 2);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn observation_backlog_is_not_counted_as_request_or_upstream_duration() {
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let mut report =
        crate::telemetry::Observation::new(1, "/chat".into(), None, None, 0, None, true);
    let request = RequestObservation::new(
        runtime,
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        1,
        "openai",
    );
    let mailbox = request.mailbox.clone().unwrap();
    let (started, waiting) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    mailbox.submit(0, move || {
        started.send(()).unwrap();
        gate.recv().unwrap();
    });
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    let call = request.begin(
        &http::Method::POST,
        &reqwest::Url::parse(&mock.url).unwrap(),
        "openai",
        true,
        4096,
    );
    call.headers(200);
    call.bytes(&bytes::Bytes::from_static(
        b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
    ));
    tokio::time::sleep(Duration::from_millis(5)).await;
    call.end(true);
    report.otel = Some(request);
    report.finish(crate::state::Phase::Completed);
    drop(report);
    tokio::time::sleep(Duration::from_millis(150)).await;
    release.send(()).unwrap();
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let metrics = mock.metrics();
    assert!(histogram(&metrics, "request.duration").1 < 0.075);
    assert!(histogram(&metrics, "upstream.duration").1 < 0.075);
    assert!(histogram(&metrics, "upstream.ttft").1 < 0.075);
    assert!(mock.spans().iter().any(|span| !span.events.is_empty()));
    for span in mock.spans() {
        for event in &span.events {
            assert!(
                event
                    .time_unix_nano
                    .saturating_sub(span.start_time_unix_nano)
                    < 75_000_000
            );
        }
        assert!((span.end_time_unix_nano - span.start_time_unix_nano) < 75_000_000);
    }
    let status = g.resources.otel.status().unwrap().observation;
    assert_eq!(status.overflow_jobs, 0);
    assert_eq!(status.pending_requests, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn transparent_observed_json_has_completed_upstream_metrics() {
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    let mock = Mock::new("json");
    let _g = execute(config(&mock), false).await;
    let metrics = mock.metrics();
    let m = metrics
        .iter()
        .find(|m| m.name == "restai.gateway.upstream.duration")
        .unwrap();
    let Some(Data::Histogram(h)) = &m.data else {
        panic!("not histogram")
    };
    assert!(h.data_points.iter().any(|p| p.count == 1
        && p.attributes.iter().any(|a| a.key == "outcome"
            && a.value.as_ref().is_some_and(
                |v| matches!(&v.value, Some(Value::StringValue(s)) if s == "completed")
            ))));
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn deferred_json_uses_terminal_handoff_and_preserves_usage_validity() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    let payload = bytes::Bytes::from_static(
        br#"{"usage":{"prompt_tokens":10,"completion_tokens":100,"total_tokens":110}}"#,
    );
    for (fragmented, valid, source_complete) in [
        (false, true, true),
        (true, true, true),
        (false, true, false),
        (false, false, true),
    ] {
        let mock = Mock::new("json");
        let g = ready_gateway(config(&mock)).await;
        let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
        let request = RequestObservation::new(
            runtime,
            "/chat".into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            1,
            "openai",
        );
        let task = request.mailbox.clone().unwrap();
        let (started, waiting) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        task.submit(0, move || {
            started.send(()).unwrap();
            gate.recv().unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let call = request.begin(
            &http::Method::POST,
            &reqwest::Url::parse(&mock.url).unwrap(),
            "openai",
            false,
            4096,
        );
        call.headers(200);
        let blocked_bytes = g.resources.otel.status().unwrap().observation.queued_bytes;
        let data = if valid {
            payload.clone()
        } else {
            bytes::Bytes::from_static(br#"{"usage":"#)
        };
        assert!(request.defer_usage(
            Arc::new(BuiltinAdapter(WireProtocol::Openai)),
            false,
            4096,
            data.len()
        ));
        if fragmented {
            request.usage_chunk(&data.slice(..17));
            request.usage_chunk(&data.slice(17..));
        } else {
            request.usage_chunk(&data);
        }
        // The blocked diagnostic job is the only queued job: JSON adds no
        // per-chunk closure or extra byte reservation to the stream queue.
        let pending = g.resources.otel.status().unwrap().observation;
        assert_eq!(pending.queued_jobs, 1);
        assert_eq!(
            pending.queued_bytes,
            data.len()
                + blocked_bytes
                + if fragmented {
                    4 * std::mem::size_of::<bytes::Bytes>()
                } else {
                    0
                }
        );
        call.bytes(&data);
        call.end(source_complete);
        request.mark_end();
        let (send, receive) = std::sync::mpsc::channel();
        task.finish(move || {
            let mut report = RequestReport::default();
            request.apply_deferred_usage(&mut report);
            request.finish(&report);
            send.send(report).unwrap();
        });
        release.send(()).unwrap();
        let report = receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(report.usage_complete, valid && source_complete);
        if valid {
            assert_eq!(report.input_tokens, Some(10));
            assert_eq!(report.output_tokens, Some(100));
        } else {
            assert_eq!(report.error, Some("invalid_optional_usage"));
        }
        assert!(g.flush_telemetry(Duration::from_secs(2)).await);
        let status = g.resources.otel.status().unwrap().observation;
        assert_eq!(status.queued_bytes, 0);
        assert_eq!(status.overflow_jobs, 0);
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn bound_metric_cache_preserves_histograms_counters_overflow_and_multiple_collections() {
    use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value;
    for limit in [2, 4096] {
        let mock = Mock::new("json");
        let mut c = config(&mock);
        c.observability.otel.traces.enabled = false;
        c.observability.otel.metrics.max_cardinality = limit;
        let g = ready_gateway(c).await;
        let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
        let m = runtime.instruments.as_ref().unwrap();
        let series = BOUND_SERIES + 4;
        for pass in 0..3 {
            for i in 0..series {
                let attrs = [KeyValue::new("route", format!("/bound/{i}"))];
                m.record(HistogramId::RequestTokens, (i + 1) as f64, &attrs);
                m.add(CounterId::Tokens, (i + 1) as u64, &attrs);
            }
            let r = runtime.clone();
            tokio::task::spawn_blocking(move || {
                r.providers
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .1
                    .as_ref()
                    .unwrap()
                    .force_flush()
                    .unwrap();
            })
            .await
            .unwrap();
            let metrics = mock.metrics();
            let histogram = metrics
                .iter()
                .rev()
                .find(|m| m.name == "restai.gateway.request.tokens")
                .unwrap();
            let Some(Data::Histogram(h)) = &histogram.data else {
                panic!("expected histogram")
            };
            assert_eq!(
                h.data_points.iter().map(|p| p.count).sum::<u64>(),
                ((pass + 1) * series) as u64
            );
            let sum = ((pass + 1) * series * (series + 1) / 2) as f64;
            assert_eq!(h.data_points.iter().filter_map(|p| p.sum).sum::<f64>(), sum);
            assert!(
                h.data_points
                    .iter()
                    .all(|p| p.bucket_counts.iter().sum::<u64>() == p.count)
            );
            assert!(
                h.data_points
                    .iter()
                    .all(|p| p.min.unwrap() >= 1. && p.max.unwrap() <= series as f64)
            );
            assert!(h.data_points.len() <= limit + 1);
            if limit == 2 {
                assert!(
                    h.data_points
                        .iter()
                        .any(|p| p.attributes.iter().any(|a| a.key == "otel.metric.overflow"))
                );
            } else {
                assert_eq!(h.data_points.len(), series);
                for p in &h.data_points {
                    assert_eq!(p.count, (pass + 1) as u64);
                    assert_eq!(p.min, p.max);
                }
            }
            let counter = metrics
                .iter()
                .rev()
                .find(|m| m.name == "restai.gateway.tokens")
                .unwrap();
            let Some(Data::Sum(c)) = &counter.data else {
                panic!("expected sum")
            };
            assert_eq!(
                c.data_points
                    .iter()
                    .map(|p| match p.value {
                        Some(Value::AsInt(n)) => n,
                        _ => panic!("integer counter"),
                    })
                    .sum::<i64>(),
                sum as i64
            );
        }
        assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    }
}
#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn warmed_bound_metric_updates_do_not_allocate() {
    let mock = Mock::new("json");
    let mut c = config(&mock);
    c.observability.otel.traces.enabled = false;
    let g = ready_gateway(c).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let m = runtime.instruments.as_ref().unwrap();
    let attrs = [KeyValue::new("route", "/warm")];
    m.record(HistogramId::RequestTokens, 64., &attrs);
    m.add(CounterId::Tokens, 64, &attrs);
    let allocations = allocation_counter::measure(|| {
        for _ in 0..1000 {
            m.record(HistogramId::RequestTokens, 64., &attrs);
            m.add(CounterId::Tokens, 64, &attrs);
        }
    });
    assert_eq!(allocations.count_total, 0);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    assert_eq!(histogram(&mock.metrics(), "request.tokens").0, 1001);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn active_metric_reuses_native_inflight_counts_and_preserves_overflow_totals() {
    use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value;
    let mock = Mock::new("json");
    let mut c = config(&mock);
    c.observability.otel.metrics.max_cardinality = 2;
    let g = ready_gateway(c).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let mut observations = Vec::new();
    for id in 0..20 {
        let route = format!("/active/{id}");
        let series = g.resources.telemetry.series(&route).unwrap();
        let mut observation = crate::telemetry::Observation::new(
            id,
            route.clone().into(),
            None,
            Some(series),
            0,
            None,
            false,
        );
        observation.otel = Some(RequestObservation::new(
            runtime.clone(),
            route.into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            id,
            "openai",
        ));
        observations.push(observation);
    }
    assert_eq!(runtime.status().observation.queued_jobs, 0);
    for expected in [20, 0] {
        if expected == 0 {
            for mut o in observations.drain(..) {
                o.finish(crate::state::Phase::Completed);
                drop(o);
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                while runtime.status().observation.pending_requests != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        let r = runtime.clone();
        tokio::task::spawn_blocking(move || {
            r.providers
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .1
                .as_ref()
                .unwrap()
                .force_flush()
                .unwrap()
        })
        .await
        .unwrap();
        let metrics = mock.metrics();
        let metric = metrics
            .iter()
            .rev()
            .find(|m| m.name == "restai.gateway.active_requests")
            .unwrap();
        let Some(Data::Sum(sum)) = &metric.data else {
            panic!("active must be a sum")
        };
        assert!(!sum.is_monotonic);
        assert!(sum.data_points.len() <= 3);
        assert_eq!(
            sum.data_points
                .iter()
                .map(|p| match p.value {
                    Some(Value::AsInt(n)) => n,
                    _ => panic!("active integer"),
                })
                .sum::<i64>(),
            expected
        );
    }
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_json_foreground_facts_and_slot_recycling_do_not_allocate() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    for ratio in [0., 1.] {
        let mock = Mock::new("json");
        let mut c = config(&mock);
        c.observability.otel.traces.sample_ratio = Some(ratio);
        let g = ready_gateway(c).await;
        let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
        let route: Arc<str> = "/chat".into();
        let headers = http::HeaderMap::new();
        let url = reqwest::Url::parse(&mock.url).unwrap();
        let adapter: Arc<dyn crate::protocol::ProtocolAdapter> =
            Arc::new(BuiltinAdapter(WireProtocol::Openai));
        let bytes =
            bytes::Bytes::from_static(br#"{"usage":{"prompt_tokens":10,"completion_tokens":100}}"#);
        let run = || {
            let mut o = OwnedRequest::new(
                runtime.clone(),
                route.clone(),
                &http::Method::POST,
                &headers,
                42,
                "openai",
                (Instant::now(), std::time::SystemTime::now()),
            );
            assert!(o.admitted());
            let trace = o.begin(&http::Method::POST, &url, "openai").unwrap();
            assert_eq!(trace.sampled, ratio == 1.);
            o.headers(200);
            assert!(o.defer_usage(adapter.clone(), 4096, bytes.len()));
            o.bytes(&bytes);
            o.usage_chunk(&bytes);
            o.call_end(true, false);
            o.mark_end();
            drop(o);
        };
        for _ in 0..50 {
            run();
        }
        let allocations = allocation_counter::measure(|| {
            for _ in 0..1000 {
                run();
            }
        });
        assert_eq!(allocations.count_total, 0, "ratio={ratio}");
        let status = runtime.status().observation;
        assert_eq!(status.pending_requests, 0);
        assert_eq!(status.queued_bytes, 0);
        assert_eq!(status.rejected_requests, 0);
        assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_fragmented_json_terminal_preserves_usage_errors_and_source_completion() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    for (valid, source_complete) in [(true, true), (true, false), (false, true)] {
        let mock = Mock::new("json");
        let g = ready_gateway(config(&mock)).await;
        let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
        let reports = Arc::new(crate::telemetry::ReportQueue::new(4).unwrap());
        let mut observation = crate::telemetry::Observation::new(
            8,
            "/chat".into(),
            None,
            None,
            0,
            Some(reports.clone()),
            true,
        );
        let mut owned = OwnedRequest::new(
            runtime.clone(),
            "/chat".into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            8,
            "openai",
            (observation.start(), std::time::SystemTime::now()),
        );
        owned.begin(
            &http::Method::POST,
            &reqwest::Url::parse(&mock.url).unwrap(),
            "openai",
        );
        owned.headers(200);
        let bytes = if valid {
            bytes::Bytes::from_static(br#"{"usage":{"prompt_tokens":10,"completion_tokens":100}}"#)
        } else {
            bytes::Bytes::from_static(br#"{"usage":"#)
        };
        assert!(owned.defer_usage(
            Arc::new(BuiltinAdapter(WireProtocol::Openai)),
            4096,
            bytes.len()
        ));
        owned.bytes(&bytes);
        owned.usage_chunk(&bytes.slice(..5));
        owned.usage_chunk(&bytes.slice(5..));
        owned.call_end(source_complete, false);
        observation.owned = Some(owned);
        observation.report.status = 200;
        // A cancelled downstream must not manufacture source completion.
        observation.finish(crate::state::Phase::Cancelled);
        drop(observation);
        assert!(g.flush_telemetry(Duration::from_secs(2)).await);
        let report = reports.pop().unwrap();
        assert_eq!(report.phase, "cancelled");
        assert_eq!(report.usage_complete, valid && source_complete);
        if valid {
            assert_eq!(report.input_tokens, Some(10));
            assert_eq!(report.output_tokens, Some(100));
        } else {
            assert_eq!(report.error, Some("invalid_optional_usage"));
        }
        let status = runtime.status().observation;
        assert_eq!(status.pending_requests, 0);
        assert_eq!(status.queued_bytes, 0);
        assert_eq!(status.overflow_jobs, 0);
        assert_eq!(status.panics, 0);
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_fixed_length_json_cancel_preserves_upstream_outcome_and_trace_parentage() {
    use http_body_util::BodyExt;
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let reports = Arc::new(crate::telemetry::ReportQueue::new(8).unwrap());
    let request = http::Request::post("/chat")
        .header("content-type", "application/json")
        .header(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .body(http_body_util::Full::new(bytes::Bytes::from_static(
            br#"{"model":"test","messages":[],"stream":false}"#,
        )))
        .unwrap();
    let response = g
        .clone()
        .handle(request, Some(reports.clone()))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let frame = body.frame().await.unwrap().unwrap();
    // Deliberately do not advance the response Buf.
    drop(frame);
    drop(body);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let report = reports.pop().unwrap();
    assert_eq!(report.phase, "cancelled");
    let spans = mock.spans();
    assert_eq!(spans.len(), 2);
    let server = spans.iter().find(|s| s.kind == 2).unwrap();
    let client = spans.iter().find(|s| s.kind == 3).unwrap();
    assert_eq!(client.trace_id, server.trace_id);
    assert_eq!(client.parent_span_id, server.span_id);
    let upstream = mock
        .records()
        .into_iter()
        .find(|r| r.path == "/infer")
        .unwrap();
    let client_id = client
        .span_id
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    assert!(upstream.headers.contains(&client_id));
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_json_unknown_length_promotes_and_preserves_usage_and_spans() {
    let mock = Mock::new("json_chunked");
    let g = execute(config(&mock), false).await;
    let metrics = mock.metrics();
    assert_eq!(histogram(&metrics, "request.duration").0, 1);
    assert_eq!(histogram(&metrics, "upstream.duration").0, 1);
    assert_eq!(histogram(&metrics, "request.output.tps").0, 1);
    assert_eq!(mock.spans().len(), 2);
    let observation = g.resources.otel.status().unwrap().observation;
    assert_eq!(observation.pending_requests, 0);
    assert_eq!(observation.queued_bytes, 0);
    assert_eq!(observation.overflow_jobs, 0);
    assert_eq!(observation.panics, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_terminal_backlog_never_changes_original_duration_or_byte_time() {
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    // Block every instance lane, regardless of the machine's lane count.
    let lanes = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 4));
    let mut blockers = Vec::new();
    for _ in 0..lanes {
        let mailbox = runtime.deferred.register().unwrap();
        let (started, waiting) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        mailbox.submit(0, move || {
            started.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        blockers.push((mailbox, release));
    }
    let mut report =
        crate::telemetry::Observation::new(9, "/chat".into(), None, None, 0, None, true);
    let mut owned = OwnedRequest::new(
        runtime.clone(),
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        9,
        "openai",
        (report.start(), std::time::SystemTime::now()),
    );
    owned.begin(
        &http::Method::POST,
        &reqwest::Url::parse(&mock.url).unwrap(),
        "openai",
    );
    owned.headers(200);
    owned.bytes(&bytes::Bytes::from_static(b"{}"));
    tokio::time::sleep(Duration::from_millis(5)).await;
    owned.call_end(true, false);
    report.owned = Some(owned);
    report.finish(crate::state::Phase::Completed);
    drop(report);
    assert_eq!(runtime.status().observation.pending_requests, lanes + 1);
    tokio::time::sleep(Duration::from_millis(150)).await;
    for (mailbox, release) in blockers {
        mailbox.finish(|| {});
        release.send(()).unwrap();
    }
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let metrics = mock.metrics();
    assert!(histogram(&metrics, "request.duration").1 < 0.075);
    assert!(histogram(&metrics, "upstream.duration").1 < 0.075);
    assert!(histogram(&metrics, "upstream.ttfb").1 < 0.075);
    for span in mock.spans() {
        assert!((span.end_time_unix_nano - span.start_time_unix_nano) < 75_000_000);
    }
    let status = runtime.status().observation;
    assert_eq!(status.pending_requests, 0);
    assert_eq!(status.queued_bytes, 0);
    assert_eq!(status.overflow_jobs, 0);
    assert_eq!(status.panics, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_usage_overload_is_visible_and_releases_credit_on_shutdown() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let reports = Arc::new(crate::telemetry::ReportQueue::new(4).unwrap());
    let mut observation = crate::telemetry::Observation::new(
        10,
        "/chat".into(),
        None,
        None,
        0,
        Some(reports.clone()),
        true,
    );
    let mut owned = OwnedRequest::new(
        runtime.clone(),
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        10,
        "openai",
        (observation.start(), std::time::SystemTime::now()),
    );
    owned.begin(
        &http::Method::POST,
        &reqwest::Url::parse(&mock.url).unwrap(),
        "openai",
    );
    owned.headers(200);
    assert!(owned.defer_usage(
        Arc::new(BuiltinAdapter(WireProtocol::Openai)),
        usize::MAX,
        usize::MAX
    ));
    owned.call_end(true, false);
    observation.owned = Some(owned);
    observation.report.status = 200;
    observation.finish(crate::state::Phase::Completed);
    drop(observation);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let report = reports.pop().unwrap();
    assert_eq!(report.error, Some("observation_overflow"));
    assert_eq!(report.phase, "completed");
    assert!(!report.usage_complete);
    let status = runtime.status().observation;
    assert_eq!(status.overflow_jobs, 1);
    assert_eq!(status.pending_requests, 0);
    assert_eq!(status.queued_bytes, 0);
    assert_eq!(status.panics, 0);
    assert!(status.shutdown_complete);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_http_error_promotes_before_draining_and_preserves_first_byte() {
    use http_body_util::BodyExt;
    let mock = Mock::new("json_error");
    let g = ready_gateway(config(&mock)).await;
    let request = http::Request::post("/chat")
        .header("content-type", "application/json")
        .body(http_body_util::Full::new(bytes::Bytes::from_static(
            br#"{"model":"test","messages":[],"stream":false}"#,
        )))
        .unwrap();
    let response = g.clone().handle(request, None).await.unwrap();
    assert_eq!(response.status(), 503);
    assert!(
        !response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty()
    );
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let metrics = mock.metrics();
    assert_eq!(histogram(&metrics, "upstream.duration").0, 1);
    assert_eq!(histogram(&metrics, "upstream.ttfb").0, 1);
    let spans = mock.spans();
    assert_eq!(spans.len(), 2);
    let client = spans.iter().find(|s| s.kind == 3).unwrap();
    assert!(
        client
            .attributes
            .iter()
            .any(|a| a.key == "restai.performance.upstream_ttfb")
    );
    assert_eq!(client.status.as_ref().unwrap().code, 2);
    let status = g.resources.otel.status().unwrap().observation;
    assert_eq!(status.pending_requests, 0);
    assert_eq!(status.queued_bytes, 0);
    assert_eq!(status.overflow_jobs, 0);
    assert_eq!(status.panics, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn warmed_unsampled_owned_terminal_records_all_metrics_without_shared_allocations() {
    let mock = Mock::new("json");
    let mut c = config(&mock);
    c.observability.otel.traces.sample_ratio = Some(0.);
    let g = ready_gateway(c).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let route: Arc<str> = "/direct".into();
    let headers = http::HeaderMap::new();
    let url = reqwest::Url::parse(&mock.url).unwrap();
    let mut report = RequestReport {
        route: route.clone(),
        status: 200,
        phase: "completed",
        input_tokens: Some(10),
        output_tokens: Some(100),
        usage_complete: true,
        ..Default::default()
    };
    let mut run = || {
        let mut owned = OwnedRequest::new(
            runtime.clone(),
            route.clone(),
            &http::Method::POST,
            &headers,
            7,
            "openai",
            (Instant::now(), std::time::SystemTime::now()),
        );
        owned.begin(&http::Method::POST, &url, "openai");
        owned.headers(200);
        owned.bytes(&bytes::Bytes::from_static(b"{}"));
        owned.call_end(true, false);
        owned.mark_end();
        owned.prepare(&mut report);
        drop(owned.finish(&report));
    };
    for _ in 0..50 {
        run();
    }
    let allocations = allocation_counter::measure(|| {
        for _ in 0..500 {
            run();
        }
    });
    assert_eq!(allocations.count_total, 0);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let metrics = mock.metrics();
    assert_eq!(histogram(&metrics, "request.duration").0, 550);
    assert_eq!(histogram(&metrics, "upstream.duration").0, 550);
    assert_eq!(histogram(&metrics, "request.tokens").0, 1100);
    assert_eq!(runtime.status().observation.pending_requests, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_small_json_releases_transport_before_background_parse() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    use std::sync::atomic::AtomicUsize;
    struct Input {
        bytes: Vec<u8>,
        dropped: Arc<AtomicUsize>,
    }
    impl AsRef<[u8]> for Input {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }
    impl Drop for Input {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    // Exercise both sides of the slot boundary, including many fragments.
    for size in [128, 1023, 1024, 1025, 4096] {
        for fragmented in [false, true] {
            let mut data = br#"{"usage":{"prompt_tokens":10,"completion_tokens":100}}"#.to_vec();
            data.resize(size, b' ');
            let dropped = Arc::new(AtomicUsize::new(0));
            let input = bytes::Bytes::from_owner(Input {
                bytes: data,
                dropped: dropped.clone(),
            });
            let mut owned = OwnedRequest::new(
                runtime.clone(),
                "/inline".into(),
                &http::Method::POST,
                &http::HeaderMap::new(),
                17,
                "openai",
                (Instant::now(), std::time::SystemTime::now()),
            );
            assert!(owned.admitted());
            owned.begin(
                &http::Method::POST,
                &reqwest::Url::parse(&mock.url).unwrap(),
                "openai",
            );
            assert!(owned.defer_usage(Arc::new(BuiltinAdapter(WireProtocol::Openai)), 8192, size));
            if size <= 1024 {
                assert_eq!(
                    runtime.status().observation.queued_bytes,
                    0,
                    "fixed slot input does not retain heap/transport byte credit"
                );
            }
            owned.bytes(&input);
            if fragmented {
                for part in input.chunks(13) {
                    // Slice the original owner, not a static payload.
                    let at = part.as_ptr() as usize - input.as_ptr() as usize;
                    owned.usage_chunk(&input.slice(at..at + part.len()));
                }
            } else {
                owned.usage_chunk(&input);
            }
            drop(input);
            assert_eq!(
                dropped.load(Ordering::SeqCst),
                usize::from(size <= 1024),
                "size={size} fragmented={fragmented}"
            );
            owned.call_end(true, false);
            let mut report = RequestReport::default();
            owned.prepare(&mut report);
            assert!(report.usage_complete);
            assert_eq!(
                (report.input_tokens, report.output_tokens),
                (Some(10), Some(100))
            );
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
            drop(owned);
            assert_eq!(runtime.status().observation.queued_bytes, 0);
        }
    }
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_inline_json_promotion_detaches_data_before_slot_reuse() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let payload =
        bytes::Bytes::from_static(br#"{"usage":{"prompt_tokens":10,"completion_tokens":100}}"#);
    let mut owned = OwnedRequest::new(
        runtime.clone(),
        "/promote-inline".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        18,
        "openai",
        (Instant::now(), std::time::SystemTime::now()),
    );
    owned.begin(
        &http::Method::POST,
        &reqwest::Url::parse(&mock.url).unwrap(),
        "openai",
    );
    assert!(owned.defer_usage(
        Arc::new(BuiltinAdapter(WireProtocol::Openai)),
        4096,
        payload.len()
    ));
    owned.bytes(&payload);
    owned.usage_chunk(&payload.slice(..9));
    owned.usage_chunk(&payload.slice(9..));
    owned.call_end(true, false);
    let request = owned.promote();
    // The promoted observer cannot retain a borrow into the returned slot.
    // Churn the complete bounded pool before parsing the detached data.
    for _ in 0..4096 {
        let mut next = OwnedRequest::new(
            runtime.clone(),
            "/reuse".into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            19,
            "openai",
            (Instant::now(), std::time::SystemTime::now()),
        );
        assert!(next.defer_usage(Arc::new(BuiltinAdapter(WireProtocol::Openai)), 4096, 2));
        next.usage_chunk(&bytes::Bytes::from_static(b"{}"));
    }
    let mut report = RequestReport::default();
    request.apply_deferred_usage(&mut report);
    assert!(report.usage_complete);
    assert_eq!(
        (report.input_tokens, report.output_tokens),
        (Some(10), Some(100))
    );
    request.finish(&report);
    drop(request);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    assert_eq!(runtime.status().observation.queued_bytes, 0);
    assert_eq!(runtime.status().observation.pending_requests, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_inline_json_enforces_declared_and_configured_limits() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    for (limit, expected) in [(1, 2), (4096, 1), (4096, 0)] {
        let mut owned = OwnedRequest::new(
            runtime.clone(),
            "/inline-limit".into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            20,
            "openai",
            (Instant::now(), std::time::SystemTime::now()),
        );
        assert!(owned.defer_usage(
            Arc::new(BuiltinAdapter(WireProtocol::Openai)),
            limit,
            expected
        ));
        owned.usage_chunk(&bytes::Bytes::from_static(b"{}"));
        let mut report = RequestReport::default();
        owned.prepare(&mut report);
        assert!(!report.usage_complete);
        assert_eq!(report.error, Some("invalid_optional_usage"));
        drop(owned);
        assert_eq!(runtime.status().observation.queued_bytes, 0);
    }
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_small_json_does_not_allocate_a_unique_bytes_shared_owner() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let mut owned = OwnedRequest::new(
        runtime.clone(),
        "/unique-input".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        21,
        "openai",
        (Instant::now(), std::time::SystemTime::now()),
    );
    let input =
        bytes::Bytes::from(br#"{"usage":{"prompt_tokens":10,"completion_tokens":100}}"#.to_vec());
    assert!(owned.defer_usage(
        Arc::new(BuiltinAdapter(WireProtocol::Openai)),
        4096,
        input.len()
    ));
    let allocation = allocation_counter::measure(|| owned.usage_chunk(&input));
    assert_eq!(allocation.count_total, 0);
    assert_eq!(runtime.status().observation.queued_bytes, 0);
    drop(input);
    let mut report = RequestReport {
        phase: "completed",
        ..Default::default()
    };
    owned.prepare(&mut report);
    assert!(report.usage_complete);
    assert_eq!(
        (report.input_tokens, report.output_tokens),
        (Some(10), Some(100))
    );
    drop(owned);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn owned_inline_promotion_reports_dynamic_budget_exhaustion() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let mut owned = OwnedRequest::new(
        runtime.clone(),
        "/promotion-budget".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        22,
        "openai",
        (Instant::now(), std::time::SystemTime::now()),
    );
    assert!(owned.defer_usage(Arc::new(BuiltinAdapter(WireProtocol::Openai)), 4096, 2));
    owned.usage_chunk(&bytes::Bytes::from_static(b"{}"));
    // Fixed slot storage needs no dynamic credit. Detaching it on promotion
    // DOES need credit and must fail observably rather than escape the bound.
    let full_budget = owned.ticket.retain(4 * 1024 * 1024).unwrap();
    let request = owned.promote();
    let mut report = RequestReport::default();
    request.apply_deferred_usage(&mut report);
    assert_eq!(report.error, Some("observation_overflow"));
    assert!(!report.usage_complete);
    request.finish(&report);
    drop(request);
    drop(full_budget);
    assert!(g.flush_telemetry(Duration::from_secs(2)).await);
    let status = runtime.status().observation;
    assert_eq!(status.queued_bytes, 0);
    assert_eq!(status.pending_requests, 0);
    assert_eq!(status.overflow_jobs, 1);
    assert_eq!(status.panics, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn burst_sse_small_fragments_preserve_usage_timing_and_drain() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    for (complete, invalid) in [(true, false), (false, false), (true, true)] {
        let mock = Mock::new("json");
        let g = ready_gateway(config(&mock)).await;
        let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
        let request = RequestObservation::new(
            runtime.clone(),
            "/chat".into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            1,
            "openai",
        );
        let task = request.mailbox.clone().unwrap();
        let (started, waiting) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        task.submit(0, move || {
            started.send(()).unwrap();
            gate.recv().unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let call = request.begin(
            &http::Method::POST,
            &reqwest::Url::parse(&mock.url).unwrap(),
            "openai",
            true,
            4096,
        );
        call.headers(200);
        call.prefer_existing_decoder();
        assert!(request.defer_usage(
            Arc::new(BuiltinAdapter(WireProtocol::Openai)),
            true,
            1024 * 1024,
            0
        ));
        let mut wire =
            String::from("data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n");
        for _ in 0..256 {
            wire.push_str(&format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
                "x".repeat(64)
            ));
        }
        wire.push_str("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":64,\"completion_tokens\":256,\"completion_tokens_details\":{\"reasoning_tokens\":0}}}\n\ndata: [DONE]\n\n");
        if invalid {
            wire.push_str("data: truncated");
        }
        // Thousands of small fragments, but well below the original byte bound.
        // The old per-fragment jobs exhaust JOBS while this worker is blocked.
        let chunks: Vec<_> = wire
            .as_bytes()
            .chunks(17)
            .map(bytes::Bytes::copy_from_slice)
            .collect();
        assert!(chunks.len() > 1024);
        assert!(request.delegate_transparent_delivery("openai", 1024 * 1024));
        for chunk in chunks {
            call.bytes(&chunk);
            assert!(request.stream_chunk(&chunk, Some(&call), true, 0).is_none());
        }
        let pending = runtime.status().observation;
        assert!(pending.queued_jobs < 1024);
        assert!(pending.queued_bytes < 4 * 1024 * 1024);
        assert_eq!(pending.overflow_jobs, 0);
        call.end(complete);
        request.mark_end();
        let (send, receive) = std::sync::mpsc::channel();
        task.finish(move || {
            let mut report = RequestReport::default();
            request.apply_deferred_usage(&mut report);
            request.finish(&report);
            send.send(report).unwrap();
        });
        // Prove that worker backlog does not become TTFT or source duration.
        tokio::time::sleep(Duration::from_millis(150)).await;
        release.send(()).unwrap();
        let report = receive.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            (report.input_tokens, report.output_tokens),
            (Some(64), Some(256))
        );
        assert_eq!(report.usage_complete, complete && !invalid);
        assert_eq!(report.error, invalid.then_some("invalid_optional_sse"));
        assert!(g.flush_telemetry(Duration::from_secs(3)).await);
        let metrics = mock.metrics();
        assert_eq!(histogram(&metrics, "ttft").0, 1);
        assert!(histogram(&metrics, "ttft").1 < 0.1);
        assert!(histogram(&metrics, "upstream.ttft").1 < 0.1);
        assert!(histogram(&metrics, "upstream.duration").1 < 0.1);
        let status = runtime.status().observation;
        assert_eq!(
            (
                status.queued_bytes,
                status.queued_jobs,
                status.pending_requests,
                status.overflow_jobs,
                status.panics
            ),
            (0, 0, 0, 0, 0)
        );
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn stream_batch_overload_is_bounded_visible_and_terminal_still_drains() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let request = RequestObservation::new(
        runtime.clone(),
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        1,
        "openai",
    );
    let task = request.mailbox.clone().unwrap();
    assert!(request.defer_usage(
        Arc::new(BuiltinAdapter(WireProtocol::Openai)),
        true,
        4096,
        0
    ));
    request.usage_chunk(&bytes::Bytes::from(vec![b'x'; 4 * 1024 * 1024 + 1]));
    assert!(task.overflowed());
    assert_eq!(runtime.status().observation.queued_bytes, 0);
    let (send, receive) = std::sync::mpsc::channel();
    task.finish(move || {
        let mut report = RequestReport::default();
        request.apply_deferred_usage(&mut report);
        request.finish(&report);
        send.send(report).unwrap();
    });
    let report = receive.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(report.error, Some("observation_overflow"));
    assert!(!report.usage_complete);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    let status = runtime.status().observation;
    assert_eq!(status.overflow_jobs, 1);
    assert_eq!(
        (
            status.queued_jobs,
            status.queued_bytes,
            status.pending_requests
        ),
        (0, 0, 0)
    );
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn fused_sse_keeps_transport_batches_not_worker_batches_for_generation_rate() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    for transport_batches in [1, 2] {
        let mock = Mock::new("json");
        let g = ready_gateway(config(&mock)).await;
        let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
        let request = RequestObservation::new(
            runtime.clone(),
            "/chat".into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            1,
            "openai",
        );
        let task = request.mailbox.clone().unwrap();
        let (started, waiting) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        task.submit(0, move || {
            started.send(()).unwrap();
            gate.recv().unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let call = request.begin(
            &http::Method::POST,
            &reqwest::Url::parse(&mock.url).unwrap(),
            "openai",
            true,
            4096,
        );
        call.headers(200);
        call.prefer_existing_decoder();
        request.defer_usage(
            Arc::new(BuiltinAdapter(WireProtocol::Openai)),
            true,
            4096,
            0,
        );
        let content = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        if transport_batches == 1 {
            let bytes = bytes::Bytes::from(content.repeat(2));
            call.bytes(&bytes);
            request.usage_chunk(&bytes);
        } else {
            for _ in 0..2 {
                let bytes = bytes::Bytes::copy_from_slice(content.as_bytes());
                call.bytes(&bytes);
                request.usage_chunk(&bytes);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let usage = bytes::Bytes::from_static(b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":64,\"completion_tokens\":256,\"completion_tokens_details\":{\"reasoning_tokens\":0}}}\n\ndata: [DONE]\n\n");
        call.bytes(&usage);
        request.usage_chunk(&usage);
        call.end(true);
        request.mark_end();
        task.finish(move || {
            let mut report = RequestReport::default();
            request.apply_deferred_usage(&mut report);
            request.finish(&report);
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        release.send(()).unwrap();
        assert!(g.flush_telemetry(Duration::from_secs(3)).await);
        let metrics = mock.metrics();
        let generation = metrics
            .iter()
            .find(|m| m.name == "restai.gateway.upstream.generation.tps_estimate");
        if transport_batches == 1 {
            assert!(generation.is_none());
        } else {
            assert_eq!(histogram(&metrics, "upstream.generation.tps_estimate").0, 1);
            // Worker ran all facts as one burst; source batches are still 5ms apart.
            let tpot = histogram(&metrics, "upstream.generation.tpot_estimate").1;
            assert!(tpot > 0.00001 && tpot < 0.0004, "{tpot}");
        }
        assert_eq!(runtime.status().observation.overflow_jobs, 0);
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn custom_adapter_keeps_per_event_usage_callbacks_without_explicit_opt_in() {
    use crate::protocol::{
        BuiltinAdapter, Completion, GenerateRequest, ProtocolAdapter, StreamDecoder, StreamEncoder,
        WireProtocol,
    };
    struct Custom(Arc<std::sync::atomic::AtomicUsize>);
    impl ProtocolAdapter for Custom {
        fn name(&self) -> &str {
            "openai"
        }
        fn builtin_protocol(&self) -> Option<WireProtocol> {
            Some(WireProtocol::Openai)
        }
        fn decode_request(&self, _: serde_json::Value) -> crate::Result<GenerateRequest> {
            unreachable!()
        }
        fn encode_request(&self, _: &GenerateRequest) -> crate::Result<serde_json::Value> {
            unreachable!()
        }
        fn decode_response(&self, _: serde_json::Value) -> crate::Result<Completion> {
            unreachable!()
        }
        fn encode_response(&self, _: &Completion) -> crate::Result<serde_json::Value> {
            unreachable!()
        }
        fn stream_decoder(&self, _: usize) -> Box<dyn StreamDecoder> {
            unreachable!()
        }
        fn stream_encoder(&self, _: &str, _: bool, _: usize) -> Box<dyn StreamEncoder> {
            unreachable!()
        }
        fn observe_stream_usage(
            &self,
            record: &mut crate::billing::BillingRecord,
            event: &crate::sse::Event,
        ) -> crate::Result<bool> {
            self.0.fetch_add(1, Ordering::SeqCst);
            BuiltinAdapter(WireProtocol::Openai).observe_stream_usage(record, event)
        }
    }
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let adapter = Arc::new(Custom(calls.clone()));
    assert!(!adapter.text_delta_has_no_usage());
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let request = RequestObservation::new(
        runtime.clone(),
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        1,
        "openai",
    );
    let task = request.mailbox.clone().unwrap();
    let call = request.begin(
        &http::Method::POST,
        &reqwest::Url::parse(&mock.url).unwrap(),
        "openai",
        true,
        4096,
    );
    call.headers(200);
    call.prefer_existing_decoder();
    request.defer_usage(adapter, true, 4096, 0);
    let bytes = bytes::Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"different\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":64,\"completion_tokens\":256}}\n\ndata: [DONE]\n\n");
    call.bytes(&bytes);
    request.usage_chunk(&bytes);
    call.end(true);
    request.mark_end();
    let (send, receive) = std::sync::mpsc::channel();
    task.finish(move || {
        let mut report = RequestReport::default();
        request.apply_deferred_usage(&mut report);
        request.finish(&report);
        send.send(report).unwrap();
    });
    let report = receive.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(report.usage_complete);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    assert_eq!(runtime.status().observation.overflow_jobs, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn independent_delivery_keeps_split_output_separate_from_upstream_ttft() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    use http_body_util::BodyExt;
    async fn deliver(request: &RequestObservation, bytes: bytes::Bytes) {
        let output: crate::gateway::engine::body::Output = bytes.into();
        let body = http_body_util::Full::new(output)
            .map_err(|never| match never {})
            .boxed_unsync()
            .into();
        let mut body = observe_body(body, request.clone());
        assert!(body.frame().await.unwrap().is_ok());
    }
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let request = RequestObservation::new(
        runtime.clone(),
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        1,
        "openai",
    );
    let task = request.mailbox.clone().unwrap();
    let (started, waiting) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    task.submit(0, move || {
        started.send(()).unwrap();
        gate.recv().unwrap();
    });
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    let call = request.begin(
        &http::Method::POST,
        &reqwest::Url::parse(&mock.url).unwrap(),
        "openai",
        true,
        4096,
    );
    call.headers(200);
    call.prefer_existing_decoder();
    request.defer_usage(
        Arc::new(BuiltinAdapter(WireProtocol::Openai)),
        true,
        4096,
        0,
    );
    let prefix = bytes::Bytes::from_static(b"data: {\"choices\":[{\"delta\":{");
    call.bytes(&prefix);
    request.usage_chunk(&prefix);
    deliver(&request, prefix).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let upstream = bytes::Bytes::from_static(b"\"content\":\"not delivered\"}}]}\n\n");
    call.bytes(&upstream);
    request.usage_chunk(&upstream);
    // A body that did not delegate must parse the actual output, using its own
    // delivered prefix and never using an upstream-only content event.
    deliver(
        &request,
        bytes::Bytes::from_static(b"\"role\":\"assistant\"}}]}\n\n"),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let actual = bytes::Bytes::from_static(
        b"data: {\"choices\":[{\"delta\":{\"content\":\"visible\"}}]}\n\n",
    );
    call.bytes(&actual);
    request.usage_chunk(&actual);
    deliver(&request, actual).await;
    call.end(true);
    request.mark_end();
    task.finish(move || {
        let mut report = RequestReport::default();
        request.apply_deferred_usage(&mut report);
        request.finish(&report);
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    release.send(()).unwrap();
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    let metrics = mock.metrics();
    let downstream = histogram(&metrics, "ttft").1;
    let upstream = histogram(&metrics, "upstream.ttft").1;
    assert!(
        downstream > upstream + 0.01 && downstream < 0.1,
        "{downstream} {upstream}"
    );
    let status = runtime.status().observation;
    assert_eq!(
        (
            status.overflow_jobs,
            status.pending_requests,
            status.queued_bytes,
            status.panics
        ),
        (0, 0, 0, 0)
    );
}

#[cfg(feature = "protocol-openai")]
#[test]
fn observation_byte_budget_is_explicit_bounded_and_backward_compatible() {
    let mock = Mock::new("json");
    assert_eq!(
        super::super::OtelPerformanceConfig::default().max_pending_bytes_per_lane,
        4 * 1024 * 1024
    );
    for (bytes, valid) in [
        (0, false),
        (65535, false),
        (65536, true),
        (4 * 1024 * 1024, true),
        (16 * 1024 * 1024, true),
        (64 * 1024 * 1024, true),
        (64 * 1024 * 1024 + 1, false),
    ] {
        let mut c = config(&mock);
        c.observability.otel.performance.max_pending_bytes_per_lane = bytes;
        assert_eq!(
            c.validate(&crate::plugin::Registry::builtins()).is_ok(),
            valid,
            "{bytes}"
        );
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn opt_in_stream_credit_wait_preserves_clock_and_reports_only_actual_loss() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    for outcome in ["recovered", "released_before_poll", "timeout", "cancelled"] {
        let mock = Mock::new("json");
        let mut config = config(&mock);
        config.observability.otel.performance.stream_credit_wait_ms = 100;
        let g = ready_gateway(config).await;
        let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
        let request = RequestObservation::new(
            runtime.clone(),
            "/chat".into(),
            &http::Method::POST,
            &http::HeaderMap::new(),
            1,
            "openai",
        );
        let task = request.mailbox.clone().unwrap();
        let call = request.begin(
            &http::Method::POST,
            &reqwest::Url::parse(&mock.url).unwrap(),
            "openai",
            true,
            1024 * 1024,
        );
        call.headers(200);
        call.prefer_existing_decoder();
        request.defer_usage(
            Arc::new(BuiltinAdapter(WireProtocol::Openai)),
            true,
            1024 * 1024,
            0,
        );
        assert!(request.delegate_transparent_delivery("openai", 1024 * 1024));
        let (sent, recv) = std::sync::mpsc::channel();
        task.submit(0, move || sent.send(()).unwrap());
        recv.recv_timeout(Duration::from_secs(2)).unwrap();
        // Wait for the last callback to return its small closure credit.
        tokio::time::timeout(Duration::from_secs(2), async {
            while runtime.status().observation.queued_jobs != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let credit = task.retain(4 * 1024 * 1024).unwrap();
        let data = bytes::Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":64,\"completion_tokens\":256}}\n\ndata: [DONE]\n\n");
        call.bytes(&data);
        let pending = request
            .stream_chunk(
                &data,
                Some(&call),
                true,
                if outcome == "recovered" { 100 } else { 4 },
            )
            .unwrap();
        let before = runtime.status().observation;
        assert_eq!(before.queued_bytes, 4 * 1024 * 1024);
        assert_eq!(before.stream_credit_waits, 1);
        assert_eq!(before.overflow_jobs, 0);
        match outcome {
            "recovered" => {
                let release = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(12)).await;
                    drop(credit);
                });
                pending.retry().await;
                release.await.unwrap();
            }
            "released_before_poll" => {
                // No waiter future has been polled: the retry must observe
                // credit that was returned before it registered a waker.
                drop(credit);
                pending.retry().await;
            }
            "timeout" => {
                pending.retry().await;
                drop(credit);
            }
            _ => {
                drop(pending);
                drop(credit);
            }
        }
        call.end(outcome != "cancelled");
        request.mark_end();
        let (send, receive) = std::sync::mpsc::channel();
        task.finish(move || {
            let mut report = RequestReport::default();
            request.apply_deferred_usage(&mut report);
            request.finish(&report);
            send.send(report).unwrap();
        });
        let report = receive.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            report.usage_complete,
            matches!(outcome, "recovered" | "released_before_poll")
        );
        assert_eq!(
            report.error,
            (outcome == "timeout").then_some("observation_overflow")
        );
        assert!(g.flush_telemetry(Duration::from_secs(3)).await);
        let status = runtime.status().observation;
        let failed = u64::from(outcome == "timeout");
        assert_eq!(
            (
                status.stream_credit_timeouts,
                status.byte_budget_overflows,
                status.overflow_jobs
            ),
            (failed, failed, failed)
        );
        assert_eq!(
            (
                status.pending_requests,
                status.queued_jobs,
                status.queued_bytes
            ),
            (0, 0, 0)
        );
        assert_eq!(status.stream_credit_wait_requests, 1);
        assert_eq!(status.stream_credit_wait_buckets.iter().sum::<u64>(), 1);
        assert_eq!(
            status.stream_credit_wait_max_ns,
            status.stream_credit_wait_total_ns
        );
        let metrics = mock.metrics();
        if matches!(outcome, "recovered" | "released_before_poll") {
            let first = histogram(&metrics, "upstream.ttft").1;
            let delivery = histogram(&metrics, "ttft").1;
            assert!(
                delivery >= first + if outcome == "recovered" { 0.01 } else { 0.0 },
                "producer wait must count only towards downstream TTFT: {first} {delivery}"
            );
            assert_eq!(
                (report.input_tokens, report.output_tokens),
                (Some(64), Some(256))
            );
        } else {
            assert!(!metrics.iter().any(|m| m.name == "restai.gateway.ttft"));
        }
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn reclaim_moves_usage_bytes_and_preserves_credit_until_producer_drop() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    struct Owner(Vec<u8>, std::sync::mpsc::Sender<std::thread::ThreadId>);
    impl AsRef<[u8]> for Owner {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }
    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = self.1.send(std::thread::current().id());
        }
    }
    let mock = Mock::new("json");
    let mut c = config(&mock);
    c.observability.otel.performance.stream_usage_reclaim = true;
    let g = ready_gateway(c).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let request = RequestObservation::new(
        runtime.clone(),
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        1,
        "openai",
    );
    let task = request.mailbox.clone().unwrap();
    let call = request.begin(
        &http::Method::POST,
        &reqwest::Url::parse(&mock.url).unwrap(),
        "openai",
        true,
        4096,
    );
    call.headers(200);
    call.prefer_existing_decoder();
    assert_eq!(
        runtime.status().observation.queued_jobs,
        0,
        "no decoder setup job"
    );
    request.defer_usage(
        Arc::new(BuiltinAdapter(WireProtocol::Openai)),
        true,
        4096,
        0,
    );
    let (first, first_seen) = std::sync::mpsc::channel();
    let (start, start_gate) = std::sync::mpsc::channel();
    task.submit(0, move || {
        first.send(()).unwrap();
        start_gate.recv().unwrap();
    });
    first_seen.recv_timeout(Duration::from_secs(2)).unwrap();
    let (drop_tx, dropped) = std::sync::mpsc::channel();
    let payload = bytes::Bytes::from_owner(Owner(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":100}}\n\ndata: [DONE]\n\n".to_vec(), drop_tx));
    let n = payload.len();
    call.bytes(&payload);
    assert!(
        request
            .stream_chunk(&payload, Some(&call), true, 0)
            .is_none()
    );
    drop(payload);
    let (made, reached) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    task.submit(0, move || {
        made.send(()).unwrap();
        gate.recv().unwrap();
    });
    start.send(()).unwrap();
    reached.recv_timeout(Duration::from_secs(2)).unwrap();
    let before = runtime.status().observation.queued_bytes;
    assert!(dropped.try_recv().is_err());
    task.reap_on_producer();
    assert_eq!(
        dropped.recv_timeout(Duration::from_secs(2)).unwrap(),
        std::thread::current().id()
    );
    let after = runtime.status().observation;
    assert_eq!(before - after.queued_bytes, n);
    assert_eq!(after.stream_reclaimed_on_producer, 1);
    call.end(true);
    let (send, receive) = std::sync::mpsc::channel();
    task.finish(move || {
        let mut report = RequestReport::default();
        request.apply_deferred_usage(&mut report);
        request.finish(&report);
        send.send(report).unwrap();
    });
    release.send(()).unwrap();
    let report = receive.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(
        (report.input_tokens, report.output_tokens),
        (Some(10), Some(100))
    );
    assert!(report.usage_complete);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    assert_eq!(runtime.status().observation.queued_bytes, 0);
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn terminal_sse_keeps_wire_usage_and_trace_and_promotes_if_fragmented() {
    use bytes::Buf as _;
    use http_body_util::BodyExt as _;
    for (kind, cancel) in [
        ("sse_fixed", false),
        ("sse_fixed", true),
        ("sse_fixed_split", false),
        ("sse_fixed_malformed", false),
    ] {
        let mock = Mock::new(kind);
        let mut c = config(&mock);
        c.observability.otel.performance.stream_usage_reclaim = true;
        c.observability.otel.performance.stream_usage_terminal = true;
        let g = ready_gateway(c).await;
        let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
        let request = http::Request::post("/chat")
            .header("content-type", "application/json")
            .header(
                "traceparent",
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            )
            .body(http_body_util::Full::new(bytes::Bytes::from_static(
                br#"{"model":"test","messages":[{"role":"user","content":"hello"}],"stream":true}"#,
            )))
            .unwrap();
        let response = g.clone().handle(request, None).await.unwrap();
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        let mut actual = Vec::new();
        while let Some(frame) = body.frame().await {
            let mut data = frame.unwrap().into_data().ok().expect("SSE data frame");
            while data.has_remaining() {
                let bytes = data.chunk();
                actual.extend_from_slice(bytes);
                let n = bytes.len();
                data.advance(n);
            }
            // Complete one-frame observation carries only retained bytes;
            // no separate usage job can run before the request's terminal.
            if kind != "sse_fixed_split" {
                let live = runtime.status().observation;
                assert_eq!(live.queued_jobs, 0);
                assert_eq!(live.stream_terminal_reports, 0);
                assert_eq!(live.queued_bytes, actual.len());
            }
            if cancel {
                break;
            }
        }
        drop(body);
        let expected = if kind == "sse_fixed_malformed" {
            &FIXED_SSE[..FIXED_SSE.len() - 2]
        } else {
            FIXED_SSE
        };
        assert_eq!(actual, expected, "{kind}");
        assert!(g.flush_telemetry(Duration::from_secs(3)).await);
        let status = runtime.status().observation;
        assert_eq!(
            status.stream_terminal_reports,
            u64::from(kind != "sse_fixed_split")
        );
        assert_eq!(
            (
                status.pending_requests,
                status.queued_bytes,
                status.queued_jobs,
                status.overflow_jobs,
                status.panics
            ),
            (0, 0, 0, 0, 0)
        );
        let metrics = mock.metrics();
        assert_eq!(histogram(&metrics, "ttft").0, 1);
        assert_eq!(histogram(&metrics, "upstream.ttft").0, 1);
        if !cancel && kind != "sse_fixed_malformed" {
            let (n, tps) = histogram(&metrics, "request.output.tps");
            assert_eq!(n, 1);
            assert!((tps * histogram(&metrics, "request.duration").1 - 100.).abs() < 0.01);
        } else {
            assert!(
                !metrics
                    .iter()
                    .any(|m| m.name == "restai.gateway.request.output.tps")
            );
        }
        let spans = mock.spans();
        let server = spans.iter().find(|s| s.kind == 2).unwrap();
        let client = spans.iter().find(|s| s.kind == 3).unwrap();
        assert_eq!(server.span_id, client.parent_span_id);
        assert_eq!(server.trace_id, client.trace_id);
    }
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn terminal_sse_credit_refusal_is_speculative_and_returns_bytes_on_drop() {
    use crate::protocol::{BuiltinAdapter, WireProtocol};
    let mock = Mock::new("json");
    let g = ready_gateway(config(&mock)).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let mut owned = OwnedRequest::new(
        runtime.clone(),
        "/chat".into(),
        &http::Method::POST,
        &http::HeaderMap::new(),
        1,
        "openai",
        (Instant::now(), std::time::SystemTime::now()),
    );
    owned.begin(
        &http::Method::POST,
        &reqwest::Url::parse(&mock.url).unwrap(),
        "openai",
    );
    owned.headers(200);
    owned.mark_stream();
    let full = owned.ticket.retain(4 * 1024 * 1024).unwrap();
    let data = bytes::Bytes::from_static(FIXED_SSE);
    let adapter = Arc::new(BuiltinAdapter(WireProtocol::Openai));
    assert!(!owned.capture_sse(
        adapter.clone(),
        &data,
        data.len(),
        Instant::now(),
        1024 * 1024
    ));
    let s = runtime.status().observation;
    assert_eq!(
        (s.overflow_jobs, s.byte_budget_overflows, s.queued_jobs),
        (0, 0, 0)
    );
    drop(full);
    assert!(owned.capture_sse(adapter, &data, data.len(), Instant::now(), 1024 * 1024));
    assert_eq!(runtime.status().observation.queued_bytes, data.len());
    drop(owned);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    let s = runtime.status().observation;
    assert_eq!(
        (
            s.queued_bytes,
            s.queued_jobs,
            s.pending_requests,
            s.overflow_jobs
        ),
        (0, 0, 0, 0)
    );
}

#[cfg(feature = "protocol-openai")]
#[tokio::test(flavor = "current_thread")]
async fn terminal_eligible_sse_waits_past_lifetime_and_drains_on_cancel() {
    use bytes::Buf as _;
    use http_body_util::BodyExt as _;
    let mock = Mock::new("sse_fixed_stalled");
    let mut c = config(&mock);
    c.max_stream_secs = 1;
    c.observability.otel.performance.stream_usage_terminal = true;
    let g = ready_gateway(c).await;
    let runtime = g.resources.otel.runtime.lock().unwrap().upgrade().unwrap();
    let request = http::Request::post("/chat")
        .header("content-type", "application/json")
        .body(http_body_util::Full::new(bytes::Bytes::from_static(
            br#"{"model":"test","messages":[{"role":"user","content":"hello"}],"stream":true}"#,
        )))
        .unwrap();
    let response = g.clone().handle(request, None).await.unwrap();
    let mut body = response.into_body();
    let frame = body.frame().await.unwrap().unwrap();
    let mut data = frame.into_data().ok().unwrap();
    assert_eq!(data.copy_to_bytes(data.remaining()), FIXED_SSE[..20]);
    // Only the downstream reader cancels the stalled stream.
    assert!(
        tokio::time::timeout(Duration::from_millis(1200), body.frame())
            .await
            .is_err()
    );
    drop(body);
    assert!(g.flush_telemetry(Duration::from_secs(3)).await);
    let s = runtime.status().observation;
    assert_eq!(
        (
            s.pending_requests,
            s.queued_bytes,
            s.stream_terminal_reports,
            s.overflow_jobs,
            s.panics
        ),
        (0, 0, 0, 0, 0)
    );
    assert!(
        !mock
            .metrics()
            .iter()
            .any(|m| m.name == "restai.gateway.request.output.tps")
    );
}
