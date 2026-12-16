use orbital_core_base::json_value::{from_json_str, from_json_value};
use {orbital_core_eval::evaluator::context::BindingContextBuilder, orbital_core_eval::evaluator::Evaluator, orbital_core_base::value::Value};
use serde::Deserialize;
use serde_json::Value as Json;

#[derive(Deserialize)]
#[serde(untagged)]
enum Expected {
    Number(f64),
    Special(String),
}

#[derive(Deserialize)]
struct Case {
    expr: Json,
    expect: Option<Expected>,
    #[serde(default)]
    error: bool,
    #[serde(default)]
    null: bool,
    source: String,
}

#[test]
fn every_shared_number_vector_matches() {
    let cases: Vec<Case> =
        from_json_str(include_str!("../../../../tests/fixtures/operators/number-vectors.json")).unwrap();
    assert!(cases.iter().any(|case| case.error));
    assert!(cases
        .iter()
        .any(|case| matches!(case.expect, Some(Expected::Number(_)))));
    assert!(cases.iter().any(|case| case.null));
    for tag in ["Infinity", "-Infinity", "-0"] {
        assert!(cases
            .iter()
            .any(|case| matches!(&case.expect, Some(Expected::Special(value)) if value == tag)));
    }
    let ctx = BindingContextBuilder::new().build();
    for case in cases {
        let expression = from_json_value(&case.expr).unwrap();
        let result = Evaluator::new().evaluate(&expression, &ctx);
        if case.error {
            assert!(result.is_err(), "{}: {result:?}", case.source);
            continue;
        }
        if case.null {
            assert_eq!(result.unwrap(), Value::Null, "{}", case.source);
            continue;
        }
        let Value::Number(actual) = result.unwrap() else {
            panic!("{}: not a number", case.source)
        };
        match case.expect.unwrap() {
            Expected::Number(expected) => {
                assert_eq!(actual.to_bits(), expected.to_bits(), "{}", case.source)
            }
            Expected::Special(tag) => match tag.as_str() {
                "Infinity" => assert_eq!(actual, f64::INFINITY, "{}", case.source),
                "-Infinity" => assert_eq!(actual, f64::NEG_INFINITY, "{}", case.source),
                "-0" => assert_eq!(actual.to_bits(), (-0.0_f64).to_bits(), "{}", case.source),
                _ => panic!("invalid expected number tag: {tag}"),
            },
        }
    }
}

const ECMA_NUMBER_TEXT: [(f64, &str); 14] = [
    (1e19, "10000000000000000000"),
    (9.5e18, "9500000000000000000"),
    (1e20, "100000000000000000000"),
    (123456789012345680000.0, "123456789012345680000"),
    (12345678901234567890.0, "12345678901234567000"),
    (1e-6, "0.000001"),
    (1.5e-6, "0.0000015"),
    (1e21, "1e+21"),
    (1e-7, "1e-7"),
    (1e18, "1000000000000000000"),
    (0.0001, "0.0001"),
    (-0.0, "0"),
    (9007199254740993.0, "9007199254740992"),
    (-2.5e-10, "-2.5e-10"),
];

fn eval_text(expr: Json) -> String {
    let ctx = BindingContextBuilder::new().build();
    match Evaluator::new().evaluate(&from_json_value(&expr).unwrap(), &ctx) {
        Ok(Value::String(s)) => s.into_inner(),
        other => panic!("{expr}: {other:?}"),
    }
}

fn ecma_cases() -> Vec<(Json, &'static str)> {
    let mut cases: Vec<(Json, &str)> = ECMA_NUMBER_TEXT.iter().map(|(n, want)| (serde_json::json!(n), *want)).collect();
    cases.push((serde_json::json!(["+", 0.1, 0.2]), "0.30000000000000004"));
    cases
}

#[test]
fn a_number_becomes_text_as_ecmascript_number_to_string() {
    for (number, want) in ecma_cases() {
        assert_eq!(eval_text(serde_json::json!(["str/concat", "", number])), want, "str/concat {number}");
    }
}

