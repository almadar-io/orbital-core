//! A program part read as the JSON it would write, without writing it (G-ORBITAL-CORE-376): the steps
//! `serde_json::to_value` would build, in order, handed to a visitor one at a time, so a scan of a shared program
//! allocates nothing per node.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::ser::{self, Serialize};

/// One step of the JSON a value writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step<'a> {
    /// A list or a record starts.
    Open,
    /// The list or record last opened ends.
    Close,
    /// A record's key; its value's steps follow.
    Key(&'a str),
    /// A string value: `at` is its position in the list that holds it, `None` when a record or nothing holds it.
    Str { at: Option<usize>, text: &'a str },
}

/// Hand `value`'s steps to `visit` in the order its JSON writes them.
pub fn walk<T: Serialize + ?Sized>(value: &T, visit: &mut dyn FnMut(Step<'_>)) -> Result<(), WalkError> {
    value.serialize(Walker { visit, at: None })
}

/// `f` with a once-pass installed (`def_refs::once`): a shared expression or value is read the first time any walk
/// inside meets it and never again, for a scan whose answer is a set of what it finds, so a repeat adds nothing.
pub fn once<R>(f: impl FnOnce() -> R) -> R {
    crate::def_refs::once(f)
}

/// [`strings`] reading each shared allocation once.
pub fn once_strings<T: Serialize + ?Sized>(value: &T, visit: &mut dyn FnMut(&str)) -> Result<(), WalkError> {
    once(|| strings(value, visit))
}

/// [`calls`] reading each shared allocation once.
pub fn once_calls<T: Serialize + ?Sized>(value: &T, head: &str, width: usize, found: &mut dyn FnMut(&[Option<&str>])) -> Result<(), WalkError> {
    once(|| calls(value, head, width, found))
}

/// Every string value `value` writes, in order (record keys excluded).
pub fn strings<T: Serialize + ?Sized>(value: &T, visit: &mut dyn FnMut(&str)) -> Result<(), WalkError> {
    walk(value, &mut |step| {
        if let Step::Str { text, .. } = step {
            visit(text);
        }
    })
}

/// Every list `value` writes whose first item is the string `head`, as the strings at its first `width` positions
/// (`None` where the item is not a string), in the order the lists close.
pub fn calls<T: Serialize + ?Sized>(value: &T, head: &str, width: usize, found: &mut dyn FnMut(&[Option<&str>])) -> Result<(), WalkError> {
    strings_and_calls(value, &mut |_| {}, head, width, found)
}

/// [`strings`] and [`calls`] in one pass over `value`.
pub fn strings_and_calls<T: Serialize + ?Sized>(
    value: &T,
    visit: &mut dyn FnMut(&str),
    head: &str,
    width: usize,
    found: &mut dyn FnMut(&[Option<&str>]),
) -> Result<(), WalkError> {
    struct Open {
        hit: bool,
        items: Vec<Option<String>>,
    }
    let mut stack: Vec<Open> = Vec::new();
    walk(value, &mut |step| match step {
        Step::Open => stack.push(Open { hit: false, items: Vec::new() }),
        Step::Close => {
            if let Some(open) = stack.pop().filter(|open| open.hit) {
                let items: Vec<Option<&str>> = (0..width).map(|i| open.items.get(i).and_then(|item| item.as_deref())).collect();
                found(&items);
            }
        }
        Step::Str { at, text } => {
            visit(text);
            if let (Some(at), Some(open)) = (at, stack.last_mut()) {
                if at == 0 {
                    open.hit = text == head;
                }
                if open.hit && at < width {
                    open.items.resize(at, None);
                    open.items.push(Some(text.to_string()));
                }
            }
        }
        Step::Key(_) => {}
    })
}

/// Why a value could not be walked: its own `Serialize` refused, or a record key is not text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkError(String);

impl WalkError {
    fn key() -> Self {
        Self("a record key is not text".to_string())
    }
}

impl core::fmt::Display for WalkError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "walk failed: {}", self.0)
    }
}

impl std::error::Error for WalkError {}

impl ser::Error for WalkError {
    fn custom<T: core::fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

struct Walker<'a> {
    visit: &'a mut dyn FnMut(Step<'_>),
    at: Option<usize>,
}

