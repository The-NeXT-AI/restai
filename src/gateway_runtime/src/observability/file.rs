//! Best-effort JSONL telemetry exporter. Never used as a financial journal.
use crate::{
    Error, Result,
    telemetry::{ReportQueue, RequestReport},
};
use std::{
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
const SEALED: usize = 1usize << (usize::BITS - 1);
const COUNT: usize = SEALED - 1;
pub(crate) struct FileReporter {
    pub(crate) path: PathBuf,
    pub(crate) capacity: usize,
    pub(crate) flush_ms: u64,
    queue: Arc<ReportQueue>,
    healthy: Arc<AtomicBool>,

    pending: Arc<AtomicUsize>,
    worker: std::thread::Thread,
}
impl FileReporter {
    pub(crate) fn new(path: PathBuf, capacity: usize, flush_ms: u64) -> Result<Arc<Self>> {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|_| Error::Config("cannot open telemetry report file".into()))?;
        if !file.metadata()?.is_file() {
            return Err(Error::Config(
                "telemetry sink must be a regular file".into(),
            ));
        }
        let queue = Arc::new(ReportQueue::new(capacity)?);
        let healthy = Arc::new(AtomicBool::new(true));

        let pending = Arc::new(AtomicUsize::new(0));
        let writing = pending.clone();
        let q = queue.clone();
        let h = healthy.clone();

        let worker = std::thread::Builder::new()
            .name("restai-telemetry".into())
            .spawn(move || write_reports(file, &q, &writing, &h, capacity, flush_ms))
            .map_err(|_| Error::Config("cannot start telemetry exporter".into()))?
            .thread()
            .clone();
        Ok(Arc::new(Self {
            path,
            capacity,
            flush_ms,
            queue,
            healthy,
            pending,
            worker,
        }))
    }
    pub(crate) fn healthy(&self) -> bool {
        self.healthy.load(Relaxed)
    }
    pub(crate) fn dropped(&self) -> u64 {
        self.queue.dropped()
    }
    pub(crate) fn pending(&self) -> usize {
        self.pending.load(Relaxed) & COUNT
    }
    pub(crate) fn close(&self) {
        self.pending.fetch_or(SEALED, Relaxed);
        self.worker.unpark();
    }
    pub(crate) fn push(&self, report: RequestReport) {
        if !self.healthy() {
            self.queue.record_drop();
            return;
        }
        let Ok(previous) = self.pending.fetch_update(Relaxed, Relaxed, |n| {
            (n & SEALED == 0 && n < self.capacity).then_some(n + 1)
        }) else {
            self.queue.record_drop();
            return;
        };
        if !self.queue.try_report(report) {
            self.pending.fetch_sub(1, Relaxed);
        } else if previous & COUNT == 0 {
            self.worker.unpark();
        }
    }
}
// Encoded lines share one contiguous reusable write buffer. Pending includes
// records still in that buffer, so shutdown/flush never reports unwritten data.
const REPORT_BATCH_BYTES: usize = 128 * 1024;
const REPORT_DEQUEUE_BATCH: usize = 256;

fn write_reports(
    mut writer: impl Write,
    queue: &ReportQueue,
    pending: &AtomicUsize,
    healthy: &AtomicBool,
    capacity: usize,
    flush_ms: u64,
) {
    let interval = Duration::from_millis(flush_ms);
    // Recheck a partially filled batch promptly: once pending > 0, producers
    // deliberately do not wake the reporter for each individual record.
    let active_poll = interval.min(Duration::from_millis(1));
    let mut buffer = Vec::with_capacity(REPORT_BATCH_BYTES);
    let mut buffered = 0;
    let mut flush_at = None;
    loop {
        let mut failed = false;
        for _ in 0..REPORT_DEQUEUE_BATCH {
            let Some(report) = queue.pop() else { break };
            buffered += 1;
            if serde_json::to_writer(&mut buffer, &report).is_err() {
                failed = true;
                break;
            }
            buffer.push(b'\n');
            if flush_at.is_none() {
                flush_at = Some(Instant::now() + active_poll);
            }
            if buffer.len() >= REPORT_BATCH_BYTES {
                break;
            }
        }
        let state = pending.load(Relaxed);
        let now = Instant::now();
        let flush = buffered != 0
            && (buffer.len() >= REPORT_BATCH_BYTES
                || state & SEALED != 0
                || state & COUNT >= capacity
                || flush_at.is_some_and(|deadline| now >= deadline));
        if failed || (flush && (writer.write_all(&buffer).is_err() || writer.flush().is_err())) {
            // Seal admission first, then account for the failed batch and any
            // queued or concurrently publishing reservations. Never expose 0
            // pending before those entries have been lost or written.
            healthy.store(false, Relaxed);
            pending.fetch_or(SEALED, Relaxed);
            queue.record_drops(buffered);
            pending.fetch_sub(buffered, Relaxed);
            loop {
                let mut discarded = 0;
                while queue.pop().is_some() {
                    discarded += 1;
                }
                if discarded != 0 {
                    queue.record_drops(discarded);
                    pending.fetch_sub(discarded, Relaxed);
                }
                if pending.load(Relaxed) == SEALED {
                    return;
                }
                std::thread::park_timeout(active_poll);
            }
        }
        if flush {
            pending.fetch_sub(buffered, Relaxed);
            buffer.clear();
            buffered = 0;
            flush_at = None;
        }
        if pending.load(Relaxed) == SEALED {
            break;
        }
        if queue.is_empty() {
            let idle = if pending.load(Relaxed) & SEALED == 0 {
                interval
            } else {
                active_poll
            };
            let park = flush_at.map_or(idle, |deadline| {
                active_poll.min(deadline.saturating_duration_since(Instant::now()))
            });
            std::thread::park_timeout(park);
        }
    }
}

