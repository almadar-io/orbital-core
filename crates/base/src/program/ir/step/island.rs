//! Compiled islands (P-039, G-CROSS-1212): the memory contract between a compiled step function and the kernel that
//! calls it. The kernel writes the inputs from [`INPUTS`] on, the island answers the address of its result at
//! [`ANSWER`], and the kernel reads the result back. A value that does not fit its machine shape is refused, and the
//! caller evaluates the expression itself.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};
use std::borrow::Cow;

use crate::language::registry::{get_operator, OperatorTypeRef, OperatorTypeRefKind};
use crate::value::{value_map_with_capacity, Value};

pub const ANSWER: u32 = 8;
pub const INPUTS: u32 = 16;

/// A value an island reads from outside its expression: a binding root along its path, in its slot's shape.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IslandInput {
    pub root: crate::ir::expr::OirBindingRoot,
    pub steps: Vec<crate::ir::layout::PathStep>,
    pub machine: Machine,
}

/// One compiled island as a program carries it beside its `.orb`: the fingerprint of the expression it answers
/// (`expression_fingerprint`) with that expression's operator and length, what it reads, how its answer is held and
/// its WebAssembly module.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IslandSpec {
    pub key: String,
    pub head: String,
    pub arity: usize,
    pub inputs: Vec<IslandInput>,
    pub output: Machine,
    #[serde(with = "wasm_text")]
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub wasm: Vec<u8>,
    /// The operators the island calls through `kernel.call`, by the index it passes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<IslandCall>,
    /// The identity of the operator table the island's `op_id`s were assigned from; a kernel with another table refuses it.
    #[serde(default)]
    pub table: String,
}

/// One operator call an island makes through `kernel.call`: the operator and how its arguments and answer are laid
/// out, fixed at compile time (a generic operator's type variables bound by the call's arguments).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IslandCall {
    pub op_id: u32,
    pub args: Vec<Machine>,
    pub result: Machine,
}

mod wasm_text {
    #[cfg(not(feature = "std"))]
    use std::prelude::v1::*;