#[test]
fn control_str_concat_refuses_an_object_rather_than_stringifying_it() {
    let ctx = BindingContextBuilder::new().build();
    let expr = serde_json::json!(["str/concat", "", {"n": 1e19}]);
    let result = Evaluator::new().evaluate(&from_json_value(&expr).unwrap(), &ctx);
    assert!(
        matches!(result, Err(orbital_core_base::error::OrbitalError::Eval(orbital_core_base::error::EvalError::TypeMismatch { .. }))),
        "{result:?}"
    );
}

#[test]
fn json_stringify_writes_a_number_as_ecmascript_number_to_string() {
    for (number, want) in ecma_cases() {
        assert_eq!(eval_text(serde_json::json!(["json/stringify", number])), want, "json/stringify {number}");
        assert_eq!(
            eval_text(serde_json::json!(["json/stringify", {"n": number}])),
            format!("{{\"n\":{want}}}"),
            "json/stringify object {number}"
        );
    }
}

#[test]
fn control_a_non_finite_number_stringifies_as_json_null() {
    let ctx = BindingContextBuilder::new().build();
    let inf = serde_json::json!(["str/to-number", "Infinity"]);
    for expr in [inf.clone(), serde_json::json!(["-", inf, inf])] {
        let stringified = serde_json::json!(["json/stringify", {"n": expr}]);
        let result = Evaluator::new().evaluate(&from_json_value(&stringified).unwrap(), &ctx);
        assert_eq!(result.unwrap(), Value::string("{\"n\":null}"));
    }
}

fn eval_bool(expr: Json) -> bool {
    let ctx = BindingContextBuilder::new().build();
    match Evaluator::new().evaluate(&from_json_value(&expr).unwrap(), &ctx) {
        Ok(Value::Bool(b)) => b,
        other => panic!("{expr}: {other:?}"),
    }
}

#[test]
fn number_equality_is_exact_ieee() {
    assert!(!eval_bool(serde_json::json!(["==", 1e-20, 0])));
    assert!(eval_bool(serde_json::json!(["!=", 1e-20, 0])));
    assert!(!eval_bool(serde_json::json!(["==", ["+", 0.1, 0.2], 0.3])));
    assert!(!eval_bool(serde_json::json!(["==", 1.0000000000000002, 1])));
    assert!(!eval_bool(serde_json::json!(["object/equals", {"n": 1e-20}, {"n": 0}])));
    let inf = serde_json::json!(["str/to-number", "Infinity"]);
    let nan = serde_json::json!(["-", inf, inf]);
    assert!(!eval_bool(serde_json::json!(["==", nan, nan])));
    assert!(eval_bool(serde_json::json!(["!=", nan, nan])));
    assert!(!eval_bool(serde_json::json!(["==", nan, 0])));
    assert!(!eval_bool(serde_json::json!(["object/equals", {"n": nan}, {"n": nan}])));
}

#[test]
fn control_equal_numbers_stay_equal_and_ordering_is_unchanged() {
    assert!(eval_bool(serde_json::json!(["==", 0.1, 0.1])));
    assert!(eval_bool(serde_json::json!(["==", 1, 1.0])));
    assert!(eval_bool(serde_json::json!(["==", 0, -0.0])));
    assert!(!eval_bool(serde_json::json!(["!=", 0.1, 0.1])));
    assert!(eval_bool(serde_json::json!(["==", ["*", 3, 0.5], 1.5])));
    assert!(eval_bool(serde_json::json!(["object/equals", {"n": 0.1}, {"n": 0.1}])));
    assert!(eval_bool(serde_json::json!([">", 1e-20, 0])));
    assert!(eval_bool(serde_json::json!(["<=", 0, 1e-20])));
    let inf = serde_json::json!(["str/to-number", "Infinity"]);
    assert!(eval_bool(serde_json::json!(["==", inf, inf])));
    assert!(!eval_bool(serde_json::json!(["!=", inf, inf])));
    assert!(!eval_bool(serde_json::json!(["!=", 0, -0.0])));
    assert!(eval_bool(serde_json::json!(["array/includes", [0.1, 0.5], 0.5])));
}

