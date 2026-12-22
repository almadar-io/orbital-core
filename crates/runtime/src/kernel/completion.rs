//! The completion emits a persist, fetch, keyed call or substrate effect fires.

use super::*;
use crate::resumable::{CompletionKind, CompletionOutcome, CompletionPayload};
use orbital_core_base::bus_event::RowTag;
use orbital_core_base::ir::expr::{OirBinding, OirBindingRootRef};

/// The consecutive top-level plain `persist` effects of `effects` from `start`: a write run. Effects nested in
/// `let`/`do`/`if`/`when` are not top-level, and a `persist batch` is its own request, so neither joins a run.
pub(super) fn persist_run(effects: &[SExpression], start: usize) -> Result<Vec<Effect>, orbital_core_base::language_data::LanguageDataError> {
    let mut run = Vec::new();
    for expr in &effects[start..] {
        // Only a `persist` joins a run: an effect named otherwise ends it without being parsed (a `render-ui` tree
        // parsed whole to find it is not a persist cost a layout event more than its own work).
        if expr.operator() != Some("persist") {
            break;
        }
        match orbital_core_base::effect_types::parse_effect(expr)? {
            Some(effect @ Effect::Persist { .. }) => run.push(effect),
            _ => break,
        }
    }
    Ok(run)
}

/// The fetch group `effects[index]` runs in (EXEC-QUEUE-8a): the index of the group's first fetch, `None` for an effect
/// that is not a `fetch`. A fetch joins the group of the fetch before it unless its request reads `@entity` or an entity an
/// earlier fetch of the group names.
pub(super) fn fetch_group(effects: &[SExpression], index: usize) -> Option<usize> {
    if effects[index].operator() != Some("fetch") {
        return None;
    }
    let mut start = index;
    while start > 0 && effects[start - 1].operator() == Some("fetch") {
        start -= 1;
    }
    let mut group = start;
    for at in start + 1..=index {
        let set_earlier = |root: &str| root == "entity" || effects[group..at].iter().any(|fetch| fetch_entity(fetch) == Some(root));
        if effects[at].as_array().is_some_and(|items| items.iter().skip(2).any(|arg| reads_root(arg, &set_earlier))) {
            group = at;
        }
    }
    Some(group)
}

fn fetch_entity(fetch: &SExpression) -> Option<&str> {
    fetch.as_array()?.get(1)?.as_str()
}

/// Whether `expr` reads a binding whose root `set` names, in a bare binding or inside a template string. The tokens are
/// the ones the evaluator interpolates.
pub(crate) fn reads_root(expr: &SExpression, set: &dyn Fn(&str) -> bool) -> bool {
    match expr {
        SExpression::String(text) => text.match_indices('@').any(|(at, _)| {
            BindingContext::binding_token_end(text, at)
                .and_then(|end| OirBinding::root_of(&text[at..end]))
                .is_some_and(|root| match root {
                    OirBindingRootRef::Entity => set("entity"),
                    // A root may carry an index (`@Task[0]`).
                    OirBindingRootRef::Local(name) => set(name.split_once('[').map_or(name, |(name, _)| name)),
                    _ => false,
                })
        }),
        SExpression::Array(items) => items.iter().any(|item| reads_root(item, set)),
        SExpression::Object(fields) => fields.values().any(|value| reads_root(value, set)),
        _ => false,
    }
}

/// Whether a failed effect is one the JS executor throws, the failure a response reports as `effect-failed`.
/// A `set` that cannot evaluate, and a `call-service` or substrate operator with no declared `emit.failure`
/// route, are; a `persist` refusal (policy, required column) and a `fetch` miss are handled outcomes. An effect of
/// any kind that did not evaluate and declares no failure route is thrown. A thrown failure stops its transition:
/// no later effect runs and the step reports no client effect or emit.
pub(super) fn is_thrown_failure(result: &EffectResult) -> bool {
    if !result.is_failed() {
        return false;
    }
    if result.unevaluated {
        return !result.has_routed_failure();
    }
    let routed = |emit: &Option<FetchEmit>| emit.as_ref().is_some_and(|e| e.failure.is_some());
    match &result.effect {
        Effect::Set { .. }
        | Effect::CancelCall { .. }
        | Effect::RenderUi { .. }
        | Effect::Navigate { .. }
        | Effect::Emit { .. } => true,
        Effect::CallService { emit, .. }
        | Effect::Custom { emit, .. }
        | Effect::BrowserPageFacts { emit, .. }
        | Effect::BrowserPrompt { emit, .. }
        | Effect::BrowserEmbed { emit, .. }
        | Effect::BrowserTab { emit, .. }
        | Effect::RandomBytes { emit, .. }
        | Effect::Os { emit, .. }
        | Effect::CredentialStatus { emit, .. }
        | Effect::CredentialForget { emit, .. }
        | Effect::CredentialConnect { emit, .. }
        | Effect::CredentialAdmin { emit, .. }
        | Effect::AccessCheck { emit, .. } => !routed(emit),
        _ => false,
    }
}

