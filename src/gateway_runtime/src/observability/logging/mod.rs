//! NGINX-inspired split request/operational logs. Best effort, never a billing journal.
mod access;
mod config;
mod file;
mod record;
mod sink;
#[cfg(test)]
mod tests;
use crate::Result;
pub use access::RequestLog;
pub(crate) use access::{RequestLogState, request_id_header};
pub use config::{
    AccessFormat, AccessLogConfig, ErrorFormat, ErrorLogConfig, LogLevel, LogOutput, LogTarget,
    LoggingConfig,
};
use serde::{Serialize, Serializer};
pub use sink::LogSinkStatus;
pub(crate) use sink::StateBank;
use std::io::{self, Write};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub struct Logs {
    config: LoggingConfig,
    access: Vec<Arc<sink::Worker>>,
    error: Vec<Arc<sink::Worker>>,
    slots: Option<crossbeam_queue::ArrayQueue<Box<access::AccessSlot>>>,
}
#[derive(Serialize)]
struct ErrorRecord {
    log_type: &'static str,
    time_unix_ms: u64,
    level: LogLevel,
    target: String,
    message: String,
    request_id: Option<u64>,
    status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "serialize_hex")]
    trace_id: Option<[u8; 16]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "serialize_hex")]
    span_id: Option<[u8; 8]>,
}
impl Logs {
    pub(crate) fn prepare(config: &LoggingConfig, bank: &StateBank) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            config: config.clone(),
            slots: (config.access.enabled || config.error.enabled).then(access::slot_pool),
            access: if config.access.enabled {
                bank.prepare(&config.access.output)?
            } else {
                Vec::new()
            },
            error: if config.error.enabled {
                bank.prepare(&config.error.output)?
            } else {
                Vec::new()
            },
        }))
    }
    pub fn enabled(&self) -> bool {
        self.config.access.enabled || self.config.error.enabled
    }
    pub fn error_enabled(&self, level: LogLevel) -> bool {
        self.config.error.enabled && level <= self.config.error.level
    }
    /// Operational callers should pass static descriptions, never credentials or raw requests.
    pub fn error(
        &self,
        level: LogLevel,
        target: &str,
        message: &str,
        request_id: Option<u64>,
        status: Option<u16>,
    ) {
        self.error_context(level, target, message, request_id, status, None);
    }
    pub(crate) fn error_context(
        &self,
        level: LogLevel,
        target: &str,
        message: &str,
        request_id: Option<u64>,
        status: Option<u16>,
        trace: Option<crate::telemetry::TraceContext>,
    ) {
        if !self.error_enabled(level) {
            return;
        }
        let record = ErrorRecord {
            log_type: "error",
            time_unix_ms: now_ms(),
            level,
            target: bounded(target, 256).into(),
            message: bounded(message, 2048).into(),
            request_id,
            status,
            trace_id: trace.map(|t| t.trace_id),
            span_id: trace.map(|t| t.span_id),
        };
        emit(
            &self.error,
            record::Event::Error(record, self.config.error.format),
        );
    }

    pub fn status(&self) -> Vec<LogSinkStatus> {
        self.access
            .iter()
            .chain(&self.error)
            .map(|w| w.status())
            .collect()
    }
    pub async fn flush(&self, grace: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + grace;
        let mut ok = true;
        for worker in self.access.iter().chain(&self.error) {
            ok &= worker.flush(deadline).await;
        }
        ok
    }
}
impl ErrorRecord {
    fn write<W: Write>(&self, format: ErrorFormat, out: &mut W) -> io::Result<()> {
        match format {
            ErrorFormat::Json => write_json(out, self),
            ErrorFormat::Text => writeln!(
                out,
                "{} [{}] {}: {} request_id={} status={}",
                self.time_unix_ms,
                self.level.as_str(),
                escaped(&self.target),
                escaped(&self.message),
                self.request_id
                    .map_or_else(|| "-".into(), |v| v.to_string()),
                self.status.map_or_else(|| "-".into(), |v| v.to_string())
            ),
        }
    }
}
fn emit(workers: &[Arc<sink::Worker>], event: record::Event) {
    if workers.is_empty() {
        return;
    }
    if let [worker] = workers {
        worker.push_owned(record::Record::new(event, false));
        return;
    }
    let record = Arc::new(record::Record::new(event, true));
    for worker in workers {
        worker.push(record.clone());
    }
}
fn write_json<W: Write>(out: &mut W, record: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, record).map_err(io::Error::other)?;
    out.write_all(b"\n")
}
fn serialize_hex<S: Serializer, const N: usize>(
    id: &Option<[u8; N]>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    match id {
        Some(id) => {
            // Trace/span IDs fit this stack buffer; never build temporary hex Strings.
            let mut encoded = [b'0'; 32];
            if let Some(out) = encoded.get_mut(..id.len() * 2) {
                super::trace::hex_into(id, out);
                serializer.serialize_str(std::str::from_utf8(out).expect("ASCII hex"))
            } else {
                serializer.serialize_str(&super::trace::hex_string(id))
            }
        }
        None => serializer.serialize_none(),
    }
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn bounded(value: &str, max: usize) -> &str {
    let mut end = value.len().min(max);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}
fn escaped(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_control() || ch == '"' || ch == '\\' {
            out.push_str(&format!("\\x{:02x}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}
