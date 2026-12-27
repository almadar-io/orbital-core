use orbital_core_base::json_value::{from_json_str, from_json_value};
use super::*;
use orbital_core_base::value::ValueMap;

fn eval(json: &str) -> Value {
    let expr: SExpression = from_json_str(json).unwrap();
    let evaluator = Evaluator::new();
    let ctx = BindingContext::new();
    evaluator.evaluate(&expr, &ctx).unwrap()
}

/// A context under a kernel-like sealed boundary: every call draws a fresh 32-byte seed, as the kernel does.
fn sealed_ctx() -> BindingContext {
    use crate::evaluator::context::SealedOutputs;
    let calls = std::sync::atomic::AtomicU64::new(0);
    let mut ctx = BindingContext::new();
    ctx.set_sealed_outputs(SealedOutputs::new(move |_, _, compute| {
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(compute(orbital_core_base::codec::sha256(&n.to_le_bytes())))
    }));
    ctx
}

/// A context whose sealed boundary always hands over the same seed, so a draw is replayable.
fn fixed_seed_ctx(byte: u8) -> BindingContext {
    use crate::evaluator::context::SealedOutputs;
    let mut ctx = BindingContext::new();
    ctx.set_sealed_outputs(SealedOutputs::new(move |_, _, compute| Ok(compute([byte; 32]))));
    ctx
}

fn eval_sealed(json: &str) -> Value {
    eval_with_ctx(json, &sealed_ctx())
}

fn eval_err(json: &str) -> String {
    let expr: SExpression = from_json_str(json).unwrap();
    Evaluator::new()
        .evaluate(&expr, &BindingContext::new())
        .unwrap_err()
        .to_string()
}

