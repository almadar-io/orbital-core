//! The working types of a persist run and a batch, and the row-lambda helpers a `where` reads through.

use super::*;

/// The rows one run of persists has written so far, by (entity type, id); `None` is a row the run deleted. A
/// `@derived` recompute reads these before the store, so the pushed path sees the run's own earlier writes.
pub(super) type RunRows = HashMap<(String, String), Option<Value>>;

/// How a failed persist is reported: a server code, the `unevaluated` mark of a rule that could not be judged, or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefusedAs {
    Code(ServerEffectCode),
    Unevaluated,
    Plain,
}

impl RefusedAs {
    pub(super) fn of(result: &EffectResult) -> Self {
        match result.code {
            Some(code) => Self::Code(code),
            None if result.unevaluated => Self::Unevaluated,
            None => Self::Plain,
        }
    }
}

/// Why a write has no plan.
pub(super) type Refusal = (String, RefusedAs);

/// One evaluated persist, ready to be sent to the store as a conditional write.
pub(super) struct PreparedWrite {
    pub(super) effect: Effect,
    pub(super) operation: PersistOperation,
    pub(super) entity_type: String,
    pub(super) id: Option<String>,
    pub(super) resolved_data: Value,
    pub(super) row_id: String,
    pub(super) op: RowWriteOp,
    pub(super) guard: Option<RowPredicate>,
    /// A `before: true` write's row as it was, read just before it is sent.
    pub(super) prior: Option<(String, Value)>,
    /// A delete whose notice is judged by the row: the removed row is kept.
    pub(super) judged: bool,
    /// Such a delete's row, read before an unguarded write that answers none.
    pub(super) gone: Option<Value>,
}

/// What one write left in the store, answered by the write itself so an undo never recomputes the key.
pub(super) enum Written {
    Nothing,
    /// The row at this key was written.
    Row(String),
    /// A write at this key answered an error: only a re-read says whether it applied. `sent` is the data it gave the store.
    Unknown { key: String, sent: Value },
    /// A row was written and the store answered it without a usable id.
    Unaddressed,
    /// A replace deleted the row and could put neither the new nor the old one back.
    Lost(String),
}

/// How one evaluated persist reaches the store.
pub(super) enum PersistPrep {
    Push(Box<PreparedWrite>),
    Refused(Box<EffectResult>),
    Legacy,
}

/// A `persist` effect's operands as `do_persist` takes them.
pub(super) struct PersistArgs<'a> {
    pub(super) operation: PersistOperation,
    pub(super) entity_type: &'a str,
    pub(super) data: &'a Value,
    pub(super) id: Option<&'a str>,
    pub(super) guard: Option<&'a Value>,
    pub(super) before: bool,
}

/// The write `plan_run_write` plans, and the store and rules it is planned against.
pub(super) struct PlanArgs<'a> {
    pub(super) persistence: &'a dyn PersistenceHandler,
    pub(super) policies: Option<&'a crate::entity_access::EntityAccessPolicies>,
    pub(super) operation: PersistOperation,
    pub(super) entity_type: &'a str,
    pub(super) data: &'a Value,
    pub(super) id: Option<&'a str>,
}

/// The `update`/`delete` `pushed_write` offers the store as one conditional write.
pub(super) struct PushedArgs<'a> {
    pub(super) persistence: &'a dyn PersistenceHandler,
    pub(super) operation: PersistOperation,
    pub(super) entity_type: &'a str,
    pub(super) entity_id: &'a str,
    pub(super) data: &'a Value,
    pub(super) policy: Option<&'a crate::entity_access::Policy>,
    pub(super) declared_required: &'a [String],
    pub(super) row_where: Option<&'a RowPredicate>,
}

/// One evaluated persist as `prepare_push` and `persist_written` take it.
pub(super) struct PushArgs<'a> {
    pub(super) operation: PersistOperation,
    pub(super) entity_type: &'a str,
    pub(super) resolved_data: &'a Value,
    pub(super) id: Option<&'a str>,
    pub(super) effect: Effect,
}

