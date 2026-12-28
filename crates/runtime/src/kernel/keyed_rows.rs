//! Rows addressed by a listener's `per` clause (EXEC-STEP-1a/1b): resolving the key, creating a row on first use,
//! and dropping a row once it is quiet.

use super::*;
use crate::step_replay::PendingAsk;
use orbital_core_base::envelope::DELIVERY_REJECTED;
use std::collections::BTreeMap;

/// Whether a completion naming `key` answers the ask recorded as `recorded`: by the host key it was handed, or by the
/// program's own key when the host names that.
fn names_ask(recorded: &str, key: &str) -> bool {
    recorded == key || (super::resumable::host_call_parts(key).is_none() && super::resumable::program_call_key(recorded) == key)
}

/// A keyed ask the row's step deferred and the host has not completed yet: the routes that end it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct DeferredAsk {
    /// The call as the host identifies it ([`super::resumable::host_call_key`]); a keyless call's program key is empty.
    pub(super) key: String,
    /// Its outcomes are items: they step only the process that holds it.
    pub(super) stream: bool,
    pub(super) routes: Vec<String>,
    /// The one of `routes` that reports the call failed.
    pub(super) failure: Option<String>,
    pub(super) call: DeferredCall,
    pub(super) seq: u64,
    pub(super) program: bool,
    /// The outside request the asking step served addressed these traits; its completion is judged the same.
    pub(super) posted_to: Option<std::sync::Arc<[String]>>,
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

    fn non_default_fields(entity: &SharedEntity) -> BTreeMap<String, Value> {
        entity
            .fields()
            .into_iter()
            .flat_map(|fields| fields.iter())
            .filter(|(name, value)| name.as_str() != "id" && !value.is_null())
            .map(|(name, value)| (name.to_string(), (**value).clone()))
            .collect()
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
        row != RUNTIME_SINGLETON && self.program().listeners.is_keyed(trait_name)
    }

    /// What names the process of a keyed row of `trait_name`: its entity when that is `[shared]`, else the trait.
    pub(super) fn row_owner(&self, trait_name: &str) -> std::sync::Arc<str> {
        let program = self.program();
        let entity = program.trait_definitions.get(trait_name).and_then(|d| d.linked_entity.as_deref()).unwrap_or(trait_name);
        if self.entity_is_shared(entity) {
            entity.into()
        } else {
            trait_name.into()
        }
    }

    /// Whether a live instance of any trait linked to `entity_type` holds `row`, `trait_name`'s own in `own` aside.
    fn entity_row_still_held(&self, trait_name: &str, entity_type: &str, row: &str, own: Option<ProcessRef<'_>>) -> bool {
        let program = self.program();
        self.records.row_held_by_another_instance(row, own.map(|process| (process, trait_name)), |other| {
            dispatch_scope::linked_to(program.trait_definitions.get(other), other, entity_type)
        })
    }

    /// Forget the frames and the carried row of `trait_name`'s instance `row` in the record of `process`.
    fn forget_row_frames(&self, process: ProcessRef<'_>, trait_name: &str, entity_type: &str, row: &str) {
        let key = self.frame_key_for(trait_name, entity_type).into_owned();
        let own = self.shared_intrinsic_fields(entity_type).is_some();
        self.records.remove_row_frames(process, &key, trait_name, row, own);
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
        let defs = self.program().trait_definitions.clone();
        let entity_type = defs
            .get(trait_name)
            .and_then(|d| d.linked_entity.as_deref())
            .unwrap_or(trait_name);
        self.shared_intrinsic_fields(entity_type)
    }

    /// The call `host_key` names will step nothing: its record goes. The one release of such a record; it never waits.
    pub(crate) fn release_ask(&self, host_key: &str) {
        let Some(([_, trait_name, row], _)) = super::resumable::host_call_parts(host_key) else { return };
        let row = if row.is_empty() { RUNTIME_SINGLETON } else { row };
        let session = super::resumable::call_key_session(host_key).flatten();
        if let Err(error) = self.host_turn(session).end_ask_sent(trait_name, row, host_key, false) {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, key = %host_key, %error, "a call's record could not be released");
        }
    }

    /// [`Self::release_ask`] of a keyless call, which no host names. A program step's key names the viewer it worked
    /// for, or nobody.
    pub(crate) fn release_keyless(&self, session: Option<&str>, trait_name: &str, row: &str, program: bool) {
        let named = super::resumable::site_call_key(session, trait_name, row, "");
        let held = self.records.all_deferred().iter().any(|(owner, ask)| owner == trait_name && ask.key == named);
        match program && !held {
            true => self.release_ask(&super::resumable::site_call_key(None, trait_name, row, "")),
            false => self.release_ask(&named),
        }
    }

    /// [`Self::release_ask`] for a completion refused before its step; a refused item leaves its stream open.
    pub(crate) fn release_refused(&self, site: &crate::resumable::CallSite, host_key: &str, event: &str) {
        if site.emit.on_message.as_deref() != Some(event) {
            self.release_ask(host_key);
        }
    }

    /// The keyed asks the host deferred and no event has ended yet, in the order they were recorded.
    pub fn pending_asks(&self) -> Vec<PendingAsk> {
        self.pending_asks_since(0)
    }

    /// Whether a program step deferred every pending ask `host_key` names on `trait_name`; false when none is pending.
    pub(crate) fn deferred_ask_is_programs(&self, trait_name: &str, host_key: &str) -> bool {
        let mut asks = self.records.all_deferred().into_iter().filter(|(owner, ask)| owner == trait_name && names_ask(&ask.key, host_key)).peekable();
        asks.peek().is_some() && asks.all(|(_, ask)| ask.program)
    }

    /// Whether the keyed ask `host_key` of `trait_name` was made by a step of a trait an outside request addressed: the
    /// deferred record, else the parked context of an ask whose completion came before its flight resumed.
    pub(crate) fn completion_is_outside(&self, trait_name: &str, host_key: &str) -> bool {
        use super::viewer_scope::addresses;
        self.records.all_deferred().iter().any(|(owner, ask)| owner == trait_name && names_ask(&ask.key, host_key) && addresses(ask.posted_to.as_ref(), trait_name))
            || (crate::resumable::host_call_parts(host_key).is_some_and(|([_, asker, _], _)| asker == trait_name)
                && self.session_lives.ask_identities.read().get(host_key).is_some_and(|asked| addresses(asked.posted_to(), trait_name)))
    }

    /// The position the next deferred ask will take; asks recorded from here on are [`Self::pending_asks_since`] it.
    pub fn deferred_asks_mark(&self) -> u64 {
        self.deferred_seq.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The pending asks recorded at or after `mark`, in the order they were recorded.
    pub fn pending_asks_since(&self, mark: u64) -> Vec<PendingAsk> {
        let mut pending: Vec<(u64, PendingAsk)> = self
            .records
            .all_deferred()
            .into_iter()
            .filter(|(_, ask)| ask.seq >= mark && !super::resumable::program_call_key(&ask.key).is_empty())
            .map(|(trait_name, ask)| (ask.seq, PendingAsk { trait_name, operator: ask.call.operator, args: ask.call.args, key: super::resumable::program_call_key(&ask.key).to_string() }))
            .collect();
        pending.sort_by_key(|(seq, _)| *seq);
        pending.into_iter().map(|(_, ask)| ask).collect()
    }

    /// [`Self::row_drops_after`] with the `settled` rows the step's kernel gave up.
    pub(super) fn row_drops_of(quiet: Option<(&str, &str)>, settled: Vec<(String, String)>, default_row: &str) -> VecDeque<RowDrop> {
        quiet
            .map(|(trait_name, row)| (trait_name.to_string(), row.to_string(), false))
            .into_iter()
            .chain(settled.into_iter().map(|(trait_name, row)| (trait_name, row, true)))
            .map(|(trait_name, row, settled)| RowDrop { default_row: default_row.to_string(), trait_name, row, settled })
            .collect()
    }
}

