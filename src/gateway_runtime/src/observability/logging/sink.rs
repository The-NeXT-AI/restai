use super::{
    LogLevel, LogOutput, LogTarget, config::same_file, file::RotatingFile, record::Record,
};
use crate::{Error, Result};
use serde::Serialize;
use std::{
    io::{self, Write},
    net::UdpSocket,
    sync::{
        Arc, Mutex, Weak,
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{Acquire, Relaxed, Release, SeqCst},
        },
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

pub(super) const MAX_RECORD_BYTES: usize = 16 * 1024;
#[derive(Debug, Clone, Serialize)]
pub struct LogSinkStatus {
    pub healthy: bool,
    pub dropped: u64,
    pub write_errors: u64,
}
#[derive(Default)]
struct Counters {
    healthy: AtomicBool,
    dropped: AtomicU64,
    errors: AtomicU64,
}
// Bounded queue storage deliberately trades memory for zero per-record heap
// allocation in the single-sink producer. Boxing Owned would undo that benefit.
#[allow(clippy::large_enum_variant)]
enum Message {
    Owned(Record),
    Record(Arc<Record>),
    #[cfg(test)]
    Raw(Arc<[u8]>, LogLevel),
    Flush(SyncSender<bool>),
}
// Keep short polling while busy so the network worker rarely has to wake the
// writer. A truly idle sink (often the error log) parks until first publication
// or its configured maintenance deadline rather than polling forever.
const IDLE_POLL: Duration = Duration::from_micros(50);
const HOT_IDLE_POLLS: u8 = 8;
struct Queue {
    messages: crossbeam_queue::ArrayQueue<Message>,
    closed: AtomicBool,
    parked: AtomicBool,
}
pub(super) struct Worker {
    queue: Arc<Queue>,
    thread: std::thread::Thread,
    counters: Arc<Counters>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.queue.closed.store(true, Release);
        self.thread.unpark();
    }
}
impl Worker {
    fn start(mut sink: Sink, capacity: usize, flush_ms: u64) -> Result<Arc<Self>> {
        let queue = Arc::new(Queue {
            messages: crossbeam_queue::ArrayQueue::new(capacity),
            closed: AtomicBool::new(false),
            parked: AtomicBool::new(false),
        });
        let pending = queue.clone();
        let counters = Arc::new(Counters::default());
        counters.healthy.store(true, Relaxed);
        let stats = counters.clone();
        let handle = std::thread::Builder::new()
            .name("restai-log-sink".into())
            .spawn(move || {
                let mut scratch = Vec::with_capacity(1024);
                let interval = Duration::from_millis(flush_ms);
                let mut next_flush = Instant::now() + interval;
                let mut hot = 0;
                loop {
                    let mut processed = false;
                    for _ in 0..256 {
                        let Some(message) = pending.messages.pop() else {
                            break;
                        };
                        processed = true;
                        process(&mut sink, &mut scratch, &stats, message);
                    }
                    // All producers are gone, so an empty queue is the exact
                    // terminal barrier. Preserve final buffered output on drop.
                    if pending.closed.load(Acquire) && pending.messages.is_empty() {
                        update(&stats, sink.flush().is_ok());
                        break;
                    }
                    if Instant::now() >= next_flush {
                        update(&stats, sink.refresh().is_ok());
                        next_flush = Instant::now() + interval;
                    }
                    if processed {
                        hot = HOT_IDLE_POLLS;
                    } else if hot != 0 {
                        hot -= 1;
                        std::thread::park_timeout(
                            IDLE_POLL.min(next_flush.saturating_duration_since(Instant::now())),
                        );
                    } else {
                        // Publish the park intent before checking the queue a
                        // second time. ArrayQueue's SeqCst tail publication and
                        // the producer's subsequent load close the idle race.
                        pending.parked.store(true, SeqCst);
                        if pending.messages.is_empty() && !pending.closed.load(Acquire) {
                            std::thread::park_timeout(
                                next_flush.saturating_duration_since(Instant::now()),
                            );
                        }
                        pending.parked.store(false, Relaxed);
                    }
                }
            })
            .map_err(Error::Io)?;
        Ok(Arc::new(Self {
            queue,
            thread: handle.thread().clone(),
            counters,
        }))
    }
    fn publish(&self, message: Message) {
        if self.queue.messages.push(message).is_err() {
            self.counters.dropped.fetch_add(1, Relaxed);
        } else if self.queue.parked.load(SeqCst) {
            self.thread.unpark();
        }
    }
    pub fn push_owned(&self, record: Record) {
        self.publish(Message::Owned(record));
    }
    pub fn push(&self, record: Arc<Record>) {
        self.publish(Message::Record(record));
    }
    #[cfg(test)]
    fn push_bytes(&self, bytes: Arc<[u8]>, level: LogLevel) {
        if bytes.len() > MAX_RECORD_BYTES {
            self.counters.dropped.fetch_add(1, Relaxed);
        } else {
            self.publish(Message::Raw(bytes, level));
        }
    }
    pub fn status(&self) -> LogSinkStatus {
        LogSinkStatus {
            healthy: self.counters.healthy.load(Relaxed),
            dropped: self.counters.dropped.load(Relaxed),
            write_errors: self.counters.errors.load(Relaxed),
        }
    }
    pub async fn flush(&self, deadline: tokio::time::Instant) -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut message = Message::Flush(tx);
        loop {
            match self.queue.messages.push(message) {
                Ok(()) => {
                    self.thread.unpark();
                    break;
                }
                Err(m) if tokio::time::Instant::now() < deadline => {
                    message = m;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                _ => return false,
            }
        }
        loop {
            match rx.try_recv() {
                Ok(ok) => return ok,
                Err(mpsc::TryRecvError::Disconnected) => return false,
                _ if tokio::time::Instant::now() >= deadline => return false,
                _ => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        }
    }
}
fn process(sink: &mut Sink, scratch: &mut Vec<u8>, stats: &Counters, message: Message) {
    match message {
        Message::Owned(record) => write_record(sink, scratch, stats, &record),
        Message::Record(record) => write_record(sink, scratch, stats, &record),
        #[cfg(test)]
        Message::Raw(bytes, level) => {
            let ok = sink.write(&bytes, level).is_ok();
            if !ok {
                stats.dropped.fetch_add(1, Relaxed);
            }
            update(stats, ok);
        }
        Message::Flush(done) => {
            let ok = sink.flush().is_ok();
            update(stats, ok);
            let _ = done.try_send(ok);
        }
    }
}
fn write_record(sink: &mut Sink, scratch: &mut Vec<u8>, stats: &Counters, record: &Record) {
    if let Some(bytes) = record.encode(scratch) {
        let ok = sink.write(bytes, record.level()).is_ok();
        if !ok {
            stats.dropped.fetch_add(1, Relaxed);
        }
        update(stats, ok);
    } else {
        stats.dropped.fetch_add(1, Relaxed);
    }
}

fn update(stats: &Counters, ok: bool) {
    stats.healthy.store(ok, Relaxed);
    if !ok {
        stats.errors.fetch_add(1, Relaxed);
    }
}
enum Sink {
    File(RotatingFile),
    Stream(Box<dyn Write + Send>),
    Syslog {
        socket: UdpSocket,
        facility: u8,
        tag: String,
    },
}
impl Sink {
    fn open(target: &LogTarget) -> Result<Self> {
        Ok(match target {
            LogTarget::File {
                path,
                max_bytes,
                interval_secs,
                keep,
            } => Self::File(RotatingFile::new(
                path.clone(),
                *max_bytes,
                *interval_secs,
                *keep,
            )?),
            LogTarget::Stdout => Self::Stream(owned_stdout()?),
            LogTarget::Stderr => Self::Stream(owned_stderr()?),
            LogTarget::Syslog {
                address,
                facility,
                tag,
            } => {
                let socket = UdpSocket::bind(if address.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                })?;
                socket.connect(address)?;
                socket.set_nonblocking(true)?;
                Self::Syslog {
                    socket,
                    facility: *facility,
                    tag: tag.clone(),
                }
            }
        })
    }
    fn write(&mut self, bytes: &[u8], level: LogLevel) -> io::Result<()> {
        match self {
            Self::File(file) => file.write(bytes),
            Self::Stream(stream) => stream.write_all(bytes),
            Self::Syslog {
                socket,
                facility,
                tag,
            } => {
                // NILVALUE timestamp/hostname, per RFC 5424; event contains time_unix_ms.
                let mut packet = format!(
                    "<{}>1 - - {tag} {} - - ",
                    u16::from(*facility) * 8 + level as u16,
                    std::process::id()
                )
                .into_bytes();
                packet.extend_from_slice(bytes.strip_suffix(b"\n").unwrap_or(bytes));
                let n = socket.send(&packet)?;
                if n != packet.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "partial syslog datagram",
                    ));
                }
                Ok(())
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::File(file) => file.flush(),
            Self::Stream(stream) => stream.flush(),
            Self::Syslog { .. } => Ok(()),
        }
    }
    fn refresh(&mut self) -> io::Result<()> {
        match self {
            Self::File(file) => file.refresh(),
            _ => self.flush(),
        }
    }
}
fn owned_stdout() -> io::Result<Box<dyn Write + Send>> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(Box::new(std::fs::File::from(
            io::stdout().as_fd().try_clone_to_owned()?,
        )))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(Box::new(std::fs::File::from(
            io::stdout().as_handle().try_clone_to_owned()?,
        )))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(Box::new(io::stdout()))
    }
}
fn owned_stderr() -> io::Result<Box<dyn Write + Send>> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(Box::new(std::fs::File::from(
            io::stderr().as_fd().try_clone_to_owned()?,
        )))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(Box::new(std::fs::File::from(
            io::stderr().as_handle().try_clone_to_owned()?,
        )))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(Box::new(io::stderr()))
    }
}
struct Entry {
    target: LogTarget,
    capacity: usize,
    flush_ms: u64,
    worker: Weak<Worker>,
    // A writer can outlive its last producer while draining queued records.
    counters: Weak<Counters>,
}
#[derive(Default)]
pub(crate) struct StateBank {
    workers: Mutex<Vec<Entry>>,
}
impl StateBank {
    pub(super) fn prepare(&self, output: &LogOutput) -> Result<Vec<Arc<Worker>>> {
        let mut entries = self
            .workers
            .lock()
            .map_err(|_| Error::Config("logging state poisoned".into()))?;
        entries.retain(|e| e.worker.strong_count() > 0 || e.counters.strong_count() > 0);
        let mut workers = Vec::new();
        for target in &output.targets {
            let mut existing = None;
            for entry in entries.iter() {
                let old = &entry.target;
                if old == target
                    && entry.capacity == output.queue_capacity
                    && entry.flush_ms == output.flush_interval_ms
                    && let Some(worker) = entry.worker.upgrade()
                {
                    existing = Some(worker);
                    break;
                }
                // A draining writer keeps reserving the file until it exits.
                if let (
                    LogTarget::File {
                        path: a, keep: ak, ..
                    },
                    LogTarget::File {
                        path: b, keep: bk, ..
                    },
                ) = (old, target)
                {
                    // Every family has the base and numeric suffixes. Different
                    // bases can only overlap if one base aliases the other's member.
                    let mut overlaps = same_file(a, b)?;
                    for n in 1..=*ak {
                        overlaps |= same_file(&super::config::backup(a, n), b)?;
                    }
                    for n in 1..=*bk {
                        overlaps |= same_file(a, &super::config::backup(b, n))?;
                    }
                    if overlaps {
                        return Err(Error::Config("changing rotation/queue settings or overlapping a live log file requires restart or a new path".into()));
                    }
                }
            }
            let worker = match existing {
                Some(worker) => worker,
                None => {
                    let worker = Worker::start(
                        Sink::open(target)?,
                        output.queue_capacity,
                        output.flush_interval_ms,
                    )?;
                    entries.push(Entry {
                        target: target.clone(),
                        capacity: output.queue_capacity,
                        flush_ms: output.flush_interval_ms,
                        worker: Arc::downgrade(&worker),
                        counters: Arc::downgrade(&worker.counters),
                    });
                    worker
                }
            };
            workers.push(worker);
        }
        Ok(workers)
    }
}