/// A `fetch` effect's operands as `do_fetch` takes them.
pub(super) struct FetchArgs<'a> {
    pub(super) entity_type: &'a str,
    pub(super) id: Option<&'a Value>,
    pub(super) filter: Option<&'a Value>,
    pub(super) limit: Option<&'a Value>,
    pub(super) offset: Option<&'a Value>,
    pub(super) order_by: Option<&'a Value>,
    pub(super) include: Option<&'a Vec<String>>,
    pub(super) deliver: FetchDeliver,
    pub(super) total_mode: RowTotalMode,
    pub(super) nearest: Option<&'a Value>,
}

/// One parsed `persist batch` op tuple.
pub(super) struct BatchOp {
    pub(super) action: String,
    pub(super) entity: String,
    pub(super) operation: PersistOperation,
    pub(super) row_id: Option<String>,
    pub(super) data: Value,
}

/// The `operations` entry a finished batch op contributes.
pub(super) fn batch_entry(b: &BatchOp, result: &EffectResult) -> Value {
    let mut entry: ValueMap = match (&result.return_value, b.operation) {
        (
            Some(Value::Object(row)),
            PersistOperation::Create | PersistOperation::Upsert | PersistOperation::Update,
        ) => row.clone().into_inner(),
        (_, PersistOperation::Create | PersistOperation::Upsert | PersistOperation::Update) => {
            b.data.as_object().cloned().unwrap_or_default()
        }
        _ => ValueMap::default(),
    };
    entry.insert("action".into(), Value::string(b.action.clone()));
    entry.insert("entityType".into(), Value::string(b.entity.clone()));
    if let Some(id) = &b.row_id {
        entry.insert("id".into(), Value::string(id.clone()));
    }
    if b.operation == PersistOperation::Delete {
        entry.insert("deleted".into(), Value::Bool(true));
    }
    if let Some(key) = result.deleted_ref() {
        entry.insert("deletedRef".into(), Value::string(key.to_string()));
    }
    Value::object(entry)
}

pub(super) fn batch_summary(effect: Effect, completed: Vec<Value>, total: usize) -> EffectResult {
    let mut summary = ValueMap::default();
    summary.insert(
        "completedCount".into(),
        Value::Number(completed.len() as f64),
    );
    summary.insert("totalCount".into(), Value::Number(total as f64));
    summary.insert("operations".into(), Value::array(completed));
    EffectResult::executed_with_value(effect, Value::object(summary))
}

/// Order rows by `order` (missing values last in both directions, ties by `id` ascending, as the compiled
/// path and `@almadar/db`), then cut the page with the same `> 0` offset/limit rule.
pub(crate) fn page_ordered_rows(
    mut rows: Vec<Value>,
    order: &RowOrder,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Vec<Value> {
    rows.sort_by(|a, b| compare_rows(a, b, order));
    let start = offset.unwrap_or(0).min(rows.len());
    let rows = rows.split_off(start);
    match limit {
        Some(n) => rows.into_iter().take(n).collect(),
        None => rows,
    }
}


/// `body` with the lambda's row parameter (`@row`, `@row.f`) read as the row (`@entity`, `@entity.f`).
pub(super) fn bind_row_param(body: &Value, param: &str) -> Value {
    match body {
        Value::String(s) if s == param => Value::string("@entity"),
        Value::String(s) => match s.strip_prefix(param).and_then(|rest| rest.strip_prefix('.')) {
            Some(path) => Value::string(format!("@entity.{path}")),
            None => body.clone(),
        },
        Value::Array(items) => match items.as_boxed() {
            Some(items) => Value::array(items.iter().map(|item| bind_row_param(item, param)).collect::<Vec<_>>()),
            None => body.clone(),
        },
        other => other.clone(),
    }
}

pub(super) fn reads_entity(body: &Value) -> bool {
    match body {
        Value::String(s) => s == "@entity" || s.starts_with("@entity."),
        Value::Array(items) => items.as_boxed().is_some_and(|items| items.iter().any(reads_entity)),
        _ => false,
    }
}
