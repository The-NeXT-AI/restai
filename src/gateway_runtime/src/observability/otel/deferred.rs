//! Instance-local, bounded per-request mailboxes. No exporter runs on a reactor.
//! Saturation invalidates optional observations and is explicitly counted. It
//! never runs parsers or SDK aggregation on the caller. Consumers drain ready
//! bursts immediately; there is no deliberate wait to collect a bigger batch.
//! Benchmarks require zero overflow.
use crate::{Error, Result};
use serde::Serialize;
#[cfg(test)]
use std::sync::Mutex;
use std::{
    cell::Cell,
    collections::VecDeque,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::*, fence},
    },
    time::{Duration, Instant},
};
const REQUESTS: usize = 1024;
const SEALED: usize = 1usize << (usize::BITS - 1);
const COUNT: usize = SEALED - 1;
const JOBS: usize = 1024;
const WAIT_BUCKET_NS: [u64; 9] = [
    100_000, 250_000, 500_000, 1_000_000, 2_000_000, 5_000_000, 10_000_000, 25_000_000, 50_000_000,
];
const WAIT_BUCKETS: usize = WAIT_BUCKET_NS.len() + 1;
#[cfg(test)]
const BYTES: usize = 4 * 1024 * 1024;
// Optional observations may be delivered one idle poll later, never timed from
// their processing time. Spend bounded background wakeups instead of forcing
// every foreground empty->ready publication through Thread::unpark/futex.
const IDLE_POLL: Duration = Duration::from_micros(50);
const EVENT_IDLE_FALLBACK: Duration = Duration::from_millis(2);
// Terminal delivery is async already. A bounded wake on the worker avoids
// putting an atomic exchange or unpark syscall on every producer completion.
const TERMINAL_IDLE_POLL: Duration = Duration::from_micros(250);
const HOT_TERMINAL_IDLE_POLLS: u8 = 16;
type Action = Box<dyn FnOnce() + Send>;
const STREAM_BATCH: usize = 16;
const RETURN_SLOTS: usize = 32;
const STREAM_WORK_SIZE: usize = std::mem::size_of::<super::performance::StreamWork>();
enum Work {
    Callback(Action),
    Stream(Vec<super::performance::StreamWork>),
}
struct Job {
    action: Work,
    bytes: usize,
}
thread_local! {
    static CURRENT: Cell<usize> = const { Cell::new(0) };
}
// Reserve the terminal storage in the existing mailbox allocation, not a fresh
// Box<FnOnce> containing a full Observation at request completion.
#[allow(clippy::large_enum_variant)]
enum Terminal {
    Callback(Action),
    Observation(super::super::metrics::Observation),
}
struct Enter(usize);
impl Drop for Enter {
    fn drop(&mut self) {
        CURRENT.with(|c| c.set(self.0));
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct DeferredStatus {
    pub pending_requests: usize,
    pub queued_jobs: usize,
    pub queued_bytes: usize,
    pub byte_capacity: usize,
    pub byte_budget_overflows: u64,
    pub job_budget_overflows: u64,
    pub stream_credit_waits: u64,
    pub stream_credit_wait_requests: u64,
    pub stream_credit_wait_total_ns: u64,
    pub stream_credit_wait_max_ns: u64,
    /// Noncumulative bins, in WAIT_BUCKET_NS order, plus a final overflow bin.
    pub stream_credit_wait_buckets: [u64; WAIT_BUCKETS],
    pub stream_credit_timeouts: u64,
    pub stream_terminal_reports: u64,
    pub stream_reclaimed_on_producer: u64,
    pub stream_reclaimed_on_worker: u64,
    pub stream_reclaimed_bytes_on_producer: u64,
    pub overflow_jobs: u64,
    pub rejected_requests: u64,
    pub panics: u64,
    pub shutdown_complete: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WakePolicy {
    Poll,
    Event,
    Split,
}
impl WakePolicy {
    pub(super) fn new(event: bool, terminal_poll: bool) -> Self {
        match (event, terminal_poll) {
            (false, _) => Self::Poll,
            (true, false) => Self::Event,
            (true, true) => Self::Split,
        }
    }
    fn notify(self, terminal_only: bool) -> bool {
        self == Self::Event || (self == Self::Split && !terminal_only)
    }
}
struct Lane {
    shared: Arc<Shared>,
}
pub(super) struct Worker {
    lanes: Box<[Lane]>,
    next: AtomicUsize,
}
impl Worker {
    pub fn new(
        byte_limit: usize,
        enable_wait: bool,
        reclaim: bool,
        wake_policy: WakePolicy,
    ) -> Result<Self> {
        let count = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 4));
        let mut lanes = Vec::with_capacity(count);
        for _ in 0..count {
            lanes.push(Lane::with_options(
                byte_limit,
                enable_wait,
                reclaim,
                wake_policy,
            )?);
        }
        Ok(Self {
            lanes: lanes.into_boxed_slice(),
            next: AtomicUsize::new(0),
        })
    }
    pub fn register(&self) -> Option<Arc<Mailbox>> {
        self.lanes[self.next.fetch_add(1, Relaxed) % self.lanes.len()].register()
    }
    pub fn reserve_owned(&self) -> Option<Ticket> {
        self.lanes[self.next.fetch_add(1, Relaxed) % self.lanes.len()].reserve_owned()
    }
    pub fn close(&self) {
        for lane in &self.lanes {
            lane.close();
        }
    }
    pub fn drain_until(&self, deadline: Instant) -> bool {
        self.close();
        self.lanes.iter().all(|lane| lane.drain_until(deadline))
    }
    pub fn status(&self) -> DeferredStatus {
        let mut result = DeferredStatus {
            pending_requests: 0,
            queued_jobs: 0,
            queued_bytes: 0,
            byte_capacity: 0,
            byte_budget_overflows: 0,
            job_budget_overflows: 0,
            stream_credit_waits: 0,
            stream_credit_wait_requests: 0,
            stream_credit_wait_total_ns: 0,
            stream_credit_wait_max_ns: 0,
            stream_credit_wait_buckets: [0; WAIT_BUCKETS],
            stream_credit_timeouts: 0,
            stream_terminal_reports: 0,
            stream_reclaimed_on_producer: 0,
            stream_reclaimed_on_worker: 0,
            stream_reclaimed_bytes_on_producer: 0,
            overflow_jobs: 0,
            rejected_requests: 0,
            panics: 0,
            shutdown_complete: true,
        };
        for lane in &self.lanes {
            let s = lane.status();
            result.pending_requests += s.pending_requests;
            result.queued_jobs += s.queued_jobs;
            result.queued_bytes += s.queued_bytes;
            result.byte_capacity += s.byte_capacity;
            result.byte_budget_overflows += s.byte_budget_overflows;
            result.job_budget_overflows += s.job_budget_overflows;
            result.stream_credit_waits += s.stream_credit_waits;
            result.stream_credit_wait_requests += s.stream_credit_wait_requests;
            result.stream_credit_wait_total_ns += s.stream_credit_wait_total_ns;
            result.stream_credit_wait_max_ns = result
                .stream_credit_wait_max_ns
                .max(s.stream_credit_wait_max_ns);
            for (a, b) in result
                .stream_credit_wait_buckets
                .iter_mut()
                .zip(s.stream_credit_wait_buckets)
            {
                *a += b;
            }
            result.stream_credit_timeouts += s.stream_credit_timeouts;
            result.stream_terminal_reports += s.stream_terminal_reports;
            result.stream_reclaimed_on_producer += s.stream_reclaimed_on_producer;
            result.stream_reclaimed_on_worker += s.stream_reclaimed_on_worker;
            result.stream_reclaimed_bytes_on_producer += s.stream_reclaimed_bytes_on_producer;
            result.overflow_jobs += s.overflow_jobs;
            result.rejected_requests += s.rejected_requests;
            result.panics += s.panics;
            result.shutdown_complete &= s.shutdown_complete;
        }
        result
    }
}
/// Credit for parser-owned JSON storage, in addition to queued shared bytes.
/// The known response length is reserved before selecting transparent forwarding.
pub(crate) struct Retained {
    shared: Arc<Shared>,
    bytes: usize,
}
impl Retained {
    pub fn grow(&mut self, bytes: usize) -> bool {
        if self
            .shared
            .bytes
            .fetch_update(AcqRel, Acquire, |n| {
                n.checked_add(bytes)
                    .filter(|n| *n <= self.shared.byte_limit)
            })
            .is_err()
        {
            self.shared.byte_overflow.fetch_add(1, Relaxed);
            return false;
        }
        self.bytes += bytes;
        true
    }
}
impl Retained {
    pub fn return_stream(mut self, buffer: bytes::Bytes) {
        debug_assert_eq!(self.bytes, buffer.len());
        if let Some(queue) = &self.shared.returned
            && self.shared.bytes.load(Relaxed) <= self.shared.byte_limit / 2
            && queue.buffers.push(buffer).is_ok()
        {
            self.bytes = 0;
        }
    }
}
impl Drop for Retained {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.shared.bytes.fetch_sub(self.bytes, Release);
            self.shared.notify_waiters();
        }
    }
}
struct Shared {
    ready: crossbeam_queue::ArrayQueue<Arc<Mailbox>>,
    terminals: crossbeam_queue::ArrayQueue<super::super::metrics::Observation>,
    owned_free: crossbeam_queue::ArrayQueue<Box<super::performance::OwnedSlot>>,
    pending: AtomicUsize,
    jobs: AtomicUsize,
    bytes: AtomicUsize,
    byte_limit: usize,
    byte_overflow: AtomicU64,
    job_overflow: AtomicU64,
    wait: Option<WaitSignals>,
    returned: Option<Returned>,
    stream_terminals: AtomicU64,
    stream_waits: AtomicU64,
    stream_wait_requests: AtomicU64,
    stream_wait_total_ns: AtomicU64,
    stream_wait_max_ns: AtomicU64,
    stream_wait_buckets: [AtomicU64; WAIT_BUCKETS],
    stream_timeouts: AtomicU64,
    overflow: AtomicU64,
    rejected: AtomicU64,
    panics: AtomicU64,
    closing: AtomicBool,
    wake_policy: WakePolicy,
    parked: AtomicBool,
    done: AtomicBool,
    thread: OnceLock<std::thread::Thread>,
}
struct Returned {
    buffers: crossbeam_queue::ArrayQueue<bytes::Bytes>,
    producer: AtomicU64,
    worker: AtomicU64,
    producer_bytes: AtomicU64,
}
impl Returned {
    fn new() -> Self {
        Self {
            buffers: crossbeam_queue::ArrayQueue::new(RETURN_SLOTS),
            producer: AtomicU64::new(0),
            worker: AtomicU64::new(0),
            producer_bytes: AtomicU64::new(0),
        }
    }
}
#[derive(Default)]
struct WaitSignals {
    count: AtomicUsize,
    released: tokio::sync::Notify,
}
#[derive(Clone, Copy)]
pub(super) enum StreamBudget {
    Bytes,
    Jobs,
}
impl Shared {
    #[inline]
    fn notify_waiters(&self) {
        if let Some(wait) = &self.wait {
            // Paired with the fence after waiter publication: the retry sees
            // this credit return or this thread observes the registered waiter.
            fence(SeqCst);
            if wait.count.load(Relaxed) != 0 {
                wait.released.notify_waiters();
            }
        }
    }
    fn reap_returned(&self, producer: bool, max: usize) {
        let Some(queue) = &self.returned else {
            return;
        };
        let mut bytes = 0;
        let mut count = 0;
        for _ in 0..max {
            let Some(buffer) = queue.buffers.pop() else {
                break;
            };
            bytes += buffer.len();
            count += 1;
            drop(buffer);
        }
        if count != 0 {
            self.bytes.fetch_sub(bytes, Release);
            if producer {
                queue.producer.fetch_add(count, Relaxed);
                queue.producer_bytes.fetch_add(bytes as u64, Relaxed);
            } else {
                queue.worker.fetch_add(count, Relaxed);
            }
            self.notify_waiters();
        }
    }
    fn wake_after_publish(&self, terminal_only: bool) {
        if self.wake_policy.notify(terminal_only)
            && self.parked.swap(false, AcqRel)
            && let Some(thread) = self.thread.get()
        {
            thread.unpark();
        }
    }
    fn spin_for_ready(&self) {
        // An active lane benefits from short polling between bursts instead
        // of always paying a scheduler park/wake round-trip.
        let until = Instant::now() + Duration::from_micros(8);
        while self.ready.is_empty()
            && self.terminals.is_empty()
            && !self.closing.load(Acquire)
            && Instant::now() < until
        {
            std::hint::spin_loop();
        }
    }
    fn park_until_work(&self, hot_terminal: bool) {
        // Pair the RMWs: a publish before parking is visible to the queue
        // recheck, and a publish afterward consumes the armed bit and wakes.
        self.parked.swap(true, AcqRel);
        if self.ready.is_empty()
            && self.terminals.is_empty()
            && !(self.closing.load(Acquire) && self.pending.load(Acquire) & COUNT == 0)
        {
            // Keep the previous idle credit-return deadline when a reclaim
            // buffer is outstanding; do not hold credit for the longer park.
            let timeout = if hot_terminal
                || self
                    .returned
                    .as_ref()
                    .is_some_and(|r| !r.buffers.is_empty())
            {
                IDLE_POLL
            } else if self.wake_policy == WakePolicy::Split {
                TERMINAL_IDLE_POLL
            } else {
                EVENT_IDLE_FALLBACK
            };
            std::thread::park_timeout(timeout);
        }
        self.parked.store(false, Release);
        if self.ready.is_empty() && self.terminals.is_empty() {
            self.reap_returned(false, RETURN_SLOTS);
        }
    }
    fn budget_overflow(&self, reason: StreamBudget) {
        match reason {
            StreamBudget::Bytes => &self.byte_overflow,
            StreamBudget::Jobs => &self.job_overflow,
        }
        .fetch_add(1, Relaxed);
    }
    fn reserve_bytes(&self, bytes: usize) -> std::result::Result<(), StreamBudget> {
        self.bytes
            .fetch_update(AcqRel, Acquire, |n| {
                n.checked_add(bytes).filter(|n| *n <= self.byte_limit)
            })
            .map(|_| ())
            .map_err(|_| StreamBudget::Bytes)
    }
    fn try_reserve(&self, bytes: usize) -> std::result::Result<(), StreamBudget> {
        if self
            .jobs
            .fetch_update(AcqRel, Acquire, |n| (n < JOBS).then_some(n + 1))
            .is_err()
        {
            return Err(StreamBudget::Jobs);
        }
        if let Err(reason) = self.reserve_bytes(bytes) {
            // A tentative reservation only returns a job, not bytes. The
            // only possible waiter to unblock is one at the job ceiling.
            if self.jobs.fetch_sub(1, Release) == JOBS {
                self.notify_waiters();
            }
            return Err(reason);
        }
        Ok(())
    }
    fn reserve(&self, bytes: usize) -> bool {
        match self.try_reserve(bytes) {
            Ok(()) => true,
            Err(reason) => {
                self.budget_overflow(reason);
                false
            }
        }
    }
}
pub(crate) struct Mailbox {
    shared: Arc<Shared>,
    inbox: parking_lot::Mutex<Inbox>,
    // 0=valid, 1=budget overflow, 2=worker panic. Internal locks need no
    // poisoning allocation: a caught panic explicitly invalidates this mailbox.
    failure: AtomicU8,
    waited: AtomicBool,
}
/// The wait keeps no queue credit. Accounting includes cancellation, and
/// dropping the future always unregisters it from the release fast path.
pub(super) struct CreditWait<'a> {
    shared: &'a Shared,
    signals: &'a WaitSignals,
    started: Instant,
}
impl CreditWait<'_> {
    pub fn notify(&self) -> &tokio::sync::Notify {
        &self.signals.released
    }
}
impl Drop for CreditWait<'_> {
    fn drop(&mut self) {
        self.signals.count.fetch_sub(1, Relaxed);
        let elapsed = self.started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let bucket = WAIT_BUCKET_NS.partition_point(|limit| *limit < elapsed);
        self.shared.stream_wait_total_ns.fetch_add(elapsed, Relaxed);
        self.shared.stream_wait_max_ns.fetch_max(elapsed, Relaxed);
        self.shared.stream_wait_buckets[bucket].fetch_add(1, Relaxed);
    }
}

