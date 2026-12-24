//! One persist: its scope, policy and derived fields, guards, and the create, update and upsert writes.

use super::*;
use super::persist_batch::{holds_written, is_replacement};
use crate::row_query::NotExpressible;
use crate::entity_access::{
    admit_write, check_update_write, plan_write, read_gate, AccessDenied, Denied, EntityAccessPolicies, Existing, Planned, ReadScope, WritePlan,
    ReadSite, WriteActor, WriteMode,
};

impl EffectExecutor {
    pub(super) fn do_persist(&self, args: PersistArgs<'_>, ctx: &BindingContext) -> EffectResult {
        let PersistArgs { operation, entity_type, data, id, guard, before } = args;
        let effect = Effect::Persist {
            operation,
            entity_type: entity_type.to_string(),
            data: data.clone(),
            id: id.map(|s| s.to_string()),
            emit: None,
            guard: guard.cloned(),
            before,
        };

        if self.persistence.is_some() {
            // Resolve bindings in data before persisting
            let resolved_data = match self.resolve_persist_data(data, ctx) {
                Ok(resolved) => resolved,
                Err(e) => {
                    self.log_store_failure("Persist", entity_type, &e.to_string());
                    return e.into_result(effect);
                }
            };
            self.persist_resolved(
                operation,
                entity_type,
                &resolved_data,
                id,
                ctx,
                effect,
                None,
            )
        } else {
            Self::no_store_handler(effect, "Persist", entity_type, "no persistence handler configured")
        }
    }

    /// The `where: (fn row body)` guard of a single persist as a predicate over the row: the lambda's parameter
    /// names the row, so `@row.f` reads field `f` (compiled by the one `compile_predicate`).
    pub(super) fn row_where(effect: &Effect, ctx: &BindingContext, declared_required: &[String]) -> Result<Option<RowPredicate>, ArgError> {
        let Effect::Persist { guard: Some(guard), operation, .. } = effect else {
            return Ok(None);
        };
        if matches!(operation, PersistOperation::Create | PersistOperation::Upsert) {
            return Err(ArgError::Refused("persist `where:` applies to update and delete".to_string()));
        }
        let shape = || ArgError::Refused("persist `where:` must be a one-parameter (fn row …)".to_string());
        let lambda = guard.as_boxed_list().filter(|items| items.len() == 3 && items[0].as_str() == Some("fn"));
        let (param, body) = match lambda {
            Some(items) => match (&items[1], &items[2]) {
                (Value::String(param), body) => (param.to_string(), body),
                (Value::Array(params), body) if params.as_boxed().is_some_and(|p| p.len() == 1 && p[0].as_str().is_some()) => {
                    (params.as_boxed_or_empty().and_then(|p| p[0].as_str()).unwrap_or_default().to_string(), body)
                }
                _ => return Err(shape()),
            },
            None => return Err(shape()),
        };
        if reads_entity(body) {
            return Err(ArgError::Refused("persist `where:` reads the row through its parameter, never `@entity`".to_string()));
        }
        let body = bind_row_param(body, &format!("@{param}"));
        if let Some(fault) = crate::entity_access::unjudged_value(&body, ctx) {
            return Err(ArgError::Unevaluated(fault.to_string()));
        }
        if ctx.viewer_unread() && crate::entity_access::Policy::new(body.clone()).needs_viewer_row() {
            return Err(ArgError::Unevaluated("persist `where:` failed to evaluate: @user cannot be read: the row read failed".to_string()));
        }
        compile_predicate(&body, ctx, PredicateRole::Filter, &|f| f == "id" || declared_required.iter().any(|r| r == f))
            .map(Some)
            .map_err(|why| match why {
                NotExpressible::Fault(m) => ArgError::Unevaluated(format!("persist `where:` failed to evaluate: {m}")),
                why => ArgError::Refused(format!("persist `where:` is not a row predicate: {why:?}")),
            })
    }

    /// The failure of a write that did not happen. A refused row key is a refused argument (EXEC-STEP-7).
    pub(super) fn failed_write(effect: Effect, message: &str, code: RefusedAs) -> EffectResult {
        match code {
            RefusedAs::Code(code @ ServerEffectCode::NoRowKey) => ArgError::Refused(message.to_string()).into_result(effect).with_code(code),
            RefusedAs::Code(code) => EffectResult::failed(effect, message).with_code(code),
            RefusedAs::Unevaluated => EffectResult::unevaluated(effect, message),
            RefusedAs::Plain => EffectResult::failed(effect, message),
        }
    }


    /// A row the `where:` guard rejects is `not-found`, the same as an absent row.
    pub(super) fn where_holds(
        row_where: Option<&RowPredicate>,
        existing: Value,
        entity_type: &str,
        entity_id: &str,
        code: &mut RefusedAs,
    ) -> Result<Value, String> {
        match row_where {
            Some(guard) if !guard.matches(&existing) => {
                *code = RefusedAs::Code(ServerEffectCode::NotFound);
                Err(format!("{entity_type} {entity_id} not found"))
            }
            _ => Ok(existing),
        }
    }

    /// The row a persist update/delete addresses. An absent row is a failed write coded
    /// `not-found`; a store failure is a plain failure.
    pub(super) fn existing_row(
        persistence: &dyn PersistenceHandler,
        entity_type: &str,
        entity_id: &str,
        judged: bool,
        code: &mut RefusedAs,
    ) -> Result<Value, String> {
        match persistence.find(entity_type, entity_id).map_err(|cause| Self::row_unread_if(judged, persistence, entity_type, cause))? {
            Some(row) => Ok(row),
            None => {
                *code = RefusedAs::Code(ServerEffectCode::NotFound);
                Err(format!("{entity_type} {entity_id} not found"))
            }
        }
    }