impl crate::kernel::Turn<'_> {
    /// The row a `per` clause names: its expression over the raw source payload, read in the one step context a `when`
    /// guard reads (EXEC-STEP-1a) for the listener `trait_name` in its initial state, so `@user` is the dispatching
    /// session's viewer (EXEC-IDENTITY-1); a non-empty string.
    pub(super) fn resolve_listen_key(
        &self,
        key: &ListenKey,
        trait_name: &str,
        source_payload: &Value,
        user: Value,
    ) -> Result<String, String> {
        let Some(trait_def) = self.program().trait_definitions.get(trait_name).cloned() else {
            return Err(format!("the `per` key's listener `{trait_name}` is not registered"));
        };
        let Some(initial) = orbital_core_eval::state_machine::core::StateMachineCore::get_trait_initial_state(&trait_def) else {
            return Err(format!("internal: the registered trait `{trait_name}` has no initial state"));
        };
        let ctx = self.step_context(self.step_facts(&trait_def, None, initial, source_payload.clone(), &user, self.stamp_now()));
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
        let keys = self.program().listeners.row_keys_for(trait_name, event);
        let [expr] = keys.as_slice() else { return None };
        let reads_user = expr.any_string(|s| s == "@user" || s.starts_with("@user."));
        let user = if reads_user { self.arm_user_value(None, None).ok()? } else { Value::Null };
        let key = ListenKey { expr: expr.clone(), emitter: String::new() };
        self.resolve_listen_key(&key, trait_name, payload, user).ok()
    }

    /// The deliveries a posted message is to `trait_name`'s input `event` when a `per` listen hears it (EXEC-STEP-1a, EXEC-DIST-17):
    /// the program's own listens applied to what the browser-run emitter sent, as any emit's. `None` when none of them is
    /// keyed, or the emitter is not one a browser runs: the request is then an ordinary one.
    pub(super) fn posted_keyed_deliveries(&self, trait_name: &str, event: &str, record: &crate::effects::response::DeliveryRecord) -> Option<Vec<CascadeItem>> {
        let emitter = record.source.r#trait.as_deref().filter(|_| !orbital_core_base::events::is_bus_excluded_event(event))?;
        if self.kernel().effect_executor.environment().is_client() || self.kernel().trait_dispatch_mode(emitter) != Some(DispatchMode::HybridClientOnly) {
            return None;
        }
        let heard = self.kernel().program().listeners.matching(&record.event, &record.source);
        heard.iter().find(|l| l.trait_name == trait_name && l.triggers == event && l.key.is_some())?;
        let sent = record.payload.clone().unwrap_or(Value::Null);
        let mut fanned = Vec::new();
        self.collect_listener_targets(&record.source, emitter, &record.event, &sent, &[], &mut fanned);
        fanned.retain(|item| item.trait_name == trait_name && item.event == event);
        fanned.iter_mut().for_each(|item| item.asker = self.thread_session());
        // The door checked no payload of a delivery a `with` listen hears: each is checked on what it steps with, and
        // one that breaks the declaration is refused after its `when`, making no row (EXEC-QUEUE-3, EXEC-DIST-17).
        if self.posted_maps(trait_name, event, record) {
            for item in fanned.iter_mut().filter(|item| item.mapping_failed.is_none()) {
                let mut payload = Value::clone(&item.payload);
                match self.kernel().require_payload([(trait_name, event)], &mut payload) {
                    Ok(()) => item.payload = std::sync::Arc::new(payload),
                    Err(error) => item.mapping_failed = Some(std::sync::Arc::new(super::envelope::MappingFailed::Payload(error.to_string()))),
                }
            }
        }
        Some(fanned)
    }

    /// A viewer's request to a program-wide trait's input that one `per` listen keys, as that listen's delivery (EXEC-STEP-1a,
    /// EXEC-DIST-9): it steps the row the listen names on the program-wide instance, working for the viewer.
    pub(super) fn program_request_delivery(&self, trait_name: &str, event: &str, payload: &Value) -> Option<CascadeItem> {
        let keys = self.program().listeners.row_keys_for(trait_name, event);
        tracing::debug!(
            target: "almadar:runtime:request-row",
            trait_name, event, session = ?self.thread_session(), program_wide = self.kernel().program_wide(trait_name), per_keys = keys.len(),
            "request:program-delivery?"
        );
        let asker = self.thread_session()?;
        if self.kernel().effect_executor.environment().is_client()
            || !self.kernel().program_side_trait(trait_name)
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
            delivery: Arc::new(crate::effects::response::delivery_record_value(event, payload, &self.kernel().emit_source(trait_name))),
            source_payload: shared,
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: Some(ListenKey { expr: expr.clone(), emitter: trait_name.to_string() }),
            row: None,
            asker: Some(asker),
            asker_row: None,
            on_one_state: false,
            own: false,
            seeded: None,
            mapping_failed: None,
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
        let io = self.step_io();
        let found = io.find(&self.kernel().entity_type_of(trait_name), row);
        if io.suspended() {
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
        match self.made_keyed_row(trait_name, row)? {
            None => Ok(()),
            Some(refusal) => Err(KernelError::Denied(refusal).into()),
        }
    }

    /// [`Self::create_keyed_row`] for a listener's delivery: a refused `@create` is that delivery's `denied` refusal,
    /// queued for `emitter`'s declared listeners, and `false`. The sender's step and its other deliveries stand.
    pub(super) fn create_row_for_delivery(
        &self,
        trait_name: &str,
        row: &str,
        event: &str,
        emitter: &str,
        out: &mut Vec<CascadeItem>,
    ) -> Result<bool, Fault> {
        let Some(reason) = self.made_keyed_row(trait_name, row)? else { return Ok(true) };
        let refused = self.refusal_of(trait_name, event, orbital_core_base::envelope::DeliverRefusalKind::Denied);
        tracing::warn!(trait_name, event, row, envelope = %refused.id, %reason, "kernel: a keyed delivery was refused at @create");
        self.queue_refusal(&self.kernel().emit_source(emitter), emitter, &refused, out);
        Ok(false)
    }

    /// Make the row unless it is held; `Some` is the refusal of the entity's `@create`.
    fn made_keyed_row(&self, trait_name: &str, row: &str) -> Result<Option<String>, Fault> {
        let entity_type = self.kernel().entity_type_of(trait_name);
        let io = self.step_io();
        let found = io.find(&entity_type, row);
        if io.suspended() {
            return Err(Fault::Suspended);
        }
        if found.map_err(KernelError::Internal)?.is_some() {
            return Ok(None);
        }
        let id: ValueMap = ValueMap::from_iter([("id".into(), Value::string(row.to_string()))]);
        let made = self.kernel().new_rows(&entity_type, &[Value::object(id)]).remove(0);
        let made = match self.admitted_keyed_row(trait_name, &entity_type, made)? {
            Ok(made) => made,
            Err(refusal) => return Ok(Some(refusal)),
        };
        let created = io.create(&entity_type, &made);
        self.kernel().rows.note_row_written(self.step_io(), &entity_type, created.is_err());
        if io.suspended() {
            return Err(Fault::Suspended);
        }
        created.map_err(KernelError::Internal)?;
        Ok(None)
    }

    /// `made` as the entity's `@create` admits it for the step's actor, through the one plan of a write; the inner
    /// `Err` is the policy's refusal.
    fn admitted_keyed_row(&self, trait_name: &str, entity_type: &str, made: Value) -> Result<Result<Value, String>, Fault> {
        use crate::entity_access::{directives_of, held_rules_of, plan_write, Existing, WriteActor, WriteMode, WritePlan};
        use orbital_core_base::effect_types::PersistOperation;
        use orbital_core_eval::evaluator::context::{BindingContextBuilder, StepRole};

        let table = self.program().entity_policies.clone();
        let Some(policies) = table.get(entity_type) else {
            return Ok(Ok(made));
        };
        let declared = self.program().trait_definitions.get(trait_name).and_then(|def| def.declared_step_owner());
        let program_step = self.step_authority(Some(trait_name), declared, self.program_step());
        let user = self.arm_user_value(Some(trait_name), declared)?;
        let mut ctx = self.with_viewer_i18n(BindingContextBuilder::new()).build();
        ctx.set_user(user);
        ctx.now = Some(self.stamp_now());
        let role = StepRole { program_step, ..ctx.step_role().clone() };
        ctx.set_step_role(role);
        let held_rules = held_rules_of(policies, PersistOperation::Create);
        let mut rules = directives_of(policies, PersistOperation::Create);
        rules.extend(&held_rules);
        let io = self.step_io();
        let bound = self.kernel().held_read_from(&io, &rules, &ctx);
        if io.suspended() {
            return Err(Fault::Suspended);
        }
        let bound = bound.map_err(|fault| KernelError::Internal(fault.to_string()))?;
        let actor = WriteActor {
            program_step,
            unbound: bound.step_role().run_unbound(),
            roster: self.kernel().keeps_roster(),
            exempt_anonymous: program_step,
        };
        let asked = WritePlan { policies: Some(policies), entity: entity_type, op: PersistOperation::Create, data: &made, existing: Existing::Absent, actor, mode: WriteMode::Ask };
        Ok(plan_write(asked, &bound).map(|planned| planned.data).map_err(|denied| denied.into_message()))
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
        let kind = orbital_core_base::envelope::DeliverRefusalKind::KeyInvalid;
        self.refuse_delivery_of(kind, trait_name, event, Some(emitter), reason, out)
    }

    /// The refusal `kind` of a listener's delivery, queued for `emitter`'s listeners; the error when none hears it.
    pub(super) fn refuse_delivery_of(
        &self,
        kind: orbital_core_base::envelope::DeliverRefusalKind,
        trait_name: &str,
        event: &str,
        emitter: Option<&str>,
        reason: &str,
        out: &mut Vec<CascadeItem>,
    ) -> Result<Value, KernelError> {
        let refused = self.refusal_of(trait_name, event, kind);
        let before = out.len();
        let payload = refused.payload();
        if let Some(emitter) = emitter {
            let source = self.kernel().emit_source(emitter);
            self.collect_listener_targets(&source, emitter, DELIVERY_REJECTED, &payload, &[], out);
        }
        if out.len() == before {
            let message = format!(
                "delivery of '{}' to {} refused ({}, envelope {}): {reason}; no trait listens for {DELIVERY_REJECTED}",
                refused.event,
                trait_name,
                refused.reason.as_str(),
                refused.id,
            );
            return Err(KernelError::KeyRefused { message, refused: Box::new(refused) });
        }
        Ok(payload)
    }

    /// Whether the row of `trait_name` named `row` is quiet (EXEC-STEP-1b): its trait is in `initial`, its fields
    /// are the declared defaults, and it has no held delivery and no deferred ask. A tick never keeps a row: ticks run over the rows that exist
    /// (EXEC-TICK-5), so dropping the row ends its ticks.
    pub(super) fn keyed_row_is_quiet(&self, trait_name: &str, row: &str) -> Result<bool, KernelError> {
        let Some(def) = self
            .kernel().program()
            .trait_definitions
            .get(trait_name)
            .cloned()
        else {
            return Ok(false);
        };
        let entity_type = self.kernel().entity_type_of(trait_name);
        let entity = self.read_trait_entity(trait_name, &entity_type, row);
        let state = self
            .current_state_of(trait_name, Some(row))
            .ok_or_else(|| KernelError::Internal(format!("registered trait {trait_name} has no initial state")))?;
        Ok(self.row_quiet(&def, &entity_type, row, &state, &entity))
    }

    /// Whether keyed `row` in `state` holding `entity` is quiet (EXEC-STEP-1b): its trait in its initial state, nothing
    /// held or deferred for it, and its fields the declared defaults.
    pub(super) fn row_quiet(&self, def: &TraitDefinition, entity_type: &str, row: &str, state: &str, entity: &SharedEntity) -> bool {
        let initial = orbital_core_eval::state_machine::core::StateMachineCore::get_trait_initial_state(def);
        if initial != Some(state) {
            return false;
        }
        if self.mount_holds_row(&def.name, row) || self.postponed_holds(&def.name, row) {
            return false;
        }
        if self.has_deferred_asks(&def.name, row) {
            return false;
        }
        let defaults = self.program().entity_defaults.get(entity_type).cloned().unwrap_or_default();
        RuntimeKernel::non_default_fields(entity) == RuntimeKernel::non_default_fields(&defaults)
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
        if queued {
            return Ok(());
        }
        // The quiet check reads the row; a read the dispatch has not made yet parks the drop like any unit's ask.
        let quiet = self.keyed_row_is_quiet(trait_name, row);
        if self.step_io().suspended() {
            return Err(Fault::Suspended);
        }
        if !quiet? {
            return Ok(());
        }
        self.drop_keyed_row(trait_name, row)
    }

    /// Frame exit (EXEC-STORE-4): the frame of a store ask ends, in its own turn, once its call has. Each
    /// instance its record holds goes now, with no search of the instance table and no change of the thread's session;
    /// one still waiting on deferred I/O goes when that settles, and the record with the last of them.
    pub(super) fn exit_store_call(&self, key: &str) {
        for trait_name in self.kernel().records.close_frame(key) {
            if self.kernel().records.has_deferred(ProcessRef::StoreCall(key), &trait_name, key) {
                continue;
            }
            self.drop_held_frame_instance(key, &trait_name);
        }
        self.kernel().records.settle_frame(key);
    }

    fn drop_held_frame_instance(&self, key: &str, trait_name: &str) {
        match self.drop_frame_instance(key, trait_name) {
            Ok(()) => self.kernel().records.release_from_frame(key, trait_name),
            Err(fault) => {
                let error = match fault {
                    Fault::Kernel(error) => error.to_string(),
                    Fault::Down(down) => down.to_string(),
                    Fault::Suspended => "it waits on the host".to_string(),
                };
                tracing::warn!(key, trait_name, error, "kernel: an answered store ask's frame could not be dropped");
            }
        }
    }

    /// The process whose record holds the deferred asks of `trait_name`'s `row`: the store call at `row`, else for a
    /// keyed row of the program the keyed row, else the thread's session. A keyed row of a `[shared]` entity is the
    /// entity's row, so every trait bound to the entity is one process there.
    pub(super) fn row_process(&self, trait_name: &str, row: &str) -> Option<ProcessId> {
        self.state_record_of(trait_name, row, |process| process.owned()).flatten()
    }

    /// Which process record holds the state of `trait_name`'s instance `row`; placement step 4/6 replaces this body with the one lookup.
    fn state_record_of<R>(&self, trait_name: &str, row: &str, read: impl FnOnce(ProcessRef<'_>) -> R) -> Option<R> {
        self.with_row_process(trait_name, row, read)
    }

    /// [`Self::row_process`], read by a borrowed key: a lookup that finds nothing to do allocates no key.
    pub(super) fn with_row_process<R>(&self, trait_name: &str, row: &str, read: impl FnOnce(ProcessRef<'_>) -> R) -> Option<R> {
        self.kernel().with_instance_record(trait_name, row, self.thread_session().as_deref(), read)
    }

    fn has_deferred_asks(&self, trait_name: &str, row: &str) -> bool {
        self.state_record_of(trait_name, row, |process| self.kernel().records.has_deferred(process, trait_name, row)).unwrap_or(false)
    }

    /// A trait of an answered store ask whose deferred I/O settled: it goes, and the frame's record with the last one.
    fn drop_retired_ask_row(&self, trait_name: &str, row: &str) -> Result<(), Fault> {
        if self.has_deferred_asks(trait_name, row) {
            return Ok(());
        }
        if self.kernel().records.frame_holds(row, trait_name) {
            self.drop_frame_instance(row, trait_name)?;
            self.kernel().records.release_from_frame(row, trait_name);
        }
        self.kernel().records.settle_frame(row);
        Ok(())
    }

    /// Drop the instance of `trait_name` a store call holds under `key`: its state and frames in the call's record, and
    /// its entity row.
    fn drop_frame_instance(&self, key: &str, trait_name: &str) -> Result<(), Fault> {
        let entity_type = self.kernel().entity_type_of(trait_name);
        let held = self.kernel().entity_row_still_held(trait_name, &entity_type, key, Some(ProcessRef::StoreCall(key)));
        let io = self.step_io();
        let deleted = if held {
            Ok(())
        } else {
            let deleted = io.delete(&entity_type, key);
            self.kernel().rows.note_row_written(self.step_io(), &entity_type, deleted.is_err());
            deleted
        };
        if io.suspended() {
            return Err(Fault::Suspended);
        }
        self.kernel().records.remove_state(ProcessRef::StoreCall(key), trait_name, key);
        self.kernel().forget_row_frames(ProcessRef::StoreCall(key), trait_name, &entity_type, key);
        #[cfg(feature = "wire-drivers")]
        self.kernel().tls.end_holders(&super::tls_sockets::HolderEnd::Row { session: None, trait_name, row: key }, false);
        deleted.map_err(KernelError::Internal)?;
        Ok(())
    }

    /// Drop the row of `trait_name` named `row`: its state, frame and entity row. The entity row stays while a live
    /// instance of any trait linked to the entity holds the key.
    pub(super) fn drop_keyed_row(&self, trait_name: &str, row: &str) -> Result<(), Fault> {
        self.kernel().forget_postponed(self.thread_session().as_deref(), trait_name, row);
        let entity_type = self.kernel().entity_type_of(trait_name);
        let here = self.row_process(trait_name, row);
        let held_elsewhere = self.kernel().entity_row_still_held(trait_name, &entity_type, row, here.as_ref().map(|process| process.borrowed()));
        // The host ask comes before any change to the kernel's own state: a drop that parks on it replays from the
        // state it started in and asks what it asked (EXEC-STEP-7).
        let io = self.step_io();
        let deleted = if held_elsewhere {
            Ok(())
        } else {
            let deleted = io.delete(&entity_type, row);
            self.kernel().rows.note_row_written(self.step_io(), &entity_type, deleted.is_err());
            deleted
        };
        if io.suspended() {
            return Err(Fault::Suspended);
        }
        let frame = self.kernel().row_frame_key(trait_name, row);
        self.scratch().dropped_frames.write().push(frame);
        if let Some(holder) = self.instance_holder(trait_name, row) {
            self.kernel().forget_row_frames(holder.at(row), trait_name, &entity_type, row);
        }
        if let Some(process @ ProcessId::Row(..)) = &here {
            self.kernel().session_lives.close_guests_of(process.borrowed());
        }
        if let Some(process) = &here {
            // Its armed instants first: a record that holds one is not idle and would stay.
            self.kernel().records.forget_row_deadlines(process.borrowed(), trait_name, row);
            self.kernel().records.remove_state(process.borrowed(), trait_name, row);
            self.kernel().records.exit_row(process.borrowed(), trait_name, row);
        }
        #[cfg(feature = "wire-drivers")]
        self.end_socket_holder_row(trait_name, row);
        self.kernel().notify_proc_down(&super::process::ProcessId::Row(self.kernel().row_owner(trait_name), row.into()), "ended", None);
        deleted.map_err(KernelError::Internal)?;
        Ok(())
    }

    /// The frames of the rows the run in flight dropped, for whoever tells a client of them.
    pub(super) fn take_dropped_frames(&self) -> Vec<String> {
        std::mem::take(&mut *self.scratch().dropped_frames.write())
    }

    /// Note in the session whose process runs this the frames its client is to remove (EXEC-DIST-7), whoever the step works
    /// as. A keyed row's process has no client: a page that shows the row learns of its end from what it holds itself.
    pub(super) fn tell_removed_rows(&self, frames: Vec<String>) {
        if frames.is_empty() {
            return;
        }
        let session = match self.mailbox() {
            Some(mailbox) => mailbox.process.session(),
            None => self.session_key(),
        };
        if let Some(session) = session {
            for frame in frames {
                self.kernel().records.push_removed_row(&session, frame);
            }
        }
    }

    /// The keyed rows the session being sealed dropped since its client was last told, as frames to remove
    /// (EXEC-DIST-7). Only that session's own process takes them; a turn of no message is its session's.
    pub(super) fn take_removed_rows(&self) -> Vec<String> {
        let Some(session) = self.session_key() else { return Vec::new() };
        if self.mailbox().is_some_and(|mailbox| mailbox.process.session().as_ref() != Some(&session)) {
            return Vec::new();
        }
        self.kernel().records.take_removed_rows(&session)
    }

    /// Record an ask the step in flight deferred, under the key the host was handed for it. It is the one record of the
    /// call: its row is not quiet and its session is owed work while it stands.
    pub(super) fn note_deferred_ask(&self, key: Option<&str>, emit: Option<&FetchEmit>) {
        let call = self.step_io().take_deferred_call();
        let host_key = self.step_io().host_key(key.unwrap_or_default());
        let streams = |operator: &str| orbital_core_base::os::OsOp::from_name(operator).is_some_and(orbital_core_base::os::OsOp::is_stream);
        // A `call-service` with live messages still ends in one answer: it is a call, not a stream.
        let stream = call.as_ref().is_some_and(|call| streams(&call.operator) || (call.operator != "call-service" && emit.is_some_and(|emit| emit.on_message.is_some())));
        let Some((trait_name, _)) = self.scratch().step_site.read().clone() else {
            return;
        };
        let row = self
            .scratch()
            .step_frame
            .read()
            .clone()
            .unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
        let Some(call) = call else {
            tracing::error!(key = %host_key, "kernel: a deferred ask carries no call");
            return;
        };
        let Some(process) = self.row_process(&trait_name, &row) else { return };
        let routes = emit.map(super::step_effects::routes_of).unwrap_or_default();
        // Kept only for the hop that says how the call ended.
        let failure = self.hop_clock().and_then(|_| emit.and_then(|emit| emit.failure.clone()));
        let held = routes.clone();
        let program = self.step_holds_authority();
        let posted_to = self.thread_posted_to();
        self.kernel().records.note_deferred(
            &process,
            trait_name,
            row,
            || DeferredAsk {
                key: host_key.clone(),
                stream,
                routes,
                failure,
                call,
                seq: self.kernel().deferred_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                program,
                posted_to,
            },
            &host_key,
            &held,
        );
    }

    /// A keyed ask of `row` ended outside any dispatch, as a stream does when its source ends and the host closes the
    /// key: its record goes, and the row is dropped if that leaves it quiet (EXEC-STEP-1b).
    pub fn end_keyed_ask(&self, trait_name: &str, row: &str, key: &str) -> Result<(), KernelError> {
        self.end_ask_sent(trait_name, row, key, self.may_wait_for_a_turn())
    }

    fn end_ask_sent(&self, trait_name: &str, row: &str, key: &str, waits: bool) -> Result<(), KernelError> {
        if self.kernel().refuses_closed_ask(key, true) {
            return Ok(());
        }
        self.admit_entry()?;
        let Some(process) = self.row_process(trait_name, row) else { return Ok(()) };
        // An ended session's asks go with its end, and a message to it is dropped unrun.
        let session = process.viewer_id().map(str::to_string);
        let ended = |kernel: &RuntimeKernel| session.as_deref().is_some_and(|session| kernel.session_ended(session));
        if ended(self.kernel()) {
            return Ok(());
        }
        if self.own_mailbox().is_some() && self.running_process() == process {
            return self.end_keyed_ask_here(trait_name, row, key);
        }
        let done = Arc::new(super::call::CallSlot::new("the end of a keyed ask".to_string(), None));
        let told = super::call::Callee::new(Arc::clone(&done), "the end of a keyed ask was dropped unrun", "the end of a keyed ask crashed");
        let (trait_name, row, key) = (trait_name.to_string(), row.to_string(), key.to_string());
        let unheard = Arc::new(std::sync::atomic::AtomicBool::new(!waits));
        let nobody_hears = Arc::clone(&unheard);
        self.kernel().post_process_run(process, Box::new(move |turn| {
            let ended = turn.end_keyed_ask_here(&trait_name, &row, &key);
            if let (Err(error), true) = (&ended, nobody_hears.load(std::sync::atomic::Ordering::SeqCst)) {
                tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, row, key, error = %error, "the end of a keyed ask failed");
            }
            told.answer(Ok(ended));
        }));
        if !waits {
            return Ok(());
        }
        match super::scheduler::host_wait::run_sent(self.kernel().owner_pool(), &done)? {
            None => {
                unheard.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            Some(Ok(ended)) => ended,
            Some(Err(down)) => if ended(self.kernel()) { Ok(()) } else { Err(down.into()) },
        }
    }

    /// [`Self::end_keyed_ask`] in the turn of the process that holds the ask.
    fn end_keyed_ask_here(&self, trait_name: &str, row: &str, key: &str) -> Result<(), KernelError> {
        self.end_asks_of_row_key(trait_name, row, key);
        self.drop_settled_rows(&[], &VecDeque::new(), RUNTIME_SINGLETON)
            .map_err(|fault| match fault {
                Fault::Kernel(error) => error,
                Fault::Down(down) => down.into(),
                Fault::Suspended => KernelError::Internal(
                    "the end of a keyed ask suspended outside a dispatch".to_string(),
                ),
            })
    }

    /// The row of `trait_name` named `row` lost its last deferred ask outside a step of its own.
    pub(super) fn end_asks_of_row_key(&self, trait_name: &str, row: &str, key: &str) {
        let Some(process) = self.row_process(trait_name, row) else { return };
        let Some((removed, emptied)) = self.kernel().records.end_deferred_ask(process.borrowed(), trait_name, row, key) else { return };
        if emptied {
            self.queue_quiet_checks(vec![(process, trait_name.to_string(), row.to_string())]);
        }
        if removed {
            self.kernel().session_lives.ask_ended(key);
        }
    }

    /// `cancel-call` of `key`: as [`Self::end_asks_of_row_key`], with the `completed` hop a deferred service call owes.
    pub(super) fn cancel_asks_of_row_key(&self, trait_name: &str, row: &str, key: &str) {
        let service = self.hop_clock().and_then(|_| {
            self.state_record_of(trait_name, row, |process| {
                self.kernel().records.read_at(process, |record| {
                    let asks = record.deferred_asks.get(&(trait_name.to_string(), row.to_string()))?;
                    let ask = asks.iter().find(|ask| ask.key == key && ask.call.operator == "call-service")?;
                    ask.call.args.first().and_then(Value::as_str).map(str::to_string)
                })
            })
            .flatten()
            .flatten()
        });
        self.end_asks_of_row_key(trait_name, row, key);
        if let Some(service) = &service {
            self.hop(super::hop::HopKind::Completed, super::hop::HopFacts { trait_name: Some(trait_name), name: Some(service), outcome: super::hop::HopOutcome::Withheld, declared_by: super::hop::DeclaredByRef { kind: super::hop::DeclaredKind::Effect, trait_name: Some(trait_name), ..Default::default() }, ..Default::default() });
        }
    }

    /// Queue the quiet check of each row this thread's process holds: its session's, a keyed row of the program, or a
    /// store call's; a row of another process is checked by its own.
    fn queue_quiet_checks(&self, slots: Vec<(ProcessId, String, String)>) {
        let Some(here) = self.session_key() else { return };
        let scratch = self.scratch();
        let mut checks = scratch.settled_rows.write();
        for (process, trait_name, row) in slots {
            let ours = match &process {
                ProcessId::StoreCall(_) => true,
                ProcessId::Row(..) => here == SessionKey::Program || self.kernel().scheduled_rows(&trait_name),
                _ => process.session().is_some_and(|session| session == here),
            };
            if ours && !checks.iter().any(|(t, r)| *t == trait_name && *r == row) {
                checks.push((trait_name, row));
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
            self.drop_own_row(queued_in, queue, &drop)?;
        }
        Ok(())
    }

    /// The drops a delivery owes once its step is over, in the order they run: the quiet check of the row it stepped
    /// (`quiet`), then each row whose pending ask the step ended. Each is its own unit of the dispatch, so one that
    /// parks on the host replays alone (EXEC-STEP-7).
    pub(super) fn row_drops_after(&self, quiet: Option<(&str, &str)>, default_row: &str) -> VecDeque<RowDrop> {
        RuntimeKernel::row_drops_of(quiet, self.take_settled_rows(), default_row)
    }

    /// The rows whose pending ask the step that just ran ended, taken from the run that ran it.
    pub(super) fn take_settled_rows(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.scratch().settled_rows.write())
    }

    /// [`Self::run_row_drop`] of a row this turn's own process holds: its session's client is told of the frame, whatever the
    /// delete answered.
    pub(super) fn drop_own_row(&self, queued_in: &[&[CascadeItem]], queue: &VecDeque<CascadeItem>, drop: &RowDrop) -> Result<(), Fault> {
        let ran = self.run_row_drop(queued_in, queue, drop);
        self.tell_removed_rows(self.take_dropped_frames());
        ran
    }

    /// Run one owed drop: the row goes when nothing more is queued for it and it is quiet.
    pub(super) fn run_row_drop(
        &self,
        queued_in: &[&[CascadeItem]],
        queue: &VecDeque<CascadeItem>,
        drop: &RowDrop,
    ) -> Result<(), Fault> {
        if self.kernel().records.frame_retired(&drop.row) {
            return self.drop_retired_ask_row(&drop.trait_name, &drop.row);
        }
        if drop.settled && (!self.kernel().is_keyed_row(&drop.trait_name, &drop.row) || self.keyed_instance_missing(&drop.trait_name, &drop.row)) {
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
        let key = payload.get_path("key");
        let Some(key) = key.as_deref().and_then(|k| k.as_str()) else { return };
        // The call this step's `key` names, as a `cancel-call` of it would name it (EXEC-QUEUE-10).
        let session = self.naming_session();
        let call = super::resumable::site_call_key(session.as_deref(), trait_name, row, key);
        // A program step's ask names no session, whichever session its completion was admitted under.
        let programs = self.step_holds_authority().then(|| super::resumable::site_call_key(None, trait_name, row, key));
        let named = self.hop_clock().is_some();
        let mut service = None;
        let mut answered = false;
        let settled = self.state_record_of(trait_name, row, |process| {
            let (emptied, ended) = self.kernel().records.settle_deferred(process, trait_name, row, event, (&call, programs.as_deref()), named)?;
            answered = true;
            service = ended;
            emptied.then(|| process.owned()).flatten()
        });
        if answered {
            self.kernel().session_lives.ask_ended(&call);
        }
        // The pair of the call's `deferred` hop: same service, and the operation the completion carries.
        if let Some((service, failed)) = &service {
            let outcome = if *failed { super::hop::HopOutcome::Failed } else { super::hop::HopOutcome::Ok };
            self.hop(super::hop::HopKind::Completed, super::hop::HopFacts { trait_name: Some(trait_name), event: Some(event), name: Some(service), outcome, declared_by: super::hop::DeclaredByRef { kind: super::hop::DeclaredKind::Effect, trait_name: Some(trait_name), ..Default::default() }, handled_by: failed.then_some(event), ..Default::default() });
        }
        if let Some(Some(process)) = settled.filter(|_| self.kernel().records.frame_retired(row)) {
            self.queue_quiet_checks(vec![(process, trait_name.to_string(), row.to_string())]);
        }
    }
}

#[cfg(test)]
mod session_end_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config())
    }

    fn defer_in_thread_session(kernel: &crate::kernel::Turn<'_>, key: &str) {
        let ask = DeferredAsk {
            key: key.to_string(),
            routes: vec!["DONE".to_string()],
            failure: None,
            stream: false,
            call: crate::resumable::DeferredCall { operator: "os/http".to_string(), args: Vec::new() },
            seq: kernel.kernel().deferred_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            program: false,
            posted_to: None,
        };
        let session = kernel.session_key().expect("a session is entered");
        kernel.kernel().records.push_deferred_ask(&session, ("Fetch".to_string(), "row-1".to_string()), ask);
    }

    fn defer_in(kernel: &RuntimeKernel, session: &str, key: &str) {
        defer_in_thread_session(&kernel.host_turn(Some(session)), key);
    }

    #[test]
    fn the_end_of_a_keyed_ask_from_another_processes_turn_is_sent_to_its_holder() {
        let kernel = kernel();
        defer_in(&kernel, "ana", "k1");
        let program = kernel.message_turn(ProcessId::Program);
        let turn = program.carrying(kernel.host_turn(Some("ana")));
        turn.end_keyed_ask("Fetch", "row-1", "k1").expect("the end is sent");
        assert!(!kernel.pending_asks().is_empty(), "the program's turn wrote ana's record");
        kernel.settle_host_work();
        assert!(kernel.pending_asks().is_empty(), "ana's turn did not end the ask");
    }

    #[test]
    fn control_a_hosts_end_of_a_keyed_ask_has_run_when_it_returns() {
        let kernel = kernel();
        defer_in(&kernel, "ana", "k1");
        kernel.host_turn(Some("ana")).end_keyed_ask("Fetch", "row-1", "k1").expect("ended");
        assert!(kernel.pending_asks().is_empty());
    }

    #[test]
    fn a_refused_completion_ends_its_record_and_a_refused_stream_item_does_not() {
        let kernel = kernel();
        let key = crate::resumable::host_call_key(Some("ana"), "Fetch", "row-1", "k1");
        defer_in(&kernel, "ana", &key);
        let site = crate::resumable::CallSite {
            orbital: None,
            trait_name: "Fetch".to_string(),
            follow_on: false,
            entity_id: "row-1".to_string(),
            emit: crate::resumable::CallRoutes { success: Some("DONE".to_string()), on_message: Some("ITEM".to_string()), ..Default::default() },
        };
        kernel.release_refused(&site, &key, "ITEM");
        kernel.settle_host_work();
        assert!(!kernel.pending_asks().is_empty(), "control: the stream is still open");
        kernel.release_refused(&site, &key, "DONE");
        kernel.settle_host_work();
        assert!(kernel.pending_asks().is_empty());
    }

    #[test]
    fn a_program_steps_ask_is_ended_by_its_completion_admitted_under_a_session() {
        let kernel = kernel();
        let turn = kernel.host_turn(Some("ana"));
        let session = turn.session_key().expect("a session is entered");
        let ask = DeferredAsk {
            key: crate::resumable::host_call_key(None, "Fetch", "row-1", "k1"),
            stream: false,
            routes: vec!["DONE".to_string()],
            failure: None,
            call: crate::resumable::DeferredCall { operator: "os/http".to_string(), args: Vec::new() },
            seq: 0,
            program: true,
            posted_to: None,
        };
        kernel.records.push_deferred_ask(&session, ("Fetch".to_string(), "row-1".to_string()), ask);
        let payload = Value::record([("key", Value::string("k1".to_string()))]);
        turn.settle_deferred_asks("Fetch", "row-1", "DONE", &payload);
        assert!(!kernel.pending_asks().is_empty(), "control: a viewer's event ends no program ask");
        let _program = turn.enter_program_step(true);
        turn.settle_deferred_asks("Fetch", "row-1", "DONE", &payload);
        assert!(kernel.pending_asks().is_empty());
    }

    #[test]
    fn a_keyless_program_ask_is_ended_whether_its_key_names_the_asker_or_nobody() {
        let kernel = kernel();
        let session = kernel.host_turn(Some("ana")).session_key().expect("a session is entered");
        for (named, program, left) in [(Some("ana"), true, false), (None, true, false), (None, false, true)] {
            let ask = DeferredAsk {
                key: crate::resumable::host_call_key(named, "Fetch", "row-1", ""),
                stream: false,
                routes: vec!["DONE".to_string()],
                failure: None,
                call: crate::resumable::DeferredCall { operator: "call-service".to_string(), args: Vec::new() },
                seq: 0,
                program,
                posted_to: None,
            };
            let holder = if named.is_some() { session.clone() } else { SessionKey::Program };
            kernel.records.push_deferred_ask(&holder, ("Fetch".to_string(), "row-1".to_string()), ask);
            kernel.release_keyless(Some("ana"), "Fetch", "row-1", program);
            kernel.settle_host_work();
            assert_eq!(!kernel.records.all_deferred().is_empty(), left, "named {named:?}, program {program}");
        }
    }

    fn turn_of(kernel: &RuntimeKernel, process: ProcessId) -> crate::kernel::Turn<'_> {
        kernel.message_turn(process).carrying(kernel.host_turn(Some("ana")))
    }

    #[test]
    fn a_rows_step_takes_no_removed_row_from_the_viewer_it_works_for() {
        let kernel = kernel();
        let ana = SessionKey::viewer("ana").unwrap();
        kernel.records.push_removed_row(&ana, "Keyed\u{1e}r1".to_string());
        let taken = turn_of(&kernel, ProcessId::row("Keyed", "r2")).take_removed_rows();
        assert!(taken.is_empty(), "the row's step took the viewer's removed rows");
        assert_eq!(kernel.records.read(&ana, |record| record.removed_rows.len()).unwrap_or(0), 1, "the viewer's record was emptied");
    }

    #[test]
    fn control_the_viewers_own_step_takes_its_removed_rows() {
        let kernel = kernel();
        let ana = SessionKey::viewer("ana").unwrap();
        kernel.records.push_removed_row(&ana, "Keyed\u{1e}r1".to_string());
        let taken = turn_of(&kernel, ProcessId::viewer("ana")).take_removed_rows();
        assert_eq!(taken, vec!["Keyed\u{1e}r1".to_string()]);
    }

    #[test]
    fn the_programs_turn_for_a_viewer_takes_neither_list() {
        let kernel = kernel();
        let ana = SessionKey::viewer("ana").unwrap();
        kernel.records.push_removed_row(&ana, "Keyed\u{1e}r1".to_string());
        kernel.records.push_removed_row(&SessionKey::Program, "Keyed\u{1e}r2".to_string());
        assert!(turn_of(&kernel, ProcessId::Program).take_removed_rows().is_empty(), "the program's turn took a list into ana's seal");
        assert_eq!(kernel.records.read(&ana, |record| record.removed_rows.len()).unwrap_or(0), 1);
        assert_eq!(kernel.records.read(&SessionKey::Program, |record| record.removed_rows.len()).unwrap_or(0), 1);
    }

    #[test]
    fn control_the_programs_own_turn_takes_its_removed_rows() {
        let kernel = kernel();
        kernel.records.push_removed_row(&SessionKey::Program, "Keyed\u{1e}r2".to_string());
        let taken = kernel.message_turn(ProcessId::Program).take_removed_rows();
        assert_eq!(taken, vec!["Keyed\u{1e}r2".to_string()]);
    }

    #[test]
    fn a_completed_hop_says_how_the_call_ended() {
        use super::super::hop::{HopKind, HopOutcome};
        let kernel = kernel();
        let subscription = kernel.hop_feed().subscribe(core::num::NonZeroUsize::new(16).unwrap(), Box::new(|| {}));
        let turn = kernel.host_turn(Some("ana"));
        let session = turn.session_key().expect("a session is entered");
        let called = |key: &str| crate::resumable::host_call_key(Some("ana"), "Fetch", "row-1", key);
        for key in ["ok", "bad", "cut"] {
            let ask = DeferredAsk {
                key: called(key),
                routes: vec!["DONE".to_string(), "FAILED".to_string()],
                failure: Some("FAILED".to_string()),
                stream: false,
                call: crate::resumable::DeferredCall { operator: "call-service".to_string(), args: vec![Value::string("mail".to_string())] },
                seq: 0,
                program: false,
                posted_to: None,
            };
            kernel.records.push_deferred_ask(&session, ("Fetch".to_string(), "row-1".to_string()), ask);
        }
        let keyed = |key: &str| Value::record([("key", Value::string(key.to_string()))]);
        turn.settle_deferred_asks("Fetch", "row-1", "DONE", &keyed("ok"));
        turn.settle_deferred_asks("Fetch", "row-1", "FAILED", &keyed("bad"));
        turn.cancel_asks_of_row_key("Fetch", "row-1", &called("cut"));
        let outcomes: Vec<_> = subscription.take_all().expect("hops").hops.iter().filter(|hop| hop.kind == HopKind::Completed).map(|hop| hop.outcome).collect();
        // A cancel the program wrote is its own decision, not a failure.
        assert_eq!(outcomes, [HopOutcome::Ok, HopOutcome::Failed, HopOutcome::Withheld]);
    }

    // EXEC-CONC-1
    #[test]
    fn a_held_key_is_seen_until_its_hold_drops_or_its_session_is_freed() {
        let kernel = kernel();
        defer_in(&kernel, "ana", "asked");
        let (ana, ben) = (ProcessId::viewer("ana"), ProcessId::viewer("ben"));
        let hold = kernel.hold_keys(vec![(ana.clone(), "k1".to_string()), (ben.clone(), "k2".to_string())]);
        assert!(kernel.keyed_open(&ana, "k1"));
        assert!(!kernel.keyed_open(&ben, "k1"), "control: a key is held for its own receiver only");
        kernel.free_session("ana");
        assert!(!kernel.keyed_open(&ana, "k1"), "a freed session's held key is still open");
        assert!(kernel.keyed_open(&ben, "k2"), "control: another session's key stays held");
        drop(hold);
        assert!(!kernel.keyed_open(&ben, "k2"));
    }

    #[test]
    fn a_freed_sessions_open_keyed_asks_go_with_it() {
        let kernel = kernel();
        defer_in(&kernel, "ana", "k1");
        defer_in(&kernel, "ben", "k2");
        kernel.free_session("ana");
        let keys: Vec<String> = kernel.pending_asks().into_iter().map(|ask| ask.key).collect();
        assert_eq!(keys, vec!["k2".to_string()], "a freed session's keyed ask is still pending");
    }

    #[test]
    fn control_a_live_sessions_keyed_asks_stay_pending() {
        let kernel = kernel();
        defer_in(&kernel, "ana", "k1");
        defer_in(&kernel, "ben", "k2");
        assert_eq!(kernel.pending_asks().len(), 2);
    }

    #[test]
    fn a_scratch_sessions_open_keyed_asks_go_with_its_guard() {
        let kernel = kernel();
        {
            let scratch = kernel.enter_scratch_session();
            defer_in_thread_session(&kernel.host_turn(scratch.scratch_id()), "k1");
            assert_eq!(kernel.pending_asks().len(), 1, "control: the scratch session deferred its ask");
        }
        assert!(kernel.pending_asks().is_empty(), "a dropped scratch session's keyed ask is still pending");
    }

    #[test]
    fn a_program_row_whose_key_holds_the_separator_is_quiet_checked_as_itself() {
        let kernel = kernel();
        let row = format!("x{SESSION_SEPARATOR}ana");
        let turn = kernel.program_turn();
        turn.queue_quiet_checks(vec![(ProcessId::Program, "Keyed".to_string(), row.clone())]);
        assert_eq!(*turn.scratch().settled_rows.read(), vec![("Keyed".to_string(), row)]);
    }

    #[test]
    fn two_threads_on_one_kernel_each_keep_the_rows_their_own_run_settled() {
        let kernel = Arc::new(kernel());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let run = |session: &'static str| {
            let (kernel, barrier) = (Arc::clone(&kernel), Arc::clone(&barrier));
            std::thread::spawn(move || {
                let turn = kernel.host_turn(Some(session));
                turn.queue_quiet_checks(vec![(ProcessId::from(&SessionKey::viewer(session).unwrap()), "Keyed".to_string(), session.to_string())]);
                barrier.wait();
                turn.take_settled_rows()
            })
        };
        let (ana, ben) = (run("ana"), run("ben"));
        assert_eq!(ana.join().unwrap(), vec![("Keyed".to_string(), "ana".to_string())]);
        assert_eq!(ben.join().unwrap(), vec![("Keyed".to_string(), "ben".to_string())]);
    }

    #[test]
    fn control_one_thread_takes_the_rows_it_settled_once() {
        let kernel = kernel();
        let turn = kernel.host_turn(Some("ana"));
        turn.queue_quiet_checks(vec![(ProcessId::from(&SessionKey::viewer("ana").unwrap()), "Keyed".to_string(), "ana".to_string())]);
        assert_eq!(turn.take_settled_rows(), vec![("Keyed".to_string(), "ana".to_string())]);
        assert!(turn.take_settled_rows().is_empty(), "the rows were not taken");
    }

    #[test]
    fn control_a_session_rows_quiet_check_names_its_row() {
        let kernel = kernel();
        let turn = kernel.host_turn(Some("ana"));
        turn.queue_quiet_checks(vec![(ProcessId::from(&SessionKey::viewer("ana").unwrap()), "Keyed".to_string(), "x".to_string())]);
        assert_eq!(*turn.scratch().settled_rows.read(), vec![("Keyed".to_string(), "x".to_string())]);
    }

    #[test]
    fn the_end_of_a_freed_sessions_keyed_ask_is_a_quiet_drop() {
        let kernel = kernel();
        defer_in(&kernel, "ana", "k1");
        kernel.free_session("ana");
        let turn = kernel.host_turn(Some("ana"));
        turn.end_keyed_ask("Fetch", "row-1", "k1").expect("ending a freed session's ask is not an error");
        assert!(kernel.pending_asks().is_empty());
        assert!(turn.get_state("Fetch", Some("row-1")).is_none(), "ending the ask recreated the row's state");
    }

    fn keyed(name: &str, entity: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name, "linkedEntity": entity,
            "listens": [{ "event": "GO", "triggers": "GO", "source": { "kind": "trait", "trait": "Src" }, "key": "@payload.id" }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }] }
        })
    }

    #[test]
    fn a_refused_keyed_delivery_travels_on_its_own_error() {
        let kernel = rows_kernel();
        let refused = kernel.host_turn(Some("ana")).refuse_key_of("A", "GOT", "Src", "the key is empty", &mut Vec::new()).unwrap_err();
        let issue = refused.key_issue().expect("the error carries the refusal");
        for (field, want) in [("code", "key-invalid"), ("trait", "A"), ("event", "GOT")] {
            assert_eq!(issue.get_path(field).as_deref().and_then(orbital_core_base::value::Value::as_str), Some(want), "{field}");
        }
        assert_eq!(refused.refusal(), orbital_core_base::failure::Refusal::PAYLOAD_INVALID, "answered as before");
    }

    #[test]
    fn control_another_payload_refusal_carries_no_key_refusal() {
        assert!(KernelError::PayloadInvalid("bad".to_string()).key_issue().is_none());
    }

    fn rows_kernel() -> std::sync::Arc<RuntimeKernel> {
        let kernel = kernel();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "rows", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Doc", "shared": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "auxiliaryEntities": [{ "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
                "traits": [
                    { "name": "Src", "linkedEntity": "Doc", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                    keyed("A", "Doc"), keyed("B", "Doc"), keyed("C", "Note"), keyed("D", "Note")
                ]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    #[test]
    fn two_keyed_traits_on_one_shared_entity_at_one_row_are_one_process() {
        let kernel = rows_kernel();
        assert!(kernel.is_keyed_row("A", "r1") && kernel.is_keyed_row("B", "r1"), "control: both traits are keyed");
        assert_eq!(kernel.program_turn().row_process("A", "r1"), kernel.program_turn().row_process("B", "r1"));
        assert_eq!(kernel.program_turn().row_process("A", "r1"), Some(ProcessId::row("Doc", "r1")));
    }

    #[test]
    fn control_two_keyed_traits_on_a_plain_entity_at_one_row_are_two_processes() {
        let kernel = rows_kernel();
        assert_ne!(kernel.program_turn().row_process("C", "r1"), kernel.program_turn().row_process("D", "r1"));
        assert_ne!(kernel.program_turn().row_process("A", "r1"), kernel.program_turn().row_process("A", "r2"), "control: one trait's two rows are two processes");
    }

    fn armed_owners(kernel: &RuntimeKernel) -> Vec<ProcessId> {
        kernel.records.armed_table().into_iter().map(|(owner, ..)| owner).collect()
    }

    fn row_due_kernel() -> std::sync::Arc<RuntimeKernel> {
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1_800_000_000_000));
        let kernel = crate::step_tests::exec_tick_tick_deadline::shared_row_kernel(&clock);
        crate::step_tests::exec_tick_tick_deadline::send_work(&kernel, "ana", 500);
        kernel
    }

    #[test]
    fn a_shared_rows_deadline_is_held_by_the_row_itself() {
        assert_eq!(armed_owners(&row_due_kernel()), [ProcessId::row("Line", "docs")]);
    }

    #[test]
    fn a_dropped_rows_deadline_and_its_record_go_with_it() {
        let kernel = row_due_kernel();
        let row = ProcessId::row("Line", "docs");
        assert!(kernel.records.holds(row.borrowed()), "control: the row has a record");
        let _ = kernel.program_turn().drop_keyed_row("Line", "docs");
        assert!(armed_owners(&kernel).is_empty(), "the dropped row's deadline is still armed");
        assert!(!kernel.records.holds(row.borrowed()), "the dropped row's record stayed for its deadline");
    }

    #[test]
    fn a_programs_restart_of_a_trait_forgets_its_rows_deadlines() {
        let kernel = row_due_kernel();
        kernel.records.drop_instances_of_traits(&SessionKey::Program, &["Line".to_string()]);
        assert!(armed_owners(&kernel).is_empty(), "a row that is gone still has its deadline armed");
    }

    #[test]
    fn control_a_restart_of_another_trait_leaves_the_rows_deadline() {
        let kernel = row_due_kernel();
        kernel.records.drop_instances_of_traits(&SessionKey::Program, &["Desk".to_string()]);
        assert_eq!(armed_owners(&kernel).len(), 1);
    }

    #[test]
    fn a_keyed_rows_exit_drops_its_record_with_its_asks() {
        let kernel = rows_kernel();
        let process = kernel.program_turn().row_process("C", "r1").expect("a process");
        kernel.records.touch_postponed(&process, ("C".to_string(), "r1".to_string()));
        assert!(kernel.records.holds(process.borrowed()), "control: the row has a record");
        let _ = kernel.program_turn().drop_keyed_row("C", "r1");
        assert!(!kernel.records.holds(process.borrowed()), "the dropped row's record is still held");
    }

    #[test]
    fn control_a_keyed_rows_exit_leaves_its_neighbours_record() {
        let kernel = rows_kernel();
        let other = kernel.program_turn().row_process("C", "r2").expect("a process");
        kernel.records.touch_postponed(&other, ("C".to_string(), "r2".to_string()));
        let _ = kernel.program_turn().drop_keyed_row("C", "r1");
        assert!(kernel.records.holds(other.borrowed()));
    }

    fn made(turn: &crate::kernel::Turn<'_>, trait_name: &str, row: &str) {
        turn.create_instance(trait_name, row, 0).expect("the instance is made");
    }

    #[test]
    fn a_keyed_row_is_one_instance_every_session_reads() {
        let kernel = rows_kernel();
        assert!(kernel.program_turn().keyed_row_gone("C", "r1"), "control: nothing holds it");
        made(&kernel.program_turn(), "C", "r1");
        assert!(!kernel.program_turn().keyed_row_gone("C", "r1"), "the keyed row's own record holds it");
        assert_eq!(kernel.records.state_in(ProcessRef::Row("C", "r1"), "C", "r1").map(|state| state.current_state), Some("idle".to_string()));
        {
            let turn = kernel.host_turn(Some("ana"));
            assert!(turn.keyed_row_gone("C", "r2"), "control: nothing holds r2");
            made(&turn, "C", "r2");

        }
        assert!(kernel.records.state_in(ProcessRef::Row("C", "r2"), "C", "r2").is_some(), "ana's row is in the row's record");
        assert!(!kernel.host_turn(Some("ben")).keyed_row_gone("C", "r2"), "ben reads the same row");
    }

    #[test]
    fn a_row_is_held_by_another_record_only_while_a_record_beside_the_named_one_holds_it() {
        let kernel = rows_kernel();
        let (ana, ben) = (SessionKey::viewer("ana").unwrap(), SessionKey::viewer("ben").unwrap());
        for session in [&ana, &ben] {
            instance_in(&kernel, &ProcessId::from(session), "C", "r1");
        }
        let c = |name: &str| name == "C";
        assert!(kernel.records.row_held_by_another_instance("r1", Some((ProcessRef::of(&ana), "C")), c), "ben holds it beside ana");
        kernel.records.remove_state(ProcessRef::of(&ben), "C", "r1");
        assert!(!kernel.records.row_held_by_another_instance("r1", Some((ProcessRef::of(&ana), "C")), c), "only ana's own record holds it");
        assert!(kernel.records.row_held_by_another_instance("r1", None, c), "control: nothing is excepted, ana's holds it");
    }

    #[test]
    fn a_row_dropped_outside_a_dispatch_forgets_its_armed_deadline() {
        let kernel = kernel();
        for row in ["r1", "r2"] {
            kernel.records.rearm_deadline(&SessionKey::Program, "Keyed", "expire", (row.to_string(), row.to_string()), Some(10.0));
        }
        let _ = kernel.program_turn().drop_keyed_row("Keyed", "r1");
        assert_eq!(kernel.records.armed_rows(), 1, "the dropped row is still armed");
    }

    #[test]
    fn control_a_row_not_dropped_keeps_its_armed_deadline() {
        let kernel = kernel();
        for row in ["r1", "r2"] {
            kernel.records.rearm_deadline(&SessionKey::Program, "Keyed", "expire", (row.to_string(), row.to_string()), Some(10.0));
        }
        let _ = kernel.program_turn().drop_keyed_row("Keyed", "r3");
        assert_eq!(kernel.records.armed_rows(), 2);
    }

    fn frame_kernel() -> std::sync::Arc<RuntimeKernel> {
        let kernel = kernel();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "frames", "typeContractVersion": 1, "orbitals": [{
                "name": "Rows",
                "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": (["Driver", "Bystander"].map(|name| serde_json::json!({
                    "name": name, "linkedEntity": "Mirror",
                    "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [{ "from": "ready", "to": "ready", "event": "NOOP" }] }
                })))
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn held_anywhere(kernel: &RuntimeKernel, trait_name: &str, key: &str) -> bool {
        kernel.records.row_held_by_another_instance(key, None, |name| name == trait_name)
    }

    fn instance_in(kernel: &RuntimeKernel, process: &ProcessId, trait_name: &str, key: &str) {
        let trait_def = kernel.program().trait_definitions[trait_name].clone();
        kernel.records.create_instance_in(process, &trait_def, key);
    }

    #[test]
    fn a_store_calls_frames_and_composed_payload_are_kept_in_its_own_record() {
        let kernel = frame_kernel();
        kernel.open_store_call("store-1", "Driver");
        let ana = kernel.host_turn(Some("ana"));
        ana.with_frames_mut("Driver", "store-1", |frames| frames.insert_at("Driver", "store-1", crate::shared_entity::SharedEntity::empty_object()));
        ana.set_composed("Driver", "store-1", Some(Default::default()));
        let held = |process: ProcessRef<'_>| kernel.records.read_at(process, |record| (record.frames.get_at("Driver", "store-1").is_some(), record.composed.contains_key("Driver"))).unwrap_or((false, false));
        let session = SessionKey::viewer("ana").unwrap();
        assert_eq!(held(ProcessRef::StoreCall("store-1")), (true, true));
        assert_eq!(held(ProcessRef::of(&session)), (false, false), "the viewer's record was written");
    }

    #[test]
    fn control_a_row_that_is_no_store_call_keeps_its_frames_in_the_viewers_session() {
        let kernel = frame_kernel();
        let ana = kernel.host_turn(Some("ana"));
        ana.with_frames_mut("Driver", "other", |frames| frames.insert_at("Driver", "other", crate::shared_entity::SharedEntity::empty_object()));
        let session = SessionKey::viewer("ana").unwrap();
        assert!(kernel.records.read_at(ProcessRef::of(&session), |record| record.frames.get_at("Driver", "other").is_some()).unwrap_or(false));
    }

    #[test]
    fn a_frame_exit_drops_the_instances_its_record_holds_with_no_scan_and_no_session_switch() {
        let kernel = frame_kernel();
        let turn = kernel.host_turn(Some("ana"));
        kernel.open_store_call("store-1", "Driver");
        instance_in(&kernel, &ProcessId::store_call("store-1"), "Driver", "store-1");
        instance_in(&kernel, &ProcessId::Program, "Bystander", "store-1");
        turn.exit_store_call("store-1");
        assert!(!held_anywhere(&kernel, "Driver", "store-1"), "the frame's own instance outlived its exit");
        assert!(held_anywhere(&kernel, "Bystander", "store-1"), "an instance the frame's record does not hold went with it: a scan of the table");
        assert!(!kernel.records.holds(ProcessRef::StoreCall("store-1")), "the frame's record outlived its exit");
        assert_eq!(turn.thread_session().as_deref(), Some("ana"));
        assert_eq!(kernel.records.read(&SessionKey::Program, |record| record.removed_rows.len()).unwrap_or(0), 0, "the exit was told to the program session's client");
    }

    #[test]
    fn a_keyed_row_is_gone_once_no_record_holds_an_instance_of_it() {
        let kernel = rows_kernel();
        let turn = kernel.program_turn();
        assert!(turn.keyed_row_gone("C", "r1"), "no record holds the row");
        let process = turn.row_process("C", "r1").expect("a process");
        instance_in(&kernel, &process, "C", "r1");
        assert!(!turn.keyed_row_gone("C", "r1"), "the row's own record holds it");
        assert!(turn.keyed_row_gone("C", "r2"), "control: another row of the same trait is still gone");
        assert!(!turn.keyed_row_gone("Src", "r1"), "control: a trait that is not keyed has no rows to be gone");
    }

    fn step_noop(kernel: &RuntimeKernel, trait_name: &str, key: &str) {
        kernel.program_turn().process_event(trait_name, Some(key), "NOOP", orbital_core_base::value::Value::Null).expect("the instance steps");
    }

    #[test]
    fn a_frame_exit_drops_an_instance_of_another_trait_created_under_its_key() {
        let kernel = frame_kernel();
        kernel.open_store_call("store-1", "Driver");
        step_noop(&kernel, "Bystander", "store-1");
        assert!(kernel.records.holds_state(ProcessRef::StoreCall("store-1"), "Bystander", "store-1"), "control: the instance was created in the frame's record");
        kernel.program_turn().exit_store_call("store-1");
        assert!(!held_anywhere(&kernel, "Bystander", "store-1"), "an instance created under the frame key outlived the frame");
    }

    #[test]
    fn control_a_frame_exit_leaves_an_instance_created_under_another_key() {
        let kernel = frame_kernel();
        kernel.open_store_call("store-1", "Driver");
        step_noop(&kernel, "Bystander", "other");
        kernel.program_turn().exit_store_call("store-1");
        assert!(held_anywhere(&kernel, "Bystander", "other"));
    }

    #[test]
    fn control_a_frame_that_has_not_ended_is_the_frame_a_driver_answers() {
        let kernel = frame_kernel();
        kernel.open_store_call("store-1", "Driver");
        instance_in(&kernel, &ProcessId::store_call("store-1"), "Driver", "store-1");
        assert!(kernel.is_store_call_row("store-1") && !kernel.is_retired_store_ask("store-1"));
        assert!(held_anywhere(&kernel, "Driver", "store-1"));
        kernel.program_turn().exit_store_call("store-1");
        assert!(!kernel.is_store_call_row("store-1"));
    }

    #[test]
    fn a_frame_exit_with_a_deferred_ask_open_keeps_its_record_until_the_ask_ends() {
        let kernel = frame_kernel();
        kernel.open_store_call("store-1", "Driver");
        instance_in(&kernel, &ProcessId::store_call("store-1"), "Driver", "store-1");
        let ask = DeferredAsk {
            key: "k1".to_string(),
            routes: vec!["DONE".to_string()],
            failure: None,
            stream: false,
            call: crate::resumable::DeferredCall { operator: "os/http".to_string(), args: Vec::new() },
            seq: kernel.deferred_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            program: false,
            posted_to: None,
        };
        let routes = ask.routes.clone();
        kernel.records.note_deferred(&kernel.program_turn().row_process("Driver", "store-1").expect("the frame"), "Driver".to_string(), "store-1".to_string(), || ask, "k1", &routes);
        kernel.program_turn().exit_store_call("store-1");
        assert!(kernel.is_retired_store_ask("store-1"), "the frame ended with a deferred ask open and is not retired");
        assert!(held_anywhere(&kernel, "Driver", "store-1"), "an instance waiting on the host went with the exit");
        let turn = kernel.program_turn();
        turn.end_asks_of_row_key("Driver", "store-1", "k1");
        assert!(turn.drop_settled_rows(&[], &VecDeque::new(), RUNTIME_SINGLETON).is_ok(), "the drop of the settled frame row failed");
        assert!(!held_anywhere(&kernel, "Driver", "store-1"));
        assert_eq!(kernel.records.frame_counts(), (0, 0), "the frame's record outlived its last ask");
        assert!(kernel.pending_asks().is_empty());
    }

    #[test]
    fn a_shared_rows_other_trait_in_the_same_process_holds_the_row() {
        let kernel = rows_kernel();
        let process = ProcessId::row("Doc", "r1");
        instance_in(&kernel, &process, "A", "r1");
        instance_in(&kernel, &process, "B", "r1");
        let linked = |name: &str| name == "A" || name == "B";
        assert!(kernel.records.row_held_by_another_instance("r1", Some((process.borrowed(), "A")), linked), "B holds it beside A");
    }

    #[test]
    fn control_a_shared_rows_only_instance_is_not_another() {
        let kernel = rows_kernel();
        let process = ProcessId::row("Doc", "r1");
        instance_in(&kernel, &process, "A", "r1");
        let linked = |name: &str| name == "A" || name == "B";
        assert!(!kernel.records.row_held_by_another_instance("r1", Some((process.borrowed(), "A")), linked));
    }

    fn mirror_rows_after_a_frame_exit(bystander_holds: bool) -> usize {
        let kernel = frame_kernel();
        let row = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "id": "store-1" })).unwrap();
        kernel.entity_source().create("Mirror", &row).unwrap();
        let turn = kernel.host_turn(Some("ana"));
        kernel.open_store_call("store-1", "Driver");
        instance_in(&kernel, &ProcessId::store_call("store-1"), "Driver", "store-1");
        if bystander_holds {
            instance_in(&kernel, &ProcessId::Program, "Bystander", "store-1");
        }
        turn.exit_store_call("store-1");
        kernel.entity_source().list("Mirror").unwrap().len()
    }

    #[test]
    fn a_frame_exit_keeps_the_entity_row_another_instance_holds() {
        assert_eq!(mirror_rows_after_a_frame_exit(true), 1);
    }

    #[test]
    fn control_a_frame_exit_deletes_the_entity_row_only_it_held() {
        assert_eq!(mirror_rows_after_a_frame_exit(false), 0);
    }
}
