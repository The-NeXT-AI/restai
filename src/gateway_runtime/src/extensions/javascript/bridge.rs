//! Bounded direct Serde <-> QuickJS bridge. No JSON text or intermediate DOM.
use rquickjs::{Array, Atom, Ctx, IntoJs, Object, Value, prelude::This};
use serde::{
    Serialize,
    de::{self, DeserializeOwned, DeserializeSeed, Visitor},
    ser,
};
use smallvec::SmallVec;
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
pub(super) fn error(v: impl fmt::Display) -> Failure {
    Failure(v.to_string())
}
type Result<T> = std::result::Result<T, Failure>;

pub(super) struct Budget {
    pub(super) remaining: usize,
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
    pub(super) fn string(&mut self, s: &str) -> Result<()> {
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

pub(super) fn number_bytes(value: impl fmt::Display) -> usize {
    struct Length(usize);
    impl fmt::Write for Length {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0 += text.len();
            Ok(())
        }
    }
    let mut length = Length(0);
    fmt::write(&mut length, format_args!("{value}")).expect("counting writer cannot fail");
    length.0
}

pub(super) fn number(n: f64) -> Result<()> {
    if !n.is_finite() || (n.fract() == 0.0 && n.abs() > 9_007_199_254_740_991.0) {
        return Err(error("number exceeds safe JSON range; use decimal text"));
    }
    Ok(())
}
pub(super) fn depth(n: usize) -> Result<()> {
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
        ctx,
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
    from_js_reusing(value, limit, None)
}
pub(super) fn from_js_reusing<'js, T: DeserializeOwned>(
    value: Value<'js>,
    limit: usize,
    registry: Option<&super::shared::Registry<'js>>,
) -> Result<(T, usize)> {
    from_normalized(normalize_reusing(value, "", registry)?, limit, registry)
}
fn from_normalized<'js, T: DeserializeOwned>(
    value: Value<'js>,
    limit: usize,
    registry: Option<&super::shared::Registry<'js>>,
) -> Result<(T, usize)> {
    let mut budget = Budget::new(limit);
    let value = T::deserialize(Decoder {
        value,
        budget: &mut budget,
        depth: 0,
        registry,
    })?;
    Ok((value, limit - budget.remaining))
}
// The private filter Output type can defer the full-root DOM handoff until
// JS roots are gone. All protocol/SDK typed outputs retain their normal Serde
// path. The checked Any downcast uses no unsafe or unchecked type coercion.
pub(super) fn from_js_call<'js, T: DeserializeOwned + 'static>(
    value: Value<'js>,
    limit: usize,
    registry: Option<&super::shared::Registry<'js>>,
) -> Result<(T, usize)> {
    if std::any::TypeId::of::<T>() != std::any::TypeId::of::<super::shared::Output>()
        || registry.is_none()
    {
        return from_js_reusing(value, limit, registry);
    }
    let value = normalize_reusing(value, "", registry)?;
    let Some(bytes) = registry
        .expect("checked registry")
        .root_output_bytes(&value)?
    else {
        // Ordinary/small/replaced outputs need no type-erased Box. Already
        // normalized exactly once: do not re-run toJSON or its getter.
        return from_normalized(value, limit, registry);
    };
    Budget::new(limit).add(bytes)?;
    let output: Box<dyn std::any::Any> = Box::new(super::shared::Output::Original);
    let output = output
        .downcast::<T>()
        .map_err(|_| error("private JSON output type mismatch"))?;
    Ok((*output, bytes))
}

