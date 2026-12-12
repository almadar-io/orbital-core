//! Rows addressed by a listener's `per` clause (EXEC-STEP-1a/1b): resolving the key, creating a row on first use,
//! and dropping a row once it is quiet.

use super::*;
use crate::step_replay::PendingAsk;
use orbital_core_base::envelope::DELIVERY_REJECTED;
use std::collections::BTreeMap;

/// A keyed ask the row's step deferred and the host has not completed yet: the routes that end it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct DeferredAsk {
    pub(super) key: String,
    pub(super) routes: Vec<String>,
    pub(super) call: DeferredCall,
    pub(super) seq: u64,
}

/// A drop a delivery owes after its step: `row` of `trait_name`, checked for quiet when it runs. `settled` marks a row
/// whose pending ask the step ended, dropped only while its instance is still held.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::kernel) struct RowDrop {
    pub(super) default_row: String,
    pub(super) trait_name: String,
    pub(super) row: String,
    pub(super) settled: bool,
}

pub(super) const ROW_FRAME_SEPARATOR: char = '\u{1e}';

/// The key a dispatch's path memory (`@prevEvents`, `@prevStates`) is kept under: the trait, or for a keyed row the
/// trait qualified by the row (EXEC-STEP-1).
pub(super) fn memory_scope<'a>(trait_name: &'a str, row: &str, keyed: bool) -> std::borrow::Cow<'a, str> {
    if keyed {
        std::borrow::Cow::Owned(format!("{trait_name}{ROW_FRAME_SEPARATOR}{row}"))
    } else {
        std::borrow::Cow::Borrowed(trait_name)
    }
}
pub(super) const ROW_INIT_EVENT: &str = "INIT";

impl RuntimeKernel {
    fn entity_type_of(&self, trait_name: &str) -> String {
        self.linked_entity_of(trait_name)
            .unwrap_or_else(|| trait_name.to_string())
    }

    /// The row a `per` clause names: its expression over the raw source payload, read as a `when` guard is (EXEC-STEP-1a),
    /// so `@user` is the dispatching session's viewer (EXEC-IDENTITY-1); a non-empty string.
    pub(super) fn resolve_listen_key(
        &self,
        key: &ListenKey,
        source_payload: &Value,
        user: Value,
    ) -> Result<String, String> {
        let ctx = BindingContextBuilder::new()
            .payload(source_payload.clone())
            .user(user)
            .build();
        match Evaluator::new().evaluate(&key.expr, &ctx) {
            Ok(value) => match value.as_str() {
                Some(row) if !row.is_empty() => Ok(row.to_string()),
                _ => Err(format!(
                    "the `per` key evaluated to {value:?}, not a non-empty string"
                )),
            },
            Err(error) => Err(format!("the `per` key did not evaluate: {error}")),
        }
    }

    /// The row a request that names none steps (EXEC-STEP-1a): the row its target's one `per` listen for its event names
    /// over the request's payload, as that listen's delivery would step it. `None` with no such listen, with several that
    /// differ, or with a key that is not a non-empty string.
    pub(super) fn listen_row_of_request(&self, trait_name: &str, event: &str, payload: &Value) -> Option<String> {
        let keys = self.listener_manager.row_keys_for(trait_name, event);
        let [expr] = keys.as_slice() else { return None };
        let reads_user = expr.any_string(|s| s == "@user" || s.starts_with("@user."));
        let user = if reads_user { self.session_user().ok()? } else { Value::Null };
        let key = ListenKey { expr: expr.clone(), emitter: String::new() };
        self.resolve_listen_key(&key, payload, user).ok()
    }