/// A list or record being written: `next` counts a list's items.
struct Nested<'a> {
    visit: &'a mut dyn FnMut(Step<'_>),
    next: usize,
}

impl Nested<'_> {
    fn item<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WalkError> {
        let at = self.next;
        self.next += 1;
        value.serialize(Walker { visit: &mut *self.visit, at: Some(at) })
    }
    fn field<T: Serialize + ?Sized>(&mut self, key: &str, value: &T) -> Result<(), WalkError> {
        (self.visit)(Step::Key(key));
        value.serialize(Walker { visit: &mut *self.visit, at: None })
    }
    fn close(self) -> Result<(), WalkError> {
        (self.visit)(Step::Close);
        Ok(())
    }
}

impl<'a> Walker<'a> {
    fn open(self) -> Nested<'a> {
        (self.visit)(Step::Open);
        Nested { visit: self.visit, next: 0 }
    }
    /// `{ variant: … }`, as serde_json writes an enum variant that holds data.
    fn variant(self, variant: &str) -> Nested<'a> {
        (self.visit)(Step::Open);
        (self.visit)(Step::Key(variant));
        Nested { visit: self.visit, next: 0 }
    }
    fn text(self, text: &str) -> Result<(), WalkError> {
        (self.visit)(Step::Str { at: self.at, text });
        Ok(())
    }
}

/// A tuple or struct variant: the variant's own record closes after the inner list or record.
struct InVariant<'a>(Nested<'a>);

impl<'a> ser::Serializer for Walker<'a> {
    type Ok = ();
    type Error = WalkError;
    type SerializeSeq = Nested<'a>;
    type SerializeTuple = Nested<'a>;
    type SerializeTupleStruct = Nested<'a>;
    type SerializeTupleVariant = InVariant<'a>;
    type SerializeMap = Nested<'a>;
    type SerializeStruct = Nested<'a>;
    type SerializeStructVariant = InVariant<'a>;

    fn serialize_bool(self, _: bool) -> Result<(), WalkError> { Ok(()) }
    fn serialize_i8(self, _: i8) -> Result<(), WalkError> { Ok(()) }
    fn serialize_i16(self, _: i16) -> Result<(), WalkError> { Ok(()) }
    fn serialize_i32(self, _: i32) -> Result<(), WalkError> { Ok(()) }
    fn serialize_i64(self, _: i64) -> Result<(), WalkError> { Ok(()) }
    fn serialize_u8(self, _: u8) -> Result<(), WalkError> { Ok(()) }
    fn serialize_u16(self, _: u16) -> Result<(), WalkError> { Ok(()) }
    fn serialize_u32(self, _: u32) -> Result<(), WalkError> { Ok(()) }
    fn serialize_u64(self, _: u64) -> Result<(), WalkError> { Ok(()) }
    fn serialize_f32(self, _: f32) -> Result<(), WalkError> { Ok(()) }
    fn serialize_f64(self, _: f64) -> Result<(), WalkError> { Ok(()) }
    fn serialize_char(self, v: char) -> Result<(), WalkError> {
        let mut buf = [0u8; 4];
        self.text(v.encode_utf8(&mut buf))
    }
    fn serialize_str(self, v: &str) -> Result<(), WalkError> {
        self.text(v)
    }
    fn serialize_bytes(self, bytes: &[u8]) -> Result<(), WalkError> {
        let mut list = self.open();
        bytes.iter().try_for_each(|byte| list.item(byte))?;
        list.close()
    }
    fn serialize_none(self) -> Result<(), WalkError> { Ok(()) }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), WalkError> { value.serialize(self) }
    fn serialize_unit(self) -> Result<(), WalkError> { Ok(()) }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), WalkError> { Ok(()) }
    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Result<(), WalkError> {
        self.text(variant)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Result<(), WalkError> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(self, _: &'static str, _: u32, variant: &'static str, value: &T) -> Result<(), WalkError> {
        let record = self.variant(variant);
        value.serialize(Walker { visit: &mut *record.visit, at: None })?;
        record.close()
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Nested<'a>, WalkError> { Ok(self.open()) }
    fn serialize_tuple(self, _: usize) -> Result<Nested<'a>, WalkError> { Ok(self.open()) }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Nested<'a>, WalkError> { Ok(self.open()) }
    fn serialize_tuple_variant(self, _: &'static str, _: u32, variant: &'static str, _: usize) -> Result<InVariant<'a>, WalkError> {
        let record = self.variant(variant);
        (record.visit)(Step::Open);
        Ok(InVariant(record))
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Nested<'a>, WalkError> { Ok(self.open()) }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Nested<'a>, WalkError> { Ok(self.open()) }
    fn serialize_struct_variant(self, _: &'static str, _: u32, variant: &'static str, _: usize) -> Result<InVariant<'a>, WalkError> {
        let record = self.variant(variant);
        (record.visit)(Step::Open);
        Ok(InVariant(record))
    }
}

