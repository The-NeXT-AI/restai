//! Conservative, bounded JSON Schema subset. Unsupported assertions fail closed.
//! Never fetch a remote $ref; local acyclic references are checked against the same root.
use crate::{Error, Result};
use serde_json::Value;
use std::collections::HashSet;
#[derive(Clone)]
pub(super) struct Schema {
    value: Value,
    pub headers: Vec<(String, Vec<String>)>,
}
fn bad() -> Error {
    Error::Protocol("unsupported or invalid MCP JSON Schema".into())
}
const TYPES: [&str; 7] = [
    "object", "array", "string", "integer", "number", "boolean", "null",
];
impl Schema {
    pub fn compile(value: Value, input: bool) -> Result<Self> {
        if !value.is_object() || crate::json::to_vec(&value)?.len() > 128 * 1024 {
            return Err(bad());
        }
        if input && value.get("type").and_then(Value::as_str) != Some("object") {
            return Err(bad());
        }
        let mut out = Self {
            value,
            headers: vec![],
        };
        let mut nodes = 0;
        let mut seen = HashSet::new();
        inspect(
            &out.value,
            &out.value,
            0,
            &mut nodes,
            &mut vec![],
            true,
            &mut out.headers,
            &mut seen,
        )?;
        Ok(out)
    }
    pub fn validate(&self, v: &Value) -> Result<()> {
        let mut work = 0;
        if !matches_schema(&self.value, &self.value, v, 0, &mut work)? {
            return Err(Error::Protocol(
                "MCP value does not match its schema".into(),
            ));
        }
        let mut header_bytes = 0usize;
        for (name, path) in &self.headers {
            if let Some(value) = path
                .iter()
                .try_fold(v, |v, p| v.get(p))
                .filter(|v| !v.is_null())
            {
                let len = match value {
                    Value::String(s) => s.len(),
                    Value::Bool(_) => 5,
                    Value::Number(n)
                        if n.as_i64()
                            .map(i128::from)
                            .or_else(|| n.as_u64().map(i128::from))
                            .is_some_and(|n| {
                                (-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&n)
                            }) =>
                    {
                        24
                    }
                    _ => return Err(bad()),
                };
                header_bytes = header_bytes.saturating_add(name.len() + len.saturating_mul(2) + 32);
            }
        }
        if header_bytes > 8 * 1024 {
            return Err(Error::Protocol("MCP mirrored headers exceed limit".into()));
        }
        Ok(())
    }
    pub fn model_value(&self) -> Value {
        fn clean(v: &mut Value) {
            match v {
                Value::Object(o) => {
                    for key in [
                        "x-mcp-header",
                        "$schema",
                        "$comment",
                        "default",
                        "examples",
                        "deprecated",
                        "readOnly",
                        "writeOnly",
                    ] {
                        o.remove(key);
                    }
                    for (key, v) in o {
                        if key == "properties" || key == "$defs" || key == "definitions" {
                            if let Some(fields) = v.as_object_mut() {
                                for schema in fields.values_mut() {
                                    clean(schema);
                                }
                            }
                        } else if ["items", "additionalProperties", "allOf", "anyOf", "oneOf"]
                            .contains(&key.as_str())
                        {
                            clean(v);
                        }
                    }
                }
                Value::Array(a) => {
                    for s in a {
                        clean(s)
                    }
                }
                _ => {}
            }
        }
        let mut value = self.value.clone();
        clean(&mut value);
        value
    }
}
fn resolve<'a>(root: &'a Value, s: &str) -> Result<&'a Value> {
    if !s.starts_with("#/") {
        return Err(bad());
    }
    root.pointer(&s[1..]).ok_or_else(bad)
}
#[allow(clippy::too_many_arguments)]
fn inspect(
    s: &Value,
    root: &Value,
    depth: usize,
    nodes: &mut usize,
    path: &mut Vec<String>,
    static_path: bool,
    headers: &mut Vec<(String, Vec<String>)>,
    names: &mut HashSet<String>,
) -> Result<()> {
    *nodes += 1;
    if depth > 32 || *nodes > 4096 {
        return Err(bad());
    }
    if s.is_boolean() {
        return Ok(());
    }
    let o = s.as_object().ok_or_else(bad)?;
    for (k, v) in o {
        match k.as_str() {
            "$schema" => {
                if !matches!(
                    v.as_str(),
                    Some(
                        "https://json-schema.org/draft/2020-12/schema"
                            | "http://json-schema.org/draft-07/schema#"
                            | "https://json-schema.org/draft-07/schema"
                    )
                ) {
                    return Err(bad());
                }
            }
            "$defs" | "definitions" => {
                for sub in v.as_object().ok_or_else(bad)?.values() {
                    inspect(sub, root, depth + 1, nodes, path, false, headers, names)?;
                }
            }
            "$ref" => inspect(
                resolve(root, v.as_str().ok_or_else(bad)?)?,
                root,
                depth + 1,
                nodes,
                path,
                static_path,
                headers,
                names,
            )?,
            "title" | "description" | "$comment" => {
                if !v.is_string() {
                    return Err(bad());
                }
            }
            "default" | "examples" => {}
            "deprecated" | "readOnly" | "writeOnly" => {
                if !v.is_boolean() {
                    return Err(bad());
                }
            }
            "type" => {
                let ok = if let Some(t) = v.as_str() {
                    TYPES.contains(&t)
                } else {
                    v.as_array().is_some_and(|a| {
                        !a.is_empty()
                            && a.iter()
                                .all(|t| t.as_str().is_some_and(|t| TYPES.contains(&t)))
                    })
                };
                if !ok {
                    return Err(bad());
                }
            }
            "properties" => {
                for (name, sub) in v.as_object().ok_or_else(bad)? {
                    path.push(name.clone());
                    inspect(
                        sub,
                        root,
                        depth + 1,
                        nodes,
                        path,
                        static_path,
                        headers,
                        names,
                    )?;
                    path.pop();
                }
            }
            "required" => {
                let a = v.as_array().ok_or_else(bad)?;
                if a.iter().any(|x| !x.is_string())
                    || a.iter()
                        .filter_map(Value::as_str)
                        .collect::<HashSet<_>>()
                        .len()
                        != a.len()
                {
                    return Err(bad());
                }
            }
            "additionalProperties" | "items" => {
                inspect(v, root, depth + 1, nodes, path, false, headers, names)?
            }
            "allOf" | "anyOf" | "oneOf" => {
                let a = v.as_array().ok_or_else(bad)?;
                if a.is_empty() || a.len() > 32 {
                    return Err(bad());
                }
                for sub in a {
                    inspect(sub, root, depth + 1, nodes, path, false, headers, names)?;
                }
            }
            "enum" => {
                if v.as_array().is_none_or(|a| a.is_empty() || a.len() > 256) {
                    return Err(bad());
                }
            }
            "const" => {}
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" => {
                if v.as_u64().is_none() {
                    return Err(bad());
                }
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => {
                if !v.is_number() {
                    return Err(bad());
                }
            }
            "x-mcp-header" => {
                let name = v.as_str().ok_or_else(bad)?;
                if !static_path
                    || path.is_empty()
                    || name.is_empty()
                    || name.len() > 64
                    || !names.insert(name.to_ascii_lowercase())
                    || http::HeaderName::from_bytes(name.as_bytes()).is_err()
                    || !matches!(
                        s.get("type").and_then(Value::as_str),
                        Some("string" | "integer" | "boolean")
                    )
                {
                    return Err(bad());
                }
                headers.push((name.into(), path.clone()));
            }
            _ => return Err(bad()),
        }
    }
    Ok(())
}
fn numeric_cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    fn int(v: &Value) -> Option<i128> {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    }
    if let (Some(a), Some(b)) = (int(a), int(b)) {
        return Some(a.cmp(&b));
    }
    a.as_f64()?.partial_cmp(&b.as_f64()?)
}
fn matches_schema(
    s: &Value,
    root: &Value,
    v: &Value,
    depth: usize,
    work: &mut usize,
) -> Result<bool> {
    *work += 1;
    if *work > 32768 || depth > 64 {
        return Err(Error::Limit("MCP schema validation work"));
    }
    if let Some(b) = s.as_bool() {
        return Ok(b);
    }
    if let Some(r) = s.get("$ref")
        && !matches_schema(
            resolve(root, r.as_str().ok_or_else(bad)?)?,
            root,
            v,
            depth + 1,
            work,
        )?
    {
        return Ok(false);
    }
    if let Some(t) = s.get("type") {
        let matches = |t: &str| match t {
            "object" => v.is_object(),
            "array" => v.is_array(),
            "string" => v.is_string(),
            "integer" => {
                v.as_i64().is_some()
                    || v.as_u64().is_some()
                    || v.as_f64().is_some_and(|x| x.fract() == 0.0)
            }
            "number" => v.is_number(),
            "boolean" => v.is_boolean(),
            "null" => v.is_null(),
            _ => false,
        };
        let ok = t.as_str().map_or_else(
            || {
                t.as_array()
                    .is_some_and(|a| a.iter().any(|x| x.as_str().is_some_and(matches)))
            },
            matches,
        );
        if !ok {
            return Ok(false);
        }
    }
    if s.get("const").is_some_and(|c| c != v)
        || s.get("enum")
            .is_some_and(|a| a.as_array().is_none_or(|a| !a.contains(v)))
    {
        return Ok(false);
    }
    for op in ["allOf", "anyOf", "oneOf"] {
        if let Some(a) = s.get(op).and_then(Value::as_array) {
            let mut matched = 0;
            for sub in a {
                if matches_schema(sub, root, v, depth + 1, work)? {
                    matched += 1;
                }
            }
            if (op == "allOf" && matched != a.len())
                || (op == "anyOf" && matched == 0)
                || (op == "oneOf" && matched != 1)
            {
                return Ok(false);
            }
        }
    }
    if let Some(o) = v.as_object() {
        if !size(s, "minProperties", "maxProperties", o.len()) {
            return Ok(false);
        }
        if let Some(a) = s.get("required").and_then(Value::as_array)
            && a.iter().any(|k| !o.contains_key(k.as_str().unwrap_or("")))
        {
            return Ok(false);
        }
        for (k, value) in o {
            if let Some(sub) = s.get("properties").and_then(|p| p.get(k)) {
                if !matches_schema(sub, root, value, depth + 1, work)? {
                    return Ok(false);
                }
            } else if let Some(sub) = s.get("additionalProperties")
                && !matches_schema(sub, root, value, depth + 1, work)?
            {
                return Ok(false);
            }
        }
    }
    if let Some(a) = v.as_array() {
        if !size(s, "minItems", "maxItems", a.len()) {
            return Ok(false);
        }
        if let Some(sub) = s.get("items") {
            for value in a {
                if !matches_schema(sub, root, value, depth + 1, work)? {
                    return Ok(false);
                }
            }
        }
    }
    if let Some(t) = v.as_str()
        && !size(s, "minLength", "maxLength", t.chars().count())
    {
        return Ok(false);
    }
    if v.is_number() {
        use std::cmp::Ordering::*;
        for (key, fail) in [
            ("minimum", Less),
            ("maximum", Greater),
            ("exclusiveMinimum", Less),
            ("exclusiveMaximum", Greater),
        ] {
            if let Some(bound) = s.get(key) {
                let c = numeric_cmp(v, bound).ok_or_else(bad)?;
                if c == fail || key.starts_with("exclusive") && c == Equal {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}
fn size(s: &Value, min: &str, max: &str, n: usize) -> bool {
    s.get(min)
        .and_then(Value::as_u64)
        .is_none_or(|m| n as u64 >= m)
        && s.get(max)
            .and_then(Value::as_u64)
            .is_none_or(|m| n as u64 <= m)
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validates_without_ignoring_assertions() {
        let s=Schema::compile(json!({"type":"object","properties":{"q":{"type":"string","minLength":1}},"required":["q"],"additionalProperties":false}),true).unwrap();
        assert!(s.validate(&json!({"q":"文"})).is_ok());
        for v in [json!({}), json!({"q":""}), json!({"q":"a","extra":1})] {
            assert!(s.validate(&v).is_err());
        }
        assert!(Schema::compile(json!({"type":"object","patternProperties":{}}), true).is_err());
    }
    #[test]
    fn local_refs_are_bounded_and_remote_refs_forbidden() {
        let s=Schema::compile(json!({"type":"object","$defs":{"id":{"type":"integer","minimum":9007199254740993u64}},"properties":{"id":{"$ref":"#/$defs/id"}}}),true).unwrap();
        assert!(s.validate(&json!({"id":9007199254740992u64})).is_err());
        assert!(s.validate(&json!({"id":9007199254740993u64})).is_ok());
        assert!(Schema::compile(json!({"type":"object","$ref":"#"}), true).is_err());
        assert!(
            Schema::compile(json!({"type":"object","$ref":"https://bad/schema"}), true).is_err()
        );
    }
    #[test]
    fn header_annotation_rejects_ambiguous_or_dynamic_paths() {
        assert!(Schema::compile(json!({"type":"object","properties":{"a":{"type":"string","x-mcp-header":"Region"},"b":{"type":"string","x-mcp-header":"region"}}}),true).is_err());
        assert!(Schema::compile(json!({"type":"object","properties":{"a":{"type":"array","items":{"type":"string","x-mcp-header":"X"}}}}),true).is_err());
    }
}
