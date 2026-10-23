//! Per-connection plugin ownership; Drop covers handshake failure/task cancellation.
use super::*;
use crate::plugin::{WebSocketDirection, WebSocketSession};
pub(super) struct Hooks {
    pub(super) ctx: RequestContext,
    filters: Vec<Box<dyn Filter>>,
    info: WebSocketSession,
}
impl Hooks {
    pub(super) fn new(
        ctx: RequestContext,
        filters: Vec<Box<dyn Filter>>,
        info: WebSocketSession,
    ) -> Self {
        Self { ctx, filters, info }
    }
    pub(super) fn empty(&self) -> bool {
        self.filters.is_empty()
    }
    pub(super) async fn open(&mut self) -> Result<()> {
        for f in &mut self.filters {
            if f.asynchronous() {
                f.on_ws_open_async(&mut self.ctx, &self.info).await?;
            } else {
                f.on_ws_open(&mut self.ctx, &self.info)?;
            }
        }
        Ok(())
    }
    pub(super) async fn message(
        &mut self,
        direction: WebSocketDirection,
        value: Value,
        max: usize,
    ) -> Result<Vec<Value>> {
        plugin::filter_websocket_async(&mut self.filters, &mut self.ctx, direction, value, max)
            .await
    }
    pub(super) async fn close(&mut self) -> Result<()> {
        let mut first = None;
        for f in self.filters.iter_mut().rev() {
            let result = if f.asynchronous() {
                f.on_ws_close_async(&self.ctx).await
            } else {
                f.on_ws_close(&self.ctx)
            };
            if first.is_none() {
                first = result.err();
            }
        }
        first.map_or(Ok(()), Err)
    }
}
impl Drop for Hooks {
    fn drop(&mut self) {
        plugin::finalize(&mut self.ctx);
        for f in self.filters.iter_mut().rev() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.on_finish(&self.ctx)))
                .is_err()
            {
                tracing::warn!("WebSocket finish hook panicked");
            }
        }
    }
}

// Conversion owns these delimiters. Native routes may transform their display,
// but converted routes must not stall setup or fabricate/lose a response boundary.
fn control(v: &Value) -> bool {
    matches!(
        v["type"].as_str(),
        Some(
            "session.created"
                | "session.updated"
                | "response.created"
                | "response.done"
                | "response.function_call_arguments.delta"
                | "response.function_call_arguments.done"
        )
    ) || (matches!(
        v["type"].as_str(),
        Some("response.output_item.added" | "response.output_item.done")
    ) && v["item"]["type"] == "function_call")
        || [
            "setupComplete",
            "toolCall",
            "toolCallCancellation",
            "usageMetadata",
        ]
        .iter()
        .any(|k| v.get(k).is_some())
        || ["turnComplete", "interrupted", "generationComplete"]
            .iter()
            .any(|k| v["serverContent"].get(k).is_some())
}
pub(super) fn validate_control(original: &Value, output: &[Value]) -> Result<()> {
    if (control(original) || output.iter().any(control)) && output != [original.clone()] {
        return Err(Error::Plugin(
            "converted WS control/usage frames must be preserved exactly".into(),
        ));
    }
    Ok(())
}
