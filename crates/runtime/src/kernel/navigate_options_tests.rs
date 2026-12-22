use orbital_core_base::json_value::from_json_value;
use super::*;

/// §157 `navigate-route-params`: the third `navigate` argument's `crumb` must
/// resolve through the same `BindingContext` as `params`, not stay the
/// unresolved `@payload.title` literal.
#[test]
fn navigate_carries_crumb_options() {
    let mut payload = ValueMap::default();
    payload.insert("title".into(), Value::string("My Note"));
    let ctx = BindingContextBuilder::new()
        .payload(Value::object(payload))
        .build();

    let effect = Effect::Navigate {
        path: Value::string("/notes/:id"),
        params: None,
        options: Some(orbital_core_base::effect_types::NavigateOperands {
            crumb: Some(Value::string("@payload.title")),
            replace: None,
            external: None,
        }),
    };

    let resolved = resolve_effect_bindings(effect, &ctx).expect("resolves");
    let Effect::Navigate { options, .. } = resolved else {
        panic!("expected Navigate effect");
    };
    assert_eq!(
        options.and_then(|o| o.crumb),
        Some(Value::string("My Note")),
        "the crumb must resolve from @payload.title, not stay the literal token"
    );
}

/// EXEC-EVAL-4: a mistyped operator call in navigate params is the effect's failure, as in render props.
#[test]
fn a_mistyped_call_in_navigate_params_fails_resolution() {
    let expr: orbital_core_base::schema::sexpr::SExpression = from_json_value(&(serde_json::json!(
        ["navigate", "/items", { "tags": ["str/join", ["array/filter", "not-a-list", ["fn", "x", true]], ", "] }]
    )))
    .unwrap();
    let effect = orbital_core_base::effect_types::parse_effect(&expr).expect("table").expect("a navigate effect");
    let resolved = resolve_effect_bindings(effect, &BindingContextBuilder::new().build());
    assert!(resolved.is_err(), "{resolved:?}");
}

#[test]
fn control_a_well_typed_call_in_navigate_params_resolves_to_its_value() {
    let expr: orbital_core_base::schema::sexpr::SExpression = from_json_value(&(serde_json::json!(
        ["navigate", "/items", { "tags": ["str/join", ["array/filter", ["a", "b"], ["fn", "x", true]], ", "] }]
    )))
    .unwrap();
    let effect = orbital_core_base::effect_types::parse_effect(&expr).expect("table").expect("a navigate effect");
    let Ok(Effect::Navigate { params: Some(params), .. }) = resolve_effect_bindings(effect, &BindingContextBuilder::new().build()) else {
        panic!("expected resolved navigate params");
    };
    assert_eq!(params.get("tags"), Some(&Value::string("a, b")));
}

fn navigate_path_of(path: &str, payload: ValueMap) -> String {
    let ctx = BindingContextBuilder::new()
        .payload(Value::object(payload))
        .build();
    let effect = Effect::Navigate {
        path: Value::string(path),
        params: None,
        options: None,
    };
    let Ok(Effect::Navigate { path, .. }) = resolve_effect_bindings(effect, &ctx) else {
        panic!("expected resolved navigate effect");
    };
    path.to_string_value()
}

#[test]
fn g_cross_359_navigate_path_resolves_a_payload_binding() {
    let mut payload = ValueMap::default();
    payload.insert("href".into(), Value::string("/rust"));
    assert_eq!(navigate_path_of("@payload.href", payload), "/rust");
}

#[test]
fn control_g_cross_359_a_literal_navigate_path_passes_through() {
    assert_eq!(navigate_path_of("/notes/:id", ValueMap::default()), "/notes/:id");
}

#[test]
fn navigate_carries_replace_option_from_lolo_text() {
    let expr: orbital_core_base::schema::sexpr::SExpression = from_json_value(&(serde_json::json!(
        ["navigate", "?open=task:t1", null, { "replace": true }]
    )))
    .unwrap();
    let effect = orbital_core_base::effect_types::parse_effect(&expr).expect("table").expect("a navigate effect");
    let Ok(Effect::Navigate { options, .. }) = resolve_effect_bindings(effect, &BindingContextBuilder::new().build()) else {
        panic!("expected resolved navigate effect");
    };
    assert_eq!(options.and_then(|o| o.replace), Some(Value::Bool(true)));
}

#[test]
fn control_navigate_without_replace_carries_none() {
    let expr: orbital_core_base::schema::sexpr::SExpression = from_json_value(&(serde_json::json!(
        ["navigate", "/items", null, { "crumb": "Items" }]
    )))
    .unwrap();
    let effect = orbital_core_base::effect_types::parse_effect(&expr).expect("table").expect("a navigate effect");
    let Ok(Effect::Navigate { options, .. }) = resolve_effect_bindings(effect, &BindingContextBuilder::new().build()) else {
        panic!("expected resolved navigate effect");
    };
    assert_eq!(options.and_then(|o| o.replace), None);
}

#[test]
fn a_non_boolean_replace_fails_resolution() {
    let expr: orbital_core_base::schema::sexpr::SExpression = from_json_value(&(serde_json::json!(
        ["navigate", "?a=1", null, { "replace": "yes" }]
    )))
    .unwrap();
    let effect = orbital_core_base::effect_types::parse_effect(&expr).expect("table").expect("a navigate effect");
    assert!(resolve_effect_bindings(effect, &BindingContextBuilder::new().build()).is_err());
}

fn resolved_navigate(expr: serde_json::Value) -> Result<Effect, EvalError> {
    let expr: orbital_core_base::schema::sexpr::SExpression = from_json_value(&expr).unwrap();
    let effect = orbital_core_base::effect_types::parse_effect(&expr).expect("table").expect("a navigate effect");
    resolve_effect_bindings(effect, &BindingContextBuilder::new().build())
}

#[test]
fn an_external_navigate_to_an_http_address_resolves_with_external_set() {
    let Ok(Effect::Navigate { path, options, .. }) =
        resolved_navigate(serde_json::json!(["navigate", "https://docs.test/a", null, { "external": true }]))
    else {
        panic!("expected resolved navigate effect");
    };
    assert_eq!(path, Value::string("https://docs.test/a"));
    assert_eq!(options.and_then(|o| o.external), Some(Value::Bool(true)));
    assert!(
        resolved_navigate(serde_json::json!(["navigate", "mailto:hi@docs.test", null, { "external": true }])).is_ok(),
        "mailto is an outside address too"
    );
}

#[test]
fn an_external_navigate_to_another_scheme_or_an_app_path_is_refused() {
    for path in ["javascript:alert(1)", "file:///etc/passwd", "/notes", "ftp://x.test"] {
        assert!(
            resolved_navigate(serde_json::json!(["navigate", path, null, { "external": true }])).is_err(),
            "{path} is not an http, https, mailto, tel or sms address"
        );
    }
}

#[test]
fn control_an_outside_address_without_external_is_refused_and_an_app_path_without_it_resolves() {
    assert!(
        resolved_navigate(serde_json::json!(["navigate", "https://docs.test/a"])).is_err(),
        "leaving the app must be declared"
    );
    assert!(resolved_navigate(serde_json::json!(["navigate", "/notes"])).is_ok());
}