    pub fn serialize<S: serde::Serializer>(bytes: &[u8], out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(&crate::codec::base64_encode(bytes))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<u8>, D::Error> {
        let text = <String as serde::Deserialize>::deserialize(input)?;
        crate::codec::base64_decode(&text).map_err(serde::de::Error::custom)
    }
}

/// How an island holds a value. Every scalar takes 8 bytes; a list is its address and length; an optional is a
/// presence word before its value.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "machine", rename_all = "kebab-case")]
pub enum Machine {
    /// A float: a `Value::Number` and only that.
    Float,
    /// A tagged number: a tag word (0 float, 1 int), then the float or the int.
    Num,
    Bool,
    /// Fields in order; a value fits only with exactly these keys in this order.
    Record {
        fields: Vec<(String, Machine)>,
    },
    List {
        of: Box<Machine>,
    },
    Optional {
        inner: Box<Machine>,
    },
    /// UTF-8 text: its address and byte length in the slot, the bytes after the fixed slots, padded to 8.
    Text,
}

impl Machine {
    pub fn size(&self) -> u32 {
        match self {
            Machine::Float | Machine::Bool | Machine::List { .. } | Machine::Text => 8,
            Machine::Num => 16,
            Machine::Record { fields } => fields.iter().map(|(_, field)| field.size()).sum(),
            Machine::Optional { inner } => 8 + inner.size(),
        }
    }
}

/// The inputs written at [`INPUTS`] in order, each in its slot, with the elements of their lists after the slots.
/// `None` when a value does not fit its shape.
pub fn encode(inputs: &[(&Value, &Machine)]) -> Option<Vec<u8>> {
    let slots: u32 = inputs.iter().map(|(_, machine)| machine.size()).sum();
    let mut memory = vec![0u8; (INPUTS + slots) as usize];
    let mut at = INPUTS;
    for (value, machine) in inputs {
        write(&mut memory, 0, at, value, machine)?;
        at += machine.size();
    }
    Some(memory)
}

/// One value in its slot with its lists and text after it, for bytes copied to address `origin` of island memory:
/// every pointer written is `origin` plus its offset in the answer.
pub fn encode_at(origin: u32, value: &Value, machine: &Machine) -> Option<Vec<u8>> {
    let mut memory = vec![0u8; machine.size() as usize];
    write(&mut memory, origin, 0, value, machine)?;
    Some(memory)
}

fn put(memory: &mut [u8], at: u32, bytes: [u8; 8]) {
    memory[at as usize..at as usize + 8].copy_from_slice(&bytes);
}

fn write(memory: &mut Vec<u8>, origin: u32, at: u32, value: &Value, machine: &Machine) -> Option<()> {
    match (machine, value) {
        (Machine::Float, Value::Number(n)) => put(memory, at, n.to_le_bytes()),
        (Machine::Num, Value::Number(n)) => {
            put(memory, at, 0u64.to_le_bytes());
            put(memory, at + 8, n.to_le_bytes());
        }
        (Machine::Num, Value::Int(i)) => {
            put(memory, at, 1u64.to_le_bytes());
            put(memory, at + 8, i.to_le_bytes());
        }
        (Machine::Bool, Value::Bool(b)) => put(memory, at, u64::from(*b).to_le_bytes()),
        (Machine::Record { fields }, Value::Object(map)) => {
            if map.len() != fields.len() {
                return None;
            }
            let mut field_at = at;
            for (name, machine) in fields {
                write(memory, origin, field_at, map.get(name.as_str())?, machine)?;
                field_at += machine.size();
            }
        }
        (Machine::List { of }, Value::Array(items)) => {
            let start = u32::try_from(memory.len()).ok()?;
            let length = u32::try_from(items.len()).ok()?;
            memory.resize(memory.len() + (of.size() * length) as usize, 0);
            let mut item_at = start;
            for item in items.view().iter() {
                write(memory, origin, item_at, &item, of)?;
                item_at += of.size();
            }
            let mut word = [0u8; 8];
            word[..4].copy_from_slice(&origin.checked_add(start)?.to_le_bytes());
            word[4..].copy_from_slice(&length.to_le_bytes());
            put(memory, at, word);
        }
        (Machine::Text, Value::String(text)) => {
            let bytes = text.as_bytes();
            let start = u32::try_from(memory.len()).ok()?;
            let length = u32::try_from(bytes.len()).ok()?;
            memory.extend_from_slice(bytes);
            memory.resize(memory.len().next_multiple_of(8), 0);
            let mut word = [0u8; 8];
            word[..4].copy_from_slice(&origin.checked_add(start)?.to_le_bytes());
            word[4..].copy_from_slice(&length.to_le_bytes());
            put(memory, at, word);
        }
        (Machine::Optional { .. }, Value::Null) => put(memory, at, 0u64.to_le_bytes()),
        (Machine::Optional { inner }, value) => {
            put(memory, at, 1u64.to_le_bytes());
            write(memory, origin, at + 8, value, inner)?;
        }
        _ => return None,
    }
    Some(())
}

/// Island memory a decoder reads from: a range at a time, so a host whose memory lives elsewhere copies only what is asked.
pub trait IslandMemory {
    fn read(&self, at: u32, len: u32) -> Option<Cow<'_, [u8]>>;
}

impl IslandMemory for [u8] {
    fn read(&self, at: u32, len: u32) -> Option<Cow<'_, [u8]>> {
        let start = at as usize;
        self.get(start..start.checked_add(len as usize)?).map(Cow::Borrowed)
    }
}

impl IslandMemory for Vec<u8> {
    fn read(&self, at: u32, len: u32) -> Option<Cow<'_, [u8]>> {
        self.as_slice().read(at, len)
    }
}

