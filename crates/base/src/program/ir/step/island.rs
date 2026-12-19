//! Compiled islands (P-039, G-CROSS-1212): the memory contract between a compiled step function and the kernel that
//! calls it. The kernel writes the inputs from [`INPUTS`] on, the island answers the address of its result at
//! [`ANSWER`], and the kernel reads the result back. A value that does not fit its machine shape is refused, and the
//! caller evaluates the expression itself.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};

use crate::value::{value_map_with_capacity, Value};

pub const ANSWER: u32 = 8;
pub const INPUTS: u32 = 16;

/// A value an island reads from outside its expression: a binding root along its path, in its slot's shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IslandInput {
    pub root: crate::ir::expr::OirBindingRoot,
    pub steps: Vec<crate::ir::layout::PathStep>,
    pub machine: Machine,
}

/// One compiled island as a program carries it beside its `.orb`: the fingerprint of the expression it answers
/// (`expression_fingerprint`) with that expression's operator and length, what it reads, how its answer is held and
/// its WebAssembly module.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IslandSpec {
    pub key: String,
    pub head: String,
    pub arity: usize,
    pub inputs: Vec<IslandInput>,
    pub output: Machine,
    #[serde(with = "wasm_text")]
    pub wasm: Vec<u8>,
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
}

impl Machine {
    pub fn size(&self) -> u32 {
        match self {
            Machine::Float | Machine::Bool | Machine::List { .. } => 8,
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
        write(&mut memory, at, value, machine)?;
        at += machine.size();
    }
    Some(memory)
}

fn put(memory: &mut [u8], at: u32, bytes: [u8; 8]) {
    memory[at as usize..at as usize + 8].copy_from_slice(&bytes);
}

fn write(memory: &mut Vec<u8>, at: u32, value: &Value, machine: &Machine) -> Option<()> {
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
                write(memory, field_at, map.get(name.as_str())?, machine)?;
                field_at += machine.size();
            }
        }
        (Machine::List { of }, Value::Array(items)) => {
            let start = u32::try_from(memory.len()).ok()?;
            let length = u32::try_from(items.len()).ok()?;
            memory.resize(memory.len() + (of.size() * length) as usize, 0);
            let mut item_at = start;
            for item in items.view().iter() {
                write(memory, item_at, &item, of)?;
                item_at += of.size();
            }
            let mut word = [0u8; 8];
            word[..4].copy_from_slice(&start.to_le_bytes());
            word[4..].copy_from_slice(&length.to_le_bytes());
            put(memory, at, word);
        }
        (Machine::Optional { .. }, Value::Null) => put(memory, at, 0u64.to_le_bytes()),
        (Machine::Optional { inner }, value) => {
            put(memory, at, 1u64.to_le_bytes());
            write(memory, at + 8, value, inner)?;
        }
        _ => return None,
    }
    Some(())
}

fn word(memory: &[u8], at: u32) -> Option<[u8; 8]> {
    memory.get(at as usize..at as usize + 8)?.try_into().ok()
}

/// The value an island left at `at` in its memory.
pub fn decode(memory: &[u8], at: u32, machine: &Machine) -> Option<Value> {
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
                map.insert(name.as_str().into(), decode(memory, field_at, field)?);
                field_at += field.size();
            }
            Value::object(map)
        }
        Machine::List { of } => {
            let pair = word(memory, at)?;
            let start = u32::from_le_bytes(pair[..4].try_into().ok()?);
            let length = u32::from_le_bytes(pair[4..].try_into().ok()?);
            let items = (0..length)
                .map(|i| decode(memory, start + i * of.size(), of))
                .collect::<Option<Vec<_>>>()?;
            Value::array(items)
        }
        Machine::Optional { inner } => match u64::from_le_bytes(word(memory, at)?) {
            0 => Value::Null,
            _ => decode(memory, at + 8, inner)?,
        },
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
    fn a_spec_carries_its_module_as_text_and_reads_back_whole() {
        let spec = IslandSpec {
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
        };
        let text = serde_json::to_string(&spec).expect("writes");
        assert!(text.contains("\"wasm\":\"AGFzbQEAAAD/\""), "{text}");
        assert_eq!(
            crate::json_value::from_json_str::<IslandSpec>(&text).expect("reads"),
            spec
        );
    }
}
