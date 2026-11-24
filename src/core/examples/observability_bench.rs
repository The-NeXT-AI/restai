//! Synthetic current-thread embed + loopback-upstream A/B; not an HTTP SLO.
//! No custom allocator, no real model, no downstream TCP/TLS. Concurrency defaults to 1.
//! Run: cargo run --release --locked --offline --no-default-features \
//!      --features protocol-openai,otel --example observability_bench -- 1500 3
//! Filter with RESTAI_BENCH_MODES=off,usage,otel_generation (same binary).
#[cfg(feature = "protocol-openai")]
#[path = "support/observability_order.rs"]
mod order;
#[cfg(feature = "protocol-openai")]
#[path = "support/observability_resources.rs"]
mod resources;
#[cfg(feature = "protocol-openai")]
mod bench {
    use super::{order, resources};
    use bytes::{Buf, Bytes};
    use futures_util::StreamExt;
    use http::{Request, Response};
    use http_body_util::{BodyExt, Full};
    use restai_gateway_runtime::{
        AuthPolicy, EmbeddedGateway, GatewayConfig, Route,
        logging::{LogOutput, LogTarget},
        plugin::Registry,
        telemetry::TtftMode,
    };
    use serde_json::json;
    use std::{
        convert::Infallible,
        fs::{self, OpenOptions},
        io::Write,
        net::TcpListener,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };
    const MODES: &[&str] = &[
        "off",
        "error_only",
        "access_json",
        "logs",
        "report_only",
        "report_usage",
        "basic",
        "usage",
        "otel_metrics",
        "otel_metrics_usage",
        "otel_trace0",
        "otel_trace10",
        "otel_trace100",
        "otel_off",
        "otel_existing",
        "otel_observe",
        "otel_generation",
        "otel_generation_logs",
        "otel_generation_report",
        "all",
    ];
    struct Server {
        url: String,
        stop: Arc<AtomicBool>,
        exports: Arc<AtomicU64>,
        thread: Option<std::thread::JoinHandle<()>>,
        tid: u32,
    }
    impl Server {
        fn new(cpu: Option<usize>, name: &str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let exports = Arc::new(AtomicU64::new(0));
            let count = exports.clone();
            let gap_ms = env_usize("RESTAI_BENCH_SSE_GAP_MS", 0) as u64;
            let collector_delay = env_usize("RESTAI_BENCH_COLLECTOR_DELAY_MS", 0) as u64;
            let collector_status = env_usize("RESTAI_BENCH_COLLECTOR_STATUS", 200) as u16;
            let (ready, waiting) = std::sync::mpsc::sync_channel(1);
            let thread = std::thread::Builder::new().name(name.into()).spawn(move || {
                if let Some(cpu) = cpu { resources::set_affinity(0, &[cpu]); }
                ready.send(resources::current_tid()).unwrap();
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    let response = Bytes::from(serde_json::to_vec(&json!({
                        "id":"bench", "object":"chat.completion", "model":"bench",
                        "choices":[{"index":0,"message":{"role":"assistant","content":"x".repeat(256)},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":64,"completion_tokens":256,"total_tokens":320}
                    })).unwrap());
                    let mut sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n".to_owned();
                    for _ in 0..256 {
                        sse.push_str(&format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":null}}]}}\n\n", "x".repeat(64)));
                    }
                    sse.push_str("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":64,\"completion_tokens\":256,\"total_tokens\":320,\"completion_tokens_details\":{\"reasoning_tokens\":0}}}\n\ndata: [DONE]\n\n");
                    let sse = Bytes::from(sse);
                    let mut tasks = tokio::task::JoinSet::new();
                    while !stopped.load(Ordering::Relaxed) {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(2)) => {},
                            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                            accepted = listener.accept() => {
                                let (socket, _) = accepted.unwrap();
                                socket.set_nodelay(true).unwrap();
                                let response = response.clone();
                                let sse = sse.clone();
                                let count = count.clone();
                                tasks.spawn(async move {
                                    let service = hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
                                        let response = response.clone();
                                        let sse = sse.clone();
                                        let count = count.clone();
                                        async move {
                                            let path = request.uri().path().to_owned();
                                            let input = request.into_body().collect().await.unwrap().to_bytes();
                                            let (status, content_type, output) = if path.starts_with("/v1/") {
                                                count.fetch_add(1, Ordering::Relaxed);
                                                if collector_delay > 0 { tokio::time::sleep(Duration::from_millis(collector_delay)).await; }
                                                // Empty protobuf is a valid all-success OTLP response.
                                                (collector_status, "application/x-protobuf", Bytes::new())
                                            } else if serde_json::from_slice::<serde_json::Value>(&input).unwrap()["stream"] == true {
                                                (200, "text/event-stream", sse)
                                            } else {
                                                (200, "application/json", response)
                                            };
                                            let paced = gap_ms > 0 && content_type == "text/event-stream";
                                            let body = if paced {
                                                // Eight complete events per paced transport chunk, keeping the
                                                // exact same event bytes/count as the burst case.
                                                let chunks: Vec<Bytes> = output.split_inclusive(|b| *b == b'\n')
                                                    .collect::<Vec<_>>().chunks(16)
                                                    .map(|lines| Bytes::from(lines.concat())).collect();
                                                let stream = futures_util::stream::unfold(chunks.into_iter(), move |mut chunks| async move {
                                                    let chunk = chunks.next()?;
                                                    tokio::time::sleep(Duration::from_millis(gap_ms)).await;
                                                    Some((Ok::<_, Infallible>(chunk), chunks))
                                                });
                                                http_body_util::Either::Right(http_body_util::StreamBody::new(stream.map(|item| item.map(hyper::body::Frame::data))))
                                            } else { http_body_util::Either::Left(Full::new(output)) };
                                            Ok::<_, Infallible>(Response::builder().status(status).header("content-type", content_type).body(body).unwrap())
                                        }
                                    });
                                    let _ = hyper::server::conn::http1::Builder::new()
                                        .serve_connection(hyper_util::rt::TokioIo::new(socket), service).await;
                                });
                            }
                        }
                    }
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                });
            });
            let thread = thread.unwrap();
            let tid = waiting.recv().unwrap();
            Self {
                tid,
                url,
                stop,
                exports,
                thread: Some(thread),
            }
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.thread.take().unwrap().join().unwrap();
        }
    }
    fn output(directory: &Path, file: &str) -> LogOutput {
        LogOutput {
            queue_capacity: env_usize("RESTAI_BENCH_LOG_CAPACITY", 4096),
            flush_interval_ms: 100,
            targets: vec![LogTarget::File {
                path: directory.join(file),
                max_bytes: 1024 * 1024 * 1024,
                interval_secs: 0,
                keep: 0,
            }],
        }
    }
    fn config(mode: &str, server: &Server, directory: &Path) -> GatewayConfig {
        let mut config = GatewayConfig {
            routes: vec![Route {
                path: "/chat".into(),
                client_protocol: "openai".into(),
                upstream_protocol: "openai".into(),
                upstream_url: format!("{}/infer", server.url),
                upstream_model: Some("bench".into()),
                api_key_env: None,
                byok: false,
                portal_models: false,
                stream: None,
                filters: vec![],
            }],
            ..Default::default()
        };
        if matches!(mode, "error_only" | "logs" | "otel_generation_logs" | "all") {
            config.logging.error.enabled = true;
            config.logging.error.output = output(directory, "error.jsonl");
        }
        if matches!(
            mode,
            "access_json" | "logs" | "otel_generation_logs" | "all"
        ) {
            config.logging.access.enabled = true;
            config.logging.access.output = output(directory, "access.jsonl");
        }
        let observation = &mut config.observability;
        observation.report_capacity = env_usize("RESTAI_BENCH_REPORT_CAPACITY", 4096);
        observation.enabled = !matches!(mode, "off" | "error_only" | "access_json" | "logs");
        observation.usage = matches!(
            mode,
            "usage"
                | "report_usage"
                | "otel_generation_logs"
                | "otel_generation_report"
                | "otel_metrics_usage"
                | "otel_off"
                | "otel_existing"
                | "otel_observe"
                | "otel_generation"
                | "all"
        );
        if mode.starts_with("otel_") || mode == "all" {
            observation.otel.enabled = true;
            observation.otel.performance.worker_terminal_poll =
                env_usize("RESTAI_BENCH_OBSERVATION_TERMINAL_POLL", 0) == 1;
            observation.otel.performance.worker_event_wake =
                env_usize("RESTAI_BENCH_OBSERVATION_EVENT_WAKE", 0) == 1;
            observation.otel.performance.stream_usage_terminal =
                env_usize("RESTAI_BENCH_STREAM_USAGE_TERMINAL", 0) == 1;
            observation.otel.performance.stream_usage_reclaim =
                env_usize("RESTAI_BENCH_STREAM_USAGE_RECLAIM", 0) == 1;
            observation.otel.performance.stream_credit_wait_ms =
                env_usize("RESTAI_BENCH_STREAM_CREDIT_WAIT_MS", 0) as u64;
            observation.otel.performance.max_pending_bytes_per_lane =
                env_usize("RESTAI_BENCH_OBSERVATION_BYTES_PER_LANE", 4 * 1024 * 1024);
            observation.otel.endpoint = Some(server.url.clone());
            observation.otel.metrics.export_interval_ms =
                std::env::var("RESTAI_BENCH_METRIC_INTERVAL_MS")
                    .ok()
                    .map(|s| s.parse().unwrap());
            observation.otel.traces.sample_ratio = Some(match mode {
                "otel_trace0" => 0.,
                "otel_trace100" => 1.,
                _ => 0.1,
            });
            observation.otel.traces.enabled =
                !matches!(mode, "otel_metrics" | "otel_metrics_usage");
            observation.trace_context = observation.otel.traces.enabled;
            observation.otel.metrics.enabled = !mode.starts_with("otel_trace");
            observation.otel.performance.ttft_mode = match mode {
                "otel_existing" => TtftMode::ExistingDecoder,
                "otel_observe"
                | "otel_generation"
                | "otel_generation_logs"
                | "otel_generation_report"
                | "all" => TtftMode::ObserveStream,
                _ => TtftMode::Off,
            };
            observation.otel.performance.generation_rates = matches!(
                mode,
                "otel_generation" | "otel_generation_logs" | "otel_generation_report" | "all"
            );
        }
        if matches!(
            mode,
            "report_only" | "report_usage" | "otel_generation_report" | "all"
        ) {
            observation.report_file = Some(directory.join("reports.jsonl"));
        }
        config
    }
    async fn invoke(gateway: &EmbeddedGateway, kind: &str) -> usize {
        let (path, input, status) = match kind {
            "reject" => ("/missing", Bytes::new(), 404),
            "json" => ("/chat", Bytes::from_static(br#"{"model":"bench","messages":[{"role":"user","content":"hello"}],"stream":false}"#), 200),
            "sse256" => ("/chat", Bytes::from_static(br#"{"model":"bench","messages":[{"role":"user","content":"hello"}],"stream":true}"#), 200),
            _ => unreachable!(),
        };
        let request = Request::post(path)
            .header("content-type", "application/json")
            .body(Full::new(input))
            .unwrap();
        let response = gateway.handle(request).await;
        assert_eq!(response.status(), status);
        let mut body = response.into_body();
        let mut size = 0;
        while let Some(frame) = body.frame().await {
            if let Ok(mut data) = frame.unwrap().into_data() {
                let remaining = data.remaining();
                size += remaining;
                // GatewayData carries the fixed-length request lifecycle.
                // Counting and dropping a non-consumed Buf is cancellation,
                // not successful consumption by an HTTP writer.
                data.advance(remaining);
            }
        }
        assert!(size > 0);
        size
    }
    fn dropped_logs(metrics: &str) -> u64 {
        metrics
            .lines()
            .filter(|line| line.starts_with("restai_log_sink_dropped_total"))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }
    fn env_usize(name: &str, default: usize) -> usize {
        std::env::var(name)
            .ok()
            .map(|v| v.parse().unwrap())
            .unwrap_or(default)
    }
    pub fn main() {
        let args: Vec<_> = std::env::args().collect();
        let samples = args
            .get(1)
            .map(|s| s.parse::<usize>().unwrap())
            .unwrap_or(1500)
            .max(100);
        let rounds = args
            .get(2)
            .map(|s| s.parse::<usize>().unwrap())
            .unwrap_or(3)
            .max(1);
        let concurrency = env_usize("RESTAI_BENCH_CONCURRENCY", 1).clamp(1, 4096);
        let warmup = env_usize("RESTAI_BENCH_WARMUP_REQUESTS", 50).clamp(1, 100_000);
        let duration = std::env::var("RESTAI_BENCH_DURATION_SECS").ok().map(|v| {
            let seconds: f64 = v.parse().expect("duration seconds");
            assert!(seconds.is_finite() && (1.0..=60.0).contains(&seconds));
            Duration::from_secs_f64(seconds)
        });
        let kinds: Vec<_> = ["reject", "json", "sse256"]
            .into_iter()
            .filter(|kind| {
                std::env::var("RESTAI_BENCH_KINDS")
                    .ok()
                    .is_none_or(|f| f.split(',').any(|k| k == *kind))
            })
            .collect();
        assert!(!kinds.is_empty());
        let directory = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "observability-perf-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
            ));
        fs::create_dir_all(&directory).unwrap();
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(directory.join("results.jsonl"))
            .unwrap();
        let filter = std::env::var("RESTAI_BENCH_MODES").ok();
        let modes: Vec<_> = MODES
            .iter()
            .copied()
            .filter(|mode| {
                (cfg!(feature = "otel") || !(mode.starts_with("otel_") || *mode == "all"))
                    && filter
                        .as_ref()
                        .is_none_or(|f| f.split(',').any(|m| m == *mode))
            })
            .collect();
        assert!(!modes.is_empty());
        let order_offset = env_usize("RESTAI_BENCH_ORDER_OFFSET", 0) % modes.len();
        let order_reverse = match std::env::var("RESTAI_BENCH_ORDER_REVERSE").as_deref() {
            Ok("1") => true,
            Ok("0") | Err(_) => false,
            _ => panic!("RESTAI_BENCH_ORDER_REVERSE must be 0 or 1"),
        };
        eprintln!(
            "results={} otel_feature={} samples={} rounds={}",
            directory.display(),
            cfg!(feature = "otel"),
            samples,
            rounds
        );
        let placement = resources::Placement::from_environment();
        if let Some(p) = &placement {
            p.bootstrap();
        }
        let server = Server::new(placement.as_ref().map(|_| 3), "bench-upstream");
        // Dedicated mock prevents telemetry HTTP from serializing upstream work.
        let collector = placement
            .as_ref()
            .map(|_| Server::new(Some(2), "bench-collector"));
        let collector = collector.as_ref().unwrap_or(&server);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for round in 0..rounds {
            // Unit stride covers every starting position, even when mode count
            // shares a factor with five. Explicit mirror order is independently audited.
            for (order_index, index) in
                order::indices(modes.len(), round, order_offset, order_reverse)
                    .into_iter()
                    .enumerate()
            {
                let mode = modes[index];
                let case_dir = directory.join(format!("{round}-{mode}"));
                fs::create_dir(&case_dir).unwrap();
                if let Some(p) = &placement {
                    p.bootstrap();
                }
                let mut case_config = config(mode, &server, &case_dir);
                if case_config.observability.otel.enabled {
                    case_config.observability.otel.endpoint = Some(collector.url.clone());
                }
                let gateway = runtime
                    .block_on(
                        EmbeddedGateway::builder(case_config)
                            .registry(Registry::builtins())
                            .auth(AuthPolicy::HostManaged)
                            .build(),
                    )
                    .unwrap();
                let mut expected = 0;
                let mut expected_errors = 0;
                for &kind in &kinds {
                    let count = if kind == "sse256" {
                        (samples / 5).max(100)
                    } else {
                        samples
                    };
                    if let Some(p) = &placement {
                        p.apply(server.tid, collector.tid);
                    }
                    for _ in 0..warmup {
                        std::hint::black_box(runtime.block_on(invoke(&gateway, kind)));
                    }
                    let affinity = placement
                        .as_ref()
                        .map(|p| p.apply(server.tid, collector.tid));
                    #[cfg(feature = "otel")]
                    let observation_before = gateway.control().status().otel.map(|s| s.observation);
                    let monitor = placement.as_ref().map(|p| {
                        let control = gateway.control();
                        p.monitor(server.tid, collector.tid, move || {
                            let status = control.status();
                            #[cfg(feature = "otel")]
                            let otel = serde_json::to_value(status.otel).unwrap();
                            #[cfg(not(feature = "otel"))]
                            let otel = serde_json::Value::Null;
                            json!({"otel":otel,"reporter":status.telemetry_exporter})
                        })
                    });
                    let cpu_before = placement.as_ref().map(|_| resources::CpuSample::capture());
                    let mut times = Vec::with_capacity(count);
                    let front_before = placement.as_ref().map(|_| resources::front_cpu_ns());
                    let started = Instant::now();
                    if let Some(duration) = duration {
                        let until = started + duration;
                        if concurrency == 1 {
                            while Instant::now() < until {
                                let before = Instant::now();
                                std::hint::black_box(runtime.block_on(invoke(&gateway, kind)));
                                times.push(before.elapsed().as_nanos() as u64);
                            }
                        } else {
                            times = runtime.block_on(
                                futures_util::stream::repeat_with(|| ())
                                    .take_while(|_| {
                                        futures_util::future::ready(Instant::now() < until)
                                    })
                                    .map(|_| async {
                                        let before = Instant::now();
                                        std::hint::black_box(invoke(&gateway, kind).await);
                                        before.elapsed().as_nanos() as u64
                                    })
                                    .buffer_unordered(concurrency)
                                    .collect(),
                            );
                        }
                    } else if concurrency == 1 {
                        for _ in 0..count {
                            let before = Instant::now();
                            std::hint::black_box(runtime.block_on(invoke(&gateway, kind)));
                            times.push(before.elapsed().as_nanos() as u64);
                        }
                    } else {
                        times = runtime.block_on(
                            futures_util::stream::iter(0..count)
                                .map(|_| async {
                                    let before = Instant::now();
                                    std::hint::black_box(invoke(&gateway, kind).await);
                                    before.elapsed().as_nanos() as u64
                                })
                                .buffer_unordered(concurrency)
                                .collect(),
                        );
                    }
                    let elapsed = started.elapsed().as_secs_f64();
                    let foreground_ns =
                        front_before.map(|before| resources::front_cpu_ns() - before);
                    let cpu_after = placement.as_ref().map(|_| resources::CpuSample::capture());
                    let count = times.len();
                    assert!(count > 0);
                    expected += count + warmup;
                    if kind == "reject" {
                        expected_errors += count + warmup;
                    }
                    let resources = cpu_before.zip(cpu_after).map(|(before, after)| {
                        before.report(
                            after,
                            foreground_ns.unwrap(),
                            count,
                            elapsed,
                            server.tid,
                            collector.tid,
                        )
                    });
                    let monitoring = monitor.map(|m| m.finish());
                    #[cfg(feature = "otel")]
                    let observation_after = gateway.control().status().otel.map(|s| s.observation);
                    #[cfg(not(feature = "otel"))]
                    let (observation_before, observation_after) =
                        (serde_json::Value::Null, serde_json::Value::Null);
                    times.sort_unstable();
                    let result = json!({"round":round,"mode":mode,"kind":kind,"otel_feature":cfg!(feature="otel"),
                        "requests":count,"concurrency":concurrency,"elapsed_secs":elapsed,
                        "mode_order_offset":order_offset,"mode_order_reverse":order_reverse,
                        "mode_order_index":order_index,"mode_count":modes.len(),
                        "sse_gap_ms":env_usize("RESTAI_BENCH_SSE_GAP_MS",0),
                        "metric_interval_ms":std::env::var("RESTAI_BENCH_METRIC_INTERVAL_MS").ok(),
                        "worker_terminal_poll":env_usize("RESTAI_BENCH_OBSERVATION_TERMINAL_POLL",0)==1,
                        "worker_event_wake":env_usize("RESTAI_BENCH_OBSERVATION_EVENT_WAKE",0)==1,
                        "stream_usage_terminal":env_usize("RESTAI_BENCH_STREAM_USAGE_TERMINAL",0)==1,
                        "stream_usage_reclaim":env_usize("RESTAI_BENCH_STREAM_USAGE_RECLAIM",0)==1,
                        "stream_credit_wait_ms":env_usize("RESTAI_BENCH_STREAM_CREDIT_WAIT_MS",0),
                        "observation_bytes_per_lane":env_usize("RESTAI_BENCH_OBSERVATION_BYTES_PER_LANE",4*1024*1024),
                        "mean_us":elapsed*1e6/count as f64,"p50_us":times[count/2] as f64/1e3,
                        "p99_us":times[(count*99/100).min(count-1)] as f64/1e3,
                        "closed_loop_ops_s":count as f64/elapsed,
                        "affinity":affinity,"resources":resources,"monitoring":monitoring,
                        "observation_before":observation_before,"observation_after":observation_after,
                        "warmup_requests":warmup,"requested_duration_secs":duration.map(|d|d.as_secs_f64())});
                    println!("{result}");
                    writeln!(file, "{result}").unwrap();
                }
                // Snapshot while this generation is still attached: after shutdown,
                // control.metrics() intentionally no longer includes the retired log sinks.
                let status_before_shutdown = {
                    let status = gateway.control().status();
                    #[cfg(feature = "otel")]
                    let otel = serde_json::to_value(status.otel).unwrap();
                    #[cfg(not(feature = "otel"))]
                    let otel = serde_json::Value::Null;
                    json!({"otel":otel,"reporter":status.telemetry_exporter})
                };
                let log_dropped = dropped_logs(&gateway.control().metrics());
                let started = Instant::now();
                let shutdown = runtime.block_on(gateway.control().shutdown(Duration::from_secs(5)));
                let shutdown_ms = started.elapsed().as_secs_f64() * 1e3;
                #[cfg(feature = "otel")]
                let otel = serde_json::to_value(&shutdown.status.otel).unwrap();
                #[cfg(not(feature = "otel"))]
                let otel = serde_json::Value::Null;
                let lines = |name| {
                    fs::read_to_string(case_dir.join(name))
                        .ok()
                        .map(|s| s.lines().count())
                };
                let report_audit =
                    fs::File::open(case_dir.join("reports.jsonl"))
                        .ok()
                        .map(|file| {
                            use std::io::BufRead;
                            let mut completed = 0usize;
                            let mut cancelled = 0usize;
                            let mut failed = 0usize;
                            let mut usage_complete = 0usize;
                            let mut observation_errors = 0usize;
                            let mut input_tokens = 0u64;
                            let mut output_tokens = 0u64;
                            for line in std::io::BufReader::new(file).lines() {
                                let report: serde_json::Value =
                                    serde_json::from_str(&line.unwrap()).unwrap();
                                match report["phase"].as_str().unwrap() {
                                    "completed" => completed += 1,
                                    "cancelled" => cancelled += 1,
                                    "failed" => failed += 1,
                                    other => panic!("unexpected report phase: {other}"),
                                }
                                usage_complete += usize::from(report["usage_complete"] == true);
                                observation_errors +=
                                    usize::from(report["error"].as_str().is_some_and(|e| {
                                        e.starts_with("invalid_optional")
                                            || e.starts_with("observation_")
                                    }));
                                input_tokens += report["input_tokens"].as_u64().unwrap_or(0);
                                output_tokens += report["output_tokens"].as_u64().unwrap_or(0);
                            }
                            json!({"completed":completed,"cancelled":cancelled,"failed":failed,
                        "usage_complete":usage_complete,"observation_errors":observation_errors,
                        "input_tokens":input_tokens,"output_tokens":output_tokens})
                        });
                let result = json!({"round":round,"mode":mode,"kind":"drain","shutdown_ms":shutdown_ms,
                    "report_audit":report_audit,
                    "fully_drained":shutdown.fully_drained,"log_dropped":log_dropped,
                    "status_before_shutdown":status_before_shutdown,
                    "access_lines":lines("access.jsonl"),"error_lines":lines("error.jsonl"),
                    "report_lines":lines("reports.jsonl"),"expected_all_lines":expected,
                    "expected_error_lines":expected_errors,"otel":otel,
                    "reporter":shutdown.status.telemetry_exporter,"collector_batches":collector.exports.load(Ordering::Relaxed)});
                println!("{result}");
                writeln!(file, "{result}").unwrap();
                file.flush().unwrap();
                drop(gateway);
            }
        }
    }
}
#[cfg(feature = "protocol-openai")]
fn main() {
    bench::main();
}
#[cfg(not(feature = "protocol-openai"))]
fn main() {
    eprintln!("enable protocol-openai to run this benchmark");
}