impl ser::SerializeSeq for Nested<'_> {
    type Ok = ();
    type Error = WalkError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WalkError> { self.item(value) }
    fn end(self) -> Result<(), WalkError> { self.close() }
}

impl ser::SerializeTuple for Nested<'_> {
    type Ok = ();
    type Error = WalkError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WalkError> { self.item(value) }
    fn end(self) -> Result<(), WalkError> { self.close() }
}

impl ser::SerializeTupleStruct for Nested<'_> {
    type Ok = ();
    type Error = WalkError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WalkError> { self.item(value) }
    fn end(self) -> Result<(), WalkError> { self.close() }
}

impl ser::SerializeTupleVariant for InVariant<'_> {
    type Ok = ();
    type Error = WalkError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WalkError> { self.0.item(value) }
    fn end(self) -> Result<(), WalkError> {
        (self.0.visit)(Step::Close);
        self.0.close()
    }
}

impl ser::SerializeMap for Nested<'_> {
    type Ok = ();
    type Error = WalkError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), WalkError> {
        let visit = &mut *self.visit;
        key.serialize(KeyWalker { visit })
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), WalkError> {
        value.serialize(Walker { visit: &mut *self.visit, at: None })
    }
    fn end(self) -> Result<(), WalkError> { self.close() }
}

impl ser::SerializeStruct for Nested<'_> {
    type Ok = ();
    type Error = WalkError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), WalkError> { self.field(key, value) }
    fn end(self) -> Result<(), WalkError> { self.close() }
}

impl ser::SerializeStructVariant for InVariant<'_> {
    type Ok = ();
    type Error = WalkError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), WalkError> { self.0.field(key, value) }
    fn end(self) -> Result<(), WalkError> {
        (self.0.visit)(Step::Close);
        self.0.close()
    }
}

/// A record key: serde_json writes string, char, integer and unit-variant keys as text.
struct KeyWalker<'a> {
    visit: &'a mut dyn FnMut(Step<'_>),
}

impl KeyWalker<'_> {
    fn key(self, text: &str) -> Result<(), WalkError> {
        (self.visit)(Step::Key(text));
        Ok(())
    }
    fn number(self, n: impl core::fmt::Display) -> Result<(), WalkError> {
        self.key(&n.to_string())
    }
}

