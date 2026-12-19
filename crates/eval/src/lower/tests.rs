use orbital_core_base::json_value::{from_json_str, from_json_value};
use super::*;

#[test]
fn nested_sampler_lowering_fits_an_ordinary_worker_stack() {
    let mut expr = SExpression::Number(1.0);
    let mut expected = OirExpr::number(1.0);
    for _ in 0..128 {
        expr = call(
            "if",
            vec![
                SExpression::Bool(true),
                call("+", vec![SExpression::Number(2.0), expr]),
                SExpression::Number(0.0),
            ],
        );
        expected = OirExpr::if_then_else(
            OirExpr::bool(true),
            OirExpr::add(OirExpr::number(2.0), expected),
            OirExpr::number(0.0),
        );
    }
    let lowered = std::thread::Builder::new()
        .name("lowering-ordinary-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(move || lower_sexpr(&expr))
        .expect("ordinary worker starts")
        .join()
        .expect("ordinary worker finishes")
        .expect("sampler expression lowers");
    assert_eq!(lowered, expected);
}

#[test]
fn syntax_names_are_not_lowered_as_children_and_a_declared_shape_is_kept_as_text() {
    let expr = call(
        "let",
        vec![
            SExpression::Array(
                vec![SExpression::Array(
                    vec![
                        SExpression::string("if"),
                        SExpression::Number(7.0),
                        SExpression::string("{\"type\":\"number\"}"),
                    ]
                    .into(),
                )]
                .into(),
            ),
            SExpression::string("@local.if"),
        ],
    );
    let expected = OirExpr::call(
        "let",
        vec![
            OirExpr::array(vec![OirExpr::array(vec![
                OirExpr::string("if"),
                OirExpr::number(7.0),
                OirExpr::string("{\"type\":\"number\"}"),
            ])]),
            OirExpr::binding(OirBinding::parse("@local.if").expect("local binding")),
        ],
    );
    assert_eq!(lower_sexpr(&expr), Ok(expected));
    let pair = call(
        "let",
        vec![
            SExpression::Array(
                vec![SExpression::Array(
                    vec![SExpression::string("if"), SExpression::Number(7.0)].into(),
                )]
                .into(),
            ),
            SExpression::string("@local.if"),
        ],
    );
    assert!(lower_sexpr(&pair).is_ok(), "control: a pair lowers");
    let malformed = call(
        "let",
        vec![
            SExpression::Array(
                vec![SExpression::Array(
                    vec![
                        SExpression::string("x"),
                        SExpression::Number(7.0),
                        SExpression::Number(1.0),
                    ]
                    .into(),
                )]
                .into(),
            ),
            SExpression::string("@local.x"),
        ],
    );
    assert!(lower_sexpr(&malformed).is_err());
}

#[test]
fn child_failures_keep_the_canonical_argument_order() {
    let left = call("if", vec![SExpression::Bool(true)]);
    let right = call("not", vec![]);
    let first = lower_sexpr(&left).expect_err("left child is malformed");
    assert_eq!(lower_sexpr(&call("+", vec![left, right])), Err(first));
}

#[test]
fn synthesized_batch_requests_keep_their_lowered_contracts() {
    let batch: SExpression = from_json_value(&serde_json::json!([
        "persist", "batch", [["create", "Task", {"id":"@entity.id"}]]
    ]))
    .expect("batch input");
    let OirExpr::Effect { effect } = lower_sexpr(&batch).expect("batch lowers") else {
        panic!("batch effect");
    };
    let OirEffect::PersistBatch { ops, entities, .. } = orbital_core_base::value::Shared::into_inner(effect) else {
        panic!("batch effect");
    };
    assert_eq!(entities, vec!["Task"]);
    let mut row = orbital_core_base::ir::expr::OirFields::default();
    row.insert(
        "id".into(),
        OirExpr::binding(OirBinding::parse("@entity.id").unwrap()),
    );
    assert_eq!(
        ops,
        OirExpr::array(vec![OirExpr::call(
            "list",
            vec![
                OirExpr::string("create"),
                OirExpr::string("Task"),
                OirExpr::object(row),
            ]
        )])
    );
}

fn call(op: &str, args: Vec<SExpression>) -> SExpression {
    let mut items = vec![SExpression::string(op)];
    items.extend(args);
    SExpression::Array(items.into())
}

fn lowered_log_level(
    args: Vec<SExpression>,
) -> Result<orbital_core_base::ir::effects::OirLogLevel, LowerError> {
    match lower_sexpr(&call("log", args))? {
        OirExpr::Effect { effect } => match orbital_core_base::value::Shared::into_inner(effect) {
            OirEffect::Log { level, .. } => Ok(level),
            other => panic!("not a log effect: {other:?}"),
        },
        other => panic!("not an effect: {other:?}"),
    }
}

#[test]
fn a_log_lowers_its_trailing_level() {
    use orbital_core_base::ir::effects::OirLogLevel;
    let level = |l: &str| {
        lowered_log_level(vec![SExpression::string("m"), SExpression::string(l)]).unwrap()
    };
    assert_eq!(level("debug"), OirLogLevel::Debug);
    assert_eq!(level("warn"), OirLogLevel::Warn);
    assert_eq!(level("error"), OirLogLevel::Error);
}

#[test]
fn control_a_log_without_a_level_lowers_as_info() {
    let level = lowered_log_level(vec![SExpression::string("m")]).unwrap();
    assert_eq!(level, orbital_core_base::ir::effects::OirLogLevel::Info);
}

#[test]
fn a_log_level_outside_the_four_is_refused() {
    assert!(
        lowered_log_level(vec![SExpression::string("m"), SExpression::string("loud")]).is_err()
    );
    assert!(lowered_log_level(vec![SExpression::string("m"), SExpression::Number(1.0)]).is_err());
}

#[test]
fn an_operator_call_lowers_and_keeps_its_bindings() {
    let lowered = lower_sexpr(&call(
        "+",
        vec![
            SExpression::Number(1.0),
            SExpression::string("@entity.count"),
        ],
    ))
    .expect("lowers");
    assert!(lowered
        .collect_bindings()
        .iter()
        .any(|b| b.root == OirBindingRoot::Entity));
}

fn bindings_of(op: &str, n: usize) -> Result<Vec<String>, LowerError> {
    let args = (0..n)
        .map(|i| SExpression::string(format!("@entity.a{i}")))
        .collect();
    let lowered = lower_sexpr(&call(op, args))?;
    let mut names: Vec<String> = lowered
        .collect_bindings()
        .iter()
        .map(|b| b.path.join("."))
        .collect();
    names.sort();
    Ok(names)
}

#[test]
fn an_n_ary_sum_or_product_lowers_every_operand() {
    for op in ["+", "*"] {
        assert_eq!(
            bindings_of(op, 4).expect("lowers"),
            ["a0", "a1", "a2", "a3"],
            "{op}"
        );
    }
}

#[test]
fn an_n_ary_sum_or_product_stays_one_call_over_all_its_operands() {
    for op in ["+", "*"] {
        let lowered = lower_sexpr(&call(
            op,
            vec![SExpression::Number(9.0), SExpression::Number(4.0), SExpression::Number(2.0)],
        ))
        .expect("lowers");
        let OirExpr::Call { function, args } = lowered else {
            panic!("an n-ary {op} stays a call: {lowered:?}");
        };
        assert_eq!(function, op);
        assert_eq!(args.len(), 3, "{op}");
    }
}

#[test]
fn control_a_two_operand_sum_is_a_binary_node_and_an_n_ary_or_still_folds() {
    let sum = lower_sexpr(&call("+", vec![SExpression::Number(1.0), SExpression::Number(2.0)])).expect("lowers");
    assert!(matches!(sum, OirExpr::BinaryOp { op: OirBinaryOp::Add, .. }), "{sum:?}");
    let any = lower_sexpr(&call(
        "or",
        vec![SExpression::Bool(false), SExpression::Bool(false), SExpression::Bool(true)],
    ))
    .expect("lowers");
    assert!(matches!(any, OirExpr::BinaryOp { op: OirBinaryOp::Or, .. }), "{any:?}");
}

#[test]
fn every_table_operator_with_side_effects_and_no_evaluation_mode_lowers_to_an_effect_node() {
    use orbital_core_base::language::registry::operators;
    let mut calls: Vec<String> = Vec::new();
    for (name, declared) in operators().iter() {
        if !declared.has_side_effects || declared.evaluation.is_some() {
            continue;
        }
        let args = (0..declared.min_arity).map(|_| SExpression::string("x")).collect();
        if let Ok(lowered) = lower_sexpr(&call(name, args)) {
            if !matches!(lowered, OirExpr::Effect { .. }) {
                calls.push(name.clone());
            }
        }
    }
    calls.sort_unstable();
    assert!(calls.is_empty(), "effects lowered as plain nodes: {calls:?}");
}

#[test]
fn control_a_difference_quotient_or_remainder_of_three_operands_is_refused_by_its_declared_arity() {
    for op in ["-", "/", "%"] {
        assert!(bindings_of(op, 3).is_err(), "{op}");
    }
}

#[test]
fn control_binary_arithmetic_of_two_operands_is_unchanged() {
    for op in ["+", "-", "*", "/", "%"] {
        assert_eq!(bindings_of(op, 2).expect("lowers"), ["a0", "a1"], "{op}");
    }
}

fn fetch_with(options: serde_json::Value) -> OirEffect {
    let expr: SExpression =
        from_json_value(&serde_json::json!(["fetch", "Doc", options])).unwrap();
    match lower_sexpr(&expr).expect("lowers") {
        OirExpr::Effect { effect } => orbital_core_base::value::Shared::into_inner(effect),
        other => panic!("not an effect: {other:?}"),
    }
}

#[test]
fn a_fetch_nearest_option_lowers_with_its_bindings_and_without_it_the_field_is_absent() {
    let OirEffect::Fetch { nearest, .. } = fetch_with(serde_json::json!({
        "nearest": { "field": "embedding", "vector": "@entity.embedding", "k": 3 }
    })) else {
        panic!("not a fetch")
    };
    let nearest = nearest.expect("nearest lowered");
    assert!(nearest
        .collect_bindings()
        .iter()
        .any(|b| b.root == OirBindingRoot::Entity));
    // control: no option, no field
    let OirEffect::Fetch { nearest, .. } = fetch_with(serde_json::json!({ "limit": 2 })) else {
        panic!("not a fetch")
    };
    assert!(nearest.is_none());
}

#[test]
fn control_a_literal_lowers_to_itself() {
    assert_eq!(
        lower_sexpr(&SExpression::Bool(true)),
        Ok(OirExpr::bool(true))
    );
}

#[test]
fn a_malformed_call_is_an_invalid_sexpr_error() {
    let error = lower_sexpr(&call("if", vec![SExpression::Bool(true)])).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("Failed to resolve S-expression: "),
        "{error}"
    );
}

