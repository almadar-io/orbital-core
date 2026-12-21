//! The registry-backed value-source walk: which leaf values an expression can
//! yield, read from the operators' declared `returnSemantics`.
//!
//! `orbital-core` owns the one interpreter of the provenance kinds
//! (`SExpression::value_leaves`); the operator registry supplies the lookup. No operator is named anywhere on
//! this path.

use crate::schema::{OperatorReturn, ValueWalk};

fn operator_return(name: &str) -> Option<OperatorReturn> {
    let op = crate::language::registry::try_operators().ok()?.get(name)?;
    Some(OperatorReturn {
        semantics: op.return_semantics.as_deref(),
        returns_function: op.return_type.kind_name() == "function",
    })
}

/// Every branch of every declared value source contributes.
pub fn all_sources() -> ValueWalk<'static> {
    ValueWalk {
        lookup: &operator_return,
        skip_dead_branches: false,
    }
}

/// As [`all_sources`], except a branch whose condition provably never fires
/// contributes nothing (the emitter side: a dead control is not an emitter).
pub fn live_sources() -> ValueWalk<'static> {
    ValueWalk {
        lookup: &operator_return,
        skip_dead_branches: true,
    }
}
