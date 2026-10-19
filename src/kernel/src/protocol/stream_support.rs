use super::{Delta, StreamEncoder};
use crate::{Error, Result, sse::Event};
pub(super) enum Output<'a> {
    Deltas(Vec<Delta>),
    Events {
        encoder: &'a mut dyn StreamEncoder,
        events: &'a mut Vec<Event>,
        error: Option<Error>,
    },
}
impl Output<'_> {
    pub(super) fn push(&mut self, d: Delta) {
        match self {
            Self::Deltas(out) => out.push(d),
            Self::Events {
                encoder,
                events,
                error,
            } => {
                if error.is_none() {
                    match encoder.encode(d) {
                        Ok(e) => events.extend(e),
                        Err(e) => *error = Some(e),
                    }
                }
            }
        }
    }
    pub(super) fn text(&mut self, text: &str) {
        match self {
            Self::Deltas(out) => out.push(Delta::Text(text.to_owned())),
            Self::Events {
                encoder,
                events,
                error,
            } => {
                if error.is_none() {
                    match encoder.encode_text_into(text, events) {
                        Ok(()) => {}
                        Err(e) => *error = Some(e),
                    }
                }
            }
        }
    }
    pub(super) fn arguments(&mut self, index: usize, args: &str) {
        match self {
            Self::Deltas(out) => out.push(Delta::ToolArguments {
                index,
                json: args.to_owned(),
            }),
            Self::Events {
                encoder,
                events,
                error,
            } => {
                if error.is_none() {
                    match encoder.encode_arguments_into(index, args, events) {
                        Ok(()) => {}
                        Err(e) => *error = Some(e),
                    }
                }
            }
        }
    }
}
pub(super) fn protocol(s: impl Into<String>) -> Error {
    Error::Protocol(s.into())
}
#[cfg(feature = "protocol-openai")]
use crate::json::Array;
use crate::json::Ref;
pub(super) fn string(v: Ref<'_>, field: &str) -> Result<String> {
    v.at(field)
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| protocol(format!("missing/string field {field}")))
}
#[cfg(feature = "protocol-openai")]
pub(super) fn array<'a>(v: Ref<'a>, field: &str) -> Result<Array<'a>> {
    v.at(field)
        .as_array()
        .ok_or_else(|| protocol(format!("missing/array field {field}")))
}
