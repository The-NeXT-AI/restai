//! Numeric atomics and bounded lane caches; warm admission has no locks, allocation or IO.
use super::{RateConfig, Rejection};
use crate::{Error, Result};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
const RETRIES: usize = 16;

pub struct Gcra {
    tat: AtomicU64,
    interval: u64,
    tolerance: u64,
}
impl Gcra {
    pub fn new(c: &RateConfig) -> Result<Self> {
        if c.requests == 0 || c.period_ms == 0 {
            return Err(Error::Config("zero GCRA rate".into()));
        }
        let ns = c
            .period_ms
            .checked_mul(1_000_000)
            .ok_or_else(|| Error::Config("GCRA interval overflow".into()))?;
        let interval = ns.div_ceil(c.requests).max(1);
        let tolerance = interval
            .checked_mul(u64::from(c.burst_extra))
            .ok_or_else(|| Error::Config("GCRA burst overflow".into()))?;
        Ok(Self {
            tat: AtomicU64::new(0),
            interval,
            tolerance,
        })
    }
    #[inline]
    pub fn admit(&self, now: u64) -> std::result::Result<(), Rejection> {
        let mut old = self.tat.load(Relaxed);
        for _ in 0..RETRIES {
            let eligible = old.saturating_sub(self.tolerance);
            if now < eligible {
                return Err(Rejection::Rate {
                    retry_after: (eligible - now).div_ceil(1_000_000_000).max(1),
                });
            }
            let next = old
                .max(now)
                .checked_add(self.interval)
                .ok_or(Rejection::Unavailable)?;
            match self.tat.compare_exchange_weak(old, next, Relaxed, Relaxed) {
                Ok(_) => return Ok(()),
                Err(v) => old = v,
            }
        }
        Err(Rejection::Contended)
    }
}
#[repr(align(128))]
pub(crate) struct RateSlice(Gcra);
pub(crate) enum Rate {
    Shared(Gcra),
    Sliced(Vec<RateSlice>),
}
impl Rate {
    pub(crate) fn new(c: &RateConfig) -> Result<Self> {
        if c.worker_slices <= 1 {
            return Gcra::new(c).map(Self::Shared);
        }
        let n = u64::from(c.worker_slices);
        let capacity = u64::from(c.burst_extra) + 1;
        if n > 64 || c.requests < n || capacity < n {
            return Err(Error::Config(
                "worker_slices requires 2..=64 positive rate/burst shares".into(),
            ));
        }
        let mut slices = Vec::with_capacity(n as usize);
        for i in 0..n {
            let requests = c.requests / n + u64::from(i < c.requests % n);
            let cap = capacity / n + u64::from(i < capacity % n);
            slices.push(RateSlice(Gcra::new(&RateConfig {
                worker_slices: 0,
                requests,
                period_ms: c.period_ms,
                burst_extra: (cap - 1) as u32,
            })?));
        }
        Ok(Self::Sliced(slices))
    }
    #[inline]
    pub(crate) fn admit(&self, now: u64, lane: usize) -> std::result::Result<(), Rejection> {
        match self {
            Self::Shared(g) => g.admit(now),
            Self::Sliced(s) => s[lane % s.len()].0.admit(now),
        }
    }
}
// Block ownership moves infrequently through the root. Cross-thread Drop is safe.
static COUNTER_ID: AtomicU64 = AtomicU64::new(1);
struct SlotPool {
    id: u64,
    free: AtomicUsize,
    block: usize,
}
pub(crate) struct Counter(std::sync::Arc<SlotPool>);
struct LaneSlots {
    pool: std::sync::Arc<SlotPool>,
    free: AtomicUsize,
    assigned: AtomicUsize,
}
enum PermitKind {
    Shared(std::sync::Arc<SlotPool>),
    Lane(std::sync::Arc<LaneSlots>),
}
pub(crate) struct CounterPermit(PermitKind);
thread_local! {static SLOT_CACHE:std::cell::RefCell<std::collections::HashMap<u64,std::sync::Arc<LaneSlots>>>=std::cell::RefCell::new(std::collections::HashMap::new());}
impl Counter {
    pub(crate) fn new(limit: usize) -> Self {
        Self(std::sync::Arc::new(SlotPool {
            id: COUNTER_ID.fetch_add(1, Relaxed),
            free: AtomicUsize::new(limit),
            block: if limit < 64 { 1 } else { 8 },
        }))
    }
    fn shared(&self) -> std::result::Result<CounterPermit, Rejection> {
        let mut free = self.0.free.load(Relaxed);
        for _ in 0..RETRIES {
            if free == 0 {
                return Err(Rejection::Concurrency);
            }
            match self
                .0
                .free
                .compare_exchange_weak(free, free - 1, Relaxed, Relaxed)
            {
                Ok(_) => return Ok(CounterPermit(PermitKind::Shared(self.0.clone()))),
                Err(v) => free = v,
            }
        }
        Err(Rejection::Contended)
    }
    pub(crate) fn acquire(&self) -> std::result::Result<CounterPermit, Rejection> {
        if self.0.block == 1 {
            return self.shared();
        }
        SLOT_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if !cache.contains_key(&self.0.id) {
                // A large uniform tenant set must not allocate on every cache eviction.
                if cache.len() >= 256 {
                    return self.shared();
                }
                cache.insert(
                    self.0.id,
                    std::sync::Arc::new(LaneSlots {
                        pool: self.0.clone(),
                        free: AtomicUsize::new(0),
                        assigned: AtomicUsize::new(0),
                    }),
                );
            }
            let lane = cache.get(&self.0.id).expect("inserted lane");
            let mut free = lane.free.load(Relaxed);
            let mut taken = false;
            for _ in 0..RETRIES {
                if free == 0 {
                    break;
                }
                match lane
                    .free
                    .compare_exchange_weak(free, free - 1, Relaxed, Relaxed)
                {
                    Ok(_) => {
                        taken = true;
                        break;
                    }
                    Err(v) => free = v,
                }
            }
            if !taken && free > 0 {
                return Err(Rejection::Contended);
            }
            if !taken {
                let mut available = self.0.free.load(Relaxed);
                let mut got = 0;
                for _ in 0..RETRIES {
                    if available == 0 {
                        return Err(Rejection::Concurrency);
                    }
                    let n = available.min(self.0.block);
                    match self.0.free.compare_exchange_weak(
                        available,
                        available - n,
                        Relaxed,
                        Relaxed,
                    ) {
                        Ok(_) => {
                            got = n;
                            break;
                        }
                        Err(v) => available = v,
                    }
                }
                if got == 0 {
                    return Err(Rejection::Contended);
                }
                lane.assigned.fetch_add(got, Relaxed);
                lane.free.fetch_add(got - 1, Relaxed);
            }
            Ok(CounterPermit(PermitKind::Lane(lane.clone())))
        })
    }
}
impl Drop for CounterPermit {
    fn drop(&mut self) {
        let lane = match &self.0 {
            PermitKind::Shared(pool) => {
                pool.free.fetch_add(1, Relaxed);
                return;
            }
            PermitKind::Lane(lane) => lane,
        };
        lane.free.fetch_add(1, Relaxed);
        if lane.assigned.load(Relaxed) > lane.free.load(Relaxed) {
            return;
        }
        let free = lane.free.swap(0, Relaxed);
        if free > 0 {
            lane.assigned.fetch_sub(free, Relaxed);
            lane.pool.free.fetch_add(free, Relaxed);
        }
    }
}

