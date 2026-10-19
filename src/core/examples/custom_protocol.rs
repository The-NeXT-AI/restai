//! User-maintained Rust protocol: a private {"payload": <OpenAI JSON>} envelope.
//! The core does not need to know this wire format. See rust_protocol.toml.
use bytes::Bytes;
use restai::{
    Error, Result,
    config::Config,
    plugin::Registry,
    protocol::{
        BuiltinAdapter, Completion, Delta, GenerateRequest, ProtocolAdapter, RequestMetadata,
        StreamDecoder, StreamEncoder, WireProtocol,
    },
    sse::Event,
};
use serde_json::{Value, json};
use std::sync::Arc;
struct PrivateEnvelope;
fn standard() -> BuiltinAdapter {
    BuiltinAdapter(WireProtocol::Openai)
}
fn unwrap(value: Value) -> Result<Value> {
    value
        .get("payload")
        .cloned()
        .filter(Value::is_object)
        .ok_or_else(|| Error::Invalid("private protocol requires object payload".into()))
}
impl ProtocolAdapter for PrivateEnvelope {
    fn name(&self) -> &str {
        "private_wrapper"
    }
    fn request_metadata(&self, value: &Value, path: &str) -> Result<RequestMetadata> {
        standard().request_metadata(
            value
                .get("payload")
                .ok_or_else(|| Error::Invalid("missing payload".into()))?,
            path,
        )
    }
    fn decode_request(&self, value: Value) -> Result<GenerateRequest> {
        standard().decode_request(unwrap(value)?)
    }
    fn encode_request(&self, value: &GenerateRequest) -> Result<Value> {
        Ok(json!({"payload":standard().encode_request(value)?}))
    }
    fn decode_response(&self, value: Value) -> Result<Completion> {
        standard().decode_response(unwrap(value)?)
    }
    fn encode_response(&self, value: &Completion) -> Result<Value> {
        Ok(json!({"payload":standard().encode_response(value)?}))
    }
    fn stream_decoder(&self, limit: usize) -> Box<dyn StreamDecoder> {
        Box::new(Decoder(standard().stream_decoder(limit)))
    }
    fn stream_encoder(&self, model: &str, usage: bool, limit: usize) -> Box<dyn StreamEncoder> {
        Box::new(Encoder(standard().stream_encoder(model, usage, limit)))
    }
}
struct Decoder(Box<dyn StreamDecoder>);
impl StreamDecoder for Decoder {
    fn decode(&mut self, mut event: Event) -> Result<Vec<Delta>> {
        if !event.data_present && event.data.is_empty() {
            return self.0.decode(event);
        }
        let value: Value = restai::json::from_slice(&event.data)?;
        event.data = if value.get("done") == Some(&Value::Bool(true)) {
            Bytes::from_static(b"[DONE]")
        } else {
            Bytes::from(restai::json::to_vec(&unwrap(value)?)?)
        };
        self.0.decode(event)
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        self.0.finish()
    }
    fn is_complete(&self) -> bool {
        self.0.is_complete()
    }
}
struct Encoder(Box<dyn StreamEncoder>);
impl StreamEncoder for Encoder {
    fn encode(&mut self, delta: Delta) -> Result<Vec<Event>> {
        self.0
            .encode(delta)?
            .into_iter()
            .map(|mut event| {
                if event.data_present || !event.data.is_empty() {
                    let value = if event.data == "[DONE]" {
                        json!({"done":true})
                    } else {
                        json!({"payload":restai::json::from_slice::<Value>(&event.data)?})
                    };
                    event.data = Bytes::from(restai::json::to_vec(&value)?);
                }
                Ok(event)
            })
            .collect()
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let path = std::env::args().nth(1).unwrap_or_else(|| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/examples/rust_protocol.toml").into()
    });
    let mut registry = Registry::builtins();
    registry.register_adapter(Arc::new(PrivateEnvelope))?;
    restai::runtime::run(Config::load(path)?, registry).await
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_request_roundtrips_through_the_public_rust_sdk() {
        let value = json!({"payload":{"model":"private","messages":[{"role":"user","content":"hello"}],"max_tokens":32}});
        let (meta, request) = PrivateEnvelope
            .decode_request_buffer(&mut restai::json::to_vec(&value).unwrap(), "/custom")
            .unwrap();
        assert_eq!(meta.model, "private");
        let output = PrivateEnvelope.encode_request(&request).unwrap();
        assert_eq!(output["payload"]["model"], "private");
    }
    #[test]
    fn private_stream_roundtrips_finish_and_end() {
        let mut encoder = PrivateEnvelope.stream_encoder("private", true, 1024 * 1024);
        let mut decoder = PrivateEnvelope.stream_decoder(1024 * 1024);
        for delta in [
            Delta::Start {
                id: "id".into(),
                model: "private".into(),
                usage: Default::default(),
            },
            Delta::Text("hello".into()),
            Delta::Finish(restai::protocol::StopReason::Stop),
            Delta::End,
        ] {
            for event in encoder.encode(delta).unwrap() {
                decoder.decode(event).unwrap();
            }
        }
        assert!(decoder.is_complete());
        decoder.finish().unwrap();
    }
}
