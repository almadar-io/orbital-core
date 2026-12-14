//! Expression evaluation as a host operation: the kernel's one evaluator (`orbital_core_eval`) and
//! row-access owner (`entity_access`) behind JSON strings, so a host renders with the kernel's semantics
//! and never carries a second evaluator. A render hands its binding context once and every expression it
//! binds in one `evaluate_many` crossing.
use orbital_core_base::json_value::from_json_value;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::entity_access::{
    apply_read_access, names_held, plan_write, read_gate, EntityAccessPolicies, Existing, ReadScope, ReadSite, WriteActor, WriteMode,
};
use crate::kernel::envelope::mapped_listen_payload;
use orbital_core_base::effect_types::PersistOperation;
use orbital_core_base::schema::sexpr::{SExpression, SObject};
use orbital_core_base::value::{Value, ValueMap};
use orbital_core_eval::evaluator::trace::{evaluate_traced, PathSeg, TraceStep};
use orbital_core_eval::evaluator::{BindingContext, BindingContextBuilder, Evaluator};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The binding context an expression is evaluated against. Every root a host does not hand over is
/// unbound, as in a dispatch that never set it.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EvalContextWire {
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub entity: Option<Value>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub payload: Option<Value>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub config: Option<Value>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub user: Option<Value>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub callsite_payload: Option<Value>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub current_theme: Option<Value>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub pages: Option<Value>,
    pub state: Option<String>,
    /// The dispatch's `now` stamp (ms epoch); absent = the wall clock.
    pub now: Option<f64>,
    pub locale: Option<String>,
    /// The active locale's merged catalog (qualified key to message) for `i18n/t`.
    pub messages: Option<HashMap<String, String>>,
    /// Local bindings (`@name`), as a `let` would bind them.
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonObject", optional))]
    pub locals: Option<serde_json::Map<String, serde_json::Value>>,
    /// No identity is bound for the step: `@user` is the anonymous viewer the kernel binds, whatever `user` says.
    #[cfg_attr(all(test, feature = "ts-export"), ts(as = "Option<bool>"))]
    pub unbound: bool,
    /// The write rule of the entity a mutation check is asked for (EXEC-FIELD-4); absent, no anonymous-viewer rule.
    pub write_rule: Option<WriteRuleWire>,
    /// The read rule of the entity a row scoping is asked for (EXEC-FIELD-3); absent, the entity's `@read` is the policy given.
    pub read_rule: Option<ReadRuleWire>,
}

/// What a row scoping needs to apply the read gate: the entity's `@read server` reason, and where the read runs.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReadRuleWire {
    pub server: Option<String>,
    pub program_step: bool,
    pub client_step: bool,
}

/// What a mutation check needs to apply EXEC-FIELD-4: whether `@<op> anyone` opens the operation, and the kernel's
/// `@user.roster` fact (the program keeps an `[identity]` roster).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WriteRuleWire {
    pub open_to_anyone: bool,
    pub roster: bool,
}

impl EvalContextWire {
    pub fn into_context(self) -> Result<BindingContext, String> {
        let mut builder = BindingContextBuilder::new();
        if let Some(entity) = self.entity {
            builder = builder.entity(entity);
        }
        if let Some(payload) = self.payload {
            builder = builder.payload(payload);
        }
        if let Some(config) = self.config {
            builder = builder.config(config);
        }
        if self.unbound {
            builder = builder.user(orbital_core_base::viewer::anonymous_user());
        } else if let Some(user) = self.user {
            builder = builder.user(user);
        }
        if let Some(theme) = self.current_theme {
            builder = builder.current_theme(theme);
        }
        if let Some(pages) = self.pages {
            builder = builder.pages(pages);
        }
        if let Some(state) = self.state {
            builder = builder.state(Value::string(state));
        }
        if let Some(now) = self.now {
            builder = builder.now(now);
        }
        if let Some(locale) = self.locale {
            builder = builder.locale(Value::string(locale));
        }
        if let Some(messages) = self.messages {
            builder = builder.messages(messages);
        }
        for (name, value) in self.locals.unwrap_or_default() {
            let value = from_json_value::<Value>(&value)
                .map_err(|e| format!("local `{name}`: {e}"))?;
            builder = builder.local(&name, value);
        }
        let mut ctx = builder.build();
        if let Some(callsite) = self.callsite_payload {
            ctx.set_callsite_payload(callsite);
        }
        Ok(ctx)
    }
}

/// One expression's outcome: its value, or the evaluator's message.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum EvalOutcomeWire {
    Value {
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue"))]
        value: Value,
    },
    Error {
        message: String,
    },
}

/// One guard's outcome: its truth, or the evaluator's message.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum GuardOutcomeWire {
    Value { value: bool },
    Error { message: String },
}

/// One step of a traced evaluation (`EvalStep` in `@almadar/core`).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalStepWire {
    pub kind: EvalStepKind,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "Array<number | string>"))]
    pub path: Vec<PathSegWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EvalStepKind {
    Enter,
    Exit,
    Iter,
    Skip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PathSegWire {
    Index(usize),
    Key(String),
}

/// A traced evaluation: the outcome and every step up to it.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalTracedWire {
    pub outcome: EvalOutcomeWire,
    pub trace: Vec<EvalStepWire>,
}