#[cfg(test)]
mod tests {
    use super::super::record::{Event, FormatProbe};
    use super::*;
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn isolated_records_progress_without_flush_and_last_drop_drains_fifo() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let worker = Worker::start(
            Sink::Stream(Box::new(Captured(captured.clone()))),
            128,
            60_000,
        )
        .unwrap();
        let idle_deadline = Instant::now() + Duration::from_secs(2);
        while !worker.queue.parked.load(SeqCst) && Instant::now() < idle_deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(worker.queue.parked.load(SeqCst));
        worker.push_bytes(Arc::from(&b"first\n"[..]), LogLevel::Info);
        let deadline = Instant::now() + Duration::from_secs(2);
        while captured.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(captured.lock().unwrap().as_slice(), b"first\n");
        let mut expected = b"first\n".to_vec();
        for i in 0..64 {
            let line = format!("{i}\n");
            expected.extend_from_slice(line.as_bytes());
            worker.push_bytes(Arc::from(line.into_bytes()), LogLevel::Info);
        }
        assert_eq!(worker.status().dropped, 0);
        drop(worker);
        let deadline = Instant::now() + Duration::from_secs(2);
        while captured.lock().unwrap().len() < expected.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(*captured.lock().unwrap(), expected);
    }
    #[tokio::test]
    async fn formatting_is_background_and_slow_formatter_does_not_block_producers() {
        let producer = std::thread::current().id();
        let (entered, ready) = mpsc::sync_channel(1);
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let probe: Arc<FormatProbe> = Arc::new(move |out| {
            assert_ne!(std::thread::current().id(), producer);
            assert_eq!(std::thread::current().name(), Some("restai-log-sink"));
            let _ = entered.try_send(());
            let _ = wait.lock().unwrap().recv();
            out.write_all(b"formatted\n")
        });
        let worker = Worker::start(Sink::Stream(Box::new(io::sink())), 1, 100).unwrap();
        let record = Arc::new(Record::new(Event::Probe(probe), false));
        worker.push(record.clone());
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        let started = Instant::now();
        for _ in 0..10000 {
            worker.push(record.clone());
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(worker.status().dropped > 0);
        assert!(
            !worker
                .flush(tokio::time::Instant::now() + Duration::from_millis(20))
                .await
        );
        drop(release);
        assert!(
            worker
                .flush(tokio::time::Instant::now() + Duration::from_secs(1))
                .await
        );
    }
    #[tokio::test]
    async fn fanout_formats_once_in_background_and_reuses_identical_bytes() {
        let a = Arc::new(Mutex::new(Vec::new()));
        let b = Arc::new(Mutex::new(Vec::new()));
        let first = Worker::start(Sink::Stream(Box::new(Captured(a.clone()))), 4, 100).unwrap();
        let second = Worker::start(Sink::Stream(Box::new(Captured(b.clone()))), 4, 100).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let count = calls.clone();
        let producer = std::thread::current().id();
        let probe: Arc<FormatProbe> = Arc::new(move |out| {
            assert_ne!(std::thread::current().id(), producer);
            count.fetch_add(1, Relaxed);
            out.write_all(b"{\"event\":\"shared\"}\n")
        });
        let record = Arc::new(Record::new(Event::Probe(probe), true));
        first.push(record.clone());
        second.push(record);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        assert!(first.flush(deadline).await && second.flush(deadline).await);
        assert_eq!(calls.load(Relaxed), 1);
        assert_eq!(*a.lock().unwrap(), *b.lock().unwrap());
        assert_eq!(a.lock().unwrap().as_slice(), b"{\"event\":\"shared\"}\n");
    }
    #[tokio::test]
    async fn formatter_overflow_and_failure_drop_whole_records_without_poisoning_sink() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let worker =
            Worker::start(Sink::Stream(Box::new(Captured(bytes.clone()))), 8, 100).unwrap();
        let huge: Arc<FormatProbe> = Arc::new(|out| {
            out.write_all(b"partial")?;
            out.write_all(&[b'x'; MAX_RECORD_BYTES])
        });
        let broken: Arc<FormatProbe> = Arc::new(|_| Err(io::Error::other("format failure")));
        let valid: Arc<FormatProbe> = Arc::new(|out| out.write_all(b"whole\n"));
        for probe in [huge, broken, valid] {
            worker.push(Arc::new(Record::new(Event::Probe(probe), false)));
        }
        assert!(
            worker
                .flush(tokio::time::Instant::now() + Duration::from_secs(1))
                .await
        );
        assert_eq!(bytes.lock().unwrap().as_slice(), b"whole\n");
        let status = worker.status();
        assert!(status.healthy);
        assert_eq!(status.dropped, 2);
        assert_eq!(status.write_errors, 0);
    }
    struct Stalled {
        entered: SyncSender<()>,
        release: mpsc::Receiver<()>,
    }
    impl Write for Stalled {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.entered.try_send(());
            let _ = self.release.recv();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    #[tokio::test]
    async fn slow_sink_never_blocks_producers_or_flush_deadline() {
        let (entered, ready) = mpsc::sync_channel(1);
        let (release, wait) = mpsc::channel::<()>();
        let worker = Worker::start(
            Sink::Stream(Box::new(Stalled {
                entered,
                release: wait,
            })),
            1,
            100,
        )
        .unwrap();
        worker.push_bytes(Arc::from(&b"first\n"[..]), LogLevel::Info);
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        for _ in 0..10000 {
            worker.push_bytes(Arc::from(&b"line\n"[..]), LogLevel::Info);
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(worker.status().dropped > 0);
        assert!(
            !worker
                .flush(tokio::time::Instant::now() + Duration::from_millis(20))
                .await
        );
        drop(release); // Unblock the writer without waiting/joining on a reactor.
    }
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("sink unavailable"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("sink unavailable"))
        }
    }
    #[tokio::test]
    async fn failed_sink_is_observable_and_oversized_records_are_dropped_intact() {
        let worker = Worker::start(Sink::Stream(Box::new(Broken)), 4, 100).unwrap();
        worker.push_bytes(Arc::from(vec![b'x'; MAX_RECORD_BYTES + 1]), LogLevel::Error);
        worker.push_bytes(Arc::from(&b"error\n"[..]), LogLevel::Error);
        assert!(
            !worker
                .flush(tokio::time::Instant::now() + Duration::from_secs(1))
                .await
        );
        let status = worker.status();
        assert!(!status.healthy);
        assert_eq!(status.dropped, 2);
        assert!(status.write_errors > 0);
    }
}
