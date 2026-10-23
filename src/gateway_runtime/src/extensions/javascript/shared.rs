//! Owned JSON bridge: retain the original immutable DOM instead of duplicating
//! it into an arena. A call-scoped identity map recovers provably unchanged host subtrees.
//! It holds JS roots only for this call; loaders capture a Weak registry, never
//! a strong JS handle. Retained inputs remain valid, but cannot reuse an expired
//! call's provenance. No raw pointers, global identity hashes or unsafe code.
use super::{
    bridge::{self, Budget, Failure},
    lazy::{Lease, Store},
};
use rquickjs::{Array, Atom, Ctx, Function, Object, Value};
use serde::de::{self, DeserializeSeed, Visitor};
use serde_json::Value as Json;
use smallvec::SmallVec;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

// Proof metadata is an optional acceleration, never a reason to reject a
// valid input. Bound both observation storage and ordinal lookahead so a wide
// object read in full cannot turn recording into quadratic work.
const MAX_OBSERVED_PROPERTIES: usize = 64;
const MAX_ORDINAL_SCAN: usize = 256;
// A narrow container's existing metadata is cheaper than a second native
// function/payload/transition. Bound that eager work to fewer than 32 slots;
// wider objects/arrays get an O(1) pending body regardless of subtree size.
// This does not change the input's validation, ownership or size-probe policy.
const DEFER_CONTAINER_FROM: usize = 32;

type Result<T> = std::result::Result<T, Failure>;

