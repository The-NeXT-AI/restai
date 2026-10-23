//! NGINX-inspired split request/operational logs. Best effort, never a billing journal.
mod access;
mod config;
mod file;
mod sink;
#[cfg(test)]
mod tests;
use crate::Result;
pub use access::RequestLog;
pub(crate) use access::RequestLogState;
pub use config::{
    AccessFormat, AccessLogConfig, ErrorFormat, ErrorLogConfig, LogLevel, LogOutput, LogTarget,
    LoggingConfig,
};
use serde::Serialize;
pub use sink::LogSinkStatus;
pub(crate) use sink::StateBank;
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub struct Logs {
    config: LoggingConfig,
    access: Vec<Arc<sink::Worker>>,
    error: Vec<Arc<sink::Worker>>,
}
#[derive(Serialize)]
struct ErrorRecord<'a> {
    log_type: &'static str,
    time_unix_ms: u64,
    level: LogLevel,
    target: &'a str,
    message: String,
    request_id: Option<u64>,
    status: Option<u16>,
}
impl Logs {
    pub(crate) fn prepare(config: &LoggingConfig, bank: &StateBank) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            config: config.clone(),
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
        if !self.error_enabled(level) {
            return;
        }
        let record = ErrorRecord {
            log_type: "error",
            time_unix_ms: now_ms(),
            level,
            target: bounded(target, 256),
            message: bounded(message, 2048).into(),
            request_id,
            status,
        };
        let bytes = match self.config.error.format {
            ErrorFormat::Json => json_line(&record),
            ErrorFormat::Text => format!(
                "{} [{}] {}: {} request_id={} status={}\n",
                record.time_unix_ms,
                level.as_str(),
                escaped(record.target),
                escaped(&record.message),
                request_id.map_or_else(|| "-".into(), |v| v.to_string()),
                status.map_or_else(|| "-".into(), |v| v.to_string())
            )
            .into_bytes(),
        };
        emit(&self.error, bytes, level);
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
fn emit(workers: &[Arc<sink::Worker>], bytes: Vec<u8>, level: LogLevel) {
    let bytes: Arc<[u8]> = bytes.into();
    for worker in workers {
        worker.push(bytes.clone(), level);
    }
}
fn json_line(record: &impl Serialize) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(record).expect("log record serialization");
    bytes.push(b'\n');
    bytes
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