    /// Whether an access rule judges the row of a write of `operation`.
    fn rules_judge_row(policies: Option<&EntityAccessPolicies>, operation: PersistOperation) -> bool {
        Self::guard_directive(policies, operation).is_some()
            || (matches!(operation, PersistOperation::Update | PersistOperation::Upsert)
                && policies.is_some_and(|p| p.update.is_some() || !p.field_updates.is_empty()))
    }

    fn row_unread_if(judged: bool, persistence: &dyn PersistenceHandler, entity_type: &str, cause: String) -> String {
        match judged {
            true => Self::row_unread(persistence, entity_type, cause),
            false => cause,
        }
    }

    /// The failure of a read an access decision depends on. A suspended read has no answer yet, so nothing is logged.
    fn row_unread(persistence: &dyn PersistenceHandler, entity_type: &str, cause: String) -> String {
        if persistence.suspended() {
            return cause;
        }
        crate::entity_access::ReadFault::unjudged(entity_type, crate::entity_access::Unjudged::Rows, &cause).to_string()
    }

    /// Whether a delete of `entity_type` keeps the removed row: its client read is decided by the row.
    pub(super) fn notice_judged(policies: Option<&EntityAccessPolicies>, entity_type: &str) -> bool {
        let client = ReadSite { client_step: true };
        crate::kernel::deleted_rows::judged_per_row(&read_gate(policies, entity_type, client))
    }

    /// The key a delete notice carries for `row`.
    pub(super) fn keep_deleted(&self, entity_type: &str, row: Value) -> Option<Box<str>> {
        self.deleted_rows.keep(entity_type, row)
    }

    /// The entities' access table as it stands: one `Arc` clone, held for the whole persist.
    pub(super) fn access_table(&self) -> Arc<EntityAccessTable> {
        self.entity_policies.as_ref().map(|table| table.read()).unwrap_or_default()
    }

    /// Who acts in a write of the step `ctx` belongs to (EXEC-FIELD-1/2/4): `declared` is whether the access table holds
    /// the entity, since only a declared entity's write is under the anonymous-viewer rule.
    pub(super) fn write_actor(declared: bool, ctx: &BindingContext) -> WriteActor {
        let role = ctx.step_role();
        WriteActor {
            program_step: role.program_step,
            unbound: role.run_unbound(),
            roster: declared && crate::entity_access::keeps_roster(&ctx.user),
            exempt_anonymous: role.program_step,
        }
    }

    /// A refused plan as the message and the code a failed persist carries.
    pub(super) fn refusal(denied: Denied) -> Refusal {
        match denied {
            Denied::Access(denied) => (denied.into_message(), RefusedAs::Code(ServerEffectCode::Denied)),
            Denied::Unjudged(denied) => (denied.into_message(), RefusedAs::Unevaluated),
            Denied::Missing(message) => (message, RefusedAs::Plain),
            Denied::Derived(message) => (message, RefusedAs::Code(ServerEffectCode::DerivedFailed)),
        }
    }

    /// The one plan of a write, with the store reads it needs: the row an update's `@derived` fields are computed over is
    /// the run's own earlier write when `view` holds one, else the stored row, so a create followed by an update in one
    /// run recomputes from the created row. The plan's derived row is recorded in `view` for the run's later writes.
    pub(super) fn plan_run_write(&self, write: PlanArgs<'_>, ctx: &BindingContext, view: &mut RunRows) -> Result<Planned, Refusal> {
        let PlanArgs { persistence, policies, operation, entity_type, data, id } = write;
        if policies.is_none() && self.entity_policies.is_some() {
            return Err((
                format!("`{entity_type}` is not an entity of this program, so nothing was written"),
                RefusedAs::Code(ServerEffectCode::UndeclaredEntity),
            ));
        }
        let actor = Self::write_actor(policies.is_some(), ctx);
        if let Some(policies) = policies {
            admit_write(policies, entity_type, operation, actor).map_err(|denied| Self::refusal(Denied::Access(denied)))?;
        }
        if let Some(fault) = Self::refused_id(id, data) {
            return Err((
                format!("persist {entity_type}: {fault} (no-row-key)"),
                RefusedAs::Code(ServerEffectCode::NoRowKey),
            ));
        }
        let mut key = None;
        let mut basis = None;
        if policies.is_some_and(|p| !p.derived_fields.is_empty()) {
            match operation {
                PersistOperation::Update => {
                    if let Ok(entity_id) = self.resolve_update_id(id, data, ctx) {
                        let held = (entity_type.to_string(), entity_id);
                        basis = match view.get(&held) {
                            Some(row) => row.clone(),
                            None => persistence
                                .find(entity_type, &held.1)
                                .map_err(|cause| {
                                    let judged = Self::rules_judge_row(policies, operation);
                                    (Self::row_unread_if(judged, persistence, entity_type, cause), RefusedAs::Plain)
                                })?,
                        };
                        key = Some(held);
                    }
                }
                PersistOperation::Delete => {
                    if let Ok(entity_id) = self.resolve_id(id, ctx) {
                        if !entity_id.is_empty() {
                            view.insert((entity_type.to_string(), entity_id), None);
                        }
                    }
                }
                _ => {}
            }
        }
        let existing = basis.as_ref().map_or(Existing::Absent, Existing::Derive);
        let write = WritePlan { policies, entity: entity_type, op: operation, data, existing, actor, mode: WriteMode::Apply };
        let planned = plan_write(write, ctx).map_err(Self::refusal)?;
        if let Some(row) = &planned.derived_row {
            match operation {
                PersistOperation::Create | PersistOperation::Upsert => {
                    if let Some(row_id) = Self::row_key(operation, None, row) {
                        view.insert((entity_type.to_string(), row_id), Some(row.clone()));
                    }
                }
                PersistOperation::Update => {
                    if let Some(key) = key {
                        view.insert(key, Some(row.clone()));
                    }
                }
                PersistOperation::Delete | PersistOperation::Read => {}
            }
        }
        Ok(planned)
    }

