//! `EntitySourceHandler`: the bridge from persist and fetch effects to the kernel's entity source.

use super::*;
use crate::effects::executor::{filter_fault, FetchQuery, OrderedFetchQuery, RowSetQuery};

/// Bridges the executor's Fetch and Persist effects to the kernel's entity
/// source so list views resolve real data and mutations actually land.
#[derive(Clone)]
pub(super) struct EntitySourceHandler {
    pub(super) source: Arc<dyn EntitySource>,
    pub(super) io: Arc<IoPort>,
    /// The registered program: its access directives, entity definitions and row shapes, which a row is checked
    /// against before it is written.
    pub(super) program: super::program_snapshot::ProgramSlot,
    /// Entity types the kernel has written since the render store last heard (EXEC-RENDER-3).
    pub(super) written: Arc<orbital_core_base::sync::Mutex<BTreeSet<String>>>,
    /// The sessions' identity bindings: a write to the persistent `[identity]` entity drops each held row (EXEC-IDENTITY-1).
    pub(super) records: Arc<super::dispatch_scope::ProcessRecords>,
    /// The writes made unchecked because their entity's declaration has no checkable shape.
    pub(super) unchecked: Arc<super::row_intake::UncheckedWrites>,
}

impl EntitySourceHandler {
    fn snapshot(&self) -> Arc<super::program_snapshot::ProgramSnapshot> {
        Arc::clone(&self.program.read())
    }

    /// `ctx` with `@held` bound for `directives`, the memberships read through this handler's own source. A failed or still
    /// awaited membership read is its fault: nothing that depends on the memberships is asked.
    fn held_read<'a>(&self, directives: &[&Value], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
        match crate::entity_access::bind_held_read(directives, &self.snapshot().identity_fields, &*self.source, ctx) {
            (_, Some(fault)) => Err(fault),
            (bound, None) => Ok(bound),
        }
    }

    /// This handler asking the host for the step `step` names; `None` when `step` is not a step of this kernel.
    pub(super) fn stepped(&self, step: &dyn orbital_core_eval::evaluator::context::StepLedgerRef) -> Option<Arc<Self>> {
        let io = Arc::new(self.io.view_for(step)?);
        Some(Arc::new(Self { source: io.clone(), io, ..self.clone() }))
    }

    /// `data` as it is written: declared instants in the rendered form.
    fn canonical<'d>(&self, entity_type: &str, data: &'d Value) -> std::borrow::Cow<'d, Value> {
        super::row_intake::RowCheck { program: &self.snapshot() }
            .canonical_row(entity_type, data)
            .map_or(std::borrow::Cow::Borrowed(data), std::borrow::Cow::Owned)
    }

    /// `op` with its row's declared instants in the rendered form, when that changes it.
    fn canonical_op(&self, op: &RowWriteOp) -> Option<RowWriteOp> {
        let (RowWriteOp::Create { entity_type, data } | RowWriteOp::Upsert { entity_type, data } | RowWriteOp::Update { entity_type, data, .. }) = op else {
            return None;
        };
        let canonical = super::row_intake::RowCheck { program: &self.snapshot() }.canonical_row(entity_type, data)?;
        let mut op = op.clone();
        if let RowWriteOp::Create { data, .. } | RowWriteOp::Upsert { data, .. } | RowWriteOp::Update { data, .. } = &mut op {
            *data = canonical;
        }
        Some(op)
    }

    /// Why the row a write would leave does not fit its entity's declaration: the check a store's answer is read
    /// through, made before the store is asked. An update's `data` is checked as the fields it sets.
    fn outgoing_misfit(&self, entity_type: &str, id: &str, data: &Value) -> Option<String> {
        let misfit = super::row_intake::RowCheck { program: &self.snapshot() }
            .outgoing_misfit(entity_type, id, data, &self.unchecked);
        if let Some(message) = &misfit {
            tracing::warn!(entity_type, id, error = %message, "persist refused before the write: the row does not fit its declaration");
        }
        misfit
    }

    fn op_misfit(&self, op: &RowWriteOp) -> Option<String> {
        match op {
            RowWriteOp::Create { entity_type, data } | RowWriteOp::Upsert { entity_type, data } => {
                self.outgoing_misfit(entity_type, super::row_intake::row_id(data), data)
            }
            RowWriteOp::Update { entity_type, id, data, .. } => self.outgoing_misfit(entity_type, id, data),
            RowWriteOp::Delete { .. } | RowWriteOp::Rekey { .. } => None,
        }
    }

    fn persistent_identity(&self, entity_type: &str) -> bool {
        self.snapshot()
            .entity_definitions
            .get(entity_type)
            .is_some_and(|def| def.identity && def.persistence != Some(orbital_core_base::schema::Persistence::Runtime))
    }

    /// A row the kernel wrote past [`PersistenceHandler`] (a keyed or store-call row) through `io`, the step's view:
    /// noted as any asked write is when it is the persistent identity's (EXEC-IDENTITY-1).
    pub(super) fn note_row_written(&self, io: IoPort, entity_type: &str, failed: bool) {
        if self.persistent_identity(entity_type) {
            Self { io: Arc::new(io), ..self.clone() }.note_asked_write(entity_type, failed);
        }
    }

    pub(super) fn note_write(&self, entity_type: &str) {
        self.written.lock().insert(entity_type.to_string());
        // Once per write, not once per replay of the step that made it.
        if self.persistent_identity(entity_type) && !self.io.answered_again() {
            self.records.note_identity_write();
        }
    }

    /// The store answered a save with `saved`: noted once, as the answer is taken in, for the session the step works for.
    fn note_saved_row(&self, entity_type: &str, saved: &Value) {
        if self.io.answered_again() {
            return;
        }
        let Some(id) = saved.as_object().and_then(|row| row.get("id")).and_then(Value::as_str) else { return };
        let Some((session, row)) = self.io.works_for() else { return };
        if let Ok(session) = orbital_core_base::session_key::SessionKey::viewer(&session) {
            self.records.note_saved(&session, (entity_type, &row, id), saved);
        }
    }

    /// A store may apply a write and still answer an error. A withheld ask asked nothing yet.
    fn note_asked_write(&self, entity_type: &str, failed: bool) {
        if !failed || !self.io.ask_withheld() {
            self.note_write(entity_type);
        }
    }
}

