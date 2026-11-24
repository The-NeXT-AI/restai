//! Bounded owned snapshots. Encoding is called only by sink workers, never emitters.
use super::{
    AccessFormat, ErrorFormat, ErrorRecord, LogLevel, access::AccessRecord, sink::MAX_RECORD_BYTES,
};
use std::{
    io::{self, Write},
    sync::{Arc, OnceLock},
};

#[cfg(test)]
pub(super) type FormatProbe = dyn Fn(&mut dyn Write) -> io::Result<()> + Send + Sync;
pub(super) enum Event {
    Access(AccessRecord, AccessFormat),
    Error(ErrorRecord, ErrorFormat),
    #[cfg(test)]
    Probe(Arc<FormatProbe>),
}
impl Event {
    fn write<W: Write>(&self, out: &mut W) -> io::Result<()> {
        match self {
            Self::Access(record, format) => record.write(*format, out),
            Self::Error(record, format) => record.write(*format, out),
            #[cfg(test)]
            Self::Probe(probe) => probe(out),
        }
    }
    fn level(&self) -> LogLevel {
        match self {
            Self::Access(..) => LogLevel::Info,
            Self::Error(record, _) => record.level,
            #[cfg(test)]
            Self::Probe(_) => LogLevel::Info,
        }
    }
}
/// Keep the selected format in the snapshot, not in the reload-shared worker.
/// Multi-target output formats once on the first background consumer. Other
/// consumers may wait here, but the producer never enters this OnceLock.
pub(super) struct Record {
    event: Event,
    shared: bool,
    bytes: OnceLock<Option<Arc<[u8]>>>,
}
impl Record {
    pub(super) fn new(event: Event, shared: bool) -> Self {
        Self {
            event,
            shared,
            bytes: OnceLock::new(),
        }
    }
    pub(super) fn level(&self) -> LogLevel {
        self.event.level()
    }
    pub(super) fn encode<'a>(&'a self, scratch: &'a mut Vec<u8>) -> Option<&'a [u8]> {
        if self.shared {
            self.bytes
                .get_or_init(|| {
                    let mut out = Vec::with_capacity(1024);
                    self.event.write(&mut Limited(&mut out)).ok()?;
                    Some(out.into())
                })
                .as_deref()
        } else {
            scratch.clear();
            self.event.write(&mut Limited(scratch)).ok()?;
            Some(scratch)
        }
    }
}
/// A formatter cannot grow a buffer past the record limit or send a partial line.
struct Limited<'a>(&'a mut Vec<u8>);
impl Write for Limited<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_RECORD_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::other("log record exceeds size limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn warmed_single_target_encoding_reuses_scratch_without_trace_string_allocations() {
        let record = Record::new(
            Event::Error(
                ErrorRecord {
                    log_type: "error",
                    time_unix_ms: 123,
                    level: LogLevel::Error,
                    target: "test".into(),
                    message: "bounded snapshot".into(),
                    request_id: Some(42),
                    status: Some(503),
                    trace_id: Some([0xab; 16]),
                    span_id: Some([0xcd; 8]),
                },
                ErrorFormat::Json,
            ),
            false,
        );
        let mut scratch = Vec::with_capacity(1024);
        for _ in 0..100 {
            assert!(record.encode(&mut scratch).is_some());
        }
        let allocations = allocation_counter::measure(|| {
            for _ in 0..1000 {
                std::hint::black_box(record.encode(&mut scratch).unwrap());
            }
        });
        assert_eq!(allocations.count_total, 0);
        let wire: serde_json::Value = serde_json::from_slice(&scratch).unwrap();
        assert_eq!(wire["time_unix_ms"], 123);
        assert_eq!(wire["trace_id"], "ab".repeat(16));
        assert_eq!(wire["span_id"], "cd".repeat(8));
    }
}