    /// The plan of an update or delete on the row as it stands: the entity's directive and the field rules are tested
    /// on `existing`, the row the store holds and the `where:` guard accepted.
    pub(super) fn plan_on_row(
        policies: Option<&EntityAccessPolicies>,
        operation: PersistOperation,
        entity_type: &str,
        data: &Value,
        existing: &Value,
        ctx: &BindingContext,
    ) -> Result<Planned, Refusal> {
        plan_write(
            WritePlan {
                policies,
                entity: entity_type,
                op: operation,
                data,
                existing: Existing::Check(existing),
                actor: Self::write_actor(policies.is_some(), ctx),
                mode: WriteMode::Apply,
            },
            ctx,
        )
        .map_err(Self::refusal)
    }

    /// The `@update`/`@delete` directive that guards a pushed write of `operation`.
    pub(super) fn guard_directive(policies: Option<&EntityAccessPolicies>, operation: PersistOperation) -> Option<&crate::entity_access::Policy> {
        match operation {
            PersistOperation::Update => policies?.update.as_ref(),
            PersistOperation::Delete => policies?.delete.as_ref(),
            _ => None,
        }
    }

    /// Whether `patch` names a field that carries its own `@update`: such a write reads the row first, so the
    /// fields it changes are known, and is never pushed to the store as a guarded write.
    pub(super) fn names_ruled_field(policies: Option<&EntityAccessPolicies>, patch: &Value) -> bool {
        policies.is_some_and(|policies| {
            patch
                .as_object()
                .is_some_and(|fields| policies.field_updates.iter().any(|(name, _)| fields.contains_key(name.as_str())))
        })
    }

    /// A write's rules refused it, or could not be evaluated: the failure's code comes from the typed refusal.
    pub(super) fn refused(denied: Denied, code: &mut RefusedAs) -> String {
        let (message, refused_as) = Self::refusal(denied);
        *code = refused_as;
        message
    }

    /// What one write outcome means as a persist result. A guarded write must carry the pre-image it was
    /// tested on, and the guard must hold on it: a host that ignored the guard fails loudly here.
    pub(super) fn outcome_value(
        outcome: RowWriteOutcome,
        operation: PersistOperation,
        entity_type: &str,
        entity_id: &str,
        guard: Option<&RowPredicate>,
        code: &mut RefusedAs,
    ) -> Result<Value, String> {
        if let Some(guard) = guard {
            if let RowWriteOutcome::Updated { before, .. } | RowWriteOutcome::Deleted { before } =
                &outcome
            {
                if !before.as_ref().is_some_and(|b| guard.matches(b)) {
                    error!(
                        entity_type = entity_type,
                        id = entity_id,
                        "the host applied a guarded write its guard rejects, or returned no pre-image"
                    );
                    return Err(format!(
                        "{entity_type} {entity_id}: the host applied a write whose guard does not hold on the row it replaced"
                    ));
                }
            }
        }
        match (outcome, operation) {
            (RowWriteOutcome::Created { row }, PersistOperation::Create | PersistOperation::Upsert) => {
                Self::identified(entity_type, row)
            }
            (RowWriteOutcome::Updated { row, .. }, PersistOperation::Update | PersistOperation::Upsert) => Ok(row),
            (RowWriteOutcome::DuplicateId, _) => {
                *code = RefusedAs::Code(ServerEffectCode::DuplicateId);
                Err(format!("{entity_type} {entity_id} already exists"))
            }
            (RowWriteOutcome::Deleted { .. }, PersistOperation::Delete) => Ok(Value::Null),
            (RowWriteOutcome::NotFound, _) => {
                *code = RefusedAs::Code(ServerEffectCode::NotFound);
                Err(format!("{entity_type} {entity_id} not found"))
            }
            (RowWriteOutcome::Refused, _) => {
                *code = RefusedAs::Code(ServerEffectCode::Denied);
                Err(format!(
                    "@{operation:?} denied: the declared access policy for `{entity_type}` rejected this row"
                ))
            }
            (RowWriteOutcome::Failed { message }, _) => Err(message),
            (RowWriteOutcome::RolledBack, _) => Err(format!(
                "{entity_type}: the write was rolled back with its batch"
            )),
            (other, _) => Err(format!(
                "{entity_type}: the host answered a {operation:?} with {other:?}"
            )),
        }
    }

    /// The guard of an `@update`/`@delete` directive as a predicate; `None` when no directive is declared.
    /// `Err` = the directive is not expressible or does not specialise: the caller takes the read path, which
    /// words the denial.
    pub(super) fn write_guard(
        operation: PersistOperation,
        policy: Option<&crate::entity_access::Policy>,
        ctx: &BindingContext,
        declared_required: &[String],
    ) -> Result<Option<RowPredicate>, ()> {
        // The pushed predicate reads what the read-then-write path reads (EXEC-FIELD-1).
        let ctx = &*crate::entity_access::write_context(operation, ctx);
        match policy {
            None => Ok(None),
            // A carried membership fault is judged on the read path, never compiled over an unbound `@held`.
            Some(policy) if crate::entity_access::unjudged_policy(policy, ctx).is_some() => Err(()),
            Some(policy) if ctx.viewer_unread() && policy.needs_viewer_row() => Err(()),
            Some(policy) => compile_predicate(policy.value(), ctx, PredicateRole::Filter, &|f| {
                f == "id" || declared_required.iter().any(|r| r == f)
            })
            .map(Some)
            .map_err(|_| ()),
        }
    }