struct Outer<'a, M: IslandMemory + ?Sized>(&'a M);

impl<M: IslandMemory + ?Sized> IslandMemory for Outer<'_, M> {
    fn read(&self, at: u32, len: u32) -> Option<Cow<'_, [u8]>> {
        self.0.read(at, len)
    }
}

struct Block<'a> {
    base: u32,
    bytes: &'a [u8],
    outer: &'a dyn IslandMemory,
}

impl IslandMemory for Block<'_> {
    fn read(&self, at: u32, len: u32) -> Option<Cow<'_, [u8]>> {
        if at >= self.base {
            let from = (at - self.base) as usize;
            if let Some(bytes) = self.bytes.get(from..from.checked_add(len as usize)?) {
                return Some(Cow::Borrowed(bytes));
            }
        }
        self.outer.read(at, len)
    }
}

fn word(memory: &dyn IslandMemory, at: u32) -> Option<[u8; 8]> {
    memory.read(at, 8)?.as_ref().try_into().ok()
}

/// The value an island left at `at` in its memory.
pub fn decode(memory: &(impl IslandMemory + ?Sized), at: u32, machine: &Machine) -> Option<Value> {
    decode_in(&Outer(memory), at, machine)
}

fn decode_in(memory: &dyn IslandMemory, at: u32, machine: &Machine) -> Option<Value> {
    Some(match machine {
        Machine::Float => Value::Number(f64::from_le_bytes(word(memory, at)?)),
        Machine::Num => match u64::from_le_bytes(word(memory, at)?) {
            0 => Value::Number(f64::from_le_bytes(word(memory, at + 8)?)),
            1 => Value::Int(i64::from_le_bytes(word(memory, at + 8)?)),
            _ => return None,
        },
        Machine::Bool => Value::Bool(u64::from_le_bytes(word(memory, at)?) != 0),
        Machine::Record { fields } => {
            let mut map = value_map_with_capacity(fields.len());
            let mut field_at = at;
            for (name, field) in fields {
                map.insert(name.as_str().into(), decode_in(memory, field_at, field)?);
                field_at += field.size();
            }
            Value::object(map)
        }
        Machine::List { of } => {
            let pair = word(memory, at)?;
            let start = u32::from_le_bytes(pair[..4].try_into().ok()?);
            let length = u32::from_le_bytes(pair[4..].try_into().ok()?);
            if length == 0 {
                return Some(Value::array(Vec::new()));
            }
            let size = of.size();
            let bytes = memory.read(start, length.checked_mul(size)?)?;
            let block = Block { base: start, bytes: &bytes, outer: memory };
            let items = (0..length)
                .map(|i| decode_in(&block, start + i * size, of))
                .collect::<Option<Vec<_>>>()?;
            Value::array(items)
        }
        Machine::Optional { inner } => match u64::from_le_bytes(word(memory, at)?) {
            0 => Value::Null,
            _ => decode_in(memory, at + 8, inner)?,
        },
        Machine::Text => {
            let pair = word(memory, at)?;
            let start = u32::from_le_bytes(pair[..4].try_into().ok()?);
            let length = u32::from_le_bytes(pair[4..].try_into().ok()?);
            let bytes = memory.read(start, length)?;
            Value::string(core::str::from_utf8(&bytes).ok()?)
        }
    })
}

/// The layouts an operator's call is held in: one machine per argument and one for its answer.
#[derive(Debug, Clone, PartialEq)]
pub struct CallMachines {
    pub args: Vec<Machine>,
    pub result: Machine,
}

type Bindings = Vec<(String, Machine)>;

