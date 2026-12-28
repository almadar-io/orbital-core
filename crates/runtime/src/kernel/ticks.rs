//! Ticks: finding a trait's tick and running it in a turn or a dispatch.

use super::*;
use super::drawing::Painted;
use super::owners::DueTickSent;
use super::scheduler::host_wait::{keep_value, take_value, EntryValue};
use super::viewer_dispatch::{AnswerThen, DispatchName, DispatchStart, KernelEntry};
use crate::resumable::{DispatchOutcomes, Progress};
use orbital_core_base::agent_ports::AgentPortFailure;

/// One row a firing of a tick covers: the row it frames (none for a `[runtime]` entity with no rows) and the entity id
/// its trait's state is held under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickRow {
    pub entity_id: Option<String>,
    pub state_entity: String,
}

/// A frame tick once its message ended: what the frame takes from it, or, where the step parked on an ask, what that
/// answer still needs.
enum SteppedTick {
    Done(TickDispatch),
    Parked { eid: String, pre_tick_row: SharedEntity },
}

impl RuntimeKernel {
    /// The declared tick `tick_name` of `trait_name`.
    pub fn tick_of(
        &self,
        trait_name: &str,
        tick_name: &str,
    ) -> Option<orbital_core_base::schema::types::TickDefinition> {
        self.program()
            .trait_definitions
            .get(trait_name)?
            .ticks
            .as_ref()?
            .iter()
            .find(|tick| tick.name == tick_name)
            .cloned()
    }

    /// The entity a firing of a tick of `trait_name` runs over: its linked entity, else one named after the trait.
    pub fn tick_entity_type(&self, trait_name: &str) -> String {
        self.program()
            .trait_definitions
            .get(trait_name)
            .and_then(|def| def.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string())
    }

    /// The ask listing the rows a tick of `trait_name` covers, naming the store they live in.
    pub fn tick_rows_ask(&self, trait_name: &str) -> crate::resumable::IoRequest {
        let entity_type = self.tick_entity_type(trait_name);
        crate::resumable::IoRequest::ListRows { collection: self.io.store_of(&entity_type), entity_type, limit: None }
    }