impl ser::Serializer for KeyWalker<'_> {
    type Ok = ();
    type Error = WalkError;
    type SerializeSeq = ser::Impossible<(), WalkError>;
    type SerializeTuple = ser::Impossible<(), WalkError>;
    type SerializeTupleStruct = ser::Impossible<(), WalkError>;
    type SerializeTupleVariant = ser::Impossible<(), WalkError>;
    type SerializeMap = ser::Impossible<(), WalkError>;
    type SerializeStruct = ser::Impossible<(), WalkError>;
    type SerializeStructVariant = ser::Impossible<(), WalkError>;

    fn serialize_bool(self, v: bool) -> Result<(), WalkError> { self.key(if v { "true" } else { "false" }) }
    fn serialize_i8(self, v: i8) -> Result<(), WalkError> { self.number(v) }
    fn serialize_i16(self, v: i16) -> Result<(), WalkError> { self.number(v) }
    fn serialize_i32(self, v: i32) -> Result<(), WalkError> { self.number(v) }
    fn serialize_i64(self, v: i64) -> Result<(), WalkError> { self.number(v) }
    fn serialize_u8(self, v: u8) -> Result<(), WalkError> { self.number(v) }
    fn serialize_u16(self, v: u16) -> Result<(), WalkError> { self.number(v) }
    fn serialize_u32(self, v: u32) -> Result<(), WalkError> { self.number(v) }
    fn serialize_u64(self, v: u64) -> Result<(), WalkError> { self.number(v) }
    fn serialize_f32(self, _: f32) -> Result<(), WalkError> { Err(WalkError::key()) }
    fn serialize_f64(self, _: f64) -> Result<(), WalkError> { Err(WalkError::key()) }
    fn serialize_char(self, v: char) -> Result<(), WalkError> {
        let mut buf = [0u8; 4];
        self.key(v.encode_utf8(&mut buf))
    }
    fn serialize_str(self, v: &str) -> Result<(), WalkError> { self.key(v) }
    fn serialize_bytes(self, _: &[u8]) -> Result<(), WalkError> { Err(WalkError::key()) }
    fn serialize_none(self) -> Result<(), WalkError> { Err(WalkError::key()) }
    fn serialize_some<T: Serialize + ?Sized>(self, _: &T) -> Result<(), WalkError> { Err(WalkError::key()) }
    fn serialize_unit(self) -> Result<(), WalkError> { Err(WalkError::key()) }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), WalkError> { Err(WalkError::key()) }
    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Result<(), WalkError> { self.key(variant) }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Result<(), WalkError> { value.serialize(self) }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(self, _: &'static str, _: u32, _: &'static str, _: &T) -> Result<(), WalkError> { Err(WalkError::key()) }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, WalkError> { Err(WalkError::key()) }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, WalkError> { Err(WalkError::key()) }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeTupleStruct, WalkError> { Err(WalkError::key()) }
    fn serialize_tuple_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Self::SerializeTupleVariant, WalkError> { Err(WalkError::key()) }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, WalkError> { Err(WalkError::key()) }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct, WalkError> { Err(WalkError::key()) }
    fn serialize_struct_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Self::SerializeStructVariant, WalkError> { Err(WalkError::key()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// P-086 B6 (G-ORBITAL-CORE-376): a once-walk reads a shared allocation the first time it meets it, so a scan of
    /// a program costs its shared form, not every holder of it.
    #[test]
    fn a_once_walk_reads_a_shared_subtree_once() {
        use crate::schema::sexpr::SExpression;
        use crate::value::Shared;
        let inner = SExpression::Array(Shared::new(vec![SExpression::String(Shared::new("tree/fold".to_string())), SExpression::String(Shared::new("x".to_string()))]));
        let outer = SExpression::Array(Shared::new(vec![inner.clone(), inner.clone(), inner]));
        let mut once = Vec::new();
        once_strings(&outer, &mut |text| once.push(text.to_string())).unwrap();
        assert_eq!(once, ["tree/fold", "x"]);
        let mut every = Vec::new();
        strings(&outer, &mut |text| every.push(text.to_string())).unwrap();
        assert_eq!(every.len(), 6, "control: a plain walk reads every holder");
        let mut found = 0;
        once_calls(&outer, "tree/fold", 2, &mut |_| found += 1).unwrap();
        assert_eq!(found, 1);
    }

    /// The steps a JSON value writes, as `serde_json` itself holds them: the walk of a typed value must equal this.
    fn json_steps(value: &serde_json::Value, at: Option<usize>, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.push(format!("s{at:?}:{s}")),
            serde_json::Value::Array(items) => {
                out.push("[".into());
                items.iter().enumerate().for_each(|(i, item)| json_steps(item, Some(i), out));
                out.push("]".into());
            }
            serde_json::Value::Object(map) => {
                out.push("[".into());
                for (key, item) in map {
                    out.push(format!("k:{key}"));
                    json_steps(item, None, out);
                }
                out.push("]".into());
            }
            _ => {}
        }
    }

    fn walked<T: Serialize>(value: &T) -> Vec<String> {
        let mut out = Vec::new();
        walk(value, &mut |step| {
            out.push(match step {
                Step::Open => "[".into(),
                Step::Close => "]".into(),
                Step::Key(key) => format!("k:{key}"),
                Step::Str { at, text } => format!("s{at:?}:{text}"),
            })
        })
        .unwrap();
        out
    }

    #[derive(serde::Serialize)]
    enum Shape {
        Unit,
        New(String),
        Pair(String, u8),
        Named { label: String },
    }

    #[derive(serde::Serialize)]
    struct Holder {
        shapes: Vec<Shape>,
        map: std::collections::BTreeMap<u32, String>,
        skipped: Option<String>,
    }

    #[test]
    fn g_orbital_core_376_a_walk_steps_through_what_serde_json_writes_without_writing_it() {
        let holder = Holder {
            shapes: vec![Shape::Unit, Shape::New("n".into()), Shape::Pair("p".into(), 1), Shape::Named { label: "l".into() }],
            map: [(7, "seven".to_string())].into_iter().collect(),
            skipped: None,
        };
        let mut expected = Vec::new();
        json_steps(&serde_json::to_value(&holder).unwrap(), None, &mut expected);
        assert_eq!(walked(&holder), expected);
    }

    #[test]
    fn control_a_walk_of_plain_json_is_that_json() {
        let value = json!(["do", ["i18n/t", "home:title", { "n": 3 }], { "type": "guest-view" }]);
        let mut expected = Vec::new();
        json_steps(&value, None, &mut expected);
        assert_eq!(walked(&value), expected);
    }

    #[test]
    fn calls_finds_each_list_headed_by_its_operator_with_its_leading_strings() {
        let value = json!(["do", ["i18n/t", "home:title", { "n": 3 }], ["i18n/t", ["str/concat", "a"]], ["other", "x"]]);
        let mut found = Vec::new();
        calls(&value, "i18n/t", 2, &mut |items| found.push(items.iter().map(|i| i.map(str::to_string)).collect::<Vec<_>>())).unwrap();
        assert_eq!(found, vec![vec![Some("i18n/t".to_string()), Some("home:title".to_string())], vec![Some("i18n/t".to_string()), None]]);
    }

    #[test]
    fn strings_and_calls_yields_what_strings_and_calls_yield() {
        let value = json!(["do", ["tree/fold", "a", "b"], { "k": ["tree/fold", "c"] }, ["other", "x"]]);
        let (mut both_strings, mut both_calls) = (Vec::new(), Vec::new());
        strings_and_calls(&value, &mut |s| both_strings.push(s.to_string()), "tree/fold", 3, &mut |items| {
            both_calls.push(items.iter().map(|i| i.map(str::to_string)).collect::<Vec<_>>())
        })
        .unwrap();
        let (mut only_strings, mut only_calls) = (Vec::new(), Vec::new());
        strings(&value, &mut |s| only_strings.push(s.to_string())).unwrap();
        calls(&value, "tree/fold", 3, &mut |items| only_calls.push(items.iter().map(|i| i.map(str::to_string)).collect::<Vec<_>>())).unwrap();
        assert_eq!(both_strings, only_strings);
        assert_eq!(both_calls, only_calls);
        assert_eq!(both_calls.len(), 2);
    }

    struct Refuses;

    impl Serialize for Refuses {
        fn serialize<S: ser::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(ser::Error::custom("held value refused"))
        }
    }

    #[test]
    fn a_walk_returns_the_error_of_a_value_that_cannot_be_written() {
        let error = strings(&("before", Refuses), &mut |_| {}).unwrap_err();
        assert!(error.to_string().contains("held value refused"), "{error}");
        let keyed: std::collections::BTreeMap<Option<u8>, u8> = [(None, 1)].into_iter().collect();
        assert!(calls(&keyed, "i18n/t", 1, &mut |_| {}).is_err());
    }

    #[test]
    fn control_a_walk_of_a_writable_value_answers_ok() {
        let mut seen = Vec::new();
        assert_eq!(strings(&("before", "after"), &mut |s| seen.push(s.to_string())), Ok(()));
        assert_eq!(seen, ["before", "after"]);
    }
}
