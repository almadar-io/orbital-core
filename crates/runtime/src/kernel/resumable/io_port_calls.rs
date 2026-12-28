//! `IoPort`'s service, substrate and stream asks.

use super::*;
use orbital_core_base::os_grants::OsGrants;

/// The rows a commit read: those present, by entity, and every `(entity, id, row)` touched.
type CommitRead = (HashMap<String, RowTable>, Vec<(String, String, Option<Arc<Value>>)>);

/// The arguments of [`IoPort::guest`]; `call` is the operator's own, kept for a deferred answer.
pub(crate) struct GuestDispatch {
    pub(crate) guest: String,
    pub(crate) kernel: GuestKernel,
    pub(crate) targets: Vec<String>,
    pub(crate) event: String,
    pub(crate) payload: Value,
    pub(crate) row: Option<String>,
    pub(crate) grants: OsGrants,
    pub(crate) leg: Option<Value>,
    pub(crate) reply: Option<GuestReply>,
    pub(crate) call: Vec<Value>,
}

impl IoPort {
    /// `batch` when it touches kernel-owned `[runtime]` rows: all of them are written in the kernel's memory
    /// (journaled inside a step); a batch that also touches a host-store entity is refused and writes nothing.
    /// `None` when no op is a `[runtime]` row.
    pub(super) fn local_writes(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
        let local = batch.ops.iter().filter(|op| self.local(op.entity_type())).count();
        if local == 0 {
            return None;
        }
        if local != batch.ops.len() {
            return Some(Err(
                "a write batch cannot mix [runtime] rows, which live in the kernel, with rows of a host store".to_string(),
            ));
        }
        if !self.in_step() {
            return Some(
                self.memory
                    .write_batch(batch)
                    .unwrap_or_else(|| Err("the kernel's row memory has no conditional writes".to_string())),
            );
        }
        Some(match self.ask(|| IoRequest::WriteRows { batch: batch.clone(), collections: self.stores_of_batch(batch) }) {
            Asked::Answer(IoAnswer::Wrote(outcomes)) => outcomes,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        })
    }

    /// Run `batch` here and send its rows as one compare-and-commit (EXEC-STORE-5); a conflict re-reads and
    /// re-runs. Three conflicts fail the write; one during which this kernel's own commit landed is not counted.
    pub(super) fn commit_writes(&self, batch: &RowWriteBatch) -> Result<Vec<RowWriteOutcome>, String> {
        let entities: std::collections::BTreeSet<&str> = batch.ops.iter().map(|op| op.entity_type()).collect();
        let mark_args: Vec<Value> = entities.iter().map(|entity| Value::string(entity.to_string())).collect();
        let mut minted = batch.clone();
        for op in &mut minted.ops {
            if let RowWriteOp::Create { entity_type, data } = op {
                let named = self.with_minted_id(entity_type, data)?.into_owned();
                *data = named;
            }
        }
        let mut conflicts = 0;
        let mut refused: Option<Value> = None;
        loop {
            let before = self.commit_mark(&entities, &mark_args)?;
            let (mut tables, read) = self.read_for_commit(&minted)?;
            // Judged after the re-read, so an own commit answered after the refusal has been counted.
            if let Some(prior) = refused.take() {
                if self.commit_mark(&entities, &mark_args)? == prior {
                    conflicts += 1;
                    if conflicts == 3 {
                        return Err("the rows kept changing".to_string());
                    }
                }
            }
            let outcomes = apply_write_batch_across(&mut tables, &minted, &mut |_| CreateIds::Strict, &mut orbital_core_base::intern::KeyVocabulary::default());
            let rows: Vec<RowCommit> = read
                .iter()
                .map(|(entity, id, before)| {
                    let after = tables.get(entity).and_then(|t| t.get(id));
                    let write = match (before, after) {
                        (Some(_), None) => RowCommitWrite::Delete,
                        (Some(b), Some(a)) if b == a => RowCommitWrite::Keep,
                        (_, Some(a)) => RowCommitWrite::Put { row: (**a).clone() },
                        (None, None) => RowCommitWrite::Keep,
                    };
                    RowCommit { entity_type: entity.clone(), id: id.clone(), expected: before.as_ref().map(|b| (**b).clone()), write }
                })
                .collect();
            for (entity, _, _) in &read {
                self.forget_reads(entity);
            }
            match self.ask(|| IoRequest::CommitRows { rows: rows.clone(), collections: self.stores_of(rows.iter().map(|row| row.entity_type.as_str())) }) {
                Asked::Answer(IoAnswer::Committed(Ok(true))) => {
                    // Sealed, so a replayed step does not count its commit again.
                    self.sealed("store/commit-landed", &mark_args, &mut |_| {
                        let mut marks = self.commit_marks.lock();
                        for entity in &entities {
                            *marks.entry(entity.to_string()).or_default() += 1;
                        }
                        Value::Null
                    })?;
                    return Ok(outcomes);
                }
                Asked::Answer(IoAnswer::Committed(Ok(false))) => refused = Some(before),
                Asked::Answer(IoAnswer::Committed(Err(error))) => return Err(error),
                Asked::Answer(_) | Asked::Withheld => return Err(self.withheld_error()),
            }
        }
    }

