//! Runs of persists and batches: preparing the pushed write, finishing it, and flushing.

use super::*;

impl EffectExecutor {
    /// Decide how one evaluated persist is sent to the store: as a conditional write (`Push`), refused here
    /// before any I/O (`Refused`, the failed result), or through the read-then-write path (`Legacy`).
    pub(super) fn prepare_push(&self, push: PushArgs<'_>, ctx: &BindingContext, view: &mut RunRows) -> PersistPrep {
        let PushArgs { operation, entity_type, resolved_data, id, effect } = push;
        let legacy = |reason: &str| {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_FETCH, entity = %entity_type, operation = ?operation, reason, "kernel.write.per-op");
            PersistPrep::Legacy
        };
        let Some(persistence) = self.persistence.as_ref() else {
            return PersistPrep::Legacy;
        };
        let table = self.access_table();
        let policies = table.get(entity_type);
        let directives = policies.map_or_else(Vec::new, |policies| crate::entity_access::directives_of(policies, operation));
        let bound = persistence.bind_held(&directives, ctx);
        let ctx = &*bound;
        let refuse =|effect: Effect, e: String, code: Option<ServerEffectCode>| {
            let failed = EffectResult::failed(effect, &e);
            PersistPrep::Refused(Box::new(match code {
                Some(code) => failed.with_code(code),
                None => failed,
            }))
        };
        if operation == PersistOperation::Read {
            return legacy("read");
        }
        let plan = PlanArgs { persistence: persistence.as_ref(), policies, operation, entity_type, data: resolved_data, id };
        let data = match self.plan_run_write(plan, ctx, view) {
            Ok(planned) => planned.data,
            Err((message, code)) => return refuse(effect, message, code),
        };
        // Only the per-op path answers `{ data, before }`. Planned first, so the run's later writes see this one.
        if matches!(effect, Effect::Persist { before: true, .. }) {
            return legacy("before");
        }
        let declared_required: &[String] = match policies {
            Some(policies) => &policies.required_fields,
            None => &[],
        };
        let guard_policy = Self::guard_directive(policies, operation);
        let data = Self::with_text_row_id(&data);
        let (op, row_id, guard) = match operation {
            PersistOperation::Read => return legacy("read"),
            PersistOperation::Create | PersistOperation::Upsert => {
                let Some(row_id) = Self::row_key(operation, None, &data) else {
                    return legacy("create-without-id");
                };
                if operation == PersistOperation::Upsert
                    && policies.is_some_and(|p| p.update.is_some() || !p.field_updates.is_empty())
                {
                    return legacy("upsert-with-update-rules");
                }
                let op = if operation == PersistOperation::Create {
                    RowWriteOp::Create {
                        entity_type: entity_type.to_string(),
                        data: data.clone(),
                    }
                } else {
                    RowWriteOp::Upsert {
                        entity_type: entity_type.to_string(),
                        data: data.clone(),
                    }
                };
                (op, row_id, None)
            }
            PersistOperation::Update | PersistOperation::Delete => {
                let row_id = if operation == PersistOperation::Update {
                    self.resolve_update_id(id, &data, ctx)
                } else {
                    self.resolve_id(id, ctx).and_then(|row_id| {
                        if row_id.is_empty() {
                            Err(NO_ROW_KEY.to_string())
                        } else {
                            Ok(row_id)
                        }
                    })
                };
                let row_id = match row_id {
                    Ok(row_id) => row_id,
                    Err(e) => return refuse(effect, e, Some(ServerEffectCode::NoRowKey)),
                };
                if operation == PersistOperation::Update && Self::names_ruled_field(policies, &data) {
                    return legacy("ruled-field");
                }
                let Ok(guard) = Self::write_guard(operation, guard_policy, ctx, declared_required) else {
                    return legacy("guard-not-expressible");
                };
                let op = if operation == PersistOperation::Update {
                    RowWriteOp::Update {
                        entity_type: entity_type.to_string(),
                        id: row_id.clone(),
                        data: data.clone(),
                        guard: guard.clone(),
                    }
                } else {
                    RowWriteOp::Delete {
                        entity_type: entity_type.to_string(),
                        id: row_id.clone(),
                        guard: guard.clone(),
                    }
                };
                (op, row_id, guard)
            }
        };
        PersistPrep::Push(Box::new(PreparedWrite {
            effect,
            operation,
            entity_type: entity_type.to_string(),
            id: id.map(str::to_string),
            resolved_data: resolved_data.clone(),
            row_id,
            op,
            guard,
        }))
    }

    /// The persist result of the outcome the store answered for a prepared write.
    pub(super) fn finish_push(prepared: &PreparedWrite, outcome: RowWriteOutcome) -> EffectResult {
        let mut code: Option<ServerEffectCode> = None;
        let applied = Self::applied(&outcome);
        match Self::outcome_value(
            outcome,
            prepared.operation,
            &prepared.entity_type,
            &prepared.row_id,
            prepared.guard.as_ref(),
            &mut code,
        ) {
            Ok(value) => {
                info!(entity_type = %prepared.entity_type, operation = ?prepared.operation, "Persist effect executed");
                EffectResult::executed_with_value(prepared.effect.clone(), value)
            }
            Err(e) => {
                let written = if applied { Written::Row(prepared.row_id.clone()) } else { Written::Nothing };
                let entry = Self::unrestored_entry(&prepared.entity_type, written);
                let e = Self::with_unrestored(e, entry.into_iter().collect());
                error!(entity_type = %prepared.entity_type, error = %e, "Persist effect failed");
                let failed = EffectResult::failed(prepared.effect.clone(), &e);
                match code {
                    Some(code) => failed.with_code(code),
                    None => failed,
                }
            }
        }
    }

    /// Run consecutive top-level `persist` effects of one transition as a write run. Plain persists the
    /// store can run as conditional writes go out as ONE `stop` batch; a persist refused here before any I/O,
    /// or one the store cannot push, takes its own path in place. A persist failure is a handled outcome (EXEC-STEP-7),
    /// so after a failure the rest of the run is sent again as a new request: the effects run exactly as they
    /// would one at a time. Results come back in effect order.
    pub fn execute_persist_run(
        &self,
        effects: &[Effect],
        ctx: &BindingContext,
    ) -> Vec<EffectResult> {
        match &ctx.step_role().ledger {
            Some(step) => self.in_step(step.as_ref()).persist_run(effects, ctx),
            None => self.persist_run(effects, ctx),
        }
    }

    fn persist_run(&self, effects: &[Effect], ctx: &BindingContext) -> Vec<EffectResult> {
        if self.environment.is_client() || self.persistence.is_none() {
            return effects.iter().map(|e| self.run_effect(e, ctx)).collect();
        }
        let mut out: Vec<Option<EffectResult>> = vec![None; effects.len()];
        let mut pending: Vec<(usize, PreparedWrite)> = Vec::new();
        let mut run_rows = RunRows::new();
        for (k, effect) in effects.iter().enumerate() {
            let Effect::Persist {
                operation,
                entity_type,
                data,
                id,
                ..
            } = effect
            else {
                self.flush_writes(&mut pending, &mut out, ctx, &mut run_rows);
                out[k] = Some(self.run_effect(effect, ctx));
                continue;
            };
            let mut result_effect = effect.clone();
            if let Effect::Persist { emit, .. } = &mut result_effect {
                *emit = None;
            }
            let resolved = match self.resolve_persist_data(data, ctx) {
                Ok(resolved) => resolved,
                Err(message) => {
                    self.log_store_failure("Persist", entity_type, &message);
                    out[k] = Some(EffectResult::failed(result_effect, &message));
                    continue;
                }
            };
            let row = Self::row_key(*operation, self.resolve_id(id.as_deref(), ctx).ok().as_deref(), &resolved)
                .map(|key| (entity_type.to_string(), key));
            // A plan over a row with a write still pending waits for that write's outcome.
            if let Some(row) = &row {
                if run_rows.contains_key(row) && pending.iter().any(|(_, p)| p.entity_type == row.0 && p.row_id == row.1) {
                    self.flush_writes(&mut pending, &mut out, ctx, &mut run_rows);
                }
            }
            let push = PushArgs {
                operation: *operation,
                entity_type,
                resolved_data: &resolved,
                id: id.as_deref(),
                effect: result_effect.clone(),
            };
            match self.prepare_push(push, ctx, &mut run_rows) {
                PersistPrep::Push(prepared) => pending.push((k, *prepared)),
                PersistPrep::Refused(result) => out[k] = Some(*result),
                PersistPrep::Legacy => {
                    self.flush_writes(&mut pending, &mut out, ctx, &mut run_rows);
                    let result = self.persist_resolved(
                        *operation,
                        entity_type,
                        &resolved,
                        id.as_deref(),
                        ctx,
                        result_effect,
                    );
                    if let (true, Some(row)) = (result.is_failed(), &row) {
                        run_rows.remove(row);
                    }
                    out[k] = Some(result);
                }
            }
        }
        self.flush_writes(&mut pending, &mut out, ctx, &mut run_rows);
        out.into_iter()
            .zip(effects)
            .map(|(result, effect)| {
                result.unwrap_or_else(|| {
                    EffectResult::failed(effect.clone(), "the persist was never run")
                })
            })
            .collect()
    }

    /// Send the pending prepared writes; see [`Self::execute_persist_run`].
    pub(super) fn flush_writes(
        &self,
        pending: &mut Vec<(usize, PreparedWrite)>,
        out: &mut [Option<EffectResult>],
        ctx: &BindingContext,
        view: &mut RunRows,
    ) {
        let Some(persistence) = &self.persistence else {
            return;
        };
        let sent: Vec<(usize, (String, String))> =
            pending.iter().map(|(k, p)| (*k, (p.entity_type.clone(), p.row_id.clone()))).collect();
        while !pending.is_empty() {
            let batch = RowWriteBatch {
                ops: pending.iter().map(|(_, p)| p.op.clone()).collect(),
                on_failure: RowWriteFailureMode::Stop,
            };
            match persistence.write_batch(&batch) {
                None => {
                    for (k, p) in pending.drain(..) {
                        out[k] = Some(self.persist_resolved(
                            p.operation,
                            &p.entity_type,
                            &p.resolved_data,
                            p.id.as_deref(),
                            ctx,
                            p.effect.clone(),
                        ));
                    }
                }
                Some(Err(e)) => {
                    for (k, p) in pending.drain(..) {
                        self.log_store_failure("Persist", &p.entity_type, &e);
                        out[k] = Some(EffectResult::failed(p.effect, &e));
                    }
                }
                Some(Ok(outcomes)) if outcomes.is_empty() => {
                    for (k, p) in pending.drain(..) {
                        let e = "the host answered a write run with no outcome";
                        out[k] = Some(EffectResult::failed(p.effect, e));
                    }
                }
                Some(Ok(outcomes)) => {
                    let attempted = outcomes.len().min(pending.len());
                    for ((k, p), outcome) in pending.drain(..attempted).zip(outcomes) {
                        out[k] = Some(Self::finish_push(&p, outcome));
                    }
                }
            }
        }
        // A failed write left no row for a later plan of this run to read.
        for (k, row) in sent {
            if out[k].as_ref().is_some_and(EffectResult::is_failed) {
                view.remove(&row);
            }
        }
    }

    /// `persist batch`: evaluate `ops` to an array, check every op's shape and local gates (required column,
    /// `@create`, row key) before anything is written, then run the ops in order. A store that runs conditional
    /// batches applies them ALL or NONE; on a failure it rolls the earlier ops back. A store that cannot takes
    /// each op through [`Self::persist_resolved`] and stops at the first failure with earlier ops written.
    /// Success returns `{ operations, completedCount, totalCount }`, the shape
    /// `emit_contract::PERSIST_BATCH_FIELDS` declares.
    pub(super) fn do_persist_batch(&self, ops: &Value, targets: Option<&[String]>, ctx: &BindingContext) -> EffectResult {
        let effect = Effect::PersistBatch {
            ops: ops.clone(),
            emit: None,
            targets: targets.map(<[String]>::to_vec),
        };
        let Some(persistence) = self.persistence.clone() else {
            return Self::no_store_handler(effect, "Persist batch", "", "no persistence handler configured");
        };
        let evaluated = match SExpression::try_from(ops.clone())
            .map_err(Into::into)
            .and_then(|expr| Evaluator::new().evaluate(&expr, ctx))
        {
            Ok(v) => v,
            Err(err) => {
                return EffectResult::failed(
                    effect,
                    &format!("persist batch operations failed to evaluate: {err}"),
                )
            }
        };
        let Value::Array(items) = evaluated else {
            return EffectResult::failed(
                effect,
                "persist batch operations must evaluate to an array",
            );
        };
        if items.is_empty() {
            return EffectResult::failed(effect, "Batch requires a non-empty operations array");
        }
        let total = items.len();
        let mut parsed: Vec<BatchOp> = Vec::with_capacity(total);
        for item in items.view() {
            let tuple = match item.as_ref() {
                Value::Array(t) => match t.as_boxed() {
                    Some(boxed) => boxed,
                    None => return EffectResult::failed(effect, &format!("Invalid batch operation format: {item:?}")),
                },
                other => {
                    return EffectResult::failed(
                        effect,
                        &format!("Invalid batch operation format: {other:?}"),
                    )
                }
            };
            let action = tuple.first().and_then(Value::as_str).unwrap_or("");
            let entity = tuple.get(1).and_then(Value::as_str).unwrap_or("");
            let arity = match action {
                "create" | "delete" | "upsert" => 3,
                "update" => 4,
                _ => {
                    return EffectResult::failed(
                        effect,
                        &format!("Unknown batch operation action: {action}"),
                    )
                }
            };
            if tuple.len() != arity || entity.is_empty() {
                return EffectResult::failed(
                    effect,
                    &format!("Invalid batch operation format: {item:?}"),
                );
            }
            if let Some(targets) = targets.filter(|t| !t.iter().any(|t| t == entity)) {
                return EffectResult::failed(
                    effect,
                    &format!("persist batch writes {entity}, which its targets do not list: {}", targets.join(", ")),
                );
            }
            let (operation, data) = match action {
                "create" => (PersistOperation::Create, tuple[2].clone()),
                "upsert" => (PersistOperation::Upsert, tuple[2].clone()),
                "update" => (PersistOperation::Update, tuple[3].clone()),
                _ => (PersistOperation::Delete, Value::Null),
            };
            let row_id = match operation {
                PersistOperation::Update | PersistOperation::Delete if !tuple[2].is_null() => {
                    let Some(id) = Self::id_text(&tuple[2]) else {
                        return EffectResult::failed(
                            effect,
                            &format!(
                                "Batch operation [{action}, {entity}] failed: invalid id {:?}, which is not a string or number",
                                tuple[2]
                            ),
                        )
                        .with_batch_failure(parsed.len(), 0)
                        .with_code(ServerEffectCode::NoRowKey);
                    };
                    Some(id)
                }
                _ => None,
            };
            parsed.push(BatchOp {
                action: action.to_string(),
                entity: entity.to_string(),
                operation,
                row_id,
                data,
            });
        }

        let op_effect = |b: &BatchOp| Effect::Persist {
            operation: b.operation,
            entity_type: b.entity.clone(),
            data: b.data.clone(),
            id: b.row_id.clone(),
            emit: None,
            guard: None,
            before: false,
        };
        let batch_failure = |k: usize, b: &BatchOp, detail: &str, code: Option<ServerEffectCode>| {
            if !persistence.suspended() {
                error!(entity_type = %b.entity, operation = %b.action, index = k, error = %detail, "Persist batch refused");
            }
            let failed = EffectResult::failed(
                effect.clone(),
                &format!(
                    "Batch operation [{}, {}] failed: {detail}",
                    b.action, b.entity
                ),
            )
            .with_batch_failure(k, k);
            match code {
                Some(code) => failed.with_code(code),
                None => failed,
            }
        };

        let mut prepared: Vec<PreparedWrite> = Vec::with_capacity(total);
        let mut pushable = true;
        let mut batch_rows = RunRows::new();
        for (k, b) in parsed.iter().enumerate().filter(|_| pushable) {
            let push = PushArgs {
                operation: b.operation,
                entity_type: &b.entity,
                resolved_data: &b.data,
                id: b.row_id.as_deref(),
                effect: op_effect(b),
            };
            match self.prepare_push(push, ctx, &mut batch_rows) {
                PersistPrep::Push(p) => prepared.push(*p),
                PersistPrep::Refused(refused) => {
                    let detail = refused.error.clone().unwrap_or_else(|| "not executed".to_string());
                    return batch_failure(k, b, &detail, refused.code);
                }
                PersistPrep::Legacy => {
                    pushable = false;
                    break;
                }
            }
        }

        let mut completed: Vec<Value> = Vec::with_capacity(total);
        if pushable {
            let batch = RowWriteBatch {
                ops: prepared.iter().map(|p| p.op.clone()).collect(),
                on_failure: RowWriteFailureMode::Atomic,
            };
            match persistence.write_batch(&batch) {
                Some(Err(e)) => {
                    return EffectResult::failed(effect, &format!("persist batch failed: {e}"))
                }
                Some(Ok(outcomes)) => {
                    let mut seen = 0;
                    let applied: Vec<bool> = outcomes.iter().map(Self::applied).collect();
                    for (k, ((b, p), outcome)) in parsed.iter().zip(&prepared).zip(outcomes).enumerate() {
                        seen += 1;
                        if outcome == RowWriteOutcome::RolledBack {
                            continue;
                        }
                        let result = Self::finish_push(p, outcome);
                        if !result.is_executed() {
                            let mut detail = result.error.clone().unwrap_or_else(|| "not executed".to_string());
                            // A store that applied the failing op committed the batch: name its other rows too.
                            if applied.get(k) == Some(&true) {
                                for (_, p) in prepared.iter().enumerate().filter(|(i, _)| *i != k && applied.get(*i) == Some(&true)) {
                                    let written = Written::Row(p.row_id.clone());
                                    if let Some(entry) = Self::unrestored_entry(&p.entity_type, written) {
                                        detail = format!("{detail}, {entry}");
                                    }
                                }
                            }
                            return batch_failure(k, b, &detail, result.code);
                        }
                        completed.push(batch_entry(b, &result));
                    }
                    if seen < total {
                        return EffectResult::failed(
                            effect,
                            "persist batch failed: the host answered fewer outcomes than operations",
                        );
                    }
                    return batch_summary(effect, completed, total);
                }
                None => {}
            }
        }

        // The store cannot run the batch atomically: each applied op keeps its pre-image so a later failure can
        // compensate. Not isolation: a concurrent reader may see the intermediate rows (D-A22).
        let mut applied: Vec<AppliedOp> = Vec::new();
        for (k, b) in parsed.iter().enumerate() {
            let key = self.addressed_key(b.operation, &b.data, b.row_id.as_deref(), ctx);
            // Read here, not up front: an earlier op of this batch may have written the row.
            let pre = key
                .as_deref()
                .and_then(|key| persistence.find(&b.entity, key).transpose())
                .transpose()
                .and_then(|row| {
                    row.map(|row| {
                        row.as_object()
                            .cloned()
                            .ok_or_else(|| "the store answered a row that is not an object".to_string())
                    })
                    .transpose()
                });
            let pre = match pre {
                Ok(pre) => pre,
                Err(detail) => {
                    let detail = Self::with_unrestored(detail, Self::compensate(persistence.as_ref(), &parsed, &applied));
                    return batch_failure(k, b, &detail, None);
                }
            };
            let mut written = Written::Nothing;
            let write = PushArgs {
                operation: b.operation,
                entity_type: &b.entity,
                resolved_data: &b.data,
                id: b.row_id.as_deref(),
                effect: op_effect(b),
            };
            let result = self.persist_written(write, ctx, &mut written);
            // What this op wrote joins the undo set before its result is judged.
            let mut unrestored = Vec::new();
            match written {
                Written::Row(key) => applied.push(AppliedOp { index: k, key, pre, unconfirmed: None }),
                // Absent only if this key is the one read above; a create's was read by `create_row` itself.
                Written::Unknown { key: row, sent } if pre.is_none() && (b.operation == PersistOperation::Create || key.as_ref() == Some(&row)) => {
                    applied.push(AppliedOp { index: k, key: row, pre, unconfirmed: Some(sent) })
                }
                other => unrestored.extend(Self::unrestored_entry(&b.entity, other)),
            }
            if !result.is_executed() {
                let detail = result.error.clone().unwrap_or_else(|| "not executed".to_string());
                unrestored.extend(Self::compensate(persistence.as_ref(), &parsed, &applied));
                let detail = Self::with_unrestored(detail, unrestored);
                return batch_failure(k, b, &detail, result.code);
            }
            completed.push(batch_entry(b, &result));
        }
        batch_summary(effect, completed, total)
    }

    /// A failed op's error, followed by the rows compensation left changed.
    pub(super) fn with_unrestored(detail: String, unrestored: Vec<String>) -> String {
        if unrestored.is_empty() {
            return detail;
        }
        format!("{detail}; not restored: {}", unrestored.join(", "))
    }

    /// Undo the applied ops of a batch, last first, answering the rows it could not restore. A suspended step undoes
    /// nothing: it is replayed.
    fn compensate(persistence: &dyn PersistenceHandler, parsed: &[BatchOp], applied: &[AppliedOp]) -> Vec<String> {
        let mut unrestored = Vec::new();
        if applied.is_empty() || persistence.suspended() {
            return unrestored;
        }
        warn!(
            applied = applied.len(),
            "kernel.write.batch-compensated: restoring the pre-images of the ops applied before the failure"
        );
        for AppliedOp { index, key, pre, unconfirmed } in applied.iter().rev() {
            let op = &parsed[*index];
            if let Some(sent) = unconfirmed {
                let held = persistence.find(&op.entity, key);
                if persistence.suspended() {
                    break;
                }
                match held {
                    Ok(None) => continue,
                    Ok(Some(row)) if holds_written(&row, sent) => {}
                    // Another writer's row: the store's error did not mean our write landed.
                    Ok(Some(_)) => {
                        unrestored.push(format!("present, not written by this batch: {} {key}", op.entity));
                        continue;
                    }
                    Err(e) => {
                        error!(entity_type = %op.entity, error = %e, "persist batch compensation failed");
                        unrestored.push(format!("{} {key} ({e})", op.entity));
                        continue;
                    }
                }
            }
            let restored = match (op.operation, pre) {
                (PersistOperation::Create, _) | (PersistOperation::Upsert, None) => persistence.delete(&op.entity, key),
                (PersistOperation::Update | PersistOperation::Upsert, Some(row)) => {
                    Self::restore_row(persistence, &op.entity, key, &Value::object(row.clone()))
                }
                (PersistOperation::Delete, Some(row)) => {
                    persistence.create(&op.entity, &Value::object(row.clone())).map(|_| ())
                }
                _ => Err("the store held no row to restore".to_string()),
            };
            if let Err(e) = restored {
                error!(entity_type = %op.entity, error = %e, "persist batch compensation failed");
                unrestored.push(format!("{} {key} ({e})", op.entity));
            }
        }
        unrestored
    }
}

