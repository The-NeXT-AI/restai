//! Exact lane-local metric accumulation. A worker merges at the end of each
//! ready burst, before parking or shutdown. No wait-to-batch and no sampled or
//! averaged histograms. Cold series share one bounded instance-wide registry.
use super::{BOUND_SERIES, CounterId, HistogramId};
use opentelemetry::KeyValue;
use opentelemetry_proto::{
    tonic::{
        collector::metrics::v1::ExportMetricsServiceRequest,
        common::v1::InstrumentationScope,
        metrics::v1::{self as pb, metric::Data, number_data_point::Value},
    },
    transform::common::tonic::Attributes,
};
use parking_lot::Mutex;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
const TIME: &[f64] = &[
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1., 2.5, 5., 10., 30., 60., 120., 300.,
];
const TOKENS: &[f64] = &[1., 16., 64., 256., 1024., 4096., 16384., 65536., 262144.];
const RATE: &[f64] = &[
    1., 5., 10., 20., 50., 100., 200., 500., 1000., 2000., 5000., 10000.,
];
fn bounds(id: HistogramId) -> &'static [f64] {
    match id.definition().1 {
        "{token}/s" => RATE,
        "{token}" => TOKENS,
        _ => TIME,
    }
}
fn nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}
#[derive(Clone, Debug)]
struct Histogram {
    count: u64,
    sum: f64,
    min: f64,
    max: f64,
    buckets: [u64; 17],
}
impl Default for Histogram {
    fn default() -> Self {
        Self {
            count: 0,
            sum: 0.,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            buckets: [0; 17],
        }
    }
}
impl Histogram {
    fn record(&mut self, value: f64, bounds: &[f64]) {
        self.count = self.count.wrapping_add(1);
        self.sum += value;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        let i = bounds.partition_point(|bound| *bound < value);
        self.buckets[i] = self.buckets[i].wrapping_add(1);
    }
    fn merge(&mut self, other: &Self) {
        self.count = self.count.wrapping_add(other.count);
        self.sum += other.sum;
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        for (a, b) in self.buckets.iter_mut().zip(other.buckets) {
            *a = a.wrapping_add(b);
        }
    }
}
#[derive(Clone, Debug)]
struct Series<T> {
    attrs: Arc<[KeyValue]>,
    value: T,
    seen: bool,
}
#[derive(Default, Debug)]
struct Registry<T> {
    series: Vec<Series<T>>,
    lookup: HashMap<u64, smallvec::SmallVec<[usize; 1]>>,
}
impl<T> std::ops::Deref for Registry<T> {
    type Target = [Series<T>];
    fn deref(&self) -> &Self::Target {
        &self.series
    }
}
impl<T> std::ops::DerefMut for Registry<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.series
    }
}
#[derive(Default, Debug)]
struct State {
    hist: [Registry<Histogram>; 12],
    counters: [Registry<u64>; 7],
}
fn attribute_hash(attrs: &[KeyValue]) -> u64 {
    let mut hash = DefaultHasher::new();
    for a in attrs {
        a.key.hash(&mut hash);
        std::mem::discriminant(&a.value).hash(&mut hash);
        match &a.value {
            opentelemetry::Value::String(s) => s.as_str().hash(&mut hash),
            opentelemetry::Value::Bool(b) => b.hash(&mut hash),
            opentelemetry::Value::I64(n) => n.hash(&mut hash),
            opentelemetry::Value::F64(n) => {
                (if *n == 0. { 0 } else { n.to_bits() }).hash(&mut hash)
            }
            // Fixed gateway labels use strings/bools. Unknown value types share
            // a collision chain resolved by equality, never a lossy hash key.
            _ => 0u8.hash(&mut hash),
        }
    }
    hash.finish()
}
fn canonical(attrs: &[KeyValue]) -> Vec<KeyValue> {
    // Detach strings from producer-owned Arcs. Only this cold path allocates.
    let mut attrs = attrs
        .iter()
        .map(|a| {
            let value = match &a.value {
                opentelemetry::Value::String(s) => {
                    opentelemetry::Value::from(s.as_str().to_owned())
                }
                value => value.clone(),
            };
            KeyValue::new(a.key.clone(), value)
        })
        .collect::<Vec<_>>();
    attrs.sort_unstable_by(|a, b| a.key.as_str().cmp(b.key.as_str()));
    attrs.dedup_by(|a, b| a.key == b.key);
    attrs
}
fn resolve<T: Default>(registry: &mut Registry<T>, attrs: &[KeyValue], limit: usize) -> usize {
    let attrs = canonical(attrs);
    let hash = attribute_hash(&attrs);
    if let Some(i) = registry.lookup.get(&hash).and_then(|indices| {
        indices
            .iter()
            .find(|&&i| registry.series[i].attrs.as_ref() == attrs)
    }) {
        return *i;
    }
    if registry.series.is_empty() {
        // Overflow and no-attribute trackers do not consume normal cardinality.
        registry.series.push(Series {
            attrs: vec![KeyValue::new("otel.metric.overflow", true)].into(),
            value: T::default(),
            seen: false,
        });
        registry.series.push(Series {
            attrs: Arc::from([]),
            value: T::default(),
            seen: false,
        });
    }
    if attrs.is_empty() {
        return 1;
    }
    if registry.series.len() - 2 >= limit {
        return 0;
    }
    let index = registry.series.len();
    registry.series.push(Series {
        attrs: attrs.into(),
        value: T::default(),
        seen: false,
    });
    registry.lookup.entry(hash).or_default().push(index);
    index
}
#[derive(Debug)]
pub(super) struct Aggregates {
    limit: usize,
    start: u64,
    state: Mutex<State>,
}
impl Aggregates {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            start: nanos(),
            state: Mutex::new(State::default()),
        })
    }
    pub fn record(self: &Arc<Self>, id: HistogramId, value: f64, attrs: &[KeyValue]) {
        if !value.is_finite() || value < 0. {
            return;
        }
        self.local(|local| {
            let cache = &mut local.hist[id as usize];
            if let Some(binding) = cache.iter_mut().find(|b| b.attrs == attrs) {
                binding.value.record(value, bounds(id));
                binding.dirty = true;
                return;
            }
            let mut shared = self.state.lock();
            let series = &mut shared.hist[id as usize];
            let index = resolve(series, attrs, self.limit);
            if cache.len() < BOUND_SERIES {
                let mut binding = Binding {
                    index,
                    attrs: attrs.to_vec(),
                    value: Histogram::default(),
                    dirty: true,
                };
                binding.value.record(value, bounds(id));
                cache.push(binding);
            } else {
                series[index].value.record(value, bounds(id));
            }
        });
    }
    pub fn add(self: &Arc<Self>, id: CounterId, value: u64, attrs: &[KeyValue]) {
        self.local(|local| {
            let cache = &mut local.counters[id as usize];
            if let Some(binding) = cache.iter_mut().find(|b| b.attrs == attrs) {
                binding.value = binding.value.wrapping_add(value);
                binding.dirty = true;
                return;
            }
            let mut shared = self.state.lock();
            let series = &mut shared.counters[id as usize];
            let index = resolve(series, attrs, self.limit);
            if cache.len() < BOUND_SERIES {
                cache.push(Binding {
                    index,
                    attrs: attrs.to_vec(),
                    value,
                    dirty: true,
                });
            } else {
                series[index].value = series[index].value.wrapping_add(value);
                series[index].seen = true;
            }
        });
    }
    fn local(self: &Arc<Self>, update: impl FnOnce(&mut Local)) {
        LOCAL.with(|slot| {
            let mut slot = slot.borrow_mut();
            if !slot
                .as_ref()
                .is_some_and(|local| Arc::ptr_eq(&local.owner, self))
            {
                if let Some(local) = slot.as_mut() {
                    local.flush();
                }
                *slot = Some(Local::new(self.clone()));
            }
            let local = slot.as_mut().expect("initialized metric cache");
            update(local);
            if !BATCH.with(Cell::get) {
                local.flush();
            }
        });
    }
    pub fn append(&self, request: &mut ExportMetricsServiceRequest) {
        // Clone the bounded cumulative snapshot, then release the merge lock
        // before protobuf allocation/serialization or any network I/O.
        let (hist, counters) = {
            let state = self.state.lock();
            (
                state.hist.each_ref().map(|r| r.series.clone()),
                state.counters.each_ref().map(|r| r.series.clone()),
            )
        };
        let now = nanos();
        let mut metrics = Vec::new();
        for id in HistogramId::ALL {
            let points = hist[id as usize]
                .iter()
                .filter(|s| s.value.count != 0)
                .map(|s| {
                    let h = &s.value;
                    pb::HistogramDataPoint {
                        attributes: Attributes::from(s.attrs.iter().cloned()).0,
                        start_time_unix_nano: self.start,
                        time_unix_nano: now,
                        count: h.count,
                        sum: Some(h.sum),
                        min: Some(h.min),
                        max: Some(h.max),
                        bucket_counts: h.buckets[..=bounds(id).len()].to_vec(),
                        explicit_bounds: bounds(id).to_vec(),
                        ..Default::default()
                    }
                })
                .collect::<Vec<_>>();
            if !points.is_empty() {
                let (name, unit) = id.definition();
                metrics.push(pb::Metric {
                    name: format!("restai.gateway.{name}"),
                    unit: unit.into(),
                    data: Some(Data::Histogram(pb::Histogram {
                        data_points: points,
                        aggregation_temporality: pb::AggregationTemporality::Cumulative as i32,
                    })),
                    ..Default::default()
                });
            }
        }
        for id in CounterId::ALL {
            let points = counters[id as usize]
                .iter()
                .filter(|s| s.seen)
                .map(|s| pb::NumberDataPoint {
                    attributes: Attributes::from(s.attrs.iter().cloned()).0,
                    start_time_unix_nano: self.start,
                    time_unix_nano: now,
                    // Match the official SDK -> protobuf u64 conversion exactly.
                    value: Some(Value::AsInt(i64::try_from(s.value).unwrap_or_default())),
                    ..Default::default()
                })
                .collect::<Vec<_>>();
            if !points.is_empty() {
                let (name, unit) = id.definition();
                metrics.push(pb::Metric {
                    name: format!("restai.gateway.{name}"),
                    unit: unit.into(),
                    data: Some(Data::Sum(pb::Sum {
                        data_points: points,
                        aggregation_temporality: pb::AggregationTemporality::Cumulative as i32,
                        is_monotonic: true,
                    })),
                    ..Default::default()
                });
            }
        }
        // The official conversion always emits one ResourceMetrics, even when
        // no SDK instrument has observations. Preserve its resource/schema.
        let resource = request
            .resource_metrics
            .first_mut()
            .expect("official resource conversion");
        if let Some(scope) = resource
            .scope_metrics
            .iter_mut()
            .find(|s| s.scope.as_ref().is_some_and(|s| s.name == "restai.gateway"))
        {
            scope.metrics.extend(metrics);
        } else if !metrics.is_empty() {
            resource.scope_metrics.push(pb::ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: "restai.gateway".into(),
                    ..Default::default()
                }),
                metrics,
                ..Default::default()
            });
        }
    }
}
struct Binding<T> {
    index: usize,
    attrs: Vec<KeyValue>,
    value: T,
    dirty: bool,
}
struct Local {
    owner: Arc<Aggregates>,
    hist: [Vec<Binding<Histogram>>; 12],
    counters: [Vec<Binding<u64>>; 7],
}
impl Local {
    fn new(owner: Arc<Aggregates>) -> Self {
        Self {
            owner,
            hist: std::array::from_fn(|_| Vec::new()),
            counters: std::array::from_fn(|_| Vec::new()),
        }
    }
    fn flush(&mut self) {
        if !self.hist.iter().flatten().any(|b| b.dirty)
            && !self.counters.iter().flatten().any(|b| b.dirty)
        {
            return;
        }
        let mut shared = self.owner.state.lock();
        for (local, series) in self.hist.iter_mut().zip(&mut shared.hist) {
            for binding in local.iter_mut().filter(|b| b.dirty) {
                series[binding.index].value.merge(&binding.value);
                binding.value = Histogram::default();
                binding.dirty = false;
            }
        }
        for (local, series) in self.counters.iter_mut().zip(&mut shared.counters) {
            for binding in local.iter_mut().filter(|b| b.dirty) {
                series[binding.index].value =
                    series[binding.index].value.wrapping_add(binding.value);
                series[binding.index].seen = true;
                binding.value = 0;
                binding.dirty = false;
            }
        }
    }
}
thread_local! {
    static LOCAL: RefCell<Option<Local>> = const { RefCell::new(None) };
    static BATCH: Cell<bool> = const { Cell::new(false) };
}
/// This scope spans only the immediately available worker burst. Drop runs
/// before admission-drained is published and on unwind; idle data is visible.
pub(super) struct LaneBatch(bool);
impl LaneBatch {
    pub fn begin() -> Self {
        Self(BATCH.with(|b| b.replace(true)))
    }
}
impl Drop for LaneBatch {
    fn drop(&mut self) {
        BATCH.with(|b| b.set(self.0));
        if !self.0 {
            LOCAL.with(|slot| {
                if let Some(local) = slot.borrow_mut().as_mut() {
                    local.flush();
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot(a: &Aggregates) -> Vec<pb::Metric> {
        let mut request = ExportMetricsServiceRequest::from(
            &opentelemetry_sdk::metrics::data::ResourceMetrics::default(),
        );
        a.append(&mut request);
        request
            .resource_metrics
            .into_iter()
            .flat_map(|r| r.scope_metrics)
            .flat_map(|s| s.metrics)
            .collect()
    }
    fn histogram(a: &Aggregates) -> pb::Histogram {
        snapshot(a)
            .into_iter()
            .find_map(|m| match m.data {
                Some(Data::Histogram(h)) => Some(h),
                _ => None,
            })
            .unwrap()
    }
    #[test]
    fn exact_boundaries_invalid_values_and_repeated_cumulative_collection() {
        let a = Aggregates::new(4);
        let attrs = [KeyValue::new("route", "/exact")];
        let values = [0., 1., 1.5, 16., 64., 65., 262144., 262145.];
        for v in values {
            a.record(HistogramId::RequestTokens, v, &attrs);
        }
        for v in [f64::NAN, f64::INFINITY, -1.] {
            a.record(HistogramId::RequestTokens, v, &attrs);
        }
        let first = histogram(&a);
        let p = &first.data_points[0];
        assert_eq!(p.count, 8);
        assert_eq!(p.sum, Some(values.iter().sum()));
        assert_eq!(p.min, Some(0.));
        assert_eq!(p.max, Some(262145.));
        assert_eq!(p.bucket_counts, [2, 2, 1, 1, 0, 0, 0, 0, 1, 1]);
        assert_eq!(p.explicit_bounds, TOKENS);
        let second = histogram(&a);
        assert_eq!(second.data_points[0].count, p.count);
        assert_eq!(second.data_points[0].sum, p.sum);
        assert_eq!(
            second.data_points[0].start_time_unix_nano,
            p.start_time_unix_nano
        );
    }
    #[test]
    fn burst_tail_is_flushed_on_idle_unwind_and_instance_switch() {
        let a = Aggregates::new(2);
        let b = Aggregates::new(2);
        let attrs = [KeyValue::new("route", "/tail")];
        {
            let _batch = LaneBatch::begin();
            a.record(HistogramId::RequestTokens, 1., &attrs);
            assert!(snapshot(&a).is_empty());
            b.record(HistogramId::RequestTokens, 2., &attrs);
            assert_eq!(histogram(&a).data_points[0].sum, Some(1.));
        }
        assert_eq!(histogram(&b).data_points[0].sum, Some(2.));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _batch = LaneBatch::begin();
            a.record(HistogramId::RequestTokens, 3., &attrs);
            panic!("exercise unwind flush");
        }));
        assert_eq!(histogram(&a).data_points[0].sum, Some(4.));
    }
    #[test]
    fn concurrent_lanes_preserve_all_buckets_sums_and_global_cardinality() {
        let a = Aggregates::new(2);
        let workers = (0..4)
            .map(|_| {
                let a = a.clone();
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        let _batch = LaneBatch::begin();
                        for i in 0..24 {
                            let attrs = [KeyValue::new("route", format!("/lane/{i}"))];
                            a.record(HistogramId::RequestTokens, (i + 1) as f64, &attrs);
                            a.add(CounterId::Tokens, (i + 1) as u64, &attrs);
                        }
                    }
                })
            })
            .collect::<Vec<_>>();
        for worker in workers {
            worker.join().unwrap();
        }
        let h = histogram(&a);
        assert_eq!(h.data_points.len(), 3);
        assert_eq!(h.data_points.iter().map(|p| p.count).sum::<u64>(), 960);
        assert_eq!(
            h.data_points.iter().filter_map(|p| p.sum).sum::<f64>(),
            12000.
        );
        assert!(
            h.data_points
                .iter()
                .all(|p| p.bucket_counts.iter().sum::<u64>() == p.count)
        );
        let Data::Sum(c) = snapshot(&a)
            .into_iter()
            .find(|m| m.name.ends_with(".tokens") && matches!(m.data, Some(Data::Sum(_))))
            .unwrap()
            .data
            .unwrap()
        else {
            panic!("sum")
        };
        assert_eq!(c.data_points.len(), 3);
        assert_eq!(
            c.data_points
                .iter()
                .map(|p| match p.value {
                    Some(Value::AsInt(n)) => n,
                    _ => panic!("integer"),
                })
                .sum::<i64>(),
            12000
        );
    }
    #[test]
    fn zero_counter_measurements_and_attribute_order_are_preserved() {
        let a = Aggregates::new(1);
        a.add(
            CounterId::Tokens,
            0,
            &[KeyValue::new("route", "/a"), KeyValue::new("type", "input")],
        );
        a.add(
            CounterId::Tokens,
            7,
            &[KeyValue::new("type", "input"), KeyValue::new("route", "/a")],
        );
        a.add(CounterId::Tokens, 0, &[KeyValue::new("route", "/overflow")]);
        let Data::Sum(c) = snapshot(&a).pop().unwrap().data.unwrap() else {
            panic!("sum")
        };
        assert_eq!(c.data_points.len(), 2);
        assert_eq!(
            c.data_points
                .iter()
                .map(|p| match p.value {
                    Some(Value::AsInt(n)) => n,
                    _ => panic!("integer"),
                })
                .sum::<i64>(),
            7
        );
    }
}