#[test]
fn a_head_with_a_namespace_separator_is_namespaced_and_a_plain_word_is_not() {
    assert!(is_namespaced_head("almadar-behaviors/workflow"));
    assert!(!is_namespaced_head("plain"));
}

#[test]
fn the_list_marker_is_stripped_and_nothing_else() {
    let marked = [SExpression::string("list"), SExpression::Number(1.0)];
    assert_eq!(strip_literal_list_marker(&marked), &marked[1..]);
    let bare = [SExpression::string("+"), SExpression::Number(1.0)];
    assert_eq!(strip_literal_list_marker(&bare), &bare[..]);
}

#[test]
fn a_marked_batch_tuple_is_an_op_tuple_and_lowers_with_one_marker() {
    use orbital_core_base::persist_batch::{is_op_tuple, op_tuple};
    let marked: SExpression =
        from_json_value(&serde_json::json!(["list", "delete", "E", "@r.id"])).unwrap();
    let bare: SExpression =
        from_json_value(&serde_json::json!(["delete", "E", "@r.id"])).unwrap();
    assert!(is_op_tuple(&marked), "a data-marked tuple is an op tuple");
    assert_eq!(
        op_tuple(&marked).map(|t| t.len()),
        Some(3),
        "its items are read without the marker"
    );
    assert!(is_op_tuple(&bare), "control: a bare tuple still is");
    let batch = |tuple: serde_json::Value| -> String {
        let call: SExpression = from_json_value(&serde_json::json!([
            "persist",
            "batch",
            ["array/map", "@payload.xs", ["fn", "r", tuple]]
        ]))
        .unwrap();
        format!("{:?}", lower_sexpr(&call).expect("lowers"))
    };
    let lowered = batch(serde_json::json!(["list", "delete", "E", "@r.id"]));
    assert!(
        !lowered.contains("\"list\", \"list\"") && lowered.matches("\"list\"").count() <= 1,
        "one marker: {lowered}"
    );
    assert_eq!(
        lowered,
        batch(serde_json::json!(["delete", "E", "@r.id"])),
        "control: marked and bare tuples lower alike"
    );
}