impl PersistenceHandler for EntitySourceHandler {
    fn as_written<'d>(&self, entity_type: &str, data: &'d Value) -> std::borrow::Cow<'d, Value> {
        self.canonical(entity_type, data)
    }
    fn suspended(&self) -> bool {
        self.io.awaiting_host()
    }
    fn in_step(&self, step: &dyn orbital_core_eval::evaluator::context::StepLedgerRef) -> Option<Arc<dyn PersistenceHandler>> {
        self.stepped(step).map(|handler| handler as Arc<dyn PersistenceHandler>)
    }
    fn bind_held_read<'a>(&self, directives: &[&Value], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
        crate::entity_access::bind_held_persist(directives, &self.snapshot().identity_fields, &*self.source, ctx)
    }
    fn bind_held_over<'a>(&self, directives: &[&Value], planned: &[&RowWriteOp], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
        crate::entity_access::bind_held_planned(directives, planned, &self.snapshot().identity_fields, &*self.source, ctx)
    }
    fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
        let data = &*self.canonical(entity_type, data);
        if let Some(misfit) = self.outgoing_misfit(entity_type, super::row_intake::row_id(data), data) {
            return Err(misfit);
        }
        let created = self.source.create(entity_type, data);
        self.note_asked_write(entity_type, created.is_err());
        created
    }
    fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
        self.source.read(entity_type, id).map(|row| (*row).clone())
    }
    fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
        self.source
            .find(entity_type, id)
            .map(|row| row.map(|r| (*r).clone()))
    }
    fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
        let data = &*self.canonical(entity_type, data);
        if let Some(misfit) = self.outgoing_misfit(entity_type, id, data) {
            return Err(misfit);
        }
        let written = self.source.write(entity_type, id, data);
        self.note_asked_write(entity_type, written.is_err());
        if let Ok(saved) = &written {
            self.note_saved_row(entity_type, saved);
        }
        written
    }
    fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
        let deleted = self.source.delete(entity_type, id);
        self.note_asked_write(entity_type, deleted.is_err());
        deleted
    }
    fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
        self.source
            .list(entity_type)
            .map(|rows| rows.iter().map(|row| (**row).clone()).collect())
    }
    fn sample(&self, entity_type: &str, limit: usize) -> Result<Vec<Value>, String> {
        self.source
            .list_limited(entity_type, limit)
            .map(|rows| rows.iter().map(|row| (**row).clone()).collect())
    }
    fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
        let canonical = self.canonical_op(op);
        let op = canonical.as_ref().unwrap_or(op);
        if let Some(misfit) = self.op_misfit(op) {
            return Some(Err(misfit));
        }
        let written = self.source.write_where(op);
        match &written {
            Some(Ok(outcome)) if outcome.applied() => {
                self.note_write(op.entity_type());
                if let RowWriteOutcome::Updated { row, .. } = outcome {
                    self.note_saved_row(op.entity_type(), row);
                }
            }
            Some(Err(_)) => self.note_asked_write(op.entity_type(), true),
            _ => {}
        }
        written
    }
    fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
        let mut rewritten: Option<RowWriteBatch> = None;
        for (at, op) in batch.ops.iter().enumerate() {
            if let Some(canonical) = self.canonical_op(op) {
                rewritten.get_or_insert_with(|| batch.clone()).ops[at] = canonical;
            }
        }
        let batch = rewritten.as_ref().unwrap_or(batch);
        if let Some(misfit) = batch.ops.iter().find_map(|op| self.op_misfit(op)) {
            return Some(Err(misfit));
        }
        let written = self.source.write_batch(batch);
        match &written {
            Some(Ok(outcomes)) => {
                for (op, outcome) in batch.ops.iter().zip(outcomes) {
                    if outcome.applied() {
                        self.note_write(op.entity_type());
                    }
                    if let RowWriteOutcome::Updated { row, .. } = outcome {
                        self.note_saved_row(op.entity_type(), row);
                    }
                }
            }
            Some(Err(_)) => {
                for op in &batch.ops {
                    self.note_asked_write(op.entity_type(), true);
                }
            }
            None => {}
        }
        written
    }
}

