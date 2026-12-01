//! One persist: its scope, policy and derived fields, guards, and the create, update and upsert writes.

use super::*;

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
            EffectResult::noop(effect, "no persistence handler configured")
        }
    }

    /// The `where: (fn row body)` guard of a single persist as a predicate over the row: the lambda's parameter
    /// names the row, so `@row.f` reads field `f` (compiled by the one `compile_predicate`).
    pub(super) fn row_where(effect: &Effect, ctx: &BindingContext, declared_required: &[String]) -> Result<Option<RowPredicate>, String> {
        let Effect::Persist { guard: Some(guard), .. } = effect else {
            return Ok(None);
        };
        let lambda = guard.as_array().filter(|items| items.len() == 3 && items[0].as_str() == Some("fn"));
        let (param, body) = match lambda {
            Some(items) => match (&items[1], &items[2]) {
                (Value::String(param), body) => (param.to_string(), body),
                (Value::Array(params), body) if params.len() == 1 && params[0].as_str().is_some() => {
                    (params[0].as_str().unwrap_or_default().to_string(), body)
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

    /// The access directive, required columns and `@intrinsic` fields that govern one persist.
    pub(super) fn persist_scope(&self, entity_type: &str, operation: PersistOperation) -> PersistScope {
        let Some(table) = self.entity_policies.as_ref() else {
            return PersistScope::default();
        };
        let table = table.read();
        let Some(policies) = table.get(entity_type) else {
            return PersistScope::default();
        };
        PersistScope {
            policy: match operation {
                PersistOperation::Create if SeedWriteScope::active() => None,
                PersistOperation::Create | PersistOperation::Upsert => policies.create.clone(),
                PersistOperation::Update => policies.update.clone(),
                PersistOperation::Delete => policies.delete.clone(),
                PersistOperation::Read => None,
            },
            required_fields: policies.required_create_fields.clone(),
            declared_required: policies.required_fields.clone(),
            intrinsic: policies.intrinsic_fields.clone(),
            derived: policies.derived_fields.clone(),
            field_updates: policies.field_updates.clone(),
            create_server: match operation {
                PersistOperation::Create | PersistOperation::Upsert if !SeedWriteScope::active() => policies.create_server.clone(),
                _ => None,
            },
            defaults: match operation {
                PersistOperation::Create => policies.declared_defaults.clone(),
                _ => Vec::new(),
            },
            stamps: match operation {
                PersistOperation::Create => policies.stamps.iter().filter(|(name, _)| policies.now_defaults.iter().all(|(now, _)| now != name)).cloned().collect(),
                PersistOperation::Upsert => policies.stamps.clone(),
                PersistOperation::Update => policies.stamps.iter().filter(|(name, _)| name == "updatedAt").cloned().collect(),
                _ => Vec::new(),
            },
            now_defaults: match operation {
                PersistOperation::Create => policies.now_defaults.clone(),
                _ => Vec::new(),
            },
            open_to_anyone: match operation {
                PersistOperation::Create => policies.create_anyone,
                PersistOperation::Upsert => policies.create_anyone && policies.update_anyone,
                PersistOperation::Update => policies.update_anyone,
                PersistOperation::Delete => policies.delete_anyone,
                PersistOperation::Read => true,
            },
            declared: true,
        }
    }

    /// `data` with each of `stamps` it does not carry (absent or `null`) set to `now` in its declared shape.
    pub(super) fn with_stamps(data: Value, stamps: &[(String, crate::entity_access::StampShape)], now_ms: f64) -> Value {
        match data {
            Value::Object(mut fields) if !stamps.is_empty() => {
                for (name, shape) in stamps {
                    if fields.get(name.as_str()).is_none_or(Value::is_null) {
                        fields.insert(name.clone().into(), shape.value(now_ms));
                    }
                }
                Value::Object(fields)
            }
            other => other,
        }
    }

    /// EXEC-FIELD-4, before any other check of a write: the anonymous viewer's own step is refused a write no
    /// `@<op> anyone` opens. The declared seed writer is the program seeding, as a program-session step is the program.
    pub(super) fn check_anonymous(
        operation: PersistOperation,
        scope: &PersistScope,
        ctx: &BindingContext,
        entity_type: &str,
        code: &mut Option<ServerEffectCode>,
    ) -> Result<(), String> {
        crate::entity_access::check_anonymous_write(
            operation,
            scope.open_to_anyone,
            scope.declared && crate::entity_access::keeps_roster(&ctx.user),
            ProgramStepScope::active() || SeedWriteScope::active(),
            crate::kernel::RunIdentity::stepping_unbound(),
            entity_type,
        )
        .map_err(|denied| Self::refused(denied, code))
    }

    /// `data` with each of `defaults` it does not carry (absent or `null`) set to its declared value.
    pub(super) fn with_declared_defaults(data: Value, defaults: &[(String, Value)]) -> Value {
        match data {
            Value::Object(mut fields) if !defaults.is_empty() => {
                for (name, value) in defaults {
                    if fields.get(name.as_str()).is_none_or(Value::is_null) {
                        fields.insert(name.clone().into(), value.clone());
                    }
                }
                Value::Object(fields)
            }
            other => other,
        }
    }

    /// `data` with the entity's `@derived` fields computed from the row being written, so the policies, the
    /// required-column check and the store all see them. A create or upsert computes from the incoming row; an
    /// update computes from the row as it stands with the patch laid over it and adds the derived values to the
    /// patch. The row as it stands is the batch's own earlier write when `view` holds one, else the stored row, so
    /// a create followed by an update in one run recomputes from the created row. An expression that fails is a
    /// named failure: nothing is written.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn with_derived(
        &self,
        persistence: &dyn PersistenceHandler,
        operation: PersistOperation,
        entity_type: &str,
        data: Value,
        id: Option<&str>,
        scope: &PersistScope,
        ctx: &BindingContext,
        view: &mut RunRows,
    ) -> Result<Value, DerivedFault> {
        if scope.derived.is_empty() {
            return Ok(data);
        }
        match operation {
            PersistOperation::Create | PersistOperation::Upsert => {
                let computed = apply_derived(&scope.derived, &data, ctx, operation, entity_type)
                    .map_err(|f| DerivedFault::Failed(f.0))?;
                if let Some(row_id) = Self::row_id_of(&computed) {
                    view.insert((entity_type.to_string(), row_id.to_string()), Some(computed.clone()));
                }
                Ok(computed)
            }
            PersistOperation::Update => {
                let Ok(entity_id) = self.resolve_update_id(id, &data, ctx) else {
                    return Ok(data);
                };
                let key = (entity_type.to_string(), entity_id);
                let existing = match view.get(&key) {
                    Some(row) => row.clone(),
                    None => persistence.find(entity_type, &key.1).map_err(DerivedFault::Store)?,
                };
                let Some(existing) = existing else {
                    return Ok(data);
                };
                let mut merged = existing.as_object().cloned().unwrap_or_default();
                for (field, value) in data.as_object().cloned().unwrap_or_default() {
                    merged.insert(field, value);
                }
                let computed = apply_derived(&scope.derived, &Value::object(merged), ctx, operation, entity_type)
                    .map_err(|f| DerivedFault::Failed(f.0))?;
                let mut patch = data.as_object().cloned().unwrap_or_default();
                for (name, _) in &scope.derived {
                    if let Some(value) = computed.as_object().and_then(|o| o.get(name)) {
                        patch.insert(name.clone().into(), value.clone());
                    }
                }
                view.insert(key, Some(computed));
                Ok(Value::object(patch))
            }
            PersistOperation::Delete => {
                if let Ok(entity_id) = self.resolve_id(id, ctx) {
                    if !entity_id.is_empty() {
                        view.insert((entity_type.to_string(), entity_id), None);
                    }
                }
                Ok(data)
            }
            PersistOperation::Read => Ok(data),
        }
    }

    /// `@intrinsic` fields are the trait's frame, never a column: a write leaves them out.
    pub(super) fn without_intrinsic(resolved_data: &Value, intrinsic: &[String]) -> Value {
        match resolved_data {
            Value::Object(fields) if fields.keys().any(|k| intrinsic.contains(k)) => Value::Object(
                fields
                    .iter()
                    .filter(|(k, _)| !intrinsic.contains(k))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// The checks of a `persist create` that read only the incoming data: required columns, then the
    /// `@create` directive.
    pub(super) fn check_create(
        entity_type: &str,
        data: &Value,
        scope: &PersistScope,
        ctx: &BindingContext,
        code: &mut Option<ServerEffectCode>,
    ) -> Result<(), String> {
        let missing = missing_required_fields(&scope.required_fields, data);
        if !missing.is_empty() {
            return Err(format!(
                "persist create {entity_type}: required field(s) {} missing",
                missing.join(", ")
            ));
        }
        let rule = crate::entity_access::create_rule(
            scope.create_server.as_deref(),
            scope.policy.is_some(),
            ProgramStepScope::active(),
            entity_type,
        )
        .map_err(|denied| Self::refused(denied, code))?;
        if rule == crate::entity_access::CreateRule::Allowed {
            return Ok(());
        }
        check_mutation_access(
            PersistOperation::Create,
            data,
            scope.policy.as_ref(),
            ctx,
            entity_type,
        )
        .map_err(|denied| Self::refused(denied, code))
    }

    /// Whether `patch` names a field that carries its own `@update`: such a write reads the row first, so the
    /// fields it changes are known, and is never pushed to the store as a guarded write.
    pub(super) fn names_ruled_field(scope: &PersistScope, patch: &Value) -> bool {
        patch
            .as_object()
            .is_some_and(|fields| scope.field_updates.iter().any(|(name, _)| fields.contains_key(name.as_str())))
    }

    /// The checks of a persist update on the row as it stands: the entity's `@update` (not asked of a program-session
    /// step that changes only `server` fields), then the `@update` of each field the write changes.
    pub(super) fn check_update(
        existing: &Value,
        patch: &Value,
        scope: &PersistScope,
        ctx: &BindingContext,
        entity_type: &str,
        code: &mut Option<ServerEffectCode>,
    ) -> Result<(), String> {
        let program_step = ProgramStepScope::active();
        let changed = changed_fields(existing, patch);
        // A program step that changes nothing, or only `server` fields, leaves no viewer-guarded field for `@update` to protect.
        let server_only = program_step && (changed.is_empty() || changes_only_server_fields(&changed, &scope.field_updates));
        tracing::debug!(entity_type, program_step, server_only, ?changed, user = ?ctx.resolve("user.id"), "persist update access");
        if scope.policy.is_some() && !server_only {
            check_mutation_access(PersistOperation::Update, existing, scope.policy.as_ref(), ctx, entity_type)
                .map_err(|denied| Self::refused(denied, code))?;
        }
        check_field_updates(existing, &changed, &scope.field_updates, program_step, ctx, entity_type)
            .map_err(|denied| Self::refused(denied, code))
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
        policy: Option<&Value>,
        ctx: &BindingContext,
        declared_required: &[String],
    ) -> Result<Option<RowPredicate>, ()> {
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
        let policy_guard = Self::write_guard(policy, ctx, declared_required).ok()?;
        let has_policy_guard = policy_guard.is_some();
        let guard = match (policy_guard, row_where) {
            (None, None) => None,
            (Some(g), None) => Some(g),
            (None, Some(w)) => Some(w.clone()),
            (Some(g), Some(w)) => Some(RowPredicate::All { of: vec![g, w.clone()] }),
        };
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
        let scope = self.persist_scope(entity_type, PersistOperation::Update);
        let existing = if scope.policy.is_some() || !scope.field_updates.is_empty() {
            persistence.find(entity_type, id)?
        } else {
            None
        };
        if let Some(existing) = &existing {
            let mut replacement = data.as_object().cloned().unwrap_or_default();
            for (name, _) in &scope.field_updates {
                replacement.entry(name.clone().into()).or_insert(Value::Null);
            }
            Self::check_update(existing, &Value::object(replacement), &scope, ctx, entity_type, code)?;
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
            let scope = self.persist_scope(entity_type, operation);
            let mut refused = None;
            if let Err(denial) = Self::check_anonymous(operation, &scope, ctx, entity_type, &mut refused) {
                self.log_store_failure("Persist", entity_type, &denial);
                return EffectResult::failed(effect, &denial).with_code(ServerEffectCode::Denied);
            }
            let data = Self::with_declared_defaults(Self::with_stamps(Self::with_stamps(Self::without_intrinsic(resolved_data, &scope.intrinsic), &scope.stamps, ctx.now_millis()), &scope.now_defaults, ctx.now_millis()), &scope.defaults);
            let data = match self.with_derived(
                persistence.as_ref(),
                operation,
                entity_type,
                data,
                id,
                &scope,
                ctx,
                &mut RunRows::new(),
            ) {
                Ok(data) => data,
                Err(DerivedFault::Failed(message)) => {
                    error!(entity_type = entity_type, error = %message, "Persist effect failed");
                    return EffectResult::failed(effect, &message).with_code(ServerEffectCode::DerivedFailed);
                }
                Err(DerivedFault::Store(message)) => {
                    self.log_store_failure("Persist", entity_type, &message);
                    return EffectResult::failed(effect, &message);
                }
            };
            let resolved_data = &data;
            let policy = scope.policy.as_ref();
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
            let row_where = match Self::row_where(&effect, ctx, &scope.declared_required) {
                Ok(row_where) => row_where,
                Err(message) => return EffectResult::failed(effect, &message),
            };
            let result = match operation {
                PersistOperation::Create => {
                    match Self::check_create(entity_type, resolved_data, &scope, ctx, &mut code) {
                        Err(denial) => Err(denial),
                        Ok(()) => self.create_row(
                            persistence.as_ref(),
                            entity_type,
                            resolved_data,
                            &mut code,
                        ),
                    }
                }
                PersistOperation::Upsert => {
                    match Self::check_create(entity_type, resolved_data, &scope, ctx, &mut code) {
                        Err(denial) => Err(denial),
                        Ok(()) => self.upsert_row(
                            persistence.as_ref(),
                            entity_type,
                            resolved_data,
                            ctx,
                            &mut code,
                        ),
                    }
                }
                PersistOperation::Read => match self.resolve_id(id, ctx) {
                    Err(e) => Err(e),
                    Ok(entity_id) => persistence.read(entity_type, entity_id.as_str()),
                },
                PersistOperation::Update => match self.resolve_update_id(id, resolved_data, ctx) {
                    Err(e) => {
                        code = Some(ServerEffectCode::NoRowKey);
                        Err(e)
                    }
                    Ok(entity_id) => match if Self::names_ruled_field(&scope, resolved_data) {
                        None
                    } else {
                        self.pushed_write(
                            persistence.as_ref(),
                            operation,
                            entity_type,
                            &entity_id,
                            resolved_data,
                            policy,
                            &scope.declared_required,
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
                            Self::check_update(&existing, resolved_data, &scope, ctx, entity_type, &mut code)?;
                            persistence.update(entity_type, &entity_id, resolved_data)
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
                        &scope.declared_required,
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
                            if policy.is_some() {
                                check_mutation_access(
                                    operation,
                                    &existing,
                                    policy,
                                    ctx,
                                    entity_type,
                                )
                                .map_err(|denied| Self::refused(denied, &mut code))?;
                            }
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
            EffectResult::noop(effect, "no persistence handler configured")
        }
    }
}

thread_local! {
    static SEED_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The step of a guest's declared seed writer (`program/open { seed }`): while it is entered on this thread a
/// `persist create` carries no `@create` policy. Nested scopes restore the outer one.
pub struct SeedWriteScope(bool);

impl SeedWriteScope {
    pub fn enter(seed_writer: bool) -> Self {
        Self(SEED_WRITE.with(|scope| scope.replace(seed_writer)))
    }

    pub(super) fn active() -> bool {
        SEED_WRITE.with(std::cell::Cell::get)
    }
}

thread_local! {
    static PROGRAM_STEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A step the program session runs, on no viewer's behalf (EXEC-IDENTITY-1, EXEC-FIELD-1): while it is entered on
/// this thread a persist update may change a `server` field, and an update that changes only `server` fields is
/// not tested against the entity's `@update`. Nested scopes restore the outer one.
pub struct ProgramStepScope(bool);

impl ProgramStepScope {
    pub fn enter() -> Self {
        Self::of(true)
    }

    /// The scope of a step whose own kernel says whether it is the program acting: a guest's step is never its opener's.
    pub(crate) fn of(program: bool) -> Self {
        Self(PROGRAM_STEP.with(|scope| scope.replace(program)))
    }

    pub(crate) fn active() -> bool {
        PROGRAM_STEP.with(std::cell::Cell::get)
    }
}

impl Drop for ProgramStepScope {
    fn drop(&mut self) {
        PROGRAM_STEP.with(|scope| scope.set(self.0));
    }
}

impl Drop for SeedWriteScope {
    fn drop(&mut self) {
        SEED_WRITE.with(|scope| scope.set(self.0));
    }
}
