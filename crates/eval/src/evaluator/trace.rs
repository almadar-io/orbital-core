//! Evaluation trace: every node's entry, value and exit by structural path, lambda re-entries and the
//! arguments an operator never ran. Off by default: a context holds no collector and `eval_expr` pays one `Option` check.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::context::BindingContext;
use super::operators::{get_operator, EvalResult};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::Value;
use std::collections::HashMap;
use orbital_core_base::sync::Mutex;
use std::sync::Arc;

/// One step of a path from the traced expression's root to a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSeg {
    Index(usize),
    Key(String),
}

pub type NodePath = Vec<PathSeg>;

#[derive(Debug, Clone)]
pub enum TraceStep {
    Enter {
        path: NodePath,
    },
    Iter {
        path: NodePath,
    },
    Exit {
        path: NodePath,
        outcome: Result<Value, String>,
    },
    Skip {
        path: NodePath,
    },
}

struct Inner {
    paths: HashMap<usize, NodePath>,
    entered: Vec<NodePath>,
    steps: Vec<TraceStep>,
}

/// The trace one [`evaluate_traced`] records into, carried by the context it evaluates under.
pub struct Collector(Mutex<Inner>);

impl std::fmt::Debug for Collector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Collector").finish_non_exhaustive()
    }
}

fn address(node: &SExpression) -> usize {
    std::ptr::from_ref(node) as usize
}

fn index_tree(
    node: &SExpression,
    path: &NodePath,
    paths: &mut HashMap<usize, NodePath>,
) {
    let earlier = paths.insert(address(node), path.clone());
    debug_assert!(earlier.is_none_or(|known| known == *path), "a traced node has one path");
    match node {
        SExpression::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                let mut p = path.clone();
                p.push(PathSeg::Index(i));
                index_tree(child, &p, paths);
            }
        }
        SExpression::Object(map) => {
            for (k, child) in map.iter() {
                let mut p = path.clone();
                p.push(PathSeg::Key(k.to_string()));
                index_tree(child, &p, paths);
            }
        }
        _ => {}
    }
}

/// A lambda body cloned out of `original` is the same node under another address: index the clone under
/// the original's path, so its evaluations trace as iterations of the original body.
pub(super) fn adopt(clone: &SExpression, original: &SExpression, ctx: &BindingContext) {
    let Some(collector) = ctx.trace() else { return };
    let mut inner = collector.0.lock();
    if let Some(path) = inner.paths.get(&address(original)).cloned() {
        index_tree(clone, &path, &mut inner.paths);
    }
}

fn ran_under(entered: &[NodePath], path: &NodePath) -> bool {
    entered.iter().any(|e| e.starts_with(path))
}

pub(super) fn step(
    collector: &Collector,
    expr: &SExpression,
    ctx: &BindingContext,
    run: fn(&SExpression, &BindingContext) -> EvalResult,
) -> EvalResult {
    let Some(path) = collector.0.lock().paths.get(&address(expr)).cloned() else {
        return run(expr, ctx);
    };
    {
        let mut c = collector.0.lock();
        if c.entered.contains(&path) {
            c.steps.push(TraceStep::Iter { path: path.clone() });
        } else {
            c.entered.push(path.clone());
        }
        c.steps.push(TraceStep::Enter { path: path.clone() });
    }
    let result = run(expr, ctx);
    let mut c = collector.0.lock();
    c.steps.push(TraceStep::Exit {
        path: path.clone(),
        outcome: match &result {
            Ok(value) => Ok(value.clone()),
            Err(err) => Err(err.to_string()),
        },
    });
    if result.is_ok() {
        if let SExpression::Array(items) = expr {
            let is_call = matches!(items.first(), Some(SExpression::String(op)) if get_operator(op).is_some());
            if is_call {
                for i in 1..items.len() {
                    let mut child = path.clone();
                    child.push(PathSeg::Index(i));
                    if !ran_under(&c.entered, &child) {
                        c.steps.push(TraceStep::Skip { path: child });
                    }
                }
            }
        }
    }
    drop(c);
    result
}

/// Evaluate `expr`, recording its trace. Never panics on an evaluation failure: the result and the steps up to it come back.
pub fn evaluate_traced(expr: &SExpression, ctx: &BindingContext) -> (EvalResult, Vec<TraceStep>) {
    let owned = expr.unshared();
    let expr = &owned;
    let mut paths = HashMap::new();
    index_tree(expr, &Vec::new(), &mut paths);
    let collector = Arc::new(Collector(Mutex::new(Inner { paths, entered: Vec::new(), steps: Vec::new() })));
    let mut traced = ctx.child();
    traced.set_trace(Arc::clone(&collector));
    let result = super::operators::eval_expr(expr, &traced);
    let steps = std::mem::take(&mut collector.0.lock().steps);
    (result, steps)
}