    /// This kernel's commit count over `entities`, journaled so a replayed step counts its conflicts as it did.
    fn commit_mark(&self, entities: &std::collections::BTreeSet<&str>, args: &[Value]) -> Result<Value, String> {
        self.sealed("store/commit-mark", args, &mut |_| {
            let marks = self.commit_marks.lock();
            Value::Number(entities.iter().filter_map(|entity| marks.get(*entity)).sum::<u64>() as f64)
        })
    }

    /// The rows `batch` touches, all asked in one park.
    fn read_for_commit(&self, batch: &RowWriteBatch) -> Result<CommitRead, String> {
        let previous = *self.scratch().fetch_group.lock();
        self.set_fetch_group(Some((batch.ops.as_ptr() as usize, usize::MAX)));
        let mut found: Vec<(String, String, Result<Option<Arc<Value>>, String>)> = Vec::new();
        for op in &batch.ops {
            let entity = op.entity_type();
            for id in touched_ids(op).into_iter().filter(|id| !id.is_empty()) {
                if found.iter().any(|(e, i, _)| e == entity && *i == id) {
                    continue;
                }
                let row = self.find(entity, &id);
                found.push((entity.to_string(), id, row));
            }
        }
        self.set_fetch_group(previous);

        let mut tables: HashMap<String, RowTable> = HashMap::new();
        let mut read = Vec::with_capacity(found.len());
        for (entity, id, row) in found {
            let row = row?;
            if let Some(row) = &row {
                tables.entry(entity.clone()).or_default().insert(id.clone(), row.clone());
            }
            read.push((entity, id, row));
        }
        Ok((tables, read))
    }