fn eval_any(expr: Json) -> Value {
    let ctx = BindingContextBuilder::new().build();
    Evaluator::new().evaluate(&from_json_value(&expr).unwrap(), &ctx).unwrap()
}

#[test]
fn nan_results_answer_null_and_infinities_stay() {
    for expr in [
        serde_json::json!(["math/sqrt", -1]),
        serde_json::json!(["math/ln", -1]),
        serde_json::json!(["math/log10", -1]),
        serde_json::json!(["math/asin", 2]),
        serde_json::json!(["math/acos", 2]),
        serde_json::json!(["math/pow", -8, 0.5]),
        serde_json::json!(["str/to-number", "n/a"]),
    ] {
        assert_eq!(eval_any(expr.clone()), Value::Null, "{expr}");
    }
    assert_eq!(eval_any(serde_json::json!(["math/sqrt", 16])), Value::Number(4.0));
    assert_eq!(eval_any(serde_json::json!(["math/pow", 2, 8])), Value::Number(256.0));
    assert_eq!(eval_any(serde_json::json!(["math/asin", 1])), Value::Number(std::f64::consts::FRAC_PI_2));
    assert_eq!(eval_any(serde_json::json!(["math/ln", 0])), Value::Number(f64::NEG_INFINITY));
    assert_eq!(eval_any(serde_json::json!(["math/pow", 10, 400])), Value::Number(f64::INFINITY));
    assert_eq!(eval_any(serde_json::json!(["str/to-number", "5"])), Value::Number(5.0));
}

#[test]
fn division_and_range_failures_answer_null_with_a_good_control() {
    for expr in [
        serde_json::json!(["/", 1, 0]),
        serde_json::json!(["%", 1, 0]),
        serde_json::json!(["math/mod", 1, 0]),
        serde_json::json!(["math/randomInt", 5, 1]),
        serde_json::json!(["bit/xor", 4294967296_i64, 0]),
        serde_json::json!(["bit/shl", 1, 32]),
        serde_json::json!(["bytes/at", "aGk=", 1.5]),
        serde_json::json!(["bytes/read-uint", "EjQ=", 0, 3, "be"]),
        serde_json::json!(["bytes/write-uint", 256, 1, "be"]),
        serde_json::json!(["format/number", 1, {"decimals": 101}]),
        serde_json::json!(["format/percent", 0.5, 101]),
        serde_json::json!(["format/currency", 1, "XYZ"]),
        serde_json::json!(["format/bytes", -1]),
        serde_json::json!(["prob/histogram", [1, 2], 0]),
        serde_json::json!(["prob/percentile", [1, 2], 101]),
        serde_json::json!(["prob/credible-interval", [1, 2], 2]),
    ] {
        assert_eq!(eval_any(expr.clone()), Value::Null, "{expr}");
    }
    assert_eq!(eval_any(serde_json::json!(["/", 6, 3])), Value::Number(2.0));
    assert_eq!(eval_any(serde_json::json!(["%", 7, 3])), Value::Number(1.0));
    assert_eq!(eval_any(serde_json::json!(["bit/xor", 1, 3])), Value::Number(2.0));
    assert_eq!(eval_any(serde_json::json!(["bit/shl", 1, 3])), Value::Number(8.0));
    assert_eq!(eval_any(serde_json::json!(["bytes/at", "aGk=", 1])), Value::Number(105.0));
    assert_eq!(eval_any(serde_json::json!(["bytes/read-uint", "EjQ=", 0, 2, "be"])), Value::Number(4660.0));
    assert_eq!(eval_any(serde_json::json!(["bytes/write-uint", 255, 1, "be"])), Value::bytes(vec![255]));
    assert_eq!(eval_any(serde_json::json!(["format/number", 1234, {"decimals": 1}])), Value::string("1,234.0"));
    assert_eq!(eval_any(serde_json::json!(["format/percent", 0.5, 1])), Value::string("50.0%"));
    assert_eq!(eval_any(serde_json::json!(["format/currency", 1, "USD"])), Value::string("$1.00"));
    assert_eq!(eval_any(serde_json::json!(["format/bytes", 2048])), Value::string("2 KB"));
    assert_eq!(eval_any(serde_json::json!(["prob/percentile", [1, 3], 50])), Value::Number(2.0));
    assert!(matches!(eval_any(serde_json::json!(["prob/histogram", [1, 2], 2])), Value::Object(_)));
    assert!(matches!(eval_any(serde_json::json!(["prob/credible-interval", [1, 2, 3], 0.5])), Value::Array(_)));
}

