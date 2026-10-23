//! Bounded lookahead with allocation-free bookkeeping (Serialize may allocate).
//! Abort at the first sizeable subtree;
//! small inputs retain the direct eager bridge rather than paying arena costs.
use serde::{Serialize, ser};
use std::fmt;
const NODES: usize = 256;
const BYTES: usize = 8192;
#[derive(Debug)]
struct Large;
impl fmt::Display for Large {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("large input")
    }
}
impl std::error::Error for Large {}
impl ser::Error for Large {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self
    }
}
type Result<T> = std::result::Result<T, Large>;
#[derive(Default)]
struct Probe {
    nodes: usize,
    bytes: usize,
    depth: usize,
}
impl Probe {
    fn item(&mut self, bytes: usize) -> Result<()> {
        self.nodes += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.nodes >= NODES || self.bytes >= BYTES {
            Err(Large)
        } else {
            Ok(())
        }
    }
}
pub(super) fn worthwhile(value: &(impl Serialize + ?Sized)) -> bool {
    value.serialize(&mut Probe::default()).is_err()
}
macro_rules! scalar {($($f:ident:$t:ty),*)=>{$(fn $f(self,_:$t)->Result<()>{self.item(1)})*};}
impl<'a> ser::Serializer for &'a mut Probe {
    type Ok = ();
    type Error = Large;
    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = Compound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = Compound<'a>;
    type SerializeStructVariant = Compound<'a>;
    scalar!(serialize_bool:bool,serialize_i8:i8,serialize_i16:i16,serialize_i32:i32,serialize_i64:i64,serialize_i128:i128,serialize_u8:u8,serialize_u16:u16,serialize_u32:u32,serialize_u64:u64,serialize_u128:u128,serialize_f32:f32,serialize_f64:f64,serialize_char:char);
    fn serialize_str(self, v: &str) -> Result<()> {
        if self.depth == 0 {
            Ok(())
        } else {
            self.item(v.len())
        }
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<()> {
        if v.len() >= NODES {
            Err(Large)
        } else {
            self.item(v.len())
        }
    }
    fn serialize_none(self) -> Result<()> {
        self.item(1)
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<()> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<()> {
        self.item(1)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<()> {
        self.item(1)
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, v: &'static str) -> Result<()> {
        self.serialize_str(v)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, v: &T) -> Result<()> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        k: &'static str,
        v: &T,
    ) -> Result<()> {
        self.item(k.len())?;
        v.serialize(self)
    }
    fn serialize_seq(self, n: Option<usize>) -> Result<Compound<'a>> {
        if n.is_some_and(|n| n >= NODES) {
            return Err(Large);
        }
        self.depth += 1;
        if self.depth > 64 {
            return Err(Large);
        }
        self.item(1)?;
        Ok(Compound(self))
    }
    fn serialize_tuple(self, n: usize) -> Result<Compound<'a>> {
        self.serialize_seq(Some(n))
    }
    fn serialize_tuple_struct(self, _: &'static str, n: usize) -> Result<Compound<'a>> {
        self.serialize_seq(Some(n))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        k: &'static str,
        n: usize,
    ) -> Result<Compound<'a>> {
        self.item(k.len())?;
        self.serialize_seq(Some(n))
    }
    fn serialize_map(self, n: Option<usize>) -> Result<Compound<'a>> {
        self.serialize_seq(n)
    }
    fn serialize_struct(self, _: &'static str, n: usize) -> Result<Compound<'a>> {
        self.serialize_seq(Some(n))
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        k: &'static str,
        n: usize,
    ) -> Result<Compound<'a>> {
        self.item(k.len())?;
        self.serialize_seq(Some(n))
    }
}
struct Compound<'a>(&'a mut Probe);
macro_rules! sequence {($($t:ident),*)=>{$(impl ser::$t for Compound<'_>{type Ok=();type Error=Large;fn serialize_element<T:Serialize+?Sized>(&mut self,v:&T)->Result<()>{v.serialize(&mut *self.0)}fn end(self)->Result<()>{self.0.depth-=1;Ok(())}})*};}
sequence!(SerializeSeq, SerializeTuple);
macro_rules! tuple {($($t:ident),*)=>{$(impl ser::$t for Compound<'_>{type Ok=();type Error=Large;fn serialize_field<T:Serialize+?Sized>(&mut self,v:&T)->Result<()>{v.serialize(&mut *self.0)}fn end(self)->Result<()>{self.0.depth-=1;Ok(())}})*};}
tuple!(SerializeTupleStruct, SerializeTupleVariant);
impl ser::SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = Large;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, k: &T) -> Result<()> {
        k.serialize(&mut *self.0)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<()> {
        v.serialize(&mut *self.0)
    }
    fn end(self) -> Result<()> {
        self.0.depth -= 1;
        Ok(())
    }
}
macro_rules! structure {($($t:ident),*)=>{$(impl ser::$t for Compound<'_>{type Ok=();type Error=Large;fn serialize_field<T:Serialize+?Sized>(&mut self,k:&'static str,v:&T)->Result<()>{self.0.item(k.len())?;v.serialize(&mut *self.0)}fn end(self)->Result<()>{self.0.depth-=1;Ok(())}})*};}
structure!(SerializeStruct, SerializeStructVariant);