/// An op a per-op batch has applied: the row it wrote and that row as it was, `None` when the store held none.
/// `unconfirmed`: the write errored over an absent row and this is what it sent; it is undone only if the row holds that.
struct AppliedOp {
    index: usize,
    key: String,
    pre: Option<ValueMap>,
    unconfirmed: Option<Value>,
}

/// Whether `stored` holds every field of `sent` with an equal value; fields the store added are not compared.
fn holds_written(stored: &Value, sent: &Value) -> bool {
    match (stored.as_object(), sent.as_object()) {
        (Some(stored), Some(sent)) => sent.iter().all(|(field, value)| stored.get(field) == Some(value)),
        _ => false,
    }
}

#[cfg(test)]
mod no_handler_tests {
    use super::*;
    use orbital_core_base::effect_types::FetchEmit;
    use orbital_core_base::json_value::from_json_value;

    fn create_batch() -> Effect {
        let ops = from_json_value(&serde_json::json!([["create", "Note", { "id": "n1" }]])).unwrap();
        Effect::PersistBatch { ops, emit: None, targets: None }
    }

    #[test]
    fn a_persist_batch_on_a_host_with_no_persistence_handler_fails_typed_and_routes_its_declared_failure() {
        let result = EffectExecutor::server().execute(&create_batch(), &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.error.as_deref(), Some("no persistence handler configured"));
        let emit = FetchEmit { success: Some("SAVED".into()), failure: Some("SAVE_FAILED".into()), ..FetchEmit::default() };
        assert_eq!(result.with_declared_routes(&emit).routed_failure().as_deref(), Some("SAVE_FAILED"));
    }

    #[test]
    fn control_a_persist_batch_on_a_host_with_a_persistence_handler_still_succeeds() {
        let executor = EffectExecutor::server().with_persistence(Arc::new(InMemoryPersistence::new()));
        let result = executor.execute(&create_batch(), &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
    }
}