fn machine_of(ty: &OperatorTypeRef, bound: &Bindings) -> Option<Machine> {
    match ty {
        OperatorTypeRef::Primitive(name) => match name.as_str() {
            "number" | "int" => Some(Machine::Num),
            "boolean" => Some(Machine::Bool),
            "string" => Some(Machine::Text),
            _ => None,
        },
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Var { name, .. }) => bound
            .iter()
            .find(|(var, _)| var == name)
            .map(|(_, machine)| machine.clone()),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => Some(Machine::List {
            of: Box::new(machine_of(of, bound)?),
        }),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) => Some(Machine::Optional {
            inner: Box::new(machine_of(optional_kept(of)?, bound)?),
        }),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, open, optional }) => {
            if *open == Some(true) || !optional.is_empty() || fields.is_empty() {
                return None;
            }
            let fields = fields
                .iter()
                .map(|(name, ty)| Some((name.clone(), machine_of(ty, bound)?)))
                .collect::<Option<Vec<_>>>()?;
            Some(Machine::Record { fields })
        }
        _ => None,
    }
}

fn optional_kept(of: &[OperatorTypeRef]) -> Option<&OperatorTypeRef> {
    let [one, other] = of else {
        return None;
    };
    let (null, kept) = if is_null(one) { (one, other) } else { (other, one) };
    (is_null(null) && !is_null(kept)).then_some(kept)
}

fn bind(ty: &OperatorTypeRef, arg: &Machine, bound: &mut Bindings) -> bool {
    match ty {
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Var { name, bound: limit, .. }) => {
            if let Some(limit) = limit {
                let fits = match limit.as_ref() {
                    OperatorTypeRef::Tagged(OperatorTypeRefKind::Record) => {
                        matches!(arg, Machine::Record { .. })
                    }
                    OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) => {
                        of.iter().any(|member| bind(member, arg, &mut Bindings::new()))
                    }
                    other => bind(other, arg, &mut Bindings::new()),
                };
                if !fits {
                    return false;
                }
            }
            match bound.iter().find(|(var, _)| var == name) {
                Some((_, held)) => held == arg,
                None => {
                    bound.push((name.clone(), arg.clone()));
                    true
                }
            }
        }
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => match arg {
            Machine::List { of: item } => bind(of, item, bound),
            _ => false,
        },
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) => match (optional_kept(of), arg) {
            (Some(kept), Machine::Optional { inner }) => bind(kept, inner, bound),
            _ => false,
        },
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, open, optional }) => {
            let Machine::Record { fields: held } = arg else {
                return false;
            };
            *open != Some(true)
                && optional.is_empty()
                && !fields.is_empty()
                && fields.len() == held.len()
                && fields.iter().all(|(name, ty)| {
                    held.iter()
                        .find(|(held_name, _)| held_name == name)
                        .is_some_and(|(_, machine)| bind(ty, machine, bound))
                })
        }
        _ => machine_of(ty, bound).as_ref() == Some(arg),
    }
}

fn is_null(ty: &OperatorTypeRef) -> bool {
    match ty {
        OperatorTypeRef::Primitive(name) => name == "null",
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Literal { value }) => value.is_null(),
        _ => false,
    }
}

/// The machines of a pure, fixed-arity operator whose every type has one layout. A call is made with exactly the
/// required parameters (`minArity`); a trailing optional parameter is left out. Anything else answers `None`.
pub fn call_machines(operator: &str) -> Option<CallMachines> {
    machines(operator, None)
}

/// The layouts of a call of `operator` with arguments laid out as `args`: the declared signature with each type
/// variable bound by the argument it appears in (the first binding wins; a later conflicting one refuses).
pub fn call_machines_for(operator: &str, args: &[Machine]) -> Option<CallMachines> {
    machines(operator, Some(args))
}

