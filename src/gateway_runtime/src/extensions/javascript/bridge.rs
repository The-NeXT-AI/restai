//! Bounded direct Serde <-> QuickJS bridge. No JSON text or intermediate DOM.
use rquickjs::{Array, Ctx, IntoJs, Object, Value, prelude::This};
use serde::{
    Serialize,
    de::{self, DeserializeOwned, DeserializeSeed, Visitor},
    ser,
};
use std::fmt;

#[derive(Debug)]
pub(super) struct Failure(String);
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for Failure {}
impl ser::Error for Failure {
    fn custom<T: fmt::Display>(v: T) -> Self {
        Self(v.to_string())
    }
}
impl de::Error for Failure {
    fn custom<T: fmt::Display>(v: T) -> Self {
        Self(v.to_string())
    }
}
fn error(v: impl fmt::Display) -> Failure {
    Failure(v.to_string())
}
type Result<T> = std::result::Result<T, Failure>;

pub(super) struct Budget {
    remaining: usize,
}
impl Budget {
    pub(super) fn new(limit: usize) -> Self {
        Self { remaining: limit }
    }
    pub(super) fn add(&mut self, n: usize) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(n)
            .ok_or_else(|| error("JS value exceeds byte budget"))?;
        Ok(())
    }
    fn string(&mut self, s: &str) -> Result<()> {
        self.add(string_bytes(s))
    }
}
pub(super) fn string_bytes(s: &str) -> usize {
    let bytes = s.as_bytes();
    let quotes = memchr::memchr2_iter(b'"', b'\\', bytes).count();
    let controls = bytes.iter().filter(|b| **b < 32).count();
    let short = if controls == 0 {
        0
    } else {
        bytes
            .iter()
            .filter(|b| matches!(**b, b'\n' | b'\r' | b'\t' | 8 | 12))
            .count()
    };
    s.len()
        .saturating_add(2)
        .saturating_add(quotes)
        .saturating_add(controls.saturating_mul(5))
        .saturating_sub(short * 4)
}

fn number(n: f64) -> Result<()> {
    if !n.is_finite() || (n.fract() == 0.0 && n.abs() > 9_007_199_254_740_991.0) {
        return Err(error("number exceeds safe JSON range; use decimal text"));
    }
    Ok(())
}
fn depth(n: usize) -> Result<()> {
    if n > 64 {
        Err(error("JS value depth exceeds 64"))
    } else {
        Ok(())
    }
}
pub(super) fn to_js<'js, T: Serialize + ?Sized>(
    ctx: &Ctx<'js>,
    value: &T,
    budget: &mut Budget,
) -> Result<Value<'js>> {
    value.serialize(Encoder {
        ctx: ctx.clone(),
        budget,
        depth: 0,
    })
}
pub(super) fn from_js<T: DeserializeOwned>(value: Value<'_>, limit: usize) -> Result<T> {
    from_js_measured(value, limit).map(|v| v.0)
}
pub(super) fn from_js_measured<T: DeserializeOwned>(
    value: Value<'_>,
    limit: usize,
) -> Result<(T, usize)> {
    let mut budget = Budget::new(limit);
    let value = T::deserialize(Decoder {
        value: normalize(value, "")?,
        budget: &mut budget,
        depth: 0,
    })?;
    Ok((value, limit - budget.remaining))
}