/// A payload key that is not a `\w` word (a header such as `x-goog-resource-state`) is addressed by the same
/// `@payload.<path>` binding as in the JS runtime, in a guard and as an operator argument.
#[test]
fn a_hyphenated_payload_key_is_addressable_by_a_binding() {
    let payload: Value =
        from_json_str(r#"{ "headers": { "x-goog-resource-state": "sync" } }"#).unwrap();
    let ctx = crate::evaluator::context::BindingContextBuilder::new()
        .payload(payload)
        .build();
    assert_eq!(
        eval_with_ctx(
            r#"["=", "@payload.headers.x-goog-resource-state", "sync"]"#,
            &ctx
        ),
        Value::Bool(true)
    );
    assert_eq!(
        eval_with_ctx(
            r#"["=", "@payload.headers.x-goog-resource-state", "exists"]"#,
            &ctx
        ),
        Value::Bool(false)
    );
    assert_eq!(
        eval_with_ctx(
            r#"["str/concat", "@payload.headers.x-goog-resource-state", "!"]"#,
            &ctx
        ),
        Value::string("sync!")
    );
}

fn eval_with_ctx(json: &str, ctx: &BindingContext) -> Value {
    let expr: SExpression = from_json_str(json).unwrap();
    let evaluator = Evaluator::new();
    evaluator.evaluate(&expr, ctx).unwrap()
}

#[test]
fn random_int_with_max_below_min_answers_null_not_a_panic() {
    for call in [r#"["math/randomInt", 5, 1]"#, r#"["math/randomInt", 1, 0]"#] {
        assert_eq!(eval_sealed(call), Value::Null, "{call}");
    }
    assert!(eval_err(r#"["math/randomInt", 3, null]"#).contains("got null"));
}

#[test]
fn random_int_control_an_equal_or_wider_range_draws_inside_it() {
    assert_eq!(eval_sealed(r#"["math/randomInt", 3, 3]"#), Value::Number(3.0));
    for _ in 0..20 {
        let Value::Int(n) = eval_sealed(r#"["math/randomInt", -2, 2]"#) else {
            panic!("not an int")
        };
        assert!((-2..=2).contains(&n), "{n}");
    }
}

// ========================================================================
// Arithmetic Tests
// ========================================================================

#[test]
fn test_add() {
    assert_eq!(eval(r#"["+", 1, 2, 3]"#), Value::Number(6.0));
    assert!(eval_err(r#"["+", 10]"#).contains("Arity mismatch"), "one operand is below the declared arity");
    assert!(eval_err(r#"["+"]"#).contains("Arity mismatch"));
}

// ========================================================================
// C-SEXPR-DATA-ARRAY-CONTRACT — pinned. An array whose head is NOT a
// registered operator is DATA: elements evaluate verbatim (recursively),
// the array shape survives. A registered head is a CALL. Both paths (this
// evaluator and @almadar/evaluator's UNKNOWN_OPERATOR sentinel fallback)
// share this contract; these tests keep it from regressing silently.
// ========================================================================

#[test]
fn data_array_contract_unregistered_head_is_data() {
    let v = eval(r#"["static", "walk"]"#);
    match v {
        Value::Array(items) => {
            assert_eq!(items.len(), 2, "data array keeps its shape");
            assert_eq!(items.view().get(0).unwrap().into_owned(), Value::string("static"));
            assert_eq!(items.view().get(1).unwrap().into_owned(), Value::string("walk"));
        }
        other => panic!("unregistered head must yield a data array, got {other:?}"),
    }
}

#[test]
fn data_array_contract_nested_calls_still_evaluate() {
    // Elements of a data array that ARE call forms evaluate in place.
    let v = eval(r#"["frames", ["+", 1, 2]]"#);
    match v {
        Value::Array(items) => {
            assert_eq!(items.view().get(0).unwrap().into_owned(), Value::string("frames"));
            assert_eq!(items.view().get(1).unwrap().into_owned(), Value::Number(3.0));
        }
        other => panic!("expected data array with evaluated element, got {other:?}"),
    }
}

#[test]
fn test_subtract() {
    assert_eq!(eval(r#"["-", 10, 3]"#), Value::Number(7.0));
    assert!(eval_err(r#"["-", 10, 3, 2]"#).contains("Arity mismatch"), "`-` takes one or two operands");
    assert_eq!(eval(r#"["-", 5]"#), Value::Number(-5.0)); // Unary negation
}

#[test]
fn test_multiply() {
    assert_eq!(eval(r#"["*", 2, 3, 4]"#), Value::Number(24.0));
    assert!(eval_err(r#"["*"]"#).contains("Arity mismatch"));
}

#[test]
fn test_divide() {
    assert_eq!(eval(r#"["/", 10, 2]"#), Value::Number(5.0));
}

#[test]
fn test_modulo() {
    assert_eq!(eval(r#"["%", 10, 3]"#), Value::Number(1.0));
}

// ========================================================================
// Comparison Tests
// ========================================================================

#[test]
fn test_equality() {
    assert_eq!(eval(r#"["=", 5, 5]"#), Value::Bool(true));
    assert_eq!(eval(r#"["=", 5, 6]"#), Value::Bool(false));
    assert_eq!(eval(r#"["=", "hello", "hello"]"#), Value::Bool(true));
    // Equality is structural: different kinds are unequal, never coerced and never an error (the validator refuses the pair statically).
    assert_eq!(eval(r#"["=", 1, "1"]"#), Value::Bool(false));
    assert_eq!(eval(r#"["!=", 1, "1"]"#), Value::Bool(true));
    assert_eq!(eval(r#"["=", 1, null]"#), Value::Bool(false));
}

#[test]
fn a_list_is_equal_to_the_empty_list_only_when_it_is_empty() {
    assert_eq!(
        eval(r#"["!=", ["list", 1, 2], ["list"]]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["=", ["list", 1, 2], ["list"]]"#),
        Value::Bool(false)
    );
    assert_eq!(
        eval(r#"["=", ["list"], ["list", "a"]]"#),
        Value::Bool(false)
    );
    assert_eq!(eval(r#"["=", ["list"], ["list"]]"#), Value::Bool(true));
    assert_eq!(
        eval(r#"["!=", ["list", 1, 2], ["list", 1, 2]]"#),
        Value::Bool(false)
    );
}

#[test]
fn control_lists_of_other_lengths_compare_as_before() {
    assert_eq!(
        eval(r#"["=", ["list", 1, 2], ["list", 3]]"#),
        Value::Bool(false)
    );
    assert_eq!(
        eval(r#"["=", ["list", 1, 2], ["list", 1, 2]]"#),
        Value::Bool(true)
    );
}

#[test]
fn test_inequality() {
    assert_eq!(eval(r#"["!=", 5, 6]"#), Value::Bool(true));
    assert_eq!(eval(r#"["!=", 5, 5]"#), Value::Bool(false));
    assert_eq!(eval(r#"["!=", "", ""]"#), Value::Bool(false));
}

#[test]
fn test_less_than() {
    assert_eq!(eval(r#"["<", 3, 5]"#), Value::Bool(true));
    assert_eq!(eval(r#"["<", 5, 3]"#), Value::Bool(false));
    assert_eq!(eval(r#"["<", 5, 5]"#), Value::Bool(false));
}

#[test]
fn test_greater_than() {
    assert_eq!(eval(r#"[">", 5, 3]"#), Value::Bool(true));
    assert_eq!(eval(r#"[">", 3, 5]"#), Value::Bool(false));
}

#[test]
fn test_less_than_or_equal() {
    assert_eq!(eval(r#"["<=", 3, 5]"#), Value::Bool(true));
    assert_eq!(eval(r#"["<=", 5, 5]"#), Value::Bool(true));
    assert_eq!(eval(r#"["<=", 6, 5]"#), Value::Bool(false));
}

#[test]
fn test_greater_than_or_equal() {
    assert_eq!(eval(r#"[">=", 5, 3]"#), Value::Bool(true));
    assert_eq!(eval(r#"[">=", 5, 5]"#), Value::Bool(true));
    assert_eq!(eval(r#"[">=", 4, 5]"#), Value::Bool(false));
}

// ========================================================================
// Logic Tests
// ========================================================================

#[test]
fn test_and() {
    assert_eq!(eval(r#"["and", true, true]"#), Value::Bool(true));
    assert_eq!(eval(r#"["and", true, false]"#), Value::Bool(false));
    assert_eq!(eval(r#"["and", true, true, true]"#), Value::Bool(true));
    assert!(eval_err(r#"["and"]"#).contains("Arity mismatch"), "and takes at least two operands");
}

#[test]
fn test_or() {
    assert_eq!(eval(r#"["or", false, true]"#), Value::Bool(true));
    assert_eq!(eval(r#"["or", false, false]"#), Value::Bool(false));
    assert!(eval_err(r#"["or"]"#).contains("Arity mismatch"), "or takes at least two operands");
}

// Twin of almadar-evaluator/__tests__/lisp-audit-parity.test.ts (R-OR-AND-RETURN-BOOLEAN).
#[test]
fn test_and_or_take_and_return_booleans() {
    assert_eq!(eval(r#"["and", true, true, false]"#), Value::Bool(false));
    assert_eq!(eval(r#"["and", true, true]"#), Value::Bool(true));
    assert_eq!(eval(r#"["or", false, false, true]"#), Value::Bool(true));
    assert_eq!(eval(r#"["or", false, false]"#), Value::Bool(false));
    for expr in [r#"["or", 0, 42]"#, r#"["and", "y", "x"]"#, r#"["or", false, null]"#] {
        assert!(eval_err(expr).contains("expected boolean"), "{expr}");
    }
}

#[test]
fn test_and_or_operands_share_one_type() {
    for expr in [r#"["or", false, 42]"#, r#"["and", true, "x"]"#] {
        let err = eval_err(expr);
        assert!(err.contains("Type mismatch"), "{expr}: {err}");
    }
    assert_eq!(eval(r#"["or", false, true]"#), Value::Bool(true));
}

#[test]
fn test_and_or_short_circuit() {
    assert_eq!(eval(r#"["or", true, ["no/such-op"]]"#), Value::Bool(true));
    assert_eq!(eval(r#"["and", false, ["no/such-op"]]"#), Value::Bool(false));
}

#[test]
fn test_not() {
    assert_eq!(eval(r#"["not", true]"#), Value::Bool(false));
    assert_eq!(eval(r#"["not", false]"#), Value::Bool(true));
    // `not` takes a boolean: a number is not coerced.
    let err = eval_err(r#"["not", 0]"#);
    assert_eq!(
        err,
        "Evaluation error: Type mismatch: expected boolean, got int"
    );
}

#[test]
fn test_if() {
    assert_eq!(eval(r#"["if", true, "yes", "no"]"#), Value::string("yes"));
    assert_eq!(eval(r#"["if", false, "yes", "no"]"#), Value::string("no"));
    assert!(eval_err(r#"["if", false, "yes"]"#).contains("Arity mismatch"), "if declares an else; `when` is the one-branch form");
}

// ========================================================================
// Array Tests
// ========================================================================

#[test]
fn test_count() {
    assert_eq!(eval(r#"["array/count", [1, 2, 3]]"#), Value::Number(3.0));
    assert_eq!(
        eval_err(r#"["array/count", "hello"]"#),
        "Evaluation error: Type mismatch: expected array, got string"
    );
}

#[test]
fn test_first_last() {
    assert_eq!(eval(r#"["array/first", [1, 2, 3]]"#), Value::Number(1.0));
    assert_eq!(eval(r#"["array/last", [1, 2, 3]]"#), Value::Number(3.0));
    assert_eq!(eval(r#"["array/first", []]"#), Value::Null);
}

#[test]
fn test_nth() {
    assert_eq!(
        eval(r#"["array/nth", [10, 20, 30], 1]"#),
        Value::Number(20.0)
    );
    assert_eq!(eval(r#"["array/nth", [10, 20, 30], 5]"#), Value::Null);
}

#[test]
fn test_includes() {
    assert_eq!(
        eval(r#"["array/includes", [1, 2, 3], 2]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["array/includes", [1, 2, 3], 5]"#),
        Value::Bool(false)
    );
    assert_eq!(
        eval_err(r#"["array/includes", "hello", "ell"]"#),
        "Evaluation error: Type mismatch: expected array, got string"
    );
}

// ========================================================================
// String Tests
// ========================================================================

#[test]
fn test_concat() {
    assert_eq!(
        eval(r#"["str/concat", "hello", " ", "world"]"#),
        Value::string("hello world")
    );
}

// R-EVAL-CONCAT-PATH-DIVERGENCE conformance pins (Rust side; mirrored in
// packages/almadar-evaluator/__tests__/SExpressionEvaluator.test.ts).

#[test]
fn concat_conformance_str_concat_joins_mixed_args() {
    assert_eq!(
        eval(r#"["str/concat", "x=", "1", " y=", "2"]"#),
        Value::string("x=1 y=2")
    );
}

#[test]
fn concat_conformance_array_concat_concatenates_arrays() {
    assert_eq!(
        eval(r#"["array/concat", [1, 2], [3, 4]]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0),
            Value::Number(4.0),
        ])
    );
}

#[test]
fn concat_conformance_bare_concat_errors() {
    // Bare "concat" was removed as an alias — ambiguous between
    // str/concat and array/concat — it must error, not silently succeed.
    let result = eval_expr(
        &from_json_str(r#"["concat", "a", "b"]"#).unwrap(),
        &BindingContext::default(),
    );
    assert!(result.is_err(), "bare concat must not evaluate");
}

#[test]
fn test_upper_lower() {
    assert_eq!(eval(r#"["str/upper", "hello"]"#), Value::string("HELLO"));
    assert_eq!(eval(r#"["str/lower", "HELLO"]"#), Value::string("hello"));
}

#[test]
fn as_call_key_is_the_identity_on_a_non_empty_string() {
    assert_eq!(
        eval(r#"["as", "search", "CallKey"]"#),
        Value::string("search")
    );
}

#[test]
fn exec_eval_12_as_a_width_answers_the_value_in_range_and_null_outside_it() {
    assert_eq!(eval(r#"["as", 255, "u8"]"#), Value::Int(255));
    assert_eq!(eval(r#"["as", 256, "u8"]"#), Value::Null);
    assert_eq!(eval(r#"["as", -1, "u8"]"#), Value::Null);
    assert_eq!(eval(r#"["as", -128, "i8"]"#), Value::Int(-128));
    assert_eq!(eval(r#"["as", 1.5, "i32"]"#), Value::Null, "control: a fraction is no integer width");
    assert_eq!(eval(r#"["as", 0.5, "f32"]"#), Value::Number(0.5));
    assert_eq!(eval(r#"["as", 1e39, "f32"]"#), Value::Null);
}

#[test]
fn as_int_and_float_narrow_like_any_declared_type() {
    assert_eq!(eval(r#"["as", 3, "int"]"#), Value::Int(3));
    assert_eq!(eval(r#"["as", 3.5, "int"]"#), Value::Null);
    assert_eq!(eval(r#"["as", 3.5, "float"]"#), Value::Number(3.5));
    assert_eq!(eval(r#"["as", "3", "int"]"#), Value::Null, "control: text is no int");
}

#[test]
fn as_call_key_rejects_an_empty_string_a_non_string_and_an_unknown_target() {
    assert!(eval_err(r#"["as", "", "CallKey"]"#).contains("empty"));
    assert!(eval_err(r#"["as", 7, "CallKey"]"#).contains("string"));
    assert!(eval_err(r#"["as", "k", "Nope"]"#).contains("unknown target"));
    assert!(
        eval_err(r#"["as", "k"]"#).contains("as"),
        "control: arity is two"
    );
}

#[test]
fn an_empty_string_is_a_present_value_and_not_null() {
    assert_eq!(eval(r#"["=", "", null]"#), Value::Bool(false));
    assert_eq!(eval(r#"["=", null, ""]"#), Value::Bool(false));
    assert_eq!(eval(r#"["!=", "", null]"#), Value::Bool(true));
    assert_eq!(
        eval(r#"["=", null, null]"#),
        Value::Bool(true),
        "control: null is null"
    );
    assert_eq!(
        eval(r#"["=", "", ""]"#),
        Value::Bool(true),
        "control: an empty string is itself"
    );
    assert_eq!(
        eval(r#"["array/includes", ["a"], null]"#),
        Value::Bool(false)
    );
    assert_eq!(
        eval(r#"["validate/required", ""]"#),
        Value::Bool(false),
        "the one empty-or-absent test"
    );
    assert_eq!(eval(r#"["validate/required", null]"#), Value::Bool(false));
}

#[test]
fn the_semantic_validators_read_the_one_pattern_table() {
    let yes = |op: &str, v: &str| eval(&format!(r#"["{op}", "{v}"]"#)) == Value::Bool(true);
    assert!(yes("validate/url", "http://x.y"), "a short host is a URL");
    assert!(yes("validate/url", "https://example.com/a?b=1"));
    assert!(
        !yes("validate/url", "ftp://example.com"),
        "control: only http and https"
    );
    assert!(
        !yes("validate/url", "http://a b.com"),
        "control: no whitespace"
    );
    assert!(yes("validate/email", "ann@example.com"));
    assert!(
        !yes("validate/email", "ann@localhost"),
        "control: the domain needs a dot"
    );
    assert!(!yes("validate/email", "a@b@c.com"), "control: one at sign");
    assert!(yes("validate/phone", "+1 (555) 123-4567"));
    assert!(
        !yes("validate/phone", "12345"),
        "control: seven characters at least"
    );
    assert!(yes("validate/uuid", "550E8400-e29b-41d4-a716-446655440000"));
    assert!(
        !yes("validate/uuid", "550e8400e29b41d4a716446655440000"),
        "control: dashes are part of it"
    );
    assert_eq!(
        crate::evaluator::operators::system::semantic_string_value_valid(
            "image",
            "https://picsum.photos/seed/a/400/400"
        )
        .unwrap(),
        true
    );
    assert_eq!(
        crate::evaluator::operators::system::semantic_string_value_valid("image", "Cover Image")
            .unwrap(),
        false,
        "control: the entity-default check reads the same table"
    );
}

// json/parse conformance pins (mirrors
// packages/almadar-evaluator/__tests__/json.test.ts): invalid JSON or
// non-string input is Null, never an error — guards branch on null.

#[test]
fn json_parse_object_array_scalar_nested() {
    let mut obj = ValueMap::default();
    obj.insert("a".into(), Value::Number(1.0));
    obj.insert("b".into(), Value::string("x"));
    assert_eq!(
        eval(r#"["json/parse", "{\"a\": 1, \"b\": \"x\"}", "Row"]"#),
        Value::object(obj)
    );

    assert_eq!(
        eval(r#"["json/parse", "[1, 2, 3]", "Row"]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0),
        ])
    );

    assert_eq!(eval(r#"["json/parse", "42", "Row"]"#), Value::Number(42.0));
    assert_eq!(
        eval(r#"["json/parse", "\"hello\"", "Row"]"#),
        Value::string("hello")
    );
    assert_eq!(eval(r#"["json/parse", "true", "Row"]"#), Value::Bool(true));
    assert_eq!(eval(r#"["json/parse", "null", "Row"]"#), Value::Null);

    let tags = Value::array(vec![
        Value::String(("a".to_string()).into()),
        Value::String(("b".to_string()).into()),
    ]);
    let mut row = ValueMap::default();
    row.insert("id".into(), Value::Number(1.0));
    row.insert("tags".into(), tags);
    let mut rows = ValueMap::default();
    rows.insert(
        "rows".into(),
        Value::array(vec![Value::Object(row.into())]),
    );
    assert_eq!(
        eval(r#"["json/parse", "{\"rows\": [{\"id\": 1, \"tags\": [\"a\", \"b\"]}]}", "Row"]"#),
        Value::object(rows)
    );
}

#[test]
fn json_parse_invalid_text_is_null_a_non_string_input_null_included_is_a_type_error() {
    assert_eq!(eval(r#"["json/parse", "{not json", "Row"]"#), Value::Null);
    assert_eq!(eval(r#"["json/parse", "", "Row"]"#), Value::Null);
    assert_eq!(
        eval_err(r#"["json/parse", null, "Row"]"#),
        "Evaluation error: Type mismatch: expected string, got null"
    );
    assert!(eval_err(r#"["json/parse", "{}", null]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["as", 1, ["list"]]"#).contains("expected a type name (string literal)"));
    assert_eq!(
        eval_err(r#"["json/parse", 42, "Row"]"#),
        "Evaluation error: Type mismatch: expected string, got int"
    );
    assert_eq!(
        eval_err(r#"["json/parse", [1, 2], "Row"]"#),
        "Evaluation error: Type mismatch: expected string, got array"
    );
}

fn parse_as(text: &str, shape: serde_json::Value) -> Value {
    let shape = match shape {
        serde_json::Value::String(name) => name,
        declared => declared.to_string(),
    };
    eval(&serde_json::json!(["json/parse", text, shape]).to_string())
}

fn row_shape() -> serde_json::Value {
    serde_json::json!({ "kind": "struct", "fields": [
        { "name": "id", "fieldType": { "kind": "number" } },
        { "name": "tags", "fieldType": { "kind": "array", "inner": { "kind": "string" } } },
        { "name": "note", "fieldType": { "kind": "string" }, "required": false }
    ] })
}

#[test]
fn json_parse_value_of_its_shape_is_returned() {
    assert_eq!(parse_as("42", "number".into()), Value::Number(42.0));
    let row = parse_as(r#"{"id": 1, "tags": ["a"]}"#, row_shape());
    assert!(
        matches!(row, Value::Object(ref m) if m.get("id") == Some(&Value::Number(1.0))),
        "{row:?}"
    );
}

#[test]
fn json_parse_value_not_of_its_shape_takes_the_failure_path() {
    assert_eq!(parse_as(r#""abc""#, "number".into()), Value::Null);
    assert_eq!(
        parse_as(r#"{"tags": ["a"]}"#, row_shape()),
        Value::Null,
        "missing required field"
    );
    assert_eq!(
        parse_as(r#"[{"id": 1, "tags": []}]"#, row_shape()),
        Value::Null,
        "bare array for a record"
    );
    assert_eq!(
        parse_as(r#"{"id": 1, "tags": ["a", 2]}"#, row_shape()),
        Value::Null,
        "nested element"
    );
    let rows = serde_json::json!({ "kind": "array", "inner": row_shape() });
    assert_eq!(
        parse_as(
            r#"[{"id": 1, "tags": []}, {"id": "2", "tags": []}]"#,
            rows.clone()
        ),
        Value::Null
    );
    assert!(
        matches!(parse_as(r#"[{"id": 1, "tags": []}]"#, rows), Value::Array(ref v) if v.len() == 1)
    );
}

/// `(as value T)` to a declared shape answers what the text round trip `(json/parse (json/stringify value) T)` answers.
#[test]
fn as_a_declared_shape_narrows_exactly_like_the_json_round_trip() {
    let rows = serde_json::json!({ "kind": "array", "inner": row_shape() });
    let cases: Vec<(&str, serde_json::Value)> = vec![
        ("42", "number".into()),
        (r#""abc""#, "number".into()),
        (r#"{"id": 1, "tags": ["a"]}"#, row_shape()),
        (r#"{"id": 1, "tags": ["a"], "note": "n"}"#, row_shape()),
        (r#"{"tags": ["a"]}"#, row_shape()),
        (r#"[{"id": 1, "tags": []}]"#, row_shape()),
        (r#"{"id": 1, "tags": ["a", 2]}"#, row_shape()),
        (
            r#"[{"id": 1, "tags": []}, {"id": "2", "tags": []}]"#,
            rows.clone(),
        ),
        (r#"[{"id": 1, "tags": []}]"#, rows),
        ("null", row_shape()),
    ];
    for (text, shape) in cases {
        let recorded = match &shape {
            serde_json::Value::String(name) => name.clone(),
            declared => declared.to_string(),
        };
        let value = serde_json::json!(["json/parse", text, "Row"]);
        let narrowed = eval(&serde_json::json!(["as", value, recorded]).to_string());
        assert_eq!(narrowed, parse_as(text, shape), "{text}");
    }
}

#[test]
fn as_call_key_keeps_its_meaning_beside_the_narrowing() {
    assert_eq!(
        eval(r#"["as", "search", "CallKey"]"#),
        Value::string("search")
    );
    assert!(
        eval_err(r#"["as", "", "CallKey"]"#).contains("empty"),
        "a CallKey still refuses, never nulls"
    );
}

#[test]
fn control_json_parse_shape_without_a_run_time_declaration_is_unchanged() {
    assert_eq!(parse_as(r#""abc""#, "Row".into()), Value::string("abc"));
    assert_eq!(
        parse_as("[1]", "Row".into()),
        Value::array(vec![Value::Number(1.0)])
    );
}

// G-ORB-420: a shape naming the program's own alias checks against the declared type.
fn parse_in_program(text: &str, shape: &str) -> Value {
    let aliases = from_json_value(&serde_json::json!({
        "RowFile": [
            { "name": "rows", "type": "[Row]", "required": true },
            { "name": "changes", "type": "[object]", "required": true, "properties": [
                { "name": "id", "type": "string", "required": true },
                { "name": "row", "type": "Row" }
            ] }
        ],
        "Row": [{ "name": "", "type": "Map<string,RowCell>" }],
        "RowCell": [{ "name": "", "type": "union", "properties": [
            { "name": "string", "type": "string" },
            { "name": "number", "type": "number" },
            { "name": "array", "type": "[RowCell]" }
        ] }]
    }))
    .unwrap();
    parse_as_resolved(text, shape, &aliases)
}

/// `json/parse` as `orb resolve` records it: a program alias shape is its type with the types it names.
fn parse_as_resolved(
    text: &str,
    shape: &str,
    aliases: &std::collections::BTreeMap<
        String,
        Vec<orbital_core_base::schema::types::PayloadField>,
    >,
) -> Value {
    let recorded = match orbital_core_base::ir::types::DeclaredShape::of_alias(shape, aliases).unwrap() {
        Some(declared) => serde_json::to_string(&declared).unwrap(),
        None => shape.to_string(),
    };
    let expr: SExpression =
        from_json_value(&serde_json::json!(["json/parse", text, recorded])).unwrap();
    Evaluator::new()
        .evaluate(&expr, &BindingContext::new())
        .unwrap()
}

#[test]
fn json_parse_program_alias_record_missing_a_required_field_fails() {
    assert_eq!(parse_in_program(r#"{"rows": []}"#, "RowFile"), Value::Null);
}

#[test]
fn json_parse_program_alias_record_given_a_bare_array_fails() {
    assert_eq!(parse_in_program(r#"[{"a": "x"}]"#, "RowFile"), Value::Null);
}

#[test]
fn json_parse_program_alias_checks_through_nested_and_recursive_aliases() {
    assert_eq!(
        parse_in_program(r#"{"rows": [{"a": true}], "changes": []}"#, "RowFile"),
        Value::Null
    );
    assert_eq!(
        parse_in_program(
            r#"{"rows": [], "changes": [{"id": "c", "row": {"a": [1, [false]]}}]}"#,
            "RowFile"
        ),
        Value::Null
    );
    assert_eq!(
        parse_in_program(r#"{"a": 1}"#, "Row"),
        Value::object(ValueMap::from_iter([("a".into(), Value::Number(1.0))]))
    );
}

#[test]
fn json_parse_recursive_alias_checks_every_level() {
    assert_eq!(
        parse_in_program(r#"[1, ["x", true]]"#, "RowCell"),
        Value::Null
    );
    assert_eq!(parse_in_program("true", "RowCell"), Value::Null);
}

#[test]
fn control_json_parse_recursive_alias_accepts_a_member_at_every_level() {
    assert!(
        matches!(parse_in_program(r#"[1, ["x", [2]]]"#, "RowCell"), Value::Array(ref v) if v.len() == 2)
    );
    assert_eq!(parse_in_program(r#""x""#, "RowCell"), Value::string("x"));
}

#[test]
fn json_parse_program_alias_matching_value_passes() {
    let text = r#"{"rows": [{"a": "x", "n": [1, ["y"]]}], "changes": [{"id": "c1", "row": {"a": 1}}, {"id": "c2"}]}"#;
    assert!(
        matches!(parse_in_program(text, "RowFile"), Value::Object(ref m) if m.contains_key("rows"))
    );
}

fn parse_manifest(text: &str) -> Value {
    let aliases = from_json_value(&serde_json::json!({
        "Manifest": [
            { "name": "pack", "type": "string", "required": true },
            { "name": "assets", "type": "[object]", "properties": [
                { "name": "key", "type": "string", "required": true },
                { "name": "style", "type": "string", "values": ["pixel", "vector"] }
            ] }
        ]
    }))
    .unwrap();
    parse_as_resolved(text, "Manifest", &aliases)
}

#[test]
fn json_parse_program_alias_refuses_a_value_outside_a_closed_string_set() {
    assert_eq!(
        parse_manifest(r#"{"pack": "p", "assets": [{"key": "a", "style": "watercolor"}]}"#),
        Value::Null
    );
    assert_eq!(
        parse_manifest(r#"{"pack": "p", "assets": [{"key": "a", "style": 3}]}"#),
        Value::Null
    );
}

#[test]
fn control_json_parse_program_alias_accepts_a_member_of_a_closed_string_set() {
    let ok = parse_manifest(
        r#"{"pack": "p", "assets": [{"key": "a", "style": "vector"}, {"key": "b"}]}"#,
    );
    assert!(matches!(ok, Value::Object(_)), "{ok:?}");
}

#[test]
fn control_json_parse_undeclared_alias_name_stays_unchecked() {
    assert_eq!(
        parse_in_program("[1]", "Other"),
        Value::array(vec![Value::Number(1.0)])
    );
    assert_eq!(parse_in_program(r#""abc""#, "Other"), Value::string("abc"));
}

// A `let` binding's declared shape is static (G-CROSS-335): the kernel binds the value and checks nothing against the
// declared `[OrbValue]`, so the validator is the only place a misfit is found.
fn map_len_of_ascribed_list(items: serde_json::Value) -> Result<Value, String> {
    let aliases = from_json_value(&serde_json::json!({
        "OrbValue": [{ "name": "", "type": "union", "properties": [
            { "name": "string", "type": "string" },
            { "name": "number", "type": "number" },
            { "name": "boolean", "type": "boolean" },
            { "name": "array", "type": "[OrbValue]" },
            { "name": "object", "type": "Map<string,OrbValue>" }
        ] }]
    }))
    .unwrap();
    let ctx = crate::evaluator::context::BindingContextBuilder::new()
        .payload(from_json_value(&serde_json::json!({ "items": items })).unwrap())
        .build();
    let list = orbital_core_base::ir::types::OirType::array(
        orbital_core_base::ir::types::OirType::TypeRef {
            name: "OrbValue".to_string(),
        },
    );
    let declared = serde_json::to_string(&orbital_core_base::ir::types::DeclaredShape::with_named(
        None, list, &aliases,
    ).unwrap())
    .unwrap();
    let expr: SExpression = from_json_value(&serde_json::json!([
        "let",
        [["xs", "@payload.items", declared]],
        ["array/len", ["array/map", "@xs", ["fn", "i", 1]]]
    ]))
    .unwrap();
    Evaluator::new()
        .evaluate(&expr, &ctx)
        .map_err(|e| e.to_string())
}

#[test]
fn ascribed_union_list_mixed_elements_pass_through() {
    for items in [
        serde_json::json!(["a", {"k": 1}]),
        serde_json::json!([{"k": 1}, "a"]),
        serde_json::json!(["a", [1]]),
        serde_json::json!([[1], "a"]),
        serde_json::json!([1, "a"]),
    ] {
        assert_eq!(
            map_len_of_ascribed_list(items.clone()),
            Ok(Value::Number(2.0)),
            "{items}"
        );
    }
}

#[test]
fn control_ascribed_union_list_homogeneous_elements_pass_through() {
    for items in [
        serde_json::json!(["a", "b"]),
        serde_json::json!([{"k": 1}, {"k": 2}]),
        serde_json::json!([[1], [2, [3]]]),
    ] {
        assert_eq!(
            map_len_of_ascribed_list(items.clone()),
            Ok(Value::Number(2.0)),
            "{items}"
        );
    }
}

#[test]
fn edge_ascription_does_not_check_the_value_against_the_declared_union() {
    assert!(
        map_len_of_ascribed_list(serde_json::json!("abc")).is_err(),
        "control: array/map still refuses a string by its own signature"
    );
    assert_eq!(
        map_len_of_ascribed_list(serde_json::json!([true, null, 1])),
        Ok(Value::Number(3.0)),
        "booleans and null are outside the declared union and are not checked"
    );
}

#[test]
fn json_stringify_sorted_and_pretty_options() {
    let text = |src: &str| match eval(src) {
        Value::String(s) => s,
        other => panic!("expected string, got {other:?}"),
    };
    assert_eq!(
        text(r#"["json/stringify", {"b": 1, "a": {"d": 2, "c": [3]}}, {"sorted": true}]"#),
        r#"{"a":{"c":[3],"d":2},"b":1}"#
    );
    assert_eq!(
        text(r#"["json/stringify", {"a": [1, 2.5]}, {"pretty": true}]"#),
        "{\n  \"a\": [\n    1,\n    2.5\n  ]\n}"
    );
    assert_eq!(
        text(r#"["json/stringify", {"b": 1, "a": 2}, {"pretty": true, "sorted": true}]"#),
        "{\n  \"a\": 2,\n  \"b\": 1\n}"
    );
}

#[test]
fn control_json_stringify_without_options_keeps_insertion_order_compact() {
    assert_eq!(
        eval(r#"["json/stringify", {"b": 1, "a": 2}]"#),
        Value::string(r#"{"b":1,"a":2}"#.to_string())
    );
    assert_eq!(
        eval(r#"["json/stringify", {"b": 1}, {"pretty": false}]"#),
        Value::string(r#"{"b":1}"#.to_string())
    );
}

#[test]
fn json_stringify_refuses_an_option_that_is_not_a_boolean() {
    let err = eval_err(r#"["json/stringify", {"a": 1}, {"pretty": 2}]"#);
    assert!(err.contains("options.pretty must be a boolean"), "{err}");
}

#[test]
fn json_stringify_round_trip() {
    assert_eq!(
        eval(r#"["json/stringify", {"a": 1}]"#),
        Value::string("{\"a\":1}")
    );
    let s = match eval(r#"["json/stringify", {"id": 7, "flags": [true, false]}]"#) {
        Value::String(s) => s,
        other => panic!("expected string, got {other:?}"),
    };
    let reparsed = eval(&format!(
        r#"["json/parse", {}, "Row"]"#,
        serde_json::to_string(&s).unwrap()
    ));
    assert_eq!(
        reparsed,
        eval(r#"["json/parse", "{\"id\": 7, \"flags\": [true, false]}", "Row"]"#)
    );
}

#[test]
fn test_trim() {
    assert_eq!(eval(r#"["str/trim", "  hello  "]"#), Value::string("hello"));
}

#[test]
fn test_split_join() {
    assert_eq!(
        eval(r#"["str/split", "a,b,c", ","]"#),
        Value::array(vec![
            Value::String(("a".to_string()).into()),
            Value::String(("b".to_string()).into()),
            Value::String(("c".to_string()).into()),
        ])
    );
    assert_eq!(
        eval(r#"["str/join", ["a", "b", "c"], "-"]"#),
        Value::string("a-b-c")
    );
}

// ========================================================================
// Math Tests
// ========================================================================

#[test]
fn test_min_max() {
    assert_eq!(eval(r#"["math/min", 5, 3, 8, 1]"#), Value::Number(1.0));
    assert_eq!(eval(r#"["math/max", 5, 3, 8, 1]"#), Value::Number(8.0));
}

#[test]
fn test_clamp() {
    assert_eq!(eval(r#"["math/clamp", 5, 0, 10]"#), Value::Number(5.0));
    assert_eq!(eval(r#"["math/clamp", -5, 0, 10]"#), Value::Number(0.0));
    assert_eq!(eval(r#"["math/clamp", 15, 0, 10]"#), Value::Number(10.0));
}

#[test]
fn test_abs() {
    assert_eq!(eval(r#"["math/abs", -5]"#), Value::Number(5.0));
    assert_eq!(eval(r#"["math/abs", 5]"#), Value::Number(5.0));
}

#[test]
fn test_floor_ceil_round() {
    assert_eq!(eval(r#"["math/floor", 3.7]"#), Value::Number(3.0));
    assert_eq!(eval(r#"["math/ceil", 3.2]"#), Value::Number(4.0));
    assert_eq!(eval(r#"["math/round", 3.5]"#), Value::Number(4.0));
    assert_eq!(eval(r#"["math/round", 3.4]"#), Value::Number(3.0));
}

#[test]
fn round_honours_its_decimals_argument() {
    assert_eq!(
        eval(r#"["math/round", 3.14159, 3]"#),
        Value::Number(3142.0 / 1000.0)
    );
    assert_eq!(eval(r#"["math/round", 3.456, 2]"#), Value::Number(3.46));
    assert_eq!(
        eval(r#"["math/round", 343.55749, 1]"#),
        Value::Number(343.6)
    );
}

#[test]
fn control_round_with_zero_or_no_decimals_rounds_to_an_integer() {
    assert_eq!(eval(r#"["math/round", 3.14159, 0]"#), Value::Number(3.0));
    assert_eq!(eval(r#"["math/round", 3.6]"#), Value::Number(4.0));
}

// ========================================================================
// Control Flow Tests
// ========================================================================

#[test]
fn test_do() {
    assert_eq!(eval(r#"["do", 1, 2, 3]"#), Value::Number(3.0));
}

#[test]
fn test_when() {
    assert_eq!(eval(r#"["when", true, "yes"]"#), Value::string("yes"));
    assert_eq!(eval(r#"["when", false, "yes"]"#), Value::Null);
}

#[test]
fn test_let() {
    assert_eq!(
        eval(r#"["let", [["x", 10]], ["+", "@x", 5]]"#),
        Value::Number(15.0)
    );
    // Nested let
    assert_eq!(
        eval(r#"["let", [["x", 10], ["y", 20]], ["+", "@x", "@y"]]"#),
        Value::Number(30.0)
    );
}

// ========================================================================
// Binding Tests
// ========================================================================

#[test]
fn test_binding_resolution() {
    let mut payload = ValueMap::default();
    let mut data = ValueMap::default();
    data.insert("email".into(), Value::string("test@example.com"));
    data.insert("connectionSlots".into(), Value::Number(10.0));
    payload.insert("data".into(), Value::object(data));

    let ctx = BindingContextBuilder::new()
        .payload(Value::object(payload))
        .build();

    assert_eq!(
        eval_with_ctx(r#"["!=", "@payload.data.email", ""]"#, &ctx),
        Value::Bool(true)
    );

    assert_eq!(
        eval_with_ctx(r#"[">=", "@payload.data.connectionSlots", 1]"#, &ctx),
        Value::Bool(true)
    );
}

// ========================================================================
// Complex Guard Tests (from Orbital_Pattern.orb)
// ========================================================================

#[test]
fn test_complex_guard_from_orbital_pattern() {
    // Guard: ["and", ["!=", "@payload.data.email", ""], ["!=", "@payload.data.name", ""]]
    let mut payload = ValueMap::default();
    let mut data = ValueMap::default();
    data.insert("email".into(), Value::string("test@example.com"));
    data.insert("name".into(), Value::string("Test User"));
    payload.insert("data".into(), Value::object(data));

    let ctx = BindingContextBuilder::new()
        .payload(Value::object(payload))
        .build();

    let guard = r#"["and", ["!=", "@payload.data.email", ""], ["!=", "@payload.data.name", ""]]"#;
    assert_eq!(eval_with_ctx(guard, &ctx), Value::Bool(true));

    // Test with empty email
    let mut payload2 = ValueMap::default();
    let mut data2 = ValueMap::default();
    data2.insert("email".into(), Value::string(""));
    data2.insert("name".into(), Value::string("Test User"));
    payload2.insert("data".into(), Value::object(data2));

    let ctx2 = BindingContextBuilder::new()
        .payload(Value::object(payload2))
        .build();

    assert_eq!(eval_with_ctx(guard, &ctx2), Value::Bool(false));
}

#[test]
fn test_connection_slots_guard() {
    // Guard: [">=", "@payload.data.connectionSlots", 1]
    // Guard: ["<=", "@payload.data.connectionSlots", 100]
    let mut payload = ValueMap::default();
    let mut data = ValueMap::default();
    data.insert("connectionSlots".into(), Value::Number(50.0));
    payload.insert("data".into(), Value::object(data));

    let ctx = BindingContextBuilder::new()
        .payload(Value::object(payload))
        .build();

    assert_eq!(
        eval_with_ctx(r#"[">=", "@payload.data.connectionSlots", 1]"#, &ctx),
        Value::Bool(true)
    );
    assert_eq!(
        eval_with_ctx(r#"["<=", "@payload.data.connectionSlots", 100]"#, &ctx),
        Value::Bool(true)
    );
}

// ========================================================================
// Evaluator API Tests
// ========================================================================

#[test]
fn test_evaluate_guard() {
    let evaluator = Evaluator::new();
    let ctx = BindingContext::new();

    let guard: SExpression = from_json_str(r#"["and", true, true]"#).unwrap();
    assert!(evaluator.evaluate_guard(&guard, &ctx).unwrap());

    let guard2: SExpression = from_json_str(r#"["and", true, false]"#).unwrap();
    assert!(!evaluator.evaluate_guard(&guard2, &ctx).unwrap());
}

#[test]
fn test_evaluate_guards() {
    let evaluator = Evaluator::new();
    let ctx = BindingContext::new();

    let guards: Vec<SExpression> = vec![
        from_json_str(r#"["=", 1, 1]"#).unwrap(),
        from_json_str(r#"[">", 5, 3]"#).unwrap(),
    ];

    assert!(evaluator.evaluate_guards(&guards, &ctx).unwrap());

    let guards_fail: Vec<SExpression> = vec![
        from_json_str(r#"["=", 1, 1]"#).unwrap(),
        from_json_str(r#"["<", 5, 3]"#).unwrap(), // This fails
    ];

    assert!(!evaluator.evaluate_guards(&guards_fail, &ctx).unwrap());
}

#[test]
fn test_cache_stats() {
    let evaluator = Evaluator::with_cache(100);
    let stats = evaluator.cache_stats().unwrap();
    assert_eq!(stats.len, 0);
    assert_eq!(stats.cap, 100);
}

// ========================================================================
// Phase 1: Lambda Tests
// ========================================================================

#[test]
fn test_lambda_creation() {
    let result = eval(r#"["fn", "x", ["+", "@x", 1]]"#);
    assert!(result.is_lambda());
}

#[test]
fn test_lambda_multi_param() {
    let result = eval(r#"["fn", ["a", "b"], ["+", "@a", "@b"]]"#);
    assert!(result.is_lambda());
    if let Value::Lambda(l) = result {
        assert_eq!(l.params, vec!["a", "b"]);
    }
}

// ========================================================================
// Phase 1: Reduce Tests
// ========================================================================

#[test]
fn test_reduce_sum() {
    // Sum array using reduce
    let result =
        eval(r#"["array/reduce", [1, 2, 3, 4, 5], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]"#);
    assert_eq!(result, Value::Number(15.0));
}

#[test]
fn test_reduce_product() {
    // Product using reduce
    let result =
        eval(r#"["array/reduce", [1, 2, 3, 4], 1, ["fn", ["acc", "x"], ["*", "@acc", "@x"]]]"#);
    assert_eq!(result, Value::Number(24.0));
}

#[test]
fn test_reduce_concat_strings() {
    // Concatenate strings
    let result = eval(
        r#"["array/reduce", ["a", "b", "c"], "", ["fn", ["acc", "x"], ["str/concat", "@acc", "@x"]]]"#,
    );
    assert_eq!(result, Value::string("abc"));
}

#[test]
fn test_reduce_empty_array() {
    // Reduce on empty array returns initial value
    let result = eval(r#"["array/reduce", [], 42, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]"#);
    assert_eq!(result, Value::Number(42.0));
}

#[test]
fn test_reduce_legacy_raw_body() {
    // The raw-body reducer is retired: the callback must be a function.
    assert!(
        eval_err(r#"["array/reduce", [1, 2, 3, 4, 5], 0, ["+", "@acc", "@item"]]"#)
            .contains("Type mismatch")
    );
    assert!(eval_err(r#"["array/reduce", [1, 2], 0, 5]"#).contains("expected function"));
    let result = eval(r#"["array/reduce", [1, 2, 3, 4, 5], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]"#);
    assert_eq!(result, Value::Number(15.0));
}

// ========================================================================
// Phase 1: Object Operators Tests
// ========================================================================

#[test]
fn test_object_keys() {
    let result = eval(r#"["object/keys", {"a": 1, "b": 2}]"#);
    if let Value::Array(keys) = result {
        assert_eq!(keys.len(), 2);
        let key_strings: Vec<String> = keys.view().iter().map(|v| v.to_string_value()).collect();
        assert!(key_strings.contains(&"a".to_string()));
        assert!(key_strings.contains(&"b".to_string()));
    } else {
        panic!("Expected array");
    }
}

#[test]
fn test_object_values() {
    let result = eval(r#"["object/values", {"a": 1, "b": 2}]"#);
    if let Value::Array(values) = result {
        assert_eq!(values.len(), 2);
        let nums: Vec<f64> = values.view().iter().map(|v| v.number().unwrap()).collect();
        assert!(nums.contains(&1.0));
        assert!(nums.contains(&2.0));
    } else {
        panic!("Expected array");
    }
}

#[test]
fn test_object_get_simple() {
    let result = eval(r#"["object/get", {"name": "John", "age": 30}, "name"]"#);
    assert_eq!(result, Value::string("John"));
}

#[test]
fn test_object_get_nested() {
    let result = eval(
        r#"["object/get", {"user": {"name": "John", "address": {"city": "NYC"}}}, "user.address.city"]"#,
    );
    assert_eq!(result, Value::string("NYC"));
}

#[test]
fn test_object_get_missing() {
    let result = eval(r#"["object/get", {"a": 1}, "b"]"#);
    assert_eq!(result, Value::Null);
}

#[test]
fn test_object_keys_null() {
    assert!(eval_err(r#"["object/keys", null]"#).contains("expected object, got null"));
    assert_eq!(
        eval(r#"["object/keys", {}]"#),
        Value::array(vec![]),
        "control: an empty object has no keys"
    );
}

// ========================================================================
// Phase 1: Time Operators Tests
// ========================================================================

#[test]
fn test_time_now() {
    let result = eval(r#"["time/now"]"#);
    if let Value::String(ts) = result {
        assert!(ts.as_str() > "2020-01-01T00:00:00.000Z");
        assert!(ts.as_str() < "2100-01-01T00:00:00.000Z");
    } else {
        panic!("Expected an ISO-8601 instant");
    }
}

#[test]
fn test_time_now_is_after_2020() {
    let result = eval(r#"["time/now"]"#);
    if let Value::String(ts) = result {
        assert!(ts.as_str() > "2020-01-01T00:00:00.000Z");
    } else {
        panic!("Expected an ISO-8601 instant");
    }
}

// ========================================================================
// Phase 2.1: Array Essentials Tests
// ========================================================================

#[test]
fn test_array_slice() {
    assert_eq!(
        eval(r#"["array/slice", [1, 2, 3, 4, 5], 1, 4]"#),
        Value::array(vec![
            Value::Number(2.0),
            Value::Number(3.0),
            Value::Number(4.0)
        ])
    );
    assert_eq!(
        eval(r#"["array/slice", [1, 2, 3, 4, 5], 2]"#),
        Value::array(vec![
            Value::Number(3.0),
            Value::Number(4.0),
            Value::Number(5.0)
        ])
    );
    // The table declares no from-the-end indices: a negative one is invalid.
    assert!(eval_err(r#"["array/slice", [1, 2, 3, 4, 5], -2]"#).contains("Invalid argument"));
}

#[test]
fn test_array_concat() {
    assert_eq!(
        eval(r#"["array/concat", [1, 2], [3, 4]]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0),
            Value::Number(4.0)
        ])
    );
}

#[test]
fn test_array_append() {
    assert_eq!(
        eval(r#"["array/append", [1, 2], 3]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0)
        ])
    );
}

#[test]
fn test_array_sort() {
    assert_eq!(
        eval(r#"["array/sort", [3, 1, 4, 1, 5, 9, 2, 6]]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0),
            Value::Number(4.0),
            Value::Number(5.0),
            Value::Number(6.0),
            Value::Number(9.0)
        ])
    );
}

#[test]
fn test_array_unique() {
    assert_eq!(
        eval(r#"["array/unique", [1, 2, 2, 3, 3, 3, 4]]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0),
            Value::Number(4.0)
        ])
    );
}

#[test]
fn test_array_index_of() {
    assert_eq!(
        eval(r#"["array/indexOf", [10, 20, 30], 20]"#),
        Value::Number(1.0)
    );
    assert_eq!(
        eval(r#"["array/indexOf", [10, 20, 30], 99]"#),
        Value::Number(-1.0)
    );
}

#[test]
fn test_array_every() {
    assert_eq!(
        eval(r#"["array/every", [2, 4, 6, 8], ["fn", "x", [">", "@x", 0]]]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["array/every", [2, 4, 6, -1], ["fn", "x", [">", "@x", 0]]]"#),
        Value::Bool(false)
    );
    assert!(eval_err(r#"["array/every", [2, 4], true]"#).contains("expected function"));
}

#[test]
fn test_array_some() {
    assert_eq!(
        eval(r#"["array/some", [1, 2, 3, 4], ["fn", "x", [">", "@x", 3]]]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["array/some", [1, 2, 3], ["fn", "x", [">", "@x", 10]]]"#),
        Value::Bool(false)
    );
    assert!(eval_err(r#"["array/some", [1, 2], 1]"#).contains("expected function"));
}

#[test]
fn test_array_sum() {
    assert_eq!(
        eval(r#"["array/sum", [1, 2, 3, 4, 5]]"#),
        Value::Number(15.0)
    );
    assert_eq!(eval(r#"["array/sum", []]"#), Value::Number(0.0));
}

/// Twin of `@almadar/evaluator`'s std/array.ts cosine/nearest semantics —
/// identical results AND identical error conditions on both paths.
#[test]
fn test_array_cosine() {
    assert_eq!(
        eval(r#"["array/cosine", [1, 0], [1, 0]]"#),
        Value::Number(1.0)
    );
    assert_eq!(
        eval(r#"["array/cosine", [1, 0], [0, 1]]"#),
        Value::Number(0.0)
    );
    assert_eq!(
        eval(r#"["array/cosine", [1, 0], [-1, 0]]"#),
        Value::Number(-1.0)
    );
    // Length mismatch, empty vector, and zero magnitude all answer null.
    for bad in [
        r#"["array/cosine", [1, 0], [1, 0, 0]]"#,
        r#"["array/cosine", [], []]"#,
        r#"["array/cosine", [0, 0], [1, 0]]"#,
    ] {
        assert_eq!(eval(bad), Value::Null, "must answer null: {bad}");
    }
    let expr: SExpression = from_json_str(r#"["array/cosine", [1, "a"], [1, 0]]"#).unwrap();
    assert!(eval_expr(&expr, &BindingContext::new()).is_err());
}

#[test]
fn test_array_nearest() {
    let result = eval(r#"["array/nearest", [1, 0], [[0, 1], [1, 0], [0.5, 0.5]]]"#);
    let Value::Object(obj) = result else {
        panic!("array/nearest must return an object, got {result:?}");
    };
    assert_eq!(obj.get("index"), Some(&Value::Number(1.0)));
    assert_eq!(obj.get("score"), Some(&Value::Number(1.0)));
    // Runner-up is [0.5,0.5] at cos 45° ≈ 0.7071; margin ≈ 0.2929.
    let Some(Value::Number(margin)) = obj.get("margin") else {
        panic!("margin missing");
    };
    assert!(
        (margin - (1.0 - 0.5_f64.sqrt())).abs() < 1e-9,
        "margin {margin}"
    );

    // Single candidate: no runner-up, margin defined as 0.
    let single = eval(r#"["array/nearest", [1, 0], [[1, 0]]]"#);
    let Value::Object(obj) = single else {
        panic!("object expected");
    };
    assert_eq!(obj.get("margin"), Some(&Value::Number(0.0)));

    // Empty candidates, or a candidate with no similarity, answer null.
    assert_eq!(eval(r#"["array/nearest", [1, 0], []]"#), Value::Null);
    assert_eq!(
        eval(r#"["array/nearest", [1, 0], [[1, 0], [0, 0]]]"#),
        Value::Null
    );
}

// ========================================================================
// Phase 2.2: String Operations Tests
// ========================================================================

#[test]
fn test_str_len() {
    assert_eq!(eval(r#"["str/len", "hello"]"#), Value::Number(5.0));
    assert_eq!(eval(r#"["str/len", ""]"#), Value::Number(0.0));
    // Unicode characters
    assert_eq!(eval(r#"["str/len", "café"]"#), Value::Number(4.0));
}

#[test]
fn test_str_includes() {
    assert_eq!(
        eval(r#"["str/includes", "hello world", "world"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["str/includes", "hello world", "xyz"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_str_starts_with() {
    assert_eq!(
        eval(r#"["str/startsWith", "hello world", "hello"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["str/startsWith", "hello world", "world"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_str_ends_with() {
    assert_eq!(
        eval(r#"["str/endsWith", "hello world", "world"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["str/endsWith", "hello world", "hello"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_str_replace() {
    assert_eq!(
        eval(r#"["str/replace", "hello world world", "world", "universe"]"#),
        Value::string("hello universe world")
    );
}

#[test]
fn test_str_replace_all() {
    assert_eq!(
        eval(r#"["str/replaceAll", "hello world world", "world", "universe"]"#),
        Value::string("hello universe universe")
    );
}

#[test]
fn test_str_template() {
    assert_eq!(
        eval(
            r#"["str/template", "Hello {{name}}, you are {{age}} years old", {"name": "John", "age": 30}]"#
        ),
        Value::string("Hello John, you are 30 years old")
    );
}

// ========================================================================
// Phase 2.3: Object Operations Tests
// ========================================================================

#[test]
fn test_object_entries() {
    let result = eval(r#"["object/entries", {"a": 1, "b": 2}]"#);
    if let Value::Array(entries) = result {
        assert_eq!(entries.len(), 2);
    } else {
        panic!("Expected array");
    }
}

#[test]
fn test_object_set() {
    let result = eval(r#"["object/set", {"a": 1}, "b", 2]"#);
    if let Value::Object(obj) = result {
        assert_eq!(obj.get("a"), Some(&Value::Number(1.0)));
        assert_eq!(obj.get("b"), Some(&Value::Number(2.0)));
    } else {
        panic!("Expected object");
    }
}

#[test]
fn test_object_has() {
    assert_eq!(
        eval(r#"["object/has", {"a": 1, "b": 2}, "a"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["object/has", {"a": 1, "b": 2}, "c"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_object_merge() {
    let result = eval(r#"["object/merge", {"a": 1}, {"b": 2}, {"c": 3}]"#);
    if let Value::Object(obj) = result {
        assert_eq!(obj.len(), 3);
        assert_eq!(obj.get("a"), Some(&Value::Number(1.0)));
        assert_eq!(obj.get("b"), Some(&Value::Number(2.0)));
        assert_eq!(obj.get("c"), Some(&Value::Number(3.0)));
    } else {
        panic!("Expected object");
    }
}

// ========================================================================
// Phase 2.4: Math Operations Tests
// ========================================================================

#[test]
fn test_math_pow() {
    assert_eq!(eval(r#"["math/pow", 2, 3]"#), Value::Number(8.0));
    assert_eq!(eval(r#"["math/pow", 10, 2]"#), Value::Number(100.0));
    assert_eq!(eval(r#"["math/pow", 4, 0.5]"#), Value::Number(2.0));
}

#[test]
fn test_math_sqrt() {
    assert_eq!(eval(r#"["math/sqrt", 16]"#), Value::Number(4.0));
    assert_eq!(
        eval(r#"["math/sqrt", 2]"#),
        Value::Number(std::f64::consts::SQRT_2)
    );
}

// ========================================================================
// Phase 2.5: Time Operations Tests
// ========================================================================

#[test]
fn test_time_today() {
    let result = eval(r#"["time/today"]"#);
    if let Value::String(ts) = result {
        assert!(ts.ends_with("T00:00:00.000Z"), "{ts}");
    } else {
        panic!("Expected an ISO-8601 instant");
    }
}

#[test]
fn test_time_add() {
    // Add 1 day to a known timestamp
    assert_eq!(
        eval(r#"["time/add", "2024-01-01T00:00:00Z", 1, "day"]"#),
        Value::string("2024-01-02T00:00:00.000Z")
    );
}

#[test]
fn test_time_subtract() {
    assert_eq!(
        eval(r#"["time/subtract", "2024-01-01T00:00:00Z", 1, "hour"]"#),
        Value::string("2023-12-31T23:00:00.000Z")
    );
}

#[test]
fn test_time_diff() {
    assert_eq!(
        eval(r#"["time/diff", "2024-01-02T00:00:00Z", "2024-01-01T00:00:00Z", "days"]"#),
        Value::Number(1.0)
    );
}

#[test]
fn time_epoch_ms_is_the_instant_in_epoch_milliseconds() {
    assert_eq!(eval(r#"["time/epoch-ms", "1970-01-01T00:00:01Z"]"#), Value::Number(1000.0));
    assert_eq!(eval(r#"["time/epoch-ms", "2024-01-01T00:00:00Z"]"#), Value::Number(1_704_067_200_000.0));
    assert!(eval_err(r#"["time/epoch-ms", 1000]"#).contains("Type mismatch"), "control: a number is not a time");
}

#[test]
fn test_time_is_before() {
    assert_eq!(eval(r#"["time/isBefore", "2024-01-01", "2024-01-02"]"#), Value::Bool(true));
    assert_eq!(eval(r#"["time/isBefore", "2024-01-02", "2024-01-01"]"#), Value::Bool(false));
}

#[test]
fn test_time_is_after() {
    assert_eq!(eval(r#"["time/isAfter", "2024-01-02", "2024-01-01"]"#), Value::Bool(true));
    assert_eq!(eval(r#"["time/isAfter", "2024-01-01", "2024-01-02"]"#), Value::Bool(false));
}

#[test]
fn test_time_format() {
    // Format Unix epoch (0)
    assert!(eval_err(r#"["time/format", "1970-01-01"]"#).contains("Arity mismatch"), "the format is required");
    let result = eval(r#"["time/format", "1970-01-01", "YYYY-MM-DD"]"#);
    if let Value::String(s) = result {
        assert!(s.starts_with("1970-01-01"));
    } else {
        panic!("Expected string");
    }
}

// C-TIME-FORMAT-TOKEN-ARG-DROPPED: the 2-arg (timestamp, token-string)
// form used to pass `require_arity!`'s "at least 1 arg" check, then
// silently drop the format string and fall through to the plain ISO
// branch — every `(time/format ts "MMM D, YYYY")` in a `.lolo` render-ui
// evaluated through this canonical Evaluator got the wrong string.
#[test]
fn test_time_format_two_arg_token_form() {
    // Epoch 0 = 1970-01-01T00:00:00Z, a Thursday.
    assert_eq!(
        eval(r#"["time/format", "1970-01-01T00:00:00Z", "YYYY-MM-DD"]"#),
        Value::string("1970-01-01")
    );
    assert_eq!(
        eval(r#"["time/format", "1970-01-01T00:00:00Z", "ddd, MMM D, YYYY"]"#),
        Value::string("Thu, Jan 1, 1970")
    );
    // Longest-token-first: "MMMM"/"dddd" must not be read as "MM"+"MM"
    // or "M" repeated, and "MM" must not consume the head of "MMM".
    assert_eq!(
        eval(r#"["time/format", "1970-01-01T00:00:00Z", "dddd, MMMM D, YYYY"]"#),
        Value::string("Thursday, January 1, 1970")
    );
}

// G-CROSS-828: `"local"` formats in the zone of the host that runs it, offset at that instant (daylight saving included).
#[test]
fn time_format_local_shows_the_instant_in_the_hosts_zone() {
    for (instant, ms) in [("2026-01-15T12:30:00Z", 1_768_480_200_000_i64), ("2026-07-15T12:30:00Z", 1_784_118_600_000_i64)] {
        let offset = orbital_core_base::time_util::local_offset_minutes(ms);
        assert!((-14 * 60..=14 * 60).contains(&offset), "a real zone offset, got {offset}");
        let shifted = chrono::DateTime::from_timestamp_millis(ms + i64::from(offset) * 60_000).expect("in range");
        assert_eq!(
            eval(&format!(r#"["time/format", "{instant}", "YYYY-MM-DD HH:mm", "local"]"#)),
            Value::string(shifted.format("%Y-%m-%d %H:%M").to_string())
        );
    }
}

#[test]
fn control_time_format_utc_zone_is_the_two_argument_form() {
    assert_eq!(
        eval(r#"["time/format", "2026-07-15T12:30:00Z", "HH:mm", "UTC"]"#),
        eval(r#"["time/format", "2026-07-15T12:30:00Z", "HH:mm"]"#)
    );
    assert_eq!(eval(r#"["time/format", "2026-07-15T12:30:00Z", "HH:mm", "UTC"]"#), Value::string("12:30"));
}

#[test]
fn edge_time_format_local_leaves_a_bare_date_on_its_day() {
    assert_eq!(eval(r#"["time/format", "2026-07-15", "YYYY-MM-DD", "local"]"#), Value::string("2026-07-15"));
}

#[test]
fn edge_time_format_refuses_a_zone_it_cannot_read() {
    let err = eval_err(r#"["time/format", "2026-07-15T12:30:00Z", "HH:mm", "Europe/Ljubljana"]"#);
    assert!(err.contains("\"UTC\" or \"local\""), "{err}");
}

// ========================================================================
// Phase 2.6: Validation Operations Tests
// ========================================================================

#[test]
fn test_validate_required() {
    assert_eq!(eval(r#"["validate/required", "hello"]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/required", ""]"#), Value::Bool(false));
    assert_eq!(eval(r#"["validate/required", null]"#), Value::Bool(false));
    assert_eq!(eval(r#"["validate/required", 0]"#), Value::Bool(true));
}

#[test]
fn test_validate_string() {
    assert_eq!(eval(r#"["validate/string", "hello"]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/string", 123]"#), Value::Bool(false));
}

#[test]
fn test_validate_number() {
    assert_eq!(eval(r#"["validate/number", 123]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/number", "hello"]"#), Value::Bool(false));
}

#[test]
fn test_validate_boolean() {
    assert_eq!(eval(r#"["validate/boolean", true]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/boolean", false]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/boolean", "true"]"#), Value::Bool(false));
}

#[test]
fn test_validate_array() {
    assert_eq!(eval(r#"["validate/array", [1, 2, 3]]"#), Value::Bool(true));
    assert_eq!(
        eval(r#"["validate/array", "not array"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_validate_object() {
    assert_eq!(eval(r#"["validate/object", {"a": 1}]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/object", [1, 2]]"#), Value::Bool(false));
}

#[test]
fn test_validate_email() {
    assert_eq!(
        eval(r#"["validate/email", "test@example.com"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/email", "invalid-email"]"#),
        Value::Bool(false)
    );
    assert_eq!(
        eval(r#"["validate/email", ["quote", "\"@example.com\""]]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_validate_url() {
    assert_eq!(
        eval(r#"["validate/url", "https://example.com"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/url", "http://test.org/path"]"#),
        Value::Bool(true)
    );
    assert_eq!(eval(r#"["validate/url", "not-a-url"]"#), Value::Bool(false));
}

#[test]
fn test_validate_min_length() {
    assert_eq!(
        eval(r#"["validate/minLength", "hello", 3]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/minLength", "hi", 3]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_validate_max_length() {
    assert_eq!(
        eval(r#"["validate/maxLength", "hello", 10]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/maxLength", "hello world", 5]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_validate_pattern() {
    assert_eq!(
        eval(r#"["validate/pattern", "hello123", "123"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/pattern", "hello", "xyz"]"#),
        Value::Bool(false)
    );
}

#[test]
fn validate_checkers_raise_on_a_wrong_kind_while_the_type_predicates_stay_total() {
    assert!(eval_err(r#"["validate/pattern", null, "a"]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["validate/pattern", "a", 1]"#).contains("Type mismatch"));
    assert_eq!(eval(r#"["validate/pattern", "a", "a"]"#), Value::Bool(true));
    assert!(eval_err(r#"["validate/check", 5, {"a": [{"rule": "required"}]}]"#).contains("expected object"));
    assert!(eval_err(r#"["validate/check", {"a": 1}, {"a": [{"rule": "minLength", "args": [2]}]}]"#).contains("Type mismatch"));
    let failed = eval(r#"["validate/check", {}, {"age": [{"rule": "required"}, {"rule": "min", "args": [18]}]}]"#);
    assert_eq!(failed, eval(r#"{"valid": false, "errors": ["age: required validation failed"]}"#));
    assert_eq!(
        eval(r#"["validate/check", {"age": null}, {"age": [{"rule": "min", "args": [18]}]}]"#),
        eval(r#"{"valid": true, "errors": []}"#)
    );
    assert!(eval_err(r#"["validate/check", {"age": "x"}, {"age": [{"rule": "min", "args": [18]}]}]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["validate/check", {"a": "xy"}, {"a": [{"rule": "minLength", "args": ["2"]}]}]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["validate/check", {"a": "xy"}, null]"#).contains("rules by field"));
    assert_eq!(
        eval(r#"["validate/check", {"a": "xy"}, {"a": [{"rule": "minLength", "args": [2]}, {"rule": "string"}]}]"#),
        eval(r#"{"valid": true, "errors": []}"#)
    );
    assert_eq!(eval(r#"["validate/string", null]"#), Value::Bool(false));
}

#[test]
fn format_and_time_text_operands_are_strings_only() {
    assert!(eval_err(r#"["format/currency", 1, null]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["format/list", null]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["format/phone", null]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["format/phone", "5551234567", 1]"#).contains("Type mismatch"));
    assert_eq!(eval(r#"["format/list", ["a", "b"]]"#), Value::string("a and b"));
    assert_eq!(eval(r#"["format/phone", "5551234567"]"#), Value::string("(555) 123-4567"));
    assert!(eval_err(r#"["time/valid", null]"#).contains("Type mismatch"));
    assert_eq!(eval(r#"["time/valid", "2024-01-18"]"#), Value::Bool(true));
    assert!(eval_err(r#"["time/format", "1970-01-01", null]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["time/add", "1970-01-01T00:00:00Z", 1, 5]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["time/add", "1970-01-01T00:00:00Z", 1.5, "month"]"#).contains("whole amount"));
    assert_eq!(
        eval(r#"["time/add", "1970-01-01T00:00:00Z", 1.5, "second"]"#),
        Value::string("1970-01-01T00:00:01.500Z")
    );
}

// =========================================================================
// Phase 3.1: Array Advanced
// =========================================================================

#[test]
fn test_array_prepend() {
    assert_eq!(
        eval(r#"["array/prepend", [2, 3], 1]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0)
        ])
    );
    assert_eq!(
        eval(r#"["array/prepend", [], "first"]"#),
        Value::array(vec![Value::String(("first".to_string()).into())])
    );
}

#[test]
fn test_array_insert() {
    assert_eq!(
        eval(r#"["array/insert", [1, 3], 1, 2]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0)
        ])
    );
    assert_eq!(
        eval(r#"["array/insert", ["a", "c"], 1, "b"]"#),
        Value::array(vec![
            Value::String(("a".to_string()).into()),
            Value::String(("b".to_string()).into()),
            Value::String(("c".to_string()).into())
        ])
    );
}

#[test]
fn test_array_remove() {
    assert_eq!(
        eval(r#"["array/remove", [1, 2, 3], 1]"#),
        Value::array(vec![Value::Number(1.0), Value::Number(3.0)])
    );
    assert_eq!(
        eval(r#"["array/remove", ["a", "b", "c"], 0]"#),
        Value::array(vec![
            Value::String(("b".to_string()).into()),
            Value::String(("c".to_string()).into())
        ])
    );
}

#[test]
fn test_array_reverse() {
    assert_eq!(
        eval(r#"["array/reverse", [1, 2, 3]]"#),
        Value::array(vec![
            Value::Number(3.0),
            Value::Number(2.0),
            Value::Number(1.0)
        ])
    );
    assert_eq!(
        eval(r#"["array/reverse", ["a", "b", "c"]]"#),
        Value::array(vec![
            Value::String(("c".to_string()).into()),
            Value::String(("b".to_string()).into()),
            Value::String(("a".to_string()).into())
        ])
    );
}

#[test]
fn test_array_flatten() {
    // One-level flatten
    assert_eq!(
        eval(r#"["array/flatten", [[1, 2], [3, 4]]]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0),
            Value::Number(4.0)
        ])
    );
}

#[test]
fn test_array_zip() {
    let result = eval(r#"["array/zip", [1, 2], ["a", "b"]]"#);
    if let Value::Array(arr) = result {
        assert_eq!(arr.len(), 2);
        if let Value::Array(first) = arr.view().get(0).unwrap().into_owned() {
            assert_eq!(first.view().get(0).unwrap().into_owned(), Value::Number(1.0));
            assert_eq!(first.view().get(1).unwrap().into_owned(), Value::string("a"));
        }
    }
}

#[test]
fn test_array_zip_unequal_lengths_pairs_to_the_shorter() {
    assert_eq!(
        eval(r#"["array/zip", [1, 2, 3], ["a", "b"]]"#),
        Value::array(vec![
            Value::array(vec![Value::Number(1.0), Value::string("a")]),
            Value::array(vec![Value::Number(2.0), Value::string("b")]),
        ])
    );
    assert_eq!(eval(r#"["array/zip", [1], []]"#), Value::array(vec![]));
}

#[test]
fn test_array_find_index() {
    assert_eq!(
        eval(r#"["array/findIndex", [1, 2, 3, 4], ["fn", ["x"], [">", "@x", 2]]]"#),
        Value::Number(2.0)
    );
    assert_eq!(
        eval(r#"["array/findIndex", [1, 2], ["fn", ["x"], [">", "@x", 10]]]"#),
        Value::Number(-1.0)
    );
}

#[test]
fn test_array_avg() {
    assert_eq!(eval(r#"["array/avg", [2, 4, 6]]"#), Value::Number(4.0));
    assert_eq!(
        eval(r#"["array/avg", [10, 20, 30, 40]]"#),
        Value::Number(25.0)
    );
}

#[test]
fn test_array_group_by() {
    let result = eval(
        r#"["array/groupBy", [{"type": "a", "v": 1}, {"type": "b", "v": 2}, {"type": "a", "v": 3}], ["fn", ["x"], ["object/get", "@x", "type"]]]"#,
    );
    if let Value::Object(obj) = result {
        assert!(obj.contains_key("a"));
        assert!(obj.contains_key("b"));
        if let Some(Value::Array(a_items)) = obj.get("a") {
            assert_eq!(a_items.len(), 2);
        }
    }
}

#[test]
fn test_array_take() {
    assert_eq!(
        eval(r#"["array/take", [1, 2, 3, 4, 5], 3]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0)
        ])
    );
    assert_eq!(
        eval(r#"["array/take", [1, 2], 5]"#),
        Value::array(vec![Value::Number(1.0), Value::Number(2.0)])
    );
}

#[test]
fn test_array_drop() {
    assert_eq!(
        eval(r#"["array/drop", [1, 2, 3, 4, 5], 2]"#),
        Value::array(vec![
            Value::Number(3.0),
            Value::Number(4.0),
            Value::Number(5.0)
        ])
    );
    assert_eq!(eval(r#"["array/drop", [1, 2], 5]"#), Value::array(vec![]));
}

#[test]
fn test_array_range() {
    assert_eq!(
        eval(r#"["array/range", 1, 5]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0),
            Value::Number(4.0)
        ])
    );
    assert_eq!(
        eval(r#"["array/range", 0, 3]"#),
        Value::array(vec![
            Value::Number(0.0),
            Value::Number(1.0),
            Value::Number(2.0)
        ])
    );
}

// =========================================================================
// Phase 3.2: String Advanced
// =========================================================================

#[test]
fn test_str_slice() {
    assert_eq!(
        eval(r#"["str/slice", "hello world", 0, 5]"#),
        Value::string("hello")
    );
    assert_eq!(eval(r#"["str/slice", "hello", 2]"#), Value::string("llo"));
}

#[test]
fn test_str_pad_start() {
    assert_eq!(
        eval(r#"["str/padStart", "5", 3, "0"]"#),
        Value::string("005")
    );
    assert_eq!(
        eval(r#"["str/padStart", "hello", 10, "-"]"#),
        Value::string("-----hello")
    );
}

#[test]
fn test_str_pad_end() {
    assert_eq!(eval(r#"["str/padEnd", "5", 3, "0"]"#), Value::string("500"));
    assert_eq!(
        eval(r#"["str/padEnd", "hi", 5, "."]"#),
        Value::string("hi...")
    );
}

#[test]
fn test_str_capitalize() {
    assert_eq!(
        eval(r#"["str/capitalize", "hello"]"#),
        Value::string("Hello")
    );
    assert_eq!(
        eval(r#"["str/capitalize", "WORLD"]"#),
        Value::string("World")
    );
}

#[test]
fn test_str_truncate() {
    assert_eq!(
        eval(r#"["str/truncate", "hello world", 5]"#),
        Value::string("hello...")
    );
    assert_eq!(eval(r#"["str/truncate", "hi", 10]"#), Value::string("hi"));
}

// =========================================================================
// Phase 3.3: Object Advanced
// =========================================================================

#[test]
fn test_object_from_entries() {
    let result = eval(r#"["object/fromEntries", [["a", 1], ["b", 2]]]"#);
    if let Value::Object(obj) = result {
        assert_eq!(obj.get("a"), Some(&Value::Number(1.0)));
        assert_eq!(obj.get("b"), Some(&Value::Number(2.0)));
    }
}

#[test]
fn test_object_deep_merge() {
    let result = eval(r#"["object/deepMerge", {"a": {"x": 1}}, {"a": {"y": 2}, "b": 3}]"#);
    if let Value::Object(obj) = result {
        if let Some(Value::Object(a)) = obj.get("a") {
            assert_eq!(a.get("x"), Some(&Value::Number(1.0)));
            assert_eq!(a.get("y"), Some(&Value::Number(2.0)));
        }
        assert_eq!(obj.get("b"), Some(&Value::Number(3.0)));
    }
}

#[test]
fn test_object_pick() {
    let result = eval(r#"["object/pick", {"a": 1, "b": 2, "c": 3}, ["a", "c"]]"#);
    if let Value::Object(obj) = result {
        assert_eq!(obj.len(), 2);
        assert_eq!(obj.get("a"), Some(&Value::Number(1.0)));
        assert_eq!(obj.get("c"), Some(&Value::Number(3.0)));
        assert_eq!(obj.get("b"), None);
    }
}

#[test]
fn test_object_diff_names_changed_fields() {
    let result = eval(r#"["object/diff", {"status": "todo", "hours": 2, "same": [1]}, {"status": "done", "hours": 3, "same": [1]}]"#);
    let json = orbital_core_base::json_value::value_json_string(&result, false);
    assert_eq!(
        json,
        r#"[{"field":"status","before":"\"todo\"","after":"\"done\""},{"field":"hours","before":"2","after":"3"}]"#
    );
}

#[test]
fn test_object_diff_one_sided_key_shows_null() {
    let result = eval(r#"["object/diff", {"a": 1}, {"a": 1, "b": ["x"]}]"#);
    let json = orbital_core_base::json_value::value_json_string(&result, false);
    assert_eq!(json, r#"[{"field":"b","before":"null","after":"[\"x\"]"}]"#);
}

#[test]
fn test_object_diff_equal_and_null_are_empty() {
    let same = eval(r#"["object/diff", {"a": {"n": [1, 2]}}, {"a": {"n": [1, 2]}}]"#);
    assert_eq!(orbital_core_base::json_value::value_json_string(&same, false), "[]");
    let nulls = eval(r#"["object/diff", null, null]"#);
    assert_eq!(orbital_core_base::json_value::value_json_string(&nulls, false), "[]");
}

#[test]
fn test_object_omit() {
    let result = eval(r#"["object/omit", {"a": 1, "b": 2, "c": 3}, ["b"]]"#);
    if let Value::Object(obj) = result {
        assert_eq!(obj.len(), 2);
        assert_eq!(obj.get("a"), Some(&Value::Number(1.0)));
        assert_eq!(obj.get("c"), Some(&Value::Number(3.0)));
        assert_eq!(obj.get("b"), None);
    }
}

#[test]
fn test_object_map_values() {
    let result = eval(r#"["object/mapValues", {"a": 1, "b": 2}, ["fn", ["v"], ["*", "@v", 2]]]"#);
    if let Value::Object(obj) = result {
        assert_eq!(obj.get("a"), Some(&Value::Number(2.0)));
        assert_eq!(obj.get("b"), Some(&Value::Number(4.0)));
    }
}

#[test]
fn test_object_filter() {
    let result =
        eval(r#"["object/filter", {"a": 1, "b": 5, "c": 3}, ["fn", ["k", "v"], [">", "@v", 2]]]"#);
    if let Value::Object(obj) = result {
        assert_eq!(obj.len(), 2);
        assert!(obj.contains_key("b"));
        assert!(obj.contains_key("c"));
    }
}

// =========================================================================
// Phase 3.4: Math Advanced
// =========================================================================

#[test]
fn test_math_sign() {
    assert_eq!(eval(r#"["math/sign", 5]"#), Value::Number(1.0));
    assert_eq!(eval(r#"["math/sign", -3]"#), Value::Number(-1.0));
    assert_eq!(eval(r#"["math/sign", 0]"#), Value::Number(0.0));
}

#[test]
fn test_math_lerp() {
    assert_eq!(eval(r#"["math/lerp", 0, 10, 0.5]"#), Value::Number(5.0));
    assert_eq!(eval(r#"["math/lerp", 0, 100, 0.25]"#), Value::Number(25.0));
}

#[test]
fn test_math_map() {
    // Map 5 from range [0,10] to range [0,100] should give 50
    assert_eq!(
        eval(r#"["math/map", 5, 0, 10, 0, 100]"#),
        Value::Number(50.0)
    );
    // Map 0 from range [0,10] to range [50,100] should give 50
    assert_eq!(
        eval(r#"["math/map", 0, 0, 10, 50, 100]"#),
        Value::Number(50.0)
    );
}

// =========================================================================
// Phase 3.5: Time Advanced
// =========================================================================

#[test]
fn test_time_year() {
    // 2020-06-15 00:00:00 UTC = "2020-06-15" ms
    assert_eq!(
        eval(r#"["time/year", "2020-06-15"]"#),
        Value::Number(2020.0)
    );
}

#[test]
fn test_time_month() {
    // 2020-06-15 00:00:00 UTC = "2020-06-15" ms (June = 6)
    assert_eq!(eval(r#"["time/month", "2020-06-15"]"#), Value::Number(6.0));
}

#[test]
fn test_time_day() {
    // 2020-06-15 00:00:00 UTC = "2020-06-15" ms
    assert_eq!(eval(r#"["time/day", "2020-06-15"]"#), Value::Number(15.0));
}

#[test]
fn test_time_weekday() {
    // 2020-06-15 was a Monday = 1
    assert_eq!(
        eval(r#"["time/weekday", "2020-06-15"]"#),
        Value::Number(1.0)
    );
}

#[test]
fn test_time_hour() {
    // 2020-06-15 14:30:00 UTC = "2020-06-15T14:30:00Z" ms
    assert_eq!(eval(r#"["time/hour", "2020-06-15T14:30:00Z"]"#), Value::Number(14.0));
}

#[test]
fn test_time_minute() {
    // 2020-06-15 14:30:00 UTC = "2020-06-15T14:30:00Z" ms
    assert_eq!(
        eval(r#"["time/minute", "2020-06-15T14:30:00Z"]"#),
        Value::Number(30.0)
    );
}

#[test]
fn test_time_second() {
    // 2020-06-15 14:30:45 UTC = "2020-06-15T14:30:45Z" ms
    assert_eq!(
        eval(r#"["time/second", "2020-06-15T14:30:45Z"]"#),
        Value::Number(45.0)
    );
}

#[test]
fn test_time_is_between() {
    // Check if time is between two other times
    assert_eq!(
        eval(r#"["time/isBetween", "2020-06-15T00:00:00Z", "2020-06-12T22:13:20Z", "2020-06-24T12:00:00Z"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["time/isBetween", "2020-05-20T18:40:00Z", "2020-06-12T22:13:20Z", "2020-06-24T12:00:00Z"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_time_is_same() {
    // Same day check - both timestamps are 2020-06-15
    assert_eq!(
        eval(r#"["time/isSame", "2020-06-15T00:00:00Z", "2020-06-15T14:30:00Z", "day"]"#),
        Value::Bool(true)
    );
    // Different days
    assert_eq!(
        eval(r#"["time/isSame", "2020-06-15", "2020-06-16", "day"]"#),
        Value::Bool(false)
    );
}

// =========================================================================
// Phase 3.6: Validation Advanced
// =========================================================================

#[test]
fn test_validate_uuid() {
    assert_eq!(
        eval(r#"["validate/uuid", "550e8400-e29b-41d4-a716-446655440000"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/uuid", "not-a-uuid"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_validate_date() {
    assert_eq!(
        eval(r#"["validate/date", "2024-01-15"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/date", "2024/01/15"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/date", "not-a-date"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_validate_length() {
    assert_eq!(
        eval(r#"["validate/length", "hello", 5]"#),
        Value::Bool(true)
    );
    assert_eq!(eval(r#"["validate/length", "hi", 5]"#), Value::Bool(false));
    assert_eq!(
        eval(r#"["validate/length", [1, 2, 3], 3]"#),
        Value::Bool(true)
    );
}

#[test]
fn test_validate_range() {
    assert_eq!(eval(r#"["validate/range", 5, 1, 10]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/range", 15, 1, 10]"#), Value::Bool(false));
    assert_eq!(eval(r#"["validate/range", 0, 1, 10]"#), Value::Bool(false));
}

#[test]
fn test_validate_one_of() {
    assert_eq!(
        eval(r#"["validate/oneOf", "a", ["a", "b", "c"]]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/oneOf", "d", ["a", "b", "c"]]"#),
        Value::Bool(false)
    );
    assert_eq!(
        eval(r#"["validate/oneOf", 2, [1, 2, 3]]"#),
        Value::Bool(true)
    );
}

#[test]
fn test_validate_equals() {
    assert_eq!(
        eval(r#"["validate/equals", "hello", "hello"]"#),
        Value::Bool(true)
    );
    assert_eq!(eval(r#"["validate/equals", 5, 5]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/equals", "a", "b"]"#), Value::Bool(false));
}

// =========================================================================
// Phase 4.1: Array Extras
// =========================================================================

#[test]
fn test_array_shuffle() {
    // Shuffle returns an array of the same length
    let result = eval_sealed(r#"["array/shuffle", [1, 2, 3, 4, 5]]"#);
    let Value::Array(arr) = result else { panic!("an array") };
    assert_eq!(arr.len(), 5);
}

#[test]
fn test_array_reject() {
    // Reject keeps elements that DON'T match the predicate
    assert_eq!(
        eval(r#"["array/reject", [1, 2, 3, 4, 5], ["fn", ["x"], [">", "@x", 3]]]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0)
        ])
    );
}

#[test]
fn test_array_partition() {
    let result = eval(r#"["array/partition", [1, 2, 3, 4, 5], ["fn", ["x"], [">", "@x", 3]]]"#);
    if let Value::Array(arr) = result {
        assert_eq!(arr.len(), 2);
        // First array: matches (> 3)
        if let Value::Array(matches) = arr.view().get(0).unwrap().into_owned() {
            assert_eq!(matches.len(), 2); // 4, 5
        }
        // Second array: non-matches (<= 3)
        if let Value::Array(non_matches) = arr.view().get(1).unwrap().into_owned() {
            assert_eq!(non_matches.len(), 3); // 1, 2, 3
        }
    }
}

#[test]
fn test_array_take_last() {
    assert_eq!(
        eval(r#"["array/takeLast", [1, 2, 3, 4, 5], 2]"#),
        Value::array(vec![Value::Number(4.0), Value::Number(5.0)])
    );
    assert_eq!(
        eval(r#"["array/takeLast", [1, 2], 5]"#),
        Value::array(vec![Value::Number(1.0), Value::Number(2.0)])
    );
}

#[test]
fn test_array_drop_last() {
    assert_eq!(
        eval(r#"["array/dropLast", [1, 2, 3, 4, 5], 2]"#),
        Value::array(vec![
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(3.0)
        ])
    );
    assert_eq!(
        eval(r#"["array/dropLast", [1, 2], 5]"#),
        Value::array(vec![])
    );
}

// =========================================================================
// Phase 4.2: String Extras
// =========================================================================

#[test]
fn test_str_trim_start() {
    assert_eq!(
        eval(r#"["str/trimStart", "  hello  "]"#),
        Value::string("hello  ")
    );
}

#[test]
fn test_str_trim_end() {
    assert_eq!(
        eval(r#"["str/trimEnd", "  hello  "]"#),
        Value::string("  hello")
    );
}

#[test]
fn test_str_repeat() {
    assert_eq!(eval(r#"["str/repeat", "ab", 3]"#), Value::string("ababab"));
}

#[test]
fn test_str_reverse() {
    assert_eq!(eval(r#"["str/reverse", "hello"]"#), Value::string("olleh"));
}

#[test]
fn test_str_title_case() {
    assert_eq!(
        eval(r#"["str/titleCase", "hello world"]"#),
        Value::string("Hello World")
    );
}

#[test]
fn test_str_camel_case() {
    assert_eq!(
        eval(r#"["str/camelCase", "hello-world"]"#),
        Value::string("helloWorld")
    );
    assert_eq!(
        eval(r#"["str/camelCase", "Hello World"]"#),
        Value::string("helloWorld")
    );
}

#[test]
fn test_str_kebab_case() {
    assert_eq!(
        eval(r#"["str/kebabCase", "helloWorld"]"#),
        Value::string("hello-world")
    );
    assert_eq!(
        eval(r#"["str/kebabCase", "Hello World"]"#),
        Value::string("hello-world")
    );
}

#[test]
fn test_str_snake_case() {
    assert_eq!(
        eval(r#"["str/snakeCase", "helloWorld"]"#),
        Value::string("hello_world")
    );
    assert_eq!(
        eval(r#"["str/snakeCase", "Hello World"]"#),
        Value::string("hello_world")
    );
}

#[test]
fn g_cross_452_snake_and_kebab_case_keep_an_all_caps_word_whole() {
    assert_eq!(eval(r#"["str/snakeCase", "TOOL_CHOSEN"]"#), Value::string("tool_chosen"));
    assert_eq!(eval(r#"["str/snakeCase", "toolChosen"]"#), Value::string("tool_chosen"));
    assert_eq!(eval(r#"["str/snakeCase", "HTTPServer"]"#), Value::string("http_server"));
    assert_eq!(eval(r#"["str/kebabCase", "TOOL_CHOSEN"]"#), Value::string("tool-chosen"));
    assert_eq!(eval(r#"["str/kebabCase", "item2Name"]"#), Value::string("item2-name"));
}

#[test]
fn default_answers_the_fallback_only_for_null_and_evaluates_it_only_then() {
    assert_eq!(eval(r#"["default", null, "fallback"]"#), Value::string("fallback"));
    assert_eq!(eval(r#"["default", "", "fallback"]"#), Value::string(""), "an empty string is present");
    assert_eq!(eval(r#"["default", 0, 42]"#), Value::Number(0.0), "zero is present");
    assert_eq!(eval(r#"["default", 10, ["no/such-op"]]"#), Value::Number(10.0));
    assert!(eval_err(r#"["default", null, ["no/such-op"]]"#).contains("no/such-op"));
}

// =========================================================================
// Phase 4.3: Object Extras
// =========================================================================

#[test]
fn test_object_map_keys() {
    let result = eval(
        r#"["object/mapKeys", {"a": 1, "b": 2}, ["fn", ["k"], ["str/concat", "prefix_", "@k"]]]"#,
    );
    if let Value::Object(obj) = result {
        assert!(obj.contains_key("prefix_a"));
        assert!(obj.contains_key("prefix_b"));
    }
}

#[test]
fn test_object_equals() {
    assert_eq!(
        eval(r#"["object/equals", {"a": 1}, {"a": 1}]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["object/equals", {"a": 1}, {"a": 2}]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_object_clone() {
    let result = eval(r#"["object/clone", {"a": 1, "b": 2}]"#);
    if let Value::Object(obj) = result {
        assert_eq!(obj.get("a"), Some(&Value::Number(1.0)));
        assert_eq!(obj.get("b"), Some(&Value::Number(2.0)));
    }
}

#[test]
fn test_object_deep_clone() {
    let result = eval(r#"["object/deepClone", {"a": {"nested": 1}}]"#);
    if let Value::Object(obj) = result {
        if let Some(Value::Object(nested)) = obj.get("a") {
            assert_eq!(nested.get("nested"), Some(&Value::Number(1.0)));
        }
    }
}

// =========================================================================
// Phase 4.4: Math Extras
// =========================================================================

#[test]
fn test_math_random() {
    let Value::Number(n) = eval_sealed(r#"["math/random"]"#) else { panic!("a number") };
    assert!((0.0..=1.0).contains(&n));
}

#[test]
fn g_orbital_core_120_math_random_calls_in_one_millisecond_are_not_all_equal() {
    let ctx = sealed_ctx();
    let draws: Vec<u64> = (0..200)
        .map(|_| match eval_with_ctx(r#"["math/random"]"#, &ctx) {
            Value::Number(n) => n.to_bits(),
            other => panic!("expected a number, got {other:?}"),
        })
        .collect();
    let distinct = draws.iter().collect::<std::collections::BTreeSet<_>>().len();
    assert!(distinct > 100, "200 back-to-back draws gave only {distinct} distinct values: the seed is the millisecond clock");
}

#[test]
fn g_orbital_core_120_math_random_in_consecutive_milliseconds_is_not_nearly_identical() {
    let ctx = sealed_ctx();
    let draw = || match eval_with_ctx(r#"["math/random"]"#, &ctx) {
        Value::Number(n) => n,
        other => panic!("expected a number, got {other:?}"),
    };
    let first = draw();
    std::thread::sleep(std::time::Duration::from_millis(3));
    let second = draw();
    assert!(
        (first - second).abs() > 1e-6,
        "draws a few ms apart differ by {} (an LCG step on the clock moves the result by about 6e-11 per ms)",
        (first - second).abs()
    );
}

#[test]
fn g_orbital_core_120_random_int_and_shuffle_repeat_within_one_millisecond() {
    let ctx = sealed_ctx();
    let ints: std::collections::BTreeSet<String> =
        (0..200).map(|_| format!("{:?}", eval_with_ctx(r#"["math/randomInt", 0, 999999]"#, &ctx))).collect();
    assert!(ints.len() > 100, "200 randomInt draws gave {} distinct values", ints.len());
    let shuffles: std::collections::BTreeSet<String> =
        (0..200).map(|_| format!("{:?}", eval_with_ctx(r#"["array/shuffle", [1,2,3,4,5,6,7,8,9,10,11,12]]"#, &ctx))).collect();
    assert!(shuffles.len() > 100, "200 shuffles of 12 items gave {} distinct orders", shuffles.len());
}

#[test]
fn g_orbital_core_120_control_random_stays_in_range() {
    for _ in 0..50 {
        let Value::Number(n) = eval_sealed(r#"["math/random"]"#) else { panic!("number") };
        assert!((0.0..=1.0).contains(&n));
        let Value::Int(i) = eval_sealed(r#"["math/randomInt", 3, 9]"#) else { panic!("int") };
        assert!((3..=9).contains(&i));
    }
}

#[test]
fn g_orbital_core_120_a_random_draw_with_no_sealed_context_is_an_error() {
    for call in [
        r#"["math/random"]"#,
        r#"["math/randomInt", 1, 10]"#,
        r#"["math/randomInt", 3, 3]"#,
        r#"["array/shuffle", [1, 2, 3]]"#,
    ] {
        let message = eval_err(call);
        assert!(message.contains("no sealed-output boundary"), "{call}: {message}");
    }
}

#[test]
fn g_orbital_core_120_control_a_sealed_seed_answers_the_same_value_every_time() {
    let draws = |byte: u8| {
        let ctx = fixed_seed_ctx(byte);
        [
            eval_with_ctx(r#"["math/random"]"#, &ctx),
            eval_with_ctx(r#"["math/randomInt", 0, 999999]"#, &ctx),
            eval_with_ctx(r#"["array/shuffle", [1,2,3,4,5,6,7,8,9,10,11,12]]"#, &ctx),
        ]
    };
    assert_eq!(draws(7), draws(7));
    assert_ne!(draws(7), draws(8));
}

#[test]
fn test_math_random_int() {
    let Value::Int(n) = eval_sealed(r#"["math/randomInt", 1, 10]"#) else { panic!("an int") };
    assert!((1..=10).contains(&n));
}

// =========================================================================
// Phase 4.5: Time Extras
// =========================================================================

#[test]
fn test_time_is_past() {
    // A timestamp from year 2000 should be in the past
    assert_eq!(eval(r#"["time/isPast", "2000-01-01T00:00:00Z"]"#), Value::Bool(true));
}

#[test]
fn test_time_is_future() {
    // A timestamp from year 2100 should be in the future
    assert_eq!(
        eval(r#"["time/isFuture", "2100-01-01T00:00:00Z"]"#),
        Value::Bool(true)
    );
}

#[test]
fn test_time_duration() {
    // 3661 seconds = 1h 1m 1s
    assert_eq!(
        eval(r#"["time/duration", 3661000]"#),
        Value::string("1h 1m 1s")
    );
    // 90061 seconds = 1d 1h 1m 1s
    assert_eq!(
        eval(r#"["time/duration", 90061000]"#),
        Value::string("1d 1h 1m 1s")
    );
}

// =========================================================================
// Phase 4.6: Validation Extras
// =========================================================================

#[test]
fn test_validate_phone() {
    assert_eq!(
        eval(r#"["validate/phone", "+1 (555) 123-4567"]"#),
        Value::Bool(true)
    );
    assert_eq!(eval(r#"["validate/phone", "1234567"]"#), Value::Bool(true));
    assert_eq!(eval(r#"["validate/phone", "123"]"#), Value::Bool(false)); // Too short
}

#[test]
fn test_validate_credit_card() {
    // Valid test card number (Visa test)
    assert_eq!(
        eval(r#"["validate/creditCard", "4111111111111111"]"#),
        Value::Bool(true)
    );
    // Invalid (fails Luhn)
    assert_eq!(
        eval(r#"["validate/creditCard", "1234567890123456"]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_validate_none_of() {
    assert_eq!(
        eval(r#"["validate/noneOf", "d", ["a", "b", "c"]]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["validate/noneOf", "a", ["a", "b", "c"]]"#),
        Value::Bool(false)
    );
}

#[test]
fn test_validate_check() {
    let Value::Object(passed) = eval(r#"["validate/check", {"n": 10}, {"n": [{"rule": "number"}]}]"#)
    else {
        panic!("not an object")
    };
    assert_eq!(passed["valid"], Value::Bool(true));
    let Value::Object(failed) = eval(r#"["validate/check", {"n": "x"}, {"n": [{"rule": "number"}]}]"#)
    else {
        panic!("not an object")
    };
    assert_eq!(failed["valid"], Value::Bool(false));
    assert!(
        eval_err(r#"["validate/check", {}, ["fn", ["x"], [">", "@x", 5]]]"#)
            .contains("rules by field")
    );
}

// ========================================================================
// Raw-body callbacks: the names a callback without `(fn …)` is evaluated
// with. The compiler lowers a raw body to a lambda over exactly these names,
// so each row pins the contract to what this evaluator actually binds.
// ========================================================================

fn nums(values: &[f64]) -> Value {
    Value::Array(values.iter().map(|n| Value::Number(*n)).collect())
}

// EXEC-EVAL-9b: a lambda sees only the parameters it declares.
#[test]
fn a_map_lambda_reads_the_index_only_when_it_declares_it() {
    let undeclared = eval(r#"["array/map", [10, 20], ["fn", "m", {"v": "@m", "position": "@index"}]]"#);
    for row in undeclared.as_list().expect("array") {
        assert_eq!(row.as_object().and_then(|o| o.get("position")), Some(&Value::Null), "an undeclared `@index` is unbound");
    }
    let out = eval(r#"["array/map", [10, 20], ["fn", ["m", "index"], {"v": "@m", "position": "@index"}]]"#);
    let rows = out.as_list().expect("array");
    assert_eq!(
        rows.get(0).unwrap().as_object().and_then(|o| o.get("position")),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        rows.get(1).unwrap().as_object().and_then(|o| o.get("position")),
        Some(&Value::Number(1.0))
    );
    // Control: a named index param binds it too; the raw-body form is retired.
    assert_eq!(
        eval(r#"["array/map", [10, 20], ["fn", ["m", "i"], ["+", "@m", "@i"]]]"#),
        nums(&[10.0, 21.0])
    );
    assert!(eval_err(r#"["array/map", [10, 20], ["+", "@item", "@index"]]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["array/map", [10, 20], 3]"#).contains("expected function"));
}

#[test]
fn group_by_a_field_name() {
    // std-graphs groups rows by a declared field (`["array/groupBy", @rows, "stage"]`).
    let out = eval(r#"["array/groupBy", [{"stage": "a"}, {"stage": "b"}, {"stage": "a"}], "stage"]"#);
    let groups = out.as_object().expect("object");
    assert_eq!(groups.get("a").and_then(|v| v.as_list()).map(|v| v.len()), Some(2));
    assert_eq!(groups.get("b").and_then(|v| v.as_list()).map(|v| v.len()), Some(1));
    assert!(
        eval_err(r#"["array/groupBy", [{"stage": "a"}, {"x": 1}], "stage"]"#).contains("no `stage` key"),
        "an item without the key is refused, never grouped under \"undefined\""
    );
}

#[test]
fn control_group_by_a_key_function_still_works() {
    let out = eval(r#"["array/groupBy", [1, 2, 3, 4], ["fn", "n", ["if", ["=", ["%", "@n", 2], 0], "even", "odd"]]]"#);
    let groups = out.as_object().expect("object");
    assert_eq!(groups.len(), 2);
    assert!(
        eval_err(r#"["array/groupBy", [1, 2, 3, 4], ["fn", "n", ["%", "@n", 2]]]"#)
            .contains("expected string, got int"),
        "a key function returns text"
    );
}

#[test]
fn raw_callback_params_match_what_the_evaluator_binds() {
    use super::operators::raw_callback_params;
    assert_eq!(
        raw_callback_params("array/map"),
        Some(&["item", "index"][..])
    );
    assert_eq!(
        eval(r#"["array/map", [10, 20], ["fn", ["x", "i"], ["+", "@x", "@i"]]]"#),
        nums(&[10.0, 21.0])
    );

    assert_eq!(
        raw_callback_params("array/filter"),
        Some(&["item", "index"][..])
    );
    assert_eq!(
        eval(r#"["array/filter", [1, 2, 3], ["fn", "x", [">", "@x", 1]]]"#),
        nums(&[2.0, 3.0])
    );
    assert!(eval_err(r#"["array/filter", [1, 2, 3], [">", "@item", 1]]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["array/filter", [1, 2, 3], true]"#).contains("expected function"));
    // A `(fn …)` that names only the element does not see the index (G-ORBITAL-CORE-205).
    assert!(eval_err(r#"["array/filter", [10, 20, 30], ["fn", "b", ["<", "@index", 2]]]"#).contains("Type mismatch"));
    assert_eq!(
        eval(r#"["array/filter", [10, 20, 30], ["fn", ["b", "i"], ["<", "@i", 2]]]"#),
        nums(&[10.0, 20.0]),
        "a second named parameter is the index too"
    );

    assert_eq!(
        raw_callback_params("array/reduce"),
        Some(&["acc", "item"][..])
    );
    assert_eq!(
        eval(r#"["array/reduce", [1, 2, 3], 10, ["fn", ["a", "x"], ["+", "@a", "@x"]]]"#),
        Value::Number(16.0)
    );

    for (op, expr, expected) in [
        (
            "array/count",
            r#"["array/count", [5, 6, 7], ["fn", ["x", "i"], [">", "@i", 0]]]"#,
            Value::Number(2.0),
        ),
        (
            "array/find",
            r#"["array/find", [5, 6, 7], ["fn", ["x", "i"], ["==", "@i", 1]]]"#,
            Value::Number(6.0),
        ),
        (
            "array/every",
            r#"["array/every", [5, 6], ["fn", ["x", "i"], [">", "@x", "@i"]]]"#,
            Value::Bool(true),
        ),
        (
            "array/some",
            r#"["array/some", [5, 6], ["fn", ["x", "i"], ["==", "@i", 1]]]"#,
            Value::Bool(true),
        ),
    ] {
        assert_eq!(
            raw_callback_params(op),
            Some(&["item", "index"][..]),
            "{op}"
        );
        assert_eq!(eval(expr), expected, "{op}");
    }

    // object/filter binds the key as `item` and the value as `index`.
    assert_eq!(
        raw_callback_params("object/filter"),
        Some(&["item", "index"][..])
    );
    let Value::Object(kept) = eval(
        r#"["object/filter", {"a": 1, "b": 2}, ["fn", ["k", "v"], ["and", ["==", "@k", "b"], ["==", "@v", 2]]]]"#,
    ) else {
        panic!("object/filter must return an object");
    };
    assert_eq!(kept.keys().collect::<Vec<_>>(), vec!["b"]);
}

#[test]
fn the_callback_index_is_the_parameter_the_evaluator_binds_as_index() {
    use super::operators::{callback_index_position, raw_callback_params};
    for op in [
        "array/map",
        "array/filter",
        "array/count",
        "array/find",
        "array/every",
        "array/some",
    ] {
        let at = callback_index_position(op).unwrap_or_else(|| panic!("{op} has an index"));
        assert_eq!(
            raw_callback_params(op).map(|names| names[at]),
            Some("index"),
            "{op}"
        );
    }
    for op in [
        "array/reduce",
        "object/filter",
        "array/findIndex",
        "array/len",
    ] {
        assert_eq!(
            callback_index_position(op),
            None,
            "control: {op} hands its callback no numeric index"
        );
    }
}

#[test]
fn raw_callback_params_are_absent_for_retired_operator_aliases() {
    use super::operators::{get_operator, raw_callback_params};
    for alias in ["map", "filter", "fold", "count", "reduce", "find"] {
        assert!(get_operator(alias).is_none(), "{alias} is not an operator");
        assert_eq!(raw_callback_params(alias), None, "{alias}");
    }
    for canonical in [
        "array/map",
        "array/filter",
        "array/reduce",
        "array/count",
        "array/find",
    ] {
        assert!(
            raw_callback_params(canonical).is_some(),
            "control: {canonical}"
        );
    }
}

#[test]
fn operators_without_a_raw_body_form_have_no_raw_callback_params() {
    use super::operators::raw_callback_params;
    // These take only a real `(fn …)`; a non-callback operator has none at all.
    for op in [
        "array/findIndex",
        "array/groupBy",
        "array/reject",
        "array/partition",
        "object/mapValues",
        "object/mapKeys",
        "array/len",
        "+",
        "no/such-op",
    ] {
        assert_eq!(raw_callback_params(op), None, "{op}");
    }
    let expr: SExpression =
        from_json_str(r#"["array/findIndex", [1, 2], [">", "@item", 1]]"#).unwrap();
    assert!(
        Evaluator::new()
            .evaluate(&expr, &BindingContext::new())
            .is_err(),
        "findIndex rejects a raw body"
    );
}

/// The one `array/max` / `array/min` contract (G-CROSS-082): same-typed elements read through
/// `Value::to_number`, an optional field form reading `item[key]`, and `null` when nothing counts.
/// A list of unlike element types is refused (G-ORBITAL-CORE-014).
#[test]
fn array_max_and_min_follow_the_one_contract() {
    assert_eq!(eval(r#"["array/max", [3, 7, 1]]"#), Value::Number(7.0));
    assert_eq!(eval(r#"["array/min", [3, 7, 1]]"#), Value::Number(1.0));
    assert!(eval_err(r#"["array/max", ["3", "7"]]"#).contains("expected number, got string"));
    assert!(eval_err(r#"["array/min", [true, false]]"#).contains("expected number, got boolean"));
    assert_eq!(eval(r#"["array/max", []]"#), Value::Null);
    assert_eq!(
        eval(r#"["array/max", [{"price": 3}, {"price": 9}], "price"]"#),
        Value::Number(9.0)
    );
    assert_eq!(
        eval(r#"["array/min", [{"price": 3}, {"price": 9}], "price"]"#),
        Value::Number(3.0)
    );
    assert_eq!(
        eval(r#"["array/max", [{"name": "n"}], "price"]"#),
        Value::Null,
        "an absent field doesn't count"
    );
    for op in ["array/max", "array/min"] {
        let err = eval_err(&format!(r#"["{op}", [3, "7", true, "x"]]"#));
        assert!(
            err.contains("number") && err.contains("string"),
            "{op}: {err}"
        );
    }
}

fn names(v: Value) -> Vec<String> {
    let Value::Array(rows) = v else {
        panic!("expected a list")
    };
    rows.view().iter()
        .map(|r| {
            r.as_object()
                .and_then(|o| o.get("name"))
                .and_then(Value::as_str)
                .unwrap()
                .to_string()
        })
        .collect()
}

/// `str/collate` orders by the CLDR root collation: case-insensitive first, accents beside their letter.
#[test]
fn str_collate_orders_by_the_root_collation() {
    assert_eq!(
        eval(r#"["str/collate", "apple", "Banana"]"#),
        Value::Number(-1.0)
    );
    assert_eq!(
        eval(r#"["str/collate", "Banana", "apple"]"#),
        Value::Number(1.0)
    );
    assert_eq!(
        eval(r#"["str/collate", "\u00e9crou", "Zed"]"#),
        Value::Number(-1.0)
    );
    assert_eq!(
        eval(r#"["str/collate", "same", "same"]"#),
        Value::Number(0.0)
    );
    assert_eq!(
        eval(r#"["str/collate", "a", "A"]"#),
        Value::Number(-1.0),
        "lower case first at the third level"
    );
    assert!(eval_err(r#"["str/collate", null, "a"]"#).contains("Type mismatch"));
    let mistyped = eval_err(r#"["str/collate", 1, "a"]"#);
    assert!(
        mistyped.contains("string") && mistyped.contains("int"),
        "{mistyped}"
    );
    eval_err(r#"["str/collate", "a"]"#);
}

/// `str/collate-key` makes `array/sort` collate: `Banana, Zed, apple, écrou` sorts to `apple, Banana, écrou, Zed`.
#[test]
fn str_collate_key_sorts_by_collation() {
    let keyed = r#"["array/map", ["Banana", "Zed", "apple", "\u00e9crou"], ["fn", "n", {"name": "@n", "k": ["str/collate-key", "@n"]}]]"#;
    assert_eq!(
        names(eval(&format!(r#"["array/sort", {keyed}, "k"]"#))),
        ["apple", "Banana", "\u{e9}crou", "Zed"]
    );
    assert_eq!(
        names(eval(&format!(r#"["array/sort", {keyed}, "name"]"#))),
        ["Banana", "Zed", "apple", "\u{e9}crou"],
        "control: sorting by the name itself is code-point order"
    );
    assert!(eval_err(r#"["str/collate-key", null]"#).contains("Type mismatch"));
    assert_eq!(
        eval(r#"["str/collate-key", "a"]"#),
        eval(r#"["str/collate-key", "a"]"#),
        "deterministic"
    );
    assert_ne!(
        eval(r#"["str/collate-key", "a"]"#),
        eval(r#"["str/collate-key", "b"]"#)
    );
}

fn by_name(shape: &str) -> serde_json::Value {
    serde_json::json!({ "type": "union", "values": [shape] })
}

fn tag(value: &str) -> serde_json::Value {
    serde_json::json!({ "type": "string", "required": true, "values": [value] })
}

/// RowPredicate's `.orb` definition, as lowering writes a field of it: a tagged union whose back-references
/// are by-name references.
fn predicate_definition() -> String {
    let text = serde_json::json!({ "type": "string", "required": true });
    serde_json::json!({
        "name": "RowPredicate",
        "type": "union",
        "values": ["Compare", "All", "Any", "Not"],
        "properties": {
            "Compare": { "type": "object", "properties": {
                "kind": tag("compare"), "field": text, "op": text, "value": text } },
            "All": { "type": "object", "properties": {
                "kind": tag("all"), "of": { "type": "array", "required": true, "items": by_name("RowPredicate") } } },
            "Any": { "type": "object", "properties": {
                "kind": tag("any"), "of": { "type": "array", "required": true, "items": by_name("RowPredicate") } } },
            "Not": { "type": "object", "properties": {
                "kind": tag("not"), "of": by_name("RowPredicate") } }
        }
    })
    .to_string()
}

fn fold_with(
    value: serde_json::Value,
    step: serde_json::Value,
    shape: &str,
    definition: &str,
) -> Result<Value, String> {
    let ctx = crate::evaluator::context::BindingContextBuilder::new()
        .payload(from_json_value(&serde_json::json!({ "v": value })).unwrap())
        .build();
    let expr: SExpression = from_json_value(&serde_json::json!([
        "tree/fold",
        "@payload.v",
        step,
        shape,
        definition
    ]))
    .unwrap();
    Evaluator::new()
        .evaluate(&expr, &ctx)
        .map_err(|e| e.to_string())
}

fn json_value(json: serde_json::Value) -> Value {
    from_json_value(&json).unwrap()
}

#[test]
fn tree_fold_translates_a_nested_predicate_bottom_up() {
    let step = serde_json::json!([
        "fn",
        ["node", "kids"],
        [
            "if",
            ["=", "@node.kind", "compare"],
            ["str/concat", "@node.field", "@node.op", "@node.value"],
            [
                "if",
                ["=", "@node.kind", "all"],
                ["str/concat", "(", ["str/join", "@kids.of", " AND "], ")"],
                [
                    "if",
                    ["=", "@node.kind", "any"],
                    ["str/concat", "(", ["str/join", "@kids.of", " OR "], ")"],
                    ["str/concat", "NOT ", "@kids.of"]
                ]
            ]
        ]
    ]);
    let pred = serde_json::json!({ "kind": "all", "of": [
        { "kind": "compare", "field": "a", "op": "==", "value": "1" },
        { "kind": "not", "of": { "kind": "any", "of": [
            { "kind": "compare", "field": "b", "op": "<", "value": "2" },
            { "kind": "compare", "field": "c", "op": ">", "value": "3" } ] } } ] });
    assert_eq!(
        fold_with(pred, step, "RowPredicate", &predicate_definition()).unwrap(),
        Value::string("(a==1 AND NOT (b<2 OR c>3))")
    );
}

#[test]
fn tree_fold_child_results_mirror_list_map_and_field_positions() {
    let definition = serde_json::json!({
        "name": "Tree", "type": "object", "properties": {
            "label": { "type": "string", "required": true },
            "kids": { "type": "array", "items": by_name("Tree") },
            "named": { "type": "object", "items": by_name("Tree") },
            "parent": by_name("Tree"),
            "tags": { "type": "array", "items": { "type": "string" } }
        }
    })
    .to_string();
    let step = serde_json::json!(["fn", ["n", "k"], { "label": "@n.label", "k": "@k" }]);
    let leaf = |label: &str| serde_json::json!({ "label": label, "tags": ["t"] });
    let tree = serde_json::json!({
        "label": "root", "tags": ["x"],
        "kids": [leaf("a"), { "label": "b", "kids": [leaf("c")] }],
        "named": { "m": leaf("d") },
        "parent": leaf("p")
    });
    let done = |label: &str| serde_json::json!({ "label": label, "k": {} });
    assert_eq!(
        fold_with(tree, step, "Tree", &definition).unwrap(),
        json_value(serde_json::json!({ "label": "root", "k": {
            "kids": [done("a"), { "label": "b", "k": { "kids": [done("c")] } }],
            "named": { "m": done("d") },
            "parent": done("p")
        } }))
    );
}

#[test]
fn tree_fold_child_results_keep_a_single_child_single_and_a_list_child_a_list() {
    let step = serde_json::json!(["fn", ["n", "k"], "@k"]);
    let not_leaf = serde_json::json!({ "kind": "not", "of": { "kind": "compare", "field": "a", "op": "==", "value": "1" } });
    assert_eq!(
        fold_with(
            not_leaf,
            step.clone(),
            "RowPredicate",
            &predicate_definition()
        )
        .unwrap(),
        json_value(serde_json::json!({ "of": {} })),
        "a single child field holds one result, not a list"
    );
    let empty_all = serde_json::json!({ "kind": "all", "of": [] });
    assert_eq!(
        fold_with(empty_all, step, "RowPredicate", &predicate_definition()).unwrap(),
        json_value(serde_json::json!({ "of": [] })),
        "control: a list child field holds the list of results"
    );
}

#[test]
fn tree_fold_calls_the_step_once_on_a_leaf() {
    let step = serde_json::json!(["fn", ["n", "k"], { "kind": "@n.kind", "k": "@k" }]);
    let leaf = serde_json::json!({ "kind": "compare", "field": "a", "op": "==", "value": "1" });
    assert_eq!(
        fold_with(leaf, step, "RowPredicate", &predicate_definition()).unwrap(),
        json_value(serde_json::json!({ "kind": "compare", "k": {} }))
    );
}

#[test]
fn control_tree_fold_over_a_non_recursive_type_folds_once() {
    let definition = serde_json::json!({
        "name": "Note", "type": "object", "properties": {
            "of": { "type": "array", "items": { "type": "string" } },
            "Note": { "type": "string" }
        }
    })
    .to_string();
    let step = serde_json::json!(["fn", ["n", "k"], { "of": "@n.of", "k": "@k" }]);
    assert_eq!(
        fold_with(
            serde_json::json!({ "of": ["a", "b"], "Note": "x" }),
            step,
            "Note",
            &definition
        )
        .unwrap(),
        json_value(serde_json::json!({ "of": ["a", "b"], "k": {} })),
        "a list of strings and a field named like the type are not children"
    );
}

#[test]
fn tree_fold_reads_positions_from_the_selected_variant_never_the_value_shape() {
    let step = serde_json::json!(["fn", ["n", "k"], "@k"]);
    let not_with_a_list = serde_json::json!({ "kind": "not", "of": [{ "kind": "compare", "field": "a", "op": "==", "value": "1" }] });
    let err = fold_with(
        not_with_a_list,
        step.clone(),
        "RowPredicate",
        &predicate_definition(),
    )
    .unwrap_err();
    assert!(
        err.contains("RowPredicate") && err.contains("array"),
        "{err}"
    );
    let untagged = serde_json::json!({ "kind": "xor", "of": [] });
    assert_eq!(
        fold_with(
            untagged,
            step.clone(),
            "RowPredicate",
            &predicate_definition()
        )
        .unwrap(),
        Value::Null,
        "no variant claims it: a missing result"
    );
    assert_eq!(
        fold_with(
            serde_json::Value::Null,
            step.clone(),
            "RowPredicate",
            &predicate_definition()
        )
        .unwrap(),
        Value::Null,
        "an absent value folds to null"
    );
    let unbaked: SExpression =
        from_json_value(&serde_json::json!(["tree/fold", null, step, "RowPredicate"]))
            .unwrap();
    let err = Evaluator::new()
        .evaluate(&unbaked, &BindingContext::new())
        .unwrap_err()
        .to_string();
    assert!(err.contains("was not written into the call"), "{err}");
}

/// `type IrExpr = string | number | boolean | [IrExpr] | Map string IrExpr`, as lowering writes it.
fn ir_expr_definition() -> String {
    serde_json::json!({
        "name": "IrExpr", "type": "union", "values": ["string", "number", "boolean", "array", "map"],
        "properties": {
            "string": { "name": "string", "type": "string" },
            "number": { "name": "number", "type": "number" },
            "boolean": { "name": "boolean", "type": "boolean" },
            "array": { "name": "array", "type": "array", "items": by_name("IrExpr") },
            "map": { "name": "map", "type": "object", "items": by_name("IrExpr") }
        }
    })
    .to_string()
}

fn fold_kids(value: serde_json::Value) -> Result<Value, String> {
    fold_with(
        value,
        serde_json::json!(["fn", ["n", "k"], "@k"]),
        "IrExpr",
        &ir_expr_definition(),
    )
}

#[test]
fn tree_fold_reads_an_object_leaf_through_the_unions_map_variant() {
    assert_eq!(
        fold_kids(serde_json::json!({ "a": "x", "b": 1 })),
        Ok(json_value(serde_json::json!({ "a": {}, "b": {} })))
    );
    assert_eq!(
        fold_kids(serde_json::json!({})),
        Ok(json_value(serde_json::json!({}))),
        "an empty map has no children"
    );
}

#[test]
fn tree_fold_reads_an_object_holding_lists_through_the_map_variant() {
    assert_eq!(
        fold_kids(serde_json::json!({ "a": 1, "b": ["x", { "c": true }] })),
        Ok(json_value(
            serde_json::json!({ "a": {}, "b": [{}, { "c": {} }] })
        ))
    );
}

#[test]
fn tree_fold_reads_a_mixed_list_holding_an_object() {
    assert_eq!(
        fold_kids(serde_json::json!(["emit", "X", { "id": "@entity.id", "n": [1, "b"] }])),
        Ok(json_value(
            serde_json::json!([{}, {}, { "id": {}, "n": [{}, {}] }])
        ))
    );
    assert_eq!(
        fold_kids(serde_json::json!(["a", [1, "b"], true])),
        Ok(json_value(serde_json::json!([{}, [{}, {}], {}])))
    );
}

#[test]
fn tree_fold_folds_nested_maps_bottom_up_with_the_node_in_scope() {
    let step = serde_json::json!([
        "fn",
        ["n", "k"],
        [
            "if",
            ["validate/string", "@n"],
            "@n",
            [
                "if",
                ["validate/array", "@n"],
                ["str/join", "@k", ","],
                [
                    "str/join",
                    [
                        "array/map",
                        ["object/entries", "@k"],
                        [
                            "fn",
                            "e",
                            [
                                "str/concat",
                                ["array/nth", "@e", 0],
                                "=",
                                ["array/nth", "@e", 1]
                            ]
                        ]
                    ],
                    ";"
                ]
            ]
        ]
    ]);
    let value = serde_json::json!({ "outer": { "inner": { "leaf": "v" } } });
    assert_eq!(
        fold_with(value, step, "IrExpr", &ir_expr_definition()),
        Ok(Value::string("outer=inner=leaf=v"))
    );
}

#[test]
fn control_tree_fold_a_closed_shape_still_claims_the_object_before_a_map_variant() {
    let definition = serde_json::json!({
        "name": "Node", "type": "union", "values": ["leaf", "open", "map"],
        "properties": {
            "leaf": { "type": "object", "properties": { "kind": tag("leaf") } },
            "open": { "type": "object", "properties": { "only": { "type": "string" }, "next": by_name("Node") } },
            "map": { "type": "object", "items": by_name("Node") }
        }
    })
    .to_string();
    let step = serde_json::json!(["fn", ["n", "k"], "@k"]);
    let leaf = serde_json::json!({ "kind": "leaf" });
    assert_eq!(
        fold_with(leaf.clone(), step.clone(), "Node", &definition),
        Ok(json_value(serde_json::json!({})))
    );
    assert_eq!(
        fold_with(
            serde_json::json!({ "only": "s", "next": leaf.clone() }),
            step.clone(),
            "Node",
            &definition
        ),
        Ok(json_value(serde_json::json!({ "next": {} }))),
        "the closed shape reads `next` as a field child and `only` as data"
    );
    assert_eq!(
        fold_with(
            serde_json::json!({ "x": leaf, "only": { "kind": "leaf" } }),
            step,
            "Node",
            &definition
        ),
        Ok(json_value(serde_json::json!({ "x": {}, "only": {} }))),
        "a key no closed shape declares falls to the Map variant"
    );
}

#[test]
fn control_tree_fold_a_kind_no_variant_declares_still_errors_and_an_unclaimed_shape_answers_null() {
    let no_boolean = serde_json::json!({
        "name": "E", "type": "union", "values": ["string", "map"],
        "properties": {
            "string": { "type": "string" },
            "map": { "type": "object", "items": by_name("E") }
        }
    })
    .to_string();
    let step = serde_json::json!(["fn", ["n", "k"], "@k"]);
    let err = fold_with(
        serde_json::json!({ "a": true }),
        step.clone(),
        "E",
        &no_boolean,
    )
    .unwrap_err();
    assert!(err.contains("E") && err.contains("bool"), "{err}");
    let two_maps = serde_json::json!({
        "name": "E", "type": "union", "values": ["m1", "m2"],
        "properties": {
            "m1": { "type": "object", "items": by_name("E") },
            "m2": { "type": "object", "items": { "type": "string" } }
        }
    })
    .to_string();
    assert_eq!(
        fold_with(
            serde_json::json!({ "a": "x" }),
            step.clone(),
            "E",
            &two_maps
        )
        .unwrap(),
        Value::Null,
        "several variants fit: a missing result"
    );
    assert_eq!(
        fold_with(
            serde_json::json!({ "kind": "xor", "of": [] }),
            step,
            "RowPredicate",
            &predicate_definition()
        )
        .unwrap(),
        Value::Null,
        "no Map variant claims the object: a missing result"
    );
}

fn row_matches(pred: &serde_json::Value, row: &serde_json::Value) -> Value {
    let ctx = crate::evaluator::context::BindingContextBuilder::new()
        .payload(json_value(serde_json::json!({ "pred": pred, "row": row })))
        .build();
    eval_with_ctx(r#"["row/matches", "@payload.pred", "@payload.row"]"#, &ctx)
}

#[test]
fn row_matches_decides_a_typed_predicate() {
    let open =
        serde_json::json!({ "kind": "compare", "field": "status", "op": "==", "value": "open" });
    assert_eq!(
        row_matches(&open, &serde_json::json!({ "id": "t1", "status": "open" })),
        Value::Bool(true)
    );
    assert_eq!(
        row_matches(
            &open,
            &serde_json::json!({ "id": "t2", "status": "closed" })
        ),
        Value::Bool(false)
    );
    let negated = serde_json::json!({ "kind": "not", "of": open });
    assert_eq!(
        row_matches(
            &negated,
            &serde_json::json!({ "id": "t2", "status": "closed" })
        ),
        Value::Bool(true)
    );
    assert_eq!(
        row_matches(&serde_json::Value::Null, &serde_json::json!({ "id": "t1" })),
        Value::Null
    );
    let ctx = crate::evaluator::context::BindingContextBuilder::new()
        .payload(json_value(
            serde_json::json!({ "pred": { "kind": "nope" }, "row": { "id": "t1" } }),
        ))
        .build();
    let expr: SExpression =
        from_json_str(r#"["row/matches", "@payload.pred", "@payload.row"]"#).unwrap();
    assert!(
        Evaluator::new()
            .evaluate(&expr, &ctx)
            .unwrap_err()
            .to_string()
            .contains("not a RowPredicate"),
        "a value that is not a RowPredicate is an error"
    );
}

fn store_entity(fields: serde_json::Value) -> serde_json::Value {
    store_entity_as("persistent", fields)
}

fn store_entity_as(persistence: &str, fields: serde_json::Value) -> serde_json::Value {
    let entity = serde_json::json!({ "name": "Leave", "persistence": persistence, "fields": fields });
    let program = serde_json::json!({
        "name": "app",
        "orbitals": [{ "name": "LeaveOrbital", "entity": entity, "traits": [] }]
    });
    serde_json::Value::String(program.to_string())
}

fn row_fits(stored: serde_json::Value, declared: serde_json::Value) -> serde_json::Value {
    let ctx = crate::evaluator::context::BindingContextBuilder::new()
        .payload(json_value(serde_json::json!({ "stored": stored, "declared": declared })))
        .build();
    orbital_core_base::json_value::value_to_json(&eval_with_ctx(
        r#"["row/fits", "@payload.stored", "@payload.declared"]"#,
        &ctx,
    ))
}

#[test]
fn row_fits_compares_an_auxiliary_entity_as_it_does_the_primary() {
    let program = |days: &str| {
        let text = serde_json::json!({ "name": "app", "orbitals": [{
            "name": "LeaveOrbital",
            "entity": { "name": "Leave", "persistence": "persistent", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "auxiliaryEntities": [{ "name": "Balance", "persistence": "persistent",
                "fields": [{ "name": "id", "type": "string", "required": true }, { "name": "days", "type": days }] }],
            "traits": []
        }] });
        serde_json::Value::String(text.to_string())
    };
    let answer = row_fits(program("string"), program("number"));
    assert_eq!(answer["fits"], false, "{answer}");
    assert_eq!(answer["changed"][0]["entity"], "Balance", "{answer}");
    assert_eq!(answer["misfits"][0]["field"], "days", "{answer}");
}

#[test]
fn row_fits_answers_null_for_text_that_is_not_a_program() {
    let program = store_entity(serde_json::json!([{ "name": "id", "type": "string", "required": true }]));
    assert_eq!(row_fits(serde_json::json!("not a program"), program.clone()), serde_json::Value::Null);
    assert_eq!(row_fits(program, serde_json::json!("{")), serde_json::Value::Null);
}

#[test]
fn row_fits_reads_a_stored_program_written_with_def_records() {
    let field = r#"{"name":"id","type":"string","required":true}"#;
    let stored = format!(
        r#"{{"name":"app","orbitals":[{{"name":"A","entity":{{"name":"Leave","persistence":"persistent","fields":[{{"$def":0,"value":{field}}}]}},"traits":[]}},{{"name":"B","entity":{{"name":"Note","persistence":"persistent","fields":[{{"$def":0}}]}},"traits":[]}}]}}"#
    );
    let declared = serde_json::Value::String(format!(
        r#"{{"name":"app","orbitals":[{{"name":"A","entity":{{"name":"Leave","persistence":"persistent","fields":[{field}]}},"traits":[]}},{{"name":"B","entity":{{"name":"Note","persistence":"persistent","fields":[{field}]}},"traits":[]}}]}}"#
    ));
    assert_eq!(row_fits(serde_json::Value::String(stored), declared), serde_json::json!({ "fits": true, "misfits": [], "changed": [] }));
}

#[test]
fn row_fits_accepts_a_declaration_the_stored_rows_still_fit() {
    let stored = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "startDate", "type": "datetime", "required": true },
        { "name": "note", "type": "string" }
    ]));
    let declared = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "startDate", "type": "datetime", "required": true },
        { "name": "note", "type": "string" },
        { "name": "reason", "type": "string" }
    ]));
    assert_eq!(row_fits(stored, declared), serde_json::json!({ "fits": true, "misfits": [], "changed": [] }));
}

#[test]
fn row_fits_names_a_removed_required_field() {
    let stored = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "startDate", "type": "datetime", "required": true }
    ]));
    let declared = store_entity(serde_json::json!([{ "name": "id", "type": "string", "required": true }]));
    let answer = row_fits(stored, declared);
    assert_eq!(answer["fits"], serde_json::json!(false));
    assert_eq!(answer["misfits"][0]["entity"], serde_json::json!("Leave"));
    assert_eq!(answer["misfits"][0]["field"], serde_json::json!("startDate"));
    assert_eq!(answer["misfits"][0]["reason"], serde_json::json!("removed"));
    assert_eq!(answer["misfits"].as_array().unwrap().len(), 1);
}

#[test]
fn row_fits_names_a_retyped_field() {
    let stored = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "startDate", "type": "datetime", "required": true }
    ]));
    let declared = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "startDate", "type": "date", "required": true }
    ]));
    let answer = row_fits(stored, declared);
    assert_eq!(answer["fits"], serde_json::json!(false));
    assert_eq!(answer["misfits"][0]["field"], serde_json::json!("startDate"));
    assert_eq!(answer["misfits"][0]["reason"], serde_json::json!("retyped"));
}

#[test]
fn row_fits_names_a_new_required_field_with_no_default() {
    let stored = store_entity(serde_json::json!([{ "name": "id", "type": "string", "required": true }]));
    let declared = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "owner", "type": "string", "required": true }
    ]));
    let answer = row_fits(stored, declared);
    assert_eq!(answer["misfits"][0]["field"], serde_json::json!("owner"));
    assert_eq!(answer["misfits"][0]["reason"], serde_json::json!("added"));
}

#[test]
fn control_row_fits_accepts_a_safe_widening() {
    let stored = store_entity(serde_json::json!([{ "name": "count", "type": "int", "required": true }]));
    let declared = store_entity(serde_json::json!([{ "name": "count", "type": "number", "required": true }]));
    assert_eq!(
        row_fits(stored, declared),
        serde_json::json!({ "fits": true, "misfits": [], "changed": [{
            "entity": "Leave", "field": "count",
            "from": "{\"name\":\"count\",\"type\":\"int\",\"required\":true}",
            "to": "{\"name\":\"count\",\"type\":\"number\",\"required\":true}"
        }] })
    );
}

#[test]
fn control_row_fits_leaves_runtime_entities_and_a_removed_optional_field_alone() {
    let stored = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "note", "type": "string" }
    ]));
    let dropped_optional = store_entity(serde_json::json!([{ "name": "id", "type": "string", "required": true }]));
    assert_eq!(
        row_fits(stored, dropped_optional),
        serde_json::json!({ "fits": true, "misfits": [], "changed": [] })
    );
    let runtime = |fields: serde_json::Value| store_entity_as("runtime", fields);
    assert_eq!(
        row_fits(
            runtime(serde_json::json!([{ "name": "startDate", "type": "datetime", "required": true }])),
            runtime(serde_json::json!([{ "name": "startDate", "type": "date", "required": true }]))
        ),
        serde_json::json!({ "fits": true, "misfits": [], "changed": [] })
    );
}

#[test]
fn row_fits_lists_every_persistent_field_whose_type_or_values_changed_misfit_or_not() {
    let stored = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "days", "type": "int" },
        { "name": "kind", "type": "enum", "values": ["a", "b"] },
        { "name": "note", "type": "string" }
    ]));
    let declared = store_entity(serde_json::json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "days", "type": "number" },
        { "name": "kind", "type": "enum", "values": ["a"] },
        { "name": "note", "type": "string" }
    ]));
    let answer = row_fits(stored, declared);
    let changed: Vec<(String, String)> = answer["changed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["entity"].as_str().unwrap().to_string(), c["field"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(changed, vec![("Leave".to_string(), "days".to_string()), ("Leave".to_string(), "kind".to_string())]);
    assert_eq!(answer["fits"], serde_json::json!(false), "the narrowed enum is a misfit, the widening int is only a change: {answer}");
}

#[test]
fn control_row_matches_agrees_with_compile_predicate_on_the_same_inputs() {
    use orbital_core::runtime::row_query::{compile_predicate, PredicateRole};
    let source: Value = json_value(serde_json::json!([
        "and",
        ["==", "@entity.status", "open"],
        ["not", [">", "@entity.n", 3]]
    ]));
    let compiled = compile_predicate(
        &source,
        &orbital_core::evaluator::context::BindingContext::new(),
        PredicateRole::Filter,
        &|_: &str| true,
    )
    .unwrap();
    let pred = serde_json::to_value(&compiled).unwrap();
    for row in [
        serde_json::json!({ "id": "a", "status": "open", "n": 1 }),
        serde_json::json!({ "id": "b", "status": "open", "n": 5 }),
        serde_json::json!({ "id": "c", "status": "closed", "n": 1 }),
    ] {
        assert_eq!(
            row_matches(&pred, &row),
            Value::Bool(compiled.matches(&json_value(row.clone()))),
            "{row}"
        );
    }
}

#[test]
fn tree_index_groups_every_listed_call_by_head_with_its_path() {
    let got = eval(
        r#"["tree/index", ["quote", "[[\"emit\",\"A\"],[\"if\",true,[\"emit\",\"B\",[\"persist\",\"create\",\"T\",{}]]],{\"k\":[\"emit\",\"C\"]}]"], ["list", "emit", "persist", "fetch"]]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "emit": [
            { "path": "[0]", "node": ["emit", "A"], "at": 1 },
            { "path": "[1][2]", "node": ["emit", "B", ["persist", "create", "T", {}]], "at": 7 },
            { "path": "[2].k", "node": ["emit", "C"], "at": 16 }
        ],
        "persist": [{ "path": "[1][2][2]", "node": ["persist", "create", "T", {}], "at": 10 }],
        "fetch": []
    }))
    .unwrap();
    assert_eq!(got, want);
}

#[test]
fn tree_index_spells_a_root_key_without_a_leading_dot() {
    let got = eval(
        r#"["tree/index", ["quote", "{\"orbitals\":[{\"effects\":[[\"emit\",\"A\"]]}]}"], ["list", "emit"]]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "emit": [{ "path": "orbitals[0].effects[0]", "node": ["emit", "A"], "at": 4 }]
    }))
    .unwrap();
    assert_eq!(got, want);
}

#[test]
fn tree_index_control_an_unlisted_head_and_no_heads_find_nothing() {
    let got = eval(r#"["tree/index", ["quote", "[[\"emit\",\"A\"]]"], ["list", "persist"]]"#);
    assert_eq!(
        got,
        from_json_value::<Value>(&serde_json::json!({ "persist": [] })).unwrap()
    );
    let none = eval(r#"["tree/index", ["quote", "[[\"emit\",\"A\"]]"], ["list"]]"#);
    assert_eq!(
        none,
        from_json_value::<Value>(&serde_json::json!({})).unwrap()
    );
}

#[test]
fn tree_index_refuses_heads_that_are_not_a_list_of_strings() {
    for expr in [
        r#"["tree/index", ["list"], "emit"]"#,
        r#"["tree/index", ["list"], ["list", 1]]"#,
    ] {
        let err = eval_err(expr);
        assert!(
            err.contains("heads") || err.contains("ype"),
            "{expr}: {err}"
        );
    }
    assert_eq!(
        eval(r#"["tree/index", ["list"], ["list", "emit"]]"#),
        from_json_value::<Value>(&serde_json::json!({ "emit": [] })).unwrap(),
        "control: a list of strings"
    );
}

#[test]
fn tree_index_prefixes_collect_string_leaves_grouped_in_prefix_order() {
    let got = eval(
        r#"["tree/index", ["quote", "{\"a\":\"@entity.x\",\"b\":[\"plain\",\"@config.y\",\"@entity.z\"]}"], ["list"], {"prefixes": ["quote", "[\"@entity.\",\"@config.\",\"@none.\"]"]}]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "@entity.": [
            { "path": "a", "node": "@entity.x", "at": 1 },
            { "path": "b[2]", "node": "@entity.z", "at": 5 }
        ],
        "@config.": [{ "path": "b[1]", "node": "@config.y", "at": 4 }],
        "@none.": []
    }))
    .unwrap();
    assert_eq!(got, want);
}

#[test]
fn tree_index_prefixes_count_a_list_head_string_with_its_path() {
    let got = eval(
        r#"["tree/index", ["quote", "[[\"@fn.go\",\"@fn.arg\"],[\"plain\",\"@fn.b\"],\"@fn.alone\"]"], ["list"], {"prefixes": ["quote", "[\"@fn.\"]"]}]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "@fn.": [
            { "path": "[0][0]", "node": "@fn.go", "at": 2 },
            { "path": "[0][1]", "node": "@fn.arg", "at": 3 },
            { "path": "[1][1]", "node": "@fn.b", "at": 6 },
            { "path": "[2]", "node": "@fn.alone", "at": 7 }
        ]
    }))
    .unwrap();
    assert_eq!(got, want);
}

#[test]
fn tree_index_prefixes_first_listed_prefix_wins_when_two_overlap() {
    let got = eval(
        r#"["tree/index", ["quote", "[\"x\",\"@entity.row\"]"], ["list"], {"prefixes": ["quote", "[\"@entity.\",\"@e\"]"]}]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "@entity.": [{ "path": "[1]", "node": "@entity.row", "at": 2 }],
        "@e": []
    }))
    .unwrap();
    assert_eq!(got, want);
    let swapped = eval(
        r#"["tree/index", ["quote", "[\"x\",\"@entity.row\"]"], ["list"], {"prefixes": ["quote", "[\"@e\",\"@entity.\"]"]}]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "@e": [{ "path": "[1]", "node": "@entity.row", "at": 2 }],
        "@entity.": []
    }))
    .unwrap();
    assert_eq!(swapped, want);
}

#[test]
fn tree_index_at_merges_hits_of_two_heads_back_into_walk_order() {
    let got = eval(
        r#"["tree/index", ["quote", "[[\"b\",1],[\"a\",[\"b\"]],[\"a\"]]"], ["list", "a", "b"]]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "a": [
            { "path": "[1]", "node": ["a", ["b"]], "at": 4 },
            { "path": "[2]", "node": ["a"], "at": 8 }
        ],
        "b": [
            { "path": "[0]", "node": ["b", 1], "at": 1 },
            { "path": "[1][1]", "node": ["b"], "at": 6 }
        ]
    }))
    .unwrap();
    assert_eq!(got, want);
}

#[test]
fn tree_index_control_empty_options_equal_no_options() {
    let plain =
        eval(r#"["tree/index", ["quote", "[[\"emit\",\"@entity.x\"]]"], ["list", "emit"]]"#);
    let with =
        eval(r#"["tree/index", ["quote", "[[\"emit\",\"@entity.x\"]]"], ["list", "emit"], {}]"#);
    assert_eq!(plain, with);
    assert_eq!(plain, from_json_value::<Value>(&serde_json::json!({ "emit": [{ "path": "[0]", "node": ["emit", "@entity.x"], "at": 1 }] })).unwrap());
}

#[test]
fn tree_index_refuses_options_that_are_not_a_record_with_prefixes_a_list_of_strings() {
    for expr in [
        r#"["tree/index", ["list"], ["list"], "x"]"#,
        r#"["tree/index", ["list"], ["list"], {"prefixes": "entity."}]"#,
        r#"["tree/index", ["list"], ["list"], {"prefixes": ["list", 1]}]"#,
    ] {
        let err = eval_err(expr);
        assert!(
            err.contains("options") || err.contains("object"),
            "{expr}: {err}"
        );
    }
    assert!(eval_err(
        r#"["tree/index", ["list"], ["list"], {"prefixes": ["quote", "[\"a\"]"]}, 1]"#
    )
    .contains("tree/index"));
}

#[test]
fn tree_index_objects_group_carriers_by_key_with_path_and_at() {
    let got = eval(
        r#"["tree/index", ["quote", "{\"a\":{\"name\":1,\"x\":{\"name\":2}},\"b\":[{\"id\":3,\"name\":4}]}"], ["list"], {"objects": ["quote", "[\"name\",\"id\",\"none\"]"]}]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "name": [
            { "path": "a", "node": { "name": 1, "x": { "name": 2 } }, "at": 1 },
            { "path": "a.x", "node": { "name": 2 }, "at": 3 },
            { "path": "b[0]", "node": { "id": 3, "name": 4 }, "at": 6 }
        ],
        "id": [{ "path": "b[0]", "node": { "id": 3, "name": 4 }, "at": 6 }],
        "none": []
    }))
    .unwrap();
    assert_eq!(got, want);
}

#[test]
fn tree_index_objects_share_one_walk_with_heads_and_prefixes() {
    let got = eval(
        r#"["tree/index", ["quote", "[[\"emit\",{\"k\":\"@entity.x\"}]]"], ["list", "emit"], {"objects": ["quote", "[\"k\"]"], "prefixes": ["quote", "[\"@entity.\"]"]}]"#,
    );
    let want: Value = from_json_value(&serde_json::json!({
        "emit": [{ "path": "[0]", "node": ["emit", { "k": "@entity.x" }], "at": 1 }],
        "@entity.": [{ "path": "[0][1].k", "node": "@entity.x", "at": 4 }],
        "k": [{ "path": "[0][1]", "node": { "k": "@entity.x" }, "at": 3 }]
    }))
    .unwrap();
    assert_eq!(got, want);
}

#[test]
fn tree_index_objects_control_absent_option_leaves_result_unchanged() {
    let plain = eval(r#"["tree/index", ["quote", "[{\"k\":1}]"], ["list", "emit"]]"#);
    let empty = eval(r#"["tree/index", ["quote", "[{\"k\":1}]"], ["list", "emit"], {"objects": ["list"]}]"#);
    assert_eq!(plain, empty);
}

#[test]
fn tree_index_refuses_objects_that_are_not_a_list_of_strings() {
    for expr in [
        r#"["tree/index", ["list"], ["list"], {"objects": "k"}]"#,
        r#"["tree/index", ["list"], ["list"], {"objects": ["list", 1]}]"#,
    ] {
        let err = eval_err(expr);
        assert!(err.contains("options.objects"), "{expr}: {err}");
    }
}

fn value_key(quoted_json: &str) -> String {
    match eval(&format!(r#"["value/key", ["quote", {}]]"#, serde_json::to_string(quoted_json).unwrap())) {
        Value::String(text) => text.as_str().to_string(),
        other => panic!("value/key returned {other:?}"),
    }
}

fn value_depth(quoted_json: &str) -> Value {
    eval(&format!(r#"["value/depth", ["quote", {}]]"#, serde_json::to_string(quoted_json).unwrap()))
}

#[test]
fn value_depth_scalars_are_zero_and_each_container_level_adds_one() {
    for scalar in ["1", "1.5", "\"x\"", "true", "null"] {
        assert_eq!(value_depth(scalar), Value::Int(0), "{scalar}");
    }
    assert_eq!(value_depth("[1,2]"), Value::Int(1));
    assert_eq!(value_depth(r#"{"a":1}"#), Value::Int(1));
    assert_eq!(value_depth(r#"[[1],[[2]]]"#), Value::Int(3));
    assert_eq!(value_depth(r#"{"a":{"b":[1,{"c":2}]},"d":3}"#), Value::Int(4));
}

#[test]
fn value_depth_an_empty_container_is_one_and_takes_the_deepest_branch() {
    assert_eq!(value_depth("[]"), Value::Int(1));
    assert_eq!(value_depth("{}"), Value::Int(1));
    assert_eq!(value_depth(r#"[[],[[]]]"#), Value::Int(3));
    assert_eq!(value_depth(r#"{"shallow":[],"deep":{"x":{}}}"#), Value::Int(3));
}

#[test]
fn value_depth_refuses_a_wrong_argument_count() {
    assert!(eval_err(r#"["value/depth"]"#).contains("value/depth"));
    assert!(eval_err(r#"["value/depth", 1, 2]"#).contains("value/depth"));
}

#[test]
fn value_key_equal_values_give_equal_keys_and_unequal_values_differ() {
    assert_eq!(value_key(r#"{"a":[1,"x",null,true]}"#), value_key(r#"{"a":[1,"x",null,true]}"#));
    let distinct = [
        "null", "true", "false", "0", "1", "\"1\"", "\"\"", "[]", "{}", "[[]]", "[\"\"]", "[1,2]", "[12]", "[\"1\",\"2\"]",
        "[\"1,2\"]", "\"s1:a\"", "{\"a\":1}", "{\"a\":\"1\"}", "{\"a\":1,\"b\":2}", "{\"ab\":1}", "1.5", "-1",
    ];
    let keys: Vec<String> = distinct.iter().map(|v| value_key(v)).collect();
    for (i, a) in keys.iter().enumerate() {
        for (j, b) in keys.iter().enumerate() {
            assert_eq!(a == b, i == j, "{} vs {}", distinct[i], distinct[j]);
        }
    }
}

#[test]
fn value_key_ignores_object_key_order_at_every_depth() {
    assert_eq!(
        value_key(r#"{"a":1,"b":{"x":[{"p":1,"q":2}],"y":null}}"#),
        value_key(r#"{"b":{"y":null,"x":[{"q":2,"p":1}]},"a":1}"#)
    );
    assert_ne!(value_key(r#"[1,2]"#), value_key(r#"[2,1]"#), "list order matters");
}

#[test]
fn value_key_separates_lists_from_objects_and_nesting_from_flat() {
    assert_ne!(value_key("[]"), value_key("{}"));
    assert_ne!(value_key(r#"[["a"]]"#), value_key(r#"["a"]"#));
    assert_ne!(value_key(r#"{"a":[]}"#), value_key(r#"{"a":{}}"#));
    assert_ne!(value_key(r#"[{"a":1}]"#), value_key(r#"[["a",1]]"#));
}

#[test]
fn value_key_an_int_and_the_equal_float_share_a_key_and_a_lambda_has_none() {
    assert_eq!(value_key("1"), value_key("1.0"));
    assert_eq!(value_key("0"), value_key("-0.0"));
    assert!(eval_err(r#"["value/key", ["fn", "x", ["+", "@x", 1]]]"#).contains("value/key"));
    assert!(eval_err(r#"["value/key"]"#).contains("value/key"));
    assert!(eval_err(r#"["value/key", 1, 2]"#).contains("value/key"));
}

#[test]
fn dispatched_names_are_exactly_the_table_operators_the_kernel_evaluates() {
    use crate::evaluator::operators::{get_operator, DISPATCHED_NAMES};
    use orbital_core_base::ir::effects::is_substrate_operator;
    use orbital_core_base::language::registry::operators;

    let table = operators();
    let mut unlisted: Vec<&str> = DISPATCHED_NAMES
        .iter()
        .copied()
        .filter(|name| !table.contains_key(*name))
        .collect();
    unlisted.sort_unstable();
    assert!(
        unlisted.is_empty(),
        "dispatched but not in the operator table: {unlisted:?}"
    );

    let mut unreachable: Vec<&str> = DISPATCHED_NAMES
        .iter()
        .copied()
        .filter(|name| get_operator(name).is_none())
        .collect();
    unreachable.sort_unstable();
    assert!(
        unreachable.is_empty(),
        "listed but not dispatched: {unreachable:?}"
    );

    let mut undispatched: Vec<&str> = table
        .iter()
        .filter(|(name, operator)| {
            !operator.has_side_effects
                && operator.host.is_none()
                && !is_substrate_operator(name)
                && get_operator(name).is_none()
        })
        .map(|(name, _)| name.as_str())
        .collect();
    undispatched.sort_unstable();
    assert!(
        undispatched.is_empty(),
        "pure table operators with no dispatch arm: {undispatched:?}"
    );
}

#[test]
fn a_filter_lambda_binds_its_parameter_to_each_item() {
    assert_eq!(
        eval(r#"["array/filter", ["list", "h:a", "r:b"], ["fn", "s", ["str/startsWith", "@s", "h:"]]]"#),
        Value::array(vec![Value::string("h:a")])
    );
    assert_eq!(
        eval(r#"["array/map", ["array/filter", ["list", "h:a", "r:b"], ["fn", "s", ["str/startsWith", "@s", "r:"]]], ["fn", "s", ["str/slice", "@s", 2, ["str/len", "@s"]]]]"#),
        Value::array(vec![Value::string("b")]),
        "control: the same chain through map"
    );
}

// =========================================================================
// time/*: points in time are ISO-8601 text (date, datetime, instant); durations are ms
// =========================================================================

#[test]
fn time_iso_a_number_is_not_a_point_in_time() {
    for expr in [
        r#"["time/year", 1592179200000]"#,
        r#"["time/month", 1592179200000]"#,
        r#"["time/add", 0, 1, "day"]"#,
        r#"["time/startOf", 0, "day"]"#,
        r#"["time/endOf", 0, "day"]"#,
        r#"["time/diff", 0, 1]"#,
        r#"["time/isBefore", 0, 1]"#,
        r#"["time/isToday", 0]"#,
        r#"["time/relative", 0]"#,
        r#"["time/format", 0, "YYYY"]"#,
        r#"["time/parse", 1592179200000]"#,
    ] {
        assert!(eval_err(expr).contains("Type mismatch"), "{expr}");
    }
    assert!(eval_err(r#"["time/year", "not a date"]"#).contains("Type mismatch"));
    assert!(eval_err(r#"["time/year", "2024-01-18T09:30:00"]"#).contains("Type mismatch"), "a date-time needs a zone");
    assert!(eval_err(r#"["time/year", null]"#).contains("Type mismatch"));
}

#[test]
fn time_iso_parse_answers_by_the_shape_the_text_carries() {
    assert_eq!(eval(r#"["time/parse", "2024-01-18"]"#), Value::string("2024-01-18"));
    assert_eq!(
        eval(r#"["time/parse", "2024-01-18T09:30:00Z"]"#),
        Value::string("2024-01-18T09:30:00.000Z")
    );
    assert_eq!(
        eval(r#"["time/parse", "2024-01-18T09:30:00.5+02:00"]"#),
        Value::string("2024-01-18T07:30:00.500Z")
    );
    assert_eq!(eval(r#"["time/parse", "2024-01-18T09:30:00"]"#), Value::Null);
    assert_eq!(eval(r#"["time/parse", "2024-13-40"]"#), Value::Null);
    assert_eq!(eval(r#"["time/parse", "yesterday"]"#), Value::Null);
    assert_eq!(eval(r#"["time/valid", "2024-01-18T09:30:00"]"#), Value::Bool(false));
    assert_eq!(eval(r#"["time/valid", "2024-01-18T09:30:00Z"]"#), Value::Bool(true));
    assert!(eval_err(r#"["time/parse", null]"#).contains("Type mismatch"));
}

#[test]
fn time_iso_now_and_today_are_instants() {
    for expr in [r#"["time/now"]"#, r#"["time/today"]"#] {
        let Value::String(text) = eval(expr) else { panic!("{expr}") };
        assert_eq!(text.len(), 24, "{text}");
        assert!(text.ends_with('Z'), "{text}");
    }
}

#[test]
fn time_iso_calendar_parts_read_a_date_and_a_datetime() {
    assert_eq!(eval(r#"["time/year", "2020-06-15"]"#), Value::Number(2020.0));
    assert_eq!(eval(r#"["time/year", "2020-06-15T23:59:59-05:00"]"#), Value::Number(2020.0));
    assert_eq!(eval(r#"["time/month", "2020-06-15T23:59:59-05:00"]"#), Value::Number(6.0));
    assert_eq!(eval(r#"["time/day", "2020-06-15T23:59:59-05:00"]"#), Value::Number(16.0), "read in UTC");
    assert_eq!(eval(r#"["time/weekday", "1969-12-31"]"#), Value::Number(3.0), "before the epoch");
    assert_eq!(eval(r#"["time/year", "1969-12-31T23:59:59Z"]"#), Value::Number(1969.0));
}

#[test]
fn time_iso_time_of_day_parts_refuse_a_bare_date() {
    for part in ["hour", "minute", "second"] {
        let err = eval_err(&format!(r#"["time/{part}", "2020-06-15"]"#));
        assert!(err.contains("needs a time of day"), "{part}: {err}");
    }
    assert_eq!(eval(r#"["time/hour", "2020-06-15T14:30:45Z"]"#), Value::Number(14.0));
    assert_eq!(eval(r#"["time/second", "1969-12-31T23:59:59Z"]"#), Value::Number(59.0));
    assert!(eval_err(r#"["time/isPast", "2000-01-01"]"#).contains("needs a time of day"));
    assert!(eval_err(r#"["time/isFuture", "2100-01-01"]"#).contains("needs a time of day"));
    assert!(eval_err(r#"["time/relative", "2000-01-01"]"#).contains("needs a time of day"));
}

#[test]
fn time_iso_add_and_subtract_keep_the_shape() {
    assert_eq!(eval(r#"["time/add", "2024-01-31", 1, "month"]"#), Value::string("2024-02-29"));
    assert_eq!(eval(r#"["time/subtract", "2024-03-01", 1, "day"]"#), Value::string("2024-02-29"));
    assert_eq!(eval(r#"["time/add", "2024-01-01", 2, "week"]"#), Value::string("2024-01-15"));
    assert_eq!(
        eval(r#"["time/add", "2024-01-31T10:00:00Z", 1, "month"]"#),
        Value::string("2024-02-29T10:00:00.000Z")
    );
    assert_eq!(
        eval(r#"["time/add", "2024-01-01T00:00:00Z", 90, "minute"]"#),
        Value::string("2024-01-01T01:30:00.000Z")
    );
    assert_eq!(eval(r#"["time/subtract", "1970-01-01", 1, "day"]"#), Value::string("1969-12-31"));
    assert!(eval_err(r#"["time/add", "2024-01-01", 1, "hour"]"#).contains("needs a time of day"));
    assert!(eval_err(r#"["time/add", "2024-01-01", 1.5, "day"]"#).contains("whole amount"));
}

#[test]
fn time_iso_diff_is_a_number_of_ms_or_whole_units() {
    assert_eq!(
        eval(r#"["time/diff", "2024-01-02T00:00:00Z", "2024-01-01T00:00:00Z"]"#),
        Value::Number(86_400_000.0)
    );
    assert_eq!(eval(r#"["time/diff", "2024-01-01", "2024-01-03", "day"]"#), Value::Number(-2.0));
    assert_eq!(eval(r#"["time/diff", "2024-03-31", "2024-01-31", "month"]"#), Value::Number(2.0));
    assert_eq!(
        eval(r#"["time/diff", "2024-01-01T12:00:00Z", "2024-01-01T00:00:00Z", "hour"]"#),
        Value::Number(12.0)
    );
}

#[test]
fn time_iso_start_and_end_of_keep_the_shape() {
    assert_eq!(eval(r#"["time/startOf", "2024-03-14", "month"]"#), Value::string("2024-03-01"));
    assert_eq!(eval(r#"["time/endOf", "2024-02-10", "month"]"#), Value::string("2024-02-29"));
    assert_eq!(eval(r#"["time/startOf", "2024-03-14", "week"]"#), Value::string("2024-03-11"));
    assert_eq!(eval(r#"["time/endOf", "2024-03-14", "day"]"#), Value::string("2024-03-14"));
    assert_eq!(
        eval(r#"["time/startOf", "2024-03-14T15:45:10Z", "hour"]"#),
        Value::string("2024-03-14T15:00:00.000Z")
    );
    assert_eq!(
        eval(r#"["time/endOf", "2024-03-14T15:45:10Z", "day"]"#),
        Value::string("2024-03-14T23:59:59.999Z")
    );
    assert!(eval_err(r#"["time/startOf", "2024-03-14", "hour"]"#).contains("needs a time of day"));
    assert!(eval_err(r#"["time/endOf", "2024-03-14", "minute"]"#).contains("needs a time of day"));
}

#[test]
fn time_iso_comparisons_and_formatting() {
    assert_eq!(
        eval(r#"["time/isBefore", "2024-01-01T23:59:59Z", "2024-01-02T00:00:00Z"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["time/isBetween", "2024-06-01", "2024-01-01", "2024-12-31"]"#),
        Value::Bool(true)
    );
    assert_eq!(
        eval(r#"["time/isSame", "2024-01-01T08:00:00Z", "2024-01-01T20:00:00Z", "day"]"#),
        Value::Bool(true)
    );
    assert!(eval_err(r#"["time/isSame", "2024-01-01", "2024-01-01", "hour"]"#)
        .contains("needs a time of day"));
    assert_eq!(
        eval(r#"["time/format", "2024-03-14", "ddd, MMM D, YYYY"]"#),
        Value::string("Thu, Mar 14, 2024")
    );
    assert_eq!(
        eval(r#"["time/format", "2024-03-14T15:04:05Z", "HH:mm:ss"]"#),
        Value::string("15:04:05")
    );
    assert!(eval_err(r#"["time/format", "2024-03-14", "HH:mm"]"#).contains("needs a time of day"));
}

#[test]
fn time_iso_duration_stays_a_number_of_ms() {
    assert_eq!(eval(r#"["time/duration", 9000000]"#), Value::string("2h 30m"));
    assert!(eval_err(r#"["time/duration", "2h"]"#).contains("Type mismatch"));
}

fn traced_paths(json: &str) -> (Vec<(String, Value)>, Vec<NodePathOwned>) {
    let expr: SExpression = from_json_str(json).unwrap();
    let (result, steps) = crate::evaluator::trace::evaluate_traced(&expr, &BindingContext::new());
    result.unwrap();
    let mut exits = Vec::new();
    let mut enters = Vec::new();
    for step in steps {
        match step {
            crate::evaluator::trace::TraceStep::Exit { path, outcome } => exits.push((format!("{path:?}"), outcome.unwrap())),
            crate::evaluator::trace::TraceStep::Enter { path } => enters.push(path),
            _ => {}
        }
    }
    (exits, enters)
}

type NodePathOwned = crate::evaluator::trace::NodePath;

#[test]
fn identical_subtrees_at_different_paths_keep_separate_trace_entries() {
    let (exits, enters) = traced_paths(r#"["+", ["*", 2, 3], ["+", ["*", 2, 3], ["*", 2, 3]]]"#);
    assert_eq!(enters.len(), 11);
    let distinct: std::collections::HashSet<String> = enters.iter().map(|p| format!("{p:?}")).collect();
    assert_eq!(distinct.len(), enters.len(), "every entered path is its own");
    assert_eq!(exits.iter().filter(|(_, v)| *v == Value::from(6.0)).count(), 3);
}

#[test]
fn control_distinct_subtrees_trace_the_same_way() {
    let (_, enters) = traced_paths(r#"["+", ["*", 2, 3], ["+", ["*", 3, 4], ["*", 4, 5]]]"#);
    assert_eq!(enters.len(), 11);
}

#[test]
fn a_lambda_body_shared_by_two_calls_traces_under_each_calls_own_path() {
    let (_, enters) = traced_paths(r#"["list", ["array/map", ["list", 1, 2], ["fn", "x", ["*", "@x", 2]]], ["array/map", ["list", 1, 2], ["fn", "x", ["*", "@x", 2]]]]"#);
    let first = enters.iter().filter(|p| format!("{p:?}").starts_with("[Index(1), Index(2)")).count();
    let second = enters.iter().filter(|p| format!("{p:?}").starts_with("[Index(2), Index(2)")).count();
    assert!(first > 0 && first == second);
}

#[test]
fn as_instant_datetime_date_validate_the_iso_forms_exactly() {
    for (text, target, fits) in [
        ("2026-01-02T03:04:05Z", "instant", true),
        ("2026-01-02T03:04:05Z", "datetime", true),
        ("2026-01-02", "instant", false),
        ("2026-01-02", "datetime", false),
        ("2026-01-02", "date", true),
        ("2026-01-02T03:04:05Z", "date", false),
        ("soon", "instant", false),
    ] {
        let narrowed = eval(&format!(r#"["as", "{text}", "{target}"]"#));
        let expected = if fits { Value::string(text) } else { Value::Null };
        assert_eq!(narrowed, expected, "{text} as {target}");
    }
    assert_eq!(eval(r#"["as", 5, "instant"]"#), Value::Null);
}

fn int_ctx(pairs: &[(&str, Value)]) -> BindingContext {
    let mut builder = crate::evaluator::context::BindingContextBuilder::new();
    for (name, value) in pairs {
        builder = builder.local(*name, value.clone());
    }
    builder.build()
}

#[test]
fn int_arithmetic_stays_int_and_an_overflow_is_an_error_never_a_wrap() {
    let ctx = int_ctx(&[("a", Value::Int(1 << 60)), ("b", Value::Int(2)), ("max", Value::Int(i64::MAX)), ("f", Value::Number(0.5))]);
    assert!(matches!(eval_with_ctx(r#"["+", "@a", "@b"]"#, &ctx), Value::Int(n) if n == (1 << 60) + 2));
    assert!(matches!(eval_with_ctx(r#"["-", "@a", "@b"]"#, &ctx), Value::Int(n) if n == (1 << 60) - 2));
    assert!(matches!(eval_with_ctx(r#"["*", "@b", "@b"]"#, &ctx), Value::Int(4)));
    assert!(matches!(eval_with_ctx(r#"["%", "@b", 7]"#, &ctx), Value::Int(2)), "an int with a whole literal is an int");
    assert!(matches!(eval_with_ctx(r#"["%", "@max", "@b"]"#, &ctx), Value::Int(1)));
    assert!(matches!(eval_with_ctx(r#"["-", "@b"]"#, &ctx), Value::Int(-2)));
    assert!(matches!(eval_with_ctx(r#"["math/abs", ["-", "@b"]]"#, &ctx), Value::Int(2)));
    for overflow in [r#"["+", "@max", "@b"]"#, r#"["*", "@max", "@b"]"#] {
        let expr: SExpression = from_json_str(overflow).unwrap();
        let outcome = Evaluator::new().evaluate(&expr, &ctx);
        assert!(outcome.unwrap_err().to_string().contains("int overflow"), "{overflow}");
    }
    assert!(matches!(eval_with_ctx(r#"["/", "@b", "@b"]"#, &ctx), Value::Number(n) if n == 1.0), "division is always a number");
    assert!(matches!(eval_with_ctx(r#"["+", "@b", "@f"]"#, &ctx), Value::Number(n) if n == 2.5), "int with number is a number");
}

#[test]
fn an_int_beyond_two_to_the_fifty_third_mixed_with_a_number_is_promoted_to_a_number() {
    let ctx = int_ctx(&[("big", Value::Int(1 << 60)), ("one", Value::Int(1)), ("f", Value::Number(0.5))]);
    assert!(matches!(eval_with_ctx(r#"["*", "@big", "@f"]"#, &ctx), Value::Number(n) if n == (1u64 << 59) as f64));
    assert!(
        matches!(eval_with_ctx(r#"["+", "@big", "@one"]"#, &ctx), Value::Int(n) if n == (1 << 60) + 1),
        "control: int with int stays exact"
    );
}

#[test]
fn integer_rounding_operators_answer_ints_and_a_fraction_control_stays_a_number() {
    assert!(matches!(eval(r#"["math/floor", 3.7]"#), Value::Int(3)));
    assert!(matches!(eval(r#"["math/ceil", 3.2]"#), Value::Int(4)));
    assert!(matches!(eval(r#"["math/round", 3.5]"#), Value::Int(4)));
    assert!(matches!(eval(r#"["math/round", 3.14159, 2]"#), Value::Number(_)), "control: decimals keep a number");
    assert!(matches!(eval(r#"["math/floor", 1e300]"#), Value::Number(_)), "control: beyond i64 stays a number");
    assert!(
        matches!(eval(r#"["math/round", 6.848677059753935e18]"#), Value::Number(_)),
        "a float beyond 2^53 is already whole but not exactly an int, so it stays a number"
    );
    assert!(matches!(eval(r#"["math/floor", 9007199254740992.0]"#), Value::Int(9_007_199_254_740_992)), "2^53 is exact");
}

#[test]
fn min_max_and_sum_over_ints_stay_ints_and_mixed_are_numbers() {
    let ctx = int_ctx(&[("a", Value::Int(3)), ("b", Value::Int(9))]);
    assert!(matches!(eval_with_ctx(r#"["math/min", "@a", "@b"]"#, &ctx), Value::Int(3)));
    assert!(matches!(eval_with_ctx(r#"["math/max", "@a", "@b"]"#, &ctx), Value::Int(9)));
    assert!(matches!(eval_with_ctx(r#"["math/max", "@a", 4.5]"#, &ctx), Value::Number(n) if n == 4.5));
    let ctx = int_ctx(&[("xs", Value::array(vec![Value::Int(1), Value::Int(2)]))]);
    assert!(matches!(eval_with_ctx(r#"["array/sum", "@xs"]"#, &ctx), Value::Int(3)));
    assert!(matches!(eval_with_ctx(r#"["array/max", "@xs"]"#, &ctx), Value::Int(2)));
    assert!(matches!(eval_with_ctx(r#"["array/len", "@xs"]"#, &ctx), Value::Int(2)));
    assert!(matches!(eval_with_ctx(r#"["array/sum", [1.5, 2]]"#, &ctx), Value::Number(n) if n == 3.5));
}

#[test]
fn deep_equals_treats_an_int_and_an_equal_number_as_equal_and_bytes_bytewise() {
    use crate::evaluator::operators::util::deep_equals;
    assert!(deep_equals(&Value::Int(5), &Value::Number(5.0)));
    assert!(!deep_equals(&Value::Int(5), &Value::Number(5.5)), "control: a fraction differs");
    assert!(deep_equals(&Value::array(vec![Value::Int(1)]), &Value::array(vec![Value::Number(1.0)])));
    assert!(deep_equals(&Value::bytes(vec![1, 2]), &Value::bytes(vec![1, 2])));
    assert!(!deep_equals(&Value::bytes(vec![1, 2]), &Value::bytes(vec![1, 3])));
    assert!(!deep_equals(&Value::bytes(vec![1, 2]), &Value::string("AQI=")), "control: the wire text is not the bytes");
}

#[test]
fn json_integers_parse_to_ints_and_decimals_to_numbers() {
    let parsed = eval(r#"["json/parse", "{\"a\":5,\"b\":5.5,\"c\":1152921504606846977}", "Row"]"#);
    let fields = parsed.as_object().unwrap();
    assert!(matches!(fields.get("a"), Some(Value::Int(5))));
    assert!(matches!(fields.get("b"), Some(Value::Number(_))));
    assert!(matches!(fields.get("c"), Some(Value::Int(1152921504606846977))));
}

// H1 (G-ORBITAL-SHELL-TYPESCRIPT-108, -147): the program orders and groups rows, so the web host's `sortRows` and
// `groupRows` can go. These two pin what the kernel operators must do first. Run with `-- --ignored`.

#[test]
fn g_orbital_shell_typescript_108_group_by_a_field_keeps_first_seen_group_order() {
    let out = eval(r#"["array/groupBy", [{"s": "z"}, {"s": "a"}, {"s": "m"}, {"s": "b"}, {"s": "q"}, {"s": "c"}], "s"]"#);
    let keys: Vec<String> = out.as_object().expect("object").keys().map(|k| k.to_string()).collect();
    assert_eq!(keys, ["z", "a", "m", "b", "q", "c"]);
}

#[test]
fn g_orbital_shell_typescript_108_sort_by_a_key_puts_rows_missing_it_last_in_both_directions() {
    let rows = r#"[{"n": 2}, {"k": 1}, {"n": 1}]"#;
    assert_eq!(
        eval(&format!(r#"["array/sort", {rows}, "n", "asc"]"#)),
        eval(r#"[{"n": 1}, {"n": 2}, {"k": 1}]"#),
        "ascending: the row without `n` comes last"
    );
    assert_eq!(
        eval(&format!(r#"["array/sort", {rows}, "n", "desc"]"#)),
        eval(r#"[{"n": 2}, {"n": 1}, {"k": 1}]"#),
        "descending: the row without `n` still comes last"
    );
    assert_eq!(
        eval(r#"["array/sort", [2, null, 1], null, "asc"]"#),
        eval("[1, 2, null]"),
        "plain values: null last ascending"
    );
    assert_eq!(
        eval(r#"["array/sort", [2, null, 1], null, "desc"]"#),
        eval("[2, 1, null]"),
        "plain values: null last descending"
    );
    assert_eq!(
        eval(r#"["array/sort", [{"n": 2}, {"n": null}, {"n": 1}], "n", "desc"]"#),
        eval(r#"[{"n": 2}, {"n": 1}, {"n": null}]"#),
        "an explicit null key is last too"
    );
}

#[test]
fn control_g_orbital_shell_typescript_108_sort_by_a_key_orders_rows_in_the_kernel() {
    assert_eq!(
        eval(r#"["array/sort", [{"n": 2}, {"n": 3}, {"n": 1}], "n", "desc"]"#),
        eval(r#"[{"n": 3}, {"n": 2}, {"n": 1}]"#)
    );
}

// G-CROSS-906: dates in text follow the viewer's language.
#[test]
fn time_format_locale_writes_the_date_the_viewers_language_does() {
    let in_locale = |code: &str, call: &str| {
        let ctx = crate::evaluator::context::BindingContextBuilder::new().locale(Value::string(code)).build();
        eval_with_ctx(call, &ctx)
    };
    assert_eq!(in_locale("sl", r#"["time/format-locale", "2026-11-20", "date"]"#), Value::string("20. 11. 2026"));
    assert_eq!(in_locale("en", r#"["time/format-locale", "2026-11-20", "date"]"#), Value::string("20 Nov 2026"));
    assert_eq!(in_locale("sl-SI", r#"["time/format-locale", "2026-11-20", "day-month"]"#), Value::string("20. 11."));
    assert_eq!(in_locale("sl", r#"["time/format-locale", "2026-11-20", "month"]"#), Value::string("november 2026"));
    assert_eq!(
        in_locale("en", r#"["time/format-locale", "2026-11-20T14:05:00Z", "datetime"]"#),
        Value::string("20 Nov 2026, 14:05")
    );
}

#[test]
fn time_format_locale_writes_weekdays_in_the_viewers_language() {
    let in_locale = |code: &str, call: &str| {
        let ctx = crate::evaluator::context::BindingContextBuilder::new().locale(Value::string(code)).build();
        eval_with_ctx(call, &ctx)
    };
    assert_eq!(in_locale("sl", r#"["time/format-locale", "2026-12-05", "weekday"]"#), Value::string("sobota"));
    assert_eq!(in_locale("en", r#"["time/format-locale", "2026-12-05", "weekday"]"#), Value::string("Saturday"));
    assert_eq!(in_locale("sl-SI", r#"["time/format-locale", "2026-11-30", "weekday-short"]"#), Value::string("pon"));
    assert_eq!(in_locale("en", r#"["time/format-locale", "2026-11-30", "weekday-short"]"#), Value::string("Mon"));
    assert_eq!(
        in_locale("sl", r#"["time/format-locale", "2026-12-16", "weekday-day-month"]"#),
        Value::string("sreda, 16. 12.")
    );
    assert_eq!(
        in_locale("en", r#"["time/format-locale", "2026-12-16", "weekday-day-month"]"#),
        Value::string("Wednesday 16 Dec")
    );
    assert_eq!(
        in_locale("sl", r#"["time/format-locale", "2026-12-06T10:00:00Z", "weekday-short-day-month"]"#),
        Value::string("ned 6. 12.")
    );
    assert_eq!(
        in_locale("en", r#"["time/format-locale", "2026-12-06", "weekday-short-day-month"]"#),
        Value::string("Sun 6 Dec")
    );
}

#[test]
fn control_time_format_weekday_tokens_stay_english_without_a_locale() {
    assert_eq!(eval(r#"["time/format", "2026-12-05", "dddd"]"#), Value::string("Saturday"));
}

#[test]
fn edge_time_format_locale_refuses_an_unknown_locale_and_a_clock_on_a_date() {
    let err = |code: &str, call: &str| {
        let ctx = crate::evaluator::context::BindingContextBuilder::new().locale(Value::string(code)).build();
        let expr: SExpression = from_json_str(call).unwrap();
        Evaluator::new().evaluate(&expr, &ctx).unwrap_err().to_string()
    };
    assert!(err("xx", r#"["time/format-locale", "2026-11-20", "date"]"#).contains("no date table"));
    assert!(err("sl", r#"["time/format-locale", "2026-11-20", "datetime"]"#).contains("time"));
    assert!(err("en", r#"["time/format-locale", "2026-11-20", "week"]"#).contains("style"));
}

#[test]
fn empty_list_and_record_literals_share_one_allocation() {
    let value = eval(r#"[["list", [], []], ["list", {}, {}]]"#);
    let Value::Array(rows) = &value else { panic!("a list, not {value:?}") };
    let pair = |row: &Value| match row {
        Value::Array(items) => (items.view().get(0).unwrap().into_owned(), items.view().get(1).unwrap().into_owned()),
        other => panic!("a list, not {other:?}"),
    };
    let (Value::Array(a), Value::Array(b)) = pair(&rows.view().get(0).unwrap().into_owned()) else { panic!("lists") };
    assert!(orbital_core_base::value::Shared::ptr_eq(&a, &b), "two [] literals are one allocation");
    let (Value::Object(c), Value::Object(d)) = pair(&rows.view().get(1).unwrap().into_owned()) else { panic!("records") };
    assert!(orbital_core_base::value::Shared::ptr_eq(&c, &d), "two {{}} literals are one allocation");
}

#[test]
fn control_a_write_to_a_shared_empty_list_copies_it() {
    let value = eval(r#"["let", [["a", []]], ["list", ["array/append", "@a", 1], "@a"]]"#);
    assert_eq!(value, from_json_str::<Value>("[[1], []]").unwrap());
}
