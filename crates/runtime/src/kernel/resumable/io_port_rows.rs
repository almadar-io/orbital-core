//! `IoPort` as the kernel's entity source: row asks.

use super::*;

/// How an ids-only query is answered inside a step.
enum IdsAsk {
    Send,
    /// The store declared capabilities that cannot run it: scan, and notice why.
    Fallback(&'static str),
    /// Nothing declared to push down to: scan without a notice.
    Quiet,
}

/// When a row ask goes to the port's own source instead of the store's answerer.
enum OwnSourceWhen {
    /// No step is in flight, whether or not an answerer is installed.
    NoStep,
    /// No step is in flight and no answerer is installed.
    NoStepNoAnswerer,
}

impl EntitySource for IoPort {
    fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
        match self.find(entity_type, id)? {
            Some(row) => Ok(row),
            None => Err(format!("Entity not found: {entity_type}:{id}")),
        }
    }

    fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
        if self.own_source_answers(OwnSourceWhen::NoStepNoAnswerer) {
            return self.row_at_hand(entity_type, |source| source.find(entity_type, id));
        }
        if let Some(read) = self.read_before(entity_type, id) {
            return Ok(read);
        }
        match self.ask(|| IoRequest::ReadRow {
            entity_type: entity_type.to_string(),
            collection: self.store_of(entity_type),
            id: id.to_string(),
        }) {
            Asked::Answer(IoAnswer::Row(Ok(Value::Null))) => {
                self.remember_read(entity_type, id, None);
                Ok(None)
            }
            Asked::Answer(IoAnswer::Row(row)) => row.map(|r| {
                let row = Arc::new(r);
                self.remember_read(entity_type, id, Some(row.clone()));
                Some(row)
            }),
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
        let update = || RowWriteOp::Update {
            entity_type: entity_type.to_string(),
            id: id.to_string(),
            data: data.clone(),
            guard: None,
        };
        if let Some(outcome) = self.bound_single_write(entity_type, update) {
            return match outcome? {
                RowWriteOutcome::Updated { row, .. } => Ok(row),
                RowWriteOutcome::NotFound => Err(format!("Entity not found: {entity_type}:{id}")),
                other => Err(format!("the store driver answered an update with {other:?}")),
            };
        }
        if self.own_source_answers(OwnSourceWhen::NoStepNoAnswerer) {
            return self.row_at_hand(entity_type, |source| source.write(entity_type, id, data));
        }
        match self.ask(|| IoRequest::WriteRow {
            entity_type: entity_type.to_string(),
            collection: self.store_of(entity_type),
            id: id.to_string(),
            data: data.clone(),
        }) {
            Asked::Answer(IoAnswer::Row(row)) => {
                self.forget_reads(entity_type);
                row
            }
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
        let minted = self.with_minted_id(entity_type, data)?;
        let create = || RowWriteOp::Create { entity_type: entity_type.to_string(), data: minted.as_ref().clone() };
        if let Some(outcome) = self.bound_single_write(entity_type, create) {
            return match outcome? {
                RowWriteOutcome::Created { row } => Ok(row),
                RowWriteOutcome::DuplicateId => Err(format!("Entity already exists: {entity_type}")),
                other => Err(format!("the store driver answered a create with {other:?}")),
            };
        }
        if self.own_source_answers(OwnSourceWhen::NoStepNoAnswerer) {
            return self.row_at_hand(entity_type, |source| source.create(entity_type, data));
        }
        match self.ask(|| IoRequest::CreateRow {
            entity_type: entity_type.to_string(),
            collection: self.store_of(entity_type),
            data: data.clone(),
        }) {
            Asked::Answer(IoAnswer::Row(row)) => {
                self.forget_reads(entity_type);
                row
            }
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
        let delete = || RowWriteOp::Delete { entity_type: entity_type.to_string(), id: id.to_string(), guard: None };
        if let Some(outcome) = self.bound_single_write(entity_type, delete) {
            return match outcome? {
                RowWriteOutcome::Deleted { .. } => Ok(()),
                RowWriteOutcome::NotFound => Err(format!("Entity not found: {entity_type}:{id}")),
                other => Err(format!("the store driver answered a delete with {other:?}")),
            };
        }
        if self.own_source_answers(OwnSourceWhen::NoStepNoAnswerer) {
            return self.row_at_hand(entity_type, |source| source.delete(entity_type, id));
        }
        match self.ask(|| IoRequest::DeleteRow {
            entity_type: entity_type.to_string(),
            collection: self.store_of(entity_type),
            id: id.to_string(),
        }) {
            Asked::Answer(IoAnswer::Deleted(done)) => {
                self.forget_reads(entity_type);
                done
            }
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    fn clear(&self) {
        self.source.clear();
        self.memory.clear();
    }

    fn count(&self) -> Result<usize, String> {
        Ok(self.source.count()? + self.memory.count()?)
    }

    fn held(&self, held: &mut orbital_core_base::held::HeldBytes) {
        self.source.held(held);
        self.memory.held(held);
    }

    fn awaiting(&self) -> bool {
        self.suspended()
    }

    fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
        if self.own_source_answers(OwnSourceWhen::NoStepNoAnswerer) {
            return self.row_at_hand(entity_type, |source| source.list(entity_type));
        }
        match self.ask(|| IoRequest::ListRows {
            entity_type: entity_type.to_string(),
            collection: self.store_of(entity_type),
            limit: None,
        }) {
            Asked::Answer(IoAnswer::Rows(rows)) => rows,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    fn list_limited(&self, entity_type: &str, limit: usize) -> Result<Vec<Arc<Value>>, String> {
        if self.own_source_answers(OwnSourceWhen::NoStep) {
            return self.row_at_hand(entity_type, |source| source.list_limited(entity_type, limit));
        }
        match self.ask(|| IoRequest::ListRows {
            entity_type: entity_type.to_string(),
            collection: self.store_of(entity_type),
            limit: Some(limit),
        }) {
            Asked::Answer(IoAnswer::Rows(rows)) => rows.map(|mut rows| {
                rows.truncate(limit);
                rows
            }),
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    fn scan(
        &self,
        entity_type: &str,
        visit: &mut dyn FnMut(&Arc<Value>) -> ScanControl,
    ) -> Result<(), String> {
        if self.own_source_answers(OwnSourceWhen::NoStep) {
            return self.row_at_hand(entity_type, |source| source.scan(entity_type, visit));
        }
        for row in self.list(entity_type)? {
            if visit(&row) == ScanControl::Stop {
                break;
            }
        }
        Ok(())
    }

    fn query_page(&self, entity_type: &str, query: &RowQuery) -> QueryAnswer<RowPage> {
        if self.own_source_answers(OwnSourceWhen::NoStepNoAnswerer) {
            if self.store_bound(entity_type) {
                return QueryAnswer::Failed(self.store_off_path(entity_type));
            }
            return self.source_for(entity_type).query_page(entity_type, query);
        }
        let capabilities = self.query_capabilities.read().get(entity_type).cloned();
        let sends = match &capabilities {
            Some(capabilities) => match query_unsupported_reason(capabilities, query) {
                Some(reason) => {
                    self.notice("kernel.fetch.pushdown-fallback", entity_type, reason.as_str(), &refused_query(query));
                    false
                }
                None => true,
            },
            None => self.kernel_answers(),
        };
        if sends {
            match self.ask(|| IoRequest::QueryRows {
                entity_type: entity_type.to_string(),
                collection: self.store_of(entity_type),
                query: query.clone(),
                project: RowProjection::Rows,
            }) {
                Asked::Answer(IoAnswer::Page(page)) => {
                    return page
                        .and_then(|page| {
                            echo_checked(entity_type, query, &page)?;
                            Ok(page)
                        })
                        .into()
                }
                Asked::Answer(IoAnswer::QueryUnsupported(detail)) => self.notice(
                    "kernel.fetch.pushdown-fallback",
                    entity_type,
                    "host-declined",
                    &detail,
                ),
                Asked::Answer(_) | Asked::Withheld => {
                    return QueryAnswer::Failed(self.withheld_error())
                }
            }
        }
        let mut run = QueryRun::new(query);
        if let Err(e) = self.fallback_scan(entity_type, capabilities.as_ref(), query, &mut |row| run.visit(row)) {
            return QueryAnswer::Failed(e);
        }
        run.finish().into()
    }

    fn query_ids(&self, entity_type: &str, query: &RowQuery) -> QueryAnswer<RowIdPage> {
        if self.own_source_answers(OwnSourceWhen::NoStep) {
            if self.store_bound(entity_type) {
                return QueryAnswer::Failed(self.store_off_path(entity_type));
            }
            return self.source_for(entity_type).query_ids(entity_type, query);
        }
        let capabilities = self.query_capabilities.read().get(entity_type).cloned();
        let how = match &capabilities {
            Some(capabilities) if capabilities.ids_only == Some(true) => query_unsupported_reason(capabilities, query)
                .map_or(IdsAsk::Send, |r| IdsAsk::Fallback(r.as_str())),
            Some(_) => IdsAsk::Fallback("ids-only"),
            None if self.kernel_answers() => IdsAsk::Send,
            None => IdsAsk::Quiet,
        };
        match how {
            IdsAsk::Quiet => {}
            IdsAsk::Fallback(reason) => self.notice("kernel.fetch.pushdown-fallback", entity_type, reason, &refused_query(query)),
            IdsAsk::Send => match self.ask(|| IoRequest::QueryRows {
                entity_type: entity_type.to_string(),
                collection: self.store_of(entity_type),
                query: query.clone(),
                project: RowProjection::Ids,
            }) {
                Asked::Answer(IoAnswer::IdPage(page)) => return page.into(),
                Asked::Answer(IoAnswer::QueryUnsupported(detail)) => self.notice(
                    "kernel.fetch.pushdown-fallback",
                    entity_type,
                    "host-declined",
                    &detail,
                ),
                Asked::Answer(_) | Asked::Withheld => {
                    return QueryAnswer::Failed(self.withheld_error())
                }
            },
        }
        let mut run = QueryRun::new(query);
        if let Err(e) = self.fallback_scan(entity_type, capabilities.as_ref(), query, &mut |row| run.visit(row)) {
            return QueryAnswer::Failed(e);
        }
        run.finish_ids().into()
    }

    fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
        if self.local(op.entity_type()) {
            let one = RowWriteBatch { ops: vec![op.clone()], on_failure: RowWriteFailureMode::Stop };
            if let Some(written) = self.local_writes(&one) {
                return Some(written.and_then(|mut outcomes| {
                    outcomes.pop().ok_or_else(|| "the kernel answered a write with no outcome".to_string())
                }));
            }
        }
        if !matches!(op, RowWriteOp::Rekey { .. }) {
            if let Some(outcome) = self.bound_single_write(op.entity_type(), || op.clone()) {
                return Some(outcome);
            }
        }
        if self.own_source_answers(OwnSourceWhen::NoStep) {
            if self.store_bound(op.entity_type()) {
                return Some(Err(self.store_off_path(op.entity_type())));
            }
            return self.source.write_where(op).or_else(|| {
                matches!(op, RowWriteOp::Rekey { .. })
                    .then(|| Err("rekey is unsupported by this store".to_string()))
            });
        }
        let batch = RowWriteBatch {
            ops: vec![op.clone()],
            on_failure: RowWriteFailureMode::Stop,
        };
        self.push_writes(&batch).map(|sent| {
            sent.and_then(|mut outcomes| {
                outcomes
                    .pop()
                    .ok_or_else(|| "the host answered a write with no outcome".to_string())
            })
        })
    }

    fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
        if let Some(written) = self.local_writes(batch) {
            return Some(written);
        }
        if self.own_source_answers(OwnSourceWhen::NoStep) {
            if let Some(op) = batch
                .ops
                .iter()
                .find(|op| self.store_bound(op.entity_type()))
            {
                return Some(Err(self.store_off_path(op.entity_type())));
            }
            return self.source.write_batch(batch).or_else(|| {
                batch
                    .ops
                    .iter()
                    .any(|op| matches!(op, RowWriteOp::Rekey { .. }))
                    .then(|| Err("rekey is unsupported by this store".to_string()))
            });
        }
        self.push_writes(batch)
    }

    fn bind_collection(&self, entity_type: &str, collection: &str) {
        self.collections.write().insert(entity_type.to_string(), collection.to_string());
        self.memory.bind_collection(entity_type, collection);
        self.source.bind_collection(entity_type, collection)
    }

    fn declare_indexes(&self, entity_type: &str, indexes: &[orbital_core_base::schema::types::EntityIndex]) {
        self.index_paths.write().insert(entity_type.to_string(), indexes.to_vec());
        self.source.declare_indexes(entity_type, indexes);
        self.memory.declare_indexes(entity_type, indexes);
    }
}

impl IoPort {
    fn own_source_answers(&self, when: OwnSourceWhen) -> bool {
        match when {
            OwnSourceWhen::NoStep => !self.in_step(),
            OwnSourceWhen::NoStepNoAnswerer => self.at_hand(),
        }
    }

    /// A row operation the port's own source runs, except for a store-bound entity, whose rows only a driver answers.
    fn row_at_hand<T>(&self, entity_type: &str, run: impl FnOnce(&dyn EntitySource) -> Result<T, String>) -> Result<T, String> {
        if self.store_bound(entity_type) {
            return Err(self.store_off_path(entity_type));
        }
        run(self.source_for(entity_type))
    }

    /// The rows a query the store could not run is answered over: the store's answer to the query's narrowing
    /// when the store can run that (EXEC-FETCH-1), every row otherwise.
    fn fallback_scan(
        &self,
        entity_type: &str,
        capabilities: Option<&QueryCapabilities>,
        query: &RowQuery,
        visit: &mut dyn FnMut(&Arc<Value>) -> ScanControl,
    ) -> Result<(), String> {
        let narrowed = narrowed_query(query);
        let runnable = capabilities.is_some_and(|c| query_unsupported_reason(c, &narrowed).is_none());
        let parts = if runnable && narrowed != *query {
            vec![narrowed]
        } else {
            capabilities.and_then(|c| member_chunks(c, query)).unwrap_or_default()
        };
        let mut pages = Vec::with_capacity(parts.len());
        for part in &parts {
            match self.ask_narrowed(entity_type, part)? {
                Some(page) => pages.push(page),
                None => return self.scan(entity_type, visit),
            }
        }
        if parts.is_empty() {
            return self.scan(entity_type, visit);
        }
        for row in pages.into_iter().flat_map(|page| page.rows) {
            if matches!(visit(&Arc::new(row)), ScanControl::Stop) {
                break;
            }
        }
        Ok(())
    }

    /// The store's page for a narrowed query, or `None` when it declines it.
    fn ask_narrowed(&self, entity_type: &str, narrowed: &RowQuery) -> Result<Option<RowPage>, String> {
        match self.ask(|| IoRequest::QueryRows {
            entity_type: entity_type.to_string(),
            collection: self.store_of(entity_type),
            query: narrowed.clone(),
            project: RowProjection::Rows,
        }) {
            Asked::Answer(IoAnswer::Page(page)) => {
                let page = page?;
                echo_checked(entity_type, narrowed, &page)?;
                Ok(Some(page))
            }
            Asked::Answer(IoAnswer::QueryUnsupported(detail)) => {
                self.notice("kernel.fetch.pushdown-fallback", entity_type, "host-declined-narrowed", &detail);
                Ok(None)
            }
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }
}

/// The query a capability check refused, as the notice's detail: which leaf or combinator the store lacks.
fn refused_query(query: &RowQuery) -> String {
    serde_json::to_string(query).unwrap_or_else(|e| format!("the query does not serialise: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids_notices(capabilities: Option<QueryCapabilities>) -> Vec<String> {
        let port = IoPort::new(Arc::new(HostAnswered), None, None);
        if let Some(capabilities) = capabilities {
            port.set_query_capabilities("Task", capabilities);
        }
        let view = port.view(Some(StepHandle::mint(Vec::new(), Reads::default(), Asker::default())));
        let _ = view.query_ids("Task", &RowQuery::default());
        let noticed = port.noticed.lock().iter().cloned().collect();
        noticed
    }

    #[test]
    fn an_undeclared_store_scans_ids_without_a_notice() {
        assert!(ids_notices(None).is_empty());
    }

    #[test]
    fn a_store_declaring_no_ids_only_is_noticed() {
        let capabilities = QueryCapabilities {
            leaves: Vec::new(),
            combinators: Vec::new(),
            compare_ops: Vec::new(),
            operator_value_kinds: None,
            orderable_fields: crate::row_query::RowOrderableFields::EveryField,
            window: true,
            exact_total: true,
            ids_only: None,
            nearest: None,
            indexes: None,
            schema: None,
            member_limit: None,
            disjunction_limit: None,
        };
        assert_eq!(ids_notices(Some(capabilities)), ["kernel.fetch.pushdown-fallback\u{1f}Task\u{1f}ids-only"]);
    }
}