    /// The one instance of `trait_name` a firing of its tick steps in this kernel, or `None` when it steps each of the
    /// trait's rows as an instance of its own (EXEC-TICK-5): a keyed trait's, but in a browser, whose frame steps one.
    /// The firing and whether the tick is due ([`Self::tick_in_state`]) both read it.
    pub(super) fn fired_instance(&self, trait_name: &str) -> Option<&'static str> {
        let each_row = self.program().listeners.is_keyed(trait_name) && !self.effect_executor.environment().is_client();
        (!each_row).then_some(RUNTIME_SINGLETON)
    }

    /// The rows one firing of a tick of `trait_name` covers, given its entity's `rows` (EXEC-TICK-5): one per row,
    /// its state held under the row for a keyed trait and under `held` otherwise; none for a keyed trait with no
    /// rows; once on no row for a non-keyed `[runtime]` entity with none. What a tick's run fans out to, and what a
    /// `.lolo` kernel's tick leg is handed to fan out itself. A listed row with no id refuses the tick.
    pub fn tick_rows(&self, trait_name: &str, held: &str, rows: &[Arc<Value>]) -> Result<Vec<TickRow>, String> {
        let keyed = self.fired_instance(trait_name).is_none();
        let mut covered = rows
            .iter()
            .map(|row| match row.get_path("id").as_deref().and_then(Value::as_str) {
                Some(id) if !id.is_empty() => Ok(TickRow {
                    state_entity: if keyed { id.to_string() } else { held.to_string() },
                    entity_id: Some(id.to_string()),
                }),
                _ => Err("a listed row has no id (no-row-key)".to_string()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let singleton_entity = self
            .program()
            .entity_definitions
            .get(&self.tick_entity_type(trait_name))
            .is_some_and(|def| {
                matches!(def.persistence, Some(orbital_core_base::schema::Persistence::Runtime))
            });
        if covered.is_empty() && !keyed && singleton_entity {
            covered.push(TickRow { entity_id: None, state_entity: held.to_string() });
        }
        Ok(covered)
    }

    /// Whether a deadline tick's `at` names an instant at or before `now` (EXEC-TICK-9); null or a value that is no
    /// instant leaves the row unarmed.
    pub(super) fn instant_reached(
        &self,
        trait_name: &str,
        tick_name: &str,
        at: &SExpression,
        ctx: &orbital_core_eval::evaluator::BindingContext,
        now: f64,
    ) -> bool {
        self.instant_of(trait_name, tick_name, at, ctx).is_some_and(|due| due <= now)
    }

    /// The epoch milliseconds `at` names on this row, or `None` when it names no instant. An `at` that fails to
    /// evaluate is reported and counted, never read as naming no instant.
    pub(super) fn instant_of(
        &self,
        trait_name: &str,
        tick_name: &str,
        at: &SExpression,
        ctx: &orbital_core_eval::evaluator::BindingContext,
    ) -> Option<f64> {
        match Evaluator::new().evaluate(at, ctx) {
            Ok(Value::String(text)) => orbital_core_eval::evaluator::parse_iso(&text).map(|(ms, _)| ms as f64),
            Ok(_) => None,
            Err(error) => {
                self.deadlines.note_instant_failed();
                tracing::error!(
                    target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                    trait_name = %trait_name, tick = %tick_name, error = %error,
                    "a deadline tick's `at` failed to evaluate, so its row is not armed",
                );
                None
            }
        }
    }

    /// Whether a `[background]` tick waits on a state its trait is in, read by the program's own message: `then` hears it
    /// once that message has run, and no thread waits for it.
    pub(crate) fn when_background_tick_read(&self, then: Box<dyn FnOnce(Result<bool, KernelError>) + Send>) {
        let read: EntryValue<bool> = Arc::default();
        let put = Arc::clone(&read);
        let sent = self.program_turn().send_entry_to(None, |prologue| {
            DispatchStart::new(DispatchName::Kernel(KernelEntry::BackgroundTickRead), move |turn| {
                prologue.enter(turn, move |turn| Ok(keep_value(&put, !turn.pending_background_ticks().is_empty())))
            })
        });
        let (program, reply) = match sent {
            Ok(sent) => sent,
            Err(refused) => return then(Err(refused)),
        };
        let heard: AnswerThen = Box::new(move |brought| {
            then(match brought {
                Ok((_, replied)) => replied.map_err(RuntimeKernel::kernel_error).and_then(|_| take_value(&read)),
                Err(down) => Err(RuntimeKernel::kernel_error(crate::resumable::DispatchError::Down(down))),
            })
        });
        reply.then_posted(program, None, heard);
    }
}

impl crate::kernel::Turn<'_> {
    /// The `(trait, tick)` pairs a `[background]` tick that names its states (`appliesTo`) is waiting on: the
    /// trait's singleton instance is in one of them, so the tick will fire. A tick naming no state runs in every
    /// state and is never pending (EXEC-INBOUND awaited answer).
    pub fn pending_background_ticks(&self) -> Vec<(String, String)> {
        let defs: Vec<Arc<TraitDefinition>> = self.program().trait_definitions.values().cloned().collect();
        let mut pending = Vec::new();
        for def in &defs {
            let Some(state) = self.get_state(&def.name, None) else {
                continue;
            };
            for tick in def.ticks.iter().flatten() {
                let applies = tick.applies_to.as_deref().unwrap_or_default();
                if tick.background && applies.contains(&state.current_state) {
                    pending.push((def.name.clone(), tick.name.to_string()));
                }
            }
        }
        pending
    }

    /// `program/tick`: one pass of the program's clock now. Each due tick is its own due-tick message, sent once the one
    /// before it has ended (EXEC-TICK-9), one whose firing is already open running after that firing, and the asking turn
    /// parks until the last has; answered `{ ran: [{ trait, tick }] }`, or
    /// by the failure route naming each due tick that failed, crashed, was refused or given up.
    pub(super) fn tick_own(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        if !args.is_empty() {
            return Err(AgentPortFailure::plain("program/tick: takes no arguments, only its { emit } options".to_string()));
        }
        let kernel = self.kernel()
            .self_ref
            .read()
            .clone()
            .and_then(|own| own.upgrade())
            .ok_or_else(|| AgentPortFailure::plain("program/tick: this kernel is not shared, so it can send no due tick".to_string()))?;
        let lineage = self.thread_lineage();
        // The pass moves the clock, and the asking step runs again once answered: it is made in the work, which runs once.
        let work = crate::resumable::GuestWorkOnce::asked(Box::new(move |asked, done| {
            let done = super::guests::owed(done);
            let calendar = crate::tick_clock::Calendar::at(kernel.clock_now() as i64);
            let mut due = kernel.due_ticks_at(kernel.clock_monotonic_ms(), || calendar);
            due.retain(|due| !kernel.hold_due_tick_for_driver(&due.trait_name, &due.tick));
            let due = due.into_iter().map(|due| (due.trait_name.to_string(), due.tick.to_string())).collect();
            run_in_due_order(kernel, asked.clone(), lineage, due, PassTally::default(), done);
        }));
        // A written `key` is not honoured until the embedded host can complete kernel-run keyed work (G-ORBITAL-CORE-478).
        self.step_io()
            .guest_work_at("program/tick", work, Vec::new(), None, None)
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors })
    }

    /// Run one scheduled tick of `trait_name` against `entity_id` through the **same**
    /// effect path as a transition (`execute_effects_traced`) — no parallel walker.
    /// Mirrors the canonical JS runtime's `executeTick`: build the entity/state context,
    /// evaluate the tick's guard (skip when it fails), run the tick's effects, and persist
    /// any `set` fields back to the entity. A tick is not an event/transition, so this is a
    /// sibling entry point to `process_event` that shares its effect execution + binding
    /// resolution, returning the same [`ProcessEventResult`] shape so the existing
    /// `EventResponse` conversion folds tick effects into the client response unchanged.
    pub(crate) fn process_tick(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<ProcessEventResult, KernelError> {
        self.contain_dispatch(move || {
            let (trait_name, entity_id, tick_name) = (trait_name.to_string(), entity_id.map(str::to_string), tick_name.to_string());
            let name = DispatchName::Tick { trait_name: trait_name.clone(), tick: tick_name.clone() };
            self.host_entry()?.value(name, move |kernel| kernel.process_tick_in_turn(&trait_name, entity_id.as_deref(), &tick_name))
        })
    }

    /// The binding context a tick of `trait_def` reads on row `entity_id` in `current_state` at `now`: no payload (drift
    /// D-2), the session's user, the trait's config and the row's entity. Shared by a tick's step and its deadline.
    pub(super) fn tick_context(
        &self,
        trait_def: &TraitDefinition,
        current_state: &str,
        entity_id: &str,
        now: f64,
    ) -> Result<(orbital_core_eval::evaluator::BindingContext, SharedEntity), Fault> {
        let trait_name = trait_def.name.as_str();
        let program_owner = trait_def.declared_step_owner().filter(|owner| *owner == orbital_core_base::schema::types::StepOwner::Program);
        let user = self.arm_user_value(None, program_owner)?;
        let mut ctx = self.step_context(self.step_facts(
            trait_def,
            Some(entity_id),
            current_state,
            Value::object(ValueMap::default()),
            &user,
            now,
        ));
        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(trait_name);
        let entity_data = self.read_trait_entity(trait_name, entity_type, entity_id);
        if !entity_data.is_null() {
            ctx.set_entity_shared(entity_data.clone());
        }
        Ok((ctx, entity_data))
    }

    pub(super) fn process_tick_in_turn(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<ProcessEventResult, KernelError> {
        self.admit_entry()?;
        let _restore = self.restore_on_crash();
        self.process_tick_admitted(trait_name, entity_id, tick_name)
    }

    /// [`Self::process_tick_in_turn`] once the caller has been admitted.
    fn process_tick_admitted(&self, trait_name: &str, entity_id: Option<&str>, tick_name: &str) -> Result<ProcessEventResult, KernelError> {
        let entity_id = entity_id.unwrap_or(RUNTIME_SINGLETON);
        // A host's own firing steps one row here, outside any run: its hop is written where it steps.
        self.tick_hop(trait_name, tick_name);
        self.process_tick_in_dispatch(trait_name, entity_id, entity_id, tick_name, false)
            .map_err(Fault::into_kernel)
    }

    /// [`Self::process_tick`] inside a dispatch: the tick reads the row `entity_id` while the trait's
    /// state is held under `state_entity` (a server tick runs over every row against the one trait state). `judged`: the
    /// kernel that fired it found it due already, so only its effects run ([`RuntimeKernel::judged_where_fired`]).
    pub(super) fn process_tick_in_dispatch(
        &self,
        trait_name: &str,
        entity_id: &str,
        state_entity: &str,
        tick_name: &str,
        judged: bool,
    ) -> Result<ProcessEventResult, Fault> {
        let started = self.cost_begin();
        let notice_mark = self.cost_notice_mark(&started);
        let mut result = self.process_tick_unmetered(trait_name, entity_id, state_entity, tick_name, judged)?;
        if started.is_some() {
            result.notices = self.cost_notices_since(notice_mark);
        }
        result.cost = started.map(orbital_core_base::cost::CostStart::finish);
        Ok(result)
    }

    fn process_tick_unmetered(
        &self,
        trait_name: &str,
        entity_id: &str,
        state_entity: &str,
        tick_name: &str,
        judged: bool,
    ) -> Result<ProcessEventResult, Fault> {
        let stamp = self.begin_dispatch();

        self.load_trait(trait_name)?;
        let trait_def = self.kernel()
            .program()
            .trait_definitions
            .get(trait_name)
            .cloned()
            .ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))?;

        let tick = trait_def
            .ticks
            .as_ref()
            .and_then(|ticks| ticks.iter().find(|t| t.name == tick_name))
            .ok_or_else(|| KernelError::TickNotFound { trait_name: trait_name.to_string(), tick: tick_name.to_string() })?;

        // A tick no session owns belongs to no viewer, and is the program's unless its trait states another owner.
        let program_owned = trait_def.declared_step_owner().is_none_or(|owner| owner == orbital_core_base::schema::types::StepOwner::Program);
        let viewerless = crate::kernel::Turn::viewerless_tick(true, self.thread_context().session_held());
        let entered = (viewerless && (self.program_step() != program_owned || !self.on_seam()))
            .then(|| self.enter_viewerless_tick_step(program_owned));

        let (current_state, entered_at) = self
            .create_instance_then(trait_name, state_entity, stamp.now as i64, |state| (state.current_state.clone(), state.entered_at))
            .map_err(|e| KernelError::Internal(e.to_string()))?;

        // `appliesTo` lists the trait states the tick runs in; none listed = every state. A tick with `afterEntryMs`
        // also waits until its row has been in that state that long (EXEC-TICK-8).
        if !judged && (!tick.waited(entered_at, stamp.now as i64) || !tick.runs_in(&current_state)) {
            return Ok(ProcessEventResult {
                ran_as: self.run_viewer(),
                step: 0,
                cost: None,
                notices: Vec::new(),
                event: None,
                executed: false,
                previous_state: current_state.clone(),
                new_state: current_state,
                effects_executed: 0,
                effect_results: Vec::new(),
                entity_data: SharedEntity::null(),
                linked_entity: trait_def
                    .linked_entity
                    .clone()
                    .unwrap_or_else(|| trait_name.to_string()),
                payload: null_payload(),
                entry: None,
                fired_arm: None,
                transition_index: None,
                entity_id: entity_id.to_string(),
                state_entity_id: state_entity.to_string(),
                guards: Vec::new(),
                effect_runs: Vec::new(),
                cascade_dropped: Vec::new(),
                cascade_cut: None,
                consumed_emits: Vec::new(),
                emit_source: BusEventSource::default(),
                failure: None,
                written: SharedEntity::null(),
                callsite_payload: None,
                drew: None,
            });
        }

        self.note_frame(trait_name, &current_state, tick_name, entity_id, stamp.now);
        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(trait_name);
        let (mut ctx, entity_data) = self.tick_context(&trait_def, &current_state, entity_id, stamp.now)?;
        if self.step_io().suspended() {
            return Err(Fault::Suspended);
        }
        let not_due = !judged && tick.at.as_ref().is_some_and(|at| !self.kernel().instant_reached(trait_name, tick_name, at, &ctx, stamp.now));

        let unit_steps = self.enter_unit_steps(trait_name, tick_name, entity_id);
        self.kernel().trait_first_step(trait_name);
        // Guard gates the tick exactly like the JS runtime — evaluated through the one
        // canonical evaluator, never a re-implemented predicate.
        let skipped = not_due || match tick.guard.as_ref().filter(|_| !judged) {
            Some(guard) => !self.guard_passes(guard, &ctx)?,
            None => false,
        };
        if skipped {
            {
                return Ok(ProcessEventResult {
                    ran_as: self.run_viewer(),
                    step: 0,
                    cost: None,
                    notices: Vec::new(),
                    event: None,
                    executed: false,
                    previous_state: current_state.clone(),
                    new_state: current_state,
                    effects_executed: 0,
                    effect_results: Vec::new(),
                    entity_data,
                    linked_entity: entity_type.to_string(),
                    payload: null_payload(),
                    entry: None,
                    fired_arm: None,
                    transition_index: None,
                    entity_id: entity_id.to_string(),
                    state_entity_id: state_entity.to_string(),
                    guards: Vec::new(),
                    effect_runs: Vec::new(),
                    cascade_dropped: Vec::new(),
                    cascade_cut: None,
                    consumed_emits: Vec::new(),
                    emit_source: BusEventSource::default(),
                    failure: None,
                    written: SharedEntity::null(),
                    callsite_payload: None,
                    drew: None,
                });
            }
        }

        let site = super::dispatch::StepSite::enter_unframed(self, &ctx, trait_name, entity_id, false);
        let tick_step = entered.is_none().then(|| self.enter_tick_step());
        let executed = self.execute_effects_traced(&tick.effects, &ctx, None, super::step_effects::RunTrace::Dropped);
        drop(tick_step);
        drop(site);
        drop(unit_steps);
        let ((effect_results, captured_entity_data, _, thrown, scopes), drawing) = executed?;

        // Effective entity = base entity with the tick's `set` fields merged in.
        // Persist the MERGED entity (read-modify-write), not the partial — same
        // reasoning as process_event: a replace-write of only the tick's Set fields
        // would drop every untouched field on the next render.
        let captured_entity_data = SharedEntity::from_value(captured_entity_data);
        let written = captured_entity_data.clone();
        let effective_entity = entity_data.merged(&captured_entity_data);

        ctx.set_entity_shared(effective_entity.clone());
        let Painted { drawn, sources, mut effect_results, row_refused } = self.paint((trait_name, "tick", entity_id), effect_results, scopes, drawing.as_deref(), &ctx)?;
        let shown = drawn.as_ref().unwrap_or(&ctx);
        let mut failure = thrown;
        if failure.is_none() {
            failure = effect_results
                .iter()
                .find(|r| super::completion::is_thrown_failure(r))
                .map(|thrown| thrown.error.clone().unwrap_or_default());
            if failure.is_some() {
                effect_results.retain(super::completion::is_thrown_failure);
            }
        }
        self.stamp_render_fields(trait_name, &mut effect_results);
        let refused = self.deliver_remote_emits(trait_name, false, &mut effect_results);
        let failure = failure.or(refused);
        let saves_refused = self.saves_refused(&effect_results, &ctx);
        if self.step_io().suspended() {
            return Err(Fault::Suspended);
        }

        if captured_entity_data.fields().is_some_and(|o| !o.is_empty()) {
            self.write_trait_frame(trait_name, entity_type, entity_id, &captured_entity_data);
        }

        let drew = self.drew((trait_name, entity_id), drawing.as_deref(), &sources, (saves_refused, row_refused));
        self.record_renders(trait_name, entity_id, sources, &mut effect_results, shown, drawing.as_deref());

        // Only an emit's envelope reads the source, so a tick that emits nothing builds none.
        let emit_source = if effect_results.iter().any(|r| matches!(r.effect, Effect::Emit { .. })) {
            let mut source = self.kernel().emit_source_on(trait_name, entity_id);
            source.tick = Some(tick_name.into());
            source
        } else {
            BusEventSource::default()
        };

        Ok(ProcessEventResult {
            ran_as: self.run_viewer(),
            step: self.number_step(trait_name, state_entity),
            cost: None,
            notices: Vec::new(),
            event: None,
            executed: true,
            previous_state: current_state.clone(),
            new_state: current_state,
            effects_executed: u32::try_from(effect_results.len()).unwrap_or(u32::MAX),
            effect_results,
            entity_data: effective_entity,
            linked_entity: entity_type.to_string(),
            payload: null_payload(),
            entry: None,
            fired_arm: None,
            transition_index: None,
            entity_id: entity_id.to_string(),
            state_entity_id: state_entity.to_string(),
            guards: Vec::new(),
            effect_runs: Vec::new(),
            cascade_dropped: Vec::new(),
            cascade_cut: None,
            consumed_emits: Vec::new(),
            emit_source,
            failure,
            written,
            callsite_payload: None,
            drew,
        })
    }

    /// The tick twin of [`Self::dispatch_with_server_leg`]. Runs the tick's effects through
    /// [`Self::process_tick`], then takes each `emit` it ran through the normal cascade (its
    /// declared listeners, and the emitter's own arm for the event when it has one) WITHOUT
    /// running the emitter as a seed, so its last render is not repainted and no `guardFailed`
    /// is reported for an event it never received. Each emit yields one [`ClientDispatch`], with
    /// the tick's name stamped on the event's source and on the leg (`EventRequest.tick`).
    ///
    /// Web parity (`useClientTicks` -> `runCircuitEffects`): a tick's OWN `persist`/`fetch`/
    /// `call-service` is a documented no-op there (`persistDelegated`, `callServiceDelegated`;
    /// no event exists to replay it under), so it is discarded here too and must not ride the
    /// next dispatch's leg. Server work done by the emit's listeners does produce a leg, as a
    /// listener's dispatch does on web.
    #[cfg(test)]
    pub(crate) fn dispatch_tick(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.contain_dispatch(move || {
        let mut dispatched =
            self.dispatch_tick_unrepainted(orbital, trait_name, entity_id, tick_name, client_id)?;
        if dispatched.outcome.executed {
            dispatched.rerenders = self.host_entry()?.value(DispatchName::Kernel(KernelEntry::Rerender), |kernel| Ok(kernel.rerender_stale()))?;
        }
        Ok(dispatched)
        })
    }

    /// [`Self::dispatch_tick`] without the repaint pass: `rerenders` is empty and the caller owns the
    /// [`Self::rerender_stale`] call. A host frame running many ticks calls it once after the last
    /// one, so the render store is scanned once per frame instead of once per tick.
    #[cfg(test)]
    pub(crate) fn dispatch_tick_unrepainted(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.contain_dispatch(move || {
        let mut dispatched = self.dispatch_tick_own(trait_name, entity_id, tick_name, client_id)?;
        dispatched.emits = self.dispatch_tick_emits(orbital, trait_name, entity_id, tick_name, client_id, &dispatched.outcome)?;
        Ok(dispatched)
        })
    }

    /// A browser's firing of the armed events `tick_name` names: each one taken is this browser's own dispatch of it,
    /// stepped here or posted as the target's dispatch mode says (EXEC-DIST-1).
    pub(crate) fn dispatch_armed_events(
        &self,
        orbital: &str,
        trait_name: &str,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<Vec<Result<ClientDispatch, KernelError>>, KernelError> {
        self.contain_dispatch(move || {
            let (target, tick) = (trait_name.to_string(), tick_name.to_string());
            let name = DispatchName::Tick { trait_name: target.clone(), tick: tick.clone() };
            let events = self.host_entry()?.value(name, move |turn| {
                turn.admit_entry()?;
                turn.kernel().ensure_trait_loaded(&target)?;
                turn.take_armed_events(&target, &tick).map_err(RuntimeKernel::kernel_error)
            })?;
            Ok(events
                .into_iter()
                .map(|(_, event)| self.dispatch_with_server_leg(orbital, trait_name, None, &event, Value::object(ValueMap::default()), client_id))
                .collect())
        })
    }

    /// One firing of `tick_name` through the server's start, for tests that compare the two starts.
    #[cfg(test)]
    pub(crate) fn dispatch_armed_tick(&self, trait_name: &str, tick_name: &str) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.contain_dispatch(move || {
            let (trait_name, tick_name) = (trait_name.to_string(), tick_name.to_string());
            let name = DispatchName::Tick { trait_name: trait_name.clone(), tick: tick_name.clone() };
            self.host_entry()?.run_to(None, name, move |kernel| kernel.start_dispatch_tick(&trait_name, None, &tick_name))
        })
    }

    /// The tick's own effects only, through the one tick start (EXEC-TICK-1): no emit of it has run through the cascade yet ([`Self::dispatch_tick_emits`]).
    /// A host frame seals each tick's own writes against the view record before that tick's cascade reads them,
    /// keeping the server-role order: one tick's own effects, then its cascade, then the next tick (K5).
    pub(crate) fn dispatch_tick_own(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.contain_dispatch(move || self.dispatch_tick_own_uncontained(trait_name, entity_id, tick_name, client_id))
    }

    fn dispatch_tick_own_uncontained(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        let stepped: EntryValue<SteppedTick> = Arc::default();
        let (put, entity_id) = (Arc::clone(&stepped), entity_id.map(str::to_string));
        let outcomes = self.host_entry()?.tick(trait_name.to_string(), tick_name.to_string(), move |turn, trait_name, tick_name| {
            turn.load_trait(&trait_name)?;
            let Some(eid) = entity_id.or_else(|| turn.kernel().fired_instance(&trait_name).map(str::to_string)) else {
                return Err(KernelError::Internal(format!("tick {tick_name} of {trait_name} steps each of its rows, and this firing names none")).into());
            };
            // The leg replays the tick from the pre-tick row, so the store applies its writes once.
            // Held shared: only a tick that makes a leg copies it.
            let pre_tick_row = turn.held_frame_entity(&trait_name, &eid);
            match turn.start_tick_step(&trait_name, &eid, &tick_name)? {
                Progress::Done(outcomes) => {
                    let done = turn.tick_dispatched(&trait_name, &eid, &tick_name, pre_tick_row, outcomes)?;
                    Ok(keep_value(&put, SteppedTick::Done(done)))
                }
                parked => {
                    keep_value(&put, SteppedTick::Parked { eid, pre_tick_row });
                    Ok(parked)
                }
            }
        })?;
        let mut dispatched = match take_value(&stepped)? {
            SteppedTick::Done(done) => done,
            SteppedTick::Parked { eid, pre_tick_row } => {
                let (trait_name, tick_name) = (trait_name.to_string(), tick_name.to_string());
                let name = DispatchName::Tick { trait_name: trait_name.clone(), tick: tick_name.clone() };
                self.host_entry()?.value(name, move |turn| turn.tick_dispatched(&trait_name, &eid, &tick_name, pre_tick_row, outcomes))?
            }
        };
        if let Some(leg) = &mut dispatched.browser_leg {
            leg.client_id = client_id.map(str::to_string);
        }
        Ok(dispatched)
    }

    /// What a frame takes from a tick that stepped `eid`, whose row stood as `pre_tick_row` before it.
    fn tick_dispatched(
        &self,
        trait_name: &str,
        eid: &str,
        tick_name: &str,
        pre_tick_row: SharedEntity,
        outcomes: DispatchOutcomes,
    ) -> Result<TickDispatch, KernelError> {
        let Some((_, outcome)) = outcomes.into_iter().find(|(name, _)| name == trait_name) else {
            return Err(KernelError::Internal(format!("tick {tick_name} of {trait_name} answered no step")));
        };
        let (tick_own, _) = self.kernel().drain_server_leg_collector();
        // The tick's own delegated effects, by where their data lives: browser-stored data
        // leaves as one `runTick` leg; server-owned work in a browser-run tick is an
        // `orb validate` error (ORB_X_CLIENT_TICK_SERVER_EFFECT), so reaching here is a bug.
        let (browser_own, server_own): (Vec<Effect>, Vec<Effect>) = if tick_own.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let residence = orbital_core_base::runs_on::Residence::of_entities(
                self.program().entity_definitions.values(),
            )
            .with_operator_sites(Arc::clone(&self.program().operator_sites));
            tick_own
                .into_iter()
                .partition(|effect| browser_data_effect(effect, &residence))
        };
        let discarded_server_effects = server_own.len();
        if !server_own.is_empty() {
            tracing::error!(
                target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                trait_name = %trait_name, tick = %tick_name, discarded = server_own.len(),
                "browser-run tick reached the server — orb validate should have rejected it (ORB_X_CLIENT_TICK_SERVER_EFFECT)",
            );
        }
        let browser_leg = (!browser_own.is_empty()).then(|| EventRequest {
            residence: self.kernel().leg_residence((trait_name, tick_name), &browser_own).0,
            event: orbital_core_base::bus_event::tick_event_key(tick_name),
            run_tick: Some(crate::effects::response::RunTick {
                trait_name: trait_name.to_string(),
                tick: tick_name.to_string(),
            }),
            tick: Some(tick_name.to_string()),
            entity_id: Some(eid.to_string()),
            target_trait: Some(trait_name.to_string()),
            source_trait: Some(trait_name.to_string()),
            traits: Some(vec![TraitFrom {
                r#trait: trait_name.to_string(),
                from: outcome.previous_state.clone(),
                event: None,
            }]),
            entity_by_trait: (!pre_tick_row.is_null())
                .then(|| ValueMap::from_iter([(trait_name.into(), pre_tick_row.to_value())])),
            ..Default::default()
        });
        Ok(TickDispatch {
            outcome,
            discarded_server_effects,
            browser_leg,
            emits: Vec::new(),
            rerenders: Vec::new(),
        })
    }

    /// Take each `emit` an executed tick ran (`outcome`, from [`Self::dispatch_tick_own`]) through the normal cascade.
    pub(crate) fn dispatch_tick_emits(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
        outcome: &ProcessEventResult,
    ) -> Result<Vec<TickEmit>, KernelError> {
        self.contain_dispatch(move || self.dispatch_tick_emits_uncontained(orbital, trait_name, entity_id, tick_name, client_id, outcome))
    }

    fn dispatch_tick_emits_uncontained(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
        outcome: &ProcessEventResult,
    ) -> Result<Vec<TickEmit>, KernelError> {
        if !outcome.executed || !outcome.effect_results.iter().any(|r| matches!(r.effect, Effect::Emit { .. })) {
            return Ok(Vec::new());
        }
        debug!(
            target: "almadar::kernel",
            orbital = %orbital, trait_name = %trait_name, tick = %tick_name,
            "dispatch_tick",
        );
        if let Some(refusal) = self.kernel().emit_rejection(trait_name, Some(outcome)) {
            self.kernel().refusals.note(crate::kernel::refusals::RefusalKind::EmitPayload);
            return Err(KernelError::PayloadInvalid(refusal));
        }
        let mut emits = Vec::new();
        let mut names = None;
        for er in outcome.effect_results.iter().filter(|er| !er.is_failed()) {
            let Effect::Emit {
                event: emitted,
                payload: ep,
            } = &er.effect
            else {
                continue;
            };
            let names = names.get_or_insert_with(|| {
                Arc::new(TickEmitNames {
                    trait_name: trait_name.to_string(),
                    entity_id: entity_id.map(str::to_string),
                    tick_name: tick_name.to_string(),
                    client_id: client_id.map(str::to_string),
                    new_state: outcome.new_state.clone(),
                })
            });
            let (begin, event, payload) = (Arc::clone(names), emitted.clone(), ep.clone());
            let name = DispatchName::Tick { trait_name: names.trait_name.clone(), tick: names.tick_name.clone() };
            let (begun, event, payload) = self.host_entry()?.value(name, move |kernel| {
                let begun = kernel.begin_tick_emit(&begin.trait_name, begin.entity_id.as_deref(), &begin.tick_name, &begin.new_state, &event, &payload)?;
                Ok((begun, event, payload))
            })?;
            let TickEmitBegun { queue, mode, seed_row } = begun;
            let row = Arc::clone(names);
            let name = DispatchName::Tick { trait_name: names.trait_name.clone(), tick: names.tick_name.clone() };
            let outcomes = self.host_entry()?.run(name, move |kernel| kernel.start_dispatch_announce(queue, row.entity_id.as_deref()))?;
            let finish = Arc::clone(names);
            let own = ProcessEventResult { effect_results: vec![er.clone()], ..outcome.clone() };
            let name = DispatchName::Tick { trait_name: names.trait_name.clone(), tick: names.tick_name.clone() };
            let (dispatch, event, payload) = self.host_entry()?.value(name, move |kernel| {
                let _stamp = kernel.begin_dispatch();
                let response = kernel.response_for(&outcomes, &finish.trait_name, &event);
                // The tick's own emit is a step the browser ran: a server listener of it is posted (EXEC-DIST-1, P-071).
                let outcomes: Vec<(String, ProcessEventResult)> = std::iter::once((finish.trait_name.clone(), own)).chain(outcomes).collect();
                let dispatch = kernel.finish_client_dispatch(LegSeed {
                    trait_name: &finish.trait_name,
                    event: &event,
                    payload: payload.clone(),
                    entity_id: finish.entity_id.as_deref(),
                    client_id: finish.client_id.as_deref(),
                    tick: Some(&finish.tick_name),
                    mode,
                    seed_row: &seed_row,
                    outcomes: &outcomes,
                    response,
                    pushed: false,
                });
                Ok((dispatch, event, payload))
            })?;
            emits.push(TickEmit { event, payload, dispatch });
        }
        Ok(emits)
    }

    /// What one emit of a tick leaves to its cascade: the deliveries it reaches, the dispatch mode and the rows the leg
    /// its dispatch makes replays from, all read before the cascade begins.
    fn begin_tick_emit(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        new_state: &str,
        emitted: &str,
        payload: &Value,
    ) -> Result<TickEmitBegun, KernelError> {
        self.admit_entry()?;
        let _restore = self.restore_on_crash();
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let trait_def = self.kernel()
            .program()
            .trait_definitions
            .get(trait_name)
            .cloned()
            .ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))?;
        let mut source = self.kernel().emit_source(trait_name);
        source.tick = Some(tick_name.into());
        let mode = self.kernel().dispatch_mode_of(&trait_def);
        let seed_row = self.snapshot_trait(trait_name, Some(eid)).entity;
        let _stamp = self.begin_dispatch();
        let mut own = Vec::new();
        let mut fanned = Vec::new();
        let handled = self.kernel().trait_handles(trait_name, new_state, emitted);
        self.emit_followup(super::cascade::Emitted { trait_name, source: &source, event: emitted, payload, facts: None }, handled, false, &mut own, &mut fanned);
        Ok(TickEmitBegun { queue: own.into_iter().chain(fanned).collect(), mode, seed_row })
    }
}