pub(super) struct Registry<'js> {
    entries: RefCell<HashMap<Value<'js>, Arc<Branch>>>,
    observed: RefCell<HashMap<usize, Observed<'js>>>,
    next_branch: Cell<usize>,
    #[cfg(test)]
    materialized: Cell<usize>,
    #[cfg(test)]
    recovered: std::sync::atomic::AtomicUsize,
}
struct Observed<'js> {
    properties: Vec<(Atom<'js>, Value<'js>, u32)>,
    _leases: Vec<Lease>,
}
struct Root {
    value: Arc<Json>,
    store: Arc<Store>,
    json_bytes: usize,
    _lease: Lease,
}
#[derive(Clone)]
enum Segment {
    Index(usize),
    Key(String),
}
pub(super) struct Branch {
    id: usize,
    root: Arc<Root>,
    path: Vec<Segment>,
    clean: AtomicBool,
    _lease: Lease,
}
impl Branch {
    fn get(&self) -> &Json {
        let mut value = &*self.root.value;
        for segment in &self.path {
            value = match segment {
                Segment::Index(i) => &value[*i],
                Segment::Key(k) => &value[k],
            };
        }
        value
    }
    fn value<'js>(
        root: Arc<Root>,
        path: Vec<Segment>,
        ctx: &Ctx<'js>,
        registry: &Weak<Registry<'js>>,
    ) -> rquickjs::Result<Value<'js>> {
        let bytes = 1024
            + path.capacity() * std::mem::size_of::<Segment>()
            + path
                .iter()
                .map(|s| match s {
                    Segment::Key(k) => k.capacity(),
                    _ => 0,
                })
                .sum::<usize>();
        let Some(lease) = root.store.reserve(bytes) else {
            let value = path.iter().fold(&*root.value, |v, s| match s {
                Segment::Index(i) => &v[*i],
                Segment::Key(k) => &v[k],
            });
            return bridge::to_js(ctx, value, &mut Budget::new(usize::MAX)).map_err(js_error);
        };
        let id = if let Some(registry) = registry.upgrade() {
            let id = registry.next_branch.get();
            registry.next_branch.set(
                id.checked_add(1)
                    .ok_or_else(|| js_error("host branch identity overflow"))?,
            );
            id
        } else {
            0
        };
        let branch = Arc::new(Self {
            id,
            root,
            path,
            clean: AtomicBool::new(true),
            _lease: lease,
        });
        let (array, count) = match branch.get() {
            Json::Array(items) => (true, items.len()),
            Json::Object(fields) => (false, fields.len()),
            _ => unreachable!("shared container"),
        };
        let weak = registry.clone();
        let target = if count < DEFER_CONTAINER_FROM {
            branch.materialize(ctx, &weak)?
        } else {
            let captured = branch.clone();
            let materialize = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
                captured.materialize(&ctx, &weak)
            })?;
            Object::new_host_lazy_container(ctx.clone(), array, count, &materialize)?
        };
        let value = target.into_value();
        if let Some(registry) = registry.upgrade() {
            registry.entries.borrow_mut().insert(value.clone(), branch);
        }
        Ok(value)
    }
    // Expand metadata for this container only. Child values remain existing
    // native lazy DATA slots, so constructing a large child placeholder does
    // not prebuild its keys, array indices or any descendants.
    fn materialize<'js>(
        self: &Arc<Self>,
        ctx: &Ctx<'js>,
        registry: &Weak<Registry<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        #[cfg(test)]
        if let Some(registry) = registry.upgrade() {
            registry.materialized.set(registry.materialized.get() + 1);
        }
        let branch = self;
        let target = match branch.get() {
            Json::Array(items) => {
                let array = Array::new(ctx.clone())?;
                array.as_object().set("length", items.len())?;
                array.into_object()
            }
            Json::Object(_) => Object::new(ctx.clone())?,
            _ => unreachable!("shared roots are sizeable containers"),
        };
        let captured = branch.clone();
        let weak = registry.clone();
        // One native loader per container; QuickJS owns/traces a reference in
        // every AUTOINIT data slot. After first access the slot is ordinary.
        let load = Function::new(ctx.clone(), move |ctx: Ctx<'js>, key: String| {
            captured.clean.store(false, Ordering::Relaxed);
            let segment = match captured.get() {
                Json::Array(_) => Segment::Index(key.parse().map_err(js_error)?),
                Json::Object(_) => Segment::Key(key.clone()),
                _ => unreachable!("native container loader"),
            };
            let registry = weak.upgrade().filter(|r| {
                r.observed
                    .borrow()
                    .get(&captured.id)
                    .is_none_or(|o| o.properties.len() < MAX_OBSERVED_PROPERTIES)
            });
            let ordinal = if registry.is_some() {
                match captured.get() {
                    Json::Array(_) => key.parse::<u32>().ok(),
                    Json::Object(fields) if fields.len() <= MAX_ORDINAL_SCAN => fields
                        .keys()
                        .position(|k| k == &key)
                        .and_then(|i| u32::try_from(i).ok()),
                    _ => None,
                }
            } else {
                None
            };
            let child = captured.child(&ctx, segment, &weak)?;
            // Provenance is call-scoped and separately charged. If metadata
            // cannot be retained, clean=false forces the regular decoder.
            if let Some(registry) = registry
                && let Some(ordinal) = ordinal
                && let Some(lease) = captured.root.store.reserve(1024)
            {
                let atom = Atom::from_str(ctx.clone(), &key)?;
                let mut observed = registry.observed.borrow_mut();
                let entry = observed.entry(captured.id).or_insert_with(|| Observed {
                    properties: Vec::new(),
                    _leases: Vec::new(),
                });
                entry.properties.push((atom, child.clone(), ordinal));
                entry._leases.push(lease);
            }
            Ok::<_, rquickjs::Error>(child)
        })?;
        match branch.get() {
            Json::Array(_) => target.init_host_lazy_array(&load)?,
            Json::Object(fields) => {
                for key in fields.keys() {
                    target.prop_host_lazy(key.as_str(), &load)?;
                }
            }
            _ => unreachable!("native container"),
        }
        Ok(target)
    }
    fn child<'js>(
        &self,
        ctx: &Ctx<'js>,
        segment: Segment,
        registry: &Weak<Registry<'js>>,
    ) -> rquickjs::Result<Value<'js>> {
        let value = match &segment {
            Segment::Index(i) => &self.get()[*i],
            Segment::Key(k) => &self.get()[k],
        };
        if super::lazy_probe::worthwhile(value) {
            let mut path = self.path.clone();
            path.push(segment);
            Self::value(self.root.clone(), path, ctx, registry)
        } else {
            bridge::to_js(ctx, value, &mut Budget::new(usize::MAX)).map_err(js_error)
        }
    }
    pub(super) fn deserialize<'de, V: Visitor<'de>>(
        &self,
        visitor: V,
        budget: &mut Budget,
        depth: usize,
    ) -> Result<V::Value> {
        de::Deserializer::deserialize_any(
            Host {
                value: self.get(),
                budget,
                depth,
            },
            visitor,
        )
    }
}
fn js_error(error: impl std::fmt::Display) -> rquickjs::Error {
    rquickjs::Error::new_from_js_message("shared JSON", "value", error.to_string())
}