/// What a binding term folds to for a row predicate (`RowBindingResult` in `@almadar/core`).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RowBindingWire {
    Value {
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "string | number | boolean | null"))]
        value: Value,
    },
    List {
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "Array<string | number | boolean | null>"))]
        values: Vec<Value>,
    },
    Unspecialised {
        detail: String,
    },
    Inexpressible {
        detail: String,
    },
}

/// The mutation a row-access directive guards.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MutationOpWire {
    Create,
    Update,
    Delete,
}

/// Whether a mutation passed its access directive, and the denial when it did not.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MutationVerdictWire {
    pub allowed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

fn parse<T: serde::de::DeserializeOwned>(json: &str, what: &str) -> Result<T, String> {
    orbital_core_base::json_value::parse_deep_json(json, what)
}

fn to_json<T: Serialize>(value: &T) -> Result<String, String> {
    orbital_core_base::js_readable::to_js_readable_json(value)
}

pub(crate) fn context_of(json: &str) -> Result<BindingContext, String> {
    parse::<EvalContextWire>(json, "context")?.into_context()
}

fn outcome(result: Result<Value, orbital_core_base::error::OrbitalError>) -> EvalOutcomeWire {
    match result {
        Ok(value) => EvalOutcomeWire::Value { value },
        Err(err) => EvalOutcomeWire::Error {
            message: err.to_string(),
        },
    }
}

/// Every expression of one render against one context: `EvalOutcomeWire[]`, in order. A failing
/// expression is its own outcome and never fails its siblings.
pub fn evaluate_many_json(context_json: &str, expressions_json: &str) -> Result<String, String> {
    let ctx = context_of(context_json)?;
    let expressions: Vec<SExpression> = parse(expressions_json, "expressions")?;
    let evaluator = Evaluator::new();
    let outcomes: Vec<EvalOutcomeWire> = expressions
        .iter()
        .map(|expr| outcome(evaluator.evaluate(expr, &ctx)))
        .collect();
    to_json(&outcomes)
}

/// Every value of one render resolved against one context: each `@`-binding in it, whole or embedded in a string at
/// any depth, and each operator call. `EvalOutcomeWire[]`, in order; a failing value never fails its siblings.
pub fn resolve_values_json(context_json: &str, values_json: &str) -> Result<String, String> {
    let ctx = context_of(context_json)?;
    let values: Vec<Value> = parse(values_json, "values")?;
    let outcomes: Vec<EvalOutcomeWire> = values
        .iter()
        .map(|value| match ctx.resolve_value_checked(value) {
            Ok(resolved) => EvalOutcomeWire::Value { value: resolved.into_owned() },
            Err(err) => EvalOutcomeWire::Error { message: err.to_string() },
        })
        .collect();
    to_json(&outcomes)
}

/// Every guard of one render against one context, in one crossing: `GuardOutcomeWire[]`, in order.
pub fn evaluate_guards_json(context_json: &str, guards_json: &str) -> Result<String, String> {
    let ctx = context_of(context_json)?;
    let guards: Vec<SExpression> = parse(guards_json, "guards")?;
    let evaluator = Evaluator::new();
    let verdicts: Vec<GuardOutcomeWire> = guards
        .iter()
        .map(|guard| match evaluator.evaluate_guard(guard, &ctx) {
            Ok(value) => GuardOutcomeWire::Value { value },
            Err(err) => GuardOutcomeWire::Error {
                message: err.to_string(),
            },
        })
        .collect();
    to_json(&verdicts)
}

fn seg(seg: &PathSeg) -> PathSegWire {
    match seg {
        PathSeg::Index(i) => PathSegWire::Index(*i),
        PathSeg::Key(k) => PathSegWire::Key(k.clone()),
    }
}

fn step(step: TraceStep) -> EvalStepWire {
    let wire = |kind, path: Vec<PathSeg>, value, error| EvalStepWire {
        kind,
        path: path.iter().map(seg).collect(),
        value,
        error,
    };
    match step {
        TraceStep::Enter { path } => wire(EvalStepKind::Enter, path, None, None),
        TraceStep::Iter { path } => wire(EvalStepKind::Iter, path, None, None),
        TraceStep::Skip { path } => wire(EvalStepKind::Skip, path, None, None),
        TraceStep::Exit {
            path,
            outcome: Ok(value),
        } => wire(EvalStepKind::Exit, path, Some(value), None),
        TraceStep::Exit {
            path,
            outcome: Err(message),
        } => wire(EvalStepKind::Exit, path, None, Some(message)),
    }
}

/// One expression against a context, with every node's entry, value and exit by structural path:
/// an `EvalTracedWire`.
pub fn evaluate_traced_json(context_json: &str, expression_json: &str) -> Result<String, String> {
    let ctx = context_of(context_json)?;
    let expr: SExpression = parse(expression_json, "expression")?;
    let (result, steps) = evaluate_traced(&expr, &ctx);
    to_json(&EvalTracedWire {
        outcome: outcome(result),
        trace: steps.into_iter().map(step).collect(),
    })
}

/// A listen route's `with { field: <expr> }` mapping applied to the source payload (a payload-only context,
/// as the kernel's listener fan-out builds it): the mapped payload as JSON. No mapping passes the payload through.
pub fn map_listen_payload_json(
    mapping_json: Option<&str>,
    payload_json: &str,
) -> Result<String, String> {
    let mapping: Option<SObject> = match mapping_json {
        Some(s) if !s.is_empty() => Some(parse(s, "mapping")?),
        _ => None,
    };
    let payload: Value = parse(payload_json, "payload")?;
    let ctx = BindingContextBuilder::new()
        .payload(payload.clone())
        .build();
    to_json(&mapped_listen_payload(
        &Evaluator::new(),
        &ctx,
        mapping.as_ref(),
        &payload,
    ))
}

