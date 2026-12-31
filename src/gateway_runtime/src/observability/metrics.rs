//! Optional request-local observation + fixed-cardinality, striped counters.
//! No exporter, queue, clock or shared metric update in the token loop. Export
//! is an explicit cold-path operation. Prompts, credentials and arbitrary tags
//! are deliberately absent from reports and metric labels.
use crate::{Error, Result, state::Phase};
use serde::Serialize;
use std::{
    collections::HashMap,
    fmt::Write,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use super::{ObservabilityConfig, RequestReport, TraceContext};

const STRIPES: usize = 16;
const BUCKETS: usize = 32;
// Only active is updated on both producer and consumer. Keep its cache line
// separate from worker-only outcomes/statuses so terminal writes cannot evict
// the producer's line as collateral traffic. Preserve the same exact counter.
#[repr(align(128))]
struct Active(AtomicU64);
impl std::ops::Deref for Active {
    type Target = AtomicU64;
    fn deref(&self) -> &AtomicU64 {
        &self.0
    }
}
#[repr(align(128))]
struct Stripe {
    statuses: [AtomicU64; 6],
    active: Active,
    completed: AtomicU64,
    failed: AtomicU64,
    cancelled: AtomicU64,
    latency: [AtomicU64; BUCKETS],
    sum_us: AtomicU64,
    bytes: AtomicU64,
    input: AtomicU64,
    output: AtomicU64,
    usage_unknown: AtomicU64,
    headers_count: AtomicU64,
    headers_us: AtomicU64,
    first_byte_count: AtomicU64,
    first_byte_us: AtomicU64,
    first_content_count: AtomicU64,
    first_content_us: AtomicU64,
}
impl Default for Stripe {
    fn default() -> Self {
        Self {
            statuses: std::array::from_fn(|_| AtomicU64::new(0)),
            active: Active(AtomicU64::new(0)),
            completed: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            latency: std::array::from_fn(|_| AtomicU64::new(0)),
            sum_us: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            input: AtomicU64::new(0),
            output: AtomicU64::new(0),
            usage_unknown: AtomicU64::new(0),
            headers_count: AtomicU64::new(0),
            headers_us: AtomicU64::new(0),
            first_byte_count: AtomicU64::new(0),
            first_byte_us: AtomicU64::new(0),
            first_content_count: AtomicU64::new(0),
            first_content_us: AtomicU64::new(0),
        }
    }
}
pub(crate) struct Series {
    path: Arc<str>,
    stripes: Box<[Stripe]>,
}
#[derive(Default)]
pub(crate) struct Metrics {
    series: Mutex<HashMap<String, Weak<Series>>>,
    reporter: Mutex<Option<Arc<crate::telemetry::FileReporter>>>,
}
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ExporterStatus {
    pub healthy: bool,
    pub pending: usize,
    pub dropped: u64,
}
impl Metrics {
    pub(crate) fn exporter_status(&self) -> Option<ExporterStatus> {
        let r = self.reporter.lock().ok()?;
        let r = r.as_ref()?;
        Some(ExporterStatus {
            healthy: r.healthy(),
            pending: r.pending(),
            dropped: r.dropped(),
        })
    }

    pub(crate) fn reporter(
        &self,
        c: &ObservabilityConfig,
    ) -> Result<Option<Arc<crate::telemetry::FileReporter>>> {
        let Some(path) = &c.report_file else {
            return Ok(None);
        };
        let mut sink = self
            .reporter
            .lock()
            .map_err(|_| Error::Config("telemetry exporter state poisoned".into()))?;
        if let Some(sink) = sink.as_ref() {
            if sink.path != *path
                || sink.capacity != c.report_capacity
                || sink.flush_ms != c.report_flush_interval_ms
            {
                return Err(Error::Config(
                    "changing telemetry report sink requires a new instance".into(),
                ));
            }
            return Ok(Some(sink.clone()));
        }
        let reporter = crate::telemetry::FileReporter::new(
            path.clone(),
            c.report_capacity,
            c.report_flush_interval_ms,
        )?;
        *sink = Some(reporter.clone());
        Ok(Some(reporter))
    }

    pub(crate) fn series(&self, path: &str) -> Result<Arc<Series>> {
        let mut map = self
            .series
            .lock()
            .map_err(|_| Error::Config("metrics registry poisoned".into()))?;
        if let Some(s) = map.get(path).and_then(Weak::upgrade) {
            return Ok(s);
        }
        map.retain(|_, s| s.strong_count() != 0);
        if map.len() >= 4096 {
            return Err(Error::Config(
                "live metric series capacity exhausted".into(),
            ));
        }
        let series = Arc::new(Series {
            path: path.into(),
            stripes: (0..STRIPES).map(|_| Stripe::default()).collect(),
        });
        map.insert(path.into(), Arc::downgrade(&series));
        Ok(series)
    }
    #[cfg(feature = "otel")]
    pub(crate) fn observe_active(
        &self,
        observer: &dyn opentelemetry::metrics::AsyncInstrument<i64>,
        limit: usize,
    ) {
        // Collection-only allocation/locking. Merge labels before observing:
        // asynchronous SDK overflow assigns values rather than summing updates.
        // Emit overflow once so a low cardinality limit cannot lose active counts.
        let mut totals = std::collections::BTreeMap::<Arc<str>, u64>::new();
        {
            let registry = self.series.lock().expect("metrics registry");
            for series in registry.values().filter_map(Weak::upgrade) {
                let label = if series.path.len() > 256 {
                    Arc::from("__overflow__")
                } else {
                    series.path.clone()
                };
                let active = series
                    .stripes
                    .iter()
                    .map(|s| s.active.load(Relaxed))
                    .sum::<u64>();
                let total = totals.entry(label).or_default();
                *total = total.saturating_add(active);
            }
        }
        let mut overflow = None::<u64>;
        for (i, (route, active)) in totals.into_iter().enumerate() {
            if i < limit {
                observer.observe(
                    active.min(i64::MAX as u64) as i64,
                    &[opentelemetry::KeyValue::new("route", route)],
                );
            } else {
                overflow = Some(overflow.unwrap_or(0).saturating_add(active));
            }
        }
        if let Some(n) = overflow {
            observer.observe(
                n.min(i64::MAX as u64) as i64,
                &[opentelemetry::KeyValue::new("otel.metric.overflow", true)],
            );
        }
    }
    pub(crate) fn render(&self) -> String {
        let series: Vec<_> = self
            .series
            .lock()
            .expect("metrics registry poisoned")
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        let mut out = String::from(
            "# HELP restai_requests_total Finished logical requests, including early rejections.\n# TYPE restai_requests_total counter\n# TYPE restai_request_duration_seconds histogram\n# TYPE restai_active_requests gauge\n# TYPE restai_request_outcomes_total counter\n# TYPE restai_upstream_bytes_total counter\n# TYPE restai_tokens_total counter\n# TYPE restai_usage_unknown_total counter\n",
        );
        for s in series {
            let path = s
                .path
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            let sum = |f: fn(&Stripe) -> &AtomicU64| {
                s.stripes.iter().map(|s| f(s).load(Relaxed)).sum::<u64>()
            };
            for class in 0..6 {
                let n = s
                    .stripes
                    .iter()
                    .map(|s| s.statuses[class].load(Relaxed))
                    .sum::<u64>();
                let _ = writeln!(
                    out,
                    "restai_requests_total{{route=\"{path}\",status_class=\"{class}xx\"}} {n}"
                );
            }
            let _ = writeln!(
                out,
                "restai_active_requests{{route=\"{path}\"}} {}",
                sum(|s| &s.active)
            );
            for (name, get) in [
                (
                    "completed",
                    (|s: &Stripe| &s.completed) as fn(&Stripe) -> &AtomicU64,
                ),
                (
                    "failed",
                    (|s: &Stripe| &s.failed) as fn(&Stripe) -> &AtomicU64,
                ),
                (
                    "cancelled",
                    (|s: &Stripe| &s.cancelled) as fn(&Stripe) -> &AtomicU64,
                ),
            ] {
                let _ = writeln!(
                    out,
                    "restai_request_outcomes_total{{route=\"{path}\",outcome=\"{name}\"}} {}",
                    sum(get)
                );
            }
            let mut count = 0;
            for i in 0..BUCKETS {
                count += s
                    .stripes
                    .iter()
                    .map(|s| s.latency[i].load(Relaxed))
                    .sum::<u64>();
                let le = if i == BUCKETS - 1 {
                    "+Inf".to_string()
                } else {
                    format!("{}", (1u64 << i) as f64 / 1_000_000.0)
                };
                let _ = writeln!(
                    out,
                    "restai_request_duration_seconds_bucket{{route=\"{path}\",le=\"{le}\"}} {count}"
                );
            }
            let _ = writeln!(
                out,
                "restai_request_duration_seconds_count{{route=\"{path}\"}} {count}\nrestai_request_duration_seconds_sum{{route=\"{path}\"}} {}",
                sum(|s| &s.sum_us) as f64 / 1_000_000.0
            );
            for (name, value) in [
                ("restai_upstream_bytes_total", sum(|s| &s.bytes)),
                ("restai_usage_unknown_total", sum(|s| &s.usage_unknown)),
            ] {
                let _ = writeln!(out, "{name}{{route=\"{path}\"}} {value}");
            }
            for (stage, count, total) in [
                (
                    "upstream_headers",
                    sum(|s| &s.headers_count),
                    sum(|s| &s.headers_us),
                ),
                (
                    "first_upstream_byte",
                    sum(|s| &s.first_byte_count),
                    sum(|s| &s.first_byte_us),
                ),
                (
                    "first_content",
                    sum(|s| &s.first_content_count),
                    sum(|s| &s.first_content_us),
                ),
            ] {
                let _ = writeln!(
                    out,
                    "restai_stage_duration_seconds_count{{route=\"{path}\",stage=\"{stage}\"}} {count}\nrestai_stage_duration_seconds_sum{{route=\"{path}\",stage=\"{stage}\"}} {}",
                    total as f64 / 1_000_000.0
                );
            }
            for (kind, value) in [("input", sum(|s| &s.input)), ("output", sum(|s| &s.output))] {
                let _ = writeln!(
                    out,
                    "restai_tokens_total{{route=\"{path}\",kind=\"{kind}\"}} {value}"
                );
            }
        }
        out
    }
}
/// A moved-out report needs no replacement Arc allocation. The empty state is
/// only reachable after terminal ownership transfer; public RequestReport stays unchanged.
#[derive(Default)]
pub(crate) struct ReportSlot(Option<RequestReport>);
impl From<RequestReport> for ReportSlot {
    fn from(report: RequestReport) -> Self {
        Self(Some(report))
    }
}
impl std::ops::Deref for ReportSlot {
    type Target = RequestReport;
    fn deref(&self) -> &RequestReport {
        self.0.as_ref().expect("live report")
    }
}
impl std::ops::DerefMut for ReportSlot {
    fn deref_mut(&mut self) -> &mut RequestReport {
        self.0.as_mut().expect("live report")
    }
}
impl ReportSlot {
    fn take(&mut self) -> RequestReport {
        self.0.take().expect("terminal report")
    }
}
pub(crate) struct Observation {
    completed: bool,
    #[cfg(feature = "otel")]
    pub(crate) otel: Option<super::otel::RequestObservation>,
    #[cfg(feature = "otel")]
    pub(crate) owned: Option<super::otel::OwnedRequest>,
    pub(crate) report: ReportSlot,
    pub(crate) usage_enabled: bool,
    pub(super) billing: Option<Arc<super::PreparedBilling>>,
    pub(crate) pricing: Option<Arc<crate::billing::Pricing>>,
    start: Instant,
    series: Option<Arc<Series>>,
    lane: usize,
    observer: Option<Arc<dyn crate::Observer>>,
    pub(crate) reporter: Option<Arc<crate::telemetry::FileReporter>>,
}
impl Observation {
    #[cfg(test)]
    pub(crate) fn new(
        id: u64,
        path: Arc<str>,
        trace: Option<TraceContext>,
        series: Option<Arc<Series>>,
        lane: usize,
        observer: Option<Arc<dyn crate::Observer>>,
        usage_enabled: bool,
    ) -> Self {
        Self::new_at(id, path, trace, series, lane, observer, usage_enabled, None)
    }
    // Request identity plus the optional immutable access-log clock pair.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_at(
        id: u64,
        path: Arc<str>,
        trace: Option<TraceContext>,
        series: Option<Arc<Series>>,
        lane: usize,
        observer: Option<Arc<dyn crate::Observer>>,
        usage_enabled: bool,
        origin: Option<(Instant, std::time::SystemTime)>,
    ) -> Self {
        let (start, wall) =
            origin.unwrap_or_else(|| (Instant::now(), std::time::SystemTime::now()));
        let lane = (lane ^ id as usize) % STRIPES;
        if let Some(s) = &series {
            s.stripes[lane % STRIPES].active.fetch_add(1, Relaxed);
        }
        Self {
            completed: false,
            report: RequestReport {
                request_id: id,
                route: path,
                deployment: None,
                client_model: None,
                upstream_model: None,
                metering_model: None,
                tenant_id: None,
                credential_id: None,
                trace,
                upstream_request_id: None,
                status: 0,
                phase: "cancelled",
                error: None,
                started_unix_nanos: wall
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .min(u128::from(u64::MAX)) as u64,
                duration_micros: 0,
                upstream_headers_micros: None,
                first_upstream_byte_micros: None,
                first_content_micros: None,
                request_bytes: 0,
                upstream_bytes: 0,
                input_tokens: None,
                output_tokens: None,
                usage_complete: false,
                byok: false,
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                billing_preview: None,
                estimated_cost: None,
                cost_currency: None,
            }
            .into(),
            usage_enabled,
            billing: None,
            pricing: None,
            start,
            series,
            lane: lane % STRIPES,
            observer,
            reporter: None,
            #[cfg(feature = "otel")]
            otel: None,
            #[cfg(feature = "otel")]
            owned: None,
        }
    }
    #[cfg(feature = "otel")]
    pub(crate) fn start(&self) -> Instant {
        self.start
    }
    #[cfg(feature = "otel")]
    pub(crate) fn promote_owned(&mut self) -> bool {
        if let Some(owned) = self.owned.take() {
            self.otel = Some(owned.promote());
            true
        } else {
            false
        }
    }
    #[cfg(feature = "otel")]
    pub(crate) fn end_upstream(&mut self, complete: bool, failed: bool) {
        if let Some(owned) = &mut self.owned {
            owned.call_end(complete, failed);
        } else if let Some(call) = self.otel.as_ref().and_then(|o| o.current()) {
            if complete {
                call.end(true);
            } else if failed {
                call.invalidate();
            }
        }
    }
    pub(crate) fn exports_reports(&self) -> bool {
        self.reporter.is_some() || self.observer.is_some()
    }
    fn elapsed(&self) -> u64 {
        micros(self.start.elapsed())
    }
    pub(crate) fn headers(&mut self, id: Option<&http::HeaderValue>) {
        self.report.upstream_headers_micros = Some(self.elapsed());
        self.report.upstream_request_id = id
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.len() <= 256)
            .map(Arc::from);
    }
    pub(crate) fn chunk(&mut self, len: usize, content: bool) {
        self.report.upstream_bytes = self.report.upstream_bytes.saturating_add(len as u64);
        if len > 0 && self.report.first_upstream_byte_micros.is_none() {
            self.report.first_upstream_byte_micros = Some(self.elapsed());
        }
        if content && self.report.first_content_micros.is_none() {
            self.report.first_content_micros = Some(self.elapsed());
        }
    }
    pub(crate) fn usage(&mut self, record: &crate::billing::BillingRecord, complete: bool) {
        self.report.usage_complete |=
            complete && record.input_tokens.is_some() && record.output_tokens.is_some();
        self.report.input_tokens = record.input_tokens;
        self.report.output_tokens = record.output_tokens;
        self.report.cached_input_tokens = record.cached_input_tokens;
        self.report.cache_creation_input_tokens = record.cache_creation_input_tokens;
        self.report.cache_write_5m_tokens = record.cache_write_tokens(300);
        self.report.cache_write_1h_tokens = record.cache_write_tokens(3600);
        self.report.reasoning_tokens = record.reasoning_tokens();
    }
    pub(crate) fn error(&mut self, e: &Error) {
        self.report.status = e.status().as_u16();
        self.report.error = Some(match e {
            Error::Policy { reason, .. } => *reason,
            Error::Busy => "capacity",
            Error::Timeout(_) => "timeout",
            Error::Invalid(_) | Error::Unsupported(_) | Error::Json(_) | Error::CompatJson(_) => {
                "invalid_request"
            }
            _ => "upstream_failure",
        });
        self.report.phase = "failed";
    }
    pub(crate) fn finish(&mut self, phase: Phase) {
        if phase == Phase::Completed && self.report.status == 0 {
            self.report.status = 200;
        }
        self.report.phase = match phase {
            Phase::Completed => "completed",
            Phase::Failed => "failed",
            _ => "cancelled",
        };
    }
}
fn micros(d: Duration) -> u64 {
    d.as_micros().min(u128::from(u64::MAX)) as u64
}
impl Drop for Observation {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        // A duration in the report and the OTel server end refer to the same
        // producer event. The worker must never take its own clock for it.
        let ended = Instant::now();
        self.report.duration_micros = micros(ended.saturating_duration_since(self.start));
        #[cfg(feature = "otel")]
        if self.owned.as_ref().is_some_and(|o| o.admitted()) {
            self.owned
                .as_mut()
                .expect("owned observation")
                .mark_end_at(ended);
            let completion = self.take_terminal();
            super::otel::deferred::Ticket::finish_observation(completion);
            return;
        }
        #[cfg(feature = "otel")]
        if let Some(task) = self.otel.as_ref().and_then(|o| o.mailbox.clone()) {
            self.otel
                .as_ref()
                .expect("OTel observation")
                .mark_end_at(ended);
            let completion = self.take_terminal();
            task.finish_observation(completion);
            return;
        }
        self.complete();
    }
}
impl Observation {
    #[cfg(feature = "otel")]
    fn take_terminal(&mut self) -> Self {
        self.completed = true;
        Self {
            completed: true,
            report: std::mem::take(&mut self.report),
            otel: self.otel.take(),
            owned: self.owned.take(),
            usage_enabled: self.usage_enabled,
            billing: self.billing.take(),
            pricing: self.pricing.take(),
            start: self.start,
            series: self.series.take(),
            lane: self.lane,
            observer: self.observer.take(),
            reporter: self.reporter.take(),
        }
    }
    // OTel normally invokes this only on the consumer. Do not let LTO inline
    // the large stack-only terminal/aggregation path back into producer Drop
    // through the non-admitted fallback branch. Native-only builds keep their
    // existing optimization choice.
    #[cfg_attr(feature = "otel", cold)]
    #[cfg_attr(feature = "otel", inline(never))]
    pub(super) fn complete(&mut self) {
        self.completed = true;
        // Keep admission credit until all terminal consumers have completed.
        #[cfg(feature = "otel")]
        let mut owned = self.owned.take();
        #[cfg(feature = "otel")]
        if let Some(owned) = &mut owned {
            owned.prepare(&mut self.report);
        }
        #[cfg(feature = "otel")]
        if let Some(otel) = &self.otel {
            otel.apply_deferred_usage(&mut self.report);
        }
        if matches!(
            self.report.error,
            Some("invalid_optional_usage" | "invalid_optional_sse")
        ) {
            self.report.usage_complete = false;
            self.reset_preview();
        }
        if self.report.usage_complete
            && let Some(pricing) = &self.pricing
        {
            let usage = crate::billing::BillingRecord {
                input_tokens: self.report.input_tokens,
                output_tokens: self.report.output_tokens,
                cached_input_tokens: self.report.cached_input_tokens,
                cache_creation_input_tokens: self.report.cache_creation_input_tokens,
                ..Default::default()
            };
            if let Ok(Some(cost)) = pricing.estimate(&usage) {
                self.report.estimated_cost = Some(cost);
                self.report.cost_currency = Some(pricing.currency.clone());
            }
        }
        if let Some(series) = &self.series {
            let s = &series.stripes[self.lane];
            s.active.fetch_sub(1, Relaxed);
            s.statuses[(usize::from(self.report.status) / 100).min(5)].fetch_add(1, Relaxed);
            let outcome = match self.report.phase {
                "completed" => &s.completed,
                "failed" => &s.failed,
                _ => &s.cancelled,
            };
            outcome.fetch_add(1, Relaxed);
            let bucket = self
                .report
                .duration_micros
                .max(1)
                .checked_next_power_of_two()
                .unwrap_or(u64::MAX)
                .trailing_zeros() as usize;
            s.latency[bucket.min(BUCKETS - 1)].fetch_add(1, Relaxed);
            s.sum_us.fetch_add(self.report.duration_micros, Relaxed);
            s.bytes.fetch_add(self.report.upstream_bytes, Relaxed);
            for (value, count, sum) in [
                (
                    self.report.upstream_headers_micros,
                    &s.headers_count,
                    &s.headers_us,
                ),
                (
                    self.report.first_upstream_byte_micros,
                    &s.first_byte_count,
                    &s.first_byte_us,
                ),
                (
                    self.report.first_content_micros,
                    &s.first_content_count,
                    &s.first_content_us,
                ),
            ] {
                if let Some(value) = value {
                    count.fetch_add(1, Relaxed);
                    sum.fetch_add(value, Relaxed);
                }
            }

            if let (Some(i), Some(o), true) = (
                self.report.input_tokens,
                self.report.output_tokens,
                self.report.usage_complete,
            ) {
                s.input.fetch_add(i, Relaxed);
                s.output.fetch_add(o, Relaxed);
            } else {
                s.usage_unknown.fetch_add(1, Relaxed);
            }
        }
        #[cfg(feature = "otel")]
        let _owned_credit = owned.and_then(|o| o.finish(&self.report));
        #[cfg(feature = "otel")]
        if let Some(otel) = &self.otel {
            otel.finish(&self.report);
        }
        if let Some(reporter) = &self.reporter {
            // Only clone when two independent consumers actually need ownership.
            let report = if self.observer.is_some() {
                self.report.clone()
            } else {
                self.report.take()
            };
            reporter.push(report);
        }
        if let Some(observer) = &self.observer {
            let report = self.report.take();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_report(report)
            }));
        }
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;
    #[test]
    fn frontend_active_counter_has_its_own_cache_line() {
        let active = std::mem::offset_of!(Stripe, active);
        assert_eq!(std::mem::align_of::<Active>(), 128);
        assert_eq!(std::mem::size_of::<Active>(), 128);
        assert_eq!(active % 128, 0);
        for offset in [
            std::mem::offset_of!(Stripe, statuses),
            std::mem::offset_of!(Stripe, completed),
            std::mem::offset_of!(Stripe, latency),
        ] {
            assert_ne!(active / 128, offset / 128);
        }
    }
    #[test]
    fn report_transfer_does_not_allocate_an_empty_arc_replacement() {
        let route: Arc<str> = "/move".into();
        let mut reports: Vec<ReportSlot> = (0..1000)
            .map(|id| {
                RequestReport {
                    request_id: id,
                    route: route.clone(),
                    ..Default::default()
                }
                .into()
            })
            .collect();
        let allocations = allocation_counter::measure(|| {
            for slot in &mut reports {
                let mut transferred = std::mem::take(slot);
                let report = transferred.take();
                assert!(Arc::ptr_eq(&report.route, &route));
            }
        });
        assert_eq!(allocations.count_total, 0);
    }
}
