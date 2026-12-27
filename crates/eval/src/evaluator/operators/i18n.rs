//! `i18n/t`: the active locale's message for a catalog key (keys arrive
//! qualified with their behavior's name — see `crate::messages`).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::*;

/// The `i18n/t` and `i18n/direction` option naming the locale to read instead of the active one; never a placeholder.
const LOCALE_OPTION: &str = "locale";
use orbital_core_base::messages::COUNT_PARAM;

pub struct I18nTOp;
impl StrictOperator for I18nTOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "i18n/t", >= 1);
        let key = args[0].text()?.to_string();
        let params = args.get(1).copied();
        let map = match &params {
            Some(params) => Some(params.as_object().ok_or_else(|| params.kind_error("object"))?),
            None => None,
        };
        let locale = match map.and_then(|m| m.get(LOCALE_OPTION)) {
            Some(locale) => Some(locale.text()?.to_string()),
            None => None,
        };
        fn lookup<'a>(ctx: &'a BindingContext, locale: &Option<String>, k: &str) -> Option<&'a str> {
            match locale {
                Some(locale) => ctx.message_in(locale, k),
                None => ctx.message(k),
            }
        }
        let count = map.and_then(|m| m.get(COUNT_PARAM)).and_then(|c| c.as_number());
        let plural_locale = locale.as_deref().or_else(|| ctx.locale.as_str());
        let message = match (count, plural_locale) {
            (Some(n), Some(pl)) => {
                let category = orbital_core_base::messages::plural_category(pl, n);
                lookup(ctx, &locale, &format!("{key}_{category}"))
                    .or_else(|| lookup(ctx, &locale, &format!("{key}_other")))
                    .or_else(|| lookup(ctx, &locale, &key))
            }
            _ => lookup(ctx, &locale, &key),
        };
        let Some(message) = message else {
            let read = plural_locale.unwrap_or("none");
            tracing::warn!("i18n/t: no message for key `{key}` in locale `{read}`");
            return Ok(Value::Null);
        };
        let mut out = message.to_string();
        for (name, value) in map.into_iter().flatten() {
            if name != LOCALE_OPTION {
                out = out.replace(&format!("{{{{{name}}}}}"), &value.to_string_value());
            }
        }
        Ok(Value::string(out))
    }
}

/// `i18n/direction`: the reading direction of the active locale (`rtl` or `ltr`), null until the host sets a locale.
pub struct I18nDirectionOp;
impl StrictOperator for I18nDirectionOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        if args.len() > 1 {
            return Err(OrbitalError::Eval(EvalError::ArityMismatch {
                operator: "i18n/direction".to_string(),
                expected: 1,
                actual: args.len(),
            }));
        }
        if let Some(options) = args.first() {
            let options: &Value = options;
            let map = options.as_object().ok_or_else(|| options.kind_error("object"))?;
            if let Some(locale) = map.get(LOCALE_OPTION) {
                return Ok(Value::string(orbital_core_base::messages::locale_direction(locale.text()?)));
            }
        }
        Ok(match ctx.locale.as_str() {
            Some(locale) => Value::string(orbital_core_base::messages::locale_direction(locale)),
            None => Value::Null,
        })
    }
}

#[cfg(test)]
mod tests {
    use orbital_core_base::schema::sexpr::SExpression;
    use std::collections::HashMap;
    use {
        crate::evaluator::context::BindingContextBuilder, crate::evaluator::operators::eval_expr,
        orbital_core_base::value::Value,
    };

    fn ctx(locale: &str, messages: &[(&str, &str)]) -> crate::evaluator::context::BindingContext {
        BindingContextBuilder::new()
            .locale(Value::string(locale))
            .messages(
                messages
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<HashMap<_, _>>(),
            )
            .build()
    }

    fn call(json: serde_json::Value) -> SExpression {
        orbital_core_base::json_value::from_json_value(&json).unwrap()
    }

    fn ctx_all(locale: &str, catalogs: &[(&str, &[(&str, &str)])]) -> crate::evaluator::context::BindingContext {
        let all: HashMap<String, std::sync::Arc<HashMap<String, String>>> = catalogs
            .iter()
            .map(|(l, m)| (l.to_string(), std::sync::Arc::new(m.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())))
            .collect();
        let active = all.get(locale).cloned().unwrap_or_default();
        BindingContextBuilder::new()
            .locale(Value::string(locale))
            .messages_shared(active)
            .catalogs(std::sync::Arc::new(all))
            .build()
    }

    fn two() -> crate::evaluator::context::BindingContext {
        ctx_all(
            "en",
            &[
                ("en", &[("home:hi", "Hello"), ("home:n", "{{n}} posts")]),
                ("ar", &[("home:hi", "مرحبا"), ("home:n", "{{n}} مقالات")]),
            ],
        )
    }