/// What every entry of a tick's emits reads, copied once for all of them.
struct TickEmitNames {
    trait_name: String,
    entity_id: Option<String>,
    tick_name: String,
    client_id: Option<String>,
    new_state: String,
}

/// An emit of a tick read for its cascade ([`RuntimeKernel::begin_tick_emit`]).
struct TickEmitBegun {
    queue: VecDeque<CascadeItem>,
    mode: DispatchMode,
    seed_row: Value,
}

/// What the due ticks of one asked pass came to so far.
#[derive(Default)]
struct PassTally {
    ran: Vec<(String, String)>,
    failed: Vec<String>,
}

impl PassTally {
    fn fail(&mut self, trait_name: &str, tick: &str, reason: &str) {
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %trait_name, tick = %tick, reason = %reason, "a tick of an asked pass failed");
        self.failed.push(format!("{trait_name}.{tick}: {reason}"));
    }

    fn answer(self) -> Result<Value, crate::effects::executor::SubstrateFailure> {
        if self.failed.is_empty() {
            return Ok(ran_answer(self.ran));
        }
        Err(crate::effects::executor::SubstrateFailure { message: format!("program/tick: {}", self.failed.join("; ")), errors: Vec::new() })
    }
}

/// Send the next due tick from the reply of the one before it, so a parked tick's rest runs before the next tick
/// starts, then answer the pass. A tick that ended unrun ends the pass: `done` is dropped, which answers it.
fn run_in_due_order(
    kernel: Arc<RuntimeKernel>,
    asked: super::process_drive::Answering,
    lineage: Option<Arc<super::mount_barrier::MountLineage>>,
    mut due: VecDeque<(String, String)>,
    mut tally: PassTally,
    done: super::guest_hosting::GuestLegDone,
) {
    while let Some((trait_name, tick)) = due.pop_front() {
        let (sent, posted) = kernel.program_turn().answering(&asked).post_asked_tick(&trait_name, &tick, lineage.clone());
        let Some(reply) = posted else {
            match sent {
                DueTickSent::Refused => tally.fail(&trait_name, &tick, "refused, the program's mailbox is full"),
                DueTickSent::GivenUp => tally.fail(&trait_name, &tick, "given up on after crashing too often"),
                DueTickSent::SelfWait => tally.fail(&trait_name, &tick, "self-wait: the asking turn is part of what this tick's open firing waits on (EXEC-CONC-14)"),
                DueTickSent::Coalesced | DueTickSent::Sent | DueTickSent::Held => {}
            }
            continue;
        };
        let program = Arc::downgrade(&kernel);
        return reply.when_ready(move |result| {
            use crate::resumable::DispatchError;
            if let Err(DispatchError::Down(down @ (super::call::Down::Ended(_) | super::call::Down::ReRegistered(_)))) = &result {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %trait_name, tick = %tick, error = %down, "a tick ended unrun, so its pass ends");
                return;
            }
            let Some(kernel) = program.upgrade() else { return };
            // The reply may land in a destructor: the rest of the pass is its own message, which the asker's ask admits.
            let ticket = lineage.as_ref().map(|lineage| lineage.ticket());
            let mut landed = super::viewer_dispatch::ViewerReply::answered(result);
            landed.for_ask = Some(asked.ask());
            let program = Arc::downgrade(&kernel);
            landed.then_posted(
                kernel,
                None,
                Box::new(move |delivered| {
                    let _ticket = ticket;
                    let (Ok((_, result)), Some(kernel)) = (delivered, program.upgrade()) else { return };
                    match result {
                        Ok(outcomes) => {
                            let failure = outcomes.iter().filter(|(name, _)| *name == trait_name).find_map(|(_, outcome)| outcome.failure.as_deref());
                            match failure {
                                Some(failure) => tally.fail(&trait_name, &tick, failure),
                                None => tally.ran.push((trait_name, tick)),
                            }
                        }
                        Err(error) => tally.fail(&trait_name, &tick, &error.to_string()),
                    }
                    run_in_due_order(kernel, asked, lineage, due, tally, done);
                }),
            );
        });
    }
    done(tally.answer())
}