    /// A viewer's request to a program-wide trait's input that one `per` listen keys, as that listen's delivery (EXEC-STEP-1a,
    /// EXEC-DIST-9): it steps the row the listen names on the program-wide instance, working for the viewer.
    pub(super) fn program_request_delivery(&self, trait_name: &str, event: &str, payload: &Value) -> Option<CascadeItem> {
        let keys = self.listener_manager.row_keys_for(trait_name, event);
        tracing::debug!(
            target: "almadar:runtime:request-row",
            trait_name, event, session = ?self.thread_session(), program_wide = self.program_wide(trait_name), per_keys = keys.len(),
            "request:program-delivery?"
        );
        let asker = self.thread_session()?;
        if self.effect_executor.environment().is_client()
            || !self.program_wide(trait_name)
            || orbital_core_base::events::is_bus_excluded_event(event)
        {
            return None;
        }
        let [expr] = keys.as_slice() else { return None };
        let shared = Arc::new(payload.clone());
        Some(CascadeItem {
            trait_name: trait_name.to_string(),
            event: event.to_string(),
            payload: Arc::clone(&shared),
            payload_digest: None,
            delivery: Arc::new(crate::effects::response::delivery_record_value(event, payload, &self.emit_source(trait_name))),
            source_payload: shared,
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: Some(ListenKey { expr: expr.clone(), emitter: trait_name.to_string() }),
            row: None,
            asker: Some(asker),
            own: false,
        })
    }

    /// The row an addressed dispatch (`program/dispatch` naming `Orbital.Trait.EVENT`) steps (EXEC-STEP-1a): the row its
    /// input's one `per` listen names over the payload, as a listen delivery would step it, else the singleton.
    pub fn addressed_dispatch_row(&self, trait_name: &str, event: &str, payload: &Value) -> String {
        self.listen_row_of_request(trait_name, event, payload)
            .unwrap_or_else(|| crate::process_result::RUNTIME_SINGLETON.to_string())
    }

    /// Whether `trait_name`'s entity holds no row `row` yet: a seed naming it makes it and runs `INIT` once.
    pub(super) fn keyed_row_absent(&self, trait_name: &str, row: &str) -> Result<bool, Fault> {
        let found = self.entity_source.find(&self.entity_type_of(trait_name), row);
        if self.io.suspended() {
            return Err(Fault::Suspended);
        }
        Ok(found.map_err(KernelError::Internal)?.is_none())
    }

    /// Whether `trait_name` holds no instance for `row` in the current session yet.
    pub(super) fn keyed_instance_missing(&self, trait_name: &str, row: &str) -> bool {
        self.get_state(trait_name, Some(row)).is_none()
    }

    /// Create the row of `trait_name`'s entity named `row` (its `id` is the key, every other field a declared
    /// default) unless the entity already holds it.
    pub(super) fn create_keyed_row(&self, trait_name: &str, row: &str) -> Result<(), Fault> {
        let entity_type = self.entity_type_of(trait_name);
        let found = self.entity_source.find(&entity_type, row);
        if self.io.suspended() {
            return Err(Fault::Suspended);
        }
        if found.map_err(KernelError::Internal)?.is_some() {
            return Ok(());
        }
        let id: ValueMap = ValueMap::from_iter([("id".into(), Value::string(row.to_string()))]);
        let created = self.entity_source.create(&entity_type, &Value::object(id));
        if self.io.suspended() {
            return Err(Fault::Suspended);
        }
        created.map_err(KernelError::Internal)?;
        Ok(())
    }

    /// Queue the `DELIVERY_REJECTED` of a delivery whose key was refused for the emitter's declared listeners.
    pub(super) fn refuse_key(
        &self,
        item: &CascadeItem,
        key: &ListenKey,
        reason: &str,
        out: &mut Vec<CascadeItem>,
    ) -> Result<(), KernelError> {
        self.refuse_key_of(&item.trait_name, &item.event, &key.emitter, reason, out).map(|_| ())
    }

    /// [`Self::refuse_key`] by name: the `DELIVERY_REJECTED` payload queued for `emitter`'s listeners, or the refusal
    /// when it declares none.
    pub(super) fn refuse_key_of(
        &self,
        trait_name: &str,
        event: &str,
        emitter: &str,
        reason: &str,
        out: &mut Vec<CascadeItem>,
    ) -> Result<Value, KernelError> {
        let refused = self.key_refusal(trait_name, event);
        let before = out.len();
        let source = self.emit_source(emitter);
        let payload = refused.payload();
        self.collect_listener_targets(&source, emitter, DELIVERY_REJECTED, &payload, &[], out);
        if out.len() == before {
            return Err(KernelError::PayloadInvalid(format!(
                "delivery of '{}' to {} refused ({}, envelope {}): {reason}; no trait listens for {DELIVERY_REJECTED}",
                refused.event,
                trait_name,
                refused.reason.as_str(),
                refused.id,
            )));
        }
        Ok(payload)
    }