fn optional_value(json: Option<&str>, what: &str) -> Result<Option<Value>, String> {
    match json {
        Some(s) if !s.is_empty() => parse::<Option<Value>>(s, what),
        _ => Ok(None),
    }
}

/// A policy that reads `@held` is decided where the store of memberships is: a wire door holds none, so it refuses.
const HELD_REFUSAL: &str = "the access policy reads the viewer's memberships (`@held`), which only the kernel holding the store decides; refused here";

/// The rows that pass the declared `@read` policy and the call-site `filter:` (`Value[]` as JSON), under the
/// bindings' viewer, payload, config and clock. A predicate that fails to evaluate drops its row.
pub fn scope_rows_json(
    bindings_json: &str,
    rows_json: &str,
    policy_json: Option<&str>,
    filter_json: Option<&str>,
    entity_type: &str,
) -> Result<String, String> {
    let wire = parse::<EvalContextWire>(bindings_json, "context")?;
    let rule = wire.read_rule.clone().unwrap_or_default();
    let ctx = wire.into_context()?;
    let rows: Vec<Value> = parse(rows_json, "rows")?;
    let policy = optional_value(policy_json, "policy")?;
    let filter = optional_value(filter_json, "filter")?;
    if policy.as_ref().is_some_and(names_held) {
        return Err(HELD_REFUSAL.to_string());
    }
    to_json(&scope_rows(rows, policy, filter.as_ref(), rule, &ctx, entity_type)?)
}

/// [`scope_rows_json`] over a context the caller built: the rows that pass the entity's `@read` and the `filter:` under `ctx`.
pub(crate) fn scope_rows(
    mut rows: Vec<Value>,
    policy: Option<Value>,
    filter: Option<&Value>,
    rule: ReadRuleWire,
    ctx: &BindingContext,
    entity_type: &str,
) -> Result<Vec<Value>, String> {
    let policies = EntityAccessPolicies { read: policy, read_server: rule.server, ..EntityAccessPolicies::default() };
    let scope = read_gate(Some(&policies), entity_type, ReadSite { program_step: rule.program_step, client_step: rule.client_step });
    if let ReadScope::Refused(message) = &scope {
        return Err(message.clone());
    }
    apply_read_access(&mut rows, scope.policy(), filter, ctx, entity_type);
    Ok(rows)
}

/// Whether `row` may undergo `operation` under the declared directive: a `MutationVerdictWire`. No directive allows.
pub fn check_mutation_json(
    operation: &str,
    bindings_json: &str,
    row_json: &str,
    policy_json: Option<&str>,
    entity_type: &str,
) -> Result<String, String> {
    let operation = match from_json_value::<MutationOpWire>(&(serde_json::Value::String(
        operation.to_string(),
    )))
    .map_err(|e| format!("parse operation: {e}"))?
    {
        MutationOpWire::Create => PersistOperation::Create,
        MutationOpWire::Update => PersistOperation::Update,
        MutationOpWire::Delete => PersistOperation::Delete,
    };
    let wire = parse::<EvalContextWire>(bindings_json, "context")?;
    let rule = wire.write_rule.unwrap_or_default();
    let unbound = wire.unbound;
    let ctx = wire.into_context()?;
    let row: Value = parse(row_json, "row")?;
    let policy = optional_value(policy_json, "policy")?;
    if policy.as_ref().is_some_and(names_held) {
        return to_json(&MutationVerdictWire { allowed: false, message: Some(HELD_REFUSAL.to_string()) });
    }
    let mut policies = EntityAccessPolicies::default();
    let (data, existing) = match operation {
        PersistOperation::Create => {
            policies.create = policy;
            policies.create_anyone = rule.open_to_anyone;
            (row.clone(), Existing::Absent)
        }
        PersistOperation::Update => {
            policies.update = policy;
            policies.update_anyone = rule.open_to_anyone;
            (Value::object(ValueMap::default()), Existing::Check(&row))
        }
        _ => {
            policies.delete = policy;
            policies.delete_anyone = rule.open_to_anyone;
            (Value::Null, Existing::Check(&row))
        }
    };
    let actor = WriteActor { unbound, roster: rule.roster, ..WriteActor::default() };
    let verdict = match plan_write(Some(&policies), entity_type, operation, &data, existing, actor, WriteMode::Ask, &ctx) {
        Ok(_) => MutationVerdictWire {
            allowed: true,
            message: None,
        },
        Err(denied) => MutationVerdictWire {
            allowed: false,
            message: Some(denied.into_message()),
        },
    };
    to_json(&verdict)
}

/// One field's `@update` rule on the wire: the field and its `FieldUpdate` (`{ "policy": expr }` or `{ "server": reason }`).
#[derive(Debug, Clone, Deserialize)]
pub struct FieldUpdateRuleWire {
    pub field: String,
    pub update: orbital_core_base::schema::types::FieldUpdate,
}

