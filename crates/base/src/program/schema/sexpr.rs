//! S-Expression type for guards and effects
//!
//! S-expressions are the core data structure for expressing:
//! - Guards (conditional expressions)
//! - Effects (side effects to execute)
//! - Computed values
//!
//! Examples:
//! - `["and", ["!=", "@payload.email", ""], [">=", "@payload.age", 18]]`
//! - `["persist", "create", "User", "@payload.data"]`
//! - `["render-ui", "main", { "type": "page-header", "title": "Hello" }]`
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};
use std::fmt;

/// An S-expression object: keys in authored order, so lowering and codegen are deterministic.
pub type SObject = crate::value_map::RecordMap<SExpression>;

/// S-Expression - the fundamental unit of Orbital logic
///
/// An S-expression can be:
/// - A primitive value (null, bool, number, string)
/// - An array (function call or list)
/// - An object (key-value map)
#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub enum SExpression {
    /// Null value
    #[default]
    Null,
    /// Boolean value
    Bool(bool),
    /// Numeric value (integers and floats)
    Number(f64),
    /// String value (may contain @bindings)
    String(crate::value::Shared<String>),
    /// Array - either a function call `[op, ...args]` or a list; equal lists read in one program are one allocation
    Array(crate::value::Shared<Vec<SExpression>>),
    /// Object - key-value map, a shared handle so a node stays 16 bytes (the map is 72)
    Object(crate::value::Shared<SObject>),
}

impl SExpression {
    /// Releases the tree on a heap work list instead of the stack, so a tree nested to the parse bound drops on any
    /// thread. A list or record another handle still holds is only released here, its holder frees it.
    pub fn drop_deep(self) {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            match node {
                SExpression::Array(items) if !crate::value::Shared::is_shared(&items) => pending.extend(items.into_inner()),
                SExpression::Object(fields) if !crate::value::Shared::is_shared(&fields) => {
                    pending.extend(fields.into_inner().into_values());
                }
                _ => {}
            }
        }
    }
}

/// Written as the JSON it reads from; inside `def_refs::to_vec_with_defs` a shared list or record after its first
/// occurrence is written as a `$def` reference.
impl Serialize for SExpression {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use crate::def_refs::{decide, DefWrite, DEF_MARKER};
        use serde::ser::SerializeMap;
        let (at, shared) = match self {
            SExpression::Null => return serializer.serialize_unit(),
            SExpression::Bool(b) => return serializer.serialize_bool(*b),
            SExpression::Number(n) => {
                return match crate::value::literal_number(*n) {
                    crate::value::Value::Int(i) => serializer.serialize_i64(i),
                    _ => serializer.serialize_f64(*n),
                }
            }
            SExpression::String(s) => return serializer.serialize_str(s),
            SExpression::Array(items) => (crate::value::Shared::as_ptr(items) as usize, crate::value::Shared::is_shared(items)),
            SExpression::Object(fields) => (crate::value::Shared::as_ptr(fields) as usize, crate::value::Shared::is_shared(fields)),
        };
        struct Body<'a>(&'a SExpression);
        impl Serialize for Body<'_> {
            fn serialize<S2: serde::Serializer>(&self, serializer: S2) -> Result<S2::Ok, S2::Error> {
                match self.0 {
                    SExpression::Array(items) => serializer.collect_seq(items.iter()),
                    SExpression::Object(fields) => serializer.collect_map(fields.iter().map(|(k, v)| (crate::def_refs::escape_key(k.as_str()), v))),
                    other => other.serialize(serializer),
                }
            }
        }
        if crate::def_refs::seen_before(at, shared) {
            return serializer.serialize_unit();
        }
        if crate::def_refs::digesting() {
            let digest = crate::def_refs::node_digest(at, shared, || crate::def_refs::sha256_of(&Body(self))).map_err(serde::ser::Error::custom)?;
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry("$sha256", &digest.iter().map(|b| format!("{b:02x}")).collect::<String>())?;
            return map.end();
        }
        match decide(at, shared) {
            DefWrite::Plain => Body(self).serialize(serializer),
            DefWrite::Reference(id) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(DEF_MARKER, &id)?;
                map.end()
            }
            DefWrite::First(id) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry(DEF_MARKER, &id)?;
                map.serialize_entry("value", &Body(self))?;
                map.end()
            }
        }
    }
}

/// Read by one visit per node: the derived `untagged` form buffers every node and retries each variant, which
/// makes parsing a guard cost more than evaluating it.
impl<'de> Deserialize<'de> for SExpression {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::intern::scope(|| deserializer.deserialize_newtype_struct(crate::value_deserialize::SHARED_NEWTYPE, HeldNode))
    }
}

/// An expression read from a held program node is read once per node: every other holder of the node (a `$def` repeat)
/// takes the first read (G-ORBITAL-CORE-376). Any other source reads as [`SExpressionVisitor`] reads.
struct HeldNode;