    /// One `persist` the store may run as a conditional write: `None` = take the read-then-write path.
    pub(super) fn pushed_write(
        &self,
        write: PushedArgs<'_>,
        ctx: &BindingContext,
        code: &mut RefusedAs,
        written: &mut Written,
        gone: Option<&mut Option<Value>>,
    ) -> Option<Result<Value, String>> {
        let PushedArgs { persistence, operation, entity_type, entity_id, data, policy, declared_required, row_where } = write;
        let policy_guard = Self::write_guard(operation, policy, ctx, declared_required).ok()?;
        let has_policy_guard = policy_guard.is_some();
        let guard = crate::row_query::and_predicates(policy_guard, row_where.cloned());
        let op = match operation {
            PersistOperation::Create | PersistOperation::Upsert | PersistOperation::Read => {
                return None
            }
            PersistOperation::Update => RowWriteOp::Update {
                entity_type: entity_type.to_string(),
                id: entity_id.to_string(),
                data: data.clone(),
                guard: guard.clone(),
            },
            PersistOperation::Delete => RowWriteOp::Delete {
                entity_type: entity_type.to_string(),
                id: entity_id.to_string(),
                guard: guard.clone(),
            },
        };
        let mut outcome = match persistence.write_where(&op)? {
            Ok(outcome) => outcome,
            Err(e) => return Some(Err(e)),
        };
        if let (RowWriteOutcome::Refused, Some(row_where)) = (&outcome, row_where) {
            let rejected_by_where = !has_policy_guard
                || match persistence.find(entity_type, entity_id) {
                    Ok(Some(row)) => !row_where.matches(&row),
                    Ok(None) => true,
                    Err(e) => return Some(Err(Self::row_unread(persistence, entity_type, e))),
                };
            if rejected_by_where {
                outcome = RowWriteOutcome::NotFound;
            }
        }
        let applied = Self::applied(&outcome);
        if let (Some(gone), RowWriteOutcome::Deleted { before: Some(before) }) = (gone, &outcome) {
            *gone = Some(before.clone());
        }
        let value = Self::outcome_value(outcome, operation, entity_type, entity_id, guard.as_ref(), code);
        if applied && value.is_err() {
            *written = Written::Row(entity_id.to_string());
        }
        Some(value)
    }

    /// Whether the store says it wrote a row.
    pub(super) fn applied(outcome: &RowWriteOutcome) -> bool {
        matches!(outcome, RowWriteOutcome::Created { .. } | RowWriteOutcome::Updated { .. } | RowWriteOutcome::Deleted { .. })
    }

    /// A `before: true` persist's outcome: `{ data, before }`, `data` the row written (a delete's `{ id, deleted }`) and
    /// `before` the row as it was, absent when there was none.
    pub(super) fn with_before(operation: PersistOperation, value: Value, prior: Option<(String, Value)>, id: Option<&str>, ctx: &BindingContext, deleted_ref: Option<&str>) -> Value {
        let mut out = ValueMap::default();
        let data = match operation {
            PersistOperation::Delete => {
                let mut gone = ValueMap::default();
                let key = prior.as_ref().map(|(key, _)| Value::string(key.clone()))
                    .or_else(|| id.map(|id| ctx.resolve_data(&Value::string(id.to_string())).into_owned()));
                if let Some(key) = key {
                    gone.insert("id".into(), key);
                }
                gone.insert("deleted".into(), Value::Bool(true));
                if let Some(key) = deleted_ref {
                    gone.insert("deletedRef".into(), Value::string(key.to_string()));
                }
                Value::object(gone)
            }
            _ => value,
        };
        out.insert("data".into(), data);
        if let Some((_, row)) = prior.filter(|(_, row)| !row.is_null()) {
            out.insert("before".into(), row);
        }
        Value::object(out)
    }

    /// Whether a value is a row id (EXEC-STEP-8): non-empty text, never converted.
    fn row_id(value: &Value) -> Option<&str> {
        value.as_str().filter(|id| !id.is_empty())
    }

    pub(super) fn id_text(id: &Value) -> Option<String> {
        Self::row_id(id).map(str::to_string)
    }

    /// A write given an id that is not a row id, as its `id` argument or its data's `id`. A null data `id` is none.
    fn refused_id(id: Option<&str>, data: &Value) -> Option<String> {
        if id == Some("") {
            return Some("the `id` argument is empty, and a row id is non-empty text".to_string());
        }
        let carried = data.as_object().and_then(|o| o.get("id")).filter(|id| !id.is_null())?;
        Self::row_id(carried)
            .is_none()
            .then(|| format!("the data's `id` is {carried:?}, and a row id is non-empty text"))
    }

    /// The row a store answered for a create or upsert: one with no string id cannot be addressed or undone.
    fn identified(entity_type: &str, row: Value) -> Result<Value, String> {
        if row.as_object().and_then(|o| o.get("id")).and_then(Value::as_str).is_none_or(|id| id.is_empty()) {
            return Err(format!("{entity_type}: the store wrote a row and answered it without a string id"));
        }
        Ok(row)
    }

    /// The one rule for the key of the row a write addresses, over `id_text`: an update takes its `id` argument, else
    /// the data's `id`; a delete its argument; a create or upsert the data's `id`. `id` is already resolved.
    /// A write refuses a given `id` that is no row id (`refused_id`) before it is keyed.
    pub(super) fn row_key(operation: PersistOperation, id: Option<&str>, data: &Value) -> Option<String> {
        Self::row_key_ref(operation, id, data).map(str::to_string)
    }

    /// `row_key`, borrowed from the argument or the data that names it.
    pub(super) fn row_key_ref<'a>(operation: PersistOperation, id: Option<&'a str>, data: &'a Value) -> Option<&'a str> {
        let named = id.filter(|id| !id.is_empty());
        let carried = || data.as_object().and_then(|o| o.get("id")).and_then(Self::row_id);
        match operation {
            PersistOperation::Update | PersistOperation::Read => named.or_else(carried),
            PersistOperation::Delete => named,
            PersistOperation::Create | PersistOperation::Upsert => carried(),
        }
    }