/// Whether `patch` over the row as it stands may change the fields it changes under their own `@update`: a
/// `MutationVerdictWire`. `program_step` is whether the write is a program-session step's. A host asks this beside
/// [`check_mutation_json`] on every update of an entity that declares a field rule.
pub fn check_field_updates_json(
    bindings_json: &str,
    row_json: &str,
    patch_json: &str,
    rules_json: &str,
    program_step: bool,
    entity_type: &str,
) -> Result<String, String> {
    let ctx = context_of(bindings_json)?;
    let row: Value = parse(row_json, "row")?;
    let patch: Value = parse(patch_json, "patch")?;
    let rules: Vec<FieldUpdateRuleWire> = parse(rules_json, "rules")?;
    let policies = EntityAccessPolicies {
        field_updates: rules.into_iter().map(|r| (r.field, r.update)).collect(),
        ..EntityAccessPolicies::default()
    };
    let actor = WriteActor { program_step, ..WriteActor::default() };
    let verdict = match plan_write(
        Some(&policies),
        entity_type,
        PersistOperation::Update,
        &patch,
        Existing::Check(&row),
        actor,
        WriteMode::Apply,
        &ctx,
    ) {
        Ok(_) => MutationVerdictWire { allowed: true, message: None },
        Err(denied) => MutationVerdictWire { allowed: false, message: Some(denied.into_message()) },
    };
    to_json(&verdict)
}

fn is_row_binding_term(term: &str) -> bool {
    let root = term.strip_prefix('@');
    match root {
        Some("now") => true,
        Some(rest) => ["user", "payload", "config"].iter().any(|r| {
            rest == *r
                || rest
                    .strip_prefix(r)
                    .is_some_and(|tail| tail.starts_with('.'))
        }),
        None => false,
    }
}

fn is_scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Int(_) | Value::Bytes(_) | Value::String(_)
    )
}

/// What `term` (`@user.*`, `@payload.*`, `@config.*`, `@now`) folds to under the bindings, for a row predicate
/// compiled against a store: a `RowBindingWire`. Any other term is not a binding and stays in the predicate.
pub fn resolve_row_binding_json(term: &str, bindings_json: &str) -> Result<String, String> {
    let ctx = context_of(bindings_json)?;
    let resolved = if !is_row_binding_term(term) {
        RowBindingWire::Inexpressible {
            detail: format!("binding {term}"),
        }
    } else {
        match ctx.resolve_binding(term) {
            None => RowBindingWire::Unspecialised {
                detail: format!("{term} resolves to nothing"),
            },
            Some(value) if is_scalar(&value) => RowBindingWire::Value { value },
            Some(Value::Array(items)) if items.iter().all(is_scalar) => {
                RowBindingWire::List { values: items.into_inner() }
            }
            Some(Value::Array(_)) => RowBindingWire::Inexpressible {
                detail: format!("{term} is not a list of scalars"),
            },
            Some(_) => RowBindingWire::Inexpressible {
                detail: format!("{term} is not a scalar"),
            },
        }
    };
    to_json(&resolved)
}

// ---------------------------------------------------------------------------------------------------------
// Running effects against a row: `traceEffects`
// ---------------------------------------------------------------------------------------------------------

/// What happened to one effect: it ran, it failed, or this operation has no handler for its kind.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EffectStatusWire {
    Executed,
    Failed,
    Skipped,
}

/// One effect of the list, as `EffectTrace` in `@almadar/core` reports it: its operator head, its arguments, its
/// outcome and the evaluation of the expressions it ran, node by node under the effect's own paths.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectTraceWire {
    #[serde(rename = "type")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(rename = "type"))]
    pub kind: String,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "Array<JsonValue>"))]
    pub args: Vec<SExpression>,
    pub status: EffectStatusWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eval_trace: Option<Vec<EvalStepWire>>,
}

/// An event an `emit` effect raised, with its evaluated payload.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmittedEffectWire {
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub payload: Option<Value>,
}

/// A field a `set` effect wrote, in write order (a field set twice appears twice).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntityWriteWire {
    pub field: String,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue"))]
    pub value: Value,
}

/// The effects of one list run in order against one row: a trace per effect, the events raised, the writes made and
/// the row after them. A later effect reads the writes of the earlier ones.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceEffectsWire {
    pub effects: Vec<EffectTraceWire>,
    pub emitted: Vec<EmittedEffectWire>,
    pub writes: Vec<EntityWriteWire>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue"))]
    pub entity: Value,
}

fn under(index: usize, steps: Vec<TraceStep>) -> Vec<TraceStep> {
    let lift = |path: Vec<PathSeg>| {
        let mut lifted = vec![PathSeg::Index(index)];
        lifted.extend(path);
        lifted
    };
    steps
        .into_iter()
        .map(|step| match step {
            TraceStep::Enter { path } => TraceStep::Enter { path: lift(path) },
            TraceStep::Iter { path } => TraceStep::Iter { path: lift(path) },
            TraceStep::Skip { path } => TraceStep::Skip { path: lift(path) },
            TraceStep::Exit { path, outcome } => TraceStep::Exit { path: lift(path), outcome },
        })
        .collect()
}

struct EffectRun {
    ctx: BindingContext,
    entity: ValueMap,
    emitted: Vec<EmittedEffectWire>,
    writes: Vec<EntityWriteWire>,
}

/// How one effect (or a control form's parts) ended.
enum Ended {
    Executed,
    Failed(String),
    Skipped(String),
}

impl EffectRun {
    fn mirror(&mut self) {
        self.ctx.set_entity(Value::object(self.entity.clone()));
    }