impl<'de> serde::de::Visitor<'de> for HeldNode {
    type Value = SExpression;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        SExpressionVisitor.expecting(f)
    }

    fn visit_newtype_struct<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<SExpression, D::Error> {
        let node = crate::value_deserialize::take_shared_node();
        if let Some(read) = crate::value_deserialize::shared_read::<SExpression>(node) {
            return Ok(read);
        }
        let read = deserializer.deserialize_any(SExpressionVisitor)?;
        crate::value_deserialize::shared_keep(node, &read);
        Ok(read)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<SExpression, E> {
        SExpressionVisitor.visit_unit()
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<SExpression, E> {
        SExpressionVisitor.visit_none()
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<SExpression, D::Error> {
        SExpressionVisitor.visit_some(deserializer)
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<SExpression, E> {
        SExpressionVisitor.visit_bool(value)
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<SExpression, E> {
        SExpressionVisitor.visit_i64(value)
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<SExpression, E> {
        SExpressionVisitor.visit_u64(value)
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<SExpression, E> {
        SExpressionVisitor.visit_f64(value)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<SExpression, E> {
        SExpressionVisitor.visit_str(value)
    }

    fn visit_string<E: serde::de::Error>(self, value: String) -> Result<SExpression, E> {
        SExpressionVisitor.visit_string(value)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<SExpression, A::Error> {
        SExpressionVisitor.visit_seq(seq)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<SExpression, A::Error> {
        SExpressionVisitor.visit_map(map)
    }
}

/// A key as the program reader gives it back: an escaped marker key loses one `$` (G-ORBITAL-CORE-378).
fn unescaped(key: crate::value::Shared<String>) -> crate::value::Shared<String> {
    match crate::def_refs::unescape_key(&key).len() < key.len() {
        true => crate::intern::shared(&key[1..]),
        false => key,
    }
}

/// An object key read through the interner.
struct InternedKey(crate::value::Shared<String>);

impl<'de> Deserialize<'de> for InternedKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl serde::de::Visitor<'_> for KeyVisitor {
            type Value = InternedKey;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object key")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<InternedKey, E> {
                Ok(InternedKey(crate::intern::shared(value)))
            }
            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<InternedKey, E> {
                Ok(InternedKey(crate::intern::shared_owned(value)))
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

struct SExpressionVisitor;

impl<'de> serde::de::Visitor<'de> for SExpressionVisitor {
    type Value = SExpression;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an S-expression: null, a boolean, a number, a string, an array or an object")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<SExpression, E> {
        Ok(SExpression::Null)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<SExpression, E> {
        Ok(SExpression::Null)
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<SExpression, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<SExpression, E> {
        Ok(SExpression::Bool(value))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<SExpression, E> {
        Ok(SExpression::Number(value as f64))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<SExpression, E> {
        Ok(SExpression::Number(value as f64))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<SExpression, E> {
        Ok(SExpression::Number(value))
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<SExpression, E> {
        Ok(SExpression::String(crate::intern::shared(value)))
    }

    fn visit_string<E: serde::de::Error>(self, value: String) -> Result<SExpression, E> {
        Ok(SExpression::String(crate::intern::shared_owned(value)))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<SExpression, A::Error> {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
        while let Some(item) = seq.next_element::<SExpression>()? {
            items.push(item);
        }
        items.shrink_to_fit();
        Ok(crate::intern::list(items))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<SExpression, A::Error> {
        use serde::de::Error;
        let mut object = SObject::with_capacity_and_hasher(map.size_hint().unwrap_or(0).min(4096), Default::default());
        let Some(first) = map.next_key::<InternedKey>()? else {
            return Ok(crate::intern::record(object));
        };
        if first.0.as_str() == crate::def_refs::DEF_MARKER {
            let id: u64 = map.next_value()?;
            return match map.next_key::<InternedKey>()? {
                None => crate::intern::defined(id).map_err(A::Error::custom),
                Some(key) if key.0.as_str() == "value" => {
                    let node: SExpression = map.next_value()?;
                    crate::intern::define(id, node.clone()).map_err(A::Error::custom)?;
                    Ok(node)
                }
                Some(key) => Err(A::Error::custom(format!("`$def` {id} carries `{}`, not `value`", key.0.as_str()))),
            };
        }
        object.insert(unescaped(first.0), map.next_value::<SExpression>()?);
        while let Some((key, value)) = map.next_entry::<InternedKey, SExpression>()? {
            object.insert(unescaped(key.0), value);
        }
        object.shrink_to_fit();
        Ok(crate::intern::record(object))
    }
}

/// What [`SExpression::try_rewrite`] does with a node it enters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewriteVisit {
    /// Rewrite the node's children, then hand the rebuilt node to `exit`.
    Descend,
    /// Keep the node and everything under it as written; `exit` is not called for it.
    Keep,
}

enum RewriteFrame<'a> {
    Enter(&'a SExpression),
    Array(&'a SExpression, usize),
    Object(&'a SExpression, usize),
}

mod methods;
mod walk;
mod convert;
mod json;
use walk::*;
pub(crate) use walk::SlotStep;
/// A `(list …)` literal marker, stripped; any other array unchanged.
pub fn strip_literal_list_marker(arr: &[SExpression]) -> &[SExpression] {
    match arr.first() {
        Some(SExpression::String(s)) if s == "list" => &arr[1..],
        _ => arr,
    }
}

/// A declared literal (a knob default, a seed) as the value it holds: lists lose their marker, nothing is evaluated.
/// Not the IR lowering (`ExprLowerer::sexpr_to_value`), which keeps markers so `From<&OirValue>` inverts it.
pub fn sexpr_to_value(sexpr: &SExpression) -> crate::value::Value {
    use crate::value::{Value, ValueMap};
    match sexpr {
        SExpression::String(s) => Value::string(s.clone()),
        SExpression::Number(n) => crate::value::literal_number(*n),
        SExpression::Bool(b) => Value::Bool(*b),
        SExpression::Null => Value::Null,
        SExpression::Array(items) => Value::Array(strip_literal_list_marker(items).iter().map(sexpr_to_value).collect()),
        SExpression::Object(obj) => {
            let map: ValueMap = obj.iter().map(|(k, v)| (k.clone(), sexpr_to_value(v))).collect();
            Value::object(map)
        }
    }
}

pub use json::{json_value_leaves, json_value_leaves_mut};
pub use walk::{
    ConditionalNode, MappedChildren, OperatorLookup, OperatorReturn, SequentialBindings, ValueSlot,
    ValueSourceSlots, ValueWalk,
};

#[cfg(test)]
mod tests;