struct Encoder<'a, 'js> {
    ctx: Ctx<'js>,
    budget: &'a mut Budget,
    depth: usize,
}
macro_rules! small_int {($($method:ident:$t:ty),*)=>{$(fn $method(self,v:$t)->Result<Self::Ok>{self.serialize_i64(v as i64)})*};}
impl<'a, 'js> ser::Serializer for Encoder<'a, 'js> {
    type Ok = Value<'js>;
    type Error = Failure;
    type SerializeSeq = Compound<'a, 'js>;
    type SerializeTuple = Compound<'a, 'js>;
    type SerializeTupleStruct = Compound<'a, 'js>;
    type SerializeTupleVariant = Compound<'a, 'js>;
    type SerializeMap = Compound<'a, 'js>;
    type SerializeStruct = Compound<'a, 'js>;
    type SerializeStructVariant = Compound<'a, 'js>;
    fn serialize_bool(self, v: bool) -> Result<Self::Ok> {
        self.budget.add(if v { 4 } else { 5 })?;
        v.into_js(&self.ctx).map_err(error)
    }
    small_int!(serialize_i8:i8,serialize_i16:i16,serialize_i32:i32,serialize_u8:u8,serialize_u16:u16,serialize_u32:u32);
    fn serialize_i64(self, v: i64) -> Result<Self::Ok> {
        if v.unsigned_abs() > 9_007_199_254_740_991 {
            return Err(error("integer exceeds safe JSON range"));
        }
        self.budget.add(v.to_string().len())?;
        v.into_js(&self.ctx).map_err(error)
    }
    fn serialize_u64(self, v: u64) -> Result<Self::Ok> {
        if v > 9_007_199_254_740_991 {
            return Err(error("integer exceeds safe JSON range"));
        }
        self.serialize_i64(v as i64)
    }
    fn serialize_i128(self, v: i128) -> Result<Self::Ok> {
        self.serialize_i64(v.try_into().map_err(error)?)
    }
    fn serialize_u128(self, v: u128) -> Result<Self::Ok> {
        self.serialize_u64(v.try_into().map_err(error)?)
    }
    fn serialize_f32(self, v: f32) -> Result<Self::Ok> {
        self.serialize_f64(v as f64)
    }
    fn serialize_f64(self, v: f64) -> Result<Self::Ok> {
        number(v)?;
        self.budget.add(v.to_string().len())?;
        v.into_js(&self.ctx).map_err(error)
    }
    fn serialize_char(self, v: char) -> Result<Self::Ok> {
        self.serialize_str(v.encode_utf8(&mut [0; 4]))
    }
    fn serialize_str(self, v: &str) -> Result<Self::Ok> {
        self.budget.string(v)?;
        v.into_js(&self.ctx).map_err(error)
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<Self::Ok> {
        v.serialize(self)
    }
    fn serialize_none(self) -> Result<Self::Ok> {
        self.serialize_unit()
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<Self::Ok> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<Self::Ok> {
        self.budget.add(4)?;
        Ok(Value::new_null(self.ctx))
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<Self::Ok> {
        self.serialize_unit()
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, v: &'static str) -> Result<Self::Ok> {
        self.serialize_str(v)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<Self::Ok> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        name: &'static str,
        v: &T,
    ) -> Result<Self::Ok> {
        let mut c = Compound::new(self, false)?;
        c.field(name, v)?;
        c.end()
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq> {
        Compound::new(self, true)
    }
    fn serialize_tuple(self, n: usize) -> Result<Self::SerializeTuple> {
        self.serialize_seq(Some(n))
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        n: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        self.serialize_seq(Some(n))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        Compound::variant(self, name, true)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap> {
        Compound::new(self, false)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct> {
        Compound::new(self, false)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant> {
        Compound::variant(self, name, false)
    }
}
struct Compound<'a, 'js> {
    encoder: Encoder<'a, 'js>,
    object: Object<'js>,
    array: bool,
    count: usize,
    key: Option<String>,
    variant: Option<(Object<'js>, &'static str)>,
}
impl<'a, 'js> Compound<'a, 'js> {
    fn new(encoder: Encoder<'a, 'js>, array: bool) -> Result<Self> {
        depth(encoder.depth)?;
        encoder.budget.add(2)?;
        let object = if array {
            Array::new(encoder.ctx.clone())
                .map_err(error)?
                .into_object()
        } else {
            Object::new(encoder.ctx.clone()).map_err(error)?
        };
        Ok(Self {
            encoder,
            object,
            array,
            count: 0,
            key: None,
            variant: None,
        })
    }
    fn variant(encoder: Encoder<'a, 'js>, name: &'static str, array: bool) -> Result<Self> {
        encoder.budget.add(3)?;
        encoder.budget.string(name)?;
        let outer = Object::new(encoder.ctx.clone()).map_err(error)?;
        let mut c = Self::new(encoder, array)?;
        c.variant = Some((outer, name));
        c.encoder.depth += 1;
        Ok(c)
    }
    fn item<T: Serialize + ?Sized>(&mut self, key: Option<&str>, v: &T) -> Result<()> {
        if self.count > 0 {
            self.encoder.budget.add(1)?;
        }
        if let Some(key) = key {
            self.encoder.budget.string(key)?;
            self.encoder.budget.add(1)?;
        }
        let value = v.serialize(Encoder {
            ctx: self.encoder.ctx.clone(),
            budget: self.encoder.budget,
            depth: self.encoder.depth + 1,
        })?;
        if self.array {
            self.object
                .prop(
                    self.count as u32,
                    rquickjs::object::Property::from(value)
                        .enumerable()
                        .writable()
                        .configurable(),
                )
                .map_err(error)?;
        } else {
            self.object
                .prop(
                    key.ok_or_else(|| error("missing map key"))?,
                    rquickjs::object::Property::from(value)
                        .writable()
                        .configurable()
                        .enumerable(),
                )
                .map_err(error)?;
        }
        self.count += 1;
        Ok(())
    }
    fn field<T: Serialize + ?Sized>(&mut self, key: &str, v: &T) -> Result<()> {
        self.item(Some(key), v)
    }
    fn end(self) -> Result<Value<'js>> {
        if let Some((outer, name)) = self.variant {
            outer.set(name, self.object).map_err(error)?;
            Ok(outer.into_value())
        } else {
            Ok(self.object.into_value())
        }
    }
}
macro_rules! sequence {($($trait:ident),*)=>{$(impl<'a,'js> ser::$trait for Compound<'a,'js>{type Ok=Value<'js>;type Error=Failure;fn serialize_element<T:Serialize+?Sized>(&mut self,v:&T)->Result<()>{self.item(None,v)}fn end(self)->Result<Self::Ok>{self.end()}})*};}
sequence!(SerializeSeq, SerializeTuple);
impl<'a, 'js> ser::SerializeTupleStruct for Compound<'a, 'js> {
    type Ok = Value<'js>;
    type Error = Failure;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<()> {
        self.item(None, v)
    }
    fn end(self) -> Result<Self::Ok> {
        self.end()
    }
}
impl<'a, 'js> ser::SerializeTupleVariant for Compound<'a, 'js> {
    type Ok = Value<'js>;
    type Error = Failure;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<()> {
        self.item(None, v)
    }
    fn end(self) -> Result<Self::Ok> {
        self.end()
    }
}
impl<'a, 'js> ser::SerializeMap for Compound<'a, 'js> {
    type Ok = Value<'js>;
    type Error = Failure;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<()> {
        let key = serde_json::to_value(key).map_err(error)?;
        self.key = Some(match key {
            serde_json::Value::String(s) => s,
            serde_json::Value::Number(n) => n.to_string(),
            _ => return Err(error("JSON map key must be string")),
        });
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<()> {
        let key = self.key.take().ok_or_else(|| error("missing map key"))?;
        self.field(&key, v)
    }
    fn end(self) -> Result<Self::Ok> {
        self.end()
    }
}
macro_rules! structure {($($trait:ident),*)=>{$(impl<'a,'js> ser::$trait for Compound<'a,'js>{type Ok=Value<'js>;type Error=Failure;fn serialize_field<T:Serialize+?Sized>(&mut self,k:&'static str,v:&T)->Result<()>{self.field(k,v)}fn end(self)->Result<Self::Ok>{self.end()}})*};}
structure!(SerializeStruct, SerializeStructVariant);

// Apply JSON's toJSON/omission rules without stringify -> parse. Each value is
// normalized once; returned objects are not recursively sent through toJSON.
fn normalize<'js>(value: Value<'js>, key: &str) -> Result<Value<'js>> {
    if let Some(object) = value.as_object() {
        let method: Value = object.get("toJSON").map_err(error)?;
        if let Some(function) = method.as_function() {
            return function.call((This(value), key)).map_err(error);
        }
    }
    Ok(value)
}
fn omitted(value: &Value<'_>) -> bool {
    value.is_undefined() || value.is_function() || value.is_symbol()
}

struct Decoder<'a, 'js> {
    value: Value<'js>,
    budget: &'a mut Budget,
    depth: usize,
}
impl<'de> de::Deserializer<'de> for Decoder<'_, '_> {
    type Error = Failure;
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        depth(self.depth)?;
        if self.value.is_null() || omitted(&self.value) {
            self.budget.add(4)?;
            return visitor.visit_unit();
        }
        if let Some(v) = self.value.as_bool() {
            self.budget.add(if v { 4 } else { 5 })?;
            return visitor.visit_bool(v);
        }
        if let Some(n) = self.value.as_number() {
            number(n)?;
            self.budget.add(n.to_string().len())?;
            return if n.fract() == 0.0 {
                visitor.visit_i64(n as i64)
            } else {
                visitor.visit_f64(n)
            };
        }
        if let Some(s) = self.value.as_string() {
            let s = s.to_string().map_err(error)?;
            self.budget.string(&s)?;
            return visitor.visit_string(s);
        }
        if let Some(a) = self.value.as_array() {
            self.budget.add(2 + a.len().saturating_sub(1))?;
            return visitor.visit_seq(Sequence {
                array: a.clone(),
                index: 0,
                length: a.len(),
                budget: self.budget,
                depth: self.depth + 1,
            });
        }
        let object = self
            .value
            .into_object()
            .ok_or_else(|| error("unsupported JSON result type"))?;
        let mut keys = Vec::new();
        let mut key_bytes = 0usize;
        self.budget.add(2)?;
        for key in object.keys::<String>() {
            let key = key.map_err(error)?;
            // Bound enumeration storage too, including omitted properties.
            key_bytes = key_bytes.saturating_add(string_bytes(&key) + 2);
            if key_bytes > self.budget.remaining {
                return Err(error("JS object keys exceed byte budget"));
            }
            keys.push(key);
        }
        visitor.visit_map(Mapping {
            object,
            keys: keys.into_iter(),
            value: None,
            count: 0,
            budget: self.budget,
            depth: self.depth + 1,
        })
    }
    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value> {
        if self.value.is_null() || omitted(&self.value) {
            self.budget.add(4)?;
            v.visit_none()
        } else {
            v.visit_some(self)
        }
    }
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        v: V,
    ) -> Result<V::Value> {
        v.visit_newtype_struct(self)
    }
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        v: V,
    ) -> Result<V::Value> {
        if let Some(s) = self.value.as_string() {
            let s = s.to_string().map_err(error)?;
            self.budget.string(&s)?;
            v.visit_enum(de::value::StringDeserializer::<Failure>::new(s))
        } else {
            Err(error("expected string enum"))
        }
    }
    serde::forward_to_deserialize_any! {bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map struct identifier ignored_any}
}
struct Sequence<'a, 'js> {
    array: Array<'js>,
    index: usize,
    length: usize,
    budget: &'a mut Budget,
    depth: usize,
}
impl<'de> de::SeqAccess<'de> for Sequence<'_, '_> {
    type Error = Failure;
    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>> {
        if self.index == self.length {
            return Ok(None);
        }
        let value = normalize(
            self.array.get(self.index).map_err(error)?,
            &self.index.to_string(),
        )?;
        self.index += 1;
        seed.deserialize(Decoder {
            value,
            budget: self.budget,
            depth: self.depth,
        })
        .map(Some)
    }
    fn size_hint(&self) -> Option<usize> {
        Some(self.length - self.index)
    }
}
struct Mapping<'a, 'js> {
    object: Object<'js>,
    keys: std::vec::IntoIter<String>,
    value: Option<Value<'js>>,
    count: usize,
    budget: &'a mut Budget,
    depth: usize,
}
impl<'de> de::MapAccess<'de> for Mapping<'_, '_> {
    type Error = Failure;
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>> {
        for key in self.keys.by_ref() {
            let value = normalize(self.object.get(&key).map_err(error)?, &key)?;
            if omitted(&value) {
                continue;
            }
            self.budget.string(&key)?;
            self.budget.add(if self.count == 0 { 1 } else { 2 })?;
            self.count += 1;
            self.value = Some(value);
            return seed
                .deserialize(de::value::StringDeserializer::<Failure>::new(key))
                .map(Some);
        }
        Ok(None)
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value> {
        let value = self
            .value
            .take()
            .ok_or_else(|| error("missing map value"))?;
        seed.deserialize(Decoder {
            value,
            budget: self.budget,
            depth: self.depth,
        })
    }
}

pub(super) fn stringify(value: Value<'_>, limit: usize) -> Result<Vec<u8>> {
    struct Bounded {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
                return Err(std::io::Error::other(
                    "JS serialization exceeds byte budget",
                ));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    struct Json<'js> {
        value: Value<'js>,
        depth: usize,
    }
    impl Serialize for Json<'_> {
        fn serialize<S: ser::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            use serde::ser::{Error, SerializeMap, SerializeSeq};
            depth(self.depth).map_err(S::Error::custom)?;
            let value = &self.value;
            if value.is_null() || omitted(value) {
                return serializer.serialize_unit();
            }
            if let Some(v) = value.as_bool() {
                return serializer.serialize_bool(v);
            }
            if let Some(v) = value.as_number() {
                number(v).map_err(S::Error::custom)?;
                return if v.fract() == 0.0 {
                    serializer.serialize_i64(v as i64)
                } else {
                    serializer.serialize_f64(v)
                };
            }
            if let Some(v) = value.as_string() {
                return serializer.serialize_str(&v.to_string().map_err(S::Error::custom)?);
            }
            if let Some(array) = value.as_array() {
                let length = array.len();
                let mut out = serializer.serialize_seq(Some(length))?;
                for i in 0..length {
                    let value = normalize(array.get(i).map_err(S::Error::custom)?, &i.to_string())
                        .map_err(S::Error::custom)?;
                    out.serialize_element(&Json {
                        value,
                        depth: self.depth + 1,
                    })?;
                }
                return out.end();
            }
            let object = value
                .as_object()
                .ok_or_else(|| S::Error::custom("unsupported JSON result type"))?;
            let mut out = serializer.serialize_map(None)?;
            for key in object.keys::<String>() {
                let key = key.map_err(S::Error::custom)?;
                let value = normalize(object.get(&key).map_err(S::Error::custom)?, &key)
                    .map_err(S::Error::custom)?;
                if !omitted(&value) {
                    out.serialize_entry(
                        &key,
                        &Json {
                            value,
                            depth: self.depth + 1,
                        },
                    )?;
                }
            }
            out.end()
        }
    }
    let value = normalize(value, "")?;
    if omitted(&value) {
        return Err(error("stringify requires a JSON root value"));
    }
    let mut output = Bounded {
        bytes: Vec::new(),
        limit,
    };
    simd_json::serde::to_writer(&mut output, &Json { value, depth: 0 }).map_err(error)?;
    Ok(output.bytes)
}