    /// A leaf effect's value expression, traced under the effect's own paths: the root entered, the expression at
    /// `at`, every argument before it not run, the root exited.
    fn leaf(&mut self, expr: &SExpression, at: usize, skipped: &[usize], then: impl FnOnce(&mut Self, Value) -> Ended) -> (Ended, Vec<TraceStep>) {
        let mut steps = vec![TraceStep::Enter { path: Vec::new() }];
        let (outcome, inner) = evaluate_traced(expr, &self.ctx);
        steps.extend(under(at, inner));
        steps.extend(skipped.iter().map(|i| TraceStep::Skip { path: vec![PathSeg::Index(*i)] }));
        let ended = match outcome {
            Ok(value) => then(self, value),
            Err(error) => Ended::Failed(error.to_string()),
        };
        let exit = match &ended {
            Ended::Executed => Ok(Value::Null),
            Ended::Failed(message) | Ended::Skipped(message) => Err(message.clone()),
        };
        steps.push(TraceStep::Exit { path: Vec::new(), outcome: exit });
        (ended, steps)
    }

    fn run(&mut self, effect: &SExpression) -> (Ended, Vec<TraceStep>) {
        let SExpression::Array(items) = effect else {
            return (Ended::Skipped("not an effect: an effect is a list headed by its operator".to_string()), Vec::new());
        };
        let Some(SExpression::String(head)) = items.first() else {
            return (Ended::Skipped("not an effect: an effect is a list headed by its operator".to_string()), Vec::new());
        };
        let rest = &items[1..];
        match head.as_str() {
            "set" if rest.len() == 2 => {
                let SExpression::String(target) = &rest[0] else {
                    return (Ended::Failed("set: the target is an @entity binding".to_string()), Vec::new());
                };
                let Some(field) = target.strip_prefix("@entity.") else {
                    return (Ended::Failed(format!("set only supports @entity bindings, got: {target}")), Vec::new());
                };
                let field = field.to_string();
                self.leaf(&rest[1], 2, &[1], move |run, value| {
                    run.entity.insert(field.clone().into(), value.clone());
                    run.writes.push(EntityWriteWire { field, value });
                    run.mirror();
                    Ended::Executed
                })
            }
            "emit" if !rest.is_empty() && rest.len() <= 2 => {
                let SExpression::String(event) = &rest[0] else {
                    return (Ended::Failed("emit: the event is a name".to_string()), Vec::new());
                };
                let event = event.clone();
                match rest.get(1) {
                    Some(payload) => self.leaf(payload, 2, &[1], move |run, value| {
                        run.emitted.push(EmittedEffectWire { event: event.into_inner(), payload: Some(value) });
                        Ended::Executed
                    }),
                    None => {
                        self.emitted.push(EmittedEffectWire { event: event.into_inner(), payload: None });
                        (
                            Ended::Executed,
                            vec![
                                TraceStep::Enter { path: Vec::new() },
                                TraceStep::Skip { path: vec![PathSeg::Index(1)] },
                                TraceStep::Exit { path: Vec::new(), outcome: Ok(Value::Null) },
                            ],
                        )
                    }
                }
            }
            "do" => (self.sequence(rest), Vec::new()),
            "when" if !rest.is_empty() => match self.condition(&rest[0]) {
                Ok(true) => (self.sequence(&rest[1..]), Vec::new()),
                Ok(false) => (Ended::Executed, Vec::new()),
                Err(error) => (Ended::Failed(error), Vec::new()),
            },
            "if" if rest.len() >= 2 => match self.condition(&rest[0]) {
                Ok(holds) => {
                    let branch = if holds { rest.get(1) } else { rest.get(2) };
                    (branch.map_or(Ended::Executed, |b| self.run(b).0), Vec::new())
                }
                Err(error) => (Ended::Failed(error), Vec::new()),
            },
            "let" if rest.len() >= 2 => (self.scoped(rest), Vec::new()),
            other => (Ended::Skipped(format!("`{other}` has no handler in traceEffects; only set and emit, and the do/when/if/let forms around them, run")), Vec::new()),
        }
    }

    fn condition(&self, expr: &SExpression) -> Result<bool, String> {
        Evaluator::new()
            .evaluate(expr, &self.ctx)
            .map_err(|error| error.to_string())?
            .boolean()
            .map_err(|error| error.to_string())
    }

    fn sequence(&mut self, effects: &[SExpression]) -> Ended {
        let mut ran = false;
        let mut skipped = None;
        for effect in effects {
            match self.run(effect).0 {
                Ended::Failed(message) => return Ended::Failed(message),
                Ended::Skipped(message) => skipped = Some(message),
                Ended::Executed => ran = true,
            }
        }
        match (ran, skipped) {
            (false, Some(message)) => Ended::Skipped(message),
            _ => Ended::Executed,
        }
    }

    fn scoped(&mut self, rest: &[SExpression]) -> Ended {
        let outer = self.ctx.clone();
        let mut inner = outer.child();
        if let SExpression::Array(bindings) = &rest[0] {
            for binding in bindings {
                if let SExpression::Array(pair) = binding {
                    if let (Some(SExpression::String(name)), Some(value)) = (pair.first(), pair.get(1)) {
                        match Evaluator::new().evaluate(value, &inner) {
                            Ok(value) => {
                                inner.set_local(name, value);
                            }
                            Err(error) => return Ended::Failed(error.to_string()),
                        }
                    }
                }
            }
        }
        self.ctx = inner;
        let ended = self.sequence(&rest[1..]);
        let entity = self.entity.clone();
        self.ctx = outer;
        self.entity = entity;
        self.mirror();
        ended
    }
}

