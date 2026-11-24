//! Instance-owned OTel SDK. No global providers, subscribers or propagators.
mod aggregate;
pub(crate) mod deferred;
mod export;
mod identity;
mod performance;
#[cfg(test)]
mod tests;
use super::{OtelConfig, RequestReport};
use crate::{Error, Result};
use export::{BudgetedProcessor, MetricExporter, Stats, TraceExporter, Transport};
use opentelemetry::{KeyValue, metrics::MeterProvider as _, trace::TracerProvider as _};
use opentelemetry_sdk::{
    Resource,
    metrics::{PeriodicReader, SdkMeterProvider, Stream},
    trace::{BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracer, SdkTracerProvider},
};
pub(crate) use performance::{
    Attempt, OwnedRequest, RequestObservation, hold_report, observe_body,
};
use serde::Serialize;
use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize)]
pub struct OtelSignalStatus {
    pub enabled: bool,
    pub export_attempts: u64,
    pub successful_batches: u64,
    pub failed_batches: u64,
    pub rejected_items: u64,
    pub last_success_unix_secs: u64,
}
#[derive(Debug, Clone, Serialize)]
pub struct OtelStatus {
    pub observation: deferred::DeferredStatus,
    pub pending_spans: usize,
    pub dropped_spans: u64,
    pub closed: bool,
    pub shutdown_complete: bool,
    pub traces: OtelSignalStatus,
    pub metrics: OtelSignalStatus,
}
#[derive(Default)]
pub(crate) struct State {
    runtime: Mutex<Weak<Runtime>>,
    committed: Mutex<Option<Arc<Runtime>>>,
}
impl State {
    pub fn prepare(
        &self,
        config: &OtelConfig,
        secrets: &crate::config::secrets::ResolvedSecrets,
        native: Arc<super::Metrics>,
    ) -> Result<Option<Arc<Runtime>>> {
        let mut slot = self
            .runtime
            .lock()
            .map_err(|_| Error::Config("OTel state poisoned".into()))?;
        if let Some(old) = slot.upgrade() {
            if old.original != *config {
                return Err(Error::Config(
                    "OTel configuration changes require a new instance".into(),
                ));
            }
            return Ok(Some(old.clone()));
        }
        if !config.enabled {
            return Ok(None);
        }
        let resolved = config.resolved()?;
        // A blocking reqwest client must be constructed/dropped outside Tokio.
        let secrets = config
            .headers
            .values()
            .map(|r| Ok((r.clone(), secrets.get(r)?)))
            .collect::<Result<Vec<_>>>()?;
        let original = config.clone();
        let runtime = std::thread::Builder::new()
            .name("restai-otel-init".into())
            .spawn(move || {
                Runtime::new(
                    original,
                    resolved,
                    crate::config::secrets::ResolvedSecrets::from_entries(secrets),
                    native,
                )
            })
            .map_err(|_| Error::Config("cannot start OTel initializer".into()))?
            .join()
            .map_err(|_| Error::Config("OTel initializer failed".into()))??;
        *slot = Arc::downgrade(&runtime);
        Ok(Some(runtime))
    }
    pub fn commit(&self, runtime: &Arc<Runtime>) {
        runtime.stats.active.store(true, SeqCst);
        let mut slot = self.committed.lock().expect("OTel commit");
        if slot.is_none() {
            *slot = Some(runtime.clone());
        }
    }
    pub fn status(&self) -> Option<OtelStatus> {
        self.runtime.lock().ok()?.upgrade().map(|r| r.status())
    }
    pub fn render(&self) -> String {
        let Some(s) = self.status() else {
            return String::new();
        };
        let mut out = format!(
            "restai_otel_pending_spans {}\nrestai_otel_dropped_spans_total {}\nrestai_otel_export_failed_total{{signal=\"traces\"}} {}\nrestai_otel_export_failed_total{{signal=\"metrics\"}} {}\nrestai_otel_rejected_total{{signal=\"traces\"}} {}\nrestai_otel_rejected_total{{signal=\"metrics\"}} {}\n",
            s.pending_spans,
            s.dropped_spans,
            s.traces.failed_batches,
            s.metrics.failed_batches,
            s.traces.rejected_items,
            s.metrics.rejected_items
        );
        use std::fmt::Write;
        let _ = writeln!(
            out,
            "restai_otel_observation_pending {}\nrestai_otel_observation_queued_bytes {}\nrestai_otel_observation_overflow_jobs_total {}\nrestai_otel_observation_rejected_requests_total {}\nrestai_otel_observation_panics_total {}",
            s.observation.pending_requests,
            s.observation.queued_bytes,
            s.observation.overflow_jobs,
            s.observation.rejected_requests,
            s.observation.panics
        );
        out
    }
}
pub(crate) struct Runtime {
    original: OtelConfig,
    pub config: OtelConfig,
    pub tracer: Option<SdkTracer>,
    pub(super) instruments: Option<Instruments>,
    providers: Mutex<Option<(Option<SdkTracerProvider>, Option<SdkMeterProvider>)>>,
    stats: Arc<Stats>,
    stopping: AtomicBool,
    deferred: deferred::Worker,
}
impl Runtime {
    fn new(
        original: OtelConfig,
        config: OtelConfig,
        secrets: crate::config::secrets::ResolvedSecrets,
        native: Arc<super::Metrics>,
    ) -> Result<Arc<Self>> {
        use ring::rand::SecureRandom;
        let mut id = [0u8; 16];
        ring::rand::SystemRandom::new()
            .fill(&mut id)
            .map_err(|_| Error::Config("cannot create OTel instance identity".into()))?;
        let instance = id.iter().map(|v| format!("{v:02x}")).collect::<String>();
        let resource = Resource::builder_empty()
            .with_attributes([
                KeyValue::new(
                    "service.name",
                    config
                        .service_name
                        .clone()
                        .unwrap_or_else(|| "restai-gateway".into()),
                ),
                KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
                KeyValue::new("service.instance.id", instance),
                KeyValue::new("telemetry.sdk.name", "opentelemetry"),
                KeyValue::new("telemetry.sdk.language", "rust"),
            ])
            .with_attributes(
                config
                    .resource_attributes
                    .iter()
                    .map(|(k, v)| KeyValue::new(k.clone(), v.clone())),
            )
            .build();
        let stats = Arc::new(Stats::default());
        let transport = Arc::new(Transport::build(&config, &secrets, stats.clone())?);
        let trace_provider = if config.traces.enabled {
            let batch = BatchConfigBuilder::default()
                .with_max_queue_size(config.traces.max_pending_spans)
                .with_max_export_batch_size(config.traces.max_export_batch_size)
                .with_scheduled_delay(Duration::from_millis(config.traces.scheduled_delay_ms))
                .build();
            let processor = BudgetedProcessor {
                inner: BatchSpanProcessor::builder(TraceExporter::new(
                    transport.clone(),
                    &resource,
                ))
                .with_batch_config(batch)
                .build(),
                stats: stats.clone(),
                capacity: config.traces.max_pending_spans,
            };
            Some(
                SdkTracerProvider::builder()
                    .with_id_generator(identity::AssignedIds)
                    .with_resource(resource.clone())
                    .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                        config.traces.sample_ratio.unwrap_or(0.1),
                    ))))
                    .with_max_attributes_per_span(32)
                    .with_max_events_per_span(8)
                    .with_max_links_per_span(4)
                    .with_span_processor(processor)
                    .build(),
            )
        } else {
            None
        };
        let aggregate = aggregate::Aggregates::new(config.metrics.max_cardinality);
        let meter_provider = if config.metrics.enabled {
            let limit = config.metrics.max_cardinality;
            Some(
                SdkMeterProvider::builder()
                    .with_resource(resource)
                    .with_reader(
                        PeriodicReader::builder(MetricExporter(transport, aggregate.clone()))
                            .with_interval(Duration::from_millis(
                                config.metrics.export_interval_ms.unwrap_or(15000),
                            ))
                            .build(),
                    )
                    .with_view(move |_: &opentelemetry_sdk::metrics::Instrument| {
                        Stream::builder().with_cardinality_limit(limit).build().ok()
                    })
                    .build(),
            )
        } else {
            None
        };
        let instruments = meter_provider.as_ref().map(|p| {
            Instruments::new(p, native, config.metrics.max_cardinality, aggregate.clone())
        });
        if let Some(provider) = &meter_provider {
            let m = provider.meter("restai.otel");
            let observed = stats.clone();
            m.u64_observable_counter("restai.otel.span.dropped")
                .with_unit("{span}")
                .with_callback(move |observer| {
                    observer.observe(
                        observed.dropped_full.load(SeqCst),
                        &[KeyValue::new("reason", "queue_full")],
                    );
                    observer.observe(
                        observed.dropped_closed.load(SeqCst),
                        &[KeyValue::new("reason", "closed")],
                    );
                    observer.observe(
                        observed.dropped_export.load(SeqCst),
                        &[KeyValue::new("reason", "export_failure")],
                    );
                    observer.observe(
                        observed.traces.rejected.load(SeqCst),
                        &[KeyValue::new("reason", "rejected")],
                    );
                })
                .build();
            let observed = stats.clone();
            m.u64_observable_gauge("restai.otel.span.pending")
                .with_callback(move |observer| {
                    observer.observe(observed.pending.load(SeqCst) as u64, &[])
                })
                .build();
            let observed = stats.clone();
            m.u64_observable_counter("restai.otel.export.requests")
                .with_callback(move |observer| {
                    for (name, traces) in [("traces", true), ("metrics", false)] {
                        let s = observed.signal(traces);
                        for (result, n) in [
                            ("success", s.succeeded.load(SeqCst)),
                            ("failed", s.failed.load(SeqCst)),
                        ] {
                            observer.observe(
                                n,
                                &[
                                    KeyValue::new("signal", name),
                                    KeyValue::new("result", result),
                                ],
                            );
                        }
                    }
                })
                .build();
            let observed = stats.clone();
            m.u64_observable_counter("restai.otel.export.rejected")
                .with_callback(move |observer| {
                    for (name, traces) in [("traces", true), ("metrics", false)] {
                        observer.observe(
                            observed.signal(traces).rejected.load(SeqCst),
                            &[KeyValue::new("signal", name)],
                        );
                    }
                })
                .build();
        }
        let tracer = trace_provider.as_ref().map(|p| p.tracer("restai.gateway"));
        let deferred = deferred::Worker::new(
            config.performance.max_pending_bytes_per_lane,
            config.performance.stream_credit_wait_ms != 0,
            config.performance.stream_usage_reclaim,
            deferred::WakePolicy::new(
                config.performance.worker_event_wake,
                config.performance.worker_terminal_poll,
            ),
        )?;
        Ok(Arc::new(Self {
            original,
            config,
            tracer,
            instruments,
            providers: Mutex::new(Some((trace_provider, meter_provider))),
            stats,
            stopping: AtomicBool::new(false),
            deferred,
        }))
    }
    pub fn status(&self) -> OtelStatus {
        let signal = |traces| {
            let s = self.stats.signal(traces);
            OtelSignalStatus {
                enabled: if traces {
                    self.config.traces.enabled
                } else {
                    self.config.metrics.enabled
                },
                export_attempts: s.attempts.load(SeqCst),
                successful_batches: s.succeeded.load(SeqCst),
                failed_batches: s.failed.load(SeqCst),
                rejected_items: s.rejected.load(SeqCst),
                last_success_unix_secs: s.last_success.load(SeqCst),
            }
        };
        OtelStatus {
            observation: self.deferred.status(),
            pending_spans: self.stats.pending.load(SeqCst),
            dropped_spans: self
                .stats
                .dropped_full
                .load(SeqCst)
                .saturating_add(self.stats.dropped_closed.load(SeqCst))
                .saturating_add(self.stats.dropped_export.load(SeqCst))
                .saturating_add(self.stats.traces.rejected.load(SeqCst)),
            closed: self.stats.closed.load(SeqCst),
            shutdown_complete: self.stats.shutdown_complete.load(SeqCst),
            traces: signal(true),
            metrics: signal(false),
        }
    }
    pub async fn shutdown(self: &Arc<Self>, grace: Duration) -> bool {
        if self.stopping.swap(true, SeqCst) {
            return self.stats.shutdown_complete.load(SeqCst);
        }
        let grace = grace.min(Duration::from_millis(self.config.shutdown_timeout_ms));
        let deadline = Instant::now() + grace;
        *self.stats.deadline.lock().expect("OTel deadline") = Some(deadline);
        self.deferred.close();
        let runtime = self.clone();
        let providers = self.providers.lock().expect("OTel providers").take();
        let stats = self.stats.clone();
        let failures = stats.traces.failed.load(SeqCst) + stats.metrics.failed.load(SeqCst);
        let job = tokio::task::spawn_blocking(move || {
            let observed = runtime.deferred.drain_until(deadline);
            stats.closed.store(true, SeqCst);
            let Some((traces, metrics)) = providers else {
                return true;
            };
            let mut ok = observed;
            if let Some(p) = traces {
                ok &= p
                    .shutdown_with_timeout(deadline.saturating_duration_since(Instant::now()))
                    .is_ok();
            }
            if let Some(p) = metrics {
                ok &= p
                    .shutdown_with_timeout(deadline.saturating_duration_since(Instant::now()))
                    .is_ok();
            }
            ok &= stats.pending.load(SeqCst) == 0;
            stats.shutdown_complete.store(ok, SeqCst);
            ok && stats.traces.failed.load(SeqCst) + stats.metrics.failed.load(SeqCst) == failures
        });
        tokio::time::timeout(grace, job)
            .await
            .is_ok_and(|v| v.unwrap_or(false))
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.deferred.close();
        // No SDK provider destructor or blocking HTTP drop on a network worker.
        if let Some((traces, metrics)) = self.providers.get_mut().ok().and_then(Option::take) {
            let _ = std::thread::Builder::new()
                .name("restai-otel-close".into())
                .spawn(move || {
                    if let Some(p) = traces {
                        let _ = p.shutdown_with_timeout(Duration::from_millis(100));
                    }
                    if let Some(p) = metrics {
                        let _ = p.shutdown_with_timeout(Duration::from_millis(100));
                    }
                });
        }
    }
}
#[derive(Clone, Copy)]
pub(super) enum HistogramId {
    RequestDuration,
    UpstreamDuration,
    PreUpstreamDuration,
    UpstreamTtfb,
    Ttft,
    UpstreamTtft,
    StageDuration,
    RequestOutputTps,
    UpstreamOutputTps,
    GenerationTps,
    GenerationTpot,
    RequestTokens,
}
impl HistogramId {
    const ALL: [Self; 12] = [
        Self::RequestDuration,
        Self::UpstreamDuration,
        Self::PreUpstreamDuration,
        Self::UpstreamTtfb,
        Self::Ttft,
        Self::UpstreamTtft,
        Self::StageDuration,
        Self::RequestOutputTps,
        Self::UpstreamOutputTps,
        Self::GenerationTps,
        Self::GenerationTpot,
        Self::RequestTokens,
    ];
    fn definition(self) -> (&'static str, &'static str) {
        match self {
            Self::RequestDuration => ("request.duration", "s"),
            Self::UpstreamDuration => ("upstream.duration", "s"),
            Self::PreUpstreamDuration => ("pre_upstream.duration", "s"),
            Self::UpstreamTtfb => ("upstream.ttfb", "s"),
            Self::Ttft => ("ttft", "s"),
            Self::UpstreamTtft => ("upstream.ttft", "s"),
            Self::StageDuration => ("stage.duration", "s"),
            Self::RequestOutputTps => ("request.output.tps", "{token}/s"),
            Self::UpstreamOutputTps => ("upstream.output.tps", "{token}/s"),
            Self::GenerationTps => ("upstream.generation.tps_estimate", "{token}/s"),
            Self::GenerationTpot => ("upstream.generation.tpot_estimate", "s/{token}"),
            Self::RequestTokens => ("request.tokens", "{token}"),
        }
    }
}
#[derive(Clone, Copy)]
pub(super) enum CounterId {
    Requests,
    Tokens,
    UpstreamTokens,
    UsageUnknown,
    UpstreamBytes,
    TtftMeasurements,
    TokenRateMeasurements,
}
impl CounterId {
    const ALL: [Self; 7] = [
        Self::Requests,
        Self::Tokens,
        Self::UpstreamTokens,
        Self::UsageUnknown,
        Self::UpstreamBytes,
        Self::TtftMeasurements,
        Self::TokenRateMeasurements,
    ];
    fn definition(self) -> (&'static str, &'static str) {
        match self {
            Self::Requests => ("requests", "{request}"),
            Self::Tokens => ("tokens", "{token}"),
            Self::UpstreamTokens => ("upstream.tokens", "{token}"),
            Self::UsageUnknown => ("usage_unknown", "{request}"),
            Self::UpstreamBytes => ("upstream.bytes", "By"),
            Self::TtftMeasurements => ("ttft.measurements", "{measurement}"),
            Self::TokenRateMeasurements => ("token_rate.measurements", "{measurement}"),
        }
    }
}
pub(super) struct Instruments {
    aggregate: Arc<aggregate::Aggregates>,
}
const BOUND_SERIES: usize = 16;
impl Instruments {
    fn new(
        p: &SdkMeterProvider,
        native: Arc<super::Metrics>,
        cardinality: usize,
        aggregate: Arc<aggregate::Aggregates>,
    ) -> Self {
        p.meter("restai.gateway")
            .i64_observable_up_down_counter("restai.gateway.active_requests")
            .with_unit("{request}")
            .with_callback(move |observer| native.observe_active(observer, cardinality))
            .build();
        Self { aggregate }
    }
    pub fn record(&self, id: HistogramId, v: f64, attrs: &[KeyValue]) {
        self.aggregate.record(id, v, attrs);
    }
    pub fn add(&self, id: CounterId, v: u64, attrs: &[KeyValue]) {
        self.aggregate.add(id, v, attrs);
    }
}