#[test]
fn a_browser_tab_effect_lowers_with_its_request_key_and_routes() {
    use orbital_core_base::tab::TabOp;
    let open: SExpression = from_json_value(&serde_json::json!([
        "browser/tab-open",
        { "url": "@config.searchUrl", "active": false },
        { "key": "@entity.id", "emit": { "success": "OPENED", "failure": "OPEN_FAILED" } }
    ]))
    .expect("s-expression");
    let OirExpr::Effect { effect } = lower_sexpr(&open).expect("lowers") else {
        panic!("not an effect")
    };
    let OirEffect::BrowserTab {
        op,
        request,
        key,
        emit,
    } = orbital_core_base::value::Shared::into_inner(effect)
    else {
        panic!("not a tab effect")
    };
    assert_eq!(op, TabOp::Open);
    assert!(
        matches!(request, OirExpr::Object { ref fields } if fields.contains_key("url") && fields.contains_key("active"))
    );
    assert!(key.is_some());
    assert_eq!(
        emit.expect("routes").failure.as_deref(),
        Some("OPEN_FAILED")
    );
    for tab_op in TabOp::ALL {
        let bare: SExpression =
            from_json_value(&serde_json::json!([tab_op.name(), {}])).expect("s-expression");
        let OirExpr::Effect { effect } = lower_sexpr(&bare).expect("lowers") else {
            panic!("not an effect")
        };
        assert_eq!(effect.kind(), tab_op.name());
    }
}

