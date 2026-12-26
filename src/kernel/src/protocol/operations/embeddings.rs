//! Request preferences applied after retrieving float vectors.
use crate::{Error, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

pub(super) fn encoding(input: &Value) -> Result<bool> {
    match &input["encoding_format"] {
        Value::Null => Ok(false),
        s if s == "float" => Ok(false),
        s if s == "base64" => Ok(true),
        _ => Err(Error::Invalid(
            "embedding encoding_format must be float or base64".into(),
        )),
    }
}

pub(super) fn cohere_dimensions(model: &str, n: &Value) -> Result<()> {
    let supported: &[u64] = match model {
        "embed-v4.0" => &[256, 512, 1024, 1536],
        "embed-v5.0-fast" | "embed-v5.0-pro" => &[256, 512, 768, 1024, 1536, 2048],
        _ => {
            return Err(Error::Unsupported(
                "output_dimension requires a supported Cohere Embed v4 or v5 model".into(),
            ));
        }
    };
    if !n.as_u64().is_some_and(|d| supported.contains(&d)) {
        return Err(Error::Invalid("unsupported Cohere output_dimension".into()));
    }
    Ok(())
}

pub(super) struct Batch {
    base64: bool,
    dimensions: Option<usize>,
    data: Vec<Value>,
}
fn malformed() -> Error {
    Error::Protocol("invalid embedding count, index, dimension or float".into())
}
impl Batch {
    pub(super) fn new(request: &Value, count: usize) -> Result<Self> {
        let expected = request
            .get("input")
            .map(|v| v.as_array().map_or(1, Vec::len) as u64)
            .or_else(|| request["_restai_input_count"].as_u64());
        if count == 0 || expected.is_some_and(|n| n != count as u64) {
            return Err(malformed());
        }
        Ok(Self {
            base64: encoding(request)?,
            dimensions: request["dimensions"].as_u64().map(|n| n as usize),
            data: vec![Value::Null; count],
        })
    }
    pub(super) fn insert(&mut self, index: usize, vector: &Value) -> Result<()> {
        let slot = self
            .data
            .get_mut(index)
            .filter(|slot| slot.is_null())
            .ok_or_else(malformed)?;
        let floats = vector
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or_else(malformed)?;
        if *self.dimensions.get_or_insert(floats.len()) != floats.len() {
            return Err(malformed());
        }
        let mut bytes = Vec::new();
        if self.base64 {
            bytes.reserve(floats.len() * 4);
        }
        for n in floats {
            let f = n.as_f64().ok_or_else(malformed)? as f32;
            if !f.is_finite() {
                return Err(malformed());
            }
            if self.base64 {
                bytes.extend_from_slice(&f.to_le_bytes());
            }
        }
        let embedding = if self.base64 {
            Value::String(STANDARD.encode(bytes))
        } else {
            vector.clone()
        };
        *slot = json!({"object":"embedding","index":index});
        slot["embedding"] = embedding;
        Ok(())
    }
    pub(super) fn finish(self) -> Result<Value> {
        if self.data.iter().any(Value::is_null) {
            return Err(malformed());
        }
        Ok(Value::Array(self.data))
    }
}
