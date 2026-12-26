//! Host JSON/standard-protocol operations. Private protocols remain user code.
use super::{
    bridge::{self, Budget},
    engine::WireEvent,
};
use crate::{
    Error, Result,
    protocol::{
        BuiltinAdapter, Completion, Delta, GenerateRequest, ProtocolAdapter, StreamDecoder,
        StreamEncoder, WireProtocol,
    },
    sse::Event,
};
use rquickjs::{Ctx, IntoJs, TypedArray, Value as Js, prelude::Func};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};
fn err(e: impl std::fmt::Display) -> rquickjs::Error {
    rquickjs::Error::new_from_js_message("host", "value", e.to_string())
}
struct Output<T>(T, usize);
impl<'js, T: Serialize> IntoJs<'js> for Output<T> {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Js<'js>> {
        bridge::to_js(ctx, &self.0, &mut Budget::new(self.1)).map_err(err)
    }
}
struct Selected<'js> {
    input: Input<'js>,
    pointers: Vec<String>,
    raw: bool,
    limit: usize,
}
enum Input<'js> {
    Text(String),
    Bytes(TypedArray<'js, u8>),
}
impl<'js> Input<'js> {
    fn new(v: Js<'js>, limit: usize) -> rquickjs::Result<Self> {
        let input = if let Some(s) = v.as_string() {
            Self::Text(s.to_string()?)
        } else {
            Self::Bytes(TypedArray::from_value(v)?)
        };
        if input.bytes()?.len() > limit {
            return Err(err("host input exceeds byte budget"));
        }
        Ok(input)
    }
    fn bytes(&self) -> rquickjs::Result<&[u8]> {
        match self {
            Self::Text(s) => Ok(s.as_bytes()),
            Self::Bytes(a) => a.as_bytes().ok_or_else(|| err("detached buffer")),
        }
    }
}
fn pointer(s: &str) -> Result<Vec<String>> {
    if s.is_empty() {
        return Ok(Vec::new());
    }
    if !s.starts_with('/') || s.len() > 4096 {
        return Err(Error::Invalid("expected RFC6901 JSON pointer".into()));
    }
    s[1..]
        .split('/')
        .map(|p| {
            let mut out = String::new();
            let mut chars = p.chars();
            while let Some(c) = chars.next() {
                out.push(if c == '~' {
                    match chars.next() {
                        Some('0') => '~',
                        Some('1') => '/',
                        _ => return Err(Error::Invalid("invalid JSON pointer escape".into())),
                    }
                } else {
                    c
                });
            }
            Ok(out)
        })
        .collect()
}
impl<'js> IntoJs<'js> for Selected<'js> {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Js<'js>> {
        let paths = self
            .pointers
            .iter()
            .map(|s| pointer(s))
            .collect::<Result<Vec<_>>>()
            .map_err(err)?;
        let spans = crate::json::raw::select(self.input.bytes()?, &paths).map_err(err)?;
        let out = rquickjs::Array::new(ctx.clone())?;
        let mut budget = Budget::new(self.limit);
        budget
            .add(2 + self.pointers.len().saturating_sub(1))
            .map_err(err)?;
        for (i, span) in spans.into_iter().enumerate() {
            let value = match span {
                None => Js::new_undefined(ctx.clone()),
                Some(s) if self.raw => {
                    bridge::to_js(ctx, std::str::from_utf8(s).map_err(err)?, &mut budget)
                        .map_err(err)?
                }
                Some(s) => crate::json::with_slice(s, |v| {
                    bridge::to_js(ctx, &v, &mut budget).map_err(|e| Error::Plugin(e.to_string()))
                })
                .map_err(err)?,
            };
            out.as_object().prop(
                i as u32,
                rquickjs::object::Property::from(value)
                    .enumerable()
                    .writable()
                    .configurable(),
            )?;
        }
        Ok(out.into_value())
    }
}
fn protocol(s: &str) -> rquickjs::Result<BuiltinAdapter> {
    let wire = match s {
        "openai" => WireProtocol::Openai,
        "anthropic" => WireProtocol::Anthropic,
        "gemini" => WireProtocol::Gemini,
        _ => return Err(err("host only maintains openai/anthropic/gemini")),
    };
    if !wire.is_enabled() {
        return Err(err(format!(
            "protocol {s} is not compiled; enable protocol-{s}"
        )));
    }
    Ok(BuiltinAdapter(wire))
}
fn owned(v: Js<'_>, limit: usize) -> rquickjs::Result<Value> {
    bridge::from_js(v, limit).map_err(err)
}
fn request(
    p: &BuiltinAdapter,
    v: Js<'_>,
    path: &str,
    limit: usize,
) -> rquickjs::Result<GenerateRequest> {
    if v.is_string() || v.as_object().is_some_and(|o| o.is_typed_array::<u8>()) {
        let input = Input::new(v, limit)?;
        p.decode_request_slice(input.bytes()?, path).map_err(err)
    } else {
        p.decode_request(owned(v, limit)?).map_err(err)
    }
}
fn completion(p: &BuiltinAdapter, v: Js<'_>, limit: usize) -> rquickjs::Result<Completion> {
    if v.is_string() || v.as_object().is_some_and(|o| o.is_typed_array::<u8>()) {
        let input = Input::new(v, limit)?;
        p.decode_response_slice(input.bytes()?).map_err(err)
    } else {
        p.decode_response(owned(v, limit)?).map_err(err)
    }
}
struct Codec {
    decoder: Option<Box<dyn StreamDecoder>>,
    encoder: Option<Box<dyn StreamEncoder>>,
}
struct Host {
    limit: usize,
    next: AtomicU32,
    codecs: Mutex<HashMap<u32, Codec>>,
}
enum Batch {
    Events(Vec<WireEvent>),
    Deltas(Vec<Delta>),
}
impl Serialize for Batch {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Events(v) => v.serialize(s),
            Self::Deltas(v) => v.serialize(s),
        }
    }
}
impl Host {
    fn create(
        &self,
        from: String,
        to: String,
        model: String,
        include_usage: bool,
    ) -> rquickjs::Result<u32> {
        if model.len() > 256 {
            return Err(err("model exceeds budget"));
        }
        let mut codecs = self.codecs.lock().map_err(err)?;
        if codecs.len() >= 32 {
            return Err(err("too many host stream codecs"));
        }
        let decoder = if from.is_empty() {
            None
        } else {
            Some(protocol(&from)?.stream_decoder(self.limit))
        };
        let encoder = if to.is_empty() {
            None
        } else {
            Some(protocol(&to)?.stream_encoder_at(
                &model,
                include_usage,
                self.limit,
                crate::integrations::epoch_seconds(),
            ))
        };
        if decoder.is_none() && encoder.is_none() {
            return Err(err("empty host codec"));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        codecs.insert(id, Codec { decoder, encoder });
        Ok(id)
    }
    fn call(&self, id: u32, op: String, input: Js<'_>) -> rquickjs::Result<Output<Batch>> {
        // Deserialize before locking: a JS getter may re-enter close()/encode().
        enum Operation {
            Push(WireEvent),
            Encode(Vec<Delta>),
            Finish,
        }
        let operation = match op.as_str() {
            "push" => Operation::Push(bridge::from_js(input, self.limit).map_err(err)?),
            "encode" => Operation::Encode(if input.is_array() {
                bridge::from_js(input, self.limit).map_err(err)?
            } else {
                vec![bridge::from_js(input, self.limit).map_err(err)?]
            }),
            "finish" => Operation::Finish,
            _ => return Err(err("unknown codec operation")),
        };
        let mut codecs = self.codecs.lock().map_err(err)?;
        let codec = codecs
            .get_mut(&id)
            .ok_or_else(|| err("closed host codec"))?;
        let result = (|| -> rquickjs::Result<Batch> {
            let mut events = Vec::new();
            if let Operation::Push(wire) = operation {
                let event: Event = wire.into();
                let decoder = codec.decoder.as_mut().ok_or_else(|| err("not a decoder"))?;
                if let Some(encoder) = &mut codec.encoder {
                    decoder
                        .transcode_into(event, encoder.as_mut(), &mut events)
                        .map_err(err)?;
                } else {
                    return Ok(Batch::Deltas(decoder.decode(event).map_err(err)?));
                }
            } else {
                let deltas = match operation {
                    Operation::Encode(v) => v,
                    Operation::Finish => codec
                        .decoder
                        .as_mut()
                        .ok_or_else(|| err("not a decoder"))?
                        .finish()
                        .map_err(err)?,
                    _ => unreachable!(),
                };
                if let Some(encoder) = &mut codec.encoder {
                    let mut size = 0usize;
                    for delta in deltas {
                        crate::plugin::append_events(
                            &mut events,
                            encoder.encode(delta).map_err(err)?,
                            &mut size,
                            self.limit,
                        )
                        .map_err(err)?;
                    }
                } else {
                    return Ok(Batch::Deltas(deltas));
                }
            }
            crate::plugin::validate_events(&events, self.limit).map_err(err)?;
            Ok(Batch::Events(
                events
                    .into_iter()
                    .map(WireEvent::try_from)
                    .collect::<Result<_>>()
                    .map_err(err)?,
            ))
        })();
        if result.is_err() || op == "finish" {
            codecs.remove(&id);
        }
        result.map(|v| Output(v, self.limit))
    }
}
pub(super) fn install(ctx: &Ctx<'_>, limit: usize) -> rquickjs::Result<()> {
    ctx.globals()
        .prop("__hostBudget", rquickjs::object::Property::from(limit))?;
    ctx.globals().set("__hostParse", Func::from(parse_host))?;
    ctx.globals().set("__hostSelect", Func::from(select_host))?;
    ctx.globals().set(
        "__hostStringify",
        Func::from(move |input: Js<'_>| -> rquickjs::Result<String> {
            String::from_utf8(bridge::stringify(input, limit).map_err(err)?).map_err(err)
        }),
    )?;
    ctx.globals().set(
        "__hostReplace",
        Func::from(
            move |input: Js<'_>, path: String, replacement: Js<'_>| -> rquickjs::Result<String> {
                let input = Input::new(input, limit)?;
                let replacement = bridge::stringify(replacement, limit).map_err(err)?;
                let selected =
                    crate::json::raw::select(input.bytes()?, &[pointer(&path).map_err(err)?])
                        .map_err(err)?;
                let span = selected[0]
                    .ok_or_else(|| err("replace requires an existing unambiguous path"))?;
                let start = span.as_ptr() as usize - input.bytes()?.as_ptr() as usize;
                let size = input.bytes()?.len() - span.len() + replacement.len();
                if size > limit {
                    return Err(err("JSON replacement exceeds budget"));
                }
                let mut out = Vec::with_capacity(size);
                out.extend_from_slice(&input.bytes()?[..start]);
                out.extend_from_slice(&replacement);
                out.extend_from_slice(&input.bytes()?[start + span.len()..]);
                String::from_utf8(out).map_err(err)
            },
        ),
    )?;
    ctx.globals().set(
        "__hostWrap",
        Func::from(
            move |input: Js<'_>, key: String| -> rquickjs::Result<String> {
                let input = Input::new(input, limit)?;
                crate::json::raw::select(input.bytes()?, &[]).map_err(err)?;
                let key = crate::json::to_string(&key).map_err(err)?;
                let size = key
                    .len()
                    .saturating_add(input.bytes()?.len())
                    .saturating_add(3);
                if size > limit {
                    return Err(err("JSON envelope exceeds byte budget"));
                }
                let mut out = String::with_capacity(size);
                out.push('{');
                out.push_str(&key);
                out.push(':');
                out.push_str(std::str::from_utf8(input.bytes()?).map_err(err)?);
                out.push('}');
                Ok(out)
            },
        ),
    )?;
    ctx.globals().set(
        "__hostConvertRequest",
        Func::from(
            move |from: String,
                  to: String,
                  input: Js<'_>,
                  path: String|
                  -> rquickjs::Result<Output<Value>> {
                use crate::protocol::{builtin_adapter, compatibility::Conversion};
                if !Conversion::supports(&from, &to) {
                    let request = request(&protocol(&from)?, input, &path, limit)?;
                    return Ok(Output(
                        protocol(&to)?.encode_request(&request).map_err(err)?,
                        limit,
                    ));
                }
                let client = builtin_adapter(&from).map_err(err)?;
                let upstream = builtin_adapter(&to).map_err(err)?;
                let mut input = if input.is_string()
                    || input.as_object().is_some_and(|o| o.is_typed_array::<u8>())
                {
                    let raw = Input::new(input, limit)?;
                    crate::json::from_slice(raw.bytes()?).map_err(err)?
                } else {
                    owned(input, limit)?
                };
                if !path.is_empty()
                    && let Some(metadata) = client.path_metadata(&path).map_err(err)?
                {
                    let body = input
                        .as_object_mut()
                        .ok_or_else(|| err("expected request object"))?;
                    body.insert("model".into(), Value::String(metadata.model));
                    body.insert("stream".into(), Value::Bool(metadata.stream));
                }
                let plan = Conversion::prepare(&from, Some(&to), &mut input).map_err(err)?;
                let mut request = client.decode_request(input).map_err(err)?;
                Conversion::adapt_request(&to, &mut request, false);
                let output = upstream.encode_request(&request).map_err(err)?;
                Ok(Output(plan.finish(output).map_err(err)?, limit))
            },
        ),
    )?;
    ctx.globals().set(
        "__hostConvertResponse",
        Func::from(
            move |from: String, to: String, input: Js<'_>| -> rquickjs::Result<Output<Value>> {
                let r = completion(&protocol(&from)?, input, limit)?;
                Ok(Output(
                    protocol(&to)?
                        .encode_response_at(&r, crate::integrations::epoch_seconds())
                        .map_err(err)?,
                    limit,
                ))
            },
        ),
    )?;
    ctx.globals().set(
        "__hostDecodeRequest",
        Func::from(
            move |from: String,
                  input: Js<'_>,
                  path: String|
                  -> rquickjs::Result<Output<GenerateRequest>> {
                Ok(Output(
                    request(&protocol(&from)?, input, &path, limit)?,
                    limit,
                ))
            },
        ),
    )?;
    ctx.globals().set(
        "__hostEncodeRequest",
        Func::from(
            move |to: String, input: Js<'_>| -> rquickjs::Result<Output<Value>> {
                let r: GenerateRequest = bridge::from_js(input, limit).map_err(err)?;
                Ok(Output(
                    protocol(&to)?.encode_request(&r).map_err(err)?,
                    limit,
                ))
            },
        ),
    )?;
    ctx.globals().set(
        "__hostDecodeResponse",
        Func::from(
            move |from: String, input: Js<'_>| -> rquickjs::Result<Output<Completion>> {
                Ok(Output(completion(&protocol(&from)?, input, limit)?, limit))
            },
        ),
    )?;
    ctx.globals().set(
        "__hostEncodeResponse",
        Func::from(
            move |to: String, input: Js<'_>| -> rquickjs::Result<Output<Value>> {
                let r: Completion = bridge::from_js(input, limit).map_err(err)?;
                Ok(Output(
                    protocol(&to)?
                        .encode_response_at(&r, crate::integrations::epoch_seconds())
                        .map_err(err)?,
                    limit,
                ))
            },
        ),
    )?;
    let host = Arc::new(Host {
        limit,
        next: AtomicU32::new(1),
        codecs: Mutex::new(HashMap::new()),
    });
    let h = host.clone();
    ctx.globals().set(
        "__hostCodecNew",
        Func::from(
            move |from: String, to: String, model: String, usage: bool| {
                h.create(from, to, model, usage)
            },
        ),
    )?;
    let h = host.clone();
    ctx.globals().set(
        "__hostCodecCall",
        Func::from(move |id: u32, op: String, input: Js<'_>| h.call(id, op, input)),
    )?;
    let h = host.clone();
    ctx.globals().set(
        "__hostCodecClose",
        Func::from(move |id: u32| {
            h.codecs.lock().map_err(err).map(|mut c| {
                c.remove(&id);
            })
        }),
    )?;
    ctx.globals().set(
        "__hostCodecComplete",
        Func::from(move |id: u32| {
            host.codecs.lock().map_err(err).map(|c| {
                c.get(&id)
                    .is_some_and(|c| c.decoder.as_ref().is_some_and(|d| d.is_complete()))
            })
        }),
    )?;
    Ok(())
}

fn parse_host<'js>(ctx: Ctx<'js>, input: Js<'js>) -> rquickjs::Result<Js<'js>> {
    let limit: usize = ctx.globals().get("__hostBudget")?;
    let input = Input::new(input, limit)?;
    crate::json::with_slice(input.bytes()?, |v| {
        bridge::to_js(&ctx, &v, &mut Budget::new(limit)).map_err(|e| Error::Plugin(e.to_string()))
    })
    .map_err(err)
}
fn select_host<'js>(
    input: Js<'js>,
    pointers: Vec<String>,
    raw: bool,
) -> rquickjs::Result<Selected<'js>> {
    let limit: usize = input.ctx().globals().get("__hostBudget")?;
    Ok(Selected {
        input: Input::new(input, limit)?,
        pointers,
        raw,
        limit,
    })
}
