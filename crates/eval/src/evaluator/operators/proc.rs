//! `proc/*` pure operators (EXEC-METAL-8): the processes the kernel holds, read through [`KernelIntrospect`].
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::util::{guest_field, options_record, readable, refuse};
use super::*;

const KINDS: &[&str] = &["program", "session", "row", "store-call"];

/// proc/self () - the running step's own process: `{ id, kind, mailbox, held, asking }`
pub struct ProcSelfOp;
impl StrictOperator for ProcSelfOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "proc/self";
        require_arity!(args, OP, == 0);
        readable(ctx, OP, "proc", |kernel| kernel.may_proc_read())?.proc_self().map_err(refuse)
    }
}

/// proc/table (options?) - every process the asking kernel holds, or the open guest's when `options.guest` names it,
/// sorted by id; `options.kinds` keeps only the named kinds.
pub struct ProcTableOp;
impl StrictOperator for ProcTableOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "proc/table";
        let (mut guest, mut kinds) = (None, Vec::new());
        if let Some(fields) = options_record(args, OP, &["guest", "kinds"])? {
            guest = guest_field(fields, OP)?;
            match fields.get("kinds") {
                None | Some(Value::Null) => {}
                Some(list) => {
                    let items = list.as_list().ok_or_else(|| refuse(format!("{OP}: `kinds` is a list")))?;
                    for item in items.iter() {
                        match item.as_str().filter(|word| KINDS.contains(word)) {
                            Some(word) => kinds.push(word.to_string()),
                            None => return Err(refuse(format!("{OP}: `kinds` names program, session, row or store-call"))),
                        }
                    }
                }
            }
        }
        readable(ctx, OP, "proc", |kernel| kernel.may_proc_read())?.proc_table(guest.as_deref(), &kinds).map_err(refuse)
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
        fn may_proc_read(&self) -> bool {
            self.allow
        }
        fn proc_self(&self) -> Result<Value, String> {
            Ok(Value::string("self".to_string()))
        }
        fn proc_table(&self, guest: Option<&str>, kinds: &[String]) -> Result<Value, String> {
            Ok(Value::string(format!("{guest:?}{kinds:?}")))
        }
    }

    fn eval_with(form: serde_json::Value, allow: bool) -> EvalResult {
        let mut ctx = BindingContext::default();
        ctx.set_kernel_introspect(Arc::new(Fake { allow }));
        let expr: SExpression = orbital_core_base::json_value::from_json_value(&form).expect("s-expression");
        eval_expr(&expr, &ctx)
    }

    #[test]
    fn proc_reads_pass_the_options_through() {
        assert_eq!(eval_with(serde_json::json!(["proc/self"]), true).unwrap(), Value::string("self".to_string()));
        let got = eval_with(serde_json::json!(["proc/table", { "guest": "g1", "kinds": ["row"] }]), true).unwrap();
        assert_eq!(got, Value::string("Some(\"g1\")[\"row\"]".to_string()));
    }

    #[test]
    fn control_proc_reads_refuse_without_the_grant_and_a_bad_option() {
        assert!(eval_with(serde_json::json!(["proc/self"]), false).unwrap_err().to_string().contains("proc: { \"introspect\": [read] }"));
        assert!(eval_with(serde_json::json!(["proc/table", { "kinds": ["nope"] }]), true).is_err());
        assert!(eval_with(serde_json::json!(["proc/table", { "other": 1 }]), true).is_err());
        assert!(eval_with(serde_json::json!(["proc/self", 1]), true).is_err());
    }
}