fn eval_err(expr: Json) -> bool {
    let ctx = BindingContextBuilder::new().build();
    Evaluator::new().evaluate(&from_json_value(&expr).unwrap(), &ctx).is_err()
}

fn eval_ints(expr: Json, ints: &[(&str, i64)]) -> Result<Value, orbital_core_base::error::OrbitalError> {
    let mut builder = BindingContextBuilder::new();
    for (name, value) in ints {
        builder = builder.local(*name, Value::Int(*value));
    }
    Evaluator::new().evaluate(&from_json_value(&expr).unwrap(), &builder.build())
}

fn is_int(v: &Value, want: i64) -> bool {
    matches!(v, Value::Int(i) if *i == want)
}

fn is_number(v: &Value, want: f64) -> bool {
    matches!(v, Value::Number(n) if n.to_bits() == want.to_bits())
}

#[test]
fn arithmetic_stays_int_only_when_every_operand_is_int() {
    let ints = [("a", 7), ("b", 2), ("c", 3)];
    let int = |expr: Json| eval_ints(expr, &ints).unwrap();
    assert!(is_int(&int(serde_json::json!(["+", "@a", "@b"])), 9));
    assert!(is_int(&int(serde_json::json!(["+", "@a", "@b", "@c"])), 12));
    assert!(is_int(&int(serde_json::json!(["*", "@b", "@c"])), 6));
    assert!(is_int(&int(serde_json::json!(["-", "@a", "@b"])), 5));
    assert!(is_int(&int(serde_json::json!(["-", "@a"])), -7));
    assert!(is_int(&int(serde_json::json!(["%", "@a", "@b"])), 1));
    assert!(is_int(&int(serde_json::json!(["+", 1, 2])), 3), "a whole-number literal is an int (P-074)");
}

#[test]
fn control_a_float_operand_makes_the_result_a_number() {
    assert!(is_number(&eval_any(serde_json::json!(["+", 1, 2.5])), 3.5));
    assert!(is_number(&eval_any(serde_json::json!(["+", 1, 2, 0.5])), 3.5));
    assert!(is_number(&eval_any(serde_json::json!(["*", 2, 1.5])), 3.0));
    assert!(is_number(&eval_any(serde_json::json!(["-", 5, 0.5])), 4.5));
    assert!(is_number(&eval_any(serde_json::json!(["-", 2.5])), -2.5));
    assert!(is_number(&eval_any(serde_json::json!(["%", 7, 2.5])), 2.0));
}

#[test]
fn arithmetic_and_extremes_take_at_least_two_operands() {
    for head in ["+", "*", "math/max", "math/min"] {
        assert!(eval_err(serde_json::json!([head])), "{head}");
    }
}

#[test]
fn division_answers_a_number_even_for_whole_int_operands() {
    assert!(is_number(&eval_any(serde_json::json!(["/", 6, 3])), 2.0));
    assert!(is_number(&eval_any(serde_json::json!(["/", 7, 2])), 3.5));
}

