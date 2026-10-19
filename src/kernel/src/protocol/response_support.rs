//! Validation shared by completed JSON responses (no per-token allocations).
use super::{Completion, Content};
use crate::{Error, Result};
pub(super) fn validate(completion: Completion) -> Result<Completion> {
    for part in &completion.content {
        if let Content::ToolCall { arguments, .. } = part
            && !arguments.is_object()
        {
            return Err(Error::Protocol("tool arguments must be object".into()));
        }
    }
    Ok(completion)
}
