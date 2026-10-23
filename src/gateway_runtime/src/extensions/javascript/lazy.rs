//! Owned, bounded host snapshots; only accessed properties enter QuickJS.
//!
//! Native QuickJS data slots defer child conversion; the bounded arena never
//! contains JS handles or borrowed request data.
use super::bridge::{self, Budget, Failure};
use rquickjs::{Array, Ctx, Function, IntoJs, Object, Value, object::Property};
use serde::{Serialize, ser};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

type Result<T> = std::result::Result<T, Failure>;
fn error(e: impl std::fmt::Display) -> Failure {
    bridge::error(e)
}

/// QuickJS does not account Rust captures. Bound all retained arenas separately.
pub(super) struct Store {
    limit: usize,
    used: AtomicUsize,
    #[cfg(test)]
    loads: AtomicUsize,
}
impl Store {
    pub(super) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
            #[cfg(test)]
            loads: AtomicUsize::new(0),
        })
    }
    pub(super) fn reserve(self: &Arc<Self>, bytes: usize) -> Option<Lease> {
        self.used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(bytes).filter(|n| *n <= self.limit)
            })
            .ok()?;
        Some(Lease {
            store: self.clone(),
            bytes,
        })
    }
    #[cfg(test)]
    pub(super) fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
    fn available(&self) -> usize {
        self.limit.saturating_sub(self.used.load(Ordering::Relaxed))
    }
}
pub(super) struct Lease {
    store: Arc<Store>,
    bytes: usize,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.store.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Debug)]