pub(super) fn to_js<'js>(
    ctx: &Ctx<'js>,
    value: &Arc<Json>,
    budget: &mut Budget,
    store: &Arc<Store>,
) -> Result<(Value<'js>, Option<Rc<Registry<'js>>>)> {
    // The caller has already run the bounded size probe, so small packets never
    // allocate an Arc, registry or host lease on this path.
    let before = budget.remaining;
    let heap = scan(value, budget, 0)?;
    let Some(lease) = store.reserve(
        heap.saturating_add(std::mem::size_of::<Root>() + std::mem::size_of::<Json>() + 64),
    ) else {
        budget.remaining = before;
        ctx.run_gc();
        return bridge::to_js(ctx, &**value, budget).map(|v| (v, None));
    };
    let registry = Rc::new(Registry {
        entries: RefCell::new(HashMap::new()),
        observed: RefCell::new(HashMap::new()),
        next_branch: Cell::new(0),
        #[cfg(test)]
        materialized: Cell::new(0),
        #[cfg(test)]
        recovered: std::sync::atomic::AtomicUsize::new(0),
    });
    let root = Arc::new(Root {
        value: value.clone(),
        store: store.clone(),
        json_bytes: before - budget.remaining,
        _lease: lease,
    });
    let output =
        Branch::value(root, Vec::new(), ctx, &Rc::downgrade(&registry)).map_err(bridge::error)?;
    Ok((output, Some(registry)))
}
impl<'js> Registry<'js> {
    pub(super) fn lookup(&self, value: &Value<'js>) -> Result<Option<Arc<Branch>>> {
        let branch = self.recoverable(value)?;
        #[cfg(test)]
        if branch.is_some() {
            self.recovered.fetch_add(1, Ordering::Relaxed);
        }
        Ok(branch)
    }
    // Host JSON cannot contain callable toJSON values. Skip the observable
    // lookup only after proving own data and BOTH canonical prototype chains
    // unchanged and free of toJSON. Getters/outer Proxies still take normalize.
    pub(super) fn can_skip_normalize(&self, value: &Value<'js>) -> Result<bool> {
        self.recoverable(value).map(|branch| branch.is_some())
    }
    // Only this call's entire input root can be handed back. A subtree or an
    // old input retained from another call must still use the normal decoder.
    // scan validated/charged every leaf before execution; unchanged proof
    // preserves that full-root JSON representation and output depth zero.
    pub(super) fn root_output_bytes(&self, value: &Value<'js>) -> Result<Option<usize>> {
        Ok(self
            .recoverable(value)?
            .and_then(|branch| branch.path.is_empty().then_some(branch.root.json_bytes)))
    }
    fn recoverable(&self, value: &Value<'js>) -> Result<Option<Arc<Branch>>> {
        // Value's Eq/Hash compares exact engine identity; an outer user Proxy
        // is a DIFFERENT key and its traps must still run in the normal decoder.
        if !value.is_object() {
            return Ok(None);
        }
        let branch = self.entries.borrow().get(value).cloned();
        let Some(branch) = branch else {
            return Ok(None);
        };
        if !self.unchanged(value, &branch, 0) {
            return Ok(None);
        }
        let safe: Function = value
            .ctx()
            .globals()
            .get("__restai_lazy_export_safe")
            .map_err(bridge::error)?;
        if !safe.call::<_, bool>(()).map_err(bridge::error)? {
            return Ok(None);
        }
        Ok(Some(branch))
    }
    fn unchanged(&self, value: &Value<'js>, branch: &Arc<Branch>, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        let count = match branch.get() {
            Json::Array(items) => items.len(),
            Json::Object(fields) => fields.len(),
            _ => return false,
        };
        let Some(object) = value.as_object() else {
            return false;
        };
        if branch.clean.load(Ordering::Relaxed) {
            return object.is_host_lazy_pristine(count);
        }
        let observed = self.observed.borrow();
        let Some(observed) = observed.get(&branch.id) else {
            return false;
        };
        if !object.is_host_lazy_unchanged(count, &observed.properties) {
            return false;
        }
        observed.properties.iter().all(|(_, child, _)| {
            if !child.is_object() {
                return true;
            }
            // Identity is insufficient: aliases may have changed descendants.
            // Untracked/eager small child objects conservatively fall back.
            let child_branch = self.entries.borrow().get(child).cloned();
            child_branch.is_some_and(|b| self.unchanged(child, &b, depth + 1))
        })
    }
}

