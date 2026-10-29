//! One request ticket facade for legacy and external credentials; protocol paths stay shared.
use super::*;
pub(super) enum RequestTicket {
    // Both variants are boxed: each ticket carries admission/journal state that
    // would otherwise size the enum to its largest variant on every request.
    Local(Box<crate::access::Ticket>),
    Portal(Box<crate::portal::Ticket>),
}
impl RequestTicket {
    pub(super) fn admit_speech(
        &mut self,
        model: &str,
        policy: Option<(usize, &crate::access::SpeechModelConfig)>,
        task_id: &str,
        coverage_floor: u64,
    ) -> Result<()> {
        match self {
            Self::Local(t) => t.admit_speech(model, policy, task_id, coverage_floor),
            Self::Portal(_) => Err(Error::Unsupported(
                "Portal speech-unit billing is not supported".into(),
            )),
        }
    }
    pub(super) fn speech_usage(&mut self, usage: &crate::billing::speech::Usage) -> Result<()> {
        match self {
            Self::Local(t) => t.speech_usage(usage),
            Self::Portal(_) => Err(Error::Unsupported(
                "Portal speech-unit billing is not supported".into(),
            )),
        }
    }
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
    /// Local access authorizes models, not a payment mode. Portal grants also
    /// bind the model to either caller credentials or platform funding.
    pub(super) fn allows_channel(&self, model: &str, byok: bool) -> bool {
        self.allows_model(model)
            && match self {
                Self::Local(_) => true,
                Self::Portal(t) => t.allows_channel(model, byok),
            }
    }
    fn authorize_channel(&self, model: &str, byok: bool) -> Result<()> {
        if self.allows_channel(model, byok) {
            Ok(())
        } else {
            Err(Error::Policy {
                status: StatusCode::FORBIDDEN,
                reason: "access_denied",
                retry_after: None,
            })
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
    pub(super) fn bind_runtime_channel(
        &mut self,
        channel: Option<Arc<crate::portal::control::Channel>>,
    ) {
        if let Self::Portal(t) = self {
            t.bind_runtime_channel(channel);
        }
    }
    pub(super) fn end_reading(&mut self) -> Result<()> {
        match self {
            Self::Local(t) => {
                t.end_reading();
                Ok(())
            }
            Self::Portal(t) => t.end_reading(),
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
            Self::Local(t) => Self::Local(Box::new(t.new_tool_attempt())),
            Self::Portal(t) => Self::Portal(Box::new(t.new_attempt())),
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
        client: &str,
        stream: bool,
        byok: bool,
    ) -> Result<()> {
        self.authorize_channel(metering.unwrap_or(model), byok)?;
        if let Self::Portal(t) = self {
            t.admit_runtime(chain, model, metering, adapter, stream)?;
        }
        match self {
            Self::Local(t) => t
                .admit_with_adapter(chain, model, metering, adapter, stream)
                .map_err(crate::access::Rejection::error),
            Self::Portal(_) if byok => Ok(()),
            Self::Portal(t) => t.admit(chain, model, metering, adapter, client, stream).await,
        }
    }
    pub(super) async fn admit_tool_attempt(
        &mut self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        metering: Option<&str>,
        adapter: &dyn ProtocolAdapter,
        client: &str,
        byok: bool,
    ) -> Result<()> {
        self.authorize_channel(metering.unwrap_or(model), byok)?;
        if let Self::Portal(t) = self {
            t.admit_runtime(chain, model, metering, adapter, false)?;
        }
        match self {
            Self::Local(t) => t
                .admit_tool_attempt(chain, model, metering, adapter)
                .map_err(crate::access::Rejection::error),
            Self::Portal(_) if byok => Ok(()),
            Self::Portal(t) => t.admit(chain, model, metering, adapter, client, false).await,
        }
    }
}