    /// Send `batch` as one `WriteRows` when the host declared capabilities covering every op; `None` when it
    /// did not (or declined) and nothing was written.
    pub(super) fn push_writes(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
        let source_writes = self.kernel_answers() && {
            let declared = self.write_capabilities.read();
            batch.ops.iter().all(|op| !declared.contains_key(op.entity_type()) && !self.store_bound(op.entity_type()))
        };
        let commits = !source_writes && !batch.ops.is_empty() && batch.ops.iter().all(|op| self.commits(op.entity_type()));
        if commits {
            return Some(self.commit_writes(batch));
        }
        let rekey = batch
            .ops
            .iter()
            .any(|op| matches!(op, RowWriteOp::Rekey { .. }));
        if !source_writes {
            let declared = self.write_capabilities.read();
            for op in batch
                .ops
                .iter()
                .filter(|op| matches!(op, RowWriteOp::Rekey { .. }))
            {
                if declared.get(op.entity_type()).and_then(|c| c.rekey) != Some(true) {
                    return Some(Err("rekey is unsupported by this store".to_string()));
                }
            }
            for op in &batch.ops {
                let entity = op.entity_type();
                let capabilities = match declared.get(entity) {
                    Some(capabilities) => capabilities,
                    None if rekey => {
                        return Some(Err(
                            "write capabilities are missing for a rekey batch".to_string()
                        ))
                    }
                    None => return None,
                };
                let reason = if !capabilities.conditional {
                    Some("not-conditional")
                } else if batch.on_failure == RowWriteFailureMode::Atomic
                    && batch.ops.len() > 1
                    && !capabilities.atomic_batch
                {
                    Some("atomic-batch")
                } else if batch.on_failure == RowWriteFailureMode::Stop
                    && batch.ops.len() > 1
                    && !capabilities.stop_runs
                {
                    Some("stop-run")
                } else {
                    op.guard()
                        .and_then(|g| guard_unsupported_reason(capabilities, g))
                        .map(|r| r.as_str())
                };
                if let Some(reason) = reason {
                    let tag = if rekey {
                        "kernel.write.pushdown-refused"
                    } else {
                        "kernel.write.pushdown-fallback"
                    };
                    self.notice(tag, entity, reason, "");
                    if rekey {
                        return Some(Err(format!(
                            "rekey batch is unsupported by this store: {reason}"
                        )));
                    }
                    return None;
                }
            }
        }
        match self.ask(|| IoRequest::WriteRows {
            batch: batch.clone(),
            collections: self.stores_of_batch(batch),
        }) {
            Asked::Answer(IoAnswer::Wrote(outcomes)) => {
                for op in &batch.ops {
                    self.forget_reads(op.entity_type());
                }
                Some(outcomes)
            }
            Asked::Answer(IoAnswer::WriteUnsupported(detail)) => {
                let entity = batch.ops.first().map_or("", |op| op.entity_type());
                let tag = if rekey {
                    "kernel.write.pushdown-refused"
                } else {
                    "kernel.write.pushdown-fallback"
                };
                self.notice(tag, entity, "host-declined", &detail);
                if rekey {
                    Some(Err(format!(
                        "rekey batch was refused by the host: {detail}"
                    )))
                } else {
                    None
                }
            }
            Asked::Answer(_) | Asked::Withheld => Some(Err(self.withheld_error())),
        }
    }
}

/// A host's page must hold only rows the query's policy admits: a mis-implemented adapter cannot widen what a
/// viewer sees.
pub(super) fn echo_checked(entity_type: &str, query: &RowQuery, page: &RowPage) -> Result<(), String> {
    if let Some(policy) = &query.policy {
        if page.rows.iter().any(|row| !policy.matches(row)) {
            tracing::error!(
                target: orbital_core_base::logging::ns::RUNTIME_FETCH,
                entity = %entity_type,
                "the host returned a row its @read policy rejects"
            );
            return Err(format!(
                "fetch {entity_type}: the host returned a row that the declared @read policy rejects"
            ));
        }
    }
    Ok(())
}

