use super::{LogLevel, LogOutput, LogTarget, config::same_file, file::RotatingFile};
use crate::{Error, Result};
use serde::Serialize;
use std::{
    io::{self, Write},
    net::UdpSocket,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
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
enum Message {
    Record(Arc<[u8]>, LogLevel),
    Flush(SyncSender<bool>),
}
pub(super) struct Worker {
    tx: SyncSender<Message>,
    counters: Arc<Counters>,
}
impl Worker {
    fn start(mut sink: Sink, capacity: usize, flush_ms: u64) -> Result<Arc<Self>> {
        let (tx, rx) = mpsc::sync_channel(capacity);
        let counters = Arc::new(Counters::default());
        counters.healthy.store(true, Relaxed);
        let stats = counters.clone();
        std::thread::Builder::new()
            .name("restai-log-sink".into())
            .spawn(move || {
                let interval = Duration::from_millis(flush_ms);
                let mut next_flush = Instant::now() + interval;
                loop {
                    match rx.recv_timeout(next_flush.saturating_duration_since(Instant::now())) {
                        Ok(Message::Record(bytes, level)) => {
                            let ok = sink.write(&bytes, level).is_ok();
                            if !ok {
                                stats.dropped.fetch_add(1, Relaxed);
                            }
                            update(&stats, ok);
                        }
                        Ok(Message::Flush(done)) => {
                            let ok = sink.flush().is_ok();
                            update(&stats, ok);
                            let _ = done.try_send(ok);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            update(&stats, sink.flush().is_ok());
                            break;
                        }
                    }
                    if Instant::now() >= next_flush {
                        update(&stats, sink.refresh().is_ok());
                        next_flush = Instant::now() + interval;
                    }
                }
            })
            .map_err(Error::Io)?;
        Ok(Arc::new(Self { tx, counters }))
    }
    pub fn push(&self, bytes: Arc<[u8]>, level: LogLevel) {
        if bytes.len() > MAX_RECORD_BYTES
            || self.tx.try_send(Message::Record(bytes, level)).is_err()
        {
            self.counters.dropped.fetch_add(1, Relaxed);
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
            match self.tx.try_send(message) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(m)) if tokio::time::Instant::now() < deadline => {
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
    use super::*;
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
        let (release, wait) = mpsc::channel();
        let worker = Worker::start(
            Sink::Stream(Box::new(Stalled {
                entered,
                release: wait,
            })),
            1,
            100,
        )
        .unwrap();
        worker.push(Arc::from(&b"first\n"[..]), LogLevel::Info);
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        for _ in 0..10000 {
            worker.push(Arc::from(&b"line\n"[..]), LogLevel::Info);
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
        worker.push(Arc::from(vec![b'x'; MAX_RECORD_BYTES + 1]), LogLevel::Error);
        worker.push(Arc::from(&b"error\n"[..]), LogLevel::Error);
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
