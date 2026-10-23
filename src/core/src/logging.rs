//! Bounded lossy logging: a stalled stdout must never stall a network worker.
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    time::Duration,
};
use tracing_subscriber::fmt::MakeWriter;
const QUEUE_LINES: usize = 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;
enum Message {
    Line(Vec<u8>),
    Flush(SyncSender<()>),
}
#[derive(Clone)]
pub struct NonBlocking {
    tx: SyncSender<Message>,
    dropped: Arc<AtomicU64>,
}
pub struct Guard {
    tx: SyncSender<Message>,
}
pub fn stdout() -> io::Result<(NonBlocking, Guard)> {
    // An independent owned descriptor avoids holding std's global stdout lock
    // while blocked in write(), including during Rust's process-exit flush.
    #[cfg(unix)]
    let sink = {
        use std::os::fd::AsFd;
        std::fs::File::from(io::stdout().as_fd().try_clone_to_owned()?)
    };
    #[cfg(windows)]
    let sink = {
        use std::os::windows::io::AsHandle;
        std::fs::File::from(io::stdout().as_handle().try_clone_to_owned()?)
    };
    #[cfg(not(any(unix, windows)))]
    let sink = io::stdout();
    writer(sink, QUEUE_LINES)
}
fn writer(
    mut sink: impl Write + Send + 'static,
    capacity: usize,
) -> io::Result<(NonBlocking, Guard)> {
    let (tx, rx) = mpsc::sync_channel(capacity);
    let dropped = Arc::new(AtomicU64::new(0));
    let errors = dropped.clone();
    std::thread::Builder::new()
        .name("restai-log".into())
        .spawn(move || {
            let mut reported = 0;
            while let Ok(message) = rx.recv() {
                match message {
                    Message::Line(line) => {
                        let count = errors.load(Ordering::Relaxed);
                        if count != reported {
                            if writeln!(sink, "restai: log records dropped/truncated: {count}")
                                .is_err()
                            {
                                break;
                            }
                            reported = count;
                        }
                        if sink.write_all(&line).is_err() {
                            break;
                        }
                    }
                    Message::Flush(done) => {
                        let _ = sink.flush();
                        let _ = done.try_send(());
                    }
                }
            }
            let _ = sink.flush();
        })?;
    Ok((
        NonBlocking {
            tx: tx.clone(),
            dropped,
        },
        Guard { tx },
    ))
}
impl NonBlocking {
    fn record_loss(&self) {
        let _ = self
            .dropped
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_add(1))
            });
    }
}
impl Write for NonBlocking {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut line = bytes[..bytes.len().min(MAX_LINE_BYTES)].to_vec();
        if bytes.len() > MAX_LINE_BYTES {
            self.record_loss();
            let suffix = b" [truncated]\n";
            line.truncate(MAX_LINE_BYTES - suffix.len());
            line.extend_from_slice(suffix);
        }
        if self.tx.try_send(Message::Line(line)).is_err() {
            self.record_loss();
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl<'a> MakeWriter<'a> for NonBlocking {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        let (tx, rx) = mpsc::sync_channel(1);
        // Never print or wait indefinitely on the same blocked output during exit.
        if self.tx.try_send(Message::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(100));
        }
    }
}
pub use restai_gateway_runtime::logging::{
    AccessFormat, AccessLogConfig, ErrorFormat, ErrorLogConfig, LogLevel, LogOutput, LogSinkStatus,
    LogTarget, LoggingConfig, Logs, RequestLog,
};
use std::sync::OnceLock;
static ERROR_LOGS: OnceLock<arc_swap::ArcSwapOption<Logs>> = OnceLock::new();
pub(crate) fn set_error_logs(logs: Arc<Logs>) {
    ERROR_LOGS
        .get_or_init(arc_swap::ArcSwapOption::empty)
        .store(Some(logs));
}
/// The standalone executable installs this layer; embedded hosts retain their
/// own subscriber. RUST_LOG controls console output, not configured error logs.
pub struct ErrorLogLayer;
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ErrorLogLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let Some(logs) = ERROR_LOGS.get().and_then(|logs| logs.load_full()) else {
            return;
        };
        let level = match *event.metadata().level() {
            tracing::Level::ERROR => LogLevel::Error,
            tracing::Level::WARN => LogLevel::Warn,
            tracing::Level::INFO => LogLevel::Info,
            tracing::Level::DEBUG | tracing::Level::TRACE => LogLevel::Debug,
        };
        if !logs.error_enabled(level) {
            return;
        }
        #[derive(Default)]
        struct Fields {
            message: String,
            request_id: Option<u64>,
        }
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    // Bound formatting before allocation, including custom Debug implementations.
                    struct Limited<'a>(&'a mut String);
                    impl std::fmt::Write for Limited<'_> {
                        fn write_str(&mut self, s: &str) -> std::fmt::Result {
                            let mut end = s.len().min(2048usize.saturating_sub(self.0.len()));
                            while !s.is_char_boundary(end) {
                                end -= 1;
                            }
                            self.0.push_str(&s[..end]);
                            if end < s.len() {
                                Err(std::fmt::Error)
                            } else {
                                Ok(())
                            }
                        }
                    }
                    let _ =
                        std::fmt::write(&mut Limited(&mut self.message), format_args!("{value:?}"));
                }
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                if field.name() == "request_id" {
                    self.request_id = Some(value);
                }
            }
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        logs.error(
            level,
            event.metadata().target(),
            &fields.message,
            fields.request_id,
            None,
        );
    }
}

pub async fn flush_error_logs() {
    if let Some(logs) = ERROR_LOGS.get().and_then(|logs| logs.load_full()) {
        let _ = logs.flush(Duration::from_millis(100)).await;
    }
}

pub fn error_event_enabled(metadata: &tracing::Metadata<'_>) -> bool {
    if !metadata.target().starts_with("restai") {
        return false;
    }
    let level = match *metadata.level() {
        tracing::Level::ERROR => LogLevel::Error,
        tracing::Level::WARN => LogLevel::Warn,
        tracing::Level::INFO => LogLevel::Info,
        tracing::Level::DEBUG | tracing::Level::TRACE => LogLevel::Debug,
    };
    ERROR_LOGS
        .get()
        .and_then(|logs| logs.load_full())
        .is_some_and(|logs| logs.error_enabled(level))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    struct Stalled {
        entered: SyncSender<()>,
        release: mpsc::Receiver<()>,
        done: SyncSender<()>,
        first: bool,
    }
    impl Write for Stalled {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.first {
                self.first = false;
                self.entered.send(()).unwrap();
                self.release.recv().unwrap();
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Drop for Stalled {
        fn drop(&mut self) {
            let _ = self.done.try_send(());
        }
    }
    #[test]
    fn stalled_sink_drops_logs_without_blocking_producers_or_shutdown() {
        let (entered, ready) = mpsc::sync_channel(1);
        let (release, wait) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::sync_channel(1);
        let (mut writer, guard) = writer(
            Stalled {
                entered,
                release: wait,
                done,
                first: true,
            },
            2,
        )
        .unwrap();
        writer.write_all(b"first\n").unwrap();
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        let started = Instant::now();
        for _ in 0..10000 {
            writer.write_all(b"line\n").unwrap();
        }
        assert!(writer.dropped.load(Ordering::Relaxed) > 0);
        drop(guard);
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(writer);
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(1)).unwrap();
    }
}
