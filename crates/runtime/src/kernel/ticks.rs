//! Ticks: finding a trait's tick and running it in a turn or a dispatch.

use super::*;

/// One row a firing of a tick covers: the row it frames (none for a `[runtime]` entity with no rows) and the entity id
/// its trait's state is held under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickRow {
    pub entity_id: Option<String>,
    pub state_entity: String,
}

impl RuntimeKernel {
    /// The declared tick `tick_name` of `trait_name`.
    pub fn tick_of(
        &self,
        trait_name: &str,
        tick_name: &str,
    ) -> Option<orbital_core_base::schema::types::TickDefinition> {
        self.registry.trait_definitions
            .read()
            .get(trait_name)?
            .ticks
            .as_ref()?
            .iter()
            .find(|tick| tick.name == tick_name)
            .cloned()
    }

    /// The entity a firing of a tick of `trait_name` runs over: its linked entity, else one named after the trait.
    pub fn tick_entity_type(&self, trait_name: &str) -> String {
        self.registry
            .trait_definitions
            .read()
            .get(trait_name)
            .and_then(|def| def.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string())
    }

    /// The rows one firing of a tick of `trait_name` covers, given its entity's `rows` (EXEC-TICK-5): one per row,
    /// its state held under the row for a keyed trait and under `held` otherwise; none for a keyed trait with no
    /// rows; once on no row for a non-keyed `[runtime]` entity with none. What a tick's run fans out to, and what a
    /// `.lolo` kernel's tick leg is handed to fan out itself.
    pub fn tick_rows(&self, trait_name: &str, held: &str, rows: &[Arc<Value>]) -> Vec<TickRow> {
        let ids = rows
            .iter()
            .filter_map(|row| row.get_path("id").and_then(|id| id.as_str().map(str::to_string)));
        let keyed = self.listener_manager.is_keyed(trait_name);
        let mut covered: Vec<TickRow> = ids
            .map(|id| TickRow {
                state_entity: if keyed { id.clone() } else { held.to_string() },
                entity_id: Some(id),
            })
            .collect();
        let singleton_entity = self
            .registry
            .entity_definitions
            .read()
            .get(&self.tick_entity_type(trait_name))
            .is_some_and(|def| {
                matches!(def.persistence, Some(orbital_core_base::schema::Persistence::Runtime))
            });
        if covered.is_empty() && !keyed && singleton_entity {
            covered.push(TickRow { entity_id: None, state_entity: held.to_string() });
        }
        covered
    }

    pub fn pending_background_ticks(&self) -> Vec<(String, String)> {
        self.turn_here().pending_background_ticks()
    }

