use crate::{Error, Result};

/// Legal transitions are checked at runtime; a streamed response owns its state
/// until EOF or downstream cancellation (Drop), not merely until headers arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Accepted,
    Reading,
    Routing,
    Connecting,
    Headers,
    Streaming,
    Completed,
    Failed,
    Cancelled,
}
#[derive(Debug)]
pub struct RequestState {
    phase: Phase,
}
impl Default for RequestState {
    fn default() -> Self {
        Self {
            phase: Phase::Accepted,
        }
    }
}
impl RequestState {
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn advance(&mut self, next: Phase) -> Result<()> {
        use Phase::*;
        let legal = matches!(
            (self.phase, next),
            (Accepted, Reading)
                | (Reading, Routing)
                | (Routing, Connecting)
                | (Connecting, Headers)
                | (Headers, Streaming)
                | (Headers, Completed)
                | (Streaming, Completed)
        ) || (!matches!(self.phase, Completed | Failed | Cancelled)
            && matches!(next, Failed | Cancelled));
        if !legal {
            return Err(Error::Protocol(format!(
                "illegal phase {:?} -> {next:?}",
                self.phase
            )));
        }
        self.phase = next;
        Ok(())
    }
}
impl Drop for RequestState {
    fn drop(&mut self) {
        if !matches!(
            self.phase,
            Phase::Completed | Phase::Failed | Phase::Cancelled
        ) {
            self.phase = Phase::Cancelled;
            tracing::debug!("request cancelled; upstream body released");
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_transition() {
        let mut s = RequestState::default();
        assert!(s.advance(Phase::Streaming).is_err());
        for p in [
            Phase::Reading,
            Phase::Routing,
            Phase::Connecting,
            Phase::Headers,
            Phase::Streaming,
            Phase::Completed,
        ] {
            s.advance(p).unwrap();
        }
        assert!(s.advance(Phase::Reading).is_err());
    }
}
