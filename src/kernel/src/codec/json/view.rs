//! Allocation-free common read view: borrowed SIMD tape or public plugin DOM.
use serde::{Serialize, Serializer};
use serde_json::Value;
use simd_json::{Node, StaticNode, prelude::*};
const NULL: [Node<'static>; 1] = [Node::Static(StaticNode::Null)];
fn count(node: &Node<'_>) -> usize {
    match node {
        Node::Object { count, .. } | Node::Array { count, .. } => count + 1,
        _ => 1,
    }
}
#[derive(Clone, Copy)]
pub enum Ref<'a> {
    Compat(&'a Value),
    Tape(&'a [Node<'a>]),
}
impl<'a> Ref<'a> {
    pub fn get(self, key: &str) -> Option<Self> {
        match self {
            Self::Compat(v) => v.get(key).map(Self::Compat),
            Self::Tape(nodes) => {
                if !matches!(nodes.first(), Some(Node::Object { .. })) {
                    return None;
                }
                let mut rest = &nodes[1..];
                let mut result = None;
                while let Some(Node::String(k)) = rest.first() {
                    let n = count(rest.get(1)?);
                    let (value, tail) = rest.get(1..)?.split_at(n);
                    if *k == key {
                        result = Some(Self::Tape(value));
                    }
                    rest = tail;
                }
                result
            }
        }
    }
    pub fn at(self, key: &str) -> Self {
        self.get(key).unwrap_or(Self::Tape(&NULL))
    }
    pub fn as_str(self) -> Option<&'a str> {
        match self {
            Self::Compat(v) => v.as_str(),
            Self::Tape(v) => {
                if let Some(Node::String(s)) = v.first() {
                    Some(s)
                } else {
                    None
                }
            }
        }
    }
    pub fn as_bool(self) -> Option<bool> {
        match self {
            Self::Compat(v) => v.as_bool(),
            Self::Tape(v) => {
                if let Some(Node::Static(s)) = v.first() {
                    s.as_bool()
                } else {
                    None
                }
            }
        }
    }
    pub fn as_u64(self) -> Option<u64> {
        match self {
            Self::Compat(v) => v.as_u64(),
            Self::Tape(v) => {
                if let Some(Node::Static(s)) = v.first() {
                    s.as_u64()
                } else {
                    None
                }
            }
        }
    }
    pub fn as_f64(self) -> Option<f64> {
        match self {
            Self::Compat(v) => v.as_f64(),
            Self::Tape(v) => {
                if let Some(Node::Static(s)) = v.first() {
                    s.as_f64()
                        .or_else(|| s.as_i64().map(|v| v as f64))
                        .or_else(|| s.as_u64().map(|v| v as f64))
                } else {
                    None
                }
            }
        }
    }
    pub fn is_null(self) -> bool {
        match self {
            Self::Compat(v) => v.is_null(),
            Self::Tape(v) => matches!(v.first(), Some(Node::Static(StaticNode::Null))),
        }
    }
    pub fn is_string(self) -> bool {
        self.as_str().is_some()
    }
    pub fn is_boolean(self) -> bool {
        self.as_bool().is_some()
    }
    pub fn is_array(self) -> bool {
        self.as_array().is_some()
    }
    pub fn is_object(self) -> bool {
        self.as_object().is_some()
    }
    pub fn as_array(self) -> Option<Array<'a>> {
        match self {
            Self::Compat(v) => v.as_array().map(|v| Array::Compat(v)),
            Self::Tape(v) => {
                if let Some(Node::Array { len, .. }) = v.first() {
                    Some(Array::Tape {
                        nodes: &v[1..],
                        len: *len,
                    })
                } else {
                    None
                }
            }
        }
    }
    pub fn as_object(self) -> Option<Object<'a>> {
        match self {
            Self::Compat(v) => v.as_object().map(Object::Compat),
            Self::Tape(v) => {
                if let Some(Node::Object { len, .. }) = v.first() {
                    Some(Object::Tape {
                        nodes: &v[1..],
                        len: *len,
                    })
                } else {
                    None
                }
            }
        }
    }
    /// Copies only subtrees retained beyond the input slab (tool schemas/args).
    pub fn to_owned(self) -> Value {
        match self {
            Self::Compat(v) => v.clone(),
            Self::Tape(v) => match v.first() {
                Some(Node::String(s)) => Value::String((*s).to_owned()),
                Some(Node::Object { .. }) => Value::Object(
                    self.as_object()
                        .expect("object")
                        .iter()
                        .map(|(k, v)| (k.to_owned(), v.to_owned()))
                        .collect(),
                ),
                Some(Node::Array { .. }) => Value::Array(
                    self.as_array()
                        .expect("array")
                        .iter()
                        .map(Ref::to_owned)
                        .collect(),
                ),
                Some(Node::Static(StaticNode::Null)) | None => Value::Null,
                Some(Node::Static(s)) => {
                    if let Some(v) = s.as_bool() {
                        Value::Bool(v)
                    } else if let Some(v) = s.as_i64() {
                        Value::from(v)
                    } else if let Some(v) = s.as_u64() {
                        Value::from(v)
                    } else {
                        Value::from(s.as_f64().expect("JSON number"))
                    }
                }
            },
        }
    }
}
impl PartialEq<&str> for Ref<'_> {
    fn eq(&self, s: &&str) -> bool {
        self.as_str() == Some(*s)
    }
}
impl PartialEq<i32> for Ref<'_> {
    fn eq(&self, n: &i32) -> bool {
        self.as_f64() == Some(f64::from(*n))
    }
}
#[derive(Clone, Copy)]
pub enum Array<'a> {
    Compat(&'a [Value]),
    Tape { nodes: &'a [Node<'a>], len: usize },
}
pub struct ArrayIter<'a> {
    owned: Option<std::slice::Iter<'a, Value>>,
    nodes: &'a [Node<'a>],
}
impl<'a> Iterator for ArrayIter<'a> {
    type Item = Ref<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(v) = &mut self.owned {
            return v.next().map(Ref::Compat);
        }
        let n = count(self.nodes.first()?);
        let (head, tail) = self.nodes.split_at(n);
        self.nodes = tail;
        Some(Ref::Tape(head))
    }
}
impl<'a> Array<'a> {
    pub fn len(self) -> usize {
        match self {
            Self::Compat(v) => v.len(),
            Self::Tape { len, .. } => len,
        }
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn get(self, index: usize) -> Option<Ref<'a>> {
        self.iter().nth(index)
    }
    pub fn iter(self) -> ArrayIter<'a> {
        match self {
            Self::Compat(v) => ArrayIter {
                owned: Some(v.iter()),
                nodes: &[],
            },
            Self::Tape { nodes, .. } => ArrayIter { owned: None, nodes },
        }
    }
}
impl<'a> IntoIterator for Array<'a> {
    type Item = Ref<'a>;
    type IntoIter = ArrayIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
pub enum Object<'a> {
    Compat(&'a serde_json::Map<String, Value>),
    Tape { nodes: &'a [Node<'a>], len: usize },
}
pub struct ObjectIter<'a> {
    owned: Option<serde_json::map::Iter<'a>>,
    nodes: &'a [Node<'a>],
}
impl<'a> Iterator for ObjectIter<'a> {
    type Item = (&'a str, Ref<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(v) = &mut self.owned {
            return v.next().map(|(k, v)| (k.as_str(), Ref::Compat(v)));
        }
        let Some(Node::String(key)) = self.nodes.first() else {
            return None;
        };
        let n = count(self.nodes.get(1)?);
        let (head, tail) = self.nodes.get(1..)?.split_at(n);
        self.nodes = tail;
        Some((key, Ref::Tape(head)))
    }
}
impl<'a> Object<'a> {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Compat(v) => v.is_empty(),
            Self::Tape { len, .. } => *len == 0,
        }
    }
    pub fn iter(&self) -> ObjectIter<'a> {
        match self {
            Self::Compat(v) => ObjectIter {
                owned: Some(v.iter()),
                nodes: &[],
            },
            Self::Tape { nodes, .. } => ObjectIter { owned: None, nodes },
        }
    }
    pub fn keys(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        self.iter().map(|(k, _)| k)
    }
}
impl Serialize for Ref<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Compat(v) => v.serialize(s),
            Self::Tape(nodes) => {
                if let Some(a) = self.as_array() {
                    s.collect_seq(a.iter())
                } else if let Some(o) = self.as_object() {
                    s.collect_map(o.iter())
                } else {
                    match nodes.first() {
                        Some(Node::String(v)) => s.serialize_str(v),
                        Some(Node::Static(StaticNode::Null)) | None => s.serialize_unit(),
                        Some(Node::Static(v)) => {
                            if let Some(v) = v.as_bool() {
                                s.serialize_bool(v)
                            } else if let Some(v) = v.as_i64() {
                                s.serialize_i64(v)
                            } else if let Some(v) = v.as_u64() {
                                s.serialize_u64(v)
                            } else {
                                s.serialize_f64(v.as_f64().expect("JSON number"))
                            }
                        }
                        _ => unreachable!("containers handled"),
                    }
                }
            }
        }
    }
}
