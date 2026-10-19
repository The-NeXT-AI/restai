//! Best-effort JSONL telemetry exporter. Never used as a financial journal.
use crate::{
    Error, Result,
    telemetry::{ReportQueue, RequestReport},
};
use std::{
    io::{BufWriter, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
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

        std::thread::Builder::new()
            .name("restai-telemetry".into())
            .spawn(move || {
                let mut writer = BufWriter::with_capacity(64 * 1024, file);
                let mut buffer = Vec::with_capacity(2048);
                loop {
                    if !h.load(Relaxed) {
                        writing.fetch_or(SEALED, Relaxed);
                        while q.pop().is_some() {
                            q.record_drop();
                            writing.fetch_sub(1, Relaxed);
                        }
                        if writing.load(Relaxed) & COUNT == 0 {
                            break;
                        }
                        std::thread::park_timeout(Duration::from_millis(flush_ms));
                        continue;
                    }
                    let mut processed = 0;
                    for _ in 0..256 {
                        let Some(report) = q.pop() else {
                            break;
                        };
                        processed += 1;
                        buffer.clear();
                        if serde_json::to_writer(&mut buffer, &report).is_err()
                            || writer.write_all(&buffer).is_err()
                            || writer.write_all(b"\n").is_err()
                        {
                            h.store(false, Relaxed);
                            q.record_drop();
                            break;
                        }
                    }
                    let flushed = writer.flush().is_ok();
                    writing.fetch_sub(processed, Relaxed);
                    if !h.load(Relaxed) || !flushed {
                        h.store(false, Relaxed);
                        writing.fetch_or(SEALED, Relaxed);
                        continue;
                    }
                    if writing.load(Relaxed) == SEALED {
                        break;
                    }
                    std::thread::park_timeout(Duration::from_millis(flush_ms));
                }
            })
            .map_err(|_| Error::Config("cannot start telemetry exporter".into()))?;
        Ok(Arc::new(Self {
            path,
            capacity,
            flush_ms,
            queue,
            healthy,
            pending,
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
    }
    pub(crate) fn push(&self, report: RequestReport) {
        if !self.healthy() {
            self.queue.record_drop();
            return;
        }
        if self
            .pending
            .fetch_update(Relaxed, Relaxed, |n| {
                (n & SEALED == 0 && n < self.capacity).then_some(n + 1)
            })
            .is_err()
        {
            self.queue.record_drop();
            return;
        }
        if !self.queue.try_report(report) {
            self.pending.fetch_sub(1, Relaxed);
        }
    }
}
impl Drop for FileReporter {
    fn drop(&mut self) {
        self.pending.fetch_or(SEALED, Relaxed); /* Never join a potentially stalled file writer on a network reactor. */
    }
}