#[test]
fn control_a_browser_tab_effect_without_a_request_is_invalid() {
    let none: SExpression =
        from_json_value(&serde_json::json!(["browser/tab-list"])).expect("s-expression");
    assert!(lower_sexpr(&none).is_err());
    let many: SExpression =
        from_json_value(&serde_json::json!(["browser/tab-list", {}, {}, {}]))
            .expect("s-expression");
    assert!(lower_sexpr(&many).is_err());
}

#[test]
fn the_retired_oal_family_no_longer_resolves_to_an_operator() {
    use crate::evaluator::operators::get_operator;
    assert!(get_operator("oal/battery-status").is_none());
    assert!(get_operator("oal/cpu-usage").is_none());
    assert!(get_operator("os/path-join").is_some());
}

#[test]
fn identical_subtrees_at_different_positions_each_lower_in_place() {
    let expr: SExpression = from_json_str(
        r#"["if", ["=", "@a", 1], ["+", ["-", 2, 3], ["-", 2, 3]], ["+", ["-", 2, 3], 9]]"#,
    )
    .unwrap();
    let product = || OirExpr::sub(OirExpr::number(2.0), OirExpr::number(3.0));
    let expected = OirExpr::if_then_else(
        OirExpr::eq(
            OirExpr::binding(OirBinding::parse("@a").expect("binding")),
            OirExpr::number(1.0),
        ),
        OirExpr::add(product(), product()),
        OirExpr::add(product(), OirExpr::number(9.0)),
    );
    assert_eq!(lower_sexpr(&expr), Ok(expected));
}