    /// The key of the row a write of `operation` is about to change, read before the write. `None` when it names
    /// none or is a create; the write of an update or delete refuses with the reason.
    pub(super) fn addressed_key(&self, operation: PersistOperation, data: &Value, id: Option<&str>, ctx: &BindingContext) -> Option<String> {
        match operation {
            PersistOperation::Update | PersistOperation::Delete | PersistOperation::Upsert => {
                Self::row_key(operation, self.resolve_id(id, ctx).ok().as_deref(), data)
            }
            PersistOperation::Create | PersistOperation::Read => None,
        }
    }

    /// A `persist create` that is not pushed down: a row naming a taken id fails `duplicate-id` (EXEC-STEP-8);
    /// a row naming none is minted an id by the store.
    pub(super) fn create_row(
        &self,
        persistence: &dyn PersistenceHandler,
        entity_type: &str,
        data: &Value,
        code: &mut RefusedAs,
        written: &mut Written,
    ) -> Result<Value, String> {
        let key = Self::row_key_ref(PersistOperation::Create, None, data);
        if let Some(id) = key {
            let op = RowWriteOp::Create {
                entity_type: entity_type.to_string(),
                data: data.clone(),
            };
            if let Some(answered) = persistence.write_where(&op) {
                return answered.and_then(|outcome| {
                    let applied = Self::applied(&outcome);
                    let value = Self::outcome_value(outcome, PersistOperation::Create, entity_type, id, None, code);
                    if applied && value.is_err() {
                        *written = Written::Row(id.to_string());
                    }
                    value
                });
            }
            if persistence.find(entity_type, id)?.is_some() {
                *code = RefusedAs::Code(ServerEffectCode::DuplicateId);
                return Err(format!("{entity_type} {id} already exists"));
            }
        }
        // Only here was the key read absent; a `write_where` create that errors says nothing of the row before it.
        let row = persistence.create(entity_type, data).inspect_err(|_| {
            if let Some(key) = key {
                *written = Written::Unknown { key: key.to_string(), sent: data.clone() };
            }
        })?;
        Self::identified(entity_type, row).inspect_err(|_| {
            *written = key.map_or(Written::Unaddressed, |key| Written::Row(key.to_string()));
        })
    }

    /// A `persist upsert` that is not pushed as part of a run: the `@update` directive (when declared) is
    /// tested on the row it replaces, then the store creates or replaces the row by id (EXEC-STEP-8).
    pub(super) fn upsert_row(
        &self,
        persistence: &dyn PersistenceHandler,
        entity_type: &str,
        data: &Value,
        ctx: &BindingContext,
        code: &mut RefusedAs,
        written: &mut Written,
    ) -> Result<Value, String> {
        let Some(id) = Self::row_key(PersistOperation::Upsert, None, data) else {
            *code = RefusedAs::Code(ServerEffectCode::NoRowKey);
            return Err(format!("persist upsert {entity_type}: the row names no id"));
        };
        let id = id.as_str();
        let table = self.access_table();
        let policies = table.get(entity_type);
        let judged = Self::rules_judge_row(policies, PersistOperation::Upsert);
        let existing = if judged {
            persistence.find(entity_type, id).map_err(|cause| Self::row_unread(persistence, entity_type, cause))?
        } else {
            None
        };
        if let (Some(existing), Some(policies)) = (&existing, policies) {
            let mut replacement = data.as_object().cloned().unwrap_or_default();
            for (name, _) in &policies.field_updates {
                replacement.entry(name.clone().into()).or_insert(Value::Null);
            }
            let program_step = ctx.step_role().program_step;
            check_update_write(
                policies,
                existing,
                &Value::object(replacement),
                program_step,
                ctx,
                entity_type,
            )
            .map_err(|denied| {
                if let (true, Denied::Access(refusal) | Denied::Unjudged(refusal)) = (program_step, &denied) {
                    tracing::warn!(entity = entity_type, op = ?PersistOperation::Upsert, denied = %refusal.0, "the program's write was denied");
                }
                Self::refused(denied, code)
            })?;
        }
        let op = RowWriteOp::Upsert {
            entity_type: entity_type.to_string(),
            data: data.clone(),
        };
        if let Some(answered) = persistence.write_where(&op) {
            return answered.inspect_err(|_| *written = Written::Unknown { key: id.to_string(), sent: data.clone() }).and_then(|outcome| {
                let applied = Self::applied(&outcome);
                let value = Self::outcome_value(outcome, PersistOperation::Upsert, entity_type, id, None, code);
                if applied && value.is_err() {
                    *written = Written::Row(id.to_string());
                }
                value
            });
        }
        let existing = match existing {
            Some(row) => Some(row),
            None => persistence.find(entity_type, id).map_err(|cause| Self::row_unread_if(judged, persistence, entity_type, cause))?,
        };
        let Some(existing) = existing else {
            return persistence.create(entity_type, data).inspect_err(|_| *written = Written::Unknown { key: id.to_string(), sent: data.clone() });
        };
        let mut row = data.as_object().cloned().unwrap_or_default();
        if let Some(created_at) = existing.as_object().and_then(|o| o.get("createdAt")) {
            row.insert("createdAt".into(), created_at.clone());
        }
        Self::replace_row(persistence, entity_type, id, &existing, &Value::object(row), written)
    }

