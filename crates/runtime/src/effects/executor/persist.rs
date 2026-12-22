//! One persist: its scope, policy and derived fields, guards, and the create, update and upsert writes.

use super::*;
use crate::entity_access::{
    admit_write, check_update_write, plan_write, read_gate, Denied, EntityAccessPolicies, Existing, Planned, ReadScope,
    ReadSite, WriteActor, WriteMode,
};

impl EffectExecutor {
    pub(super) fn do_persist(
        &self,
        operation: PersistOperation,
        entity_type: &str,
        data: &Value,
        id: Option<&str>,
        guard: Option<&Value>,
        before: bool,
        ctx: &BindingContext,
    ) -> EffectResult {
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
                Err(message) => {
                    self.log_store_failure("Persist", entity_type, &message);
                    return EffectResult::failed(effect, &message);
                }
            };
            self.persist_resolved(
                operation,
                entity_type,
                &resolved_data,
                id,
                ctx,
                effect,
            )
        } else {
            Self::no_store_handler(effect, "Persist", entity_type, "no persistence handler configured")
        }
    }

    /// The `where: (fn row body)` guard of a single persist as a predicate over the row: the lambda's parameter
    /// names the row, so `@row.f` reads field `f` (compiled by the one `compile_predicate`).
    pub(super) fn row_where(effect: &Effect, ctx: &BindingContext, declared_required: &[String]) -> Result<Option<RowPredicate>, String> {
        let Effect::Persist { guard: Some(guard), .. } = effect else {
            return Ok(None);
        };
        let lambda = guard.as_boxed_list().filter(|items| items.len() == 3 && items[0].as_str() == Some("fn"));
        let (param, body) = match lambda {
            Some(items) => match (&items[1], &items[2]) {
                (Value::String(param), body) => (param.to_string(), body),
                (Value::Array(params), body) if params.as_boxed().is_some_and(|p| p.len() == 1 && p[0].as_str().is_some()) => {
                    (params.as_boxed_or_empty().and_then(|p| p[0].as_str()).unwrap_or_default().to_string(), body)
                }
                _ => return Err("persist `where:` must be a one-parameter (fn row …)".to_string()),
            },
            None => return Err("persist `where:` must be a one-parameter (fn row …)".to_string()),
        };
        if reads_entity(body) {
            return Err("persist `where:` reads the row through its parameter, never `@entity`".to_string());
        }
        let body = bind_row_param(body, &format!("@{param}"));
        compile_predicate(&body, ctx, PredicateRole::Filter, &|f| f == "id" || declared_required.iter().any(|r| r == f))
            .map(Some)
            .map_err(|why| format!("persist `where:` is not a row predicate: {why:?}"))
    }

    /// A row the `where:` guard rejects is `not-found`, the same as an absent row.
    pub(super) fn where_holds(
        row_where: Option<&RowPredicate>,
        existing: Value,
        entity_type: &str,
        entity_id: &str,
        code: &mut Option<ServerEffectCode>,
    ) -> Result<Value, String> {
        match row_where {
            Some(guard) if !guard.matches(&existing) => {
                *code = Some(ServerEffectCode::NotFound);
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
        code: &mut Option<ServerEffectCode>,
    ) -> Result<Value, String> {
        match persistence.find(entity_type, entity_id)? {
            Some(row) => Ok(row),
            None => {
                *code = Some(ServerEffectCode::NotFound);
                Err(format!("{entity_type} {entity_id} not found"))
            }
        }
    }

    /// The entities' access table as it stands: one `Arc` clone, held for the whole persist.
    pub(super) fn access_table(&self) -> Arc<EntityAccessTable> {
        self.entity_policies.as_ref().map(|table| table.read()).unwrap_or_default()
    }

    /// Who acts in a write of the step `ctx` belongs to (EXEC-FIELD-1/2/4): `declared` is whether the access table holds
    /// the entity, since only a declared entity's write is under the anonymous-viewer rule.
    pub(super) fn write_actor(declared: bool, ctx: &BindingContext) -> WriteActor {
        let role = ctx.step_role();
        let (program_step, seed_writer) = (role.program_step, role.seed_writer);
        WriteActor {
            program_step,
            seed_writer,
            unbound: role.run_unbound(),
            roster: declared && crate::entity_access::keeps_roster(&ctx.user),
            exempt_anonymous: program_step || seed_writer,
        }
    }

    /// A refused plan as the message and the code a failed persist carries.
    fn refusal(denied: Denied) -> Refusal {
        match denied {
            Denied::Access(denied) => (denied.into_message(), Some(ServerEffectCode::Denied)),
            Denied::Missing(message) => (message, None),
            Denied::Derived(message) => (message, Some(ServerEffectCode::DerivedFailed)),
        }
    }

    /// The one plan of a write, with the store reads it needs: the row an update's `@derived` fields are computed over is
    /// the run's own earlier write when `view` holds one, else the stored row, so a create followed by an update in one
    /// run recomputes from the created row. The plan's derived row is recorded in `view` for the run's later writes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_run_write(
        &self,
        persistence: &dyn PersistenceHandler,
        policies: Option<&EntityAccessPolicies>,
        operation: PersistOperation,
        entity_type: &str,
        data: &Value,
        id: Option<&str>,
        ctx: &BindingContext,
        view: &mut RunRows,
    ) -> Result<Planned, Refusal> {
        if policies.is_none() && self.entity_policies.is_some() {
            return Err((
                format!("`{entity_type}` is not an entity of this program, so nothing was written"),
                Some(ServerEffectCode::UndeclaredEntity),
            ));
        }
        let actor = Self::write_actor(policies.is_some(), ctx);
        if let Some(policies) = policies {
            admit_write(policies, entity_type, operation, actor).map_err(|denied| Self::refusal(Denied::Access(denied)))?;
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
                            None => persistence.find(entity_type, &held.1).map_err(|message| (message, None))?,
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
        let planned = plan_write(policies, entity_type, operation, data, existing, actor, WriteMode::Apply, ctx)
            .map_err(Self::refusal)?;
        if let Some(row) = &planned.derived_row {
            match operation {
                PersistOperation::Create | PersistOperation::Upsert => {
                    if let Some(row_id) = Self::row_id_of(row) {
                        view.insert((entity_type.to_string(), row_id.to_string()), Some(row.clone()));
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
            policies,
            entity_type,
            operation,
            data,
            Existing::Check(existing),
            Self::write_actor(policies.is_some(), ctx),
            WriteMode::Apply,
            ctx,
        )
        .map_err(Self::refusal)
    }

    /// The `@update`/`@delete` directive that guards a pushed write of `operation`.
    pub(super) fn guard_directive(policies: Option<&EntityAccessPolicies>, operation: PersistOperation) -> Option<&Value> {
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

    /// An access policy refused a mutation: the failure is coded `denied` from the typed refusal.
    pub(super) fn refused(denied: crate::entity_access::AccessDenied, code: &mut Option<ServerEffectCode>) -> String {
        *code = Some(ServerEffectCode::Denied);
        denied.into_message()
    }

    /// What one write outcome means as a persist result. A guarded write must carry the pre-image it was
    /// tested on, and the guard must hold on it: a host that ignored the guard fails loudly here.
    pub(super) fn outcome_value(
        outcome: RowWriteOutcome,
        operation: PersistOperation,
        entity_type: &str,
        entity_id: &str,
        guard: Option<&RowPredicate>,
        code: &mut Option<ServerEffectCode>,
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
            (RowWriteOutcome::Created { row }, PersistOperation::Create | PersistOperation::Upsert)
            | (RowWriteOutcome::Updated { row, .. }, PersistOperation::Update | PersistOperation::Upsert) => Ok(row),
            (RowWriteOutcome::DuplicateId, _) => {
                *code = Some(ServerEffectCode::DuplicateId);
                Err(format!("{entity_type} {entity_id} already exists"))
            }
            (RowWriteOutcome::Deleted { .. }, PersistOperation::Delete) => Ok(Value::Null),
            (RowWriteOutcome::NotFound, _) => {
                *code = Some(ServerEffectCode::NotFound);
                Err(format!("{entity_type} {entity_id} not found"))
            }
            (RowWriteOutcome::Refused, _) => {
                *code = Some(ServerEffectCode::Denied);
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
        policy: Option<&Value>,
        ctx: &BindingContext,
        declared_required: &[String],
    ) -> Result<Option<RowPredicate>, ()> {
        // The pushed predicate reads what the read-then-write path reads (EXEC-FIELD-1).
        let ctx = &*crate::entity_access::write_context(operation, ctx);
        match policy {
            None => Ok(None),
            Some(policy) => compile_predicate(policy, ctx, PredicateRole::Filter, &|f| {
                f == "id" || declared_required.iter().any(|r| r == f)
            })
            .map(Some)
            .map_err(|_| ()),
        }
    }

    /// One `persist` the store may run as a conditional write: `None` = take the read-then-write path.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn pushed_write(
        &self,
        persistence: &dyn PersistenceHandler,
        operation: PersistOperation,
        entity_type: &str,
        entity_id: &str,
        data: &Value,
        policy: Option<&Value>,
        declared_required: &[String],
        row_where: Option<&RowPredicate>,
        ctx: &BindingContext,
        code: &mut Option<ServerEffectCode>,
    ) -> Option<Result<Value, String>> {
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
                    Err(e) => return Some(Err(e)),
                };
            if rejected_by_where {
                outcome = RowWriteOutcome::NotFound;
            }
        }
        Some(Self::outcome_value(
            outcome,
            operation,
            entity_type,
            entity_id,
            guard.as_ref(),
            code,
        ))
    }

    /// The string id an incoming row names, when it names one.
    /// A `before: true` persist's outcome: `{ data, before }`, `data` the row written (a delete's `{ id, deleted }`) and
    /// `before` the row as it was, absent when there was none.
    pub(super) fn with_before(operation: PersistOperation, value: Value, prior: Option<(String, Value)>, id: Option<&str>, ctx: &BindingContext) -> Value {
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

    pub(super) fn row_id_of(data: &Value) -> Option<&str> {
        data.as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    /// A `persist create` that is not pushed down: a row naming a taken id fails `duplicate-id` (EXEC-STEP-8);
    /// a row naming none is minted an id by the store.
    pub(super) fn create_row(
        &self,
        persistence: &dyn PersistenceHandler,
        entity_type: &str,
        data: &Value,
        code: &mut Option<ServerEffectCode>,
    ) -> Result<Value, String> {
        if let Some(id) = Self::row_id_of(data) {
            let op = RowWriteOp::Create {
                entity_type: entity_type.to_string(),
                data: data.clone(),
            };
            if let Some(written) = persistence.write_where(&op) {
                return written.and_then(|outcome| {
                    Self::outcome_value(
                        outcome,
                        PersistOperation::Create,
                        entity_type,
                        id,
                        None,
                        code,
                    )
                });
            }
            if persistence.find(entity_type, id)?.is_some() {
                *code = Some(ServerEffectCode::DuplicateId);
                return Err(format!("{entity_type} {id} already exists"));
            }
        }
        persistence.create(entity_type, data)
    }

    /// A `persist upsert` that is not pushed as part of a run: the `@update` directive (when declared) is
    /// tested on the row it replaces, then the store creates or replaces the row by id (EXEC-STEP-8).
    pub(super) fn upsert_row(
        &self,
        persistence: &dyn PersistenceHandler,
        entity_type: &str,
        data: &Value,
        ctx: &BindingContext,
        code: &mut Option<ServerEffectCode>,
    ) -> Result<Value, String> {
        let Some(id) = Self::row_id_of(data) else {
            *code = Some(ServerEffectCode::NoRowKey);
            return Err(format!("persist upsert {entity_type}: the row names no id"));
        };
        let table = self.access_table();
        let policies = table.get(entity_type);
        let existing = if policies.is_some_and(|p| p.update.is_some() || !p.field_updates.is_empty()) {
            persistence.find(entity_type, id)?
        } else {
            None
        };
        if let (Some(existing), Some(policies)) = (&existing, policies) {
            let mut replacement = data.as_object().cloned().unwrap_or_default();
            for (name, _) in &policies.field_updates {
                replacement.entry(name.clone().into()).or_insert(Value::Null);
            }
            check_update_write(
                policies,
                existing,
                &Value::object(replacement),
                ctx.step_role().program_step,
                WriteMode::Apply,
                ctx,
                entity_type,
            )
            .map_err(|denied| Self::refused(denied, code))?;
        }
        let op = RowWriteOp::Upsert {
            entity_type: entity_type.to_string(),
            data: data.clone(),
        };
        if let Some(written) = persistence.write_where(&op) {
            return written.and_then(|outcome| {
                Self::outcome_value(outcome, PersistOperation::Upsert, entity_type, id, None, code)
            });
        }
        let existing = match existing {
            Some(row) => Some(row),
            None => persistence.find(entity_type, id)?,
        };
        let Some(existing) = existing else {
            return persistence.create(entity_type, data);
        };
        let mut row = data.as_object().cloned().unwrap_or_default();
        if let Some(created_at) = existing.as_object().and_then(|o| o.get("createdAt")) {
            row.insert("createdAt".into(), created_at.clone());
        }
        persistence.delete(entity_type, id)?;
        persistence.create(entity_type, &Value::object(row))
    }

    /// A `persist read`: the row, once the read gate (`@read server`, `@read`) lets this step see it. A row the entity's
    /// `@read` hides is refused `denied`, as the fetch that returns no row for it.
    pub(super) fn read_row(
        &self,
        persistence: &dyn PersistenceHandler,
        policies: Option<&EntityAccessPolicies>,
        entity_type: &str,
        entity_id: &str,
        ctx: &BindingContext,
        code: &mut Option<ServerEffectCode>,
    ) -> Result<Value, String> {
        let scope = read_gate(policies, entity_type, ReadSite::of(ctx));
        if let ReadScope::Refused(message) = &scope {
            *code = Some(ServerEffectCode::Denied);
            return Err(message.clone());
        }
        let mut rows = vec![persistence.read(entity_type, entity_id)?];
        crate::entity_access::apply_read_access(&mut rows, scope.policy(), None, ctx, entity_type);
        rows.pop().ok_or_else(|| {
            *code = Some(ServerEffectCode::Denied);
            format!("@Read denied: the declared `@read` of `{entity_type}` hides this row")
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
    ) -> EffectResult {
        if let Some(persistence) = &self.persistence {
            let table = self.access_table();
            let policies = table.get(entity_type);
            let directives = policies.map_or_else(Vec::new, |policies| crate::entity_access::directives_of(policies, operation));
            let bound = match persistence.bind_held(&directives, ctx) {
                Ok(bound) => bound,
                Err(message) => return EffectResult::failed(effect, &message),
            };
            let ctx = &*bound;
            let planned = if operation == PersistOperation::Read {
                Planned { data: resolved_data.clone(), derived_row: None }
            } else {
                match self.plan_run_write(
                    persistence.as_ref(),
                    policies,
                    operation,
                    entity_type,
                    resolved_data,
                    id,
                    ctx,
                    &mut RunRows::new(),
                ) {
                    Ok(planned) => planned,
                    Err((message, code)) => {
                        self.log_store_failure("Persist", entity_type, &message);
                        let failed = EffectResult::failed(effect, &message);
                        return match code {
                            Some(code) => failed.with_code(code),
                            None => failed,
                        };
                    }
                }
            };
            let resolved_data = &planned.data;
            let policy = Self::guard_directive(policies, operation);
            let wants_before = matches!(effect, Effect::Persist { before: true, .. });
            let before_key = match (wants_before, operation) {
                (false, _) => None,
                (true, PersistOperation::Update) => self.resolve_update_id(id, resolved_data, ctx).ok(),
                (true, PersistOperation::Delete) => self.resolve_id(id, ctx).ok(),
                (true, PersistOperation::Upsert) => Self::row_id_of(resolved_data).map(str::to_string),
                (true, _) => None,
            };
            let prior = before_key
                .filter(|key| !key.is_empty())
                .and_then(|key| persistence.read(entity_type, &key).ok().map(|row| (key, row)));

            let mut code: Option<ServerEffectCode> = None;
            let declared_required: &[String] = match policies {
                Some(policies) => &policies.required_fields,
                None => &[],
            };
            let row_where = match Self::row_where(&effect, ctx, declared_required) {
                Ok(row_where) => row_where,
                Err(message) => return EffectResult::failed(effect, &message),
            };
            let result = match operation {
                PersistOperation::Create => self.create_row(persistence.as_ref(), entity_type, resolved_data, &mut code),
                PersistOperation::Upsert => {
                    self.upsert_row(persistence.as_ref(), entity_type, resolved_data, ctx, &mut code)
                }
                PersistOperation::Read => match self.resolve_update_id(id, resolved_data, ctx) {
                    Err(e) => {
                        code = Some(ServerEffectCode::NoRowKey);
                        Err(e)
                    }
                    Ok(entity_id) => self.read_row(persistence.as_ref(), policies, entity_type, &entity_id, ctx, &mut code),
                },
                PersistOperation::Update => match self.resolve_update_id(id, resolved_data, ctx) {
                    Err(e) => {
                        code = Some(ServerEffectCode::NoRowKey);
                        Err(e)
                    }
                    Ok(entity_id) => match if Self::names_ruled_field(policies, resolved_data) {
                        None
                    } else {
                        self.pushed_write(
                            persistence.as_ref(),
                            operation,
                            entity_type,
                            &entity_id,
                            resolved_data,
                            policy,
                            declared_required,
                            row_where.as_ref(),
                            ctx,
                            &mut code,
                        )
                    } {
                        Some(pushed) => pushed,
                        None => Self::existing_row(
                            persistence.as_ref(),
                            entity_type,
                            &entity_id,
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
                        code = Some(ServerEffectCode::NoRowKey);
                        Err(e)
                    }
                    Ok(entity_id) if entity_id.is_empty() => {
                        code = Some(ServerEffectCode::NoRowKey);
                        Err(NO_ROW_KEY.to_string())
                    }
                    Ok(entity_id) => match self.pushed_write(
                        persistence.as_ref(),
                        operation,
                        entity_type,
                        &entity_id,
                        resolved_data,
                        policy,
                        declared_required,
                        row_where.as_ref(),
                        ctx,
                        &mut code,
                    ) {
                        Some(pushed) => pushed,
                        None => Self::existing_row(
                            persistence.as_ref(),
                            entity_type,
                            &entity_id,
                            &mut code,
                        )
                        .and_then(|existing| Self::where_holds(row_where.as_ref(), existing, entity_type, &entity_id, &mut code))
                        .and_then(|existing| {
                            Self::plan_on_row(policies, operation, entity_type, resolved_data, &existing, ctx).map_err(
                                |(message, refused)| {
                                    code = refused;
                                    message
                                },
                            )?;
                            persistence
                                .delete(entity_type, &entity_id)
                                .map(|()| Value::Null)
                        }),
                    },
                },
            };

            match result {
                Ok(value) => {
                    info!(entity_type = entity_type, operation = ?operation, "Persist effect executed");
                    let value = if wants_before { Self::with_before(operation, value, prior, id, ctx) } else { value };
                    EffectResult::executed_with_value(effect, value)
                }
                Err(e) => {
                    self.log_store_failure("Persist", entity_type, &e);
                    let failed = EffectResult::failed(effect, &e);
                    match code {
                        Some(code) => failed.with_code(code),
                        None => failed,
                    }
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

    #[test]
    fn control_a_persist_on_a_host_with_a_persistence_handler_still_succeeds() {
        let executor = EffectExecutor::server().with_persistence(Arc::new(InMemoryPersistence::new()));
        let result = executor.execute(&create_note(), &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
    }
}