// Complete validation remains BEFORE calling the hook. Charge retained original
// DOM capacities, not just serialized bytes. Map-node accounting is deliberately
// conservative for BOTH serde_json's BTreeMap and preserve_order/IndexMap modes.
fn scan(value: &Json, budget: &mut Budget, depth: usize) -> Result<usize> {
    if value.is_array() || value.is_object() {
        bridge::depth(depth)?;
    }
    Ok(match value {
        Json::Null => {
            budget.add(4)?;
            0
        }
        Json::Bool(v) => {
            budget.add(if *v { 4 } else { 5 })?;
            0
        }
        Json::Number(n) => {
            if let Some(n) = n.as_i64() {
                if n.unsigned_abs() > 9_007_199_254_740_991 {
                    return Err(bridge::error("integer exceeds safe JSON range"));
                }
                budget.add(bridge::number_bytes(n))?;
            } else {
                let n = n
                    .as_f64()
                    .ok_or_else(|| bridge::error("invalid JSON number"))?;
                bridge::number(n)?;
                budget.add(bridge::number_bytes(n))?;
            }
            0
        }
        Json::String(s) => {
            budget.string(s)?;
            s.capacity()
        }
        Json::Array(items) => {
            budget.add(2 + items.len().saturating_sub(1))?;
            let mut heap = items.capacity() * std::mem::size_of::<Json>();
            for v in items {
                heap = heap.saturating_add(scan(v, budget, depth + 1)?);
            }
            heap
        }
        Json::Object(fields) => {
            budget.add(2 + fields.len().saturating_sub(1))?;
            let mut heap = 1024usize.saturating_add(
                fields
                    .len()
                    .saturating_mul(4 * std::mem::size_of::<(String, Json)>() + 128),
            );
            for (key, v) in fields {
                budget.string(key)?;
                budget.add(1)?;
                heap =
                    heap.saturating_add(key.capacity())
                        .saturating_add(scan(v, budget, depth + 1)?);
            }
            heap
        }
    })
}