impl Drop for FileReporter {
    fn drop(&mut self) {
        self.close(); // Never join a potentially stalled writer on a network reactor.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::RequestReport;
    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
        error: bool,
    }
    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            if self.error {
                return Err(std::io::Error::other("test sink failed"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn report_batch_is_one_write_and_accounts_for_all_unwritten_reports() {
        for error in [false, true] {
            let queue = ReportQueue::new(64).unwrap();
            for id in 0..32 {
                assert!(queue.try_report(RequestReport {
                    request_id: id,
                    ..Default::default()
                }));
            }
            let healthy = AtomicBool::new(true);
            let pending = AtomicUsize::new(SEALED | 32);
            let mut writer = CountingWriter {
                error,
                ..Default::default()
            };
            write_reports(&mut writer, &queue, &pending, &healthy, 64, 20);
            assert_eq!(writer.writes, 1);
            assert_eq!(pending.load(Relaxed), SEALED);
            assert_eq!(healthy.load(Relaxed), !error);
            assert_eq!(queue.dropped(), if error { 32 } else { 0 });
            if !error {
                let ids = writer
                    .bytes
                    .split_inclusive(|b| *b == b'\n')
                    .map(|line| {
                        let json: serde_json::Value = serde_json::from_slice(line).unwrap();
                        json["request_id"].as_u64().unwrap()
                    })
                    .collect::<Vec<_>>();
                assert_eq!(ids, (0..32).collect::<Vec<_>>());
            }
        }
    }
    #[test]
    fn idle_reporter_flushes_each_full_single_entry_queue() {
        let path = std::env::temp_dir().join(format!(
            "restai-sparse-reporter-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let reporter = FileReporter::new(path.clone(), 1, 60_000).unwrap();
        for id in 0..8 {
            reporter.push(RequestReport {
                request_id: id,
                ..Default::default()
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while reporter.pending() != 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(reporter.pending(), 0);
        }
        assert_eq!(reporter.dropped(), 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 8);
        drop(reporter);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn backlog_and_close_wake_without_waiting_for_flush_interval() {
        let path = std::env::temp_dir().join(format!(
            "restai-reporter-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let reporter = FileReporter::new(path.clone(), 8192, 60_000).unwrap();
        // Give the idle worker a chance to park. Enqueue must wake it too.
        std::thread::sleep(Duration::from_millis(20));
        let observation =
            crate::telemetry::Observation::new(1, "/test".into(), None, None, 0, None, false);
        for _ in 0..5000 {
            reporter.push(observation.report.clone());
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while reporter.pending() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            reporter.pending(),
            0,
            "backlog must not sleep between batches"
        );
        reporter.push(observation.report.clone());
        reporter.close();
        while reporter.pending() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(reporter.pending(), 0, "close must wake the worker");
        assert_eq!(reporter.dropped(), 0);
        assert!(reporter.healthy());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().lines().count(),
            5001
        );
        reporter.push(observation.report.clone());
        assert_eq!(
            reporter.dropped(),
            1,
            "sealed reporters still reject writes"
        );
        drop(reporter);
        std::fs::remove_file(path).unwrap();
    }
}