    /// Replace a held row on a store with no replacing write: delete, then create. A create that fails puts `current`
    /// back at once and answers the create's error. If that fails too, the row is read again: it is `Lost` only when
    /// it is not there, and `Row` when the new row did land.
    fn replace_row(
        persistence: &dyn PersistenceHandler,
        entity_type: &str,
        id: &str,
        current: &Value,
        next: &Value,
        written: &mut Written,
    ) -> Result<Value, String> {
        persistence.delete(entity_type, id)?;
        persistence.create(entity_type, next).inspect_err(|_| {
            // A suspended create has no answer yet: the step is replayed.
            if persistence.suspended() {
                return;
            }
            let Err(e) = persistence.create(entity_type, current) else {
                return;
            };
            let held = persistence.find(entity_type, id);
            if persistence.suspended() {
                return;
            }
            let sent = persistence.as_written(entity_type, next);
            match held {
                Ok(Some(row)) if is_replacement(&row, &sent, current.as_object()) => *written = Written::Row(id.to_string()),
                Ok(Some(row)) if holds_written(&row, current) => {}
                Ok(Some(_)) => *written = Written::Lost(format!("present, not written by this write: {entity_type} {id} ({e})")),
                Ok(None) => *written = Written::Lost(format!("lost: {entity_type} {id} ({e})")),
                Err(read) => *written = Written::Lost(format!("{entity_type} {id} ({e}; {read})")),
            }
        })
    }

    /// Put the row at `id` back to exactly `row`: the store's replacing write where it has one, else
    /// `replace_row` over the row held now. `Err` is the "not restored" entry, `lost:` when the row is now gone.
    pub(super) fn restore_row(
        persistence: &dyn PersistenceHandler,
        entity_type: &str,
        id: &str,
        row: &Value,
    ) -> Result<(), String> {
        let named = |e: String| format!("{entity_type} {id} ({e})");
        let op = RowWriteOp::Upsert {
            entity_type: entity_type.to_string(),
            data: row.clone(),
        };
        if let Some(answered) = persistence.write_where(&op) {
            return match answered.map_err(named)? {
                outcome if Self::applied(&outcome) => Ok(()),
                RowWriteOutcome::Failed { message } => Err(named(message)),
                other => Err(named(format!("the host answered a restore with {other:?}"))),
            };
        }
        let Some(current) = persistence.find(entity_type, id).map_err(named)? else {
            return persistence.create(entity_type, row).map(|_| ()).map_err(named);
        };
        let mut written = Written::Nothing;
        match Self::replace_row(persistence, entity_type, id, &current, row, &mut written) {
            Ok(_) => Ok(()),
            Err(e) => match written {
                // The row holds what was being restored, whatever the store answered.
                Written::Row(_) => Ok(()),
                Written::Lost(entry) => Err(entry),
                _ => Err(named(e)),
            },
        }
    }

    /// The entry a failed write adds to its failure's "not restored" list, when it left the store changed.
    pub(super) fn unrestored_entry(entity_type: &str, written: Written) -> Option<String> {
        match written {
            Written::Nothing | Written::Unknown { .. } => None,
            Written::Row(key) => Some(format!("written, not undoable: {entity_type} {key}")),
            Written::Unaddressed => Some(format!("written, not undoable: {entity_type}")),
            Written::Lost(entry) => Some(entry),
        }
    }

    /// A `persist read`: the row, once the read gate (`@read server`, `@read`) lets this step see it. A row the entity's
    /// `@read` hides is answered `not-found`, as an absent one, and as the by-id fetch.
    pub(super) fn read_row(
        &self,
        persistence: &dyn PersistenceHandler,
        policies: Option<&EntityAccessPolicies>,
        entity_type: &str,
        entity_id: &str,
        ctx: &BindingContext,
        code: &mut RefusedAs,
    ) -> Result<Value, String> {
        let policy = match read_gate(policies, entity_type, ReadSite::of(ctx)) {
            ReadScope::Refused(message) => {
                *code = RefusedAs::Code(ServerEffectCode::Denied);
                return Err(message);
            }
            ReadScope::Scoped(policy) => Some(policy),
            ReadScope::Unscoped => None,
        };
        let missed = || format!("{entity_type} {entity_id} not found");
        // Absence is typed only by `find` (`Ok(None)`).
        let held = match &policy {
            Some(_) => match persistence.find(entity_type, entity_id).map_err(|cause| Self::row_unread(persistence, entity_type, cause))? {
                Some(row) => Some(row),
                None => {
                    *code = RefusedAs::Code(ServerEffectCode::NotFound);
                    return Err(missed());
                }
            },
            None => None,
        };
        let row = match held {
            Some(row) => row,
            None => persistence.read(entity_type, entity_id)?,
        };
        let mut rows = vec![row];
        crate::entity_access::apply_read_access(&mut rows, policy.as_ref(), None, ctx, entity_type).map_err(|fault| {
            *code = RefusedAs::Unevaluated;
            fault.to_string()
        })?;
        rows.pop().ok_or_else(|| {
            *code = RefusedAs::Code(ServerEffectCode::NotFound);
            missed()
        })
    }

    /// One persist whose `data` is already evaluated: the access-policy gate,
    /// required-column check and store write shared by the single forms and each
    /// op of a `persist batch`.
    pub(super) fn persist_resolved(
        &self,
        operation: PersistOperation,
        entity_type: &str,
        resolved_data: &Value,
        id: Option<&str>,
        ctx: &BindingContext,
        effect: Effect,
        held: Option<Value>,
    ) -> EffectResult {
        let mut written = Written::Nothing;
        let write = PushArgs { operation, entity_type, resolved_data, id, effect };
        let mut result = self.persist_written(write, ctx, &mut written, false, held);
        if result.is_failed() {
            if let Some(entry) = Self::unrestored_entry(entity_type, written) {
                result.error = result.error.take().map(|error| Self::with_unrestored(error, vec![entry]));
            }
        }
        result
    }