// Feed the actual Serde visitor directly from host data: no intermediate JSON
// text, no temporary cloned DOM, and no QuickJS values for the recovered tree.
// Numbers/key order must match the JS decoder, not Value::clone (1.0 -> 1,
// negative zero -> 0, and JS's integer-index keys before other own keys).
struct Host<'a> {
    value: &'a Json,
    budget: &'a mut Budget,
    depth: usize,
}
impl<'de> de::Deserializer<'de> for Host<'_> {
    type Error = Failure;
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        bridge::depth(self.depth)?;
        match self.value {
            Json::Null => {
                self.budget.add(4)?;
                visitor.visit_unit()
            }
            Json::Bool(v) => {
                self.budget.add(if *v { 4 } else { 5 })?;
                visitor.visit_bool(*v)
            }
            Json::Number(n) => {
                let n = n
                    .as_f64()
                    .ok_or_else(|| bridge::error("invalid JSON number"))?;
                bridge::number(n)?;
                self.budget.add(bridge::number_bytes(n))?;
                if n.fract() == 0.0 {
                    visitor.visit_i64(n as i64)
                } else {
                    visitor.visit_f64(n)
                }
            }
            Json::String(s) => {
                self.budget.string(s)?;
                visitor.visit_str(s)
            }
            Json::Array(items) => {
                self.budget.add(2 + items.len().saturating_sub(1))?;
                visitor.visit_seq(HostSeq {
                    items: items.iter(),
                    budget: self.budget,
                    depth: self.depth + 1,
                })
            }
            Json::Object(fields) => {
                self.budget.add(2)?;
                let mut entries = SmallVec::<[(&str, &Json); 8]>::new();
                let mut bytes = 0usize;
                for (k, v) in fields {
                    bytes = bytes.saturating_add(bridge::string_bytes(k) + 2);
                    if bytes > self.budget.remaining {
                        return Err(bridge::error("JS object keys exceed byte budget"));
                    }
                    entries.push((k, v));
                }
                if entries.iter().any(|(k, _)| index_key(k).is_some()) {
                    entries.sort_by_key(|(k, _)| index_key(k).map_or((1, 0), |n| (0, n)));
                }
                visitor.visit_map(HostMap {
                    entries: entries.into_iter(),
                    value: None,
                    count: 0,
                    budget: self.budget,
                    depth: self.depth + 1,
                })
            }
        }
    }
    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value> {
        if self.value.is_null() {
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
        if let Some(s) = self.value.as_str() {
            self.budget.string(s)?;
            v.visit_enum(de::value::StrDeserializer::<Failure>::new(s))
        } else {
            Err(bridge::error("expected string enum"))
        }
    }
    serde::forward_to_deserialize_any! {bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map struct identifier ignored_any}
}
fn index_key(key: &str) -> Option<u32> {
    key.parse::<u32>()
        .ok()
        .filter(|n| *n != u32::MAX && n.to_string() == key)
}
struct HostSeq<'a> {
    items: std::slice::Iter<'a, Json>,
    budget: &'a mut Budget,
    depth: usize,
}
impl<'de> de::SeqAccess<'de> for HostSeq<'_> {
    type Error = Failure;
    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>> {
        self.items
            .next()
            .map(|value| {
                seed.deserialize(Host {
                    value,
                    budget: self.budget,
                    depth: self.depth,
                })
            })
            .transpose()
    }
    fn size_hint(&self) -> Option<usize> {
        Some(self.items.len())
    }
}
struct HostMap<'a> {
    entries: smallvec::IntoIter<[(&'a str, &'a Json); 8]>,
    value: Option<&'a Json>,
    count: usize,
    budget: &'a mut Budget,
    depth: usize,
}
impl<'de> de::MapAccess<'de> for HostMap<'_> {
    type Error = Failure;
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>> {
        let Some((key, value)) = self.entries.next() else {
            return Ok(None);
        };
        self.budget.string(key)?;
        self.budget.add(if self.count == 0 { 1 } else { 2 })?;
        self.count += 1;
        self.value = Some(value);
        seed.deserialize(de::value::StrDeserializer::<Failure>::new(key))
            .map(Some)
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value> {
        seed.deserialize(Host {
            value: self
                .value
                .take()
                .ok_or_else(|| bridge::error("missing map value"))?,
            budget: self.budget,
            depth: self.depth,
        })
    }
}

#[cfg(test)]
#[path = "tests/shared.rs"]
mod tests;

/// Only gateway JSON hooks use ownership transfer. Generic protocol/context
/// serializers keep their existing path. Small JSON stays allocation-free here.
pub(super) enum Input {
    Eager(Json),
    Shared(Owned),
}
impl Input {
    pub(super) fn new(value: Json) -> Self {
        if super::lazy_probe::worthwhile(&value) {
            Self::Shared(Owned {
                original: Mutex::new(Some(value)),
                value: OnceLock::new(),
            })
        } else {
            Self::Eager(value)
        }
    }
    pub(super) fn into_value(self) -> Json {
        match self {
            Self::Eager(value) => value,
            Self::Shared(value) => match value.value.into_inner() {
                Some(value) => Arc::try_unwrap(value).unwrap_or_else(|v| (*v).clone()),
                None => value
                    .original
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                    .expect("unprepared input"),
            },
        }
    }
}
impl serde::Serialize for Input {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Eager(value) => value.serialize(s),
            Self::Shared(value) => value.get().serialize(s),
        }
    }
}