    fn non_default_fields(entity: &SharedEntity) -> BTreeMap<String, Value> {
        entity
            .fields()
            .into_iter()
            .flat_map(|fields| fields.iter())
            .filter(|(name, value)| name.as_str() != "id" && !value.is_null())
            .map(|(name, value)| (name.to_string(), (**value).clone()))
            .collect()
    }

    /// Whether the row of `trait_name` named `row` is quiet (EXEC-STEP-1b): its trait is in `initial`, its fields
    /// are the declared defaults, and it has no held delivery and no deferred ask. A tick never keeps a row: ticks run over the rows that exist
    /// (EXEC-TICK-5), so dropping the row ends its ticks.
    pub(super) fn keyed_row_is_quiet(&self, trait_name: &str, row: &str) -> bool {
        let Some(def) = self
            .registry
            .trait_definitions
            .read()
            .get(trait_name)
            .cloned()
        else {
            return false;
        };
        let entity_type = self.entity_type_of(trait_name);
        let entity = self.read_trait_entity(trait_name, &entity_type, row);
        self.row_quiet(&def, &entity_type, row, &self.current_state_name(trait_name, Some(row)), &entity)
    }

    /// Whether keyed `row` in `state` holding `entity` is quiet (EXEC-STEP-1b): its trait in its initial state, nothing
    /// held or deferred for it, and its fields the declared defaults.
    pub(super) fn row_quiet(&self, def: &TraitDefinition, entity_type: &str, row: &str, state: &str, entity: &SharedEntity) -> bool {
        let initial = orbital_core_eval::state_machine::core::StateMachineCore::get_trait_initial_state(def);
        if initial != Some(state) {
            return false;
        }
        if self.mount.read().held.get(&def.name).is_some_and(|held| held.iter().any(|i| i.row.as_deref() == Some(row))) {
            return false;
        }
        if self.deferred_asks.read().get(&(def.name.clone(), self.session_eid(row))).is_some_and(|asks| !asks.is_empty()) {
            return false;
        }
        let defaults = self.registry.entity_defaults.read().get(entity_type).cloned().unwrap_or_default();
        Self::non_default_fields(entity) == Self::non_default_fields(&defaults)
    }

    /// The envelope `trait_name` stamps on the emits of its step on `row`: the trait's own, plus the row when it is keyed.
    pub(super) fn emit_source_on(&self, trait_name: &str, row: &str) -> BusEventSource {
        let mut source = self.emit_source(trait_name);
        if self.is_keyed_row(trait_name, row) {
            source.instance_key = Some(row.to_string());
        }
        source
    }

    /// Whether `row` of `trait_name` is addressed by key: its trait has a `per` listener and `row` is not the singleton.
    pub(super) fn is_keyed_row(&self, trait_name: &str, row: &str) -> bool {
        row != RUNTIME_SINGLETON && self.listener_manager.is_keyed(trait_name)
    }

    /// Drop the row once the dispatch has nothing more queued for it and it is quiet (EXEC-STEP-1b).
    pub(super) fn drop_quiet_row(
        &self,
        queued_in: &[&[CascadeItem]],
        queue: &VecDeque<CascadeItem>,
        default_row: &str,
        trait_name: &str,
        row: &str,
    ) -> Result<(), Fault> {
        let on_row = |i: &CascadeItem| {
            i.trait_name == trait_name && i.row.as_deref().unwrap_or(default_row) == row
        };
        let queued =
            queue.iter().any(on_row) || queued_in.iter().any(|items| items.iter().any(on_row));
        if queued || !self.keyed_row_is_quiet(trait_name, row) {
            return Ok(());
        }
        self.drop_keyed_row(trait_name, row)
    }

    /// EXEC-STORE-4: the frame of a store ask ends once the kernel has read the driver's answer. Every trait instance
    /// held under the ask's key goes now; one still waiting on deferred I/O goes when that settles.
    pub(super) fn retire_store_ask(&self, key: &str) {
        let _program = self.enter_program_session();
        let holders: Vec<String> = self
            .state_manager
            .read()
            .get_instances_for_entity(key)
            .into_iter()
            .map(|state| state.trait_name.clone())
            .collect();
        let mut waiting = false;
        for trait_name in holders {
            if self.has_deferred_asks(&trait_name, key) {
                waiting = true;
                continue;
            }
            if let Err(fault) = self.drop_keyed_row(&trait_name, key) {
                let error = match fault {
                    Fault::Kernel(error) => error.to_string(),
                    Fault::Suspended => "it waits on the host".to_string(),
                };
                tracing::warn!(key, trait_name, error, "kernel: an answered store ask's frame could not be dropped");
            }
        }
        if waiting {
            self.retired_store_asks.write().insert(key.to_string());
        }
    }