impl Drop for LaneSlots {
    fn drop(&mut self) {
        let assigned = self.assigned.load(Relaxed);
        self.pool.free.fetch_add(assigned, Relaxed);
    }
}
/// Explicit fixed, monotonic 60s window, NOT rolling TPM. Refund only its origin window.
pub(crate) struct TokenWindow {
    packed: AtomicU64,
    capacity: u32,
}
impl TokenWindow {
    pub(crate) fn new(capacity: u32) -> Self {
        Self {
            packed: AtomicU64::new(u64::from(capacity)),
            capacity,
        }
    }
    pub(crate) fn reserve(&self, now_ns: u64, tokens: u64) -> std::result::Result<u32, Rejection> {
        let epoch = u32::try_from(now_ns / 60_000_000_000).map_err(|_| Rejection::Unavailable)?;
        let cost = u32::try_from(tokens).map_err(|_| Rejection::TokenQuota)?;
        let mut old = self.packed.load(Relaxed);
        for _ in 0..RETRIES {
            let old_epoch = (old >> 32) as u32;
            // An older sampled request must not reset a newer window backwards.
            if epoch < old_epoch {
                return Err(Rejection::Unavailable);
            }
            let free = if epoch == old_epoch {
                old as u32
            } else {
                self.capacity
            };
            if cost > free {
                return Err(Rejection::TokenQuota);
            }
            let new = (u64::from(epoch) << 32) | u64::from(free - cost);
            match self
                .packed
                .compare_exchange_weak(old, new, Relaxed, Relaxed)
            {
                Ok(_) => return Ok(epoch),
                Err(v) => old = v,
            }
        }
        Err(Rejection::Contended)
    }
    pub(crate) fn refund(&self, epoch: u32, tokens: u64) {
        let mut old = self.packed.load(Relaxed);
        for _ in 0..RETRIES {
            if (old >> 32) as u32 != epoch {
                return;
            }
            let free = (old as u32)
                .saturating_add(tokens.min(u64::from(u32::MAX)) as u32)
                .min(self.capacity);
            let new = (u64::from(epoch) << 32) | u64::from(free);
            match self
                .packed
                .compare_exchange_weak(old, new, Relaxed, Relaxed)
            {
                Ok(_) => return,
                Err(v) => old = v,
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn burst_and_retry() {
        let g = Gcra::new(&RateConfig {
            worker_slices: 0,
            requests: 1,
            period_ms: 1000,
            burst_extra: 2,
        })
        .unwrap();
        for _ in 0..3 {
            g.admit(0).unwrap();
        }
        assert!(matches!(
            g.admit(0),
            Err(Rejection::Rate { retry_after: 1 })
        ));
        g.admit(1_000_000_000).unwrap();
    }
    #[test]
    fn threaded_limit_never_multiplies() {
        let g = std::sync::Arc::new(
            Gcra::new(&RateConfig {
                worker_slices: 0,
                requests: 1,
                period_ms: 1000,
                burst_extra: 63,
            })
            .unwrap(),
        );
        let n = std::thread::scope(|s| {
            let jobs: Vec<_> = (0..8)
                .map(|_| s.spawn(|| (0..1000).filter(|_| g.admit(0).is_ok()).count()))
                .collect();
            jobs.into_iter().map(|j| j.join().unwrap()).sum::<usize>()
        });
        assert!(n <= 64);
        assert!(n > 0);
    }
    #[test]
    fn refund_stays_in_original_window() {
        let w = TokenWindow::new(10);
        let e = w.reserve(0, 8).unwrap();
        assert!(w.reserve(0, 3).is_err());
        w.refund(e, 3);
        w.reserve(0, 5).unwrap();
        w.reserve(60_000_000_000, 10).unwrap();
        w.refund(e, 8);
        assert!(w.reserve(60_000_000_000, 1).is_err());
        assert!(w.reserve(0, 1).is_err());
    }
}

#[cfg(test)]
mod block_tests {
    use super::*;
    #[test]
    fn slot_blocks_do_not_multiply_global_capacity() {
        let c = std::sync::Arc::new(Counter::new(64));
        let held = std::sync::Arc::new(std::sync::Barrier::new(9));
        let released = std::sync::Arc::new(std::sync::Barrier::new(9));
        let total = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let c = c.clone();
                let held = held.clone();
                let released = released.clone();
                let total = &total;
                scope.spawn(move || {
                    let mut permits = Vec::new();
                    for _ in 0..64 {
                        if let Ok(p) = c.acquire() {
                            permits.push(p);
                        }
                    }
                    total.fetch_add(permits.len(), Relaxed);
                    held.wait();
                    released.wait();
                    drop(permits);
                });
            }
            held.wait();
            assert!(total.load(Relaxed) <= 64);
            released.wait();
        });
        let mut permits = Vec::new();
        for _ in 0..64 {
            permits.push(c.acquire().unwrap());
        }
        assert!(c.acquire().is_err());
        drop(permits);
        assert!(c.acquire().is_ok());
    }
    #[test]
    fn permit_can_drop_on_other_thread() {
        let c = Counter::new(1);
        let p = c.acquire().unwrap();
        assert!(c.acquire().is_err());
        std::thread::spawn(move || drop(p)).join().unwrap();
        assert!(c.acquire().is_ok());
    }
}

#[cfg(test)]
mod slice_tests {
    use super::*;
    #[test]
    fn worker_slices_split_capacity_including_first_request() {
        let rate = Rate::new(&RateConfig {
            worker_slices: 8,
            requests: 800,
            period_ms: 1000,
            burst_extra: 10,
        })
        .unwrap();
        let mut allowed = 0;
        for lane in 0..8 {
            for _ in 0..20 {
                allowed += usize::from(rate.admit(0, lane).is_ok());
            }
        }
        assert_eq!(allowed, 11);
    }
    #[test]
    fn invalid_slices_do_not_silently_multiply_limits() {
        assert!(
            Rate::new(&RateConfig {
                worker_slices: 8,
                requests: 800,
                period_ms: 1000,
                burst_extra: 0
            })
            .is_err()
        );
    }
}
