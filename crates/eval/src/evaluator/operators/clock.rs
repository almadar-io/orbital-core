//! `clock/*` pure operators (EXEC-METAL-9): the kernel's armed deadlines and next wake, read through [`KernelIntrospect`].
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::util::{guest_option, readable, refuse};
use super::*;

/// clock/next (options?) - the next instant the kernel will ask its host to wake it: `{ at, key }`
pub struct ClockNextOp;
impl StrictOperator for ClockNextOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "clock/next";
        let guest = guest_option(args, OP)?;
        readable(ctx, OP, "clock", |kernel| kernel.may_clock_read())?.clock_next(guest.as_deref()).map_err(refuse)
    }
}

/// clock/table (options?) - the armed rows by instant: `[{ key, at, trait, kind }]`
pub struct ClockTableOp;
impl StrictOperator for ClockTableOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "clock/table";
        let guest = guest_option(args, OP)?;
        readable(ctx, OP, "clock", |kernel| kernel.may_clock_read())?.clock_table(guest.as_deref()).map_err(refuse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluator::context::KernelIntrospect;
    use std::sync::Arc;

    #[derive(Debug)]
    struct Fake {
        allow: bool,
    }

    impl KernelIntrospect for Fake {
        fn worklist(&self) -> Value {
            Value::Null
        }
        fn frame(&self) -> Value {
            Value::Null
        }
        fn stamp(&self) -> Value {
            Value::Null
        }
        fn may_apply(&self, _operator: &str) -> bool {
            false
        }
        fn may_read(&self) -> bool {
            false
        }
        fn may_clock_read(&self) -> bool {
            self.allow
        }
        fn clock_next(&self, guest: Option<&str>) -> Result<Value, String> {
            Ok(Value::string(guest.unwrap_or("next").to_string()))
        }
        fn clock_table(&self, guest: Option<&str>) -> Result<Value, String> {
            Ok(Value::string(guest.unwrap_or("table").to_string()))
        }
    }

    fn eval_with(form: serde_json::Value, allow: bool) -> EvalResult {
        let mut ctx = BindingContext::default();
        ctx.set_kernel_introspect(Arc::new(Fake { allow }));
        let expr: SExpression = orbital_core_base::json_value::from_json_value(&form).expect("s-expression");
        eval_expr(&expr, &ctx)
    }

    #[test]
    fn clock_reads_answer_what_the_kernel_answers() {
        for name in ["next", "table"] {
            assert_eq!(eval_with(serde_json::json!([format!("clock/{name}")]), true).unwrap(), Value::string(name.to_string()));
        }
    }

    #[test]
    fn clock_reads_parse_the_options_guest() {
        for name in ["next", "table"] {
            assert_eq!(eval_with(serde_json::json!([format!("clock/{name}"), { "guest": "g1" }]), true).unwrap(), Value::string("g1".to_string()));
        }
    }

    #[test]
    fn control_clock_reads_refuse_without_the_grant_and_a_bad_option() {
        assert!(eval_with(serde_json::json!(["clock/next"]), false).unwrap_err().to_string().contains("clock: { \"introspect\": [read] }"));
        assert!(eval_with(serde_json::json!(["clock/table", 1]), true).is_err());
        assert!(eval_with(serde_json::json!(["clock/table", { "other": 1 }]), true).is_err());
    }
}