    fn has_deferred_asks(&self, trait_name: &str, row: &str) -> bool {
        self.deferred_asks
            .read()
            .get(&(trait_name.to_string(), self.session_eid(row)))
            .is_some_and(|asks| !asks.is_empty())
    }

    /// A trait of an answered store ask whose deferred I/O settled: it goes, and the ask is forgotten with its last one.
    fn drop_retired_ask_row(&self, trait_name: &str, row: &str) -> Result<(), Fault> {
        if self.has_deferred_asks(trait_name, row) {
            return Ok(());
        }
        if self.state_manager.read().get_state(trait_name, Some(row)).is_some() {
            self.drop_keyed_row(trait_name, row)?;
        }
        if self.state_manager.read().get_instances_for_entity(row).is_empty() {
            self.retired_store_asks.write().remove(row);
        }
        Ok(())
    }

    /// Drop the row of `trait_name` named `row`: its state, frame and entity row. The entity row stays while another
    /// session still holds an instance of it.
    pub(super) fn drop_keyed_row(&self, trait_name: &str, row: &str) -> Result<(), Fault> {
        let entity_type = self.entity_type_of(trait_name);
        let state_key = self.state_key(Some(row));
        let held_elsewhere = self
            .state_manager
            .read()
            .get_instances_for_trait(trait_name)
            .iter()
            .any(|state| {
                state.entity_id.as_deref() != state_key.as_deref()
                    && state
                        .entity_id
                        .as_deref()
                        .is_some_and(|eid| eid.split(SESSION_SEPARATOR).next() == Some(row))
            });
        // The host ask comes before any change to the kernel's own state: a drop that parks on it replays from the
        // state it started in and asks what it asked (EXEC-STEP-7).
        let deleted = if held_elsewhere {
            Ok(())
        } else {
            self.entity_source.delete(&entity_type, row)
        };
        if self.io.suspended() {
            return Err(Fault::Suspended);
        }
        let frame = self.row_frame_key(trait_name, row);
        self.removed_rows
            .write()
            .push((self.thread_session().map(|s| s.to_string()), frame));
        self.state_manager
            .write()
            .remove_trait_instance(trait_name, state_key.as_deref());
        let slot = self.frame_slot(trait_name, &entity_type, row);
        self.frames.write().remove(&slot);
        if self.shared_intrinsic_fields(&entity_type).is_some() {
            self.frames.write().remove(&self.own_frame_slot(trait_name, row));
        }
        self.carried_rows.write().remove(&slot);
        if self.thread_session().is_none() {
            self.forget_row_asker(trait_name, row);
        }
        deleted.map_err(KernelError::Internal)?;
        Ok(())
    }

    /// The frame a step of `trait_name` on `row` writes: the trait's own, or for a keyed row the trait's qualified by it.
    pub(super) fn row_frame_key(&self, trait_name: &str, row: &str) -> String {
        let frame = self.trait_frame_key(trait_name);
        if self.is_keyed_row(trait_name, row) {
            format!("{frame}{ROW_FRAME_SEPARATOR}{row}")
        } else {
            frame
        }
    }

    /// The frame a step of `trait_name` on `row` writes its `@intrinsic` fields of a `[shared]` entity to: the trait's own.
    pub(super) fn own_row_frame_key(&self, trait_name: &str, row: &str) -> String {
        if self.is_keyed_row(trait_name, row) {
            format!("{trait_name}{ROW_FRAME_SEPARATOR}{row}")
        } else {
            trait_name.to_string()
        }
    }

    /// The `@intrinsic` field names of the `[shared]` entity `trait_name` is bound to, when it has any.
    pub(super) fn trait_shared_intrinsic(&self, trait_name: &str) -> Option<Vec<String>> {
        let defs = self.registry.trait_definitions.read();
        let entity_type = defs
            .get(trait_name)
            .and_then(|d| d.linked_entity.as_deref())
            .unwrap_or(trait_name);
        self.shared_intrinsic_fields(entity_type)
    }

