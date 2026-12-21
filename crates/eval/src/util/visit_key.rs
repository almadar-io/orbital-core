//! The one identity of a cascade delivery (Runtime Spec Clause 5.3): `(trait, event, from, payload, frame)`.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde_json::{Number, Value};
use xxhash_rust::xxh3::Xxh3;
use orbital_core_base::collections::HashMap;
use std::sync::Arc;



use orbital_core_base::shared_entity::SharedFields;
use orbital_core_base::value::{Shared, Value as EvalValue};

/// Largest integer an `f64` holds exactly; beyond it an integral float stays a float.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// A trait's frame as the cycle check reads it: none, its fields as the kernel holds them (each behind its own `Arc`),
/// or another value.
pub enum VisitFrame<'a> {
    Null,
    Fields(&'a SharedFields),
    Value(&'a EvalValue),
}

impl<'a> VisitFrame<'a> {
    /// The frame of an entity as held, never copied.
    pub fn of(entity: &'a orbital_core_base::shared_entity::SharedEntity) -> Self {
        use orbital_core_base::shared_entity::EntityParts;
        match entity.parts() {
            EntityParts::Null => VisitFrame::Null,
            EntityParts::Fields(fields) => VisitFrame::Fields(fields),
            EntityParts::Value(v) => VisitFrame::Value(v),
        }
    }
}

/// A set of deliveries under the `(trait, event, from, payload, frame)` identity. Steps are filed by
/// `(trait, event, from)` and each visit keeps only the xxh3-128 of its canonical payload and
/// frame, so a long loop over a large entity does not retain a copy of every frame it passed.
/// A frame field's digest is kept per trait for the value the field holds, so a field a step left
/// unchanged is not digested again and two traits with one field name do not evict each other.
#[derive(Debug, Default, Clone)]
pub struct DispatchVisits {
    steps: HashMap<(u128, u128), ()>,
    fields: HashMap<u128, (Arc<EvalValue>, u128)>,
}

/// One step's identity, computed once: its `(trait, event, from)` and the digest of its payload and frame. A step asks
/// [`DispatchVisits::seen`] before it runs and [`DispatchVisits::record`]s itself after, with the same `Visit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visit {
    step: u128,
    digest: u128,
}

impl DispatchVisits {
    /// The identity of a step, digesting its payload and frame once.
    pub fn visit(&mut self, trait_name: &str, event: &str, from: &str, payload: &EvalValue, frame: &VisitFrame<'_>) -> Visit {
        self.visit_digested(trait_name, event, from, payload_digest(payload), frame)
    }

    /// [`Self::visit`] for a payload whose [`payload_digest`] the caller holds: a fan-out digests the one payload its
    /// listeners share once.
    pub fn visit_digested(&mut self, trait_name: &str, event: &str, from: &str, payload: u128, frame: &VisitFrame<'_>) -> Visit {
        Visit {
            step: step_digest(trait_name, event, from),
            digest: self.visit_digest(trait_name, payload, frame),
        }
    }

    pub fn seen(&self, visit: &Visit) -> bool {
        self.steps.contains_key(&(visit.step, visit.digest))
    }

    /// `true` when the step was not visited before (as `HashSet::insert`).
    pub fn record(&mut self, visit: Visit) -> bool {
        self.steps.insert((visit.step, visit.digest), ()).is_none()
    }

    pub fn contains(&mut self, trait_name: &str, event: &str, from: &str, payload: &EvalValue, frame: &VisitFrame<'_>) -> bool {
        let visit = self.visit(trait_name, event, from, payload, frame);
        self.seen(&visit)
    }

    /// `true` when the step was not visited before (as `HashSet::insert`).
    pub fn insert(&mut self, trait_name: &str, event: &str, from: &str, payload: &EvalValue, frame: &VisitFrame<'_>) -> bool {
        let visit = self.visit(trait_name, event, from, payload, frame);
        self.record(visit)
    }

    /// xxh3-128 over an injective encoding of the canonical payload and the frame: a field enters as the digest of
    /// its canonical value, so equal frames still digest equal and differing ones differ.
    fn visit_digest(&mut self, trait_name: &str, payload: u128, frame: &VisitFrame<'_>) -> u128 {
        let mut h = Xxh3::new();
        h.update(&payload.to_le_bytes());
        match frame {
            VisitFrame::Null => h.update(b"n"),
            VisitFrame::Value(value) => {
                h.update(b"v");
                digest_value(&mut h, value);
            }
            VisitFrame::Fields(fields) => {
                h.update(b"o");
                digest_len(&mut h, fields.len());
                let mut sum = 0u128;
                for (name, value) in fields.iter() {
                    let fd = self.field_digest(trait_name, name.as_str(), value).to_le_bytes();
                    sum = sum.wrapping_add(strs_digest(&[name.as_str()], &fd));
                }
                h.update(&sum.to_le_bytes());
            }
        }
        h.digest128()
    }