impl EntitySourceHandler {
    /// The collection fetch as a [`RowQuery`], or why it is not expressible (the interpreter runs it).
    pub(super) fn compile_fetch(
        policy: Option<&crate::entity_access::Policy>,
        query: RowSetQuery<'_>,
        ctx: &BindingContext,
        required: &dyn Fn(&str) -> bool,
    ) -> Result<RowQuery, NotExpressible> {
        let RowSetQuery { filter, order, limit, offset, total, nearest } = query;
        let filter = filter
            .map(|f| compile_predicate(f, ctx, PredicateRole::Filter, required))
            .transpose()?;
        if let Some(order) = order {
            if order.field.contains('.') || order.field.contains('[') {
                return Err(NotExpressible::Shape(
                    "an order field that is a path".to_string(),
                ));
            }
        }
        // A policy is never the program's own argument: its fault keeps the interpreter's fail-closed row drop.
        let policy = policy
            .map(|p| compile_predicate(p.value(), ctx, PredicateRole::Policy, required))
            .transpose()
            .map_err(|why| match why {
                NotExpressible::Fault(message) => NotExpressible::Shape(message),
                other => other,
            })?;
        Ok(RowQuery {
            policy,
            filter,
            order: order.cloned(),
            offset,
            limit,
            total: (total == RowTotalMode::None).then_some(RowTotalMode::None),
            nearest: nearest.map(|n| Box::new(n.clone())),
        })
    }

    /// The `@read` policy a read of `entity_type` at `site` is scoped by, once the read gate lets it through.
    fn read_policy(&self, entity_type: &str, site: crate::entity_access::ReadSite) -> Result<Option<crate::entity_access::Policy>, FetchError> {
        match crate::entity_access::read_gate(self.snapshot().entity_policies.get(entity_type), entity_type, site) {
            crate::entity_access::ReadScope::Refused(message) => Err(FetchError::Denied(message)),
            crate::entity_access::ReadScope::Scoped(policy) => Ok(Some(policy)),
            crate::entity_access::ReadScope::Unscoped => Ok(None),
        }
    }