/// Run `effects` in order against the row in the context's `entity`, with the context's other bindings: the
/// `TraceEffectsWire` as JSON. `set` writes the row (under the flat key the kernel writes) and `emit` raises an event,
/// each with the evaluation of its value expression traced under the effect's own paths; `do`, `when`, `if` and `let`
/// run their parts. Every other effect is reported `skipped`: this operation has no host to run it.
pub fn trace_effects_json(context_json: &str, effects_json: &str) -> Result<String, String> {
    let ctx = context_of(context_json)?;
    let effects: Vec<SExpression> = parse(effects_json, "effects")?;
    let entity = match ctx.entity.as_value() {
        Value::Object(map) => map.clone(),
        _ => ValueMap::default().into(),
    };
    let mut run = EffectRun { ctx, entity: entity.into_inner(), emitted: Vec::new(), writes: Vec::new() };
    run.mirror();
    let mut traced = Vec::with_capacity(effects.len());
    for effect in &effects {
        let (ended, steps) = run.run(effect);
        let (status, error) = match ended {
            Ended::Executed => (EffectStatusWire::Executed, None),
            Ended::Failed(message) => (EffectStatusWire::Failed, Some(message)),
            Ended::Skipped(message) => (EffectStatusWire::Skipped, Some(message)),
        };
        let (kind, args) = match effect {
            SExpression::Array(items) => (
                match items.first() {
                    Some(SExpression::String(head)) => head.to_string(),
                    _ => "unknown".to_string(),
                },
                items.iter().skip(1).cloned().collect(),
            ),
            _ => ("unknown".to_string(), Vec::new()),
        };
        let trace: Vec<EvalStepWire> = steps
            .into_iter()
            .map(step)
            .map(|mut wire| {
                if matches!(wire.kind, EvalStepKind::Exit) && wire.path.is_empty() {
                    wire.value = None;
                }
                wire
            })
            .collect();
        traced.push(EffectTraceWire { kind, args, status, error, eval_trace: (!trace.is_empty()).then_some(trace) });
    }
    to_json(&TraceEffectsWire { effects: traced, emitted: run.emitted, writes: run.writes, entity: Value::object(run.entity) })
}

#[cfg(test)]
mod trace_effects_tests {
    use orbital_core_base::json_value::from_json_str;
    use super::trace_effects_json;
    use serde_json::{json, Value as Json};

    /// Whole floats compare as integers: the wire text `5.0` and `5` are one number.
    fn norm(value: Json) -> Json {
        match value {
            Json::Number(n) => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => json!(f as i64),
                _ => Json::Number(n),
            },
            Json::Array(items) => Json::Array(items.into_iter().map(norm).collect()),
            Json::Object(map) => Json::Object(map.into_iter().map(|(k, v)| (k, norm(v))).collect()),
            other => other,
        }
    }

    macro_rules! same {
        ($left:expr, $right:expr) => {
            assert_eq!(norm($left.clone()), norm($right))
        };
    }

    fn trace(entity: Json, effects: Json) -> Json {
        let context = json!({ "entity": entity, "state": "idle" });
        from_json_str(&trace_effects_json(&context.to_string(), &effects.to_string()).unwrap()).unwrap()
    }

    #[test]
    fn a_set_traces_its_value_under_the_effects_own_paths_exactly_as_the_js_interpreter_did() {
        let out = trace(json!({ "x": 1 }), json!([["set", "@entity.x", ["+", "@entity.x", 2]]]));
        same!(
            out["effects"][0]["evalTrace"],
            json!([
                { "kind": "enter", "path": [] },
                { "kind": "enter", "path": [2] },
                { "kind": "enter", "path": [2, 1] },
                { "kind": "exit", "path": [2, 1], "value": 1 },
                { "kind": "enter", "path": [2, 2] },
                { "kind": "exit", "path": [2, 2], "value": 2 },
                { "kind": "exit", "path": [2], "value": 3 },
                { "kind": "skip", "path": [1] },
                { "kind": "exit", "path": [] }
            ])
        );
        same!(out["effects"][0]["type"], json!("set"));
        same!(out["effects"][0]["status"], json!("executed"));
        same!(out["entity"], json!({ "x": 3 }));
    }

    #[test]
    fn a_later_effect_reads_the_writes_of_the_earlier_ones_and_writes_keep_their_order() {
        let out = trace(
            json!({ "x": 1 }),
            json!([["set", "@entity.x", ["+", "@entity.x", 2]], ["set", "@entity.y", ["*", "@entity.x", 10]], ["set", "@entity.x", 0]]),
        );
        same!(out["entity"], json!({ "x": 0, "y": 30 }));
        same!(out["writes"], json!([{ "field": "x", "value": 3 }, { "field": "y", "value": 30 }, { "field": "x", "value": 0 }]));
    }

    #[test]
    fn an_emit_reports_its_evaluated_payload_and_a_bare_emit_reports_none() {
        let out = trace(json!({}), json!([["emit", "PING", { "a": ["+", 1, 1] }], ["emit", "BARE"]]));
        same!(out["emitted"], json!([{ "event": "PING", "payload": { "a": 2 } }, { "event": "BARE" }]));
        same!(out["effects"][1]["evalTrace"], json!([{ "kind": "enter", "path": [] }, { "kind": "skip", "path": [1] }, { "kind": "exit", "path": [] }]));
    }

    #[test]
    fn a_failing_effect_is_failed_with_its_message_leaves_the_row_alone_and_does_not_stop_the_list() {
        let out = trace(json!({ "x": 1 }), json!([["set", "@entity.y", ["/", 1]], ["set", "@entity.x", 5]]));
        same!(out["effects"][0]["status"], json!("failed"));
        assert!(out["effects"][0]["error"].as_str().unwrap().contains("Arity mismatch"));
        same!(out["effects"][1]["status"], json!("executed"));
        same!(out["entity"], json!({ "x": 5 }));
    }

    #[test]
    fn an_effect_with_no_handler_is_skipped_and_named_not_reported_executed() {
        let out = trace(json!({}), json!([["render-ui", "main", { "type": "x" }], ["persist", "update", "Job", {}]]));
        for index in 0..2 {
            same!(out["effects"][index]["status"], json!("skipped"));
            assert!(out["effects"][index]["error"].as_str().unwrap().contains("no handler in traceEffects"));
        }
        same!(out["effects"][0]["type"], json!("render-ui"));
        same!(out["effects"][0]["args"], json!(["main", { "type": "x" }]));
    }

    #[test]
    fn do_when_if_and_let_run_their_parts_against_the_same_row() {
        let out = trace(
            json!({ "n": 1 }),
            json!([
                ["when", ["=", "@entity.n", 1], ["set", "@entity.a", 1], ["emit", "A"]],
                ["when", ["=", "@entity.n", 2], ["set", "@entity.skipped", 1]],
                ["if", ["=", "@entity.a", 1], ["set", "@entity.b", 2], ["set", "@entity.c", 3]],
                ["let", [["k", 10]], ["do", ["set", "@entity.d", "@k"]]]
            ]),
        );
        same!(out["entity"], json!({ "n": 1, "a": 1, "b": 2, "d": 10 }));
        same!(out["emitted"], json!([{ "event": "A" }]));
        assert!(out["effects"].as_array().unwrap().iter().all(|e| e["status"] == "executed"));
    }

    #[test]
    fn control_a_bad_target_fails_the_effect_and_a_malformed_wire_is_an_error() {
        let out = trace(json!({}), json!([["set", "@payload.x", 1]]));
        same!(out["effects"][0]["status"], json!("failed"));
        assert!(out["effects"][0]["error"].as_str().unwrap().contains("only supports @entity"));
        assert!(trace_effects_json("{}", "not json").unwrap_err().contains("parse effects"));
        same!(trace(Json::Null, json!([]))["entity"], json!({}));
    }
}