#[test]
fn checked_int_overflow_is_an_error_for_add_sub_and_mul() {
    let ints = [("max", i64::MAX), ("min", i64::MIN), ("one", 1), ("two", 2)];
    assert!(eval_ints(serde_json::json!(["+", "@max", "@one"]), &ints).is_err());
    assert!(eval_ints(serde_json::json!(["-", "@min", "@one"]), &ints).is_err());
    assert!(eval_ints(serde_json::json!(["*", "@max", "@two"]), &ints).is_err());
}

#[test]
fn control_int_results_at_the_limit_and_float_operands_avoid_the_overflow_error() {
    let ints = [("max", i64::MAX), ("min", i64::MIN), ("zero", 0), ("one", 1)];
    let int = |expr: Json| eval_ints(expr, &ints).unwrap();
    assert!(is_int(&int(serde_json::json!(["+", "@max", "@zero"])), i64::MAX));
    assert!(is_int(&int(serde_json::json!(["-", "@min", "@zero"])), i64::MIN));
    assert!(is_int(&int(serde_json::json!(["*", "@max", "@one"])), i64::MAX));
    assert!(is_number(&int(serde_json::json!(["+", "@max", 0.5])), i64::MAX as f64 + 0.5));
    assert!(is_number(&int(serde_json::json!(["*", "@max", 2.5])), i64::MAX as f64 * 2.5));
    assert!(eval_ints(serde_json::json!(["+", "@max", 1]), &ints).is_err(), "an int literal keeps the sum int, so it overflows");
}

#[test]
fn math_max_and_min_answer_int_only_when_every_operand_is_int() {
    let ints = [("a", 1), ("b", 5), ("c", 3)];
    let int = |expr: Json| eval_ints(expr, &ints).unwrap();
    assert!(is_int(&int(serde_json::json!(["math/max", "@a", "@b", "@c"])), 5));
    assert!(is_int(&int(serde_json::json!(["math/min", "@b", "@a", "@c"])), 1));
    assert!(is_number(&int(serde_json::json!(["math/max", "@b", 2.5])), 5.0));
    assert!(is_number(&int(serde_json::json!(["math/min", "@b", 2.5])), 2.5));
}


#[test]
fn math_max_and_min_skip_nan_and_answer_null_when_only_nan_or_infinity_remain() {
    let inf = serde_json::json!(["str/to-number", "Infinity"]);
    let nan = serde_json::json!(["-", inf, inf]);
    assert!(is_number(&eval_any(serde_json::json!(["math/max", nan, 3])), 3.0));
    assert!(is_number(&eval_any(serde_json::json!(["math/min", 3, nan, 7])), 3.0));
    assert_eq!(eval_any(serde_json::json!(["math/max", nan, nan])), Value::Null);
    assert_eq!(eval_any(serde_json::json!(["math/max", inf, 3])), Value::Null);
    assert_eq!(eval_any(serde_json::json!(["math/min", ["-", inf], 3])), Value::Null);
}

#[test]
fn control_math_max_with_a_finite_winner_is_not_null() {
    let inf = serde_json::json!(["str/to-number", "Infinity"]);
    assert!(is_number(&eval_any(serde_json::json!(["math/min", inf, 3])), 3.0));
    assert!(is_number(&eval_any(serde_json::json!(["math/max", ["-", inf], 3])), 3.0));
}

#[test]
fn math_clamp_stays_int_when_all_operands_are_int_and_bounds_are_inclusive() {
    let ints = [("lo", 1), ("hi", 3), ("v0", 0), ("v1", 1), ("v2", 2), ("v3", 3), ("v5", 5)];
    let int = |expr: Json| eval_ints(expr, &ints).unwrap();
    for (value, want) in [("@v5", 3), ("@v0", 1), ("@v2", 2), ("@v1", 1), ("@v3", 3)] {
        assert!(is_int(&int(serde_json::json!(["math/clamp", value, "@lo", "@hi"])), want), "{value}");
    }
}