/// A keyed call's (`call-service`, `http`) declared completion — JS `EffectExecutor.ts`: `emit.success`
/// carries the result as the payload, `emit.failure` the failure's own payload when it has one (an `http`
/// failure carries `{ error, kind }`) else `{ error }`. A delegated or no-op call fires nothing.
pub(super) fn keyed_call_completion_emit(
    emit: &FetchEmit,
    result: &EffectResult,
    verdict: Option<CallVerdict>,
    key: Option<&str>,
) -> Option<EffectResult> {
    let (event, payload) = match (verdict, &result.outcome) {
        (Some(CallVerdict::Deferred), _) => return None,
        (Some(CallVerdict::Cancelled), _) => {
            (
                emit.cancelled.clone()?,
                CompletionPayload::shape(CompletionKind::CallService, CompletionOutcome::Cancelled, key)?,
            )
        }
        (None, EffectOutcome::Executed) => (
            emit.success.clone()?,
            echo_key(
                false,
                result.return_value.clone().unwrap_or(Value::Null),
                &result.effect,
                key,
            ),
        ),
        (None, EffectOutcome::Failed) => (
            emit.failure.clone()?,
            echo_key(
                true,
                result
                    .return_value
                    .clone()
                    .unwrap_or_else(|| error_payload(result, None)),
                &result.effect,
                key,
            ),
        ),
        (None, EffectOutcome::NoOp(_) | EffectOutcome::Delegated(_) | EffectOutcome::HostAsked) => return None,
    };
    Some(EffectResult::executed(Effect::Emit { event, payload }))
}

/// A keyed `call-service` completion is shaped as every completion is (`CompletionPayload::shape`); an `http` payload
/// already carries its key (the driver owns it) and is left as it is.
pub(super) fn echo_key(failed: bool, payload: Value, effect: &Effect, key: Option<&str>) -> Value {
    match effect {
        Effect::CallService { .. } => keyed(CompletionKind::CallService, failed, payload, key),
        _ => payload,
    }
}

/// The resolved `key` of a substrate op's options.
pub(super) fn custom_key(effect: &Effect) -> Option<String> {
    match effect {
        Effect::Custom { key: Some(key), .. } => key.as_str().map(str::to_string),
        _ => None,
    }
}

/// A completion payload shaped by the one rule, `failed` naming its leg.
pub(super) fn keyed(kind: CompletionKind, failed: bool, payload: Value, key: Option<&str>) -> Value {
    let outcome = if failed { CompletionOutcome::Failed(payload) } else { CompletionOutcome::Answered(payload) };
    CompletionPayload::shape(kind, outcome, key).unwrap_or(Value::Null)
}

/// A substrate op's declared completion — JS `runSubstrate`/`runProgramEffectArm`: `emit.success`
/// carries the answer (`CompletionPayload::shape`), `emit.failure` `{ error }` plus `errors` (a program's validator issues), each with the
/// op's `key` when it declares one.
pub(super) fn substrate_completion_emit(
    emit: &FetchEmit,
    result: &EffectResult,
    key: Option<&str>,
) -> Option<EffectResult> {
    let (event, payload) = match &result.outcome {
        EffectOutcome::Executed => (
            emit.success.clone()?,
            result.return_value.clone().unwrap_or(Value::Null),
        ),
        EffectOutcome::Failed => (
            emit.failure.clone()?,
            substrate_failure_payload(result),
        ),
        EffectOutcome::NoOp(_) | EffectOutcome::Delegated(_) | EffectOutcome::HostAsked => return None,
    };
    let payload = keyed(CompletionKind::Substrate, matches!(result.outcome, EffectOutcome::Failed), payload, key);
    Some(EffectResult::executed(Effect::Emit { event, payload }))
}