// Private filter result, never a JS-visible sentinel. Deserialize's ordinary
// path is exactly the previous Option<Json> behavior; only the call decoder
// can create Original after a full native/host proof and byte-budget check.
#[derive(Debug)]
pub(super) enum Output {
    Original,
    Decoded(Option<Json>),
}
impl<'de> serde::Deserialize<'de> for Output {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        <Option<Json> as serde::Deserialize>::deserialize(d).map(Self::Decoded)
    }
}
impl Output {
    // Isolated calls resolve on their JS worker, after all call-scoped JS
    // roots/provenance have dropped. Arc::try_unwrap in into_value moves the
    // DOM only when no native JS loader still owns it; otherwise it clones.
    pub(super) fn resolve(self, original: Input) -> Json {
        match self {
            Self::Original => {
                let mut value = original.into_value();
                canonicalize_output(&mut value);
                value
            }
            Self::Decoded(Some(value)) => value,
            Self::Decoded(None) => original.into_value(),
        }
    }
}
// Match the existing JS/Host visitor, not a raw Value clone: round arbitrary
// precision numbers through f64, turn integral floats and -0 into JSON ints,
// and preserve JS's integer-index-first key order in preserve_order mode.
// This walks validated data, but does not copy strings or rebuild the tree.
fn canonicalize_output(value: &mut Json) {
    match value {
        Json::Number(number) => {
            let n = number.as_f64().expect("validated host JSON number");
            *number = if n.fract() == 0.0 {
                serde_json::Number::from(n as i64)
            } else {
                serde_json::Number::from_f64(n).expect("validated finite number")
            };
        }
        Json::Array(items) => {
            for value in items {
                canonicalize_output(value);
            }
        }
        Json::Object(fields) => {
            for value in fields.values_mut() {
                canonicalize_output(value);
            }
            if fields.keys().any(|key| index_key(key).is_some()) {
                let old = std::mem::take(fields);
                let mut entries = old.into_iter().collect::<Vec<_>>();
                entries.sort_by_key(|(key, _)| index_key(key).map_or((1, 0), |n| (0, n)));
                fields.extend(entries);
            }
        }
        _ => {}
    }
}

// Preparation happens inside EngineSession::call on the JS worker, not on
// the caller's network executor. OnceLock also preserves immutable ownership
// when a hook retains an old JS input past this call's identity registry.
pub(super) struct Owned {
    original: Mutex<Option<Json>>,
    value: OnceLock<Arc<Json>>,
}
impl Owned {
    pub(super) fn get(&self) -> &Arc<Json> {
        self.value.get_or_init(|| {
            let mut value = self
                .original
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("single input preparation");
            compact_maps(&mut value, 0);
            Arc::new(value)
        })
    }
}

// serde_json::Map does not expose retained capacity in preserve_order mode.
// Repack maps by MOVING keys/values (never copying strings) before sharing, so
// a tiny map with huge reserved capacity cannot evade the host lifetime bound.
fn compact_maps(value: &mut Json, depth: usize) {
    if depth > 64 {
        return;
    } // scan rejects invalid depth before the hook
    match value {
        Json::Array(items) => {
            for value in items {
                compact_maps(value, depth + 1);
            }
        }
        Json::Object(fields) => {
            let old = std::mem::take(fields);
            let mut compact = serde_json::Map::with_capacity(old.len());
            for (key, mut value) in old {
                compact_maps(&mut value, depth + 1);
                compact.insert(key, value);
            }
            *fields = compact;
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "tests/native.rs"]
mod native_tests;
