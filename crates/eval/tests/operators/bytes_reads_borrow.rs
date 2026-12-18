// A bytes read borrows the value it reads: a wire driver reading one field of a multi-megabyte reply (std-row-store-postgres,
// G-STD-540) must not copy the whole reply per read.

use orbital_core_base::alloc_meter;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::Evaluator;
use serde_json::{json, Value as Json};

const BIG: usize = 4 * 1024 * 1024;

fn big_buffer() -> Vec<u8> {
    (0..BIG).map(|i| (i % 251) as u8).collect()
}

fn run(expr: Json, buf: Value) -> (Value, usize) {
    let ctx = BindingContextBuilder::new().local("buf", buf).build();
    let sexpr = from_json_value(&expr).unwrap();
    let evaluator = Evaluator::new();
    evaluator.evaluate(&sexpr, &ctx).unwrap();
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    let got = evaluator.evaluate(&sexpr, &ctx).unwrap();
    (got, alloc_meter::thread_counts().since(before).bytes)
}

#[test]
fn a_read_of_one_field_does_not_copy_the_bytes_it_reads() {
    let reads = [
        (json!(["bytes/at", "@buf", 300]), Value::Int(300 % 251)),
        (json!(["bytes/read-uint", "@buf", 0, 2, "be"]), Value::Int(1)),
        (json!(["bytes/read-int", "@buf", 0, 1, "le"]), Value::Int(0)),
        (json!(["bytes/length", "@buf"]), Value::Int(BIG as i64)),
        (json!(["bytes/index-of", "@buf", ["bytes/slice", "@buf", 2, 4], 1]), Value::Int(2)),
        (json!(["bytes/valid-utf8", ["bytes/slice", "@buf", 0, 100]]), Value::Bool(true)),
        (json!(["bytes/to-string", ["bytes/slice", "@buf", 65, 70]]), Value::string("ABCDE".to_string())),
        (json!(["bytes/equals", "@buf", "@buf"]), Value::Bool(true)),
        (json!(["bytes/length", ["bytes/slice", "@buf", 10, 20]]), Value::Int(10)),
    ];
    for (expr, want) in reads {
        let (got, allocated) = run(expr.clone(), Value::bytes(big_buffer()));
        assert_eq!(got, want, "{expr}");
        assert!(allocated < BIG / 16, "{expr} allocated {allocated} bytes reading a {BIG}-byte value");
    }
}

#[test]
fn control_base64_text_still_reads_as_the_bytes_it_encodes() {
    let text = Value::string(orbital_core_base::codec::base64_encode(&[7, 8, 9, 10]));
    assert_eq!(run(json!(["bytes/at", "@buf", 2]), text.clone()).0, Value::Int(9));
    assert_eq!(run(json!(["bytes/read-uint", "@buf", 0, 2, "be"]), text.clone()).0, Value::Int(0x0708));
    assert_eq!(run(json!(["bytes/length", ["bytes/slice", "@buf", 1]]), text).0, Value::Int(3));
}

#[test]
fn edge_xor_answers_new_bytes_and_leaves_the_bytes_it_read() {
    let ctx = BindingContextBuilder::new().local("buf", Value::bytes(vec![1, 2, 3])).build();
    let sexpr = from_json_value(&json!(["list", ["bytes/xor", "@buf", ["bytes/from-string", "\u{1}"]], "@buf"])).unwrap();
    let got = Evaluator::new().evaluate(&sexpr, &ctx).unwrap();
    assert_eq!(got, Value::array(vec![Value::bytes(vec![0, 3, 2]), Value::bytes(vec![1, 2, 3])]));
}