/// A substrate failure's payload: `{ error, errors? }`, plus the `kind` its first typed issue names, so a kernel-found
/// "no host" failure reads like a host's refusal (EXEC-STEP-7, EXEC-DIST-13).
fn substrate_failure_payload(result: &EffectResult) -> Value {
    let mut payload = error_payload(result, result.return_value.clone());
    if let (Value::Object(fields), Some(Value::Array(issues))) = (&mut payload, &result.return_value) {
        match issues.as_boxed_or_empty() {
            Some(issues) => {
                if let Some(kind) = crate::agent_ports::guest_failure_kind(issues) {
                    fields.insert("kind".into(), kind);
                }
            }
            None => tracing::error!(
                target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                error = ?result.error,
                "a substrate failure's issues are not records, so no failure kind is read from them",
            ),
        }
    }
    payload
}

pub(super) fn error_payload(result: &EffectResult, errors: Option<Value>) -> Value {
    let mut payload = ValueMap::default();
    payload.insert(
        "error".into(),
        Value::string(result.error.clone().unwrap_or_default()),
    );
    if let Some(errors) = errors {
        payload.insert("errors".into(), errors);
    }
    Value::object(payload)
}

/// The `{ error, code? }` failure a persist or fetch delivers: `error` always, `code` only when the store coded it.
fn failure_payload_with_code(result: &EffectResult) -> Value {
    let mut payload = error_payload(result, None);
    if let (Value::Object(fields), Some(c)) = (&mut payload, result.code) {
        fields.insert("code".into(), Value::string(c.as_str().to_string()));
    }
    payload
}

pub(super) fn fetch_completion_emit(emit: &FetchEmit, result: &EffectResult, key: Option<&str>) -> Option<EffectResult> {
    let (event, payload) = match &result.outcome {
        EffectOutcome::Executed => {
            let event = emit.success.clone()?;
            let rows = result
                .return_value
                .clone()
                .unwrap_or_else(|| Value::array(Vec::new()));
            // The TS wire (`EffectExecutor.ts`): a by-id hit's `data` is the row itself.
            let by_id = matches!(&result.effect, Effect::Fetch { id: Some(_), .. });
            let data = match rows {
                Value::Array(r) if by_id && r.len() == 1 => r.view().get(0).map(|row| row.into_owned()).unwrap_or(Value::Null),
                other => other,
            };
            let mut payload = ValueMap::default();
            payload.insert("data".into(), data);
            if let Some(total) = result.total_count {
                payload.insert("totalCount".into(), Value::Number(total as f64));
            }
            (event, Value::object(payload))
        }
        EffectOutcome::Failed => {
            (emit.failure.clone()?, failure_payload_with_code(result))
        }
        EffectOutcome::NoOp(_) | EffectOutcome::Delegated(_) | EffectOutcome::HostAsked => return None,
    };
    let payload = keyed(CompletionKind::Fetch, matches!(result.outcome, EffectOutcome::Failed), payload, key);
    Some(EffectResult::executed(Effect::Emit { event, payload }))
}