fn machines(operator: &str, given: Option<&[Machine]>) -> Option<CallMachines> {
    let operator = get_operator(operator)?;
    let variadic = operator.max_arity.is_none()
        || operator.params.iter().any(|param| param.name.starts_with("..."));
    if !operator.pure
        || operator.has_side_effects
        || operator.reads_locale
        || operator.draws_entropy
        || variadic
        || operator.params.len() < operator.min_arity as usize
    {
        return None;
    }
    let params = &operator.params[..operator.min_arity as usize];
    let mut bound = Bindings::new();
    let args = match given {
        None => params
            .iter()
            .map(|param| machine_of(&param.ty, &bound))
            .collect::<Option<Vec<_>>>()?,
        Some(args) => {
            if args.len() != params.len()
                || !params
                    .iter()
                    .zip(args)
                    .all(|(param, arg)| bind(&param.ty, arg, &mut bound))
            {
                return None;
            }
            args.to_vec()
        }
    };
    Some(CallMachines {
        args,
        result: machine_of(&operator.return_type, &bound)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;

    fn motion() -> Machine {
        let num = |name: &str| (name.to_string(), Machine::Num);
        Machine::Record {
            fields: vec![num("x"), num("y"), num("vx"), num("vy")],
        }
    }

    #[test]
    fn a_closed_record_type_maps_to_a_record_in_declared_order() {
        let declared = &crate::language::registry::get_operator("anim/sheet-rect").expect("table entry").return_type;
        assert_eq!(machine_of(declared, &Bindings::new()), Some(motion_of(&["sx", "sy", "sw", "sh"])));
    }

    fn motion_of(names: &[&str]) -> Machine {
        Machine::Record { fields: names.iter().map(|name| (name.to_string(), Machine::Num)).collect() }
    }

    fn value(json: serde_json::Value) -> Value {
        from_json_value(&json).expect("a value")
    }

    #[test]
    fn a_list_of_records_round_trips_with_each_number_keeping_its_tag() {
        let motions = Value::array(vec![value(
            serde_json::json!({"x": 1.5, "y": 2, "vx": -0.0, "vy": 3}),
        )]);
        let list = Machine::List {
            of: Box::new(motion()),
        };
        let memory = encode(&[(&motions, &list)]).expect("fits");
        let back = decode(&memory, INPUTS, &list).expect("reads");
        let fields = back.as_boxed_list().expect("a list")[0]
            .as_object()
            .expect("a record")
            .clone();
        assert_eq!(
            fields.keys().map(|key| key.as_str()).collect::<Vec<_>>(),
            ["x", "y", "vx", "vy"]
        );
        assert!(matches!(fields.get("x"), Some(Value::Number(n)) if *n == 1.5));
        assert!(matches!(fields.get("y"), Some(Value::Int(2))));
        assert!(
            matches!(fields.get("vx"), Some(Value::Number(n)) if n.to_bits() == (-0.0f64).to_bits())
        );
    }

    #[test]
    fn a_record_fits_whatever_the_order_of_its_fields() {
        let list = Machine::List {
            of: Box::new(motion()),
        };
        let declared = encode(&[(
            &value(serde_json::json!([{"x": 1, "y": 2.5, "vx": 0, "vy": -1}])),
            &list,
        )])
        .expect("fits");
        let sorted = encode(&[(
            &value(serde_json::json!([{"vx": 0, "vy": -1, "x": 1, "y": 2.5}])),
            &list,
        )])
        .expect("fits");
        assert_eq!(declared, sorted);
    }

    #[test]
    fn control_a_record_with_other_keys_does_not_fit() {
        let list = Machine::List {
            of: Box::new(motion()),
        };
        for json in [
            serde_json::json!([{"x": 1, "y": 2, "vx": 0}]),
            serde_json::json!([{"x": 1, "y": 2, "vx": 0, "z": 0}]),
            serde_json::json!([{"x": 1, "y": 2, "vx": 0, "vy": 0, "z": 1}]),
            serde_json::json!([{"x": "1", "y": 2, "vx": 0, "vy": 0}]),
        ] {
            assert!(encode(&[(&value(json.clone()), &list)]).is_none(), "{json}");
        }
    }

    #[test]
    fn an_optional_answers_null_or_its_value_and_a_float_slot_takes_only_a_float() {
        let maybe = Machine::Optional {
            inner: Box::new(Machine::Float),
        };
        let memory =
            encode(&[(&Value::Null, &maybe), (&Value::Number(4.0), &maybe)]).expect("fits");
        assert_eq!(decode(&memory, INPUTS, &maybe), Some(Value::Null));
        assert!(
            matches!(decode(&memory, INPUTS + maybe.size(), &maybe), Some(Value::Number(n)) if n == 4.0)
        );
        assert!(encode(&[(&Value::Int(4), &Machine::Float)]).is_none());
    }

    #[test]
    fn a_value_encoded_at_an_address_decodes_there_with_its_lists_and_text() {
        let machine = Machine::Record { fields: vec![("xs".into(), Machine::List { of: Box::new(Machine::Num) }), ("name".into(), Machine::Text)] };
        let mut fields = crate::value::ValueMap::default();
        fields.insert("xs".to_string().into(), Value::array(vec![Value::Int(3), Value::Number(0.5)]));
        fields.insert("name".to_string().into(), Value::String("héllo".into()));
        let value = Value::object(fields);
        let origin = 1000;
        let bytes = encode_at(origin, &value, &machine).expect("fits");
        let mut memory = vec![0u8; origin as usize + bytes.len()];
        memory[origin as usize..].copy_from_slice(&bytes);
        assert_eq!(decode(&memory, origin, &machine), Some(value));
    }

    #[test]
    fn decoding_a_long_list_reads_memory_a_constant_number_of_times() {
        use core::cell::Cell;
        struct Counting<'a>(&'a [u8], Cell<usize>);
        impl IslandMemory for Counting<'_> {
            fn read(&self, at: u32, len: u32) -> Option<Cow<'_, [u8]>> {
                self.1.set(self.1.get() + 1);
                self.0.read(at, len)
            }
        }
        let list = Machine::List { of: Box::new(Machine::Num) };
        let numbers = Value::array((0..1000).map(|n| Value::Number(n as f64)).collect::<Vec<_>>());
        let memory = encode(&[(&numbers, &list)]).expect("fits");
        let counting = Counting(&memory, Cell::new(0));
        assert_eq!(decode(&counting, INPUTS, &list), Some(numbers));
        assert!(counting.1.get() <= 4, "{} reads", counting.1.get());
    }

    #[test]
    fn a_list_of_text_decodes_through_a_range_memory_as_through_the_slice() {
        struct Ranged<'a>(&'a [u8]);
        impl IslandMemory for Ranged<'_> {
            fn read(&self, at: u32, len: u32) -> Option<Cow<'_, [u8]>> {
                self.0.read(at, len).map(|bytes| Cow::Owned(bytes.into_owned()))
            }
        }
        let list = Machine::List { of: Box::new(Machine::Text) };
        let words = Value::array(vec![Value::string("a"), Value::string("bcdefghij")]);
        let memory = encode(&[(&words, &list)]).expect("fits");
        assert_eq!(decode(&Ranged(&memory), INPUTS, &list), decode(memory.as_slice(), INPUTS, &list));
        assert_eq!(decode(&Ranged(&memory), INPUTS, &list), Some(words));
    }

    #[test]
    fn a_text_value_round_trips_through_island_memory() {
        let text = Machine::Text;
        for sample in ["hello", "", "héllo مرحبا"] {
            let given = Value::string(sample);
            let memory = encode(&[(&given, &text)]).expect("fits");
            assert_eq!(memory.len() % 8, 0);
            assert_eq!(decode(&memory, INPUTS, &text), Some(given), "{sample:?}");
        }
        let list = Machine::List {
            of: Box::new(Machine::Text),
        };
        let words = Value::array(vec![Value::string("a"), Value::string("bcdefghij")]);
        let memory = encode(&[(&words, &list)]).expect("fits");
        assert_eq!(decode(&memory, INPUTS, &list), Some(words));
    }

    #[test]
    fn control_text_refuses_a_non_string_and_unreadable_memory() {
        for other in [Value::Int(1), Value::Number(1.0), Value::Bool(true), Value::Null] {
            assert!(encode(&[(&other, &Machine::Text)]).is_none());
        }
        let mut memory = encode(&[(&Value::string("ab"), &Machine::Text)]).expect("fits");
        let start = memory.len() - 8;
        memory[start] = 0xff;
        assert!(decode(&memory, INPUTS, &Machine::Text).is_none());
        memory[INPUTS as usize + 4..INPUTS as usize + 8].copy_from_slice(&900u32.to_le_bytes());
        assert!(decode(&memory, INPUTS, &Machine::Text).is_none());
    }

    #[test]
    fn call_machines_follow_the_declared_signature() {
        let sqrt = call_machines("math/sqrt").expect("sqrt");
        assert_eq!(sqrt.args, [Machine::Num]);
        assert_eq!(
            sqrt.result,
            Machine::Optional {
                inner: Box::new(Machine::Num)
            }
        );
        let length = call_machines("str/len").expect("str/len");
        assert_eq!((length.args, length.result), (vec![Machine::Text], Machine::Num));
        let abs = call_machines("math/abs").expect("abs");
        assert_eq!((abs.args, abs.result), (vec![Machine::Num], Machine::Num));
    }

    #[test]
    fn a_generic_call_binds_its_type_variables_from_the_arguments() {
        let list = |of: Machine| Machine::List { of: Box::new(of) };
        let sum = call_machines_for("array/sum", &[list(Machine::Num)]).expect("sum");
        assert_eq!((sum.args, sum.result), (vec![list(Machine::Num)], Machine::Num));
        let len = call_machines_for("array/len", &[list(Machine::Bool)]).expect("len");
        assert_eq!(len.result, Machine::Num);
        let first = call_machines_for("array/first", &[list(Machine::Text)]).expect("first");
        assert!(matches!(first.result, Machine::Text | Machine::Optional { .. }), "{:?}", first.result);
        assert_eq!(
            call_machines_for("math/abs", &[Machine::Num]),
            call_machines("math/abs")
        );
    }

    #[test]
    fn control_a_conflicting_or_misfit_binding_is_refused() {
        let list = |of: Machine| Machine::List { of: Box::new(of) };
        assert!(call_machines_for("array/concat", &[list(Machine::Num), list(Machine::Bool)]).is_none());
        assert!(call_machines_for("array/sum", &[Machine::Num]).is_none());
        assert!(call_machines_for("math/abs", &[Machine::Text]).is_none());
        assert!(call_machines_for("array/map", &[list(Machine::Num), Machine::Num]).is_none());
    }

    #[test]
    fn control_call_machines_refuse_generic_lambda_and_unknown_operators() {
        for name in ["array/map", "array/sum", "no/such-operator"] {
            assert!(call_machines(name).is_none(), "{name}");
        }
    }

    #[test]
    fn a_spec_carries_its_module_as_text_and_reads_back_whole() {
        let spec = IslandSpec {
            table: String::new(),
            key: "ab".to_string(),
            head: "array/reduce".to_string(),
            arity: 4,
            inputs: vec![IslandInput {
                root: crate::ir::expr::OirBindingRoot::Payload,
                steps: vec![crate::ir::layout::PathStep::Key {
                    key: "n".to_string(),
                }],
                machine: Machine::Num,
            }],
            output: Machine::List {
                of: Box::new(motion()),
            },
            wasm: vec![0, 97, 115, 109, 1, 0, 0, 0, 255],
            calls: Vec::new(),
        };
        let text = serde_json::to_string(&spec).expect("writes");
        assert!(text.contains("\"wasm\":\"AGFzbQEAAAD/\""), "{text}");
        assert_eq!(
            crate::json_value::from_json_str::<IslandSpec>(&text).expect("reads"),
            spec
        );
    }
}