    /// The keyed rows the current session dropped since its client was last told, as frames to remove (EXEC-DIST-7).
    pub(super) fn take_removed_rows(&self) -> Vec<String> {
        let session = self.thread_session().map(|s| s.to_string());
        let mut removed = self.removed_rows.write();
        let (mine, rest): (Vec<_>, Vec<_>) =
            removed.drain(..).partition(|(owner, _)| *owner == session);
        *removed = rest;
        mine.into_iter().map(|(_, frame)| frame).collect()
    }

    /// Record a keyed ask the step in flight deferred, to be ended by an event of `routes` carrying its `key`.
    pub(super) fn note_deferred_ask(&self, key: Option<&str>, routes: Vec<String>) {
        let call = self.io.take_deferred_call();
        let Some(key) = key else { return };
        let Some((trait_name, _)) = self.step.step_site.read().clone() else {
            return;
        };
        let row = self
            .step
            .step_frame
            .read()
            .clone()
            .unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
        let Some(call) = call else {
            tracing::error!(key, "kernel: a deferred ask carries no call");
            return;
        };
        let mut asks = self.deferred_asks.write();
        let list = asks
            .entry((trait_name, self.session_eid(&row)))
            .or_default();
        if !list
            .iter()
            .any(|ask| ask.key == key && ask.routes == routes)
        {
            let seq = self
                .deferred_seq
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            list.push(DeferredAsk {
                key: key.to_string(),
                routes,
                call,
                seq,
            });
        }
    }

    /// The keyed asks the host deferred and no event has ended yet, in the order they were recorded.
    pub fn pending_asks(&self) -> Vec<PendingAsk> {
        self.pending_asks_since(0)
    }