    /// The fields `entity_type`'s predicates may compare as present: `id` and the entity's required ones.
    pub(super) fn required_fields_of(&self, entity_type: &str) -> HashSet<String> {
        self.snapshot()
            .entity_policies
            .get(entity_type)
            .map(|p| p.required_fields.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// `reference` resolved against the rows as they are now, for the viewer `ctx` carries: the ids that still
    /// match the reference's query and the viewer's `@read`, in the reference's order, with `total` re-counted over
    /// the query's matches (ignoring order and window). A row that is gone or now hidden is omitted. The two reads
    /// are the same `QueryRows` a fetch issues, so the store's capabilities and the `@read` policy apply exactly
    /// as they do there.
    pub(super) fn resolve_rows(&self, reference: &RowSetRef, ctx: &BindingContext) -> Result<RowPage, String> {
        let entity_type = reference.entity_type.as_str();
        // A reference is rehydrated for the viewer asking, never as the program step that made it (EXEC-FIELD-3).
        let policy = self.read_policy(entity_type, crate::entity_access::ReadSite::VIEWER).map_err(|refused| refused.to_string())?;
        let bound = self.held_read(&policy.iter().map(crate::entity_access::Policy::value).collect::<Vec<_>>(), ctx).map_err(|fault| fault.to_string())?;
        let ctx = &*bound;
        let required_fields = self.required_fields_of(entity_type);
        let required = |field: &str| field == "id" || required_fields.contains(field);
        let viewer_policy = policy
            .as_ref()
            .map(|p| compile_predicate(p.value(), ctx, PredicateRole::Policy, &required))
            .transpose();
        let Ok(viewer_policy) = viewer_policy else {
            return self.resolve_rows_interpreted(reference, policy.as_ref(), ctx);
        };
        let combined = and_predicates(reference.query.policy.clone(), viewer_policy);
        let member = RowPredicate::Member {
            field: "id".to_string(),
            values: reference
                .ids
                .iter()
                .map(|id| Value::string(id.clone()))
                .collect(),
        };
        let uncounted =
            reference.query.total == Some(RowTotalMode::None) || reference.query.nearest.is_some();
        let wanted = RowQuery {
            policy: combined.clone(),
            filter: Some(
                and_predicates(reference.query.filter.clone(), Some(member))
                    .unwrap_or(RowPredicate::Const { value: true }),
            ),
            total: Some(RowTotalMode::None),
            ..RowQuery::default()
        };
        let count = RowQuery {
            policy: combined,
            filter: reference.query.filter.clone(),
            limit: Some(0),
            ..RowQuery::default()
        };
        let rows = match self.source.query_page(entity_type, &wanted) {
            QueryAnswer::Rows(rows) => rows,
            QueryAnswer::Declined(reason) => {
                log_store_declined(entity_type, &reason);
                return self.resolve_rows_interpreted(reference, policy.as_ref(), ctx);
            }
            QueryAnswer::Failed(message) => return Err(message),
        };
        let total = if uncounted {
            None
        } else {
            match self.source.query_page(entity_type, &count) {
                QueryAnswer::Rows(counted) => Some(counted.total),
                QueryAnswer::Declined(reason) => {
                    log_store_declined(entity_type, &reason);
                    return self.resolve_rows_interpreted(reference, policy.as_ref(), ctx);
                }
                QueryAnswer::Failed(message) => return Err(message),
            }
        };
        let by_id: HashMap<String, &Value> = rows
            .rows
            .iter()
            .map(|row| (super::row_query::row_id(row), row))
            .collect();
        let rows: Vec<Value> = reference
            .ids
            .iter()
            .filter_map(|id| by_id.get(id).map(|row| (*row).clone()))
            .collect();
        Ok(RowPage {
            total: total.unwrap_or(rows.len()),
            rows,
        })
    }

    /// [`Self::resolve_rows`] for a `@read` policy that is not a row predicate: the table is listed and the
    /// interpreter applies the policy.
    pub(super) fn resolve_rows_interpreted(
        &self,
        reference: &RowSetRef,
        policy: Option<&crate::entity_access::Policy>,
        ctx: &BindingContext,
    ) -> Result<RowPage, String> {
        let entity_type = reference.entity_type.as_str();
        let mut visible: Vec<Value> = Vec::new();
        self.source.scan(entity_type, &mut |row| {
            visible.push((**row).clone());
            super::row_query::ScanControl::Continue
        })?;
        apply_read_access(&mut visible, policy, None, ctx, entity_type).map_err(|fault| fault.to_string())?;
        let visible: Vec<Arc<Value>> = visible.into_iter().map(Arc::new).collect();
        let mut page = resolve_row_set(&visible, reference, None);
        if reference.query.total == Some(RowTotalMode::None) {
            page.total = page.rows.len();
        }
        Ok(page)
    }

    pub(super) fn fetch_rows(
        &self,
        entity_type: &str,
        query: OrderedFetchQuery<'_>,
        ctx: &BindingContext,
    ) -> Result<FetchPage, FetchError> {
        let OrderedFetchQuery { id, filter, order, limit, offset, include, total: total_mode, nearest } = query;
        if let Some(include) = include.filter(|i| !i.is_empty()) {
            return Err(FetchError::Failed(format!(
                "fetch {entity_type}: `include: [{}]` is retired (P-074): the kernel no longer hydrates relations; compose std-relation-include and read the related rows from it",
                include.join(", ")
            )));
        }
        let policy = self.read_policy(entity_type, crate::entity_access::ReadSite::of(ctx))?;
        let bound = self.held_read(&policy.iter().map(crate::entity_access::Policy::value).collect::<Vec<_>>(), ctx)
            .map_err(|fault| FetchError::Unevaluated(fault.to_string()))?;
        let ctx = &*bound;
        let mut tier = "interpreted";
        let mut compiled: Option<FetchPage> = None;
        // EXEC-FETCH-1: a collection fetch with no authored order is ordered by `createdAt`, then `id`. An entity that
        // declares no `createdAt` has no stamped row, so that order is `id`, which every store can apply with its window.
        let stamped = self.snapshot().entity_policies.get(entity_type).is_none_or(|p| p.declares_created_at);
        let default_order = if stamped {
            default_row_order()
        } else {
            RowOrder { field: "id".to_string(), direction: crate::row_query::RowDirection::Asc }
        };
        let order = match order {
            None if !stamped && id.is_none() && nearest.is_none() => Some(&default_order),
            other => other,
        };
        let plain_order = match order {
            None if id.is_none() && nearest.is_none() => Some(&default_order),
            other => other,
        };
        if id.is_some() {
            filter_fault(filter, ctx)?;
        }
        if id.is_none() {
            let required_fields: Vec<String> = self
                .snapshot()
                .entity_policies
                .get(entity_type)
                .map(|p| p.required_fields.clone())
                .unwrap_or_default();
            let required_fields: HashSet<String> = required_fields.into_iter().collect();
            let required = |field: &str| field == "id" || required_fields.contains(field);
            let asked = RowSetQuery { filter, order, limit, offset, total: total_mode, nearest };
            match Self::compile_fetch(policy.as_ref(), asked, ctx, &required) {
                Ok(query) => {
                    tier = match self.io.query_capabilities_of(entity_type) {
                        Some(caps) if query_unsupported_reason(&caps, &query).is_none() => "pushed",
                        _ => "compiled",
                    };
                    match self.source.query_page(entity_type, &query) {
                        QueryAnswer::Rows(page) => {
                            compiled = Some(FetchPage {
                                rows: page.rows,
                                total: page.total,
                            });
                        }
                        QueryAnswer::Declined(reason) => {
                            log_store_declined(entity_type, &reason);
                            tier = "interpreted";
                        }
                        QueryAnswer::Failed(message) => return Err(FetchError::Failed(message)),
                    }
                }
                Err(NotExpressible::Fault(message)) => return Err(FetchError::Unevaluated(message)),
                Err(why) => {
                    tracing::warn!(
                        target: orbital_core_base::logging::ns::RUNTIME_FETCH,
                        entity = %entity_type,
                        reason = why.reason(),
                        detail = %why,
                        policy = %policy.as_ref().map_or_else(String::new, |policy| policy.value().to_string()),
                        filter = %filter.map_or_else(String::new, ToString::to_string),
                        "kernel.fetch.pushdown-fallback",
                    );
                }
            }
        }
        tracing::debug!(
            target: orbital_core_base::logging::ns::RUNTIME_FETCH,
            entity = %entity_type,
            tier,
            "kernel.fetch.tier",
        );
        let FetchPage {
            rows: entities,
            total,
        } = match compiled {
            Some(page) => page,
            None => {
                let mut entities = match id {
                    Some(id) => match self.source.find(entity_type, id) {
                        Ok(Some(v)) if !v.is_null() => vec![(*v).clone()],
                        Ok(_) => Vec::new(),
                        Err(_) if self.io.suspended() => Vec::new(),
                        Err(failure) => return Err(FetchError::Failed(failure)),
                    },
                    None => self
                        .source
                        .list(entity_type)?
                        .iter()
                        .map(|row| (**row).clone())
                        .collect(),
                };
                tracing::debug!(
                    target: orbital_core_base::logging::ns::RUNTIME_FETCH,
                    entity = %entity_type,
                    id = ?id,
                    has_filter = filter.is_some(),
                    limit = ?limit,
                    returned = entities.len(),
                    "fetch",
                );
                // The env-agnostic entity source lists unfiltered, so the declared
                // predicate is applied here, through the shared owner every FetchHandler
                // uses (C-FETCH-FILTER-NOT-APPLIED-BY-ENTITY-SOURCE-HANDLER). The
                // entity's declared `@read` policy (if any) is ANDed in alongside the
                // call-site filter — the un-bypassable half of row visibility.
                let (window_limit, window_offset) = if plain_order.is_some() {
                    (None, None)
                } else {
                    (limit, offset)
                };
                let total = scope_fetched_rows(
                    &mut entities,
                    policy.as_ref(),
                    filter,
                    window_limit,
                    window_offset,
                    ctx,
                    entity_type,
                )
                .map_err(|fault| FetchError::Unevaluated(fault.to_string()))?;
                if let Some(order) = plain_order {
                    entities = page_ordered_rows(entities, order, offset, limit);
                }
                match nearest {
                    Some(nearest) => {
                        let ranked =
                            nearest_rows(entities.into_iter().map(Arc::new).collect(), nearest)?;
                        let rows: Vec<Value> = ranked.iter().map(|row| (**row).clone()).collect();
                        FetchPage {
                            total: rows.len(),
                            rows,
                        }
                    }
                    None => FetchPage {
                        rows: entities,
                        total,
                    },
                }
            }
        };
        Ok(FetchPage {
            rows: entities,
            total,
        })
    }
}

impl FetchHandler for EntitySourceHandler {
    fn suspended(&self) -> bool {
        self.io.awaiting_host()
    }
    fn in_step(&self, step: &dyn orbital_core_eval::evaluator::context::StepLedgerRef) -> Option<Arc<dyn FetchHandler>> {
        self.stepped(step).map(|handler| handler as Arc<dyn FetchHandler>)
    }
    fn fetch(&self, entity_type: &str, query: FetchQuery<'_>, ctx: &BindingContext) -> Result<FetchPage, FetchError> {
        let FetchQuery { id, filter, limit, offset, include } = query;
        let query = OrderedFetchQuery { id, filter, order: None, limit, offset, include, total: RowTotalMode::Exact, nearest: None };
        self.fetch_rows(entity_type, query, ctx)
    }

    fn fetch_ordered(&self, entity_type: &str, query: OrderedFetchQuery<'_>, ctx: &BindingContext) -> Result<FetchPage, FetchError> {
        self.fetch_rows(entity_type, query, ctx)
    }

    fn fetch_row_set(&self, entity_type: &str, asked: RowSetQuery<'_>, ctx: &BindingContext) -> Result<RowSetRef, FetchError> {
        let policy = self.read_policy(entity_type, crate::entity_access::ReadSite::of(ctx))?;
        let bound = self.held_read(&policy.iter().map(crate::entity_access::Policy::value).collect::<Vec<_>>(), ctx)
            .map_err(|fault| FetchError::Unevaluated(fault.to_string()))?;
        let ctx = &*bound;
        let required_fields = self.required_fields_of(entity_type);
        let required = |field: &str| field == "id" || required_fields.contains(field);
        let query = Self::compile_fetch(policy.as_ref(), asked, ctx, &required)
        .map_err(|why| match why {
            NotExpressible::Fault(message) => FetchError::Unevaluated(message),
            why @ NotExpressible::Unbound(_) => FetchError::Unevaluated(why.to_string()),
            why => FetchError::Failed(format!(
                "{entity_type}: `deliver: ids` needs a fetch expressible as a row query ({why})"
            )),
        })?;
        tracing::debug!(
            target: orbital_core_base::logging::ns::RUNTIME_FETCH,
            entity = %entity_type,
            tier = match self.io.query_capabilities_of(entity_type) {
                Some(caps) if query_unsupported_reason(&caps, &query).is_none() => "pushed",
                _ => "compiled",
            },
            "kernel.fetch.tier",
        );
        let page = match self.source.query_ids(entity_type, &query) {
            QueryAnswer::Rows(page) => page,
            QueryAnswer::Declined(reason) => {
                log_store_declined(entity_type, &reason);
                return Err(FetchError::Failed(format!(
                    "{entity_type}: the store cannot answer a fetch by reference ({reason})"
                )));
            }
            QueryAnswer::Failed(message) => return Err(FetchError::Failed(message)),
        };
        Ok(RowSetRef {
            entity_type: entity_type.to_string(),
            ids: page.ids,
            total: page.total,
            query,
        })
    }
}

pub(super) fn log_store_declined(entity_type: &str, reason: &str) {
    tracing::debug!(
        target: orbital_core_base::logging::ns::RUNTIME_FETCH,
        entity = %entity_type,
        reason = %reason,
        "kernel.fetch.store-declined",
    );
}
