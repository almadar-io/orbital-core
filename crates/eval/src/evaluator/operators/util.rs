//! Shared operator helpers.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::error::{EvalError, OrbitalError};
use orbital_core_base::ir::step::OperandRead;
use orbital_core_base::value::{Value, ValueMap};

use crate::evaluator::context::{BindingContext, KernelIntrospect};

/// An operator's refusal of its input.
pub fn refuse(message: String) -> OrbitalError {
    OrbitalError::Eval(EvalError::InvalidArgument(message))
}

/// The kernel a `{namespace}/*` read sees, refused unless `may` says the grant covers it.
pub fn readable<'a>(
    ctx: &'a BindingContext,
    op: &str,
    namespace: &str,
    may: impl FnOnce(&dyn KernelIntrospect) -> bool,
) -> Result<&'a dyn KernelIntrospect, OrbitalError> {
    let kernel = ctx.kernel_introspect(op)?;
    if may(kernel) {
        Ok(kernel)
    } else {
        Err(refuse(format!("{op}: denied: no `{namespace}: {{ \"introspect\": [read] }}` grant covers it")))
    }
}

/// The single optional options record of a kernel read; a field outside `allowed` is refused.
pub fn options_record<'a>(args: &[&'a Value], op: &str, allowed: &[&str]) -> Result<Option<&'a ValueMap>, OrbitalError> {
    if args.len() > 1 {
        return Err(OrbitalError::Eval(EvalError::ArityMismatch { operator: op.to_string(), expected: 1, actual: args.len() }));
    }
    match args.first().copied() {
        None | Some(Value::Null) => Ok(None),
        Some(options) => {
            let fields = options.as_object().ok_or_else(|| {
                let shape = allowed.iter().map(|field| format!("{field}?")).collect::<Vec<_>>().join(", ");
                refuse(format!("{op}: the options are a record {{ {shape} }}"))
            })?;
            if let Some(key) = fields.keys().find(|key| !allowed.contains(&key.as_str())) {
                return Err(refuse(format!("{op}: the options have no field `{}`", key.as_str())));
            }
            Ok(Some(fields))
        }
    }
}

/// The `guest` option: the open guest's handle.
pub fn guest_field(fields: &ValueMap, op: &str) -> Result<Option<String>, OrbitalError> {
    match fields.get("guest") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(handle)) => Ok(Some(handle.as_str().to_string())),
        Some(_) => Err(refuse(format!("{op}: `guest` is the handle program/open answered"))),
    }
}

/// The `{ guest? }` options of a kernel read.
pub fn guest_option(args: &[&Value], op: &str) -> Result<Option<String>, OrbitalError> {
    options_record(args, op, &["guest"])?.map_or(Ok(None), |fields| guest_field(fields, op))
}

/// `read` for operand `at`; every other operand is evaluated.
pub fn operand_read_at(operand: usize, at: usize, read: OperandRead) -> OperandRead {
    if operand == at {
        read
    } else {
        OperandRead::Evaluated
    }
}

/// Structural deep-equality over `Value`. Numbers and ints compare numerically (`Int(n)` equals `Number(x)` iff exact); bytes bytewise.
///
/// Single definition shared by `validate/equals` and `object/equals` (these
/// previously carried byte-identical local copies).
pub fn deep_equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(_) | Value::Int(_), Value::Number(_) | Value::Int(_)) => a == b,
        (Value::Bytes(a), Value::Bytes(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.view().iter().zip(b.view().iter()).all(|(x, y)| deep_equals(x.as_ref(), y.as_ref()))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).map(|bv| deep_equals(v, bv)).unwrap_or(false))
        }
        _ => false,
    }
}

/// The result of an integer-valued float: `Int` when it is exactly one (at most 2^53), else `Number`.
pub fn int_or_number(f: f64) -> Value {
    orbital_core_base::value::exact_int(f).map_or(Value::Number(f), Value::Int)
}

/// A count, length or index as an `Int`.
pub fn int_of(n: usize) -> Value {
    i64::try_from(n).map_or(Value::Number(n as f64), Value::Int)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_refusals_keep_their_text() {
        let text = |options: Value| guest_option(&[&options], "sched/slots").expect_err("refused").to_string();
        assert!(text(Value::Bool(true)).contains("sched/slots: the options are a record { guest? }"));
        assert!(text(Value::record([("other", Value::Null)])).contains("sched/slots: the options have no field `other`"));
        assert!(text(Value::record([("guest", Value::Bool(true))])).contains("sched/slots: `guest` is the handle program/open answered"));
        let both = options_record(&[&Value::Bool(true)], "proc/table", &["guest", "kinds"]).expect_err("refused").to_string();
        assert!(both.contains("proc/table: the options are a record { guest?, kinds? }"), "{both}");
    }

    #[test]
    fn control_absent_and_named_guest_options_pass() {
        assert_eq!(guest_option(&[], "clock/next").expect("none"), None);
        assert_eq!(guest_option(&[&Value::Null], "clock/next").expect("null"), None);
        let named = Value::record([("guest", Value::string("g1".to_string()))]);
        assert_eq!(guest_option(&[&named], "clock/next").expect("a handle"), Some("g1".to_string()));
    }
}
