//! One request ticket facade for legacy and external credentials; protocol paths stay shared.
use super::*;
pub(super) enum RequestTicket {
    Local(crate::access::Ticket),
    Portal(crate::portal::Ticket),
}
impl RequestTicket {
    pub(super) fn durable(&self) -> bool {
        matches!(self, Self::Portal(t) if t.durable())
    }
    pub(super) fn bind_supplier(&mut self, url: &str, model: &str) {
        if let Self::Portal(t) = self {
            t.bind_supplier(url, model);
        }
    }
    pub(super) fn correlation(&self) -> Option<String> {
        match self {
            Self::Portal(t) => t.correlation(),
            _ => None,
        }
    }
    pub(super) fn upstream_headers(&mut self, headers: &http::HeaderMap) {
        if let Self::Portal(t) = self {
            t.upstream_headers(headers);
        }
    }
    pub(super) async fn finish(&mut self) -> Result<()> {
        match self {
            Self::Portal(t) => t.finish().await,
            _ => Ok(()),
        }
    }

    pub(super) fn identity(&self) -> (u64, u64) {
        match self {
            Self::Local(t) => t.identity(),
            Self::Portal(t) => t.identity(),
        }
    }
    pub(super) fn allows_model(&self, m: &str) -> bool {
        match self {
            Self::Local(t) => t.allows_model(m),
            Self::Portal(t) => t.allows_model(m),
        }
    }
    pub(super) fn metered(&self) -> bool {
        match self {
            Self::Local(t) => t.metered(),
            Self::Portal(t) => t.metered(),
        }
    }
    pub(super) fn requires_metering(&self) -> bool {
        match self {
            Self::Local(t) => t.requires_metering(),
            Self::Portal(_) => true,
        }
    }
    pub(super) fn usage(&self) -> &crate::billing::BillingRecord {
        match self {
            Self::Local(t) => t.usage(),
            Self::Portal(t) => t.usage(),
        }
    }
    pub(super) fn usage_complete(&self) -> bool {
        match self {
            Self::Local(t) => t.usage_complete(),
            Self::Portal(t) => t.usage_complete(),
        }
    }
    pub(super) fn end_reading(&mut self) {
        if let Self::Local(t) = self {
            t.end_reading()
        }
    }
    pub(super) fn invalidate_usage(&mut self) {
        match self {
            Self::Local(t) => t.invalidate_usage(),
            Self::Portal(t) => t.invalidate_usage(),
        }
    }
    pub(super) fn dispatched(&mut self) {
        match self {
            Self::Local(t) => t.dispatched(),
            Self::Portal(t) => t.dispatched(),
        }
    }
    pub(super) fn observe(&mut self, r: &crate::billing::BillingRecord, c: bool) -> Result<()> {
        match self {
            Self::Local(t) => t.observe(r, c),
            Self::Portal(t) => t.observe(r, c),
        }
    }
    pub(super) fn new_tool_attempt(&self) -> Self {
        match self {
            Self::Local(t) => Self::Local(t.new_tool_attempt()),
            Self::Portal(t) => Self::Portal(t.new_attempt()),
        }
    }
    pub(super) fn begin_server_tool_run(&mut self) -> Result<()> {
        match self {
            Self::Local(t) => t
                .begin_server_tool_run()
                .map_err(crate::access::Rejection::error),
            Self::Portal(_) => Ok(()),
        }
    }
    pub(super) async fn admit_with_adapter(
        &mut self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        metering: Option<&str>,
        adapter: &dyn ProtocolAdapter,
        stream: bool,
    ) -> Result<()> {
        match self {
            Self::Local(t) => t
                .admit_with_adapter(chain, model, metering, adapter, stream)
                .map_err(crate::access::Rejection::error),
            Self::Portal(t) => t.admit(chain, model, metering, adapter, stream).await,
        }
    }
    pub(super) async fn admit_tool_attempt(
        &mut self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        metering: Option<&str>,
        adapter: &dyn ProtocolAdapter,
    ) -> Result<()> {
        match self {
            Self::Local(t) => t
                .admit_tool_attempt(chain, model, metering, adapter)
                .map_err(crate::access::Rejection::error),
            Self::Portal(t) => t.admit(chain, model, metering, adapter, false).await,
        }
    }
}
