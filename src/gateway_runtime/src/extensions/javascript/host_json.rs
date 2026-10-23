//! Direct JSON conversion for native helpers and parsed JSON responses.
//! This preserves the host helper's existing contract; the budgeted Serde
//! call bridge has different validation/accounting and is not interchangeable.
use crate::{Error, Result};
use rquickjs::{Array, Ctx, Object, Value as JsValue};
use serde_json::Value;

fn js_error(error: impl std::fmt::Display) -> Error {
    Error::Plugin(error.to_string())
}

pub(super) fn to_js<'js>(ctx: &Ctx<'js>, value: &Value) -> Result<JsValue<'js>> {
    convert(ctx, value, 0)
}

// Direct Rust-to-JS object transfer: no stringify + JS JSON.parse input bridge.
// Reject integers outside JS's safe range rather than corrupt token counts.
fn convert<'js>(ctx: &Ctx<'js>, value: &Value, depth: usize) -> Result<JsValue<'js>> {
    if depth > 64 {
        return Err(Error::Limit("JS value depth"));
    }
    Ok(match value {
        Value::Null => JsValue::new_null(ctx.clone()),
        Value::Bool(v) => JsValue::new_bool(ctx.clone(), *v),
        Value::Number(v) => {
            if v.as_u64().is_some_and(|v| v > 9_007_199_254_740_991)
                || v.as_i64().is_some_and(|v| v < -9_007_199_254_740_991)
            {
                return Err(Error::Plugin(
                    "integer exceeds JavaScript safe range; use decimal text".into(),
                ));
            }
            JsValue::new_float(
                ctx.clone(),
                v.as_f64()
                    .ok_or_else(|| Error::Plugin("invalid number".into()))?,
            )
        }
        Value::String(v) => rquickjs::String::from_str(ctx.clone(), v)
            .map_err(js_error)?
            .into_value(),
        Value::Array(values) => {
            let out = Array::new(ctx.clone()).map_err(js_error)?;
            for (index, value) in values.iter().enumerate() {
                out.set(index, convert(ctx, value, depth + 1)?)
                    .map_err(js_error)?;
            }
            out.into_value()
        }
        Value::Object(values) => {
            let out = Object::new(ctx.clone()).map_err(js_error)?;
            for (key, value) in values {
                out.prop(
                    key.as_str(),
                    rquickjs::object::Property::from(convert(ctx, value, depth + 1)?)
                        .writable()
                        .configurable()
                        .enumerable(),
                )
                .map_err(js_error)?;
            }
            out.into_value()
        }
    })
}

pub(super) fn parse<'js>(ctx: Ctx<'js>, data: String) -> rquickjs::Result<JsValue<'js>> {
    let value: Value = crate::json::from_str(&data)
        .map_err(|e| rquickjs::Error::new_from_js_message("JSON", "Value", e.to_string()))?;
    to_js(&ctx, &value)
        .map_err(|e| rquickjs::Error::new_from_js_message("JSON", "Value", e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rquickjs::{Context, Runtime};
    use serde_json::json;

    #[test]
    fn host_json_keeps_arrays_unicode_and_own_data_properties() {
        let rt = Runtime::new().unwrap();
        let cx = Context::full(&rt).unwrap();
        cx.with(|ctx| {
            ctx.eval::<(), _>(
                "Object.defineProperty(Object.prototype,'x',{set(){throw Error('setter')},configurable:true})",
            )
            .unwrap();
            let input = json!({
                "x": 7,
                "__proto__": {"own": true},
                "nul\0key": "中文😀",
                "array": [null, true, -1, "text"],
            });
            let value = to_js(&ctx, &input).unwrap();
            ctx.globals().set("value", value).unwrap();
            assert!(
                ctx.eval::<bool, _>(r#"(() => {
                    const d = Object.getOwnPropertyDescriptor(value, 'x');
                    return Object.getPrototypeOf(value) === Object.prototype
                        && Object.hasOwn(value, '__proto__') && value.__proto__.own
                        && value['nul\0key'] === '中文😀'
                        && Array.isArray(value.array) && value.array.length === 4
                        && value.array[0] === null && value.array[1] === true
                        && value.array[2] === -1 && value.array[3] === 'text'
                        && d.value === 7 && d.writable && d.enumerable && d.configurable;
                })()"#)
                .unwrap()
            );
        });
    }
    #[test]
    fn host_json_preserves_integer_and_depth_limits() {
        let rt = Runtime::new().unwrap();
        let cx = Context::full(&rt).unwrap();
        cx.with(|ctx| {
            for n in [json!(9007199254740991u64), json!(-9007199254740991i64)] {
                assert!(to_js(&ctx, &n).is_ok());
            }
            for n in [json!(9007199254740992u64), json!(-9007199254740992i64)] {
                assert!(to_js(&ctx, &n).is_err());
            }
            let mut value = Value::Null;
            for _ in 0..64 {
                value = json!([value]);
            }
            assert!(to_js(&ctx, &value).is_ok());
            assert!(matches!(
                to_js(&ctx, &json!([value])),
                Err(Error::Limit("JS value depth"))
            ));
        });
    }
    #[test]
    fn parsed_json_uses_the_same_host_conversion_and_errors() {
        let rt = Runtime::new().unwrap();
        let cx = Context::full(&rt).unwrap();
        cx.with(|ctx| {
            let value = parse(
                ctx.clone(),
                r#"{"array":[1,true,null],"text":"hello"}"#.into(),
            )
            .unwrap();
            ctx.globals().set("parsed", value).unwrap();
            assert!(
                ctx.eval::<bool, _>("parsed.array.length===3&&parsed.text==='hello'")
                    .unwrap()
            );
            assert!(parse(ctx.clone(), "{".into()).is_err());
            assert!(parse(ctx.clone(), "9007199254740992".into()).is_err());
        });
    }
}