/// A `persist`'s declared completion: `emit.failure` with `{ error, code }` when it failed (access denial,
/// missing required column; `code` is the store's `duplicate-id` / `not-found` / `no-row-key`, absent for any
/// other cause), `emit.success` when it ran, carrying the
/// stored row for create/update and `{ id, deleted: true }` for delete (the JS runtime's
/// payloads, `emit_contract::success_payload`). A delegated or no-op persist fires
/// nothing here; the leg that runs it does.
pub(super) fn persist_completion_emit(
    emit: &FetchEmit,
    effect: &Effect,
    result: &EffectResult,
    ctx: &BindingContext,
) -> Option<EffectResult> {
    let (event, payload) = match result.outcome {
        EffectOutcome::Failed => {
            let mut payload = failure_payload_with_code(result);
            if let (Value::Object(fields), true) = (&mut payload, matches!(effect, Effect::PersistBatch { .. })) {
                let at = result.batch_failure();
                if let Some(f) = at {
                    fields.insert("index".into(), Value::Number(f.index as f64));
                }
                fields.insert(
                    "completedCount".into(),
                    Value::Number(at.map_or(0, |f| f.completed_count) as f64),
                );
            }
            (emit.failure.clone()?, payload)
        }
        EffectOutcome::Executed => {
            let event = emit.success.clone()?;
            let payload = match effect {
                Effect::Persist { before: true, .. } => result.return_value.clone().unwrap_or(Value::Null),
                Effect::Persist {
                    operation: PersistOperation::Delete,
                    id,
                    ..
                } => {
                    let mut payload = ValueMap::default();
                    // The declared id is a binding (`@payload.id`): the payload carries the id it named.
                    if let Some(id) = id {
                        payload.insert(
                            "id".into(),
                            ctx.resolve_data(&Value::string(id.clone())).into_owned(),
                        );
                    }
                    payload.insert("deleted".into(), Value::Bool(true));
                    if let Some(key) = result.deleted_ref() {
                        payload.insert("deletedRef".into(), Value::string(key.to_string()));
                    }
                    Value::object(payload)
                }
                _ => result.return_value.clone().unwrap_or(Value::Null),
            };
            (event, payload)
        }
        EffectOutcome::NoOp(_) | EffectOutcome::Delegated(_) | EffectOutcome::HostAsked => return None,
    };
    let envelope = EffectResult::executed(Effect::Emit { event, payload });
    Some(match (&result.outcome, effect) {
        (EffectOutcome::Executed, Effect::Persist { entity_type, before, .. }) => {
            envelope.as_persist_success(RowTag::Entity(entity_type.clone()), *before)
        }
        (EffectOutcome::Executed, Effect::PersistBatch { .. }) => envelope.as_persist_success(RowTag::Batch, false),
        _ => envelope,
    })
}

#[cfg(test)]
mod absent_not_null_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    fn assert_no_null(payload: &Value, what: &str) {
        match payload {
            Value::Null => {
                panic!("{what}: a payload field is null, an absent optional field must be omitted")
            }
            Value::Object(fields) => fields
                .iter()
                .for_each(|(name, v)| assert_no_null(v, &format!("{what}.{name}"))),
            Value::Array(items) => items.view().iter().for_each(|v| assert_no_null(&v, what)),
            _ => {}
        }
    }

    fn emitted(result: Option<EffectResult>) -> Value {
        match result.expect("a completion").effect {
            Effect::Emit { payload, .. } => payload,
            other => panic!("not an emit: {other:?}"),
        }
    }

    fn routes() -> FetchEmit {
        FetchEmit {
            success: Some("OK".into()),
            failure: Some("BAD".into()),
            cancelled: None,
            on_message: None,
        }
    }

    fn persist(operation: PersistOperation, id: Option<&str>) -> Effect {
        Effect::Persist {
            operation,
            entity_type: "Task".into(),
            data: Value::Null,
            id: id.map(str::to_string),
            emit: Some(routes()),
            guard: None,
            before: false,
        }
    }

    #[test]
    fn no_unkeyed_payload_with_an_absent_optional_leg_holds_null() {
        let fetch = orbital_core_base::effect_types::parse_effect(
            &from_json_value::<SExpression>(&(serde_json::json!(["fetch", "Task"]))).unwrap(),
        )
        .expect("table")
        .expect("a fetch effect");
        let failed = EffectResult::failed(fetch, "boom");
        let payload = emitted(fetch_completion_emit(&routes(), &failed, None));
        assert_no_null(&payload, "fetch failure");
        assert!(payload.as_object().unwrap().get("code").is_none());

        let ctx = BindingContext::new();
        for (name, effect) in [
            (
                "persist create failure",
                persist(PersistOperation::Create, None),
            ),
            (
                "persist batch failure",
                Effect::PersistBatch {
                    ops: Value::array(Vec::new()),
                    emit: Some(routes()),
                    targets: None,
                },
            ),
        ] {
            let failed = EffectResult::failed(effect.clone(), "boom");
            assert_no_null(
                &emitted(persist_completion_emit(&routes(), &effect, &failed, &ctx)),
                name,
            );
        }

        let delete = persist(PersistOperation::Delete, None);
        let done = EffectResult::executed(delete.clone());
        assert_no_null(
            &emitted(persist_completion_emit(&routes(), &delete, &done, &ctx)),
            "persist delete without id",
        );
    }

    #[test]
    fn a_persist_success_names_the_rows_it_carries_and_a_failure_does_not() {
        let ctx = BindingContext::new();
        let batch = Effect::PersistBatch { ops: Value::array(Vec::new()), emit: Some(routes()), targets: None };
        for (effect, rows) in [
            (persist(PersistOperation::Create, None), RowTag::Entity("Task".into())),
            (batch, RowTag::Batch),
        ] {
            let done = EffectResult::executed(effect.clone());
            let success = persist_completion_emit(&routes(), &effect, &done, &ctx).expect("a completion");
            assert_eq!((success.persist_success, success.rows()), (true, Some(rows)));
            let failed = EffectResult::failed(effect.clone(), "boom");
            let failure = persist_completion_emit(&routes(), &effect, &failed, &ctx).expect("a completion");
            assert_eq!((failure.persist_success, failure.rows()), (false, None));
        }
    }

    #[test]
    fn no_host_failure_routes_kind_unavailable() {
        let effect = Effect::Custom { name: "audio/schedule".into(), args: Vec::new(), key: None, emit: None };
        let failure = crate::agent_ports::no_host_failure("no substrate host configured for audio/schedule");
        let mut failed = EffectResult::failed(effect, &failure.message);
        failed.return_value = Some(Value::array(failure.errors));
        let payload = emitted(substrate_completion_emit(&routes(), &failed, None));
        let fields = payload.as_object().expect("an object payload");
        assert_eq!(fields.get("kind"), Some(&Value::string("unavailable".to_string())));
        assert_eq!(fields.get("error"), Some(&Value::string("no substrate host configured for audio/schedule".to_string())));
    }

    #[test]
    fn a_persist_failure_without_a_message_still_delivers_error() {
        let ctx = BindingContext::new();
        for effect in [
            persist(PersistOperation::Create, None),
            Effect::PersistBatch { ops: Value::array(Vec::new()), emit: Some(routes()), targets: None },
        ] {
            let mut failed = EffectResult::failed(effect.clone(), "boom");
            failed.error = None;
            let payload = emitted(persist_completion_emit(&routes(), &effect, &failed, &ctx));
            let fields = payload.as_object().expect("an object payload");
            assert_eq!(fields.get("error"), Some(&Value::string(String::new())));
            assert!(fields.get("code").is_none());
        }
    }
}