impl ServiceHandler for IoPort {
    fn call(
        &self,
        service: &str,
        method: &str,
        args: &Value,
        key: Option<&str>,
        caller: Option<&ServiceCaller>,
    ) -> Result<Value, String> {
        match self.ask(|| IoRequest::CallService {
            service: service.to_string(),
            method: method.to_string(),
            args: args.clone(),
            key: key.map(|key| self.host_key(key)),
            caller: caller.cloned(),
            record: key.is_none().then(|| self.host_key("")),
            site: self.scratch().site.lock().clone(),
        }) {
            Asked::Answer(IoAnswer::Service(out)) => out,
            Asked::Answer(IoAnswer::ServiceCancelled) => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Cancelled);
                Err(CALL_CANCELLED.to_string())
            }
            Asked::Answer(IoAnswer::ServiceDeferred) => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Deferred);
                *self.scratch().deferred_call.lock() = Some(DeferredCall {
                    operator: "call-service".to_string(),
                    args: vec![Value::string(service.to_string()), Value::string(method.to_string()), args.clone()],
                });
                Ok(Value::Null)
            }
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    fn cancel(&self, key: &str) -> Result<(), String> {
        let host_key = self.host_key(key);
        if self.withdraw_pending_call(&host_key) {
            return Ok(());
        }
        match self.ask(|| IoRequest::CancelCall {
            key: host_key.clone(),
        }) {
            Asked::Answer(IoAnswer::Cancelled(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    fn in_step(&self, step: &dyn StepLedgerRef) -> Option<Arc<dyn ServiceHandler>> {
        Some(Arc::new(self.view(Some(Self::step_of(step)?))))
    }
}

impl IoPort {
    pub(crate) fn page_facts(&self, fields: &[PageFactField]) -> Result<PageFacts, String> {
        match self.ask(|| IoRequest::PageFacts { fields: fields.to_vec() }) {
            Asked::Answer(IoAnswer::PageFacts(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    /// One `browser/prompt` ask. A host that answers it cancelled records the verdict for the kernel's route.
    pub(crate) fn prompt(&self, text: &str, schema: &str, key: Option<&str>) -> Result<String, ModelFailure> {
        match self.ask(|| IoRequest::Prompt {
            text: text.to_string(),
            schema: schema.to_string(),
            key: key.map(|key| self.host_key(key)),
        }) {
            Asked::Answer(IoAnswer::Prompt(out)) => out,
            Asked::Answer(IoAnswer::ServiceCancelled) => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Cancelled);
                Err(ModelFailure::new(ModelFailureKind::Failed, CALL_CANCELLED))
            }
            Asked::Answer(_) | Asked::Withheld => Err(ModelFailure::new(ModelFailureKind::Failed, self.withheld_error())),
        }
    }

    /// One `browser/embed` ask, as [`Self::prompt`].
    pub(crate) fn embed(&self, texts: &[String], key: Option<&str>) -> Result<Vec<Vec<f64>>, ModelFailure> {
        match self.ask(|| IoRequest::Embed { texts: texts.to_vec(), key: key.map(|key| self.host_key(key)) }) {
            Asked::Answer(IoAnswer::Embed(out)) => out,
            Asked::Answer(IoAnswer::ServiceCancelled) => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Cancelled);
                Err(ModelFailure::new(ModelFailureKind::Failed, CALL_CANCELLED))
            }
            Asked::Answer(_) | Asked::Withheld => Err(ModelFailure::new(ModelFailureKind::Failed, self.withheld_error())),
        }
    }

    #[cfg(test)]
    /// One raw `browser/tab-*` ask. A host that answers it cancelled records the verdict for the kernel's route.
    pub(crate) fn tab(&self, ask: &TabAsk, key: Option<&str>) -> Result<Value, TabFailure> {
        match self.ask(|| IoRequest::Tab { ask: ask.clone(), key: key.map(|key| self.host_key(key)) }) {
            Asked::Answer(IoAnswer::Tab(out)) => out,
            Asked::Answer(IoAnswer::ServiceCancelled) => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Cancelled);
                Err(TabFailure::new(TabFailureKind::Failed, CALL_CANCELLED))
            }
            Asked::Answer(_) | Asked::Withheld => Err(TabFailure::new(TabFailureKind::Failed, self.withheld_error())),
        }
    }

    pub(crate) fn secret(&self, name: &str, principal: Option<&str>) -> Result<Option<Secret<String>>, String> {
        match self.ask(|| IoRequest::Secret {
            name: name.to_string(),
            principal: principal.map(str::to_string),
        }) {
            Asked::Answer(IoAnswer::Secret(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    #[cfg(test)]
    pub(crate) fn store_secret(
        &self,
        name: &str,
        value: &str,
        ttl_ms: u64,
        principal: Option<&str>,
    ) -> Result<(), String> {
        match self.ask(|| IoRequest::SecretSet {
            name: name.to_string(),
            value: Secret::new(value.to_string()),
            ttl_ms,
            principal: principal.map(str::to_string),
        }) {
            Asked::Answer(IoAnswer::SecretSet(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    #[cfg(test)]
    pub(crate) fn rotate_secret(&self, name: &str, value: &str, principal: Option<&str>) -> Result<(), String> {
        match self.ask(|| IoRequest::SecretRotate {
            name: name.to_string(),
            value: Secret::new(value.to_string()),
            principal: principal.map(str::to_string),
        }) {
            Asked::Answer(IoAnswer::SecretRotate(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    /// One `os/<op>` ask, journaled. A streaming op, and a keyed op that defers its completion under a declared
    /// route, carries the call site its events dispatch to; the host may answer the latter `ServiceDeferred`.
    pub(crate) fn os(&self, op: OsOp, args: &[Value], key: Option<&str>, principal: Option<&str>, orbital: Option<&str>) -> Result<Value, OsError> {
        let request = || IoRequest::Os {
            op,
            args: args.to_vec(),
            key: key.map(str::to_string),
            site: self.os_site(op, key),
            principal: principal.map(str::to_string),
            orbital: orbital.map(str::to_string),
        };
        let answer = match self.ask(request) {
            Asked::Answer(answer) => answer,
            Asked::Withheld => return Err(OsError::new(OsErrorKind::Io, self.withheld_error())),
        };
        match answer {
            IoAnswer::Os(out) => out
                .map(Secret::into_inner)
                .and_then(|answer| orbital_core_base::os::answer_with_declared_bytes(op, answer)),
            IoAnswer::ServiceDeferred => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Deferred);
                *self.scratch().deferred_call.lock() = Some(DeferredCall { operator: op.name().to_string(), args: args.to_vec() });
                Ok(Value::Null)
            }
            IoAnswer::ServiceCancelled => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Cancelled);
                Err(OsError::new(OsErrorKind::Closed, CALL_CANCELLED))
            }
            _ => Err(OsError::new(OsErrorKind::Io, self.withheld_error())),
        }
    }

    pub(crate) fn peek_call_verdict(&self) -> Option<CallVerdict> {
        *self.scratch().verdict.lock()
    }

    pub(crate) fn os_site(&self, op: OsOp, key: Option<&str>) -> Option<CallSite> {
        let site = self.scratch().site.lock().clone()?;
        let routed = site.emit.success.is_some() || site.emit.failure.is_some();
        ((op.is_stream() && (op != OsOp::StdinRead || key.is_some()))
            || (op.defers_completion() && key.is_some() && routed))
            .then_some(site)
    }

    #[cfg(test)]
    pub(crate) fn clock(&self) -> Result<i64, String> {
        if let Some(clock) = &self.clock {
            return Ok(clock() as i64);
        }
        match self.ask(|| IoRequest::Clock) {
            Asked::Answer(IoAnswer::Clock(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn random(&self, bytes: u32) -> Result<Vec<u8>, String> {
        match self.ask(|| IoRequest::Random { bytes }) {
            Asked::Answer(IoAnswer::Random(out)) => out.map(Secret::into_inner),
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_status(&self, name: &str, principal: Option<&str>) -> Result<crate::credential_admin::CredentialStanding, String> {
        match self.ask(|| IoRequest::CredentialStatus {
            name: name.to_string(),
            principal: principal.map(str::to_string),
        }) {
            Asked::Answer(IoAnswer::CredentialStatus(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_forget(&self, name: &str, principal: Option<&str>) -> Result<(), String> {
        match self.ask(|| IoRequest::CredentialForget {
            name: name.to_string(),
            principal: principal.map(str::to_string),
        }) {
            Asked::Answer(IoAnswer::CredentialForget(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_connect(
        &self,
        grant: crate::credential_admin::CredentialGrant,
    ) -> Result<crate::credential_admin::CredentialStanding, crate::credential_admin::ConnectFailure> {
        use crate::credential_admin::{ConnectFailure, ConnectFailureKind};
        match self.ask(|| IoRequest::CredentialConnect { grant: Box::new(grant) }) {
            Asked::Answer(IoAnswer::CredentialConnect(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(ConnectFailure::new(ConnectFailureKind::Malformed, self.withheld_error())),
        }
    }

    pub(crate) fn credential_store_list(&self) -> Result<Option<StoreListing>, String> {
        match self.ask(|| IoRequest::CredentialStoreList) {
            Asked::Answer(IoAnswer::CredentialStoreList(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_env_tails(&self, names: &[String]) -> Result<crate::credential_admin::EnvTails, String> {
        match self.ask(|| IoRequest::CredentialEnvTails { names: names.to_vec() }) {
            Asked::Answer(IoAnswer::CredentialEnvTails(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_store_write(&self, service: &str, name: &str, value: &str) -> Result<(), String> {
        match self.ask(|| IoRequest::CredentialStoreWrite {
            service: service.to_string(),
            name: name.to_string(),
            value: Secret::new(value.to_string()),
        }) {
            Asked::Answer(IoAnswer::CredentialStoreWrite(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_store_remove(&self, name: &str) -> Result<bool, String> {
        match self.ask(|| IoRequest::CredentialStoreRemove { name: name.to_string() }) {
            Asked::Answer(IoAnswer::CredentialStoreRemove(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_store_rotate(&self) -> Result<RotateCounts, String> {
        match self.ask(|| IoRequest::CredentialStoreRotate) {
            Asked::Answer(IoAnswer::CredentialStoreRotate(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_mode_read(&self) -> Result<Option<String>, String> {
        match self.ask(|| IoRequest::CredentialModeRead) {
            Asked::Answer(IoAnswer::CredentialModeRead(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    pub(crate) fn credential_mode_write(&self, mode: &str) -> Result<String, String> {
        match self.ask(|| IoRequest::CredentialModeWrite { mode: mode.to_string() }) {
            Asked::Answer(IoAnswer::CredentialModeWrite(out)) => out,
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        }
    }

    /// Whether the call being made carries a key and a declared route: the only calls a host can answer later.
    pub(crate) fn keyed_call(&self) -> bool {
        matches!(self.substrate_site(), (Some(_), Some(_)))
    }

    /// Guest work `op` the host runs, journaled: keyed with a declared route the host runs `work` off the dispatch and its
    /// answer arrives as a keyed event of the call site's routes, `Ok(None)`; unkeyed the host answers it in place,
    /// `Ok(Some(answer))`.
    pub(crate) fn guest_work(&self, op: &'static str, work: GuestWorkOnce, call: Vec<Value>) -> Result<Option<Value>, SubstrateFailure> {
        let (key, site) = self.substrate_site();
        self.guest_work_at(op, work, call, key, site)
    }

    /// The routed call site of the `os/*` call in hand, when its declared route names a success or failure event.
    pub(crate) fn routed_os_site(&self) -> Option<CallSite> {
        self.scratch().site.lock().clone().filter(|site| site.emit.success.is_some() || site.emit.failure.is_some())
    }

    /// [`Self::guest_work`] keyed by `key` (an `os/*` call's own host key) at `site`; either missing, it is unkeyed.
    pub(crate) fn guest_work_at(&self, op: &'static str, work: GuestWorkOnce, call: Vec<Value>, key: Option<String>, site: Option<CallSite>) -> Result<Option<Value>, SubstrateFailure> {
        self.guest_work_ask(op, work, call, key, site, None)
    }

    /// [`Self::guest_work`] whose answer also waits for `reply`.
    pub(crate) fn guest_work_replied(&self, op: &'static str, work: GuestWorkOnce, call: Vec<Value>, reply: Option<GuestReply>) -> Result<Option<Value>, SubstrateFailure> {
        let (key, site) = self.substrate_site();
        self.guest_work_ask(op, work, call, key, site, reply)
    }

    fn guest_work_ask(&self, op: &'static str, work: GuestWorkOnce, call: Vec<Value>, key: Option<String>, site: Option<CallSite>, reply: Option<GuestReply>) -> Result<Option<Value>, SubstrateFailure> {
        let (key, site) = match (key, site) {
            (Some(key), Some(site)) => (Some(key), Some(site)),
            _ => (None, None),
        };
        let keyed = key.is_some();
        match self.ask(|| IoRequest::GuestWork { op, work, key, site, reply }) {
            Asked::Answer(IoAnswer::ServiceDeferred) if keyed => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Deferred);
                *self.scratch().deferred_call.lock() = Some(DeferredCall { operator: op.to_string(), args: call });
                Ok(None)
            }
            Asked::Answer(IoAnswer::Substrate(Ok(answer))) if !keyed => Ok(Some(answer)),
            Asked::Answer(IoAnswer::Substrate(Err(failure))) => Err(failure),
            Asked::Answer(_) | Asked::Withheld => Err(SubstrateFailure {
                message: self.withheld_error(),
                errors: Vec::new(),
            }),
        }
    }

    /// One guest session dispatch the host runs, journaled. Keyed (the call carries a key and a declared route), the
    /// host answers deferred and the outcome arrives as a keyed event of the call site's routes, `Ok(None)`; unkeyed, the
    /// host answers the outcome in place, `Ok(Some(answer))`. A host that runs no guest answers a failure.
    pub(crate) fn guest(&self, dispatch: GuestDispatch) -> Result<Option<Value>, SubstrateFailure> {
        let GuestDispatch { guest, kernel, targets, event, payload, row, grants, leg, reply, call } = dispatch;
        let (key, site) = match self.substrate_site() {
            (Some(key), Some(site)) => (Some(key), Some(site)),
            _ => (None, None),
        };
        let keyed = key.is_some();
        match self.ask(|| IoRequest::Guest { guest, kernel: Box::new(kernel), targets, event, payload, row, grants: Box::new(grants), leg, key, site, reply }) {
            Asked::Answer(IoAnswer::ServiceDeferred) if keyed => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Deferred);
                *self.scratch().deferred_call.lock() = Some(DeferredCall { operator: "program/dispatch".to_string(), args: call });
                Ok(None)
            }
            Asked::Answer(IoAnswer::Substrate(Ok(answer))) if !keyed => Ok(Some(answer)),
            Asked::Answer(IoAnswer::Substrate(Err(failure))) => Err(failure),
            Asked::Answer(_) | Asked::Withheld => Err(SubstrateFailure {
                message: self.withheld_error(),
                errors: Vec::new(),
            }),
        }
    }

    /// One cross-unit delivery, journaled. A kernel with no step in flight has no router to hand it to: the
    /// delivery is refused `down`, so the emitter sees it instead of the emit vanishing.
    pub(crate) fn deliver(&self, envelope: &Envelope, site: CallSite) -> DeliverAsk {
        match self.ask(|| IoRequest::Deliver {
            envelope: envelope.clone(),
            key: None,
            site,
        }) {
            Asked::Answer(IoAnswer::Deliver(out)) => DeliverAsk::Answered(out),
            Asked::Answer(_) => DeliverAsk::Answered(Err(DeliverRefusal {
                kind: DeliverRefusalKind::Down,
                id: envelope.id.clone(),
            })),
            Asked::Withheld => DeliverAsk::Suspended,
        }
    }
}

/// What a [`IoPort::deliver`] came back with: the host's answer, or no answer yet (the step is suspended).
pub(crate) enum DeliverAsk {
    Answered(Result<Accepted, DeliverRefusal>),
    Suspended,
}

pub(super) const NO_PORT_HOST: &str = "no port host is configured for this kernel";

impl SubstrateHandler for IoPort {
    fn run(&self, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
        let (key, site) = self.substrate_site();
        match self.ask(|| IoRequest::Substrate {
            op: op.to_string(),
            args: args.to_vec(),
            key,
            site,
            asker: self.asker(),
        }) {
            Asked::Answer(IoAnswer::Substrate(out)) => out,
            Asked::Answer(IoAnswer::ServiceDeferred) => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Deferred);
                *self.scratch().deferred_call.lock() = Some(DeferredCall { operator: op.to_string(), args: args.to_vec() });
                Ok(Value::Null)
            }
            Asked::Answer(_) | Asked::Withheld => Err(SubstrateFailure {
                message: self.withheld_error(),
                errors: Vec::new(),
            }),
        }
    }

    fn in_step(&self, step: &dyn StepLedgerRef) -> Option<Arc<dyn SubstrateHandler>> {
        Some(Arc::new(self.view(Some(Self::step_of(step)?))))
    }
}