#[cfg(test)]
mod resolve_values_tests {
    use super::resolve_values_json;
    use serde_json::{json, Value as Json};

    fn resolve(context: Json, values: Json) -> Json {
        orbital_core_base::json_value::from_json_str(&resolve_values_json(&context.to_string(), &values.to_string()).unwrap()).unwrap()
    }

    fn nested_values(depth: usize) -> String {
        format!("[{}1{}]", "[".repeat(depth), "]".repeat(depth))
    }

    #[test]
    fn g_orbital_core_128_a_value_nested_past_128_levels_parses_through_the_wire_entry() {
        let context = json!({ "entity": {} }).to_string();
        let shallow = resolve_values_json(&context, &nested_values(50)).expect("control: a shallow value resolves");
        assert!(shallow.contains("\"kind\":\"value\""));
        let deep = resolve_values_json(&context, &nested_values(200)).expect("a 200-deep value resolves");
        assert!(deep.contains("\"kind\":\"value\""));
    }

    #[test]
    fn interpolates_an_embedded_binding_and_resolves_a_whole_one_to_its_typed_value() {
        let out = resolve(json!({ "entity": { "hp": 7, "maxHp": 10 } }), json!(["HP: @entity.hp / @entity.maxHp", "@entity.hp"]));
        assert_eq!(out[0], json!({ "kind": "value", "value": "HP: 7 / 10" }));
        assert_eq!(out[1]["value"].as_f64(), Some(7.0));
    }

    #[test]
    fn resolves_bindings_at_any_depth_of_a_prop_tree_and_evaluates_an_operator_call() {
        let out = resolve(
            json!({ "entity": { "name": "Ada", "n": 2 } }),
            json!([{ "type": "typography", "content": "Hi @entity.name", "items": [["+", "@entity.n", 1]] }]),
        );
        assert_eq!(out[0]["value"]["content"], json!("Hi Ada"));
        assert_eq!(out[0]["value"]["items"][0].as_f64(), Some(3.0));
    }

    #[test]
    fn control_a_binding_free_value_comes_back_unchanged() {
        let out = resolve(json!({ "entity": {} }), json!([{ "type": "typography", "content": "plain" }, 3]));
        assert_eq!(out[0]["value"], json!({ "type": "typography", "content": "plain" }));
        assert_eq!(out[1]["value"].as_f64(), Some(3.0));
    }

    #[test]
    fn exec_eval_11_an_int_beyond_2_53_is_refused_on_its_way_to_javascript() {
        let evaluate = |digits: &str| super::evaluate_many_json(&json!({ "entity": {} }).to_string(), &json!([["str/to-int", digits]]).to_string());
        assert!(evaluate("9007199254740993").unwrap_err().starts_with("0.value is the int 9007199254740993, beyond 2^53"));
        assert!(evaluate("9007199254740992").unwrap().contains("9007199254740992"), "control: 2^53 crosses");
    }