    pub fn process_tick(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<ProcessEventResult, KernelError> {
        self.turn_here().process_tick(trait_name, entity_id, tick_name)
    }

    pub(super) fn tick_context(
        &self,
        trait_def: &TraitDefinition,
        current_state: &str,
        entity_id: &str,
        now: f64,
    ) -> Result<(orbital_core_eval::evaluator::BindingContext, SharedEntity), Fault> {
        self.turn_here().tick_context(trait_def, current_state, entity_id, now)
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

    pub(super) fn process_tick_in_turn(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<ProcessEventResult, KernelError> {
        self.turn_here().process_tick_in_turn(trait_name, entity_id, tick_name)
    }

    fn process_tick_admitted(&self, trait_name: &str, entity_id: Option<&str>, tick_name: &str) -> Result<ProcessEventResult, KernelError> {
        self.turn_here().process_tick_admitted(trait_name, entity_id, tick_name)
    }

    pub(super) fn process_tick_in_dispatch(
        &self,
        trait_name: &str,
        entity_id: &str,
        state_entity: &str,
        tick_name: &str,
    ) -> Result<ProcessEventResult, Fault> {
        self.turn_here().process_tick_in_dispatch(trait_name, entity_id, state_entity, tick_name)
    }

    fn process_tick_unmetered(
        &self,
        trait_name: &str,
        entity_id: &str,
        state_entity: &str,
        tick_name: &str,
    ) -> Result<ProcessEventResult, Fault> {
        self.turn_here().process_tick_unmetered(trait_name, entity_id, state_entity, tick_name)
    }

    pub fn dispatch_tick(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.turn_here().dispatch_tick(orbital, trait_name, entity_id, tick_name, client_id)
    }

    pub fn dispatch_tick_unrepainted(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.turn_here().dispatch_tick_unrepainted(orbital, trait_name, entity_id, tick_name, client_id)
    }

    pub fn dispatch_tick_own(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.turn_here().dispatch_tick_own(trait_name, entity_id, tick_name, client_id)
    }

    fn dispatch_tick_own_uncontained(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.turn_here().dispatch_tick_own_uncontained(trait_name, entity_id, tick_name, client_id)
    }

    fn dispatch_tick_own_in_turn(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.turn_here().dispatch_tick_own_in_turn(trait_name, entity_id, tick_name, client_id)
    }

    pub fn dispatch_tick_emits(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
        outcome: &ProcessEventResult,
    ) -> Result<Vec<TickEmit>, KernelError> {
        self.turn_here().dispatch_tick_emits(orbital, trait_name, entity_id, tick_name, client_id, outcome)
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
        self.turn_here().dispatch_tick_emits_uncontained(orbital, trait_name, entity_id, tick_name, client_id, outcome)
    }

    fn begin_tick_emit(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        new_state: &str,
        emitted: &str,
        payload: &Value,
    ) -> Result<TickEmitBegun, KernelError> {
        self.turn_here().begin_tick_emit(trait_name, entity_id, tick_name, new_state, emitted, payload)
    }
}

impl crate::kernel::Turn<'_> {
    /// The `(trait, tick)` pairs a `[background]` tick that names its states (`appliesTo`) is waiting on: the
    /// trait's singleton instance is in one of them, so the tick will fire. A tick naming no state runs in every
    /// state and is never pending (EXEC-INBOUND awaited answer).
    pub fn pending_background_ticks(&self) -> Vec<(String, String)> {
        let defs: Vec<Arc<TraitDefinition>> = self.registry.trait_definitions.read().values().cloned().collect();
        let mut pending = Vec::new();
        for def in &defs {
            let Some(state) = self.get_state(&def.name, None) else {
                continue;
            };
            for tick in def.ticks.iter().flatten() {
                let applies = tick.applies_to.as_deref().unwrap_or_default();
                if tick.background && applies.contains(&state.current_state) {
                    pending.push((def.name.clone(), tick.name.clone()));
                }
            }
        }
        pending
    }

    /// Run one scheduled tick of `trait_name` against `entity_id` through the **same**
    /// effect path as a transition (`execute_effects_with_entity`) — no parallel walker.
    /// Mirrors the canonical JS runtime's `executeTick`: build the entity/state context,
    /// evaluate the tick's guard (skip when it fails), run the tick's effects, and persist
    /// any `set` fields back to the entity. A tick is not an event/transition, so this is a
    /// sibling entry point to `process_event` that shares its effect execution + binding
    /// resolution, returning the same [`ProcessEventResult`] shape so the existing
    /// `EventResponse` conversion folds tick effects into the client response unchanged.
    pub fn process_tick(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<ProcessEventResult, KernelError> {
        self.contain_dispatch(move || {
            let (trait_name, entity_id, tick_name) = (trait_name.to_string(), entity_id.map(str::to_string), tick_name.to_string());
            self.run_entry(move |kernel| kernel.process_tick_in_turn(&trait_name, entity_id.as_deref(), &tick_name))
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
        let user = self.session_user()?;
        let mut ctx = self.step_context(self.step_facts(
            trait_def,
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
        self.process_tick_in_dispatch(trait_name, entity_id, entity_id, tick_name)
            .map_err(Fault::into_kernel)
    }

    /// [`Self::process_tick`] inside a dispatch: the tick reads the row `entity_id` while the trait's
    /// state is held under `state_entity` (a server tick runs over every row against the one trait state).
    pub(super) fn process_tick_in_dispatch(
        &self,
        trait_name: &str,
        entity_id: &str,
        state_entity: &str,
        tick_name: &str,
    ) -> Result<ProcessEventResult, Fault> {
        let started = self.cost_begin();
        let mut result = self.process_tick_unmetered(trait_name, entity_id, state_entity, tick_name)?;
        result.cost = started.map(orbital_core_base::cost::CostStart::finish);
        Ok(result)
    }

    fn process_tick_unmetered(
        &self,
        trait_name: &str,
        entity_id: &str,
        state_entity: &str,
        tick_name: &str,
    ) -> Result<ProcessEventResult, Fault> {
        let stamp = self.begin_dispatch();

        self.ensure_trait_loaded(trait_name)?;
        let trait_def = self
            .registry.trait_definitions
            .read()
            .get(trait_name)
            .cloned()
            .ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))?;

        let tick = trait_def
            .ticks
            .as_ref()
            .and_then(|ticks| ticks.iter().find(|t| t.name == tick_name))
            .ok_or_else(|| KernelError::TickNotFound { trait_name: trait_name.to_string(), tick: tick_name.to_string() })?;

        let (current_state, entered_at) = self
            .create_instance_then(trait_name, state_entity, stamp.now as i64, |state| (state.current_state.clone(), state.entered_at))
            .map_err(|e| KernelError::Internal(e.to_string()))?;

        // `appliesTo` lists the trait states the tick runs in; none listed = every state. A tick with `afterEntryMs`
        // also waits until its row has been in that state that long (EXEC-TICK-8).
        let too_soon = tick
            .after_entry_ms
            .is_some_and(|bound| (stamp.now as i64).saturating_sub(entered_at) < bound as i64);
        if too_soon
            || tick
                .applies_to
                .as_ref()
                .is_some_and(|states| !states.is_empty() && !states.contains(&current_state))
        {
            return Ok(ProcessEventResult {
                cost: None,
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
                collapsed: Vec::new(),
                consumed_emits: Vec::new(),
                emit_source: BusEventSource::default(),
                failure: None,
                written: SharedEntity::null(),
                callsite_payload: None,
            });
        }

        self.note_frame(trait_name, &current_state, tick_name, entity_id, stamp.now);
        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(trait_name);
        let (mut ctx, entity_data) = self.tick_context(&trait_def, &current_state, entity_id, stamp.now)?;
        if self.step_io().suspended() {
            return Err(Fault::Suspended);
        }
        let not_due = tick.at.as_ref().is_some_and(|at| !self.instant_reached(trait_name, tick_name, at, &ctx, stamp.now));

        let unit_steps = self.enter_unit_steps(trait_name, tick_name, entity_id);
        // Guard gates the tick exactly like the JS runtime — evaluated through the one
        // canonical evaluator, never a re-implemented predicate.
        let guard_fails = |guard: &SExpression| !matches!(Evaluator::new().evaluate_guard(guard, &ctx), Ok(true));
        if not_due || tick.guard.as_ref().is_some_and(guard_fails) {
            {
                return Ok(ProcessEventResult {
                    cost: None,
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
                    collapsed: Vec::new(),
                    consumed_emits: Vec::new(),
                    emit_source: BusEventSource::default(),
                    failure: None,
                    written: SharedEntity::null(),
                    callsite_payload: None,
                });
            }
        }

        *self.scratch().step_site.write() = Some((trait_name.to_string(), false));
        let tick_step = self.enter_tick_step();
        let executed = self.execute_effects_with_entity(&tick.effects, &ctx);
        drop(tick_step);
        *self.scratch().step_site.write() = None;
        drop(unit_steps);
        let (effect_results, captured_entity_data, scopes) = executed?;

        // Effective entity = base entity with the tick's `set` fields merged in.
        // Persist the MERGED entity (read-modify-write), not the partial — same
        // reasoning as process_event: a replace-write of only the tick's Set fields
        // would drop every untouched field on the next render.
        let captured_entity_data = SharedEntity::from_value(captured_entity_data);
        let written = captured_entity_data.clone();
        let effective_entity = entity_data.merged(&captured_entity_data);

        ctx.set_entity_shared(effective_entity.clone());
        let sources = render_sources(&effect_results, &scopes);
        let mut effect_results = effect_results
            .into_iter()
            .enumerate()
            .map(|(index, er)| self.resolve_render_result(trait_name, entity_id, er, &scoped(&ctx, scope_at(&scopes, index))))
            .collect::<Vec<_>>();
        self.inject_relation_options(trait_name, &mut effect_results);
        let failure = self.deliver_remote_emits(trait_name, false, &mut effect_results);
        if self.step_io().suspended() {
            return Err(Fault::Suspended);
        }

        if captured_entity_data.fields().is_some_and(|o| !o.is_empty()) {
            self.write_trait_frame(trait_name, entity_type, entity_id, &captured_entity_data);
        }

        self.record_renders(trait_name, entity_id, sources, &mut effect_results, &ctx);

        Ok(ProcessEventResult {
            cost: None,
            event: None,
            executed: true,
            previous_state: current_state.clone(),
            new_state: current_state,
            effects_executed: effect_results.len(),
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
            collapsed: Vec::new(),
            consumed_emits: Vec::new(),
            emit_source: {
                let mut source = self.emit_source(trait_name);
                source.tick = Some(tick_name.to_string());
                source
            },
            failure,
            written,
            callsite_payload: None,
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
    pub fn dispatch_tick(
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
            dispatched.rerenders = self.run_entry(|kernel| Ok(kernel.rerender_stale()))?;
        }
        Ok(dispatched)
        })
    }

    /// [`Self::dispatch_tick`] without the repaint pass: `rerenders` is empty and the caller owns the
    /// [`Self::rerender_stale`] call. A host frame running many ticks calls it once after the last
    /// one, so the render store is scanned once per frame instead of once per tick.
    pub fn dispatch_tick_unrepainted(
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

    /// The tick's own effects only: no emit of it has run through the cascade yet ([`Self::dispatch_tick_emits`]).
    /// A host frame seals each tick's own writes against the view record before that tick's cascade reads them,
    /// keeping the server-role order: one tick's own effects, then its cascade, then the next tick (K5).
    pub fn dispatch_tick_own(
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
        let (trait_name, entity_id, tick_name, client_id) = (trait_name.to_string(), entity_id.map(str::to_string), tick_name.to_string(), client_id.map(str::to_string));
        self.run_entry(move |kernel| kernel.dispatch_tick_own_in_turn(&trait_name, entity_id.as_deref(), &tick_name, client_id.as_deref()))
    }

    fn dispatch_tick_own_in_turn(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        client_id: Option<&str>,
    ) -> Result<TickDispatch, KernelError> {
        self.admit_entry()?;
        let _restore = self.restore_on_crash();
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON).to_string();
        self.ensure_trait_loaded(trait_name)?;
        if !self.registry.trait_definitions.read().contains_key(trait_name) {
            return Err(KernelError::TraitNotFound(trait_name.to_string()));
        }
        // The leg replays the tick from the pre-tick row, so the store applies its writes once.
        let pre_tick_row = self.snapshot_trait(trait_name, Some(&eid)).entity;

        let outcome = self.process_tick_admitted(trait_name, Some(&eid), tick_name)?;
        let (tick_own, _) = self.drain_server_leg_collector();
        // The tick's own delegated effects, by where their data lives: browser-stored data
        // leaves as one `runTick` leg; server-owned work in a browser-run tick is an
        // `orb validate` error (ORB_T_CLIENT_TICK_SERVER_EFFECT), so reaching here is a bug.
        let (browser_own, server_own): (Vec<Effect>, Vec<Effect>) = if tick_own.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let residence = orbital_core_base::runs_on::Residence::of_entities(
                self.registry.entity_definitions.read().values(),
            );
            tick_own
                .into_iter()
                .partition(|effect| browser_data_effect(effect, &residence))
        };
        let discarded_server_effects = server_own.len();
        if !server_own.is_empty() {
            tracing::error!(
                target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                trait_name = %trait_name, tick = %tick_name, discarded = server_own.len(),
                "browser-run tick reached the server — orb validate should have rejected it (ORB_T_CLIENT_TICK_SERVER_EFFECT)",
            );
        }
        let browser_leg = (!browser_own.is_empty()).then(|| EventRequest {
            event: orbital_core_base::bus_event::tick_event_key(tick_name),
            run_tick: Some(crate::effects::response::RunTick {
                trait_name: trait_name.to_string(),
                tick: tick_name.to_string(),
            }),
            tick: Some(tick_name.to_string()),
            entity_id: Some(eid.clone()),
            target_trait: Some(trait_name.to_string()),
            client_id: client_id.map(str::to_string),
            source_trait: Some(trait_name.to_string()),
            traits: Some(vec![TraitFrom {
                r#trait: trait_name.to_string(),
                from: outcome.previous_state.clone(),
                event: None,
            }]),
            entity_by_trait: (!pre_tick_row.is_null())
                .then(|| ValueMap::from_iter([(trait_name.into(), pre_tick_row.clone())])),
            ..Default::default()
        });
        if !outcome.executed {
            return Ok(TickDispatch {
                outcome,
                discarded_server_effects,
                browser_leg,
                emits: Vec::new(),
                rerenders: Vec::new(),
            });
        }

        Ok(TickDispatch {
            outcome,
            discarded_server_effects,
            browser_leg,
            emits: Vec::new(),
            rerenders: Vec::new(),
        })
    }

    /// Take each `emit` an executed tick ran (`outcome`, from [`Self::dispatch_tick_own`]) through the normal cascade.
    pub fn dispatch_tick_emits(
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
        let mut emits = Vec::new();
        for er in outcome.effect_results.iter().filter(|er| !er.is_failed()) {
            let Effect::Emit {
                event: emitted,
                payload: ep,
            } = &er.effect
            else {
                continue;
            };
            let begin = (trait_name.to_string(), entity_id.map(str::to_string), tick_name.to_string(), outcome.new_state.clone(), emitted.clone(), ep.clone());
            let begun = self.run_entry(move |kernel| kernel.begin_tick_emit(&begin.0, begin.1.as_deref(), &begin.2, &begin.3, &begin.4, &begin.5))?;
            let TickEmitBegun { queue, mode, snapshot, seed_row } = begun;
            let row = entity_id.map(str::to_string);
            let outcomes = self.run_here(move |kernel| kernel.start_dispatch_announce(queue, row.as_deref()))?;
            let finish = (trait_name.to_string(), entity_id.map(str::to_string), tick_name.to_string(), client_id.map(str::to_string), emitted.clone(), ep.clone());
            let dispatch = self.run_entry(move |kernel| {
                let _stamp = kernel.begin_dispatch();
                let response = kernel.response_for(&outcomes, &finish.0, &finish.4);
                Ok(kernel.finish_client_dispatch(LegSeed {
                    trait_name: &finish.0,
                    event: &finish.4,
                    payload: finish.5.clone(),
                    entity_id: finish.1.as_deref(),
                    client_id: finish.3.as_deref(),
                    tick: Some(&finish.2),
                    mode,
                    snapshot,
                    seed_row: &seed_row,
                    outcomes: &outcomes,
                    response,
                }))
            })?;
            emits.push(TickEmit {
                event: emitted.clone(),
                payload: ep.clone(),
                dispatch,
            });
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
        let trait_def = self
            .registry.trait_definitions
            .read()
            .get(trait_name)
            .cloned()
            .ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))?;
        let mut source = self.emit_source(trait_name);
        source.tick = Some(tick_name.to_string());
        let mode = self.dispatch_mode_of(&trait_def);
        let snapshot = matches!(mode, DispatchMode::RuntimeOptimistic).then(|| self.snapshot_trait(trait_name, Some(eid)));
        let seed_row = self.snapshot_trait(trait_name, Some(eid)).entity;
        let _stamp = self.begin_dispatch();
        let mut own = Vec::new();
        let mut fanned = Vec::new();
        let handled = self.trait_handles(trait_name, new_state, emitted);
        self.emit_followup(trait_name, &source, handled, false, emitted, payload, &mut own, &mut fanned);
        Ok(TickEmitBegun { queue: own.into_iter().chain(fanned).collect(), mode, snapshot, seed_row })
    }
}

/// An emit of a tick read for its cascade ([`RuntimeKernel::begin_tick_emit`]).
struct TickEmitBegun {
    queue: VecDeque<CascadeItem>,
    mode: DispatchMode,
    snapshot: Option<TraitSnapshot>,
    seed_row: Value,
}