#[cfg(test)]
mod fetch_group_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    fn second_fetch_group(filter: &str) -> Option<usize> {
        let effects: Vec<SExpression> =
            from_json_value(&serde_json::json!([["fetch", "Task"], ["fetch", "Note", { "title": filter }]])).unwrap();
        fetch_group(&effects, 1)
    }

    #[test]
    fn a_read_ends_where_the_evaluators_binding_token_ends() {
        assert_eq!(second_fetch_group("Total @entityé"), Some(1));
        assert_eq!(second_fetch_group("Total @Taské"), Some(1));
    }

    #[test]
    fn control_reads_of_earlier_roots_split_and_others_join() {
        for read in ["@entity.id", "@Task.id", "@Task[0].id", "for @Task today"] {
            assert_eq!(second_fetch_group(read), Some(1), "{read}");
        }
        for other in ["@payload.id", "@Note.id", "@", "Task"] {
            assert_eq!(second_fetch_group(other), Some(0), "{other}");
        }
    }
}

#[cfg(test)]
mod persist_run_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    fn effects(json: serde_json::Value) -> Vec<SExpression> {
        from_json_value(&json).unwrap()
    }

    #[test]
    fn a_run_is_the_consecutive_persists_from_start_and_stops_at_the_first_other_effect() {
        let list = effects(serde_json::json!([
            ["persist", "create", "Note", { "id": "a" }],
            ["persist", "create", "Note", { "id": "b" }],
            ["render-ui", "main", { "type": "stack", "children": [] }],
            ["persist", "create", "Note", { "id": "c" }]
        ]));
        let run = persist_run(&list, 0).unwrap();
        assert_eq!(run.len(), 2, "{run:?}");
        assert!(run.iter().all(|e| matches!(e, Effect::Persist { .. })));
        assert_eq!(persist_run(&list, 3).unwrap().len(), 1, "edge: a run at the end");
    }

    #[test]
    fn control_a_run_starting_at_another_effect_is_empty() {
        let list = effects(serde_json::json!([
            ["set", "@entity.n", 1],
            ["persist", "create", "Note", { "id": "a" }]
        ]));
        assert!(persist_run(&list, 0).unwrap().is_empty());
        assert!(persist_run(&effects(serde_json::json!([["render-ui", "main", null]])), 0).unwrap().is_empty());
    }
}