fn ran_answer(ran: Vec<(String, String)>) -> Value {
    let row = |(trait_name, tick): (String, String)| Value::object(ValueMap::from_iter([("trait".into(), Value::from(trait_name)), ("tick".into(), Value::from(tick))]));
    Value::object(ValueMap::from_iter([("ran".into(), Value::array(ran.into_iter().map(row).collect::<Vec<_>>()))]))
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::schedule::{RecordedEntry, RecordedMessage, Schedule};
    use crate::kernel::RuntimeKernel;
    use crate::os_host::completion::{answers, KernelCompletionSink};
    use crate::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::{from_json_value, value_to_json};
    use orbital_core_base::sync::Mutex;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    struct Served {
        kernel: Arc<RuntimeKernel>,
        sink: Arc<KernelCompletionSink>,
        schedule: Arc<Schedule>,
        heard: Arc<Mutex<Vec<String>>>,
        substrate: Arc<Mutex<Vec<String>>>,
        _handles: Arc<crate::os_host::OsHandles>,
    }

    /// `Asker` asks `program/tick` on the program's process; `Pulse` has two background ticks every `interval` ms, whose
    /// clock is already captured and past due when this returns.
    fn served(interval: u64) -> Served {
        served_as(interval, false, json!(["log", "beat"]))
    }

    /// [`served`] with `beat` running `effect`, the kernel's mailboxes on the scheduler threads or, `calling_thread`, on
    /// the calling thread. `Line` is a keyed row of another owner that hears `Pulse`'s `WORK`.
    fn served_as(interval: u64, calling_thread: bool, effect: serde_json::Value) -> Served {
        let program = json!({ "name": "ticked", "typeContractVersion": 1, "orbitals": [{
            "name": "Clock",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "object", "properties": { "ran": { "type": "array", "items": { "type": "object", "properties": { "trait": { "type": "string" }, "tick": { "type": "string" } } } } } }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Beat", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/tick", { "emit": { "success": "TICKED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "TICKED", "effects": [["set", "@entity.got", "@payload.value"]] }] } },
                { "name": "Pulse", "linkedEntity": "Beat",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "PING", "effects": [["emit", "WORK", { "key": "k1" }]] }] },
                  "ticks": [
                      { "name": "beat", "interval": interval, "runsInBackground": true, "effects": [effect] },
                      { "name": "bell", "interval": interval, "runsInBackground": true, "effects": [["log", "bell"]] }] },
                { "name": "Line", "linkedEntity": "Beat",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Pulse" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WORK" },
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/tick", { "emit": { "success": "TICKED", "failure": "REFUSED" } }]] },
                      { "from": "idle", "to": "idle", "event": "TICKED" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Pulse" }, { "ref": "Line" }] }] }] });
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config_on(calling_thread));
        kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
        let substrate = Arc::new(Mutex::new(Vec::new()));
        let asked = Arc::clone(&substrate);
        let answerer = answers(move |_, request| {
            if let IoRequest::Substrate { op, .. } = request {
                asked.lock().push(op.to_string());
            }
            IoAnswer::Substrate(Err(crate::resumable::GuestWorkOnce::unanswered()))
        });
        let heard = Arc::new(Mutex::new(Vec::new()));
        let reported = Arc::clone(&heard);
        let done = move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| reported.lock().push(event.to_string());
        let sink = KernelCompletionSink::new(Arc::clone(&kernel), answerer, Arc::new(done));
        let sink = Arc::new(sink);
        let handles = Arc::new(crate::os_host::OsHandles::default());
        handles.completions.set_sink(sink.clone());
        let schedule = Schedule::new();
        schedule.run_free();
        kernel.follow_schedule(Arc::clone(&schedule), "program");
        let noon = || crate::tick_clock::Calendar::at(43_200_000);
        assert!(kernel.due_ticks_at(0, noon).is_empty(), "the first pass only captures the clock");
        while kernel.monotonic_ms() < 2 {
            std::thread::yield_now();
        }
        Served { kernel, sink, schedule, heard, substrate, _handles: handles }
    }

    /// Dispatch `GO` and answer what `TICKED` stored, within 5 s.
    fn go(served: &Served) -> serde_json::Value {
        let kernel = Arc::clone(&served.kernel);
        let (done, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcomes = kernel.program_turn().dispatch("Asker", None, "GO", Value::Null).expect("GO dispatches");
            let got = outcomes.iter().rev().find(|(_, outcome)| outcome.event.as_deref() == Some("TICKED")).map(|(_, outcome)| value_to_json(&outcome.entity_data.to_value())["got"].clone());
            done.send(got).expect("the test listens");
        });
        answered.recv_timeout(std::time::Duration::from_secs(5)).expect("the asker is resumed").expect("TICKED ran")
    }

    /// The tick and resume messages, once at least `expected` have ended: a message is recorded after its turn, which
    /// may be after the reply it sent.
    fn ticks_and_resumes(served: &Served, expected: usize) -> Vec<RecordedEntry> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ran: Vec<_> = served.schedule.recorded().into_iter().filter(|entry| matches!(entry.message(), RecordedMessage::DueTick | RecordedMessage::Continue)).collect();
            if ran.len() >= expected {
                return ran;
            }
            assert!(std::time::Instant::now() < deadline, "{expected} messages end: {ran:?}");
            std::thread::yield_now();
        }
    }

    fn listed_row(fields: serde_json::Value) -> Arc<Value> {
        Arc::new(from_json_value(&fields).expect("the row reads"))
    }

    #[test]
    fn a_tick_over_a_listed_row_with_no_id_is_refused() {
        let served = served(3_600_000);
        for bad in [json!({ "name": "a" }), json!({ "id": "" }), json!({ "id": 7 })] {
            let refused = served.kernel.tick_rows("Pulse", "held", &[listed_row(json!({ "id": "r1" })), listed_row(bad.clone())]);
            assert!(refused.as_ref().is_err_and(|message| message.contains("no-row-key")), "{bad}: {refused:?}");
        }
    }

    #[test]
    fn control_a_tick_covers_each_named_row_and_a_runtime_singleton_with_none_fires_once() {
        let served = served(3_600_000);
        let named = served.kernel.tick_rows("Pulse", "held", &[listed_row(json!({ "id": "r1" }))]);
        assert_eq!(named, Ok(vec![super::TickRow { entity_id: Some("r1".to_string()), state_entity: "held".to_string() }]));
        let none = served.kernel.tick_rows("Pulse", "held", &[]);
        assert_eq!(none, Ok(vec![super::TickRow { entity_id: None, state_entity: "held".to_string() }]));
    }

    fn both() -> serde_json::Value {
        json!({ "ran": [{ "trait": "Pulse", "tick": "beat" }, { "trait": "Pulse", "tick": "bell" }] })
    }

    #[test]
    fn a_programs_own_tick_pass_parks_its_asker_and_answers_ran_in_due_order() {
        let served = served(1);
        assert_eq!(go(&served), both());
        let ran = ticks_and_resumes(&served, 3);
        let shape: Vec<_> = ran.iter().map(|entry| (entry.message(), entry.tick())).collect();
        assert_eq!(shape, [(RecordedMessage::DueTick, Some("beat")), (RecordedMessage::DueTick, Some("bell")), (RecordedMessage::Continue, None)], "{ran:?}");
        assert!(ran.iter().all(|entry| entry.process == ran[0].process), "the asker is on the ticks' own process: {ran:?}");
    }

    #[test]
    fn an_asked_pass_runs_an_open_tick_after_its_firing_ends() {
        let served = served(1);
        assert!(served.kernel.hand_tick_out("Pulse", "beat"));
        let answered = dispatched(&served.kernel, "Asker", None, "GO");
        assert!(answered.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "the pass went on past an open firing");
        assert!(served.schedule.recorded().iter().all(|entry| entry.message() != RecordedMessage::DueTick), "a tick ran over an open firing");
        served.kernel.tick_handed_back("Pulse", "beat");
        let outcomes = answered.recv_timeout(std::time::Duration::from_secs(5)).expect("the asker is resumed").expect("GO dispatches");
        let got = outcomes.iter().rev().find(|(_, outcome)| outcome.event.as_deref() == Some("TICKED")).map(|(_, outcome)| value_to_json(&outcome.entity_data.to_value())["got"].clone());
        assert_eq!(got, Some(both()));
    }

    #[test]
    fn control_a_timer_send_over_an_open_firing_is_still_coalesced() {
        let served = served(3_600_000);
        assert!(served.kernel.hand_tick_out("Pulse", "beat"));
        assert_eq!(served.kernel.send_due_tick("Pulse", "beat"), crate::kernel::owners::DueTickSent::Coalesced);
        served.kernel.tick_handed_back("Pulse", "beat");
        assert!(!served.kernel.due_ticks_open(), "a coalesced send was queued behind the firing");
    }

    #[test]
    fn a_program_call_into_a_row_waiting_for_an_asked_tick_is_refused_as_a_self_wait() {
        let served = served(1);
        assert!(served.kernel.hand_tick_out("Pulse", "beat"));
        let row = dispatched(&served.kernel, "Line", Some("k1"), "GO");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // The row's turn is recorded once it has parked on its pass.
        while !served.schedule.recorded().iter().any(|entry| format!("{entry:?}").contains("k1")) {
            assert!(std::time::Instant::now() < deadline, "the row parks: {:?}", served.schedule.recorded());
            std::thread::yield_now();
        }
        let ping = dispatched(&served.kernel, "Pulse", None, "PING").recv_timeout(std::time::Duration::from_secs(5)).expect("the call is refused, not queued");
        let told = format!("{ping:?}");
        assert!(told.contains("EXEC-CONC-14"), "{told}");
        served.kernel.tick_handed_back("Pulse", "beat");
        let outcomes = row.recv_timeout(std::time::Duration::from_secs(5)).expect("the row is resumed").expect("GO dispatches");
        assert!(outcomes.iter().any(|(_, outcome)| outcome.event.as_deref() == Some("TICKED")), "{outcomes:?}");
    }

    #[test]
    fn control_a_program_call_into_a_row_is_made_when_it_waits_on_no_tick() {
        let served = served(3_600_000);
        let ping = dispatched(&served.kernel, "Pulse", None, "PING").recv_timeout(std::time::Duration::from_secs(5)).expect("the call is answered");
        let told = format!("{ping:?}");
        assert!(ping.is_ok() && !told.contains("EXEC-CONC-14"), "{told}");
    }

    /// `event` dispatched to `trait_name`'s `row` from a thread of its own; its result arrives on the receiver.
    fn dispatched(kernel: &Arc<RuntimeKernel>, trait_name: &'static str, row: Option<&'static str>, event: &'static str) -> std::sync::mpsc::Receiver<Result<DispatchOutcomes, crate::kernel::KernelError>> {
        let kernel = Arc::clone(kernel);
        let (done, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(kernel.program_turn().dispatch(trait_name, row, event, Value::Null));
        });
        answered
    }

    #[test]
    fn a_programs_own_tick_pass_on_the_calling_thread_scheduler_resumes_its_asker() {
        let served = served_as(1, true, json!(["emit", "WORK", { "key": "k1" }]));
        assert_eq!(go(&served), both());
        assert!(served.kernel.recent_parks().iter().any(|(_, what)| what == "Line:WORK"), "beat parked on its owner call: {:?}", served.kernel.recent_parks());
        let ran = ticks_and_resumes(&served, 4);
        let shape: Vec<_> = ran.iter().map(|entry| (entry.message(), entry.tick())).collect();
        let expected = [(RecordedMessage::DueTick, Some("beat")), (RecordedMessage::Continue, None), (RecordedMessage::DueTick, Some("bell")), (RecordedMessage::Continue, None)];
        assert_eq!(shape, expected, "{ran:?}");
    }

    #[test]
    fn a_programs_own_tick_pass_never_reaches_the_host_as_a_substrate_ask() {
        let served = served(1);
        go(&served);
        assert_eq!(*served.substrate.lock(), Vec::<String>::new());
    }

    #[test]
    fn a_sent_tick_a_driver_runs_is_held_once_and_not_run() {
        let served = served(3_600_000);
        served.sink.park_completions();
        assert_eq!(served.kernel.send_due_tick("Pulse", "beat"), crate::kernel::owners::DueTickSent::Held);
        assert_eq!(served.kernel.send_due_tick("Pulse", "beat"), crate::kernel::owners::DueTickSent::Held);
        assert_eq!(served.sink.offered_runs().len(), 1, "handed out once while open");
    }

    #[test]
    fn control_a_tick_held_for_the_driver_is_not_a_failure() {
        let served = served(1);
        served.sink.park_completions();
        assert_eq!(go(&served), json!({ "ran": [] }));
        assert_eq!(served.sink.offered_runs().len(), 2, "both ticks are the driver's to run");
        let ran: Vec<_> = ticks_and_resumes(&served, 1).iter().map(|entry| entry.message()).collect();
        assert_eq!(ran, [RecordedMessage::Continue]);
    }

    #[test]
    fn a_viewer_hears_each_tick_of_an_asked_pass_once() {
        let served = served(1);
        go(&served);
        let mut heard = served.heard.lock().clone();
        heard.sort();
        let mut expected = vec![orbital_core_base::bus_event::tick_event_key("beat"), orbital_core_base::bus_event::tick_event_key("bell")];
        expected.sort();
        assert_eq!(heard, expected);
    }

    #[test]
    fn control_a_pass_with_nothing_due_sends_no_tick_and_answers_an_empty_ran() {
        let served = served(3_600_000);
        assert_eq!(go(&served), json!({ "ran": [] }));
        let ran: Vec<_> = ticks_and_resumes(&served, 1).iter().map(|entry| entry.message()).collect();
        assert_eq!(ran, [RecordedMessage::Continue]);
    }

    #[derive(Default)]
    struct CountedService(std::sync::atomic::AtomicUsize);

    impl crate::effects::executor::ServiceHandler for CountedService {
        fn call(&self, _: &str, _: &str, _: &Value, _: Option<&str>, _: Option<&crate::effects::executor::ServiceCaller>) -> Result<Value, String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Value::Null)
        }
        fn cancel(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// `Asker`'s `GO` asks a tick pass and each of `Pulse`'s due `ticks` calls a service, on a calling-thread kernel no
    /// sink drives.
    fn calling_tick(service: Arc<dyn crate::effects::executor::ServiceHandler>, ticks: &[&str]) -> Arc<RuntimeKernel> {
        let ticks: Vec<_> = ticks.iter().map(|name| json!({ "name": name, "interval": 1, "runsInBackground": true, "effects": [["call-service", "svc", "work", {}]] })).collect();
        let program = json!({ "name": "ticked", "typeContractVersion": 1, "orbitals": [{
            "name": "Clock",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "object", "properties": { "ran": { "type": "array", "items": { "type": "object", "properties": { "trait": { "type": "string" }, "tick": { "type": "string" } } } } } }, { "name": "why", "type": "string" }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Beat", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/tick", { "emit": { "success": "TICKED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "TICKED" },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.why", "@payload.error"]] }] } },
                { "name": "Pulse", "linkedEntity": "Beat", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                  "ticks": ticks }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Pulse" }] }] }] });
        let config = crate::config::KernelConfig { service_handler: Some(service), ..crate::support::config() };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
        kernel.serve_here();
        kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
        let noon = || crate::tick_clock::Calendar::at(43_200_000);
        assert!(kernel.due_ticks_at(0, noon).is_empty(), "the first pass only captures the clock");
        while kernel.monotonic_ms() < 2 {
            std::thread::yield_now();
        }
        kernel
    }

    struct DownService;

    impl crate::effects::executor::ServiceHandler for DownService {
        fn call(&self, _: &str, _: &str, _: &Value, _: Option<&str>, _: Option<&crate::effects::executor::ServiceCaller>) -> Result<Value, String> {
            Err("the service is down".to_string())
        }
        fn cancel(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// `GO` on `kernel`: whether `TICKED` ran, and what `REFUSED` stored.
    fn go_answered(kernel: Arc<RuntimeKernel>) -> (bool, Option<String>) {
        let outcomes = kernel.program_turn().dispatch("Asker", None, "GO", Value::Null).expect("GO dispatches");
        let ticked = outcomes.iter().any(|(_, outcome)| outcome.event.as_deref() == Some("TICKED"));
        let why = outcomes.iter().find(|(_, outcome)| outcome.event.as_deref() == Some("REFUSED")).and_then(|(_, outcome)| value_to_json(&outcome.entity_data.to_value())["why"].as_str().map(str::to_string));
        (ticked, why)
    }

    #[test]
    fn an_asked_pass_with_a_failed_tick_answers_its_failure_route_naming_the_tick() {
        let (ticked, why) = bounded(|| go_answered(calling_tick(Arc::new(DownService), &["beat"])));
        assert!(!ticked, "a failed tick was answered as success");
        let why = why.expect("REFUSED ran");
        assert!(why.contains("Pulse.beat") && why.contains("the service is down"), "{why}");
    }

    #[test]
    fn control_a_pass_whose_ticks_all_ran_answers_ran() {
        assert_eq!(bounded(|| go_answered(calling_tick(Arc::new(CountedService::default()), &["beat", "bell"]))), (true, None));
    }

    #[test]
    fn an_asked_pass_with_a_refused_tick_answers_its_failure_route_naming_the_tick() {
        let answered = bounded(|| {
            let kernel = calling_tick(Arc::new(CountedService::default()), &["beat", "bell"]);
            for _ in 0..crate::kernel::owners::MAILBOX_BOUND {
                kernel.post_host_run(None, false, Box::new(|_| {}));
            }
            let (done, answered) = std::sync::mpsc::channel();
            let due = ["beat", "bell"].map(|tick| ("Pulse".to_string(), tick.to_string())).into_iter().collect();
            super::run_in_due_order(kernel, crate::kernel::process_drive::Answering::outside(), None, due, super::PassTally::default(), Box::new(move |result| {
                let _ = done.send(result.map(|_| ()).map_err(|failure| failure.message));
            }));
            answered.try_recv().expect("a refused pass answers at once")
        });
        let why = answered.expect_err("a refused tick was answered as success");
        assert!(why.contains("Pulse.beat: refused") && why.contains("Pulse.bell: refused"), "{why}");
    }

    fn bounded<R: Send + 'static>(run: impl FnOnce() -> R + Send + 'static) -> R {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(run()));
        result.recv_timeout(std::time::Duration::from_secs(5)).expect("the run did not end")
    }

    /// What a tick of a `boot` trait whose `stepOwner` defaults to `owner` reads of `@user.program`.
    fn ticked_as_program(owner: &str) -> serde_json::Value {
        let program = json!({ "name": "ticked", "typeContractVersion": 1, "orbitals": [{
            "name": "Clock",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "boolean" }] },
            "traits": [{ "name": "Pulse", "linkedEntity": "Beat", "config": { "stepOwner": { "type": "string", "default": owner } },
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                "ticks": [{ "name": "beat", "interval": 3_600_000, "runsInBackground": true, "effects": [["set", "@entity.seen", ["=", "@user.program", true]]] }] }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Pulse" }] }] }] });
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.serve_here();
        kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
        let ran = kernel.program_turn().process_tick("Pulse", None, "beat").expect("the tick runs");
        value_to_json(&ran.entity_data.to_value())["seen"].clone()
    }

    #[test]
    fn a_viewerless_tick_of_a_trait_stating_the_viewer_is_no_program_step() {
        assert_eq!(bounded(|| ticked_as_program("viewer")), json!(false));
    }

    #[test]
    fn control_a_viewerless_tick_of_a_trait_stating_program_is_a_program_step() {
        assert_eq!(bounded(|| ticked_as_program("program")), json!(true));
    }

    /// `GO` posted by a host that answers every ask until the dispatch replies: the service asks it saw, and whether
    /// `TICKED` ran.
    fn host_answers_go(ticks: &'static [&'static str]) -> (usize, bool) {
        use crate::kernel::viewer_dispatch::Notice;
        bounded(move || {
            let kernel = calling_tick(Arc::new(crate::resumable::HostAnswered), ticks);
            let (token, reply) = posted_by_host(&kernel, "GO");
            let (told, heard) = std::sync::mpsc::channel();
            let mut services = 0;
            for _ in 0..8 {
                let told = told.clone();
                kernel.notify_posted(token, reply.landing(), Box::new(move |notice| {
                    let _ = told.send(notice);
                }))
                .expect("a host-answered kernel is watched");
                kernel.settle_host_work();
                let notice = heard.recv_timeout(std::time::Duration::from_secs(5)).expect("the dispatch parks or replies");
                let Notice::Asking(asked) = notice else {
                    return (services, ticked_ran(reply));
                };
                let replies = kernel
                    .posted_requests(asked)
                    .iter()
                    .map(|pending| crate::resumable::IoReply {
                        id: pending.id,
                        answer: match &pending.request {
                            IoRequest::CallService { .. } => {
                                services += 1;
                                IoAnswer::Service(Ok(Value::Null))
                            }
                            other => crate::resumable::BlockingHost { source: &InMemoryEntityCache::new(), service: None, substrate: None }.answer(other),
                        },
                    })
                    .collect();
                assert!(kernel.answer_posted(asked, replies), "a turn is parked under {asked}");
            }
            panic!("the dispatch did not end")
        })
    }

    /// `event` posted to `Asker` as a host-answered server posts it, under a fresh token.
    fn posted_by_host(kernel: &Arc<RuntimeKernel>, event: &'static str) -> (u64, crate::kernel::viewer_dispatch::ViewerReply) {
        use crate::kernel::viewer_dispatch::{DispatchName, DispatchStart, PostTo, ViewerDispatch};
        kernel.answer_calls_by_host();
        let token = kernel.host_token().expect("a host-answered kernel has a runner");
        let start = DispatchStart::new(DispatchName::Event { trait_name: "Asker".into(), event: event.to_string() }, move |turn| turn.start_dispatch("Asker", None, event, Value::Null, None, None));
        (token, kernel.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start).asked_by_host(token), PostTo::Viewer))
    }

    fn ticked_ran(reply: crate::kernel::viewer_dispatch::ViewerReply) -> bool {
        let (done, outcomes) = std::sync::mpsc::channel();
        reply.when_ready(move |result| {
            let _ = done.send(result.map(|outcomes| outcomes.iter().any(|(_, outcome)| outcome.event.as_deref() == Some("TICKED"))));
        });
        outcomes.recv_timeout(std::time::Duration::from_secs(5)).expect("landed").expect("the dispatch ran")
    }

    #[test]
    fn a_tick_of_an_asked_pass_on_a_host_answered_kernel_has_its_service_call_answered_by_the_host() {
        assert_eq!(host_answers_go(&["beat"]), (1, true), "the tick's call reached the host and the asker was answered");
    }

    #[test]
    fn control_an_answered_flight_runs_every_tick_of_its_pass_then_resumes_its_asker() {
        assert_eq!(host_answers_go(&["beat", "bell"]), (2, true));
    }

    #[test]
    fn an_abandoned_flight_ends_its_tick_pass_and_the_program_takes_a_new_message() {
        bounded(|| {
            let kernel = calling_tick(Arc::new(crate::resumable::HostAnswered), &["beat", "bell"]);
            let (token, _abandoned) = posted_by_host(&kernel, "GO");
            kernel.settle_host_work();
            assert!(!kernel.posted_requests(token).is_empty(), "control: the first tick is parked on the host");
            kernel.drop_posted(token);
            kernel.settle_host_work();
            let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
            assert_eq!(runner.asking_tokens(), Vec::<u64>::new(), "no later tick was sent under the dropped flight");
            let (_, reply) = posted_by_host(&kernel, "TICKED");
            kernel.settle_host_work();
            assert!(ticked_ran(reply), "the program's process is free");
        });
    }

    #[test]
    fn the_rest_of_an_asked_pass_is_a_message_never_run_where_a_tick_replies() {
        let served = served(1);
        go(&served);
        ticks_and_resumes(&served, 3);
        let points = served.schedule.passed();
        let ticks: Vec<usize> = points.iter().enumerate().filter(|(_, point)| point.contains(":message:due-tick:")).map(|(at, _)| at).collect();
        assert!(points[ticks[0]..ticks[1]].iter().any(|point| point.ends_with(":message:host-run:")), "{points:?}");
    }

    #[test]
    fn control_a_tick_of_an_asked_pass_on_a_kernel_answered_kernel_uses_the_kernels_port() {
        let service = Arc::new(CountedService::default());
        let handler = Arc::clone(&service) as Arc<dyn crate::effects::executor::ServiceHandler>;
        let ticked = bounded(move || {
            let kernel = calling_tick(handler, &["beat"]);
            let outcomes = kernel.program_turn().dispatch("Asker", None, "GO", Value::Null).expect("GO dispatches");
            outcomes.iter().any(|(_, outcome)| outcome.event.as_deref() == Some("TICKED"))
        });
        assert!(ticked, "the asker was answered");
        assert_eq!(service.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
