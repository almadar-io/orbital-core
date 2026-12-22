//! `sched/*` pure operators (EXEC-METAL-8): the scheduler the kernel runs on, read through [`KernelIntrospect`].
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::util::{guest_option, readable, refuse};
use super::*;

/// sched/slots (options?) - the scheduler slots (of `options.guest`'s kernel when named): `[{ slot, queued, sleeping }]`
pub struct SchedSlotsOp;
impl StrictOperator for SchedSlotsOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "sched/slots";
        let guest = guest_option(args, OP)?;
        readable(ctx, OP, "sched", |kernel| kernel.may_sched_read())?.sched_slots(guest.as_deref()).map_err(refuse)
    }
}

/// sched/queues (options?) - the run queues the asking kernel (or `options.guest`'s) sees, each with its entries in pick order
pub struct SchedQueuesOp;
impl StrictOperator for SchedQueuesOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "sched/queues";
        let guest = guest_option(args, OP)?;
        readable(ctx, OP, "sched", |kernel| kernel.may_sched_read())?.sched_queues(guest.as_deref()).map_err(refuse)
    }
}

/// sched/recorded () - the schedule the kernel followed, as the records of `twin.schema.json`
pub struct SchedRecordedOp;
impl StrictOperator for SchedRecordedOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "sched/recorded";
        require_arity!(args, OP, == 0);
        readable(ctx, OP, "sched", |kernel| kernel.may_sched_read())?.sched_recorded().map_err(refuse)
    }
}

/// sched/units (options?) - the unit counter of the running turn: `{ perTurn, left }`
pub struct SchedUnitsOp;
impl StrictOperator for SchedUnitsOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "sched/units";
        let guest = guest_option(args, OP)?;
        readable(ctx, OP, "sched", |kernel| kernel.may_sched_read())?.sched_units(guest.as_deref()).map_err(refuse)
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
        fn may_sched_read(&self) -> bool {
            self.allow
        }
        fn sched_slots(&self, guest: Option<&str>) -> Result<Value, String> {
            Ok(Value::string(guest.unwrap_or("slots").to_string()))
        }
        fn sched_queues(&self, guest: Option<&str>) -> Result<Value, String> {
            Ok(Value::string(guest.unwrap_or("queues").to_string()))
        }
        fn sched_recorded(&self) -> Result<Value, String> {
            Ok(Value::string("recorded".to_string()))
        }
        fn sched_units(&self, guest: Option<&str>) -> Result<Value, String> {
            Ok(Value::string(guest.unwrap_or("units").to_string()))
        }
    }

    fn eval_with(form: serde_json::Value, allow: bool) -> EvalResult {
        let mut ctx = BindingContext::default();
        ctx.set_kernel_introspect(Arc::new(Fake { allow }));
        let expr: SExpression = orbital_core_base::json_value::from_json_value(&form).expect("s-expression");
        eval_expr(&expr, &ctx)
    }

    #[test]
    fn sched_reads_answer_what_the_kernel_answers() {
        for name in ["slots", "queues", "recorded", "units"] {
            assert_eq!(eval_with(serde_json::json!([format!("sched/{name}")]), true).unwrap(), Value::string(name.to_string()));
        }
    }

    #[test]
    fn sched_reads_pass_the_options_guest_to_the_kernel() {
        for name in ["slots", "queues", "units"] {
            assert_eq!(eval_with(serde_json::json!([format!("sched/{name}"), { "guest": "g1" }]), true).unwrap(), Value::string("g1".to_string()));
        }
    }

    #[test]
    fn control_sched_reads_refuse_without_the_grant_and_an_argument() {
        assert!(eval_with(serde_json::json!(["sched/slots"]), false).unwrap_err().to_string().contains("sched: { \"introspect\": [read] }"));
        assert!(eval_with(serde_json::json!(["sched/units", 1]), true).is_err());
        assert!(eval_with(serde_json::json!(["sched/units", { "other": 1 }]), true).is_err());
    }
}
