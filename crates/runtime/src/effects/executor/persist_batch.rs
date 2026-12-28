//! Runs of persists and batches: preparing the pushed write, finishing it, and flushing.

use super::*;
use crate::entity_access::{AccessDenied, Denied};

/// Whether `directives` read `@held` of an entity one of `writes` changes.
fn changes_held<'a>(directives: &[&Value], writes: impl Iterator<Item = &'a PreparedWrite> + Clone) -> bool {
    crate::entity_access::held_entities(directives).any(|held| writes.clone().any(|p| p.entity_type == held))
}

impl EffectExecutor {
    /// Decide how one evaluated persist is sent to the store: as a conditional write (`Push`), refused here
    /// before any I/O (`Refused`, the failed result), or through the read-then-write path (`Legacy`).
    /// `planned` is the atomic batch's earlier writes, none landed yet; a run passes none, having flushed them.
    pub(super) fn prepare_push(&self, push: PushArgs<'_>, ctx: &BindingContext, view: &mut RunRows, planned: &[PreparedWrite]) -> PersistPrep {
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
        let held_rules = policies.map_or_else(Vec::new, |policies| crate::entity_access::held_rules_of(policies, operation));
        let mut directives = policies.map_or_else(Vec::new, |policies| crate::entity_access::directives_of(policies, operation));
        directives.extend(&held_rules);
        let read = if !planned.is_empty() && changes_held(&directives, planned.iter()) {
            let ops: Vec<&RowWriteOp> = planned.iter().map(|p| &p.op).collect();
            persistence.bind_held_over(&directives, &ops, ctx)
        } else {
            persistence.bind_held_read(&directives, ctx)
        };
        let bound = match read {
            Ok(bound) => bound,
            Err(fault) => {
                let (message, code) = Self::refusal(Denied::Unjudged(AccessDenied(fault.to_string())));
                return PersistPrep::Refused(Box::new(Self::failed_write(effect, &message, code)));
            }
        };
        let ctx = &*bound;
        let refuse = |effect: Effect, e: String, code: RefusedAs| {
            PersistPrep::Refused(Box::new(Self::failed_write(effect, &e, code)))
        };
        if operation == PersistOperation::Read {
            return legacy("read");
        }
        // No pushed op carries `where:`, and its policies are planned once the run's earlier writes have landed.
        if matches!(effect, Effect::Persist { guard: Some(_), .. }) {
            return legacy("where");
        }
        let plan = PlanArgs { persistence: persistence.as_ref(), policies, operation, entity_type, data: resolved_data, id };
        let data = match self.plan_run_write(plan, ctx, view) {
            Ok(planned) => planned.data,
            Err((message, code)) => return refuse(effect, message, code),
        };
        let declared_required: &[String] = match policies {
            Some(policies) => &policies.required_fields,
            None => &[],
        };
        let guard_policy = Self::guard_directive(policies, operation);
        let (op, row_id, guard) = match operation {
            PersistOperation::Read => return legacy("read"),
            PersistOperation::Create | PersistOperation::Upsert => {
                let Some(row_id) = Self::row_key(operation, None, &data) else {
                    return legacy("create-without-id");
                };
                // An upsert replaces the whole row, so any field rule bars the push; `@update` allows it only when
                // it holds for this step whatever the stored row is. `@create` was judged by the plan above.
                if operation == PersistOperation::Upsert
                    && policies.is_some_and(|p| {
                        !p.field_updates.is_empty()
                            || (p.update.is_some()
                                && !matches!(
                                    Self::write_guard(PersistOperation::Update, p.update.as_ref(), ctx, declared_required),
                                    Ok(Some(RowPredicate::Const { value: true }))
                                ))
                    })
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
                    Err(e) => return refuse(effect, e, RefusedAs::Code(ServerEffectCode::NoRowKey)),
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
        let judged = operation == PersistOperation::Delete && Self::notice_judged(policies, entity_type);
        let unread = judged && guard.is_none() && !matches!(effect, Effect::Persist { before: true, .. });
        let gone = match unread.then(|| persistence.find(entity_type, &row_id)) {
            None => None,
            Some(Ok(row)) => row,
            Some(Err(e)) => return refuse(effect, e, RefusedAs::Plain),
        };
        PersistPrep::Push(Box::new(PreparedWrite {
            judged,
            gone,
            prior: None,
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

    /// Whether a rule of this write reads `@held` of an entity a pending write changes.
    fn judged_by_pending(&self, entity_type: &str, operation: PersistOperation, pending: &[(usize, PreparedWrite)]) -> bool {
        let table = self.access_table();
        let Some(policies) = table.get(entity_type) else {
            return false;
        };
        let held_rules = crate::entity_access::held_rules_of(policies, operation);
        let mut directives = crate::entity_access::directives_of(policies, operation);
        directives.extend(&held_rules);
        changes_held(&directives, pending.iter().map(|(_, p)| p))
    }

    /// The persist result of the outcome the store answered for a prepared write.
    pub(super) fn finish_push(&self, prepared: &PreparedWrite, outcome: RowWriteOutcome) -> EffectResult {
        let removed = match &outcome {
            RowWriteOutcome::Deleted { before } if prepared.judged => before
                .clone()
                .or_else(|| prepared.gone.clone())
                .or_else(|| prepared.prior.as_ref().map(|(_, row)| row.clone())),
            _ => None,
        };
        let mut code = RefusedAs::Plain;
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
                let mut result = EffectResult::executed_with_value(prepared.effect.clone(), value);
                result.write_note = removed.and_then(|row| self.keep_deleted(&prepared.entity_type, row)).map(orbital_core_base::effect_types::WriteNote::DeletedRef);
                result
            }
            Err(e) => {
                let written = if applied { Written::Row(prepared.row_id.clone()) } else { Written::Nothing };
                let entry = Self::unrestored_entry(&prepared.entity_type, written);
                let e = Self::with_unrestored(e, entry.into_iter().collect());
                error!(entity_type = %prepared.entity_type, error = %e, "Persist effect failed");
                Self::failed_write(prepared.effect.clone(), &e, code)
            }
        }
    }

    /// Run consecutive top-level `persist` effects of one transition as a write run. Plain persists the
    /// store can run as conditional writes go out as ONE `stop` batch; a persist refused here before any I/O,
    /// or one the store cannot push, takes its own path in place. A persist failure is a handled outcome (EXEC-STEP-7),
    /// so after a failure the rest of the run is sent again as a new request: the effects run exactly as they
    /// would one at a time. An argument that gave nothing to use, with no failure route, ends the run. Results come
    /// back in effect order.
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
        let stops = |result: &EffectResult, effect: &Effect| {
            result.unevaluated && effect.emit_routes().is_none_or(|routes| routes.failure.is_none())
        };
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
                Err(e) => {
                    self.log_store_failure("Persist", entity_type, &e.to_string());
                    let result = e.into_result(result_effect);
                    let stop = stops(&result, effect);
                    out[k] = Some(result);
                    if stop {
                        break;
                    }
                    continue;
                }
            };
            let named = || self.resolve_id(id.as_deref(), ctx).ok();
            let forget = |run_rows: &mut RunRows| {
                if run_rows.is_empty() {
                    return;
                }
                if let Some(key) = Self::row_key_ref(*operation, named().as_deref(), &resolved) {
                    run_rows.remove(&(entity_type.to_string(), key.to_string()));
                }
            };
            // A plan over a row with a write still pending, or judged by memberships a pending write changes, waits for
            // that write's outcome. A `before: true` write is per-op: its policies are planned on what the earlier writes left.
            let waits = matches!(effect, Effect::Persist { before: true, .. })
                || (!pending.is_empty()
                    && (Self::row_key_ref(*operation, named().as_deref(), &resolved)
                        .is_some_and(|key| pending.iter().any(|(_, p)| p.entity_type == *entity_type && p.row_id == key))
                        || self.judged_by_pending(entity_type, *operation, &pending)));
            if waits {
                self.flush_writes(&mut pending, &mut out, ctx, &mut run_rows);
            }
            let push = PushArgs {
                operation: *operation,
                entity_type,
                resolved_data: &resolved,
                id: id.as_deref(),
                effect: result_effect.clone(),
            };
            match self.prepare_push(push, ctx, &mut run_rows, &[]) {
                PersistPrep::Push(mut prepared) if matches!(prepared.effect, Effect::Persist { before: true, .. }) => {
                    // Alone in its batch, behind the row it replaces.
                    let key = (prepared.operation != PersistOperation::Create).then(|| prepared.row_id.clone());
                    let prior = match (&self.persistence, key) {
                        (Some(persistence), Some(key)) => {
                            persistence.find(entity_type, &key).map(|row| row.map(|row| (key, row)))
                        }
                        _ => Ok(None),
                    };
                    match prior {
                        Ok(prior) => {
                            prepared.prior = prior;
                            pending.push((k, *prepared));
                            self.flush_writes(&mut pending, &mut out, ctx, &mut run_rows);
                        }
                        Err(e) => {
                            self.log_store_failure("Persist", entity_type, &e);
                            out[k] = Some(EffectResult::failed(prepared.effect, &e));
                            forget(&mut run_rows);
                        }
                    }
                }
                PersistPrep::Push(prepared) => pending.push((k, *prepared)),
                PersistPrep::Refused(result) => {
                    let stop = stops(&result, effect);
                    out[k] = Some(*result);
                    if stop {
                        break;
                    }
                }
                PersistPrep::Legacy => {
                    self.flush_writes(&mut pending, &mut out, ctx, &mut run_rows);
                    let result = self.persist_resolved(
                        *operation,
                        entity_type,
                        &resolved,
                        id.as_deref(),
                        ctx,
                        result_effect,
                        None,
                    );
                    // A `where:` write was not planned into the view: a later plan reads the store.
                    let unplanned = matches!(effect, Effect::Persist { guard: Some(_), .. });
                    if result.is_failed() || unplanned {
                        forget(&mut run_rows);
                    }
                    let stop = stops(&result, effect);
                    out[k] = Some(result);
                    if stop {
                        break;
                    }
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
        let mut settle = |k: usize, result: EffectResult, entity_type: String, row_id: String| {
            // A failed write left no row for a later plan of this run to read.
            if result.is_failed() {
                view.remove(&(entity_type, row_id));
            }
            out[k] = Some(result);
        };
        while !pending.is_empty() {
            let batch = RowWriteBatch {
                ops: pending.iter().map(|(_, p)| p.op.clone()).collect(),
                on_failure: RowWriteFailureMode::Stop,
            };
            match persistence.write_batch(&batch) {
                None => {
                    for (k, p) in pending.drain(..) {
                        let result = self.persist_resolved(
                            p.operation,
                            &p.entity_type,
                            &p.resolved_data,
                            p.id.as_deref(),
                            ctx,
                            p.effect,
                            p.gone,
                        );
                        settle(k, result, p.entity_type, p.row_id);
                    }
                }
                Some(Err(e)) => {
                    for (k, p) in pending.drain(..) {
                        self.log_store_failure("Persist", &p.entity_type, &e);
                        settle(k, EffectResult::failed(p.effect, &e), p.entity_type, p.row_id);
                    }
                }
                Some(Ok(outcomes)) if outcomes.is_empty() => {
                    for (k, p) in pending.drain(..) {
                        let e = "the host answered a write run with no outcome";
                        settle(k, EffectResult::failed(p.effect, e), p.entity_type, p.row_id);
                    }
                }
                Some(Ok(outcomes)) => {
                    let attempted = outcomes.len().min(pending.len());
                    for ((k, p), outcome) in pending.drain(..attempted).zip(outcomes) {
                        let mut result = self.finish_push(&p, outcome);
                        if matches!(p.effect, Effect::Persist { before: true, .. }) && result.is_executed() {
                            let value = result.return_value.take();
                            let key = result.deleted_ref();
                            result.return_value = value.map(|value| Self::with_before(p.operation, value, p.prior, p.id.as_deref(), ctx, key));
                        }
                        settle(k, result, p.entity_type, p.row_id);
                    }
                }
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
        let refused = |effect: Effect, message: String| ArgError::Refused(message).into_result(effect);
        let unevaluated = |effect: Effect, err: String| {
            ArgError::Unevaluated(format!("persist batch operations failed to evaluate: {err}")).into_result(effect)
        };
        let expr = match SExpression::try_from(ops.clone()) {
            Ok(expr) => expr,
            Err(err) => return unevaluated(effect, err.to_string()),
        };
        let evaluated = match Evaluator::new().evaluate(&expr, ctx) {
            Ok(v) => v,
            Err(err) => return unevaluated(effect, err.to_string()),
        };
        let Value::Array(items) = evaluated else {
            return refused(effect, "persist batch operations must evaluate to an array".to_string());
        };
        if items.is_empty() {
            return refused(effect, "Batch requires a non-empty operations array".to_string());
        }
        let total = items.len();
        let mut parsed: Vec<BatchOp> = Vec::with_capacity(total);
        for item in items.view() {
            let tuple = match item.as_ref() {
                Value::Array(t) => match t.as_boxed() {
                    Some(boxed) => boxed,
                    None => return refused(effect, format!("Invalid batch operation format: {item:?}")),
                },
                other => return refused(effect, format!("Invalid batch operation format: {other:?}")),
            };
            let action = tuple.first().and_then(Value::as_str).unwrap_or("");
            let entity = tuple.get(1).and_then(Value::as_str).unwrap_or("");
            let arity = match action {
                "create" | "delete" | "upsert" => 3,
                "update" => 4,
                _ => return refused(effect, format!("Unknown batch operation action: {action}")),
            };
            if tuple.len() != arity || entity.is_empty() {
                return refused(effect, format!("Invalid batch operation format: {item:?}"));
            }
            if let Some(targets) = targets.filter(|t| !t.iter().any(|t| t == entity)) {
                return refused(
                    effect,
                    format!("persist batch writes {entity}, which its targets do not list: {}", targets.join(", ")),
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
                    let Some(id) = tuple[2].as_str() else {
                        let message = format!(
                            "Batch operation [{action}, {entity}] failed: invalid id {:?}, which is not text",
                            tuple[2]
                        );
                        return Self::failed_write(effect, &message, RefusedAs::Code(ServerEffectCode::NoRowKey))
                            .with_batch_failure(parsed.len(), 0);
                    };
                    Some(id.to_string())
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
        let batch_failure = |k: usize, b: &BatchOp, detail: &str, code: RefusedAs| {
            if !persistence.suspended() {
                error!(entity_type = %b.entity, operation = %b.action, index = k, error = %detail, "Persist batch refused");
            }
            let message = format!("Batch operation [{}, {}] failed: {detail}", b.action, b.entity);
            Self::failed_write(effect.clone(), &message, code).with_batch_failure(k, k)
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
            match self.prepare_push(push, ctx, &mut batch_rows, &prepared) {
                PersistPrep::Push(p) => prepared.push(*p),
                PersistPrep::Refused(refused) => {
                    let detail = refused.error.clone().unwrap_or_else(|| "not executed".to_string());
                    return batch_failure(k, b, &detail, RefusedAs::of(&refused));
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
                        let result = self.finish_push(p, outcome);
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
                            return batch_failure(k, b, &detail, RefusedAs::of(&result));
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
                    return batch_failure(k, b, &detail, RefusedAs::Plain);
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
            let held = pre.as_ref().filter(|_| b.operation == PersistOperation::Delete).map(|row| Value::object(row.clone()));
            let result = self.persist_written(write, ctx, &mut written, true, held);
            // A failed upsert of a row the batch read absent proves no row is the batch's to delete.
            let unproven = pre.is_none() && b.operation == PersistOperation::Upsert && !result.is_executed();
            // What this op wrote joins the undo set before its result is judged.
            let mut unrestored = Vec::new();
            match written {
                Written::Row(key) if unproven => {
                    unrestored.push(format!("present, not proven written by this batch: {} {key}", b.entity))
                }
                Written::Row(key) => applied.push(AppliedOp { index: k, key, pre, unconfirmed: None }),
                // `pre` is this key's row only if this is the key read above; a create's was read by `create_row` itself.
                Written::Unknown { key: row, sent } if b.operation == PersistOperation::Create || key.as_ref() == Some(&row) => {
                    let sent = persistence.as_written(&b.entity, &sent).into_owned();
                    applied.push(AppliedOp { index: k, key: row, pre, unconfirmed: Some(sent) })
                }
                other => unrestored.extend(Self::unrestored_entry(&b.entity, other)),
            }
            if !result.is_executed() {
                let detail = result.error.clone().unwrap_or_else(|| "not executed".to_string());
                unrestored.extend(Self::compensate(persistence.as_ref(), &parsed, &applied));
                let detail = Self::with_unrestored(detail, unrestored);
                return batch_failure(k, b, &detail, RefusedAs::of(&result));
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
                    Ok(None) if pre.is_none() => continue,
                    Ok(None) => {
                        unrestored.push(format!("gone, not restored by this batch: {} {key}", op.entity));
                        continue;
                    }
                    Ok(Some(row)) if pre.as_ref().is_some_and(|pre| row.as_object() == Some(pre)) => continue,
                    // Another writer's row: the store's error did not mean our write landed.
                    Ok(Some(row)) if !holds_written(&row, sent) => {
                        unrestored.push(format!("present, not written by this batch: {} {key}", op.entity));
                        continue;
                    }
                    // Only a held row's pre-image is put back, over exactly what a landed replace leaves. A row found
                    // where none was, after a failed create, or holding other changes may be another writer's.
                    Ok(Some(row))
                        if op.operation == PersistOperation::Create
                            || !pre.as_ref().is_some_and(|pre| is_replacement(&row, sent, Some(pre))) =>
                    {
                        unrestored.push(format!("present, not proven written by this batch: {} {key}", op.entity));
                        continue;
                    }
                    Ok(Some(_)) => {}
                    Err(e) => {
                        error!(entity_type = %op.entity, error = %e, "persist batch compensation failed");
                        unrestored.push(format!("{} {key} ({e})", op.entity));
                        continue;
                    }
                }
            }
            let named = |e: String| format!("{} {key} ({e})", op.entity);
            let restored = match (op.operation, pre) {
                (PersistOperation::Create, _) | (PersistOperation::Upsert, None) => {
                    persistence.delete(&op.entity, key).map_err(named)
                }
                (PersistOperation::Update | PersistOperation::Upsert, Some(row)) => {
                    Self::restore_row(persistence, &op.entity, key, &Value::object(row.clone()))
                }
                (PersistOperation::Delete, Some(row)) => {
                    persistence.create(&op.entity, &Value::object(row.clone())).map(|_| ()).map_err(named)
                }
                _ => Err(named("the store held no row to restore".to_string())),
            };
            if let Err(entry) = restored {
                error!(entity_type = %op.entity, error = %entry, "persist batch compensation failed");
                unrestored.push(entry);
            }
        }
        unrestored
    }
}

/// An op a per-op batch has applied: the row it wrote and that row as it was, `None` when the store held none.
/// `unconfirmed`: the write errored and this is what it sent; only a held row's pre-image is put back, over the
/// row that replace would leave.
struct AppliedOp {
    index: usize,
    key: String,
    pre: Option<ValueMap>,
    unconfirmed: Option<Value>,
}

/// Whether `stored` holds every field of `sent` with an equal value, a null and an absent field being one; fields
/// the store added are not compared.
pub(super) fn holds_written(stored: &Value, sent: &Value) -> bool {
    match (stored.as_object(), sent.as_object()) {
        (Some(stored), Some(sent)) => sent.iter().all(|(field, value)| stored.get(field).unwrap_or(&Value::Null) == value),
        _ => false,
    }
}

/// Whether `stored` is exactly what a landed replace of `replaced` by `sent` leaves: every field of either is equal,
/// a null and an absent field being one; `createdAt` may also be the replaced row's.
pub(super) fn is_replacement(stored: &Value, sent: &Value, replaced: Option<&ValueMap>) -> bool {
    let same = |expected: &Value| holds_written(stored, expected) && holds_written(expected, stored);
    if same(sent) {
        return true;
    }
    let (Some(created_at), Some(sent)) = (replaced.and_then(|row| row.get("createdAt")), sent.as_object()) else {
        return false;
    };
    let mut kept = sent.clone();
    kept.insert("createdAt".into(), created_at.clone());
    same(&Value::object(kept))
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

    fn value(json: serde_json::Value) -> Value {
        from_json_value(&json).unwrap()
    }

    fn field(row: &Value, name: &str) -> Option<String> {
        row.as_object().and_then(|o| o.get(name)).and_then(Value::as_str).map(str::to_string)
    }

    /// A store whose create or upsert of a row titled `lost` lands and then errors (one titled `refused` errors
    /// before writing). It stores `at` in upper case and no null field, and says so through `as_written`.
    #[derive(Default)]
    struct Errs(InMemoryPersistence);

    impl Errs {
        fn stored_form(data: &Value) -> Value {
            let mut out = data.as_object().cloned().unwrap_or_default();
            out.retain(|_, v| !v.is_null());
            if let Some(at) = out.get("at").and_then(Value::as_str).map(str::to_uppercase) {
                out.insert("at".into(), Value::string(at));
            }
            Value::object(out)
        }
    }

    impl PersistenceHandler for Errs {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            let row = self.0.create(entity_type, &Self::stored_form(data))?;
            match field(data, "title").as_deref() {
                Some("lost") => Err("connection reset".to_string()),
                _ => Ok(row),
            }
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.0.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.0.list(entity_type)
        }
        fn as_written<'d>(&self, _entity_type: &str, data: &'d Value) -> std::borrow::Cow<'d, Value> {
            std::borrow::Cow::Owned(Self::stored_form(data))
        }
        fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
            let RowWriteOp::Upsert { entity_type, data } = op else {
                return None;
            };
            let title = field(data, "title");
            if title.as_deref() == Some("refused") {
                return Some(Err("disk full".to_string()));
            }
            let id = field(data, "id").unwrap_or_default();
            if title.as_deref() != Some("lost") {
                return None;
            }
            Some(
                self.0
                    .delete(entity_type, &id)
                    .and_then(|()| self.0.create(entity_type, &Self::stored_form(data)))
                    .and_then(|_| Err("connection reset".to_string())),
            )
        }
    }

    fn run_errs(ops: serde_json::Value) -> (String, Arc<Errs>) {
        let store = Arc::new(Errs::default());
        store.0.create("Note", &value(serde_json::json!({ "id": "a", "title": "old" }))).unwrap();
        let effect = Effect::PersistBatch { ops: value(ops), emit: None, targets: None };
        let result = EffectExecutor::server().with_persistence(store.clone()).execute(&effect, &BindingContext::new());
        (result.error.clone().unwrap(), store)
    }

    fn title_of(store: &Errs, id: &str) -> Option<String> {
        store.0.find("Note", id).unwrap().and_then(|row| field(&row, "title"))
    }

    #[test]
    fn an_upsert_over_a_held_row_that_applied_then_errored_is_restored() {
        let (error, store) = run_errs(serde_json::json!([["upsert", "Note", { "id": "a", "title": "lost" }]]));
        assert_eq!(title_of(&store, "a").as_deref(), Some("old"), "{error}");
        assert!(!error.contains("not restored"), "{error}");
    }

    #[test]
    fn control_an_upsert_over_a_held_row_that_errored_before_writing_is_left_alone() {
        let (error, store) = run_errs(serde_json::json!([["upsert", "Note", { "id": "a", "title": "refused" }]]));
        assert_eq!(title_of(&store, "a").as_deref(), Some("old"));
        assert!(!error.contains("not restored"), "{error}");
    }

    #[test]
    fn a_row_the_store_holds_in_its_written_form_is_restored() {
        let (error, store) = run_errs(serde_json::json!([["upsert", "Note", { "id": "a", "title": "lost", "at": "t1", "note": null }]]));
        assert_eq!(title_of(&store, "a").as_deref(), Some("old"), "{error}");
        assert!(!error.contains("not restored"), "{error}");
    }

    #[test]
    fn control_a_row_holding_another_value_is_not_the_one_written() {
        let sent = value(serde_json::json!({ "id": "x", "note": null }));
        assert!(holds_written(&value(serde_json::json!({ "id": "x" })), &sent));
        assert!(!holds_written(&value(serde_json::json!({ "id": "x", "note": "theirs" })), &sent));
    }

    /// A batching store that counts its row reads and applies updates.
    #[derive(Default)]
    struct Counting {
        rows: InMemoryPersistence,
        finds: std::sync::atomic::AtomicUsize,
        batches: std::sync::Mutex<Vec<usize>>,
    }

    impl PersistenceHandler for Counting {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.rows.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.rows.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.finds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
        fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
            let RowWriteOp::Delete { entity_type, id, guard: None } = op else { return None };
            Some(self.rows.delete(entity_type, id).map(|()| RowWriteOutcome::Deleted { before: None }))
        }
        fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
            self.batches.lock().unwrap().push(batch.ops.len());
            let outcomes = batch.ops.iter().map(|op| -> Result<RowWriteOutcome, String> { match op {
                RowWriteOp::Upsert { entity_type, data } => {
                    let id = field(data, "id").unwrap_or_default();
                    match self.rows.find(entity_type, &id)? {
                        Some(_) => self.rows.update(entity_type, &id, data).map(|row| RowWriteOutcome::Updated { row, before: None }),
                        None => self.rows.create(entity_type, data).map(|row| RowWriteOutcome::Created { row }),
                    }
                }
                RowWriteOp::Update { entity_type, id, data, .. } => self
                    .rows
                    .update(entity_type, id, data)
                    .map(|row| RowWriteOutcome::Updated { row, before: None }),
                _ => Err("unsupported by this test store".to_string()),
            }});
            Some(outcomes.collect())
        }
    }

    /// One update of a row of an entity with a `@derived` field: each plan of it reads the row once.
    fn planned_update(before: bool) -> (EffectResult, usize) {
        let store = Arc::new(Counting::default());
        store.rows.create("Person", &value(serde_json::json!({ "id": "r1", "email": "a" }))).unwrap();
        let mut table = EntityAccessTable::new();
        let derived = from_json_value(&serde_json::json!(["object/get", "@entity", "email"])).unwrap();
        table.insert(
            "Person".to_string(),
            crate::entity_access::EntityAccessPolicies {
                derived_fields: vec![("emailKey".to_string(), derived)],
                ..Default::default()
            },
        );
        let executor = EffectExecutor::server()
            .with_persistence(store.clone())
            .with_entity_policies(Arc::new(orbital_core_base::sync::RwLock::new(Arc::new(table))));
        let effect = Effect::Persist {
            operation: PersistOperation::Update,
            entity_type: "Person".to_string(),
            data: value(serde_json::json!({ "email": "b" })),
            id: Some("r1".to_string()),
            emit: None,
            guard: None,
            before,
        };
        let result = executor.execute_persist_run(&[effect], &BindingContext::new()).remove(0);
        (result, store.finds.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[test]
    fn a_before_persist_of_a_run_is_planned_once_and_answers_data_and_before() {
        let (result, finds) = planned_update(true);
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(finds, 2, "one plan and one pre-image read");
        let out = result.return_value.clone().unwrap();
        let part = |name: &str| out.as_object().and_then(|o| o.get(name)).and_then(|row| field(row, "email"));
        assert_eq!((part("before").as_deref(), part("data").as_deref()), (Some("a"), Some("b")), "{out:?}");
    }

    #[test]
    fn control_a_persist_of_a_run_without_before_reads_only_for_its_plan() {
        let (result, finds) = planned_update(false);
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(finds, 1);
    }

    fn person_run(effects: &[Effect]) -> (Vec<EffectResult>, Arc<Counting>) {
        let store = Arc::new(Counting::default());
        for (id, email) in [("5", "a"), ("r2", "a")] {
            store.rows.create("Person", &value(serde_json::json!({ "id": id, "email": email }))).unwrap();
        }
        let mut table = EntityAccessTable::new();
        let derived = from_json_value(&serde_json::json!(["object/get", "@entity", "email"])).unwrap();
        table.insert(
            "Person".to_string(),
            crate::entity_access::EntityAccessPolicies {
                derived_fields: vec![("emailKey".to_string(), derived)],
                ..Default::default()
            },
        );
        let executor = EffectExecutor::server()
            .with_persistence(store.clone())
            .with_entity_policies(Arc::new(orbital_core_base::sync::RwLock::new(Arc::new(table))));
        (executor.execute_persist_run(effects, &BindingContext::new()), store)
    }

    fn update_of(id: Option<&str>, data: serde_json::Value, guard: Option<serde_json::Value>) -> Effect {
        Effect::Persist {
            operation: PersistOperation::Update,
            entity_type: "Person".to_string(),
            data: value(data),
            id: id.map(str::to_string),
            emit: None,
            guard: guard.map(value),
            before: false,
        }
    }

    fn email_of(store: &Counting, id: &str) -> Option<String> {
        store.rows.find("Person", id).unwrap().and_then(|row| field(&row, "email"))
    }

    #[test]
    fn an_update_whose_data_id_is_not_text_is_refused_as_no_row_key() {
        for operation in [PersistOperation::Update, PersistOperation::Upsert] {
            let mut effect = update_of(None, serde_json::json!({ "id": 5, "email": "b" }), None);
            if let Effect::Persist { operation: op, .. } = &mut effect {
                *op = operation;
            }
            let (results, store) = person_run(&[effect]);
            assert_eq!(results[0].code, Some(ServerEffectCode::NoRowKey), "{results:?}");
            // No row was read, so neither a derived basis nor a policy check on the row ran.
            assert_eq!(store.finds.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(email_of(&store, "5").as_deref(), Some("a"));
        }
    }

    #[test]
    fn control_an_update_whose_data_id_is_text_is_written() {
        let (results, store) = person_run(&[update_of(None, serde_json::json!({ "id": "5", "email": "b" }), None)]);
        assert!(results[0].is_executed(), "{results:?}");
        assert_eq!(email_of(&store, "5").as_deref(), Some("b"));
    }

    fn run_of_two_with_where(required: &str) -> (Vec<EffectResult>, Arc<Counting>) {
        let guard = serde_json::json!(["fn", "row", ["=", "@row.id", required]]);
        person_run(&[
            update_of(Some("r2"), serde_json::json!({ "email": "first" }), None),
            update_of(Some("5"), serde_json::json!({ "email": "second" }), Some(guard)),
        ])
    }

    #[test]
    fn a_persist_with_where_in_a_run_of_two_on_a_batching_store_applies_its_condition() {
        let (results, store) = run_of_two_with_where("other");
        assert!(results[0].is_executed(), "{results:?}");
        assert_eq!(results[1].code, Some(ServerEffectCode::NotFound), "{results:?}");
        assert_eq!(email_of(&store, "r2").as_deref(), Some("first"));
        assert_eq!(email_of(&store, "5").as_deref(), Some("a"));
    }

    #[test]
    fn control_a_persist_with_a_true_where_is_written_after_the_run_before_it() {
        let (results, store) = run_of_two_with_where("5");
        assert!(results.iter().all(EffectResult::is_executed), "{results:?}");
        assert_eq!(email_of(&store, "r2").as_deref(), Some("first"));
        assert_eq!(email_of(&store, "5").as_deref(), Some("second"));
    }

    /// An unguarded delete of a `Person` under `read`: whether its notice is keyed, and the row reads it took.
    fn unguarded_delete(read: serde_json::Value) -> (bool, usize) {
        let store = Arc::new(Counting::default());
        store.rows.create("Person", &value(serde_json::json!({ "id": "r1", "email": "a" }))).unwrap();
        let mut table = EntityAccessTable::new();
        let read = Some(crate::entity_access::Policy::new(value(read)));
        table.insert("Person".to_string(), crate::entity_access::EntityAccessPolicies { read, ..Default::default() });
        let executor = EffectExecutor::server()
            .with_persistence(store.clone())
            .with_entity_policies(Arc::new(orbital_core_base::sync::RwLock::new(Arc::new(table))));
        let effect = Effect::Persist {
            operation: PersistOperation::Delete,
            entity_type: "Person".to_string(),
            data: Value::Null,
            id: Some("r1".to_string()),
            emit: None,
            guard: None,
            before: false,
        };
        let result = executor.execute(&effect, &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
        (result.deleted_ref().is_some(), store.finds.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[test]
    fn an_unguarded_delete_of_a_restricted_entity_reads_the_row_first_and_keys_it() {
        assert_eq!(unguarded_delete(serde_json::json!(["=", "@entity.owner", "@user.id"])), (true, 1));
    }

    #[test]
    fn control_a_delete_of_an_entity_open_to_all_reads_nothing() {
        assert_eq!(unguarded_delete(serde_json::json!(true)), (false, 0));
    }

    fn program_step() -> BindingContext {
        let mut ctx = BindingContext::new();
        ctx.set_step_role(orbital_core_eval::evaluator::context::StepRole { program_step: true, ..Default::default() });
        ctx
    }

    fn viewer_step() -> BindingContext {
        let mut ctx = BindingContext::new();
        ctx.set_user(value(serde_json::json!({ "id": "u1" })));
        ctx
    }

    fn program_only() -> serde_json::Value {
        serde_json::json!(["=", "@user.program", true])
    }

    /// An upsert batch over one held row (`a`) and two new ones, under `create` and `update` rules.
    fn upsert_batch(
        create: serde_json::Value,
        update: serde_json::Value,
        field_updates: Vec<(String, orbital_core_base::schema::types::FieldUpdate)>,
        ctx: &BindingContext,
    ) -> (EffectResult, Arc<Counting>) {
        let store = Arc::new(Counting::default());
        store.rows.create("Note", &value(serde_json::json!({ "id": "a", "owner": "program", "title": "old" }))).unwrap();
        let rule = |json: serde_json::Value| Some(crate::entity_access::Policy::new(value(json)));
        let mut table = EntityAccessTable::new();
        table.insert(
            "Note".to_string(),
            crate::entity_access::EntityAccessPolicies {
                create: rule(create),
                update: rule(update),
                field_updates,
                ..Default::default()
            },
        );
        let executor = EffectExecutor::server()
            .with_persistence(store.clone())
            .with_entity_policies(Arc::new(orbital_core_base::sync::RwLock::new(Arc::new(table))));
        let ops: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|id| serde_json::json!(["upsert", "Note", { "id": id, "owner": "program", "title": "new" }]))
            .collect();
        let effect = Effect::PersistBatch { ops: value(serde_json::Value::Array(ops)), emit: None, targets: None };
        (executor.execute(&effect, ctx), store)
    }

    fn finds_and_batches(store: &Counting) -> (usize, Vec<usize>) {
        (store.finds.load(std::sync::atomic::Ordering::SeqCst), store.batches.lock().unwrap().clone())
    }

    fn assert_written_row_by_row(result: &EffectResult, store: &Counting) {
        assert!(result.is_executed(), "{result:?}");
        let (finds, batches) = finds_and_batches(store);
        assert!(finds >= 3, "{finds}");
        assert!(batches.is_empty(), "{batches:?}");
        for id in ["a", "b", "c"] {
            assert_eq!(title_in(store, id).as_deref(), Some("new"));
        }
    }

    fn title_in(store: &Counting, id: &str) -> Option<String> {
        store.rows.find("Note", id).unwrap().and_then(|row| field(&row, "title"))
    }

    #[test]
    fn a_batch_of_upserts_under_a_rule_the_step_already_satisfies_is_one_store_write() {
        let (result, store) = upsert_batch(program_only(), program_only(), Vec::new(), &program_step());
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(finds_and_batches(&store), (0, vec![3]));
        assert_eq!(title_in(&store, "a").as_deref(), Some("new"));
    }

    #[test]
    fn control_an_upsert_whose_update_rule_reads_the_stored_row_is_written_row_by_row() {
        let reads_row = serde_json::json!(["=", "@entity.owner", "program"]);
        let (result, store) = upsert_batch(program_only(), reads_row, Vec::new(), &program_step());
        assert_written_row_by_row(&result, &store);
    }

    #[test]
    fn control_an_upsert_writing_a_ruled_field_is_written_row_by_row() {
        let ruled = vec![(
            "title".to_string(),
            orbital_core_base::schema::types::FieldUpdate::Server("set by the program".to_string()),
        )];
        let (result, store) = upsert_batch(program_only(), program_only(), ruled, &program_step());
        assert_written_row_by_row(&result, &store);
    }

    #[test]
    fn control_an_upsert_by_a_viewer_who_fails_the_update_rule_is_refused() {
        let (result, store) = upsert_batch(serde_json::json!(true), program_only(), Vec::new(), &viewer_step());
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(title_in(&store, "a").as_deref(), Some("old"));
        assert!(finds_and_batches(&store).1.is_empty());
    }

    #[test]
    fn control_a_persist_batch_on_a_host_with_a_persistence_handler_still_succeeds() {
        let executor = EffectExecutor::server().with_persistence(Arc::new(InMemoryPersistence::new()));
        let result = executor.execute(&create_batch(), &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
    }
}
