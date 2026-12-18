//! `sched/*` pure operators (EXEC-METAL-8): the scheduler the kernel runs on, read through [`KernelIntrospect`].
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::*;

fn readable<'a>(ctx: &'a BindingContext, op: &str) -> Result<&'a dyn crate::evaluator::context::KernelIntrospect, OrbitalError> {
    let kernel = ctx.kernel_introspect(op)?;
    if kernel.may_sched_read() {
        Ok(kernel)
    } else {
        Err(refuse(format!("{op}: denied: no `sched: {{ \"introspect\": [read] }}` grant covers it")))
    }
}

fn refuse(message: String) -> OrbitalError {
    OrbitalError::Eval(EvalError::InvalidArgument(message))
}

/// sched/slots () - the scheduler slots: `[{ slot, queued, sleeping }]`
pub struct SchedSlotsOp;
impl StrictOperator for SchedSlotsOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "sched/slots";
        require_arity!(args, OP, == 0);
        readable(ctx, OP)?.sched_slots().map_err(refuse)
    }
}

/// sched/queues () - the run queues the asking kernel sees, each with its entries in pick order
pub struct SchedQueuesOp;
impl StrictOperator for SchedQueuesOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "sched/queues";
        require_arity!(args, OP, == 0);
        readable(ctx, OP)?.sched_queues().map_err(refuse)
    }
}

/// sched/recorded () - the schedule the kernel followed, as the records of `twin.schema.json`
pub struct SchedRecordedOp;
impl StrictOperator for SchedRecordedOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "sched/recorded";
        require_arity!(args, OP, == 0);
        readable(ctx, OP)?.sched_recorded().map_err(refuse)
    }
}

/// sched/units () - the unit counter of the running turn: `{ perTurn, left }`
pub struct SchedUnitsOp;
impl StrictOperator for SchedUnitsOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "sched/units";
        require_arity!(args, OP, == 0);
        readable(ctx, OP)?.sched_units().map_err(refuse)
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
        fn sched_slots(&self) -> Result<Value, String> {
            Ok(Value::string("slots".to_string()))
        }
        fn sched_queues(&self) -> Result<Value, String> {
            Ok(Value::string("queues".to_string()))
        }
        fn sched_recorded(&self) -> Result<Value, String> {
            Ok(Value::string("recorded".to_string()))
        }
        fn sched_units(&self) -> Result<Value, String> {
            Ok(Value::string("units".to_string()))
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
    fn control_sched_reads_refuse_without_the_grant_and_an_argument() {
        assert!(eval_with(serde_json::json!(["sched/slots"]), false).unwrap_err().to_string().contains("sched: { \"introspect\": [read] }"));
        assert!(eval_with(serde_json::json!(["sched/units", 1]), true).is_err());
    }
}