    /// The position the next deferred ask will take; asks recorded from here on are [`Self::pending_asks_since`] it.
    pub fn deferred_asks_mark(&self) -> u64 {
        self.deferred_seq.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The pending asks recorded at or after `mark`, in the order they were recorded.
    pub fn pending_asks_since(&self, mark: u64) -> Vec<PendingAsk> {
        let asks = self.deferred_asks.read();
        let mut pending: Vec<(u64, PendingAsk)> = asks
            .iter()
            .flat_map(|((trait_name, _), list)| {
                list.iter().filter(move |ask| ask.seq >= mark).map(move |ask| {
                    (
                        ask.seq,
                        PendingAsk {
                            trait_name: trait_name.clone(),
                            operator: ask.call.operator.clone(),
                            args: ask.call.args.clone(),
                            key: ask.key.clone(),
                        },
                    )
                })
            })
            .collect();
        pending.sort_by_key(|(seq, _)| *seq);
        pending.into_iter().map(|(_, ask)| ask).collect()
    }

    /// The deferred asks named by `keys` end, as `cancel-call` of those keys ends them on the host: a row left with
    /// none is checked for quiet when the step that cancelled them is over.
    pub(super) fn end_asks_of_keys(&self, keys: &[&str]) {
        let emptied = {
            let mut asks = self.deferred_asks.write();
            let mut emptied = Vec::new();
            for (slot, list) in asks.iter_mut() {
                let before = list.len();
                list.retain(|ask| !keys.contains(&ask.key.as_str()));
                if list.is_empty() && before > 0 {
                    emptied.push(slot.clone());
                }
            }
            asks.retain(|_, list| !list.is_empty());
            emptied
        };
        self.queue_quiet_checks(emptied);
    }

    /// A keyed ask of `row` ended outside any dispatch, as a stream does when its source ends and the host closes the
    /// key: its record goes, and the row is dropped if that leaves it quiet (EXEC-STEP-1b).
    pub fn end_keyed_ask(&self, trait_name: &str, row: &str, key: &str) -> Result<(), KernelError> {
        let _lane = self
            .lane
            .enter(None)
            .map_err(|e| KernelError::Internal(e.to_string()))?;
        self.end_asks_of_row_key(trait_name, row, super::resumable::program_call_key(key));
        self.drop_settled_rows(&[], &VecDeque::new(), RUNTIME_SINGLETON)
            .map_err(|fault| match fault {
                Fault::Kernel(error) => error,
                Fault::Suspended => KernelError::Internal(
                    "the end of a keyed ask suspended outside a dispatch".to_string(),
                ),
            })
    }

    /// The row of `trait_name` named `row` lost its last deferred ask outside a step of its own.
    pub(super) fn end_asks_of_row_key(&self, trait_name: &str, row: &str, key: &str) {
        let slot = (trait_name.to_string(), self.session_eid(row));
        let emptied = {
            let mut asks = self.deferred_asks.write();
            let Some(list) = asks.get_mut(&slot) else {
                return;
            };
            let before = list.len();
            list.retain(|ask| ask.key != key);
            let emptied = list.is_empty() && before > 0;
            if list.is_empty() {
                asks.remove(&slot);
            }
            emptied
        };
        if emptied {
            self.queue_quiet_checks(vec![slot]);
        }
    }

    fn queue_quiet_checks(&self, slots: Vec<(String, String)>) {
        let mut checks = self.settled_rows.write();
        for (trait_name, eid) in slots {
            let row = eid.split(SESSION_SEPARATOR).next().unwrap_or_default();
            if self.session_eid(row) == eid
                && !checks.iter().any(|(t, r)| *t == trait_name && r == row)
            {
                checks.push((trait_name, row.to_string()));
            }
        }
    }

    /// Drop each row whose pending ask ended during the step that just ran, if it is now quiet (EXEC-STEP-1b).
    pub(super) fn drop_settled_rows(
        &self,
        queued_in: &[&[CascadeItem]],
        queue: &VecDeque<CascadeItem>,
        default_row: &str,
    ) -> Result<(), Fault> {
        for drop in self.row_drops_after(None, default_row) {
            self.run_row_drop(queued_in, queue, &drop)?;
        }
        Ok(())
    }

    /// The drops a delivery owes once its step is over, in the order they run: the quiet check of the row it stepped
    /// (`quiet`), then each row whose pending ask the step ended. Each is its own unit of the dispatch, so one that
    /// parks on the host replays alone (EXEC-STEP-7).
    pub(super) fn row_drops_after(&self, quiet: Option<(&str, &str)>, default_row: &str) -> VecDeque<RowDrop> {
        let settled = std::mem::take(&mut *self.settled_rows.write());
        quiet
            .map(|(trait_name, row)| (trait_name.to_string(), row.to_string(), false))
            .into_iter()
            .chain(settled.into_iter().map(|(trait_name, row)| (trait_name, row, true)))
            .map(|(trait_name, row, settled)| RowDrop { default_row: default_row.to_string(), trait_name, row, settled })
            .collect()
    }

    /// Run one owed drop: the row goes when nothing more is queued for it and it is quiet.
    pub(super) fn run_row_drop(
        &self,
        queued_in: &[&[CascadeItem]],
        queue: &VecDeque<CascadeItem>,
        drop: &RowDrop,
    ) -> Result<(), Fault> {
        if self.retired_store_asks.read().contains(&drop.row) {
            return self.drop_retired_ask_row(&drop.trait_name, &drop.row);
        }
        if drop.settled && (!self.is_keyed_row(&drop.trait_name, &drop.row) || self.keyed_instance_missing(&drop.trait_name, &drop.row)) {
            return Ok(());
        }
        self.drop_quiet_row(queued_in, queue, &drop.default_row, &drop.trait_name, &drop.row)
    }

    /// An event of `trait_name` on `row` ends the deferred asks it answers.
    pub(super) fn settle_deferred_asks(
        &self,
        trait_name: &str,
        row: &str,
        event: &str,
        payload: &Value,
    ) {
        if self.deferred_asks.read().is_empty() {
            return;
        }
        let mut asks = self.deferred_asks.write();
        let slot = (trait_name.to_string(), self.session_eid(row));
        let Some(list) = asks.get_mut(&slot) else {
            return;
        };
        let key = payload
            .get_path("key")
            .and_then(|k| k.as_str().map(str::to_string));
        list.retain(|ask| {
            !(ask.routes.iter().any(|r| r == event) && key.as_deref() == Some(ask.key.as_str()))
        });
        if list.is_empty() {
            asks.remove(&slot);
            drop(asks);
            if self.retired_store_asks.read().contains(row) {
                self.queue_quiet_checks(vec![slot]);
            }
        }
    }
}