enum Node {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<usize>),
    Object(Vec<(String, usize)>),
}
struct Entry {
    node: Node,
    span: usize,
    bytes: usize,
}
struct Snapshot {
    entries: Vec<Entry>,
    _lease: Lease,
}
struct Builder {
    entries: Vec<Entry>,
    heap: usize,
    allowance: usize,
    exhausted: bool,
}
impl Builder {
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.heap = self
            .heap
            .checked_add(bytes)
            .ok_or_else(|| error("JS host snapshot budget"))?;
        if self.heap > self.allowance {
            self.exhausted = true;
            return Err(error("JS host snapshot budget"));
        }
        Ok(())
    }
    fn push(&mut self, node: Node, span: usize, bytes: usize) -> Result<usize> {
        // Vec capacities grown from zero stay below twice the element count.
        self.charge(if self.entries.is_empty() {
            4 * std::mem::size_of::<Entry>()
        } else if self.entries.len() >= 2 {
            2 * std::mem::size_of::<Entry>()
        } else {
            0
        })?;
        let id = self.entries.len();
        self.entries.push(Entry { node, span, bytes });
        Ok(id)
    }
}
struct Encoder<'a> {
    builder: &'a mut Builder,
    budget: &'a mut Budget,
    depth: usize,
}
impl Encoder<'_> {
    fn leaf(self, node: Node, bytes: usize) -> Result<usize> {
        self.budget.add(bytes)?;
        self.builder.push(node, 1, bytes)
    }
}
macro_rules! small_int {($($method:ident:$t:ty),*)=>{$(fn $method(self,v:$t)->Result<Self::Ok>{self.serialize_i64(v as i64)})*};}
impl<'a> ser::Serializer for Encoder<'a> {
    type Ok = usize;
    type Error = Failure;
    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = Compound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = Compound<'a>;
    type SerializeStructVariant = Compound<'a>;
    fn serialize_bool(self, v: bool) -> Result<usize> {
        self.leaf(Node::Bool(v), if v { 4 } else { 5 })
    }
    small_int!(serialize_i8:i8,serialize_i16:i16,serialize_i32:i32,serialize_u8:u8,serialize_u16:u16,serialize_u32:u32);
    fn serialize_i64(self, v: i64) -> Result<usize> {
        if v.unsigned_abs() > 9_007_199_254_740_991 {
            return Err(error("integer exceeds safe JSON range"));
        }
        self.leaf(Node::Int(v), bridge::number_bytes(v))
    }
    fn serialize_u64(self, v: u64) -> Result<usize> {
        if v > 9_007_199_254_740_991 {
            return Err(error("integer exceeds safe JSON range"));
        }
        self.serialize_i64(v as i64)
    }
    fn serialize_i128(self, v: i128) -> Result<usize> {
        self.serialize_i64(v.try_into().map_err(error)?)
    }
    fn serialize_u128(self, v: u128) -> Result<usize> {
        self.serialize_u64(v.try_into().map_err(error)?)
    }
    fn serialize_f32(self, v: f32) -> Result<usize> {
        self.serialize_f64(v as f64)
    }
    fn serialize_f64(self, v: f64) -> Result<usize> {
        bridge::number(v)?;
        self.leaf(Node::Float(v), bridge::number_bytes(v))
    }
    fn serialize_char(self, v: char) -> Result<usize> {
        self.serialize_str(v.encode_utf8(&mut [0; 4]))
    }
    fn serialize_str(self, v: &str) -> Result<usize> {
        let bytes = bridge::string_bytes(v);
        self.budget.add(bytes)?;
        self.builder.charge(v.len())?;
        self.builder.push(Node::String(v.into()), 1, bytes)
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<usize> {
        v.serialize(self)
    }
    fn serialize_none(self) -> Result<usize> {
        self.serialize_unit()
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<usize> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<usize> {
        self.leaf(Node::Null, 4)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<usize> {
        self.serialize_unit()
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, v: &'static str) -> Result<usize> {
        self.serialize_str(v)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<usize> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        name: &'static str,
        v: &T,
    ) -> Result<usize> {
        let mut c = Compound::new(self, false)?;
        c.field(name, v)?;
        c.end()
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq> {
        Compound::new(self, true)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple> {
        self.serialize_seq(None)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        self.serialize_seq(None)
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
struct Compound<'a> {
    encoder: Encoder<'a>,
    array: bool,
    start: usize,
    before: usize,
    items: Vec<usize>,
    fields: Vec<(String, usize)>,
    key: Option<String>,
    variant: Option<&'static str>,
}
impl<'a> Compound<'a> {
    fn new(encoder: Encoder<'a>, array: bool) -> Result<Self> {
        bridge::depth(encoder.depth)?;
        encoder.builder.charge(256)?;
        let before = encoder.budget.remaining;
        encoder.budget.add(2)?;
        let start = encoder.builder.entries.len();
        Ok(Self {
            encoder,
            array,
            start,
            before,
            items: Vec::new(),
            fields: Vec::new(),
            key: None,
            variant: None,
        })
    }
    fn variant(encoder: Encoder<'a>, name: &'static str, array: bool) -> Result<Self> {
        encoder.budget.add(3)?;
        encoder.budget.string(name)?;
        let mut c = Self::new(encoder, array)?;
        c.variant = Some(name);
        c.encoder.depth += 1;
        Ok(c)
    }
    fn field<T: Serialize + ?Sized>(&mut self, key: &str, v: &T) -> Result<()> {
        self.item(Some(key.into()), v)
    }
    fn item<T: Serialize + ?Sized>(&mut self, key: Option<String>, v: &T) -> Result<()> {
        let count = if self.array {
            self.items.len()
        } else {
            self.fields.len()
        };
        if count > 0 {
            self.encoder.budget.add(1)?;
        }
        if let Some(key) = key.as_deref() {
            self.encoder.budget.string(key)?;
            self.encoder.budget.add(1)?;
        }
        let id = v.serialize(Encoder {
            builder: self.encoder.builder,
            budget: self.encoder.budget,
            depth: self.encoder.depth + 1,
        })?;
        if self.array {
            self.encoder.builder.charge(if self.items.is_empty() {
                4 * std::mem::size_of::<usize>()
            } else if self.items.len() >= 2 {
                2 * std::mem::size_of::<usize>()
            } else {
                0
            })?;
            self.items.push(id);
        } else {
            let key = key.ok_or_else(|| error("missing map key"))?;
            self.encoder.builder.charge(
                key.len()
                    + if self.fields.is_empty() {
                        4 * std::mem::size_of::<(String, usize)>()
                    } else if self.fields.len() >= 2 {
                        2 * std::mem::size_of::<(String, usize)>()
                    } else {
                        0
                    },
            )?;
            self.fields.push((key, id));
        }
        Ok(())
    }
    fn end(self) -> Result<usize> {
        let bytes = self.before - self.encoder.budget.remaining;
        let span = self.encoder.builder.entries.len() - self.start + 1;
        let node = if self.array {
            Node::Array(self.items)
        } else {
            Node::Object(self.fields)
        };
        let id = self.encoder.builder.push(node, span, bytes)?;
        if let Some(name) = self.variant {
            let outer = Node::Object(vec![(name.into(), id)]);
            self.encoder
                .builder
                .charge(name.len() + 2 * std::mem::size_of::<(String, usize)>())?;
            self.encoder
                .builder
                .push(outer, span + 1, bytes + bridge::string_bytes(name) + 3)
        } else {
            Ok(id)
        }
    }
}
macro_rules! sequence {($($trait:ident),*)=>{$(impl ser::$trait for Compound<'_>{type Ok=usize;type Error=Failure;fn serialize_element<T:Serialize+?Sized>(&mut self,v:&T)->Result<()>{self.item(None,v)}fn end(self)->Result<usize>{self.end()}})*};}
sequence!(SerializeSeq, SerializeTuple);
impl ser::SerializeTupleStruct for Compound<'_> {
    type Ok = usize;
    type Error = Failure;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<()> {
        self.item(None, v)
    }
    fn end(self) -> Result<usize> {
        self.end()
    }
}
impl ser::SerializeTupleVariant for Compound<'_> {
    type Ok = usize;
    type Error = Failure;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<()> {
        self.item(None, v)
    }
    fn end(self) -> Result<usize> {
        self.end()
    }
}
impl ser::SerializeMap for Compound<'_> {
    type Ok = usize;
    type Error = Failure;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<()> {
        self.key = Some(match serde_json::to_value(key).map_err(error)? {
            serde_json::Value::String(s) => s,
            serde_json::Value::Number(n) => n.to_string(),
            _ => return Err(error("JSON map key must be string")),
        });
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<()> {
        let key = self.key.take().ok_or_else(|| error("missing map key"))?;
        self.item(Some(key), v)
    }
    fn end(self) -> Result<usize> {
        self.end()
    }
}
macro_rules! structure {($($trait:ident),*)=>{$(impl ser::$trait for Compound<'_>{type Ok=usize;type Error=Failure;fn serialize_field<T:Serialize+?Sized>(&mut self,k:&'static str,v:&T)->Result<()>{self.field(k,v)}fn end(self)->Result<usize>{self.end()}})*};}
structure!(SerializeStruct, SerializeStructVariant);

#[cfg(test)]
pub(super) fn install(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    super::cache::eval!(
        ctx,
        "restai-internal-lazy",
        include_str!("scripts/runtime/lazy.js")
    )
}

pub(super) fn to_js<'js, T: Serialize + ?Sized>(
    ctx: &Ctx<'js>,
    value: &T,
    budget: &mut Budget,
    store: &Arc<Store>,
) -> Result<Value<'js>> {
    if !super::lazy_probe::worthwhile(value) {
        return bridge::to_js(ctx, value, budget);
    }
    let before = budget.remaining;
    let mut builder = Builder {
        entries: Vec::new(),
        heap: std::mem::size_of::<Snapshot>() + 64,
        allowance: store.available(),
        exhausted: false,
    };
    let root = value.serialize(Encoder {
        builder: &mut builder,
        budget,
        depth: 0,
    });
    if builder.exhausted {
        // Unreachable lazy objects may not have triggered QuickJS's own GC
        // yet. Never fail an otherwise valid input just because this optional
        // optimization has no capture budget left: use the original JS-heap-
        // accounted representation instead, with its full validation intact.
        drop(builder);
        ctx.run_gc();
        budget.remaining = before;
        return bridge::to_js(ctx, value, budget);
    }
    let root = root?;
    store
        .used
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.checked_add(builder.heap).filter(|n| *n <= store.limit)
        })
        .map_err(|_| error("JS host snapshot budget"))?;
    let snapshot = Arc::new(Snapshot {
        entries: builder.entries,
        _lease: Lease {
            store: store.clone(),
            bytes: builder.heap,
        },
    });
    snapshot.value(ctx, root).map_err(error)
}

impl Snapshot {
    fn value<'js>(self: &Arc<Self>, ctx: &Ctx<'js>, id: usize) -> rquickjs::Result<Value<'js>> {
        let entry = &self.entries[id];
        match &entry.node {
            Node::Null => Ok(Value::new_null(ctx.clone())),
            Node::Bool(v) => v.into_js(ctx),
            Node::Int(v) => v.into_js(ctx),
            Node::Float(v) => v.into_js(ctx),
            Node::String(v) => v.as_str().into_js(ctx),
            Node::Array(items) if items.is_empty() => {
                Array::new(ctx.clone()).map(Array::into_value)
            }
            Node::Object(fields) if fields.is_empty() => {
                Object::new(ctx.clone()).map(Object::into_value)
            }
            Node::Array(_) | Node::Object(_) => {
                // Small subtrees avoid per-slot lazy metadata and callbacks.
                if entry.span < 64 && entry.bytes < 4096 {
                    let object = if matches!(entry.node, Node::Array(_)) {
                        Array::new(ctx.clone())?.into_object()
                    } else {
                        Object::new(ctx.clone())?
                    };
                    self.fill(ctx, id, &object)?;
                    return Ok(object.into_value());
                }
                let target = match &entry.node {
                    Node::Array(items) => {
                        let a = Array::new(ctx.clone())?;
                        a.as_object().set("length", items.len())?;
                        a.into_object()
                    }
                    Node::Object(_) => Object::new(ctx.clone())?,
                    _ => unreachable!("container"),
                };
                let snapshot = self.clone();
                let load = Function::new(ctx.clone(), move |ctx: Ctx<'js>, key: String| {
                    let child = match &snapshot.entries[id].node {
                        Node::Array(items) => key
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| items.get(i))
                            .copied(),
                        Node::Object(fields) => fields
                            .iter()
                            .rev()
                            .find(|(k, _)| k == &key)
                            .map(|(_, id)| *id),
                        _ => None,
                    }
                    .ok_or_else(|| rquickjs::Error::new_from_js("host key", "value"))?;
                    #[cfg(test)]
                    snapshot._lease.store.loads.fetch_add(1, Ordering::Relaxed);
                    snapshot.value(&ctx, child)
                })?;
                match &entry.node {
                    Node::Array(_) => target.init_host_lazy_array(&load)?,
                    Node::Object(fields) => {
                        // Serde permits duplicate map keys. Define in FIRST-key
                        // order, but load the LAST value, just like the eager bridge.
                        let mut seen = std::collections::HashSet::with_capacity(fields.len());
                        for (key, _) in fields {
                            if seen.insert(key.as_str()) {
                                target.prop_host_lazy(key.as_str(), &load)?;
                            }
                        }
                    }
                    _ => unreachable!("container"),
                }
                Ok(target.into_value())
            }
        }
    }
    fn fill<'js>(
        self: &Arc<Self>,
        ctx: &Ctx<'js>,
        id: usize,
        target: &Object<'js>,
    ) -> rquickjs::Result<()> {
        match &self.entries[id].node {
            Node::Array(items) => {
                for (index, id) in items.iter().enumerate() {
                    target.prop(
                        index as u32,
                        Property::from(self.value(ctx, *id)?)
                            .writable()
                            .configurable()
                            .enumerable(),
                    )?;
                }
            }
            Node::Object(fields) => {
                for (key, id) in fields {
                    target.prop(
                        key.as_str(),
                        Property::from(self.value(ctx, *id)?)
                            .writable()
                            .configurable()
                            .enumerable(),
                    )?;
                }
            }
            _ => unreachable!("only containers have loaders"),
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/lazy_bench.rs"]
mod performance;
#[cfg(test)]
#[path = "tests/lazy.rs"]
mod tests;