    fn field_digest(&mut self, trait_name: &str, name: &str, value: &Arc<EvalValue>) -> u128 {
        let key = strs_digest(&[trait_name, name], &[]);
        if let Some((held, digest)) = self.fields.get(&key) {
            if Arc::ptr_eq(held, value) {
                return *digest;
            }
        }
        let mut h = Xxh3::new();
        digest_value(&mut h, value);
        let digest = h.digest128();
        self.fields.insert(key, (Arc::clone(value), digest));
        digest
    }
}

fn step_digest(trait_name: &str, event: &str, from: &str) -> u128 {
    strs_digest(&[trait_name, event, from], &[])
}

/// One-shot xxh3-128 of each string behind its length, then `tail`; short inputs build on the stack.
fn strs_digest(parts: &[&str], tail: &[u8]) -> u128 {
    const STACK: usize = 128;
    let total = tail.len() + parts.iter().map(|p| 8 + p.len()).sum::<usize>();
    let mut stack = [0u8; STACK];
    let mut heap = Vec::new();
    let buf: &mut [u8] = if total <= STACK {
        &mut stack[..total]
    } else {
        heap.resize(total, 0);
        &mut heap
    };
    let mut at = 0;
    for p in parts {
        buf[at..at + 8].copy_from_slice(&(p.len() as u64).to_le_bytes());
        at += 8;
        buf[at..at + p.len()].copy_from_slice(p.as_bytes());
        at += p.len();
    }
    buf[at..].copy_from_slice(tail);
    xxhash_rust::xxh3::xxh3_128(buf)
}

/// The xxh3-128 of a payload's canonical encoding, as a visit folds it in.
pub fn payload_digest(payload: &EvalValue) -> u128 {
    let mut h = Xxh3::new();
    digest_value(&mut h, payload);
    h.digest128()
}

fn digest_len(h: &mut Xxh3, n: usize) {
    h.update(&(n as u64).to_le_bytes());
}

fn digest_str(h: &mut Xxh3, s: &str) {
    digest_len(h, s.len());
    h.update(s.as_bytes());
}

/// A number by its canonical value (an integral float within the safe range is that integer), hashed from its bits.
fn digest_number(h: &mut Xxh3, n: &Number) {
    match (n.as_i64(), n.as_u64(), n.as_f64()) {
        (Some(i), _, _) if !n.is_f64() => digest_integer(h, i),
        (_, Some(u), _) if !n.is_f64() => {
            h.update(b"#u");
            h.update(&u.to_le_bytes());
        }
        (_, _, Some(f)) => digest_float(h, f),
        _ => h.update(b"n"),
    }
}

fn digest_integer(h: &mut Xxh3, i: i64) {
    h.update(b"#i");
    h.update(&i.to_le_bytes());
}

fn digest_float(h: &mut Xxh3, f: f64) {
    if f.fract() == 0.0 && f.abs() <= MAX_SAFE_INTEGER {
        digest_integer(h, f as i64);
    } else {
        h.update(b"#f");
        h.update(&f.to_bits().to_le_bytes());
    }
}

/// Bytes values at least this long keep their digest by allocation ([`bytes_digest`]).
const BYTES_MEMO_MIN: usize = 4096;

struct BytesDigests {
    by_address: orbital_core_base::value::ByAllocation<Vec<u8>, u128>,
}

static BYTES_DIGESTS: orbital_core_base::sync::LazyLock<orbital_core_base::sync::Mutex<BytesDigests>> =
    orbital_core_base::sync::LazyLock::new(|| {
        orbital_core_base::sync::Mutex::new(BytesDigests { by_address: orbital_core_base::value::ByAllocation::default() })
    });



/// The xxh3-128 of a bytes value. A large one is digested once per allocation for the life of the process: values are
/// immutable, and the memo holds only a weak handle, so a freed allocation whose address is reused never matches.
fn bytes_digest(bytes: &Shared<Vec<u8>>) -> u128 {
    if bytes.len() < BYTES_MEMO_MIN {
        return xxhash_rust::xxh3::xxh3_128(bytes);
    }
    let cached = BYTES_DIGESTS.lock().by_address.get(bytes).copied();
    if let Some(digest) = cached {
        return digest;
    }
    let digest = xxhash_rust::xxh3::xxh3_128(bytes);
    BYTES_DIGESTS.lock().by_address.insert(bytes, digest);
    digest
}

/// Arrays and objects with at least this many entries keep their digest by allocation ([`container_digest`]).
const CONTAINER_MEMO_MIN: usize = 8;

struct ContainerDigests {
    arrays: orbital_core_base::value::ByAllocation<orbital_core_base::array_data::ArrayData, u128>,
    objects: orbital_core_base::value::ByAllocation<orbital_core_base::value::ValueMap, u128>,
}