#[test]
fn control_distinct_subtrees_lower_in_place() {
    let expr: SExpression = from_json_str(r#"["+", ["-", 2, 3], ["-", 4, 5]]"#).unwrap();
    let product = |a: f64, b: f64| OirExpr::sub(OirExpr::number(a), OirExpr::number(b));
    assert_eq!(
        lower_sexpr(&expr),
        Ok(OirExpr::add(product(2.0, 3.0), product(4.0, 5.0)))
    );
}

#[test]
fn a_raw_callback_body_that_reads_the_element_lowers_to_a_lambda() {
    for body in [
        r#"{"value": "@item", "label": ["str/concat", "", "@item"]}"#,
        r#"["str/concat", "", "@item"]"#,
        r#"["+", "@item", "@index"]"#,
    ] {
        let expr: SExpression =
            from_json_str(&format!(r#"["array/map", [1, 2], {body}]"#)).unwrap();
        let lowered = format!("{:?}", lower_sexpr(&expr).unwrap());
        assert!(
            lowered.contains("Lambda"),
            "{body} lowers to a lambda: {lowered}"
        );
    }
    let constant: SExpression =
        from_json_str(r#"["array/map", [1, 2], ["fn", "x", "@x"]]"#).unwrap();
    assert_eq!(
        format!("{:?}", lower_sexpr(&constant).unwrap())
            .matches("Lambda")
            .count(),
        1,
        "control: a written lambda stays the one lambda"
    );
}

#[test]
fn a_raw_callback_body_becomes_the_lambda_the_compiler_lowers_it_to() {
    let mut expr: SExpression = from_json_str(
        r#"["set", "@entity.bars", ["array/map", "@entity.values", {"value": "@item", "label": ["str/concat", "", "@item"]}]]"#,
    )
    .unwrap();
    raw_callbacks_as_lambdas(&mut expr);
    let expected: SExpression = from_json_str(
        r#"["set", "@entity.bars", ["array/map", "@entity.values", ["fn", ["item", "index"], {"value": "@item", "label": ["str/concat", "", "@item"]}]]]"#,
    )
    .unwrap();
    assert_eq!(expr, expected);
    let reduce: SExpression =
        from_json_str(r#"["array/reduce", [1, 2], 0, ["+", "@acc", "@item"]]"#).unwrap();
    let mut wrapped = reduce.clone();
    raw_callbacks_as_lambdas(&mut wrapped);
    assert_eq!(
        wrapped,
        from_json_str::<SExpression>(
            r#"["array/reduce", [1, 2], 0, ["fn", ["acc", "item"], ["+", "@acc", "@item"]]]"#
        )
        .unwrap()
    );
}

#[test]
fn control_a_written_lambda_a_value_slot_and_quoted_data_stay_as_written() {
    for json in [
        r#"["array/map", [1, 2], ["fn", "x", "@x"]]"#,
        r#"["array/filter", "@entity.rows", ["object/get", "@config", "pred"]]"#,
        r#"["array/filter", ["object/get", "@item", "children"], ["fn", "c", true]]"#,
        r#"["quote", ["array/map", [1], ["+", "@item", 1]]]"#,
        r#"["array/findIndex", [1, 2], [">", "@item", 1]]"#,
    ] {
        let original: SExpression = from_json_str(json).unwrap();
        let mut expr = original.clone();
        raw_callbacks_as_lambdas(&mut expr);
        assert_eq!(expr, original, "{json}");
    }
}

#[test]
fn g_cross_450_a_one_argument_minus_lowers_to_a_negation() {
    let lowered = lower_sexpr(&call("-", vec![SExpression::Number(5.0)])).expect("unary minus lowers");
    assert_eq!(lowered, OirExpr::neg(OirExpr::number(5.0)));
    let binary = lower_sexpr(&call("-", vec![SExpression::Number(5.0), SExpression::Number(2.0)])).expect("binary minus lowers");
    assert_eq!(binary, OirExpr::sub(OirExpr::number(5.0), OirExpr::number(2.0)));
}

fn lowered_navigate(options: serde_json::Value) -> OirEffect {
    let expr: SExpression =
        from_json_value(&serde_json::json!(["navigate", "?open=task:t1", null, options])).unwrap();
    match lower_sexpr(&expr).expect("lowers") {
        OirExpr::Effect { effect } => orbital_core_base::value::Shared::into_inner(effect),
        other => panic!("not an effect: {other:?}"),
    }
}

#[test]
fn a_navigate_replace_option_lowers_beside_its_crumb() {
    let OirEffect::Navigate { crumb, replace, .. } =
        lowered_navigate(serde_json::json!({ "crumb": "Task", "replace": true }))
    else {
        panic!("not a navigate")
    };
    assert_eq!(replace, Some(OirExpr::Bool { value: true }));
    assert!(crumb.is_some());
}

#[test]
fn control_a_navigate_without_replace_lowers_none() {
    let OirEffect::Navigate { crumb, replace, .. } =
        lowered_navigate(serde_json::json!({ "crumb": "Task" }))
    else {
        panic!("not a navigate")
    };
    assert!(replace.is_none());
    assert!(crumb.is_some());
}

#[test]
fn a_batch_built_with_concat_wraps_every_op_tuple_like_a_literal_list() {
    let lower = |ops: serde_json::Value| -> String {
        let call: SExpression =
            from_json_value(&serde_json::json!(["persist", "batch", ops])).unwrap();
        format!("{:?}", lower_sexpr(&call).expect("lowers"))
    };
    let bare = lower(serde_json::json!([
        "array/concat",
        [["create", "A", {}]],
        ["array/map", "@xs", ["fn", "s", ["create", "B", {}]]]
    ]));
    let marked = lower(serde_json::json!([
        "array/concat",
        [["list", "create", "A", {}]],
        ["array/map", "@xs", ["fn", "s", ["list", "create", "B", {}]]]
    ]));
    assert_eq!(bare, marked);
}

#[test]
fn control_a_batch_binding_lowers_untouched() {
    let call: SExpression =
        from_json_value(&serde_json::json!(["persist", "batch", "@payload.ops"])).unwrap();
    assert!(lower_sexpr(&call).is_ok());
}

fn lowered_effect(json: serde_json::Value) -> Result<OirEffect, LowerError> {
    let sexpr: SExpression = from_json_value(&json).expect("s-expression");
    match lower_sexpr(&sexpr)? {
        OirExpr::Effect { effect } => Ok((*effect).clone()),
        other => panic!("not an effect: {other:?}"),
    }
}

fn shared_block() -> SExpression {
    from_json_value(&serde_json::json!({ "style": { "padding": 12, "gap": [4, 8] }, "label": "@entity.title" })).expect("block")
}

fn object_fields(expr: &OirExpr) -> &orbital_core_base::value::Shared<orbital_core_base::ir::expr::OirFields> {
    match expr {
        OirExpr::Object { fields } => fields,
        other => panic!("expected an object, got {other:?}"),
    }
}

#[test]
fn camera_host_asks_lower_with_their_facing_formats_and_three_routes() {
    let routes = serde_json::json!({ "success": "GOT", "failure": "FAILED", "cancelled": "DISMISSED" });
    let OirEffect::BrowserCameraCapture { facing, emit } =
        lowered_effect(serde_json::json!(["browser/camera-capture", { "facing": "environment", "emit": routes }]))
            .expect("lowers")
    else {
        panic!("not a camera capture")
    };
    assert_eq!(facing, OirExpr::string("environment"));
    let emit = emit.expect("routes");
    assert_eq!(emit.success.as_deref(), Some("GOT"));
    assert_eq!(emit.failure.as_deref(), Some("FAILED"));
    assert_eq!(emit.cancelled.as_deref(), Some("DISMISSED"));

    let scan = lowered_effect(serde_json::json!([
        "browser/scan-code",
        { "facing": "user", "formats": ["qr_code", "ean_13"], "emit": routes }
    ]))
    .expect("lowers");
    assert_eq!(scan.kind(), "browser/scan-code");
    let OirEffect::BrowserScanCode { facing, formats, emit } = scan else {
        panic!("not a scan")
    };
    assert_eq!(facing, OirExpr::string("user"));
    assert_eq!(formats, OirExpr::array(vec![OirExpr::string("qr_code"), OirExpr::string("ean_13")]));
    assert_eq!(emit.expect("routes").cancelled.as_deref(), Some("DISMISSED"));

    let bound = lowered_effect(serde_json::json!(["browser/camera-capture", { "facing": "@config.facing" }]))
        .expect("a bound facing lowers");
    assert!(matches!(bound, OirEffect::BrowserCameraCapture { emit: None, .. }));

    let wire = serde_json::to_value(&bound).expect("serializes");
    let back: OirEffect = from_json_value(&wire).expect("round trips");
    assert_eq!(back, bound);
}

#[test]
fn control_a_camera_host_ask_with_a_bad_option_is_refused() {
    for bad in [
        serde_json::json!(["browser/camera-capture", { "facing": "sideways" }]),
        serde_json::json!(["browser/camera-capture", {}]),
        serde_json::json!(["browser/camera-capture", "environment"]),
        serde_json::json!(["browser/scan-code", { "facing": "environment" }]),
        serde_json::json!(["browser/scan-code", { "facing": "rear", "formats": ["qr_code"] }]),
        serde_json::json!(["browser/scan-code", { "facing": "user", "formats": 7 }]),
        serde_json::json!(["browser/camera-capture", { "facing": "user", "emit": { "success": 1 } }]),
    ] {
        assert!(lowered_effect(bad.clone()).is_err(), "{bad}");
    }
    assert!(
        lowered_effect(serde_json::json!(["browser/scan-code", { "facing": "user", "formats": ["qr_code"] }])).is_ok(),
        "control: the well-formed ask lowers"
    );
}

#[test]
fn a_block_used_twice_lowers_to_one_shared_node() {
    let block = shared_block();
    let lowered = lower_sexpr(&call("if", vec![SExpression::Bool(true), block.clone(), block])).expect("lowers");
    let OirExpr::Conditional { then_branch, else_branch, .. } = lowered else { panic!("a conditional") };
    assert!(orbital_core_base::value::Shared::ptr_eq(object_fields(&then_branch), object_fields(&else_branch)));
}

#[test]
fn a_session_shares_one_block_across_expressions() {
    let block = shared_block();
    let session = LowerSession::default();
    let first = lower_sexpr_in(&call("if", vec![SExpression::Bool(true), block.clone(), SExpression::Null]), &session).expect("first");
    let second = lower_sexpr_in(&call("if", vec![SExpression::Bool(false), SExpression::Null, block]), &session).expect("second");
    let (OirExpr::Conditional { then_branch, .. }, OirExpr::Conditional { else_branch, .. }) = (&first, &second) else { panic!("conditionals") };
    assert!(orbital_core_base::value::Shared::ptr_eq(object_fields(then_branch), object_fields(else_branch)));
}

#[test]
fn control_a_shared_block_lowers_to_what_a_copy_lowers_to() {
    let block = shared_block();
    let copy: SExpression = from_json_value(&serde_json::json!({ "style": { "padding": 12, "gap": [4, 8] }, "label": "@entity.title" })).expect("copy");
    let shared = lower_sexpr(&call("if", vec![SExpression::Bool(true), block.clone(), block])).expect("shared");
    let separate = lower_sexpr(&call("if", vec![SExpression::Bool(true), copy.clone(), copy])).expect("separate");
    assert_eq!(shared, separate);
}

#[test]
fn control_a_write_to_one_lowered_use_leaves_the_other() {
    let block = shared_block();
    let lowered = lower_sexpr(&call("if", vec![SExpression::Bool(true), block.clone(), block])).expect("lowers");
    let OirExpr::Conditional { mut then_branch, else_branch, .. } = lowered else { panic!("a conditional") };
    if let OirExpr::Object { fields } = &mut *then_branch {
        fields.insert("label".to_string(), OirExpr::string("changed"));
    }
    assert_eq!(object_fields(&else_branch).get("label"), Some(&OirExpr::binding(OirBinding::parse("@entity.title").expect("binding"))));
    assert_eq!(object_fields(&then_branch).get("label"), Some(&OirExpr::string("changed")));
}

fn text(value: &str) -> SExpression {
    SExpression::string(value.to_string())
}

fn calls_in(source: &SExpression) -> usize {
    match source {
        SExpression::Array(items) => {
            let own = usize::from(recognized_call_head(source).is_some());
            let skipped = usize::from(matches!(items.first(), Some(SExpression::String(head)) if head.as_str() == "let"));
            own + items
                .iter()
                .enumerate()
                .filter(|(index, _)| !(skipped == 1 && *index == 1))
                .map(|(_, item)| calls_in(item))
                .sum::<usize>()
                + if skipped == 1 {
                    match &items[1] {
                        SExpression::Array(pairs) => pairs
                            .iter()
                            .map(|pair| match pair {
                                SExpression::Array(kv) => kv.iter().skip(1).map(calls_in).sum::<usize>(),
                                _ => 0,
                            })
                            .sum(),
                        _ => 0,
                    }
                } else {
                    0
                }
        }
        SExpression::Object(fields) => fields.iter().map(|(_, value)| calls_in(value)).sum(),
        _ => 0,
    }
}

fn reached(source: &SExpression, lowered: &OirExpr) -> usize {
    let own = usize::from(matches!(source, SExpression::Array(_)) && recognized_call_head(source).is_some());
    own + paired_children(source, lowered)
        .into_iter()
        .map(|(child, lowered_child)| reached(child, lowered_child))
        .sum::<usize>()
}

#[test]
fn paired_children_reach_every_call_list() {
    let mut record = SObject::default();
    record.insert("a".into(), call("+", vec![SExpression::Number(1.0), SExpression::Number(2.0)]));
    let sum = |a: SExpression| call("+", vec![a, SExpression::Number(1.0)]);
    let cases = vec![
        call("set", vec![text("@entity.n"), call("let", vec![SExpression::Array(vec![SExpression::Array(vec![text("x"), SExpression::Number(2.0)].into())].into()), sum(text("@x"))])]),
        call("if", vec![call("==", vec![sum(text("@entity.n")), SExpression::Number(1.0)]), sum(text("@entity.n")), sum(text("@entity.m"))]),
        call("and", vec![call("<", vec![sum(text("@a")), text("@b")]), call("or", vec![text("@c"), call("not", vec![sum(text("@d"))]), sum(text("@e"))]), text("@f")]),
        call("-", vec![sum(text("@a"))]),
        call("emit", vec![text("E"), SExpression::object(record)]),
        call("array/length", vec![call("list", vec![SExpression::Number(1.0), sum(text("@a"))])]),
        call("array/map", vec![call("list", vec![SExpression::Number(1.0)]), call("fn", vec![text("x"), sum(text("@x"))])]),
        call("array/map", vec![call("list", vec![SExpression::Number(1.0)]), sum(text("@item"))]),
        call("if", vec![SExpression::Bool(true), call("set", vec![text("@entity.n"), sum(text("@entity.n"))]), call("emit", vec![text("E"), sum(text("@entity.n"))])]),
        call("*", vec![sum(text("@a")), sum(text("@b")), sum(text("@c"))]),
        call("set", vec![call("path", vec![text("form"), text("@payload.f")]), sum(text("@a"))]),
    ];
    let sum_json = serde_json::json!(["+", "@x", 1]);
    let effect_cases: Vec<serde_json::Value> = vec![
        serde_json::json!(["emit", "E"]),
        serde_json::json!(["persist", "create", "Task", { "n": sum_json }]),
        serde_json::json!(["persist", "update", "Task", { "n": sum_json }, { "emit": { "success": "OK" } }]),
        serde_json::json!(["persist", "batch", [["create", "Task", { "n": sum_json }]]]),
        serde_json::json!(["fetch", "Task", { "filter": sum_json, "orderBy": sum_json, "offset": sum_json, "limit": sum_json, "nearest": { "k": sum_json } }]),
        serde_json::json!(["fetch", "Task", { "id": sum_json }]),
        serde_json::json!(["navigate", sum_json, { "a": sum_json }, { "crumb": sum_json, "replace": sum_json }]),
        serde_json::json!(["navigate-back"]),
        serde_json::json!(["call-service", "svc", "act", { "n": sum_json }, { "key": sum_json, "emit": { "success": "OK" } }]),
        serde_json::json!(["cancel-call", sum_json]),
        serde_json::json!(["random-bytes", sum_json, { "key": sum_json }]),
        serde_json::json!(["os/read-file", sum_json, { "key": sum_json }]),
        serde_json::json!(["credential-status", sum_json]),
        serde_json::json!(["credential-forget", sum_json]),
        serde_json::json!(["credential-connect", { "credential": sum_json }]),
        serde_json::json!(["access-check", { "entity": sum_json }]),
        serde_json::json!(["log", sum_json, "warn"]),
        serde_json::json!(["llm/generate", sum_json, { "p": sum_json }]),
        serde_json::json!(["os/watch-files", sum_json, { "o": sum_json }, { "emit": { "success": "OK" } }]),
        serde_json::json!(["os/watch-process", sum_json, sum_json]),
        serde_json::json!(["os/watch-port", sum_json, sum_json]),
        serde_json::json!(["os/watch-cron", sum_json]),
        serde_json::json!(["os/watch-signal", sum_json]),
        serde_json::json!(["os/watch-env", sum_json]),
        serde_json::json!(["browser/open-file-picker", { "o": sum_json }]),
        serde_json::json!(["browser/clipboard-read"]),
        serde_json::json!(["browser/clipboard-write", sum_json]),
        serde_json::json!(["browser/geolocation-current", sum_json]),
        serde_json::json!(["browser/page-facts", ["href"], { "key": sum_json }]),
        serde_json::json!(["browser/prompt", sum_json, sum_json, { "key": sum_json }]),
        serde_json::json!(["browser/embed", sum_json, { "key": sum_json }]),
        serde_json::json!(["browser/tab-open", { "url": sum_json }, { "key": sum_json }]),
        serde_json::json!(["browser/push-subscribe"]),
        serde_json::json!(["browser/camera-capture", { "facing": sum_json }]),
        serde_json::json!(["browser/scan-code", { "facing": sum_json, "formats": ["list", sum_json] }]),
    ];
    let cases = cases
        .into_iter()
        .chain(effect_cases.iter().map(|case| from_json_value::<SExpression>(case).expect("case parses")));
    let mut wrong = Vec::new();
    for case in cases {
        match lower_sexpr(&case) {
            Ok(lowered) if reached(&case, &lowered) == calls_in(&case) => {}
            Ok(lowered) => wrong.push(format!("{case:?}: reached {} of {}", reached(&case, &lowered), calls_in(&case))),
            Err(error) => wrong.push(format!("{case:?}: does not lower: {error:?}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn paired_children_answer_nothing_for_the_unpaired_variants() {
    let source = call("+", vec![SExpression::Number(1.0), SExpression::Number(2.0)]);
    let body = OirExpr::number(1.0);
    for lowered in [
        OirExpr::map(body.clone(), "x", body.clone()),
        OirExpr::filter(body.clone(), "x", body.clone()),
        OirExpr::Reduce {
            source: orbital_core_base::value::Shared::new(body.clone()),
            variable: "x".to_string(),
            accumulator: "acc".to_string(),
            initial: orbital_core_base::value::Shared::new(body.clone()),
            body: orbital_core_base::value::Shared::new(body.clone()),
        },
    ] {
        assert!(paired_children(&source, &lowered).is_empty());
    }
    for source in [
        serde_json::json!(["navigate-back"]),
        serde_json::json!(["render-ui", "main", { "type": "stack" }]),
        serde_json::json!(["browser/clipboard-read"]),
        serde_json::json!(["browser/push-subscribe"]),
        serde_json::json!(["emit", "E"]),
    ] {
        let source: SExpression = from_json_value(&source).expect("source parses");
        let lowered = lower_sexpr(&source).expect("lowers");
        assert!(paired_children(&source, &lowered).is_empty(), "{source:?}");
    }
    for effect in [
        OirEffect::spawn("Unit", OirExpr::number(1.0)),
        OirEffect::despawn(OirExpr::number(1.0)),
    ] {
        let lowered = OirExpr::effect(effect);
        assert!(paired_children(&call("spawn", vec![text("Unit"), text("@x")]), &lowered).is_empty());
    }
}