#[derive(Default)]
struct Inbox {
    jobs: VecDeque<Job>,
    terminal: Option<Terminal>,
    sealed: bool,
    // True while queued OR executing. Only the owner lane runs a mailbox.
    // Clearing this and publishing more work use the same mutex, so a producer
    // cannot lose a wake or enqueue the mailbox twice.
    scheduled: bool,
}
impl Lane {
    #[cfg(test)]
    pub fn new() -> Result<Self> {
        Self::with_budget(BYTES)
    }
    #[cfg(test)]
    fn with_budget(byte_limit: usize) -> Result<Self> {
        Self::with_waits(byte_limit, false)
    }
    #[cfg(test)]
    fn with_waits(byte_limit: usize, enable_wait: bool) -> Result<Self> {
        Self::with_options(byte_limit, enable_wait, false, WakePolicy::Poll)
    }
    fn with_options(
        byte_limit: usize,
        enable_wait: bool,
        reclaim: bool,
        wake_policy: WakePolicy,
    ) -> Result<Self> {
        let owned_free = crossbeam_queue::ArrayQueue::new(REQUESTS);
        for _ in 0..REQUESTS {
            assert!(
                owned_free
                    .push(Box::new(super::performance::OwnedSlot::empty()))
                    .is_ok()
            );
        }
        let shared = Arc::new(Shared {
            ready: crossbeam_queue::ArrayQueue::new(REQUESTS),
            terminals: crossbeam_queue::ArrayQueue::new(REQUESTS),
            owned_free,
            pending: AtomicUsize::new(0),
            jobs: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            byte_limit,
            byte_overflow: AtomicU64::new(0),
            job_overflow: AtomicU64::new(0),
            wait: enable_wait.then(WaitSignals::default),
            returned: reclaim.then(Returned::new),
            stream_terminals: AtomicU64::new(0),
            stream_waits: AtomicU64::new(0),
            stream_wait_requests: AtomicU64::new(0),
            stream_wait_total_ns: AtomicU64::new(0),
            stream_wait_max_ns: AtomicU64::new(0),
            stream_wait_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            stream_timeouts: AtomicU64::new(0),
            overflow: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            panics: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            wake_policy,
            parked: AtomicBool::new(false),
            done: AtomicBool::new(false),
            thread: OnceLock::new(),
        });
        let s = shared.clone();
        std::thread::Builder::new()
            .name("restai-observation".into())
            .spawn(move || {
                let _ = s.thread.set(std::thread::current());
                let mut hot_terminal_polls = 0u8;
                loop {
                    let batch = super::aggregate::LaneBatch::begin();
                    let mut processed = false;
                    // Both kinds share admission credit. Owned JSON terminals
                    // contain no mailbox, closure, or per-request shared allocation.
                    for _ in 0..64 {
                        let Some(mut observation) = s.terminals.pop() else {
                            break;
                        };
                        processed = true;
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            observation.complete()
                        }))
                        .is_err()
                        {
                            s.panics.fetch_add(1, Relaxed);
                        }
                    }
                    if processed && s.wake_policy == WakePolicy::Split {
                        // Only owned completions arm the hot period. Sparse
                        // ordinary stream fragments keep the cold policy.
                        hot_terminal_polls = HOT_TERMINAL_IDLE_POLLS;
                    }
                    for _ in 0..64 {
                        let Some(task) = s.ready.pop() else { break };
                        processed |= task.drain(64);
                    }
                    // Publish every exact lane aggregate before sleeping or
                    // marking drained; shutdown's final export sees the tail.
                    drop(batch);
                    if s.closing.load(Acquire) && s.pending.load(Acquire) & COUNT == 0 {
                        s.reap_returned(false, RETURN_SLOTS);
                        s.done.store(true, Release);
                        break;
                    }
                    if !processed {
                        if s.wake_policy != WakePolicy::Poll {
                            let hot = hot_terminal_polls != 0;
                            if hot {
                                hot_terminal_polls -= 1;
                                s.spin_for_ready();
                            }
                            s.park_until_work(hot);
                            continue;
                        }
                        s.spin_for_ready();
                        // A publish racing this check cannot be stranded:
                        // the bounded idle timeout rechecks both ready queues.
                        // Do not wait to form a batch or run optional work on
                        // producers. close() still signals an immediate wake.
                        if s.ready.is_empty() && s.terminals.is_empty() {
                            std::thread::park_timeout(IDLE_POLL);
                            // If there is no further producer, release remaining
                            // entries at idle. No remote buffer survives drain.
                            if s.ready.is_empty() && s.terminals.is_empty() {
                                s.reap_returned(false, RETURN_SLOTS);
                            }
                        }
                    }
                }
            })
            .map_err(|_| Error::Config("cannot start observation worker".into()))?;
        Ok(Self { shared })
    }
    fn reserve_owned(&self) -> Option<Ticket> {
        let s = &self.shared;
        if s.pending
            .fetch_update(AcqRel, Acquire, |n| (n < REQUESTS).then_some(n + 1))
            .is_err()
        {
            s.rejected.fetch_add(1, Relaxed);
            return None;
        }
        Some(Ticket {
            shared: Some(s.clone()),
        })
    }
    pub fn register(&self) -> Option<Arc<Mailbox>> {
        let s = &self.shared;
        // The closed bit and admission count share one atomic, so close()
        // cannot observe zero and exit while a racing register() is accepted.
        if s.pending
            .fetch_update(AcqRel, Acquire, |n| (n < REQUESTS).then_some(n + 1))
            .is_err()
        {
            s.rejected.fetch_add(1, Relaxed);
            return None;
        }
        let task = Arc::new(Mailbox {
            shared: s.clone(),
            inbox: parking_lot::Mutex::new(Inbox::default()),
            failure: AtomicU8::new(0),
            waited: AtomicBool::new(false),
        });
        Some(task)
    }
    pub fn close(&self) {
        self.shared.pending.fetch_or(SEALED, AcqRel);
        self.shared.closing.store(true, Release);
        // Shutdown wakes an idle consumer immediately, without waiting for polling.
        if let Some(t) = self.shared.thread.get() {
            t.unpark();
        }
    }
    pub fn drain_until(&self, deadline: Instant) -> bool {
        self.close();
        while !self.shared.done.load(Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.shared.done.load(Acquire) && self.shared.panics.load(Relaxed) == 0
    }
    pub fn status(&self) -> DeferredStatus {
        let s = &self.shared;
        DeferredStatus {
            pending_requests: s.pending.load(Acquire) & COUNT,
            queued_jobs: s.jobs.load(Acquire),
            queued_bytes: s.bytes.load(Acquire),
            byte_capacity: s.byte_limit,
            byte_budget_overflows: s.byte_overflow.load(Relaxed),
            job_budget_overflows: s.job_overflow.load(Relaxed),
            stream_credit_waits: s.stream_waits.load(Relaxed),
            stream_credit_wait_requests: s.stream_wait_requests.load(Relaxed),
            stream_credit_wait_total_ns: s.stream_wait_total_ns.load(Relaxed),
            stream_credit_wait_max_ns: s.stream_wait_max_ns.load(Relaxed),
            stream_credit_wait_buckets: std::array::from_fn(|i| {
                s.stream_wait_buckets[i].load(Relaxed)
            }),
            stream_credit_timeouts: s.stream_timeouts.load(Relaxed),
            stream_terminal_reports: s.stream_terminals.load(Relaxed),
            stream_reclaimed_on_producer: s
                .returned
                .as_ref()
                .map_or(0, |q| q.producer.load(Relaxed)),
            stream_reclaimed_on_worker: s.returned.as_ref().map_or(0, |q| q.worker.load(Relaxed)),
            stream_reclaimed_bytes_on_producer: s
                .returned
                .as_ref()
                .map_or(0, |q| q.producer_bytes.load(Relaxed)),
            overflow_jobs: s.overflow.load(Relaxed),
            rejected_requests: s.rejected.load(Relaxed),
            panics: s.panics.load(Relaxed),
            shutdown_complete: s.done.load(Acquire),
        }
    }
}
/// Admission is reserved once and moves with an owned terminal. Promotion to
/// a streaming mailbox transfers the SAME credit, including during close().
#[derive(Default)]
pub(crate) struct Ticket {
    shared: Option<Arc<Shared>>,
}
impl Ticket {
    pub fn admitted(&self) -> bool {
        self.shared.is_some()
    }
    pub fn checkout_owned(&self) -> Box<super::performance::OwnedSlot> {
        self.shared
            .as_ref()
            .expect("live ticket")
            .owned_free
            .pop()
            .expect("admission reserves an owned slot")
    }
    pub fn recycle_owned(&self, slot: Box<super::performance::OwnedSlot>) {
        debug_assert!(slot.is_empty());
        assert!(
            self.shared
                .as_ref()
                .expect("live ticket")
                .owned_free
                .push(slot)
                .is_ok()
        );
    }
    pub fn retain(&self, bytes: usize) -> Option<Retained> {
        let s = self.shared.as_ref().expect("live ticket");
        if s.bytes
            .fetch_update(AcqRel, Acquire, |n| {
                n.checked_add(bytes).filter(|n| *n <= s.byte_limit)
            })
            .is_err()
        {
            s.byte_overflow.fetch_add(1, Relaxed);
            return None;
        }
        Some(Retained {
            shared: s.clone(),
            bytes,
        })
    }
    /// Failed speculation is not a loss; the normal mailbox handles retry.
    pub fn try_retain_stream(&self, bytes: usize) -> Option<Retained> {
        let s = self.shared.as_ref()?;
        s.reap_returned(true, 2);
        s.reserve_bytes(bytes).ok()?;
        Some(Retained {
            shared: s.clone(),
            bytes,
        })
    }
    pub fn stream_terminal(&self) {
        if let Some(s) = &self.shared {
            s.stream_terminals.fetch_add(1, Relaxed);
        }
    }
    pub fn overflow(&self) {
        self.shared
            .as_ref()
            .expect("live ticket")
            .overflow
            .fetch_add(1, Relaxed);
    }
    pub fn into_mailbox(mut self) -> Arc<Mailbox> {
        Arc::new(Mailbox {
            shared: self.shared.take().expect("live ticket"),
            inbox: parking_lot::Mutex::new(Inbox::default()),
            failure: AtomicU8::new(0),
            waited: AtomicBool::new(false),
        })
    }
    pub fn finish_observation(completion: super::super::metrics::Observation) {
        let shared = completion
            .owned
            .as_ref()
            .expect("owned observation")
            .ticket
            .shared
            .as_ref()
            .expect("live ticket")
            .clone();
        // Combined live admission bounds this queue as well as legacy mailboxes.
        assert!(shared.terminals.push(completion).is_ok());
        shared.wake_after_publish(true);
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(s) = &self.shared {
            s.pending.fetch_sub(1, Release);
            if s.closing.load(Acquire)
                && let Some(t) = s.thread.get()
            {
                t.unpark();
            }
        }
    }
}
impl Mailbox {
    fn schedule(self: &Arc<Self>, inbox: &mut Inbox, terminal_only: bool) {
        if !inbox.scheduled {
            inbox.scheduled = true;
            // Admission bounds ALL live mailboxes to REQUESTS, and the flag
            // permits at most one ready entry per live mailbox.
            assert!(self.shared.ready.push(self.clone()).is_ok());
            self.shared.wake_after_publish(terminal_only);
        }
    }
    #[cfg(test)]
    pub fn start(self: &Arc<Self>, action: impl FnOnce() + Send + 'static) {
        self.submit(0, action);
    }
    pub fn invalidate(&self) {
        if self.failure.compare_exchange(0, 1, AcqRel, Acquire).is_ok() {
            self.shared.overflow.fetch_add(1, Relaxed);
        }
    }
    pub fn retain(&self, bytes: usize) -> Option<Retained> {
        if self
            .shared
            .bytes
            .fetch_update(AcqRel, Acquire, |n| {
                n.checked_add(bytes)
                    .filter(|n| *n <= self.shared.byte_limit)
            })
            .is_err()
        {
            self.shared.byte_overflow.fetch_add(1, Relaxed);
            self.invalidate();
            return None;
        }
        Some(Retained {
            shared: self.shared.clone(),
            bytes,
        })
    }
    pub fn is_current(&self) -> bool {
        CURRENT.with(|c| c.get() == self as *const Self as usize)
    }
    fn enter(&self) -> Enter {
        Enter(CURRENT.with(|c| c.replace(self as *const Self as usize)))
    }
    fn run(&self, action: impl FnOnce()) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(action)).is_err() {
            self.failure.store(2, Release);
            self.shared.panics.fetch_add(1, Relaxed);
        }
    }
    pub fn submit(self: &Arc<Self>, bytes: usize, action: impl FnOnce() + Send + 'static) {
        if self.is_current() {
            action();
            return;
        }
        if self.failure.load(Acquire) != 0 {
            if self.failure.load(Relaxed) == 1 {
                self.shared.overflow.fetch_add(1, Relaxed);
            }
            return;
        }
        let bytes = bytes.saturating_add(std::mem::size_of_val(&action));
        if self.shared.reserve(bytes) {
            let mut inbox = self.inbox.lock();
            if !inbox.sealed {
                inbox.jobs.push_back(Job {
                    action: Work::Callback(Box::new(action)),
                    bytes,
                });
                self.schedule(&mut inbox, false);
                drop(inbox);
                return;
            }
            self.shared.bytes.fetch_sub(bytes, Release);
            self.shared.jobs.fetch_sub(1, Release);
            self.shared.notify_waiters();
            return;
        }
        self.failure.fetch_max(1, Release);
        self.shared.overflow.fetch_add(1, Relaxed);
        // Drop only optional observation work. The reserved terminal slot and
        // producer-captured status/end time remain available for finalization.
    }
    /// Only adjacent stream facts may share a job. Callbacks and terminals are
    /// FIFO barriers. Payload AND reserved vector capacity consume the original
    /// byte budget; batching neither waits nor increases lane capacity.
    pub(super) fn stream(self: &Arc<Self>, work: super::performance::StreamWork) {
        if let Err(reason) = self.try_stream(&mut Some(work), false) {
            self.stream_overflow(reason);
        }
    }
    pub(super) fn reap_on_producer(&self) {
        self.shared.reap_returned(true, 2);
    }
    pub(super) fn can_fit_stream(&self, payload: usize) -> bool {
        payload.saturating_add(2 * STREAM_WORK_SIZE) <= self.shared.byte_limit
    }
    pub(super) fn stream_overflow(&self, reason: StreamBudget) {
        self.shared.budget_overflow(reason);
        self.invalidate();
    }
    pub(super) fn stream_wait(&self) -> Option<CreditWait<'_>> {
        let signals = self.shared.wait.as_ref()?;
        signals.count.fetch_add(1, Relaxed);
        // Do not let the following budget recheck race past publication.
        fence(SeqCst);
        self.shared.stream_waits.fetch_add(1, Relaxed);
        if !self.waited.swap(true, Relaxed) {
            self.shared.stream_wait_requests.fetch_add(1, Relaxed);
        }
        Some(CreditWait {
            shared: &self.shared,
            signals,
            started: Instant::now(),
        })
    }
    pub(super) fn stream_timeout(&self, reason: StreamBudget) {
        self.shared.stream_timeouts.fetch_add(1, Relaxed);
        self.stream_overflow(reason);
    }
    /// On saturation return the unqueued work to the caller, without counting
    /// loss until it actually drops. No credit or lock survives suspension.
    pub(super) fn try_stream(
        self: &Arc<Self>,
        work: &mut Option<super::performance::StreamWork>,
        resumed: bool,
    ) -> std::result::Result<(), StreamBudget> {
        if self.is_current() {
            work.take().expect("unqueued stream fact").run();
            return Ok(());
        }
        if self.failure.load(Acquire) != 0 {
            return Ok(());
        }
        let payload = work.as_ref().expect("unqueued stream fact").bytes();
        let mut inbox = self.inbox.lock();
        if inbox.sealed {
            return Ok(());
        }
        let mut take = || {
            let mut work = work.take().expect("unqueued stream fact");
            if resumed {
                work.refresh_delivery_time();
            }
            work
        };
        if let Some(Job {
            action: Work::Stream(batch),
            bytes,
        }) = inbox.jobs.back_mut()
            && batch.len() < STREAM_BATCH
        {
            let extra = if batch.len() == batch.capacity() {
                batch.capacity()
            } else {
                0
            };
            let cost = payload.saturating_add(extra * STREAM_WORK_SIZE);
            self.shared.reserve_bytes(cost)?;
            if extra != 0 {
                batch.reserve_exact(extra);
            }
            batch.push(take());
            *bytes += cost;
        } else {
            let bytes = payload.saturating_add(2 * STREAM_WORK_SIZE);
            self.shared.try_reserve(bytes)?;
            let mut batch = Vec::with_capacity(2);
            batch.push(take());
            inbox.jobs.push_back(Job {
                action: Work::Stream(batch),
                bytes,
            });
            self.schedule(&mut inbox, false);
        }
        Ok(())
    }
    pub fn overflowed(&self) -> bool {
        self.failure.load(Acquire) != 0
    }
    pub fn failure_reason(&self) -> Option<&'static str> {
        match self.failure.load(Acquire) {
            0 => None,
            2 => Some("observation_panic"),
            _ => Some("observation_overflow"),
        }
    }
    pub fn finish(self: &Arc<Self>, action: impl FnOnce() + Send + 'static) {
        let mut inbox = self.inbox.lock();
        if inbox.sealed {
            return;
        }
        // The terminal slot stays available even when the chunk budget is full.
        inbox.sealed = true;
        inbox.terminal = Some(Terminal::Callback(Box::new(action)));
        self.schedule(&mut inbox, true);
        drop(inbox);
    }
    pub fn finish_observation(self: &Arc<Self>, completion: super::super::metrics::Observation) {
        let mut inbox = self.inbox.lock();
        if inbox.sealed {
            // A duplicated real completion is a visible invariant violation, not
            // silent loss or recursive Drop finalization. Normal fallback seals
            // remain idempotent through finish().
            self.invalidate();
            return;
        }
        inbox.sealed = true;
        inbox.terminal = Some(Terminal::Observation(completion));
        self.schedule(&mut inbox, true);
        drop(inbox);
    }
    fn drain(self: &Arc<Self>, mut limit: usize) -> bool {
        let _entered = self.enter();
        let mut processed = false;
        loop {
            let mut inbox = self.inbox.lock();
            if limit == 0 && !inbox.jobs.is_empty() {
                // Yield to other ready requests without ever scanning idle ones.
                assert!(self.shared.ready.push(self.clone()).is_ok());
                return processed;
            }
            let job = inbox.jobs.pop_front();
            let terminal = if job.is_none() {
                inbox.terminal.take()
            } else {
                None
            };
            if job.is_none() && terminal.is_none() {
                inbox.scheduled = false;
                return processed;
            }
            drop(inbox);
            if let Some(job) = job {
                let mut credit = job.bytes;
                if self.failure.load(Acquire) == 0 {
                    self.run(|| match job.action {
                        Work::Callback(action) => action(),
                        Work::Stream(batch) => {
                            if let Some(queue) = &self.shared.returned {
                                for work in batch {
                                    if let Some(buffer) = work.run_preserving_usage_buffer() {
                                        let bytes = buffer.len();
                                        // Under pressure prioritize prompt credit return
                                        // over moving the final drop to a producer.
                                        if self.shared.bytes.load(Relaxed)
                                            <= self.shared.byte_limit / 2
                                            && queue.buffers.push(buffer).is_ok()
                                        {
                                            // Transfer already-reserved payload credit,
                                            // even if a producer reaps immediately.
                                            credit -= bytes;
                                        }
                                    }
                                }
                            } else {
                                for work in batch {
                                    work.run();
                                }
                            }
                        }
                    });
                }
                self.shared.bytes.fetch_sub(credit, Release);
                self.shared.jobs.fetch_sub(1, Release);
                self.shared.notify_waiters();
                limit -= 1;
            }
            if let Some(terminal) = terminal {
                self.run(move || match terminal {
                    Terminal::Callback(action) => action(),
                    Terminal::Observation(mut observation) => observation.complete(),
                });
                self.shared.pending.fetch_sub(1, Release);
                return true;
            }
            processed = true;
        }
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    #[test]
    fn event_wake_drains_mailboxes_across_park_boundaries() {
        let lane = Lane::with_options(BYTES, true, false, WakePolicy::Event).unwrap();
        for i in 0..256 {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !lane.shared.parked.load(Acquire) && Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert!(lane.shared.parked.load(Acquire));
            let task = lane.register().unwrap();
            let (out, input) = mpsc::channel();
            task.finish(move || out.send(i).unwrap());
            assert_eq!(input.recv_timeout(Duration::from_secs(1)).unwrap(), i);
        }
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
        let status = lane.status();
        assert_eq!(
            (status.pending_requests, status.queued_bytes, status.panics),
            (0, 0, 0)
        );
    }
    #[test]
    fn split_wake_keeps_terminal_on_worker_and_drains_fifo() {
        assert!(!WakePolicy::new(false, true).notify(false));
        assert!(WakePolicy::Split.notify(false));
        assert!(!WakePolicy::Split.notify(true));
        assert!(WakePolicy::Event.notify(true));
        let lane = Lane::with_options(BYTES, true, true, WakePolicy::Split).unwrap();
        for i in 0..128 {
            let task = lane.register().unwrap();
            let (tx, rx) = mpsc::channel();
            let first = tx.clone();
            if i % 2 == 0 {
                task.submit(0, move || first.send(1).unwrap());
            }
            task.finish(move || tx.send(2).unwrap());
            if i % 2 == 0 {
                assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 1);
            }
            assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 2);
        }
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
        let status = lane.status();
        assert_eq!(
            (
                status.pending_requests,
                status.queued_bytes,
                status.queued_jobs,
                status.panics
            ),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn byte_and_job_returns_notify_without_timer_or_lost_unpolled_wake() {
        use std::future::Future as _;
        use std::task::{Context, Poll, Wake, Waker};
        #[derive(Default)]
        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let lane = Lane::with_waits(BYTES, true).unwrap();
        let task = lane.register().unwrap();
        let credit = task.retain(BYTES).unwrap();
        let wait = task.stream_wait().unwrap();
        assert!(matches!(
            lane.shared.try_reserve(1),
            Err(StreamBudget::Bytes)
        ));
        assert_eq!(lane.status().queued_jobs, 0);
        let count = Arc::new(WakeCount::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut notified = std::pin::pin!(wait.notify().notified());
        assert_eq!(notified.as_mut().poll(&mut cx), Poll::Pending);
        drop(credit);
        assert_eq!(count.0.load(Relaxed), 1);
        assert_eq!(notified.as_mut().poll(&mut cx), Poll::Ready(()));
        for _ in 0..JOBS {
            assert!(lane.shared.try_reserve(0).is_ok());
        }
        assert!(matches!(
            lane.shared.try_reserve(0),
            Err(StreamBudget::Jobs)
        ));
        let mut raced = std::pin::pin!(wait.notify().notified());
        // Release after subscription but before the first poll.
        lane.shared.jobs.fetch_sub(JOBS, Release);
        lane.shared.notify_waiters();
        assert_eq!(raced.as_mut().poll(&mut cx), Poll::Ready(()));
        assert_eq!(lane.status().queued_jobs, 0);
        task.finish(|| {});
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
    }

    #[test]
    fn configured_byte_credit_is_shared_and_cannot_grow_past_the_bound() {
        for limit in [64 * 1024, 16 * 1024 * 1024] {
            let lane = Lane::with_budget(limit).unwrap();
            let a = lane.register().unwrap();
            let b = lane.register().unwrap();
            let mut credit = a.retain(limit / 2).unwrap();
            let other = b.retain(limit / 2).unwrap();
            assert!(!credit.grow(1));
            assert_eq!(lane.status().queued_bytes, limit);
            assert_eq!(lane.status().byte_capacity, limit);
            drop(other);
            assert!(credit.grow(limit / 2));
            drop(credit);
            a.finish(|| {});
            b.finish(|| {});
            assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
            assert_eq!(lane.status().queued_bytes, 0);
        }
    }
    #[test]
    fn idle_mailboxes_are_not_in_the_ready_queue() {
        let lane = Lane::new().unwrap();
        let task = lane.register().unwrap();
        assert!(lane.shared.ready.is_empty());
        assert!(!task.inbox.lock().scheduled);
        let (send, receive) = mpsc::channel();
        task.start(move || send.send(()).unwrap());
        receive.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while task.inbox.lock().scheduled && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(!task.inbox.lock().scheduled);
        assert!(lane.shared.ready.is_empty());
        task.finish(|| {});
        assert!(lane.drain_until(deadline));
    }
    #[test]
    fn isolated_publications_are_processed_without_a_producer_wakeup_or_close() {
        let lane = Lane::new().unwrap();
        for _ in 0..32 {
            // Let the consumer cross its recent-idle spin and enter timed park.
            std::thread::sleep(Duration::from_millis(1));
            let task = lane.register().unwrap();
            let (send, receive) = mpsc::channel();
            task.finish(move || send.send(()).unwrap());
            receive.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(!lane.shared.closing.load(Acquire));
        }
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
        assert_eq!(lane.status().pending_requests, 0);
        assert_eq!(lane.status().panics, 0);
    }
    #[test]
    fn concurrent_producers_preserve_fifo_and_exactly_once_terminals() {
        let lane = Arc::new(Lane::new().unwrap());
        let finished = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let lane = lane.clone();
                let finished = finished.clone();
                scope.spawn(move || {
                    for _ in 0..32 {
                        let task = lane.register().unwrap();
                        let order = Arc::new(AtomicUsize::new(0));
                        let start = order.clone();
                        task.start(move || assert_eq!(start.fetch_add(1, SeqCst), 0));
                        for n in 1..=2 {
                            let order = order.clone();
                            task.submit(0, move || assert_eq!(order.fetch_add(1, SeqCst), n));
                        }
                        let done = finished.clone();
                        task.finish(move || {
                            assert_eq!(order.load(SeqCst), 3);
                            done.fetch_add(1, SeqCst);
                        });
                        task.finish(|| panic!("duplicate terminal"));
                    }
                });
            }
        });
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(3)));
        assert_eq!(finished.load(SeqCst), 128);
        let status = lane.status();
        assert_eq!(status.pending_requests, 0);
        assert_eq!(status.queued_jobs, 0);
        assert_eq!(status.queued_bytes, 0);
        assert_eq!(status.overflow_jobs, 0);
        assert_eq!(status.rejected_requests, 0);
        assert_eq!(status.panics, 0);
    }
    #[test]
    fn slow_jobs_are_background_fifo_and_terminal_is_drained() {
        let lane = Lane::new().unwrap();
        let task = lane.register().unwrap();
        let (started, waiting) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        task.submit(0, move || {
            started
                .send(std::thread::current().name().unwrap().to_string())
                .unwrap();
            gate.recv().unwrap();
        });
        assert_eq!(
            waiting.recv_timeout(Duration::from_secs(2)).unwrap(),
            "restai-observation"
        );
        let order = Arc::new(Mutex::new(Vec::new()));
        let before = Instant::now();
        for i in 0..32 {
            let order = order.clone();
            task.submit(0, move || order.lock().unwrap().push(i));
        }
        let done = order.clone();
        task.finish(move || done.lock().unwrap().push(32));
        assert!(before.elapsed() < Duration::from_millis(100));
        assert_eq!(lane.status().pending_requests, 1);
        release.send(()).unwrap();
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
        assert_eq!(*order.lock().unwrap(), (0..=32).collect::<Vec<_>>());
        let s = lane.status();
        assert_eq!(s.queued_jobs, 0);
        assert_eq!(s.queued_bytes, 0);
        assert_eq!(s.overflow_jobs, 0);
    }
    #[test]
    fn oversized_job_never_waits_for_worker_and_preserves_terminal_slot() {
        let lane = Lane::new().unwrap();
        let task = lane.register().unwrap();
        let (started, waiting) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        task.submit(0, move || {
            started.send(()).unwrap();
            gate.recv().unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let before = Instant::now();
        task.submit(BYTES + 1, || panic!("overflowed job must not execute"));
        assert!(before.elapsed() < Duration::from_millis(100));
        assert!(task.overflowed());
        let finished = Arc::new(AtomicBool::new(false));
        let out = finished.clone();
        task.finish(move || out.store(true, Release));
        release.send(()).unwrap();
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
        assert!(finished.load(Acquire));
        assert_eq!(lane.status().overflow_jobs, 1);
        assert_eq!(lane.status().queued_bytes, 0);
    }
    #[test]
    fn json_retention_credit_and_terminal_slot_are_bounded() {
        let lane = Lane::new().unwrap();
        let task = lane.register().unwrap();
        let credit = task.retain(BYTES).unwrap();
        assert!(task.retain(1).is_none());
        assert_eq!(lane.status().queued_bytes, BYTES);
        drop(credit);
        task.finish(|| {});
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
        assert_eq!(lane.status().queued_bytes, 0);
        assert_eq!(lane.status().pending_requests, 0);
    }
    #[test]
    fn a_panicking_action_is_visible_but_cannot_strand_the_terminal() {
        let lane = Lane::new().unwrap();
        let task = lane.register().unwrap();
        task.submit(0, || panic!("intentional test panic"));
        task.finish(|| {});
        assert!(!lane.drain_until(Instant::now() + Duration::from_secs(2)));
        assert_eq!(lane.status().panics, 1);
        assert_eq!(task.failure_reason(), Some("observation_panic"));
        assert_eq!(lane.status().queued_jobs, 0);
        assert_eq!(lane.status().pending_requests, 0);
    }

    #[test]
    fn terminal_observation_uses_reserved_storage_without_allocating_a_closure() {
        use crate::observability::metrics::Observation;
        let lane = Lane::new().unwrap();
        let blocker = lane.register().unwrap();
        let (started, waiting) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        blocker.submit(0, move || {
            started.send(()).unwrap();
            gate.recv().unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let path: Arc<str> = "/terminal".into();
        let pending: Vec<_> = (0..32)
            .map(|id| {
                let mut observation =
                    Observation::new(id, path.clone(), None, None, 0, None, false);
                observation.finish(crate::state::Phase::Completed);
                (lane.register().unwrap(), observation)
            })
            .collect();
        let allocations = allocation_counter::measure(move || {
            for (task, observation) in pending {
                task.finish_observation(observation);
            }
        });
        assert_eq!(allocations.count_total, 0);
        blocker.finish(|| {});
        release.send(()).unwrap();
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(3)));
        let s = lane.status();
        assert_eq!(
            (
                s.pending_requests,
                s.queued_jobs,
                s.queued_bytes,
                s.panics,
                s.overflow_jobs
            ),
            (0, 0, 0, 0, 0)
        );
    }
    #[test]
    fn idle_boundary_and_concurrent_close_do_not_lose_published_work() {
        let lane = Arc::new(Lane::new().unwrap());
        let completed = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let lane = lane.clone();
                let completed = completed.clone();
                scope.spawn(move || {
                    for _ in 0..128 {
                        let task = lane.register().unwrap();
                        let (send, receive) = mpsc::sync_channel(1);
                        task.submit(0, move || send.send(()).unwrap());
                        receive.recv_timeout(Duration::from_secs(3)).unwrap();
                        let n = completed.clone();
                        task.finish(move || {
                            n.fetch_add(1, SeqCst);
                        });
                        std::thread::yield_now();
                    }
                });
            }
        });
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(3)));
        assert_eq!(completed.load(SeqCst), 512);
        assert!(lane.register().is_none());
        assert_eq!(lane.status().pending_requests, 0);
        assert_eq!(lane.status().panics, 0);

        for _ in 0..16 {
            let lane = Arc::new(Lane::new().unwrap());
            let barrier = Arc::new(std::sync::Barrier::new(3));
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    let lane = lane.clone();
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        for _ in 0..64 {
                            if let Some(task) = lane.register() {
                                task.finish(|| {});
                            }
                        }
                    });
                }
                barrier.wait();
                lane.close();
            });
            assert!(lane.drain_until(Instant::now() + Duration::from_secs(3)));
            assert_eq!(lane.status().pending_requests, 0);
            assert_eq!(lane.status().panics, 0);
        }
    }
}

#[cfg(test)]
mod owned_tests {
    use super::*;
    #[test]
    fn owned_and_mailbox_admission_share_one_bound_and_promote_after_close() {
        let lane = Lane::new().unwrap();
        let mut tickets = (0..REQUESTS)
            .map(|_| lane.reserve_owned().unwrap())
            .collect::<Vec<_>>();
        assert!(lane.reserve_owned().is_none());
        assert!(lane.register().is_none());
        let ticket = tickets.pop().unwrap();
        let slot = ticket.checkout_owned();
        assert!(slot.is_empty());
        ticket.recycle_owned(slot);
        lane.close();
        let mailbox = ticket.into_mailbox();
        mailbox.finish(|| {});
        drop(tickets);
        assert!(lane.drain_until(Instant::now() + Duration::from_secs(2)));
        assert_eq!(lane.status().pending_requests, 0);
        assert_eq!(lane.shared.owned_free.len(), REQUESTS);
    }
}