    #[test]
    fn a_numeric_count_reads_the_plural_form_of_its_locale_before_the_plain_key() {
        let c = ctx_all(
            "sl",
            &[("sl", &[("a:n", "{{count}} stanj"), ("a:n_one", "{{count}} stanje"), ("a:n_few", "{{count}} stanja")])],
        );
        let said = |count: i64| eval_expr(&call(serde_json::json!(["i18n/t", "a:n", { "count": count }])), &c).unwrap();
        assert_eq!(said(1), Value::string("1 stanje"));
        assert_eq!(said(3), Value::string("3 stanja"));
        assert_eq!(said(5), Value::string("5 stanj"), "control: a category with no form reads the plain key");
    }

    #[test]
    fn a_named_locale_reads_that_locales_catalog() {
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "home:hi", { "locale": "ar" }])), &two()).unwrap();
        assert_eq!(v, Value::string("مرحبا"));
    }

    #[test]
    fn control_without_a_locale_the_active_catalog_answers() {
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "home:hi"])), &two()).unwrap();
        assert_eq!(v, Value::string("Hello"));
    }

    #[test]
    fn the_locale_option_is_not_a_placeholder_and_params_still_fill() {
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "home:n", { "locale": "ar", "n": 3 }])), &two()).unwrap();
        assert_eq!(v, Value::string("3 مقالات"));
    }

    // EXEC-EVAL-9c
    #[test]
    fn edge_a_locale_with_no_catalog_answers_null_not_a_fallback() {
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "home:hi", { "locale": "sl" }])), &two()).unwrap();
        assert_eq!(v, Value::Null);
    }

    #[test]
    fn edge_a_non_string_locale_is_a_type_mismatch() {
        assert!(eval_expr(&call(serde_json::json!(["i18n/t", "home:hi", { "locale": 3 }])), &two()).is_err());
    }

    #[test]
    fn the_direction_of_a_named_locale() {
        let c = two();
        let ar = eval_expr(&call(serde_json::json!(["i18n/direction", { "locale": "ar" }])), &c).unwrap();
        assert_eq!(ar, Value::string("rtl"));
        let active = eval_expr(&call(serde_json::json!(["i18n/direction"])), &c).unwrap();
        assert_eq!(active, Value::string("ltr"), "control: no locale reads the active one");
        assert!(eval_expr(&call(serde_json::json!(["i18n/direction", { "locale": 1 }])), &c).is_err());
    }

    #[test]
    fn the_direction_of_the_active_locale() {
        for (locale, dir) in [("ar", "rtl"), ("he", "rtl"), ("en", "ltr"), ("sl", "ltr")] {
            let v = eval_expr(&call(serde_json::json!(["i18n/direction"])), &ctx(locale, &[])).unwrap();
            assert_eq!(v, Value::string(dir), "{locale}");
        }
    }

    #[test]
    fn edge_with_no_locale_set_the_direction_is_null() {
        let none = BindingContextBuilder::new().build();
        assert_eq!(eval_expr(&call(serde_json::json!(["i18n/direction"])), &none).unwrap(), Value::Null);
    }

    #[test]
    fn resolves_the_active_locales_message() {
        let c = ctx("ar", &[("home:hero.title", "مرحبا")]);
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "home:hero.title"])), &c).unwrap();
        assert_eq!(v, Value::string("مرحبا"));
    }

    #[test]
    fn fills_placeholders_from_params() {
        let c = ctx("en", &[("home:posts.count", "{{n}} posts by {{who}}")]);
        let v = eval_expr(
            &call(serde_json::json!(["i18n/t", "home:posts.count", { "n": 3, "who": "Osama" }])),
            &c,
        )
        .unwrap();
        assert_eq!(v, Value::string("3 posts by Osama"));
    }

    #[test]
    fn control_another_locales_catalog_gives_another_message() {
        let en = ctx("en", &[("home:hero.title", "Hello")]);
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "home:hero.title"])), &en).unwrap();
        assert_eq!(v, Value::string("Hello"));
    }

    #[test]
    fn a_missing_key_answers_null_not_a_fallback() {
        let c = ctx("sl", &[]);
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "home:hero.title"])), &c).unwrap();
        assert_eq!(v, Value::Null);
    }

    struct Warnings(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::Subscriber for Warnings {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0 = format!("{value:?}");
                }
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0.lock().unwrap().push(message.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn warnings_of(json: serde_json::Value) -> Vec<String> {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        tracing::subscriber::with_default(Warnings(lines.clone()), || eval_expr(&call(json), &two()).unwrap());
        let lines = lines.lock().unwrap();
        lines.clone()
    }

    #[test]
    fn a_missing_message_is_logged_with_its_key_and_locale() {
        assert_eq!(warnings_of(serde_json::json!(["i18n/t", "home:absent"])), ["i18n/t: no message for key `home:absent` in locale `en`"]);
        assert_eq!(
            warnings_of(serde_json::json!(["i18n/t", "home:hi", { "locale": "sl" }])),
            ["i18n/t: no message for key `home:hi` in locale `sl`"]
        );
        assert!(warnings_of(serde_json::json!(["i18n/t", "home:hi"])).is_empty(), "control: a found message logs nothing");
    }

    #[test]
    fn the_locale_binding_reads_the_active_locale() {
        let c = ctx("sl", &[]);
        let v = eval_expr(&call(serde_json::json!("@locale")), &c).unwrap();
        assert_eq!(v, Value::string("sl"));
    }

    #[test]
    fn a_non_string_key_or_non_object_params_are_type_mismatches() {
        let c = ctx("en", &[("k", "{{n}} items")]);
        assert!(eval_expr(&call(serde_json::json!(["i18n/t", null])), &c).is_err());
        assert!(eval_expr(&call(serde_json::json!(["i18n/t", "k", null])), &c).is_err());
        assert!(eval_expr(&call(serde_json::json!(["i18n/t", "k", [1]])), &c).is_err());
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "k", { "n": 2 }])), &c).unwrap();
        assert_eq!(v, Value::string("2 items"));
    }

    fn plural_t(locale: &str, messages: &[(&str, &str)], count: serde_json::Value) -> Value {
        eval_expr(&call(serde_json::json!(["i18n/t", "a:n", { "count": count }])), &ctx(locale, messages)).unwrap()
    }

    #[test]
    fn count_picks_the_cldr_plural_form_in_english() {
        let m = [("a:n", "{{count}} invoices"), ("a:n_one", "{{count}} invoice"), ("a:n_other", "{{count}} invoices")];
        assert_eq!(plural_t("en", &m, serde_json::json!(1)), Value::string("1 invoice"));
        assert_eq!(plural_t("en", &m, serde_json::json!(0)), Value::string("0 invoices"));
        assert_eq!(plural_t("en", &m, serde_json::json!(2)), Value::string("2 invoices"));
        assert_eq!(plural_t("en", &m, serde_json::json!(1.5)), Value::string("1.5 invoices"));
    }

    #[test]
    fn count_picks_the_slovenian_one_two_few_other_forms() {
        let m = [("a:n_one", "one"), ("a:n_two", "two"), ("a:n_few", "few"), ("a:n_other", "other")];
        for (n, want) in [(1, "one"), (2, "two"), (3, "few"), (4, "few"), (5, "other"), (0, "other"), (101, "one"), (102, "two"), (103, "few"), (111, "other")] {
            assert_eq!(plural_t("sl", &m, serde_json::json!(n)), Value::string(want), "n = {n}");
        }
    }

    #[test]
    fn a_missing_form_falls_back_to_other_then_the_bare_key() {
        assert_eq!(plural_t("sl", &[("a:n_other", "other"), ("a:n", "bare")], serde_json::json!(3)), Value::string("other"));
        assert_eq!(plural_t("sl", &[("a:n", "bare {{count}}")], serde_json::json!(3)), Value::string("bare 3"));
    }

    #[test]
    fn control_without_count_the_bare_key_is_read() {
        let c = ctx("en", &[("a:n", "bare"), ("a:n_one", "one")]);
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "a:n", { "n": 1 }])), &c).unwrap();
        assert_eq!(v, Value::string("bare"));
    }

    #[test]
    fn a_named_locale_picks_its_own_plural_rule() {
        let c = ctx_all("en", &[("en", &[("a:n_other", "en other")]), ("sl", &[("a:n_two", "sl two"), ("a:n_other", "sl other")])]);
        let v = eval_expr(&call(serde_json::json!(["i18n/t", "a:n", { "count": 2, "locale": "sl" }])), &c).unwrap();
        assert_eq!(v, Value::string("sl two"));
    }

    #[test]
    fn the_plural_category_matches_intl_plural_rules() {
        use orbital_core_base::messages::plural_category;
        // Expected values are Intl.PluralRules(locale).select(n), the renderer's t() rule (twin of createTranslate.plural.test.ts).
        let cases: &[(&str, f64, &str)] = &[
            ("en", 0.0, "other"), ("en", 1.0, "one"), ("en", 2.0, "other"), ("en-GB", 1.0, "one"),
            ("sl", 1.0, "one"), ("sl", 2.0, "two"), ("sl", 3.0, "few"), ("sl", 5.0, "other"), ("sl", 201.0, "one"), ("sl", 1.5, "few"),
            ("ar", 0.0, "zero"), ("ar", 1.0, "one"), ("ar", 2.0, "two"), ("ar", 3.0, "few"), ("ar", 11.0, "many"), ("ar", 100.0, "other"), ("ar", 103.0, "few"),
        ];
        for (locale, n, want) in cases {
            assert_eq!(plural_category(locale, *n), *want, "{locale} {n}");
        }
    }
}