    /// `persist_resolved`, answering in `written` what the write left in the store; a successful write's key only
    /// when `undoable`.
    pub(super) fn persist_written(
        &self,
        write: PushArgs<'_>,
        ctx: &BindingContext,
        written: &mut Written,
        undoable: bool,
        held: Option<Value>,
    ) -> EffectResult {
        let PushArgs { operation, entity_type, resolved_data, id, effect } = write;
        if let Some(persistence) = &self.persistence {
            let table = self.access_table();
            let policies = table.get(entity_type);
            let held_rules = policies.map_or_else(Vec::new, |policies| crate::entity_access::held_rules_of(policies, operation));
            let mut directives = policies.map_or_else(Vec::new, |policies| crate::entity_access::directives_of(policies, operation));
            directives.extend(&held_rules);
            if let Effect::Persist { guard: Some(guard), .. } = &effect {
                directives.push(guard);
            }
            let bound = match persistence.bind_held_read(&directives, ctx) {
                Ok(bound) => bound,
                Err(fault) => {
                    let (message, code) = Self::refusal(Denied::Unjudged(AccessDenied(fault.to_string())));
                    self.log_store_failure("Persist", entity_type, &message);
                    return Self::failed_write(effect, &message, code);
                }
            };
            let ctx = &*bound;
            let planned = if operation == PersistOperation::Read {
                Planned { data: resolved_data.clone(), derived_row: None }
            } else {
                match self.plan_run_write(
                    PlanArgs { persistence: persistence.as_ref(), policies, operation, entity_type, data: resolved_data, id },
                    ctx,
                    &mut RunRows::new(),
                ) {
                    Ok(planned) => planned,
                    Err((message, code)) => {
                        self.log_store_failure("Persist", entity_type, &message);
                        return Self::failed_write(effect, &message, code);
                    }
                }
            };
            let resolved_data = &planned.data;
            let policy = Self::guard_directive(policies, operation);
            let wants_before = matches!(effect, Effect::Persist { before: true, .. });
            let before_key = wants_before.then(|| self.addressed_key(operation, resolved_data, id, ctx)).flatten();
            let prior = match before_key {
                None => None,
                Some(key) => match persistence.find(entity_type, &key) {
                    Ok(row) => row.map(|row| (key, row)),
                    Err(e) => {
                        self.log_store_failure("Persist", entity_type, &e);
                        return EffectResult::failed(effect, &e);
                    }
                },
            };

            let mut code = RefusedAs::Plain;
            let declared_required: &[String] = match policies {
                Some(policies) => &policies.required_fields,
                None => &[],
            };
            let row_where = match Self::row_where(&effect, ctx, declared_required) {
                Ok(row_where) => row_where,
                Err(e) => return e.into_result(effect),
            };
            let judged = operation == PersistOperation::Delete && Self::notice_judged(policies, entity_type);
            // The row a judged delete removes, as whichever path holds it.
            let mut gone = held.filter(|_| judged);
            let result = match operation {
                PersistOperation::Create => self.create_row(persistence.as_ref(), entity_type, resolved_data, &mut code, written),
                PersistOperation::Upsert => {
                    self.upsert_row(persistence.as_ref(), entity_type, resolved_data, ctx, &mut code, written)
                }
                PersistOperation::Read => match self.resolve_update_id(id, resolved_data, ctx) {
                    Err(e) => {
                        code = RefusedAs::Code(ServerEffectCode::NoRowKey);
                        Err(e)
                    }
                    Ok(entity_id) => self.read_row(persistence.as_ref(), policies, entity_type, &entity_id, ctx, &mut code),
                },
                PersistOperation::Update => match self.resolve_update_id(id, resolved_data, ctx) {
                    Err(e) => {
                        code = RefusedAs::Code(ServerEffectCode::NoRowKey);
                        Err(e)
                    }
                    Ok(entity_id) => match if Self::names_ruled_field(policies, resolved_data) {
                        None
                    } else {
                        self.pushed_write(
                            PushedArgs {
                                persistence: persistence.as_ref(),
                                operation,
                                entity_type,
                                entity_id: &entity_id,
                                data: resolved_data,
                                policy,
                                declared_required,
                                row_where: row_where.as_ref(),
                            },
                            ctx,
                            &mut code,
                            written,
                            None,
                        )
                    } {
                        Some(pushed) => pushed,
                        None => Self::existing_row(
                            persistence.as_ref(),
                            entity_type,
                            &entity_id,
                            Self::rules_judge_row(policies, operation),
                            &mut code,
                        )
                        .and_then(|existing| Self::where_holds(row_where.as_ref(), existing, entity_type, &entity_id, &mut code))
                        .and_then(|existing| {
                            let checked = Self::plan_on_row(policies, operation, entity_type, resolved_data, &existing, ctx)
                                .map_err(|(message, refused)| {
                                    code = refused;
                                    message
                                })?;
                            persistence.update(entity_type, &entity_id, &checked.data)
                        }),
                    },
                },
                PersistOperation::Delete => match self.resolve_id(id, ctx) {
                    Err(e) => {
                        code = RefusedAs::Code(ServerEffectCode::NoRowKey);
                        Err(e)
                    }
                    Ok(entity_id) if entity_id.is_empty() => {
                        code = RefusedAs::Code(ServerEffectCode::NoRowKey);
                        Err(NO_ROW_KEY.to_string())
                    }
                    // A write with no guard answers no row, so the notice's row is read before it.
                    Ok(entity_id) => match if judged && gone.is_none() && !wants_before && crate::row_query::and_predicates(
                        Self::write_guard(operation, policy, ctx, declared_required).ok().flatten(),
                        row_where.clone(),
                    ).is_none() {
                        persistence
                            .find(entity_type, &entity_id)
                            .map(|row| gone = row)
                            .map_err(|cause| Self::row_unread(persistence.as_ref(), entity_type, cause))
                    } else {
                        Ok(())
                    } {
                        Err(e) => Err(e),
                        Ok(()) => match self.pushed_write(
                            PushedArgs {
                                persistence: persistence.as_ref(),
                                operation,
                                entity_type,
                                entity_id: &entity_id,
                                data: resolved_data,
                                policy,
                                declared_required,
                                row_where: row_where.as_ref(),
                            },
                            ctx,
                            &mut code,
                            written,
                            judged.then_some(&mut gone),
                        ) {
                            Some(pushed) => pushed,
                            None => match gone.clone() {
                                Some(row) => Ok(row),
                                None => Self::existing_row(
                                    persistence.as_ref(),
                                    entity_type,
                                    &entity_id,
                                    Self::rules_judge_row(policies, operation),
                                    &mut code,
                                ),
                            }
                            .and_then(|existing| Self::where_holds(row_where.as_ref(), existing, entity_type, &entity_id, &mut code))
                            .and_then(|existing| {
                                Self::plan_on_row(policies, operation, entity_type, resolved_data, &existing, ctx).map_err(
                                    |(message, refused)| {
                                        code = refused;
                                        message
                                    },
                                )?;
                                if judged {
                                    gone = Some(existing);
                                }
                                persistence
                                    .delete(entity_type, &entity_id)
                                    .map(|()| Value::Null)
                            }),
                        },
                    },
                },
            };

            match result {
                Ok(value) => {
                    let key = match operation {
                        _ if !undoable => None,
                        PersistOperation::Read => None,
                        PersistOperation::Create => Self::row_key(operation, None, &value),
                        _ => self.addressed_key(operation, resolved_data, id, ctx),
                    };
                    if let Some(key) = key {
                        *written = Written::Row(key);
                    }
                    info!(entity_type = entity_type, operation = ?operation, "Persist effect executed");
                    let deleted_ref = judged
                        .then(|| gone.or_else(|| prior.as_ref().map(|(_, row)| row.clone())))
                        .flatten()
                        .and_then(|row| self.keep_deleted(entity_type, row));
                    let value = if wants_before { Self::with_before(operation, value, prior, id, ctx, deleted_ref.as_deref()) } else { value };
                    let mut result = EffectResult::executed_with_value(effect, value);
                    result.write_note = deleted_ref.map(orbital_core_base::effect_types::WriteNote::DeletedRef);
                    result
                }
                Err(e) => {
                    self.log_store_failure("Persist", entity_type, &e);
                    Self::failed_write(effect, &e, code)
                }
            }
        } else {
            Self::no_store_handler(effect, "Persist", entity_type, "no persistence handler configured")
        }
    }
}