#[test]
fn control_math_clamp_with_a_float_operand_answers_a_number() {
    assert!(is_number(&eval_any(serde_json::json!(["math/clamp", 5, 1, 2.5])), 2.5));
    assert!(is_number(&eval_any(serde_json::json!(["math/clamp", 0.5, 1, 3])), 1.0));
    assert!(is_number(&eval_any(serde_json::json!(["math/clamp", 2, 1, 3.5])), 2.0));
}

#[test]
fn math_sqrt_and_pow_answer_numbers_and_null_only_on_nan() {
    assert_eq!(eval_any(serde_json::json!(["math/sqrt", -0.5])), Value::Null);
    assert!(is_number(&eval_any(serde_json::json!(["math/sqrt", 0])), 0.0));
    assert!(is_number(&eval_any(serde_json::json!(["math/pow", -8, 2])), 64.0));
    assert!(is_number(&eval_any(serde_json::json!(["math/pow", 2, 3])), 8.0));
}

#[test]
fn equality_and_ordering_compare_int_and_float_by_value() {
    assert!(eval_bool(serde_json::json!(["==", 1, 1.0])));
    assert!(eval_bool(serde_json::json!(["<", 1, 1.5])));
    assert!(eval_bool(serde_json::json!([">", 2, 1.5])));
    assert!(eval_bool(serde_json::json!(["<=", 1, 1.0])));
    assert!(eval_bool(serde_json::json!([">=", 1.0, 1])));
    assert!(eval_bool(serde_json::json!(["==", "a", "a"])));
}

#[test]
fn control_unequal_and_unordered_values_answer_false() {
    assert!(!eval_bool(serde_json::json!(["==", 1, 1.5])));
    assert!(!eval_bool(serde_json::json!(["<", 1.5, 1])));
    assert!(!eval_bool(serde_json::json!([">", 1, 1.0])));
    assert!(!eval_bool(serde_json::json!(["==", "a", "b"])));
    assert!(!eval_bool(serde_json::json!(["==", "a", 1])));
}

#[test]
fn int_and_float_order_is_exact_beyond_two_to_the_53() {
    let ints = [("big", 9007199254740993), ("max", i64::MAX)];
    let truth = |expr: Json| eval_ints(expr, &ints).unwrap() == Value::Bool(true);
    assert!(truth(serde_json::json!([">", "@big", 9007199254740992.0])));
    assert!(!truth(serde_json::json!(["==", "@big", 9007199254740992.0])));
    assert!(!truth(serde_json::json!(["<", "@big", 9007199254740992.0])));
    assert!(truth(serde_json::json!(["<", 9007199254740992.0, "@big"])));
    assert!(truth(serde_json::json!(["<", "@max", 9223372036854775808.0])));
}

#[test]
fn control_int_and_float_equal_at_two_to_the_53() {
    let ints = [("edge", 9007199254740992)];
    let truth = |expr: Json| eval_ints(expr, &ints).unwrap() == Value::Bool(true);
    assert!(truth(serde_json::json!(["==", "@edge", 9007199254740992.0])));
    assert!(truth(serde_json::json!([">=", "@edge", 9007199254740992.0])));
    assert!(!truth(serde_json::json!([">", "@edge", 9007199254740992.0])));
}

#[test]
fn ordering_a_string_against_a_number_is_an_error() {
    assert!(eval_err(serde_json::json!(["<", "a", 1])));
    assert!(eval_err(serde_json::json!([">", 1, "a"])));
    assert!(eval_err(serde_json::json!(["<=", "1", 1.5])));
}

#[test]
fn control_ordering_two_strings_is_not_an_error() {
    assert!(eval_bool(serde_json::json!(["<", "a", "b"])));
    assert!(!eval_bool(serde_json::json!([">=", "a", "b"])));
}