    #[test]
    fn edge_a_failing_operator_call_is_that_values_error_and_never_fails_its_siblings() {
        let out = resolve(json!({ "entity": {} }), json!([["i18n/t"], "ok"]));
        assert_eq!(out[0]["kind"], json!("error"));
        assert_eq!(out[1], json!({ "kind": "value", "value": "ok" }));
    }
}

#[cfg(test)]
mod field_update_wire_tests {
    use super::check_field_updates_json;
    use serde_json::{json, Value as Json};

    fn verdict(patch: Json, program_step: bool) -> Json {
        let rules = json!([{ "field": "teamId", "update": { "server": "set by the membership flow" } }]);
        orbital_core_base::json_value::from_json_str(
            &check_field_updates_json(&json!({ "user": { "id": "u1" } }).to_string(), &json!({ "id": "u1", "teamId": "" }).to_string(), &patch.to_string(), &rules.to_string(), program_step, "Member").unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn a_changed_server_field_is_refused_off_the_program_session_and_admitted_in_it() {
        let refused = verdict(json!({ "teamId": "t9" }), false);
        assert_eq!(refused["allowed"], json!(false));
        assert!(refused["message"].as_str().unwrap().contains("Member.teamId"));
        assert_eq!(verdict(json!({ "teamId": "t9" }), true)["allowed"], json!(true));
        assert_eq!(verdict(json!({ "teamId": "", "name": "A" }), false)["allowed"], json!(true), "control: an unchanged server field is not asked");
    }
}

#[cfg(test)]
mod anonymous_write_wire_tests {
    use super::check_mutation_json;
    use serde_json::{json, Value as Json};

    fn allowed(unbound: bool, open_to_anyone: bool) -> bool {
        let bindings = json!({ "user": { "id": "anonymous" }, "unbound": unbound,
            "writeRule": { "openToAnyone": open_to_anyone, "roster": true } });
        let row = json!({ "id": "m1", "sender": "anonymous" });
        let policy = json!(["=", "@entity.sender", "@user.id"]);
        let verdict: Json = orbital_core_base::json_value::from_json_str(
            &check_mutation_json("create", &bindings.to_string(), &row.to_string(), Some(&policy.to_string()), "Message").unwrap(),
        )
        .unwrap();
        verdict["allowed"].as_bool().unwrap()
    }

    /// EXEC-FIELD-4 through the host wire: the same rule a kernel persist applies.
    #[test]
    fn the_wire_refuses_the_unbound_viewer_a_write_no_anyone_opens() {
        assert!(!allowed(true, false), "the anonymous viewer satisfies the owner predicate, and is still refused");
        assert!(allowed(true, true), "`@create anyone` opens it");
        assert!(allowed(false, false), "control: a bound subject whose id is \"anonymous\" is not the anonymous viewer");
    }
}

/// A row action's verdicts as a host operation (`client::helpers`), so a list renderer never evaluates `when`,
/// `payload` or `navigatesTo` itself. `bindings_json` is `{ user?, entity?, config? }`.
#[cfg(feature = "std")]
pub mod row_actions {
    use super::{parse, to_json};
    use crate::client::helpers::{row_action_is_shown, row_action_payload, row_action_route, RowActionBindings};
    use orbital_core_base::value::{Value, ValueMap};
    use serde::Serialize;

    #[derive(Serialize)]
    #[serde(tag = "kind", rename_all = "camelCase")]
    pub enum RowActionOutcomeWire {
        Value { value: Value },
        Error { message: String },
    }

    fn outcome(result: Result<Value, String>) -> RowActionOutcomeWire {
        match result {
            Ok(value) => RowActionOutcomeWire::Value { value },
            Err(message) => RowActionOutcomeWire::Error { message },
        }
    }

    /// Whether each action is drawn for `row`, in order: `boolean[]`.
    pub fn row_actions_shown_json(actions_json: &str, row_json: &str, bindings_json: &str) -> Result<String, String> {
        let actions: Vec<Value> = parse(actions_json, "actions")?;
        let row: Value = parse(row_json, "row")?;
        let bindings: RowActionBindings = parse(bindings_json, "bindings")?;
        to_json(&actions.iter().map(|action| row_action_is_shown(action, &row, &bindings)).collect::<Vec<bool>>())
    }

    /// The event payload `action` sends for `row`: `{ id, row }` plus its declared payload, or why it cannot be built.
    pub fn row_action_payload_json(action_json: &str, row_json: &str, bindings_json: &str) -> Result<String, String> {
        let action: Value = parse(action_json, "action")?;
        let row: Value = parse(row_json, "row")?;
        let bindings: RowActionBindings = parse(bindings_json, "bindings")?;
        to_json(&outcome(row_action_payload(&action, &row, &bindings)))
    }

    /// The route a declared destination (a literal path or `(fn row <string>)`) resolves to for `row`, or why it does not.
    pub fn row_action_route_json(destination_json: &str, row_json: &str, bindings_json: &str) -> Result<String, String> {
        let destination: Value = parse(destination_json, "destination")?;
        let row: Value = parse(row_json, "row")?;
        let bindings: RowActionBindings = parse(bindings_json, "bindings")?;
        let action = Value::object([("navigatesTo".into(), destination)].into_iter().collect::<ValueMap>());
        let resolved = row_action_route(&action, &row, &bindings).and_then(|route| {
            route.map(Value::string).ok_or_else(|| "row action has no destination".to_string())
        });
        to_json(&outcome(resolved))
    }
}