static CONTAINER_DIGESTS: orbital_core_base::sync::LazyLock<orbital_core_base::sync::Mutex<ContainerDigests>> =
    orbital_core_base::sync::LazyLock::new(|| {
        orbital_core_base::sync::Mutex::new(ContainerDigests {
            arrays: orbital_core_base::value::ByAllocation::default(),
            objects: orbital_core_base::value::ByAllocation::default(),
        })
    });

#[cfg(test)]
thread_local! {
    static CONTAINER_DIGESTS_COMPUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn container_digests_computed() -> usize {
    CONTAINER_DIGESTS_COMPUTED.with(std::cell::Cell::get)
}

/// The xxh3-128 of a wide array's canonical encoding, digested once per allocation: a value is written only through
/// `Shared`'s copy-on-write, which moves it to a new allocation while this memo's weak handle exists, so a held
/// address always names the content that was digested. A table that grows by one row digests the new row only.
fn array_digest(items: &Shared<orbital_core_base::array_data::ArrayData>) -> u128 {
    let cached = CONTAINER_DIGESTS.lock().arrays.get(items).copied();
    if let Some(digest) = cached {
        return digest;
    }
    let mut h = Xxh3::new();
    items.view().iter().for_each(|v| digest_value(&mut h, v.as_ref()));
    let digest = h.digest128();
    #[cfg(test)]
    CONTAINER_DIGESTS_COMPUTED.with(|count| count.set(count.get() + 1));
    CONTAINER_DIGESTS.lock().arrays.insert(items, digest);
    digest
}

/// [`array_digest`] for a wide object: its keys sorted, each with its value.
fn object_digest(map: &Shared<orbital_core_base::value::ValueMap>) -> u128 {
    let cached = CONTAINER_DIGESTS.lock().objects.get(map).copied();
    if let Some(digest) = cached {
        return digest;
    }
    let mut h = Xxh3::new();
    let mut keys: Vec<&str> = map.keys().map(|k| k.as_str()).collect();
    keys.sort();
    for k in keys {
        digest_str(&mut h, k);
        digest_value(&mut h, &map[k]);
    }
    let digest = h.digest128();
    #[cfg(test)]
    CONTAINER_DIGESTS_COMPUTED.with(|count| count.set(count.get() + 1));
    CONTAINER_DIGESTS.lock().objects.insert(map, digest);
    digest
}

/// A bytes value folds in its length and its own xxh3-128 ([`bytes_digest`]); a wide array or object folds in its
/// length and its own ([`array_digest`], [`object_digest`]).
fn digest_value(h: &mut Xxh3, value: &EvalValue) {
    match value {
        EvalValue::Lambda(_) | EvalValue::Sealed(_) | EvalValue::Blob(_) => {
            digest_json(h, &serde_json::to_value(value).unwrap_or(Value::Null))
        }
        EvalValue::Null => h.update(b"n"),
        EvalValue::Bool(b) => h.update(if *b { b"t" } else { b"f" }),
        EvalValue::Number(n) if n.is_finite() => digest_float(h, *n),
        EvalValue::Number(_) => h.update(b"n"),
        EvalValue::Int(i) => digest_integer(h, *i),
        EvalValue::Bytes(b) => {
            h.update(b"b");
            digest_len(h, b.len());
            h.update(&bytes_digest(b).to_le_bytes());
        }
        EvalValue::String(s) => {
            h.update(b"s");
            digest_str(h, s);
        }
        EvalValue::Array(items) if items.len() >= CONTAINER_MEMO_MIN => {
            h.update(b"A");
            digest_len(h, items.len());
            h.update(&array_digest(items).to_le_bytes());
        }
        EvalValue::Array(items) => {
            h.update(b"a");
            digest_len(h, items.len());
            items.view().iter().for_each(|v| digest_value(h, v.as_ref()));
        }
        EvalValue::Object(map) if map.len() >= CONTAINER_MEMO_MIN => {
            h.update(b"O");
            digest_len(h, map.len());
            h.update(&object_digest(map).to_le_bytes());
        }
        EvalValue::Object(map) => {
            h.update(b"o");
            digest_len(h, map.len());
            let mut keys: Vec<&str> = map.keys().map(|k| k.as_str()).collect();
            keys.sort();
            for k in keys {
                digest_str(h, k);
                digest_value(h, &map[k]);
            }
        }
    }
}

fn digest_json(h: &mut Xxh3, value: &Value) {
    match value {
        Value::Null => h.update(b"n"),
        Value::Bool(b) => h.update(if *b { b"t" } else { b"f" }),
        Value::Number(n) => digest_number(h, n),
        Value::String(s) => {
            h.update(b"s");
            digest_str(h, s);
        }
        Value::Array(items) => {
            h.update(b"a");
            digest_len(h, items.len());
            items.iter().for_each(|v| digest_json(h, v));
        }
        Value::Object(map) => {
            h.update(b"o");
            digest_len(h, map.len());
            let mut keys: Vec<&str> = map.keys().map(|k| k.as_str()).collect();
            keys.sort();
            for k in keys {
                digest_str(h, k);
                digest_json(h, &map[k]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::schema::sexpr::SExpression;
    use orbital_core_base::value::Value as EValue;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn step_key_separates_name_boundaries() {
        assert_ne!(step_digest("ab", "c", "x"), step_digest("a", "bc", "x"));
        assert_eq!(step_digest("ab", "c", "x"), step_digest("ab", "c", "x"));
    }

    fn fields_of(pairs: &[(&str, Arc<EValue>)]) -> SharedFields {
        pairs.iter().map(|(k, v)| (Shared::from(k.to_string()), Arc::clone(v))).collect()
    }

    macro_rules! fields {
        ($pairs:expr) => {
            VisitFrame::Fields(&fields_of($pairs))
        };
    }

    fn same(a: Value, b: Value) -> bool {
        let mut visits = DispatchVisits::default();
        visits.insert("Search", "STEP", "searching", &ev(a), &frame(&EValue::Null));
        visits.contains("Search", "STEP", "searching", &ev(b), &frame(&EValue::Null))
    }

    fn same_frame(a: Value, b: Value) -> bool {
        let mut visits = DispatchVisits::default();
        let payload = ev(json!({ "totalCount": 12 }));
        visits.insert("T", "E", "s", &payload, &frame(&ev(a)));
        visits.contains("T", "E", "s", &payload, &frame(&ev(b)))
    }

    #[test]
    fn object_key_order_does_not_change_the_identity() {
        assert!(same(json!({ "a": 1, "b": { "c": 2, "d": 3 } }), json!({ "b": { "d": 3, "c": 2 }, "a": 1 })));
    }

    #[test]
    fn array_order_does_change_the_identity() {
        assert!(!same(json!({ "ids": [1, 2] }), json!({ "ids": [2, 1] })));
    }

    #[test]
    fn an_integral_float_is_the_same_number_as_the_integer() {
        assert!(same(json!({ "remaining": 1.0 }), json!({ "remaining": 1 })));
        assert!(!same(json!({ "remaining": 1.5 }), json!({ "remaining": 1 })));
    }

    #[test]
    fn different_payloads_are_different_deliveries() {
        assert!(!same(json!({ "remaining": 2 }), json!({ "remaining": 1 })));
        assert!(!same(Value::Null, json!({})));
    }

    #[test]
    fn a_name_cannot_collide_across_components() {
        let mut visits = DispatchVisits::default();
        visits.insert("a:b", "c", "s", &EValue::Null, &frame(&EValue::Null));
        assert!(!visits.contains("a", "b:c", "s", &EValue::Null, &frame(&EValue::Null)));
        assert!(!visits.contains("a", "b", "c:s", &EValue::Null, &frame(&EValue::Null)));
    }

    #[test]
    fn a_different_frame_is_a_different_delivery() {
        assert!(!same_frame(json!({ "batch": 1 }), json!({ "batch": 2 })));
        assert!(same_frame(json!({ "batch": 1 }), json!({ "batch": 1 })));
    }

    #[test]
    fn frame_key_order_does_not_change_the_identity() {
        assert!(same_frame(json!({ "a": 1, "b": { "c": 2, "d": 3 } }), json!({ "b": { "d": 3, "c": 2 }, "a": 1 })));
    }

    #[test]
    fn a_null_frame_and_an_empty_frame_are_different() {
        assert!(!same_frame(Value::Null, json!({})));
    }

    #[test]
    fn a_frame_cannot_masquerade_as_a_payload() {
        let mut visits = DispatchVisits::default();
        visits.insert("T", "E", "s", &ev(json!(1)), &frame(&ev(json!(2))));
        assert!(!visits.contains("T", "E", "s", &ev(json!(2)), &frame(&ev(json!(1)))));
    }

    #[test]
    fn null_value_and_fields_frames_are_distinct() {
        let held = fields_of(&[("a", Arc::new(ev(json!(1))))]);
        let value = ev(json!({ "a": 1 }));
        let mut visits = DispatchVisits::default();
        assert!(visits.insert("T", "E", "s", &EValue::Null, &VisitFrame::Null));
        assert!(visits.insert("T", "E", "s", &EValue::Null, &frame(&value)));
        assert!(visits.insert("T", "E", "s", &EValue::Null, &VisitFrame::Fields(&held)));
        assert!(!visits.insert("T", "E", "s", &EValue::Null, &VisitFrame::Null));
        assert!(!visits.insert("T", "E", "s", &EValue::Null, &frame(&value)));
        assert!(!visits.insert("T", "E", "s", &EValue::Null, &VisitFrame::Fields(&held)));
    }

    fn ev(v: Value) -> EValue {
        fn conv(v: Value) -> EValue {
            match v {
                Value::Null => EValue::Null,
                Value::Bool(b) => EValue::Bool(b),
                Value::Number(n) => EValue::Number(n.as_f64().unwrap_or(f64::NAN)),
                Value::String(s) => EValue::String(s.into()),
                Value::Array(a) => EValue::Array(a.into_iter().map(conv).collect()),
                Value::Object(o) => {
                    EValue::Object(o.into_iter().map(|(k, v)| (k.into(), conv(v))).collect())
                }
            }
        }
        conv(v)
    }

    fn lambda(param: &str) -> EValue {
        EValue::lambda(vec![param.to_string()], Arc::new(SExpression::string(param.to_string())))
    }

    fn corpus() -> Vec<EValue> {
        let mut values: Vec<EValue> = [
            Value::Null,
            json!(0),
            json!(1),
            json!(1.5),
            json!(-1),
            json!(""),
            json!("null"),
            json!("1"),
            json!(true),
            json!(false),
            json!([]),
            json!([null]),
            json!([1, 2]),
            json!([2, 1]),
            json!({}),
            json!({ "a": null }),
            json!({ "a": 1 }),
            json!({ "b": 2, "a": 1 }),
            json!({ "a": 1, "b": 2 }),
            json!({ "a": [1, { "c": 2 }] }),
            json!({ "a": [1, { "c": 3 }] }),
        ]
        .into_iter()
        .map(ev)
        .collect();
        values.extend([
            EValue::Number(-0.0),
            EValue::Number(f64::NAN),
            EValue::Number(f64::INFINITY),
            EValue::Number(1e300),
            EValue::Number(9_007_199_254_740_993.0),
            lambda("x"),
            lambda("y"),
            ev(json!(["fn", ["x"], "x"])),
            EValue::Array(vec![lambda("x")].into()),
        ]);
        values
    }

    #[test]
    fn every_corpus_payload_and_frame_is_one_identity_of_its_own() {
        let values = corpus();
        for (i, a) in values.iter().enumerate() {
            for (j, b) in values.iter().enumerate() {
                let mut visits = DispatchVisits::default();
                visits.insert("T", "E", "s", a, &frame(&EValue::Null));
                let same_payload = visits.contains("T", "E", "s", b, &frame(&EValue::Null));
                let mut visits = DispatchVisits::default();
                visits.insert("T", "E", "s", &EValue::Null, &frame(a));
                let same_frame = visits.contains("T", "E", "s", &EValue::Null, &frame(b));
                assert_eq!(same_payload, same_frame, "{a:?} vs {b:?}");
                if i == j {
                    assert!(same_payload, "{a:?} is itself");
                }
            }
        }
    }

    #[test]
    fn visits_keep_trait_event_and_from_in_the_identity() {
        let mut visits = DispatchVisits::default();
        assert!(visits.insert("T", "E", "s", &EValue::Null, &frame(&EValue::Null)));
        assert!(!visits.contains("U", "E", "s", &EValue::Null, &frame(&EValue::Null)));
        assert!(!visits.contains("T", "F", "s", &EValue::Null, &frame(&EValue::Null)));
        assert!(!visits.contains("T", "E", "t", &EValue::Null, &frame(&EValue::Null)));
        assert!(!visits.contains("a\u{0}b", "c", "s", &EValue::Null, &frame(&EValue::Null)));
    }

    #[test]
    fn visits_report_the_identical_step_as_a_repeat() {
        let mut visits = DispatchVisits::default();
        assert!(visits.insert("T", "E", "s", &ev(json!({ "k": 1 })), &frame(&ev(json!({ "n": 1 })))));
        assert!(visits.contains(
            "T",
            "E",
            "s",
            &ev(json!({ "k": 1 })),
            &frame(&ev(json!({ "n": 1 })))
        ));
        assert!(!visits.insert("T", "E", "s", &ev(json!({ "k": 1 })), &frame(&ev(json!({ "n": 1 })))));
    }

    #[test]
    fn visits_hold_no_copy_of_a_payload_or_frame() {
        let body = Arc::new(SExpression::string("x"));
        let held = || EValue::lambda(vec!["x".to_string()], Arc::clone(&body));
        let mut visits = DispatchVisits::default();
        assert!(visits.insert("T", "E", "s", &held(), &frame(&EValue::Array(vec![held(), held()].into()))));
        assert_eq!(Arc::strong_count(&body), 1);
        assert!(visits.contains("T", "E", "s", &held(), &frame(&EValue::Array(vec![held(), held()].into()))));
    }

    #[test]
    fn visits_remember_every_distinct_frame_of_one_step() {
        let mut visits = DispatchVisits::default();
        assert!(visits.insert("T", "E", "s", &EValue::Null, &frame(&ev(json!({ "n": 1 })))));
        assert!(visits.insert("T", "E", "s", &EValue::Null, &frame(&ev(json!({ "n": 2 })))));
        assert!(visits.contains("T", "E", "s", &EValue::Null, &frame(&ev(json!({ "n": 1 })))));
        assert!(visits.contains("T", "E", "s", &EValue::Null, &frame(&ev(json!({ "n": 2 })))));
        assert!(!visits.contains("T", "E", "s", &EValue::Null, &frame(&ev(json!({ "n": 3 })))));
    }

    fn frame(value: &EValue) -> VisitFrame<'_> {
        VisitFrame::Value(value)
    }

    #[test]
    fn a_fields_frame_is_one_visit_whatever_holds_its_equal_values() {
        let mut visits = DispatchVisits::default();
        let first = [("a", Arc::new(ev(json!([1, 2])))), ("b", Arc::new(ev(json!("x"))))];
        let again = [("b", Arc::new(ev(json!("x")))), ("a", Arc::new(ev(json!([1, 2]))))];
        assert!(visits.insert("T", "E", "s", &EValue::Null, &fields!(&first)));
        assert!(visits.contains("T", "E", "s", &EValue::Null, &fields!(&again)), "equal fields in new Arcs and another order");
        let moved = [("a", Arc::new(ev(json!([1, 2, 3])))), ("b", Arc::clone(&first[1].1))];
        assert!(!visits.contains("T", "E", "s", &EValue::Null, &fields!(&moved)), "control: a changed field is a new frame");
    }

    #[test]
    fn edge_a_field_keeps_its_digest_only_for_the_value_it_holds() {
        let mut visits = DispatchVisits::default();
        let large = Arc::new(ev(json!({ "rows": [1, 2, 3] })));
        let step = |n: i64| [("large", Arc::clone(&large)), ("n", Arc::new(ev(json!(n))))];
        assert!(visits.insert("T", "E", "s", &EValue::Null, &fields!(&step(1))));
        assert!(visits.insert("T", "E", "s", &EValue::Null, &fields!(&step(2))));
        assert_eq!(Arc::strong_count(&large), 2, "the digest cache holds the one value it digested, no copy per step");
        assert!(visits.contains("T", "E", "s", &EValue::Null, &fields!(&step(1))));
        assert!(!visits.contains("T", "E", "s", &EValue::Null, &frame(&EValue::Null)), "control: no fields is another frame");
    }

    #[test]
    fn two_traits_with_one_field_name_keep_a_digest_each() {
        let mut visits = DispatchVisits::default();
        let first = Arc::new(ev(json!({ "rows": [1, 2, 3] })));
        let second = Arc::new(ev(json!({ "rows": [4, 5, 6] })));
        for _ in 0..2 {
            visits.insert("A", "E", "s", &EValue::Null, &fields!(&[("program", Arc::clone(&first))]));
            visits.insert("B", "E", "s", &EValue::Null, &fields!(&[("program", Arc::clone(&second))]));
        }
        assert_eq!(Arc::strong_count(&first), 2, "A's field digest is still held after B stepped");
        assert_eq!(Arc::strong_count(&second), 2, "B's field digest is still held after A stepped");
        assert!(visits.contains("A", "E", "s", &EValue::Null, &fields!(&[("program", Arc::clone(&first))])));
        assert!(!visits.contains("A", "E", "s", &EValue::Null, &fields!(&[("program", Arc::clone(&second))])), "control: the identity still reads the value");
    }

    fn wide(seed: i64) -> EValue {
        EValue::Array((0..CONTAINER_MEMO_MIN as i64).map(|i| EValue::Int(seed + i)).collect::<Vec<_>>().into())
    }

    #[test]
    fn a_wide_container_is_one_value_by_content_whatever_holds_it() {
        let mut visits = DispatchVisits::default();
        assert!(visits.insert("T", "E", "s", &EValue::Null, &frame(&wide(1))));
        assert!(visits.contains("T", "E", "s", &EValue::Null, &frame(&wide(1))), "an equal wide array in a new allocation");
        assert!(!visits.contains("T", "E", "s", &EValue::Null, &frame(&wide(2))), "control: another wide array is another frame");
        let narrow = |n: i64| ev(json!([n, n + 1]));
        assert!(visits.insert("T", "E", "s", &EValue::Null, &frame(&narrow(1))));
        assert!(!visits.contains("T", "E", "s", &EValue::Null, &frame(&wide(1 << 20))), "control: a narrow array is not a wide one");
    }

    #[test]
    fn a_packed_list_digests_as_its_boxed_twin() {
        use orbital_core_base::array_data::ArrayData;
        for n in [3usize, CONTAINER_MEMO_MIN + 5] {
            let fs: Vec<f64> = (0..n).map(|k| k as f64 + 0.5).collect();
            let is: Vec<i64> = (0..n as i64).collect();
            let packed_f = EValue::Array(Shared::new(ArrayData::f64(fs.clone())));
            let boxed_f = EValue::Array(fs.into_iter().map(EValue::Number).collect::<Vec<_>>().into());
            assert_eq!(payload_digest(&packed_f), payload_digest(&boxed_f), "f64 list of {n}");
            let packed_i = EValue::Array(Shared::new(ArrayData::i64(is.clone())));
            let boxed_i = EValue::Array(is.into_iter().map(EValue::Int).collect::<Vec<_>>().into());
            assert_eq!(payload_digest(&packed_i), payload_digest(&boxed_i), "i64 list of {n}");
        }
    }

    #[test]
    fn a_wide_container_written_in_place_is_digested_again() {
        let mut items: Shared<orbital_core_base::array_data::ArrayData> = (0..CONTAINER_MEMO_MIN as i64).map(EValue::Int).collect::<Vec<_>>().into();
        let before = payload_digest(&EValue::Array(items.clone()));
        items.boxed_mut().push(EValue::Int(-1));
        let after = payload_digest(&EValue::Array(items.clone()));
        assert_ne!(before, after, "the only handle wrote through copy-on-write: the memo does not answer for the old content");
        items.boxed_mut().pop();
        assert_eq!(payload_digest(&EValue::Array(items)), before, "control: back to the first content is the first digest");
    }

    #[test]
    fn a_wide_container_digested_on_another_thread_answers_here_identically() {
        let items: Shared<orbital_core_base::array_data::ArrayData> = (0..CONTAINER_MEMO_MIN as i64).map(|k| EValue::Int(k + 7_000_000)).collect::<Vec<_>>().into();
        let value = EValue::Array(items);
        let there = std::thread::scope(|scope| scope.spawn(|| payload_digest(&value)).join().expect("digests"));
        let before = container_digests_computed();
        assert_eq!(payload_digest(&value), there);
        assert_eq!(container_digests_computed() - before, 0, "the memo is the process's, not the digesting thread's");
        let other: Shared<orbital_core_base::array_data::ArrayData> = (0..CONTAINER_MEMO_MIN as i64).map(|k| EValue::Int(k + 8_000_000)).collect::<Vec<_>>().into();
        assert_ne!(payload_digest(&EValue::Array(other)), there, "control: another content is another digest");
    }

    #[test]
    fn the_container_memo_does_not_grow_with_freed_allocations() {
        for i in 0..20_000i64 {
            let items: Shared<orbital_core_base::array_data::ArrayData> = (0..CONTAINER_MEMO_MIN as i64).map(|k| EValue::Int(i * 100 + k)).collect::<Vec<_>>().into();
            payload_digest(&EValue::Array(items));
        }
        let held = CONTAINER_DIGESTS.lock().arrays.len();
        assert!(held <= orbital_core_base::value::BY_ALLOCATION_DEAD_SLACK + 1, "20000 freed arrays left {held} entries in the memo");
    }

    #[test]
    fn control_a_held_container_keeps_its_digest_across_memo_pruning() {
        let held: Shared<orbital_core_base::array_data::ArrayData> = (0..CONTAINER_MEMO_MIN as i64).map(EValue::Int).collect::<Vec<_>>().into();
        payload_digest(&EValue::Array(held.clone()));
        for i in 0..5_000i64 {
            let items: Shared<orbital_core_base::array_data::ArrayData> = (0..CONTAINER_MEMO_MIN as i64).map(|k| EValue::Int(i * 100 + k + 1_000_000)).collect::<Vec<_>>().into();
            payload_digest(&EValue::Array(items));
        }
        let before = container_digests_computed();
        payload_digest(&EValue::Array(held));
        assert_eq!(container_digests_computed() - before, 0, "a live allocation survives every prune");
    }

    #[test]
    fn a_grown_container_digests_only_what_is_new() {
        let rows: Vec<EValue> = (0..64).map(|i| wide(i * 100)).collect();
        let held = EValue::Array(rows.clone().into());
        let before = container_digests_computed();
        payload_digest(&held);
        let first = container_digests_computed() - before;
        assert_eq!(first, 65, "the table and each of its 64 wide rows, once");
        let mut grown = rows.clone();
        grown.push(wide(999_000));
        let grown = EValue::Array(grown.into());
        let before = container_digests_computed();
        let a = payload_digest(&grown);
        assert_eq!(container_digests_computed() - before, 2, "the new table and its one new row: the 64 held rows keep their digests");
        let before = container_digests_computed();
        assert_eq!(payload_digest(&grown), a);
        assert_eq!(container_digests_computed() - before, 0, "control: the same allocation again digests nothing");
        let rebuilt: Vec<EValue> = (0..64).map(|i| wide(i * 100)).chain([wide(999_000)]).collect();
        assert_eq!(payload_digest(&EValue::Array(rebuilt.into())), a, "control: equal content in new allocations is the same digest");
    }

    #[test]
    fn a_field_of_byte_chunks_is_one_frame_by_content_and_a_new_chunk_is_a_new_frame() {
        let chunk = |b: &[u8]| EValue::bytes(b.to_vec());
        let parts = |items: Vec<EValue>| Arc::new(EValue::Array(items.into()));
        let mut visits = DispatchVisits::default();
        let a = chunk(b"alpha");
        let b = chunk(b"beta");
        let grown = parts(vec![a.clone(), b.clone()]);
        assert!(visits.insert("T", "E", "s", &EValue::Null, &fields!(&[("parts", parts(vec![a.clone()]))])));
        assert!(visits.insert("T", "E", "s", &EValue::Null, &fields!(&[("parts", Arc::clone(&grown))])), "a grown list is a new frame");
        let copied = parts(vec![chunk(b"alpha"), chunk(b"beta")]);
        assert!(
            visits.contains("T", "E", "s", &EValue::Null, &fields!(&[("parts", copied)])),
            "equal chunks in new allocations are the same frame"
        );
        let other = parts(vec![chunk(b"alpha"), chunk(b"betA")]);
        assert!(!visits.contains("T", "E", "s", &EValue::Null, &fields!(&[("parts", other)])), "control: one changed byte is another frame");
        assert!(
            !visits.contains("T", "E", "s", &EValue::Null, &fields!(&[("parts", Arc::new(chunk(b"alphabeta")))])),
            "control: the joined bytes are not the list of chunks"
        );
    }

    #[test]
    fn a_large_bytes_value_is_digested_by_content_across_allocations_and_dispatches() {
        let big = |fill: u8| EValue::bytes(vec![fill; BYTES_MEMO_MIN * 4]);
        let first = big(7);
        let mut one = DispatchVisits::default();
        assert!(one.insert("T", "E", "s", &first, &frame(&EValue::Null)));
        let mut next = DispatchVisits::default();
        assert!(next.insert("T", "E", "s", &first, &frame(&EValue::Null)), "a new dispatch keeps its own visits");
        assert!(next.contains("T", "E", "s", &big(7), &frame(&EValue::Null)), "an equal copy in another allocation is the same payload");
        drop(first);
        for _ in 0..64 {
            assert!(
                !next.contains("T", "E", "s", &big(8), &frame(&EValue::Null)),
                "edge: a freed allocation's address reused by other bytes is never taken for them"
            );
        }
    }

    #[test]
    fn a_number_is_one_payload_whatever_its_spelling_and_another_number_is_not() {
        let num = |n: f64| EValue::Number(n);
        let mut visits = DispatchVisits::default();
        assert!(visits.insert("T", "E", "s", &num(1.0), &frame(&EValue::Null)));
        assert!(visits.contains("T", "E", "s", &ev(json!(1)), &frame(&EValue::Null)), "1 and 1.0 are one payload");
        assert!(!visits.contains("T", "E", "s", &num(2.0), &frame(&EValue::Null)), "control: 2 is another payload");
        assert!(!visits.contains("T", "E", "s", &num(1.5), &frame(&EValue::Null)), "control: 1.5 is another payload");
        assert!(!visits.contains("T", "E", "s", &EValue::string("1"), &frame(&EValue::Null)), "control: the text 1 is not the number");
        assert!(visits.insert("T", "E", "s", &num(0.1 + 0.2), &frame(&EValue::Null)));
        assert!(!visits.contains("T", "E", "s", &num(0.3), &frame(&EValue::Null)), "edge: distinct floats stay distinct");
        assert!(visits.insert("T", "E", "s", &num(9_007_199_254_740_993.0), &frame(&EValue::Null)));
        assert!(visits.insert("T", "E", "s", &num(-0.0), &frame(&EValue::Null)));
        assert!(visits.contains("T", "E", "s", &num(0.0), &frame(&EValue::Null)), "edge: -0 and 0 are one payload");
    }

    #[test]
    fn control_field_order_and_value_and_event_decide_the_identity() {
        let ab = fields_of(&[("a", Arc::new(ev(json!(1)))), ("b", Arc::new(ev(json!(2))))]);
        let ba = fields_of(&[("b", Arc::new(ev(json!(2)))), ("a", Arc::new(ev(json!(1))))]);
        let changed = fields_of(&[("a", Arc::new(ev(json!(1)))), ("b", Arc::new(ev(json!(3))))]);
        let mut visits = DispatchVisits::default();
        assert!(visits.insert("T", "E", "s", &EValue::Null, &VisitFrame::Fields(&ab)));
        assert!(visits.contains("T", "E", "s", &EValue::Null, &VisitFrame::Fields(&ba)));
        assert!(!visits.contains("T", "E", "s", &EValue::Null, &VisitFrame::Fields(&changed)));
        assert!(!visits.contains("T", "F", "s", &EValue::Null, &VisitFrame::Fields(&ab)));
    }
}