#[cfg(test)]
mod no_handler_tests {
    use super::*;
    use orbital_core_base::effect_types::FetchEmit;

    fn create_note() -> Effect {
        let mut row = ValueMap::default();
        row.insert("id".into(), Value::string("n1"));
        Effect::Persist {
            operation: PersistOperation::Create,
            entity_type: "Note".to_string(),
            data: Value::object(row),
            id: None,
            emit: None,
            guard: None,
            before: false,
        }
    }

    #[test]
    fn a_persist_on_a_host_with_no_persistence_handler_fails_typed_and_routes_its_declared_failure() {
        let result = EffectExecutor::server().execute(&create_note(), &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.error.as_deref(), Some("no persistence handler configured"));
        let emit = FetchEmit { success: Some("SAVED".into()), failure: Some("SAVE_FAILED".into()), ..FetchEmit::default() };
        assert_eq!(result.with_declared_routes(&emit).routed_failure().as_deref(), Some("SAVE_FAILED"));
    }

    /// A store with no replacing write whose create refuses a row titled `old`, and also the second row titled `new`
    /// when `refuse_put_back`.
    struct NoPutBack {
        rows: InMemoryPersistence,
        refuse_put_back: bool,
        created_new: std::sync::atomic::AtomicUsize,
    }

    impl PersistenceHandler for NoPutBack {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            let title = data.as_object().and_then(|o| o.get("title")).and_then(Value::as_str);
            if title == Some("old")
                || (title == Some("new")
                    && self.created_new.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
                    && self.refuse_put_back)
            {
                return Err("disk full".to_string());
            }
            self.rows.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.rows.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.rows.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.rows.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.rows.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.rows.list(entity_type)
        }
    }

    fn failed_undo(refuse_put_back: bool) -> (String, bool) {
        let rows = InMemoryPersistence::new();
        for row in [serde_json::json!({ "id": "a", "title": "old" }), serde_json::json!({ "id": "taken" })] {
            rows.create("Note", &orbital_core_base::json_value::from_json_value(&row).unwrap()).unwrap();
        }
        let store = Arc::new(NoPutBack { rows, refuse_put_back, created_new: Default::default() });
        let ops = serde_json::json!([["upsert", "Note", { "id": "a", "title": "new" }], ["create", "Note", { "id": "taken" }]]);
        let ops = orbital_core_base::json_value::from_json_value(&ops).unwrap();
        let effect = Effect::PersistBatch { ops, emit: None, targets: None };
        let result = EffectExecutor::server().with_persistence(store.clone()).execute(&effect, &BindingContext::new());
        (result.error.clone().unwrap(), store.rows.find("Note", "a").unwrap().is_some())
    }

    #[test]
    fn a_restore_that_loses_the_row_says_it_is_lost() {
        let (error, held) = failed_undo(true);
        assert!(!held);
        assert!(error.contains("not restored: lost: Note a (disk full)"), "{error}");
    }

    #[test]
    fn control_a_restore_that_puts_the_row_back_does_not_say_lost() {
        let (error, held) = failed_undo(false);
        assert!(held);
        assert!(error.contains("not restored: Note a (disk full)") && !error.contains("lost:"), "{error}");
    }

    #[test]
    fn control_a_persist_on_a_host_with_a_persistence_handler_still_succeeds() {
        let executor = EffectExecutor::server().with_persistence(Arc::new(InMemoryPersistence::new()));
        let result = executor.execute(&create_note(), &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
    }
}