struct Encoder<'a, 'js> {
    ctx: &'a Ctx<'js>,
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
        v.into_js(self.ctx).map_err(error)
    }
    small_int!(serialize_i8:i8,serialize_i16:i16,serialize_i32:i32,serialize_u8:u8,serialize_u16:u16,serialize_u32:u32);
    fn serialize_i64(self, v: i64) -> Result<Self::Ok> {
        if v.unsigned_abs() > 9_007_199_254_740_991 {
            return Err(error("integer exceeds safe JSON range"));
        }
        self.budget.add(number_bytes(v))?;
        v.into_js(self.ctx).map_err(error)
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
        self.budget.add(number_bytes(v))?;
        v.into_js(self.ctx).map_err(error)
    }
    fn serialize_char(self, v: char) -> Result<Self::Ok> {
        self.serialize_str(v.encode_utf8(&mut [0; 4]))
    }
    fn serialize_str(self, v: &str) -> Result<Self::Ok> {
        self.budget.string(v)?;
        v.into_js(self.ctx).map_err(error)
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
        Ok(Value::new_null(self.ctx.clone()))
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
// Serialize keys straight into the engine's intern table. In particular, a
// borrowed map string no longer becomes an owned serde_json::Value first.
// Keep the old Value serializer's accepted key types and number formatting.
struct MapKey<'js> {
    atom: Atom<'js>,
    bytes: usize,
}
impl<'js> MapKey<'js> {
    fn new(ctx: &Ctx<'js>, text: &str) -> Result<Self> {
        Ok(Self {
            atom: Atom::from_str(ctx.clone(), text).map_err(error)?,
            bytes: string_bytes(text),
        })
    }
}
struct KeyEncoder<'a, 'js>(&'a Ctx<'js>);
macro_rules! key_int {
    ($($method:ident:$ty:ty),*) => {$(
        fn $method(self, value: $ty) -> Result<Self::Ok> {
            self.serialize_str(&value.to_string())
        }
    )*};
}
macro_rules! invalid_key {
    ($($method:ident($($arg:ident:$ty:ty),*)),*) => {$(
        fn $method(self, $(_: $ty),*) -> Result<Self::Ok> {
            Err(error("JSON map key must be string"))
        }
    )*};
}
impl<'js> ser::Serializer for KeyEncoder<'_, 'js> {
    type Ok = MapKey<'js>;
    type Error = Failure;
    type SerializeSeq = ser::Impossible<Self::Ok, Failure>;
    type SerializeTuple = ser::Impossible<Self::Ok, Failure>;
    type SerializeTupleStruct = ser::Impossible<Self::Ok, Failure>;
    type SerializeTupleVariant = ser::Impossible<Self::Ok, Failure>;
    type SerializeMap = ser::Impossible<Self::Ok, Failure>;
    type SerializeStruct = ser::Impossible<Self::Ok, Failure>;
    type SerializeStructVariant = ser::Impossible<Self::Ok, Failure>;
    key_int!(serialize_i8:i8, serialize_i16:i16, serialize_i32:i32, serialize_i64:i64,
             serialize_u8:u8, serialize_u16:u16, serialize_u32:u32, serialize_u64:u64);
    fn serialize_i128(self, value: i128) -> Result<Self::Ok> {
        if let Ok(value) = i64::try_from(value) {
            self.serialize_i64(value)
        } else {
            self.serialize_u64(value.try_into().map_err(error)?)
        }
    }
    fn serialize_u128(self, value: u128) -> Result<Self::Ok> {
        self.serialize_u64(value.try_into().map_err(error)?)
    }
    fn serialize_f32(self, value: f32) -> Result<Self::Ok> {
        self.serialize_f64(value as f64)
    }
    fn serialize_f64(self, value: f64) -> Result<Self::Ok> {
        let number = serde_json::Number::from_f64(value)
            .ok_or_else(|| error("JSON map key must be string"))?;
        self.serialize_str(&number.to_string())
    }
    fn serialize_char(self, value: char) -> Result<Self::Ok> {
        self.serialize_str(value.encode_utf8(&mut [0; 4]))
    }
    fn serialize_str(self, value: &str) -> Result<Self::Ok> {
        MapKey::new(self.0, value)
    }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Self::Ok> {
        value.serialize(self)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<Self::Ok> {
        value.serialize(self)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        name: &'static str,
    ) -> Result<Self::Ok> {
        self.serialize_str(name)
    }
    fn collect_str<T: fmt::Display + ?Sized>(self, value: &T) -> Result<Self::Ok> {
        self.serialize_str(&value.to_string())
    }
    invalid_key!(serialize_bool(value:bool), serialize_bytes(value:&[u8]),
                 serialize_none(), serialize_unit(), serialize_unit_struct(name:&'static str));
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<Self::Ok> {
        Err(error("JSON map key must be string"))
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq> {
        Err(error("JSON map key must be string"))
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple> {
        Err(error("JSON map key must be string"))
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        Err(error("JSON map key must be string"))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        Err(error("JSON map key must be string"))
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap> {
        Err(error("JSON map key must be string"))
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct> {
        Err(error("JSON map key must be string"))
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant> {
        Err(error("JSON map key must be string"))
    }
}
enum CompoundData<'js> {
    Array(SmallVec<[Value<'js>; 8]>),
    Object(SmallVec<[(Atom<'js>, Value<'js>); 8]>),
}
struct Compound<'a, 'js> {
    encoder: Encoder<'a, 'js>,
    data: CompoundData<'js>,
    count: usize,
    key: Option<MapKey<'js>>,
    variant: Option<(Object<'js>, &'static str)>,
}
impl<'a, 'js> Compound<'a, 'js> {
    fn new(encoder: Encoder<'a, 'js>, array: bool) -> Result<Self> {
        depth(encoder.depth)?;
        encoder.budget.add(2)?;
        let data = if array {
            CompoundData::Array(SmallVec::new())
        } else {
            CompoundData::Object(SmallVec::new())
        };
        Ok(Self {
            encoder,
            data,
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
    fn item<T: Serialize + ?Sized>(&mut self, key: Option<MapKey<'js>>, v: &T) -> Result<()> {
        if self.count > 0 {
            self.encoder.budget.add(1)?;
        }
        if let Some(key) = &key {
            self.encoder.budget.add(key.bytes)?;
            self.encoder.budget.add(1)?;
        }
        let value = v.serialize(Encoder {
            ctx: self.encoder.ctx,
            budget: self.encoder.budget,
            depth: self.encoder.depth + 1,
        })?;
        match &mut self.data {
            CompoundData::Array(values) => values.push(value),
            CompoundData::Object(properties) => {
                properties.push((key.ok_or_else(|| error("missing map key"))?.atom, value))
            }
        }
        self.count += 1;
        Ok(())
    }
    fn field<T: Serialize + ?Sized>(&mut self, key: &str, v: &T) -> Result<()> {
        self.item(Some(MapKey::new(self.encoder.ctx, key)?), v)
    }
    fn end(self) -> Result<Value<'js>> {
        let value = match self.data {
            CompoundData::Array(values) => Array::from_values(self.encoder.ctx.clone(), &values)
                .map_err(error)?
                .into_value(),
            CompoundData::Object(properties) => {
                Object::from_data(self.encoder.ctx.clone(), &properties)
                    .map_err(error)?
                    .into_value()
            }
        };
        if let Some((outer, name)) = self.variant {
            outer.define_data_property(name, value).map_err(error)?;
            Ok(outer.into_value())
        } else {
            Ok(value)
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
        self.key = Some(key.serialize(KeyEncoder(self.encoder.ctx))?);
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<()> {
        let key = self.key.take().ok_or_else(|| error("missing map key"))?;
        self.item(Some(key), v)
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
fn normalize_reusing<'js>(
    value: Value<'js>,
    key: &str,
    registry: Option<&super::shared::Registry<'js>>,
) -> Result<Value<'js>> {
    if let Some(registry) = registry
        && registry.can_skip_normalize(&value)?
    {
        return Ok(value);
    }
    normalize(value, key)
}
fn omitted(value: &Value<'_>) -> bool {
    value.is_undefined() || value.is_function() || value.is_symbol()
}

// rquickjs's Value::is_array tests the direct QuickJS class, unlike JS's
// Array.isArray which follows Proxy targets. Keep the ORIGINAL object for
// reads so user Proxy traps are never bypassed. Never call Array::len on a
// Proxy: its infallible API can panic when a length getter throws.
fn array_object<'js>(value: &Value<'js>) -> Result<Option<Object<'js>>> {
    let mut target = value.clone();
    for _ in 0..=64 {
        if target.is_array() {
            return Ok(value.as_object().cloned());
        }
        let Some(proxy) = target.into_proxy() else {
            return Ok(None);
        };
        target = proxy.target().map_err(error)?.into_value();
    }
    Err(error("JS proxy depth exceeds 64"))
}

struct Decoder<'a, 'js> {
    value: Value<'js>,
    budget: &'a mut Budget,
    depth: usize,
    registry: Option<&'a super::shared::Registry<'js>>,
}
impl<'de> de::Deserializer<'de> for Decoder<'_, '_> {
    type Error = Failure;
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        depth(self.depth)?;
        if let Some(registry) = self.registry
            && let Some(branch) = registry.lookup(&self.value)?
        {
            return branch.deserialize(visitor, self.budget, self.depth);
        }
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
            self.budget.add(number_bytes(n))?;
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
        if let Some(a) = array_object(&self.value)? {
            let length: usize = a.get("length").map_err(error)?;
            self.budget.add(2 + length.saturating_sub(1))?;
            return visitor.visit_seq(Sequence {
                array: a,
                index: 0,
                length,
                budget: self.budget,
                depth: self.depth + 1,
                registry: self.registry,
            });
        }
        let object = self
            .value
            .into_object()
            .ok_or_else(|| error("unsupported JSON result type"))?;
        let mut keys = SmallVec::<[(Atom, String); 8]>::new();
        let mut key_bytes = 0usize;
        self.budget.add(2)?;
        for atom in object.keys::<Atom>() {
            let atom = atom.map_err(error)?;
            let key = atom.to_string().map_err(error)?;
            // Bound enumeration storage too, including omitted properties.
            key_bytes = key_bytes.saturating_add(string_bytes(&key) + 2);
            if key_bytes > self.budget.remaining {
                return Err(error("JS object keys exceed byte budget"));
            }
            keys.push((atom, key));
        }
        visitor.visit_map(Mapping {
            object,
            keys: keys.into_iter(),
            value: None,
            count: 0,
            budget: self.budget,
            depth: self.depth + 1,
            registry: self.registry,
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
    registry: Option<&'a super::shared::Registry<'js>>,
    array: Object<'js>,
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
        let value = normalize_reusing(
            self.array.get(self.index as u32).map_err(error)?,
            &self.index.to_string(),
            self.registry,
        )?;
        self.index += 1;
        seed.deserialize(Decoder {
            value,
            budget: self.budget,
            depth: self.depth,
            registry: self.registry,
        })
        .map(Some)
    }
    fn size_hint(&self) -> Option<usize> {
        Some(self.length - self.index)
    }
}
struct Mapping<'a, 'js> {
    registry: Option<&'a super::shared::Registry<'js>>,
    object: Object<'js>,
    keys: smallvec::IntoIter<[(Atom<'js>, String); 8]>,
    value: Option<Value<'js>>,
    count: usize,
    budget: &'a mut Budget,
    depth: usize,
}
impl<'de> de::MapAccess<'de> for Mapping<'_, '_> {
    type Error = Failure;
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>> {
        for (atom, key) in self.keys.by_ref() {
            let value =
                normalize_reusing(self.object.get(atom).map_err(error)?, &key, self.registry)?;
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
            registry: self.registry,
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
            if let Some(array) = array_object(value).map_err(S::Error::custom)? {
                let length: usize = array.get("length").map_err(S::Error::custom)?;
                let mut out = serializer.serialize_seq(Some(length))?;
                for i in 0..length {
                    let value = normalize(
                        array.get(i as u32).map_err(S::Error::custom)?,
                        &i.to_string(),
                    )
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

#[cfg(test)]
mod optimization_tests {
    use super::*;
    #[test]
    fn direct_map_keys_match_previous_value_serializer_and_charge_exact_bytes() {
        #[derive(Serialize)]
        struct Name<'a>(&'a str);
        #[derive(Serialize)]
        enum Variant {
            Unit,
            New(u8),
        }
        fn check<T: Serialize>(ctx: &Ctx<'_>, key: T) {
            let expected = match serde_json::to_value(&key) {
                Ok(serde_json::Value::String(s)) => Some(s),
                Ok(serde_json::Value::Number(n)) => Some(n.to_string()),
                _ => None,
            };
            let actual = key.serialize(KeyEncoder(ctx));
            match expected {
                Some(expected) => {
                    let key = actual.unwrap();
                    assert_eq!(key.atom.to_string().unwrap(), expected);
                    assert_eq!(key.bytes, serde_json::to_string(&expected).unwrap().len());
                }
                None => assert!(actual.is_err()),
            }
        }
        let rt = rquickjs::Runtime::new().unwrap();
        let cx = rquickjs::Context::full(&rt).unwrap();
        cx.with(|ctx| {
            check(&ctx, "a\0z\n\"世界");
            check(&ctx, Name("borrowed"));
            check(&ctx, '😀');
            check(&ctx, Variant::Unit);
            check(&ctx, Variant::New(1));
            check(&ctx, Some("some"));
            check(&ctx, None::<String>);
            check(&ctx, true);
            check(&ctx, (1, 2));
            check(&ctx, vec![1, 2]);
            check(&ctx, u64::MAX);
            check(&ctx, i64::MIN);
            check(&ctx, i128::MAX);
            check(&ctx, u128::MAX);
            check(&ctx, u64::MAX as i128);
            for n in [0.0, -0.0, 1.0, 1.5, 1e30, f64::NAN, f64::INFINITY] {
                check(&ctx, n);
            }
            check(&ctx, 1.25f32);
        });
    }
    #[test]
    fn direct_data_definitions_keep_duplicate_order_nul_proto_and_budget() {
        struct Entries;
        impl Serialize for Entries {
            fn serialize<S: ser::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                use ser::SerializeMap;
                let mut m = s.serialize_map(Some(5))?;
                m.serialize_entry("x", &1)?;
                m.serialize_entry("__proto__", &2)?;
                m.serialize_entry("x", &3)?;
                m.serialize_entry("a\0b", &4)?;
                m.serialize_entry("2", &5)?;
                m.end()
            }
        }
        let rt = rquickjs::Runtime::new().unwrap();
        let cx = rquickjs::Context::full(&rt).unwrap();
        cx.with(|ctx| {
            ctx.eval::<(), _>("Object.defineProperty(Object.prototype,'x',{set(){throw Error('setter')},configurable:true})").unwrap();
            let expected_bytes = r#"{"x":1,"__proto__":2,"x":3,"a\u0000b":4,"2":5}"#.len();
            let mut budget = Budget::new(expected_bytes);
            let value = to_js(&ctx, &Entries, &mut budget).unwrap();
            assert_eq!(budget.remaining, 0);
            assert!(to_js(&ctx, &Entries, &mut Budget::new(expected_bytes - 1)).is_err());
            ctx.globals().set("v", value).unwrap();
            assert!(ctx.eval::<bool, _>(r#"(()=>{const d=Object.getOwnPropertyDescriptor(v,'x');return Object.keys(v).join('|')==='2|x|__proto__|a\0b'&&v.x===3&&v['a\0b']===4&&v.__proto__===2&&Object.getPrototypeOf(v)===Object.prototype&&d.writable&&d.configurable&&d.enumerable})()"#).unwrap());
            let object = Object::new(ctx.clone()).unwrap();
            ctx.globals().set("sealed", object.clone()).unwrap();
            ctx.eval::<(), _>("Object.preventExtensions(sealed)").unwrap();
            assert!(object.define_data_property("no", "value").is_err());
            ctx.catch();
        });
    }
    #[test]
    fn escape_budget_matches_json_for_ascii_and_multibyte_text() {
        for byte in 0..=127u8 {
            let text = format!("世界😀{}\\\"", byte as char);
            assert_eq!(
                string_bytes(&text),
                serde_json::to_string(&text).unwrap().len()
            );
        }
        assert_eq!(string_bytes(""), 2);
    }
    #[test]
    fn allocation_free_number_lengths_keep_rust_display_budget() {
        for value in [
            0.0,
            -0.0,
            1.0,
            -5.0,
            0.00000001,
            1.23456789012345,
            9_007_199_254_740_991.0,
        ] {
            assert_eq!(number_bytes(value), value.to_string().len());
        }
        for value in [i64::MIN, -100, 0, 1, i64::MAX] {
            assert_eq!(number_bytes(value), value.to_string().len());
        }
    }
}
