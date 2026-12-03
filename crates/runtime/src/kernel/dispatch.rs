//! Processing an event on a trait: the composed step and its payload checks.

use super::*;
use orbital_core_eval::evaluator::context::StepFacts;
use orbital_core_eval::state_machine::core::StateMachineCore;

impl RuntimeKernel {
    /// The one place a trait instance of row `row` is created: held in the record of the process that owns the row at its
    /// initial state, and, when `row` is an open store frame's key, held by that frame's record so the frame's exit drops
    /// it (EXEC-STORE-4). The instance, made or already there, is a copy.
    pub(super) fn create_instance(&self, trait_name: &str, row: &str, now_ms: i64) -> Result<TraitState, OrbitalError> {
        self.create_instance_then(trait_name, row, now_ms, |state| state.clone())
    }

    /// [`Self::create_instance`] with `f` applied to the instance under the same hold of its record.
    pub(super) fn create_instance_then<R>(&self, trait_name: &str, row: &str, now_ms: i64, f: impl FnOnce(&mut TraitState) -> R) -> Result<R, OrbitalError> {
        let trait_def = self
            .registry
            .trait_definitions
            .read()
            .get(trait_name)
            .cloned()
            .ok_or_else(|| OrbitalError::StateMachine(format!("Trait not found: {}", trait_name)))?;
        let (created, applied) = self
            .write_states(trait_name, row, |states| {
                let created = states.get_state(trait_name, Some(row)).is_none();
                states.get_or_create_state(&trait_def, Some(row), now_ms)?;
                let state = states
                    .get_state_mut(trait_name, Some(row))
                    .ok_or_else(|| OrbitalError::StateMachine(format!("Trait instance not held: {}", trait_name)))?;
                Ok::<_, OrbitalError>((created, f(state)))
            })
            .ok_or_else(|| OrbitalError::StateMachine(format!("No process holds {trait_name} at {row}")))??;
        if created {
            self.records.hold_in_frame(row, trait_name);
        }
        Ok(applied)
    }

    pub(super) fn write_states<R>(&self, trait_name: &str, row: &str, f: impl FnOnce(&mut StateMachineManager) -> R) -> Option<R> {
        self.turn_here().write_states(trait_name, row, f)
    }

    /// What evaluating `trait_name`'s guards and transitions needs, held apart from the states: the step evaluates with
    /// no lock on them, so owners stepping other instances evaluate at once, and `commit_transition` writes the state
    /// chosen (P-057).
    pub(super) fn evaluator_for(&self, trait_name: &str) -> Result<(StateMachineCore, Arc<TraitDefinition>), OrbitalError> {
        let trait_def = self
            .registry
            .trait_definitions
            .read()
            .get(trait_name)
            .cloned()
            .ok_or_else(|| OrbitalError::StateMachine(format!("Trait not found: {}", trait_name)))?;
        Ok((self.machine.clone(), trait_def))
    }

    pub(super) fn step_context(&self, facts: StepFacts) -> BindingContext {
        self.turn_here().step_context(facts)
    }

    pub(super) fn step_facts(&self, trait_def: &TraitDefinition, state: &str, payload: Value, user: &Value, now: f64) -> StepFacts {
        self.turn_here().step_facts(trait_def, state, payload, user, now)
    }

    pub fn process_event(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<ProcessEventResult, KernelError> {
        self.turn_here().process_event(trait_name, entity_id, event_name, payload)
    }

    fn process_event_uncontained(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<ProcessEventResult, KernelError> {
        self.turn_here().process_event_uncontained(trait_name, entity_id, event_name, payload)
    }

    fn process_event_in_turn(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<ProcessEventResult, KernelError> {
        self.turn_here().process_event_in_turn(trait_name, entity_id, event_name, payload)
    }

    pub(super) fn process_event_in_dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Arc<Value>,
        view: Option<&DispatchView>,
        follow_on: bool,
    ) -> Result<ProcessEventResult, Fault> {
        self.turn_here().process_event_in_dispatch(trait_name, entity_id, event_name, payload, view, follow_on)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn process_event_composed(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Arc<Value>,
        view: Option<&DispatchView>,
        follow_on: bool,
        callsite: Option<&Value>,
    ) -> Result<ProcessEventResult, Fault> {
        self.turn_here().process_event_composed(trait_name, entity_id, event_name, payload, view, follow_on, callsite)
    }

    #[allow(clippy::too_many_arguments)]
    fn process_event_unmetered(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Arc<Value>,
        view: Option<&DispatchView>,
        follow_on: bool,
        callsite: Option<&Value>,
    ) -> Result<ProcessEventResult, Fault> {
        self.turn_here().process_event_unmetered(trait_name, entity_id, event_name, payload, view, follow_on, callsite)
    }

    /// The refusal text when `payload` does not satisfy the `payloadSchema` any of `targets` (trait, the event it
    /// receives) declares, including nested fields and program-defined types. `None` when it does.
    pub fn payload_rejection<'a>(
        &self,
        targets: impl IntoIterator<Item = (&'a str, &'a str)>,
        payload: &Value,
    ) -> Option<String> {
        let mut failures = Vec::new();
        let definitions = self.registry.trait_definitions.read();
        for (trait_name, event) in targets {
            let Some(schema) = definitions
                .get(trait_name)
                .and_then(|definition| definition.state_machine.events.as_ref())
                .and_then(|events| events.iter().find(|declared| declared.key == event))
                .and_then(|declared| declared.payload_schema.as_deref())
            else {
                continue;
            };
            failures.extend(self.payload_failures(trait_name, event, schema, payload));
        }
        drop(definitions);
        (!failures.is_empty())
            .then(|| crate::payload_validation::format_payload_failures(&failures))
    }

    /// The refusal text when an emit `result` made contradicts the emitting trait's declaration of that emit: each emit
    /// is checked once, where it is emitted, against its emitter's type; a listener's declared payload is a view it
    /// reads through (EXEC-EVAL-10).
    pub(crate) fn emit_rejection(&self, trait_name: &str, result: Option<&ProcessEventResult>) -> Option<String> {
        let result = result?;
        let definition = self.registry.trait_definitions.read().get(trait_name).cloned()?;
        let declared = definition.emits.as_deref()?;
        result.effect_results.iter().find_map(|er| {
            let Effect::Emit { event, payload } = &er.effect else {
                return None;
            };
            if matches!(er.outcome, orbital_core_base::effect_types::EffectOutcome::Failed) {
                return None;
            }
            let schema = declared.iter().find(|emit| &emit.event == event)?.payload_schema.as_deref()?;
            let failures = self.payload_failures(trait_name, event, schema, payload);
            (!failures.is_empty()).then(|| {
                format!("{trait_name} emitted {}", crate::payload_validation::format_payload_failures(&failures))
            })
        })
    }

    /// The fields of `payload` that break `schema`, `trait_name`'s declaration of `event`, read with the types of
    /// the trait's program: an orbital's own type shadows the program's, which shadows an entity of the same name.
    fn payload_failures(
        &self,
        trait_name: &str,
        event: &str,
        schema: &[orbital_core_base::schema::types::PayloadField],
        payload: &Value,
    ) -> Vec<crate::payload_validation::PayloadFailure> {
        use orbital_core_base::ir::types::declared_alias_shape;
        let entities = self.registry.entity_definitions.read();
        let schemas = self.registry.schemas.read();
        let homes = self.registry.trait_homes.read();
        let home = homes.get(trait_name).and_then(|(name, index)| schemas.get(name).map(|program| (program, *index)));
        let resolve = |name: &str| {
            let alias = home.and_then(|(program, index)| {
                program
                    .orbitals
                    .get(index)
                    .and_then(|orbital| orbital.types.as_ref())
                    .and_then(|aliases| aliases.get(name))
                    .or_else(|| program.types.as_ref().and_then(|aliases| aliases.get(name)))
            });
            match alias {
                Some(members) => declared_alias_shape(members).map(Some),
                None => entities.get(name).map(|def| super::row_intake::entity_struct(def)).transpose(),
            }
        };
        let entity_row = |name: &str| entities.get(name).map(|def| super::row_intake::entity_struct(def));
        crate::payload_validation::validate_event_payload_with_context(event, payload, schema, &resolve, &entity_row)
    }

    /// The entry check of an external event, a client's UI event included: a payload that does not satisfy its
    /// declared event is refused before any transition runs (G-CROSS-335).
    pub(crate) fn require_payload<'a>(
        &self,
        targets: impl IntoIterator<Item = (&'a str, &'a str)>,
        payload: &Value,
    ) -> Result<(), KernelError> {
        let targets: Vec<(&'a str, &'a str)> = targets.into_iter().collect();
        for (trait_name, _) in &targets {
            self.ensure_trait_loaded(trait_name)?;
        }
        match self.payload_rejection(targets, payload) {
            Some(message) => Err(KernelError::PayloadInvalid(message)),
            None => Ok(()),
        }
    }

    /// The payload `payloadSchema` `trait_name` declares for `event`, when it declares one.
    pub fn event_payload_schema(
        &self,
        trait_name: &str,
        event: &str,
    ) -> Option<orbital_core_base::value::Shared<Vec<orbital_core_base::schema::types::PayloadField>>> {
        self.registry.trait_definitions
            .read()
            .get(trait_name)?
            .state_machine
            .events
            .as_ref()?
            .iter()
            .find(|e| e.key == event)?
            .payload_schema
            .clone()
    }
}

impl crate::kernel::Turn<'_> {
    /// `f` over the states of the record that owns `trait_name`'s instance `row`, made when it has none.
    pub(super) fn write_states<R>(&self, trait_name: &str, row: &str, f: impl FnOnce(&mut StateMachineManager) -> R) -> Option<R> {
        let process = self.row_process(trait_name, row)?;
        Some(self.records.write_key(&process, |record| f(&mut record.states)))
    }

    /// The one context every step reads (EXEC-STEP-1a): the dispatch stamp, the viewer, locale, theme, pages and the
    /// trait's `config`, with the kernel's hooks. A transition, a tick and a listener's `when` guard all build it here;
    /// each adds only what it alone holds (entity, dispatch view, callsite).
    pub(super) fn step_context(&self, facts: StepFacts) -> BindingContext {
        let mut ctx = self.with_viewer_i18n(BindingContext::for_step(facts)).build();
        ctx.set_prob_entropy(self.prob_entropy());
        ctx.set_sealed_outputs(self.sealed_outputs());
        ctx.set_kernel_mem(self.kernel_mem());
        ctx.set_kernel_introspect(self.kernel_introspect());
        ctx
    }

    /// The facts of a step of `trait_def` in `state` at `now`: `payload` is the event's, `user` the viewer, the config the
    /// trait's resolved defaults with its `@user` forwards bound.
    pub(super) fn step_facts(&self, trait_def: &TraitDefinition, state: &str, payload: Value, user: &Value, now: f64) -> StepFacts {
        StepFacts {
            now,
            payload,
            state: Value::string(state.to_string()),
            user: user.clone(),
            current_theme: Value::String(self.current_theme_key_for_trait(&trait_def.name).into()),
            pages: self.presentation.nav_pages.read().clone(),
            config: self.step_config(trait_def, user),
        }
    }

    /// Process an event for a specific entity.
    pub fn process_event(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<ProcessEventResult, KernelError> {
        self.contain_dispatch(move || self.process_event_uncontained(trait_name, entity_id, event_name, payload))
    }

    fn process_event_uncontained(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<ProcessEventResult, KernelError> {
        if let Some(owner) = self.session_entry_owner() {
            return self.on(&owner).process_event(trait_name, entity_id, event_name, payload);
        }
        let (trait_name, entity_id, event_name) = (trait_name.to_string(), entity_id.map(str::to_string), event_name.to_string());
        self.run_entry(move |kernel| kernel.process_event_in_turn(&trait_name, entity_id.as_deref(), &event_name, payload))
    }

    fn process_event_in_turn(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<ProcessEventResult, KernelError> {
        self.admit_entry()?;
        let _restore = self.restore_on_crash();
        // It steps as who it started as (EXEC-FIELD-3), so its writes know whether that is the anonymous viewer (EXEC-FIELD-4).
        let _identity = self
            .run_identity()
            .is_none()
            .then(|| self.enter_run_identity(self.starting_identity(self.thread_asker().as_ref().or(self.thread_session().as_ref()))));
        self.process_event_in_dispatch(trait_name, entity_id, event_name, Arc::new(payload), None, false)
            .map_err(Fault::into_kernel)
    }

    /// `process_event` inside a dispatch: `view` supplies `@event`/`@prevEvents`/`@prevStates`.
    /// Guards read the source state; effects read the target (Runtime Spec Clause 3.3).
    pub(super) fn process_event_in_dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Arc<Value>,
        view: Option<&DispatchView>,
        follow_on: bool,
    ) -> Result<ProcessEventResult, Fault> {
        self.process_event_composed(
            trait_name, entity_id, event_name, payload, view, follow_on, None,
        )
    }

    /// [`Self::process_event_in_dispatch`] with an explicit `@callsitePayload` (a repaint of an embedded
    /// child under its composer's payload); `None` reads the payload the trait was last composed with.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn process_event_composed(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Arc<Value>,
        view: Option<&DispatchView>,
        follow_on: bool,
        callsite: Option<&Value>,
    ) -> Result<ProcessEventResult, Fault> {
        let started = self.cost_begin();
        let began = super::scheduler::clock_ns();
        let stepped = self.process_event_unmetered(trait_name, entity_id, event_name, payload, view, follow_on, callsite);
        let spent = super::scheduler::clock_ns().saturating_sub(began);
        {
            let mut costs = self.step_costs.lock();
            let entry = costs.entry((trait_name.to_string(), event_name.to_string())).or_default();
            entry.0 += 1;
            entry.1 += spent;
        }
        let mut result = stepped?;
        result.cost = started.map(orbital_core_base::cost::CostStart::finish);
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn process_event_unmetered(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Arc<Value>,
        view: Option<&DispatchView>,
        follow_on: bool,
        callsite: Option<&Value>,
    ) -> Result<ProcessEventResult, Fault> {
        // An id-less event (`entity_id: None`) still needs somewhere to keep
        // `@entity` writes across transitions, so the kernel keys a per-trait
        // frame under the literal id "singleton" — one frame per (trait,
        // "singleton") pair, not per row. The compiled TS server reproduces
        // the same view via `@almadar/core`'s `resolveEntityView` (`frame <
        // row < id` precedence), with `OirEntity::frame_fields()` (the
        // `@intrinsic` fields) as the one allow-list for what belongs in the
        // frame tier on both paths.
        let entity_id = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let stamp = self.begin_dispatch();
        let _transition = tracing::trace_span!(target: orbital_core_base::logging::ns::RUNTIME_EFFECTS, "transition", trait_name = %trait_name, event = %event_name).entered();
        let _log_tags = self.log_tags.read().clone().map(orbital_core_base::logging::log_tags);

        debug!(
            trait_name = %trait_name,
            entity_id = %entity_id,
            event = %event_name,
            "Processing event"
        );
        tracing::trace!(trait_name = %trait_name, event = %event_name, payload = ?payload, "event payload");

        self.ensure_trait_loaded(trait_name)?;
        self.settle_deferred_asks(trait_name, entity_id, event_name, &payload);
        let trait_def = self
            .registry.trait_definitions
            .read()
            .get(trait_name)
            .cloned()
            .ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))?;

        let handed = {
            let scratch = self.scratch();
            let mut slot = scratch.suspended_commit.write();
            if slot.as_ref().is_some_and(|c| c.trait_name == trait_name && c.entity_id == entity_id) {
                slot.take()
            } else {
                None
            }
        };
        let mut replay = handed.map(|commit| Replay { kernel: self.kernel(), commit: Some(commit) });
        let current_state = match replay.as_ref().and_then(|r| r.commit.as_ref()) {
            Some(commit) => commit.from.clone(),
            None => {
                match self.held_state(trait_name, entity_id) {
                    Some(state) => state,
                    None => self
                        .create_instance(trait_name, entity_id, stamp.now as i64)
                        .map_err(|e| KernelError::Internal(e.to_string()))?,
                }
            }
        };

        // `@payload` is this event's own payload; an absent one reads `{}` (drift D-2).
        let effective_payload = if payload.is_null() {
            Value::object(ValueMap::default())
        } else {
            Value::clone(&payload)
        };

        let user = self.session_user()?;
        let mut ctx = self.step_context(self.step_facts(
            &trait_def,
            &current_state.current_state,
            effective_payload.clone(),
            &user,
            stamp.now,
        ));
        self.note_frame(trait_name, &current_state.current_state, event_name, entity_id, stamp.now);
        if let Some(view) = view {
            view.apply(&mut ctx);
        }
        let capture = callsite
            .cloned()
            .or_else(|| self.composed_of(trait_name));
        if let Some(capture) = &capture {
            ctx.set_callsite_payload(capture.clone());
        }

        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(trait_name);
        let entity_data = self.read_trait_entity(trait_name, entity_type, entity_id);
        if self.step_io().suspended() {
            return Err(Fault::Suspended);
        }
        let entity_data = self.with_store_ask_id(entity_data, entity_id);
        if !entity_data.is_null() {
            ctx.set_entity_shared(entity_data.clone());
        }
        debug!(
            target: "almadar::kernel",
            entity_type = %entity_type,
            entity_id = %entity_id,
            resolved = !entity_data.is_null(),
            entity_keys = ?entity_data.fields().map(|o| o.keys().collect::<Vec<_>>()),
            "kernel: entity read for @entity bindings"
        );

        let event_payload = EventPayload {
            event: event_name.to_string(),
            data: Value::clone(&payload),
            source: Some(entity_id.to_string()),
            timestamp: stamp.now as i64,
        };

        // Guard/transition evaluation runs against `ctx` — the SAME context
        // already built above with payload/state/entity/user/config/currentTheme
        // — instead of a second, state+entity-only context the manager would
        // otherwise build from scratch (§157 `identity`: this is what makes
        // `(when ["=", "@user.role", ...])` / `@config.*` guards see real values
        // on the Rust path).
        // Guards and the transition are evaluated with no state lock and only the chosen state is written: the owner's
        // turn keeps every other step off this instance meanwhile (EXEC-CONC-13), and its effects run with no state
        // lock, so one that reads states or dispatches in place never waits on its own dispatch (EXEC-QUEUE-11).
        let unit_steps = self.enter_unit_steps(trait_name, event_name, entity_id);
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.schedule_point("guard-begin");
        let (machine, definition) = self.evaluator_for(trait_name).map_err(|e| KernelError::Internal(e.to_string()))?;
        let result = machine
            .process_event_shared(&definition, &current_state.current_state, &event_payload, &ctx.child())
            .map_err(|e| KernelError::Internal(e.to_string()))?;
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.schedule_point("guard-end");
        if result.executed {
            match (replay.as_mut().and_then(|r| r.commit.take()), &result.new_state) {
                (Some(commit), Some(new_state)) => self.commit_replayed(commit, new_state, ctx.now_millis() as i64),
                (Some(commit), None) => self.return_unmoved(&commit),
                (None, Some(new_state)) => {
                    self.write_states(trait_name, entity_id, |states| states.commit_transition(&definition, Some(entity_id), new_state, ctx.now_millis() as i64))
                        .ok_or_else(|| KernelError::ProcessNotFound { trait_name: trait_name.to_string(), entity_id: entity_id.to_string() })?
                        .map_err(|e| KernelError::Internal(e.to_string()))?;
                }
                (None, None) => {}
            }
        }

        if result.executed {
            let new_state = result
                .new_state
                .clone()
                .unwrap_or(current_state.current_state.clone());
            ctx.set_state(Value::string(new_state.clone()));
            ctx.from_state = Some(std::sync::Arc::from(current_state.current_state.as_str()));
            ctx.to_state = Some(std::sync::Arc::from(new_state.as_str()));
            *self.scratch().step_site.write() = Some((trait_name.to_string(), follow_on));
            *self.scratch().step_frame.write() = Some(entity_id.to_string());
            let traced = self.execute_effects_traced(result.effects(), &ctx, Some(trait_name));
            *self.scratch().step_site.write() = None;
            *self.scratch().step_frame.write() = None;
            let (effect_results, captured_entity_data, effect_runs, failure, scopes) = traced?;
            drop(unit_steps);

            // Effective entity = read entity with Set-effect fields merged in. Persist
            // the MERGED entity (read-modify-write), never the partial
            // `captured_entity_data` (only the Set-touched fields): a replace-write of
            // the partial would drop every untouched field, so a later re-render's
            // `@entity.<untouched-field>` (tabs `activeTab: @entity.filterKind`, board
            // `current*` card fields, …) reverts to a literal token. The merged value is
            // also what render-ui resolves against below and what the client receives.
            let captured_entity_data = SharedEntity::from_value(captured_entity_data);
            let written = captured_entity_data.clone();
            let effective_entity = entity_data.merged(&captured_entity_data);

            // Resolve EVERY binding (@payload.X / @entity.X / @config.X / @state / @user)
            // in the client-facing effects against the full context, through the ONE
            // canonical resolver — `@payload` is a typed payload so `X` is arbitrary; no
            // per-field special-cases. The entity is the post-Set effective entity.
            ctx.set_entity_shared(effective_entity.clone());
            let sources = render_sources(&effect_results, &scopes);
            let mut effect_results = effect_results
                .into_iter()
                .enumerate()
                .map(|(index, er)| self.resolve_render_result(trait_name, entity_id, er, &scoped(&ctx, scope_at(&scopes, index))))
                .collect::<Vec<_>>();
            let mut failure = failure;
            if failure.is_none() {
                failure = effect_results
                    .iter()
                    .find(|r| is_thrown_failure(r))
                    .map(|thrown| thrown.error.clone().unwrap_or_default());
                if failure.is_some() {
                    effect_results.retain(is_thrown_failure);
                }
            }
            self.inject_relation_options(trait_name, &mut effect_results);
            if let Some(refused) =
                self.deliver_remote_emits(trait_name, follow_on, &mut effect_results)
            {
                if failure.is_none() {
                    failure = Some(refused);
                }
            }
            // A host dispatch's seed reaches a listener placed in another unit as an envelope, as an emit does, sent in
            // the step like its emits (EXEC-QUEUE-9, owner 2026-11-12, G-ORB-325).
            if !follow_on {
                if let Some(refused) = self.deliver_remote_seed(trait_name, event_name, &payload) {
                    failure.get_or_insert(refused);
                }
            }
            // Read before the frame write below and before the suspension check, so a read that suspends replays the
            // step like any other answer it waits for.
            let entity_after = self
                .record_entity_after
                .load(std::sync::atomic::Ordering::Relaxed)
                .then(|| {
                    self.read_trait_entity(trait_name, entity_type, entity_id)
                        .merged(&captured_entity_data)
                });
            if self.step_io().suspended() {
                // The transition is committed before its effects' I/O answers: an overlapping dispatch sees the
                // state it entered. The replay runs the step again from `from` (G-CROSS-259).
                *self.scratch().suspended_commit.write() = Some(ProvisionalCommit {
                    trait_name: trait_name.to_string(),
                    entity_id: entity_id.to_string(),
                    from: current_state,
                    to: new_state,
                    process: self.row_process(trait_name, entity_id),
                });
                return Err(Fault::Suspended);
            }

            if captured_entity_data.fields().is_some_and(|o| !o.is_empty()) {
                self.write_trait_frame(trait_name, entity_type, entity_id, &captured_entity_data);
            }

            info!(
                trait_name = %trait_name,
                entity_id = %entity_id,
                event = %event_name,
                new_state = %new_state,
                effects_count = effect_results.len(),
                "Event processed successfully"
            );

            self.record_renders(trait_name, entity_id, sources, &mut effect_results, &ctx);

            Ok(ProcessEventResult {
                cost: None,
                executed: true,
                previous_state: current_state.current_state.clone(),
                new_state,
                effects_executed: effect_results.len(),
                effect_results,
                entity_data: effective_entity,
                linked_entity: entity_type.to_string(),
                event: Some(event_name.to_string()),
                payload: payload.clone(),
                entry: Some(DeliveryEntry {
                    entity_before: entity_data,
                    entity_after,
                    view: view.cloned().unwrap_or_default(),
                }),
                fired_arm: result.fired_arm,
                transition_index: result.transition_index,
                entity_id: entity_id.to_string(),
                state_entity_id: entity_id.to_string(),
                guards: result.guards.clone(),
                effect_runs,
                cascade_dropped: Vec::new(),
                cascade_cut: None,
                collapsed: Vec::new(),
                consumed_emits: Vec::new(),
                emit_source: self.emit_source_on(trait_name, entity_id),
                failure,
                written,
                callsite_payload: capture,
            })
        } else {
            debug!(
                trait_name = %trait_name,
                entity_id = %entity_id,
                event = %event_name,
                "Event not processed (guard blocked or no matching transition)"
            );

            let entity_data = if entity_data.is_null() {
                SharedEntity::empty_object()
            } else {
                entity_data
            };

            // EXEC-STEP-5: a step that does not fire repaints the slots the state renders into; each shows what it
            // holds now (EXEC-RENDER-4), and a trait that has painted nothing shows the entering transition's render.
            // What a slot holds is the kernel's own render or, on a client, what the host painted there since.
            drop(unit_steps);
            let held = self.renders.read().shown(self.thread_session().as_deref(), trait_name, &self.session_eid(entity_id));
            let sources = state_render_sources(&trait_def, &current_state.current_state)?
                .into_iter()
                .map(|(slot, content)| (slot, content, None))
                .collect();
            let render_steps = self.enter_unit_steps(trait_name, event_name, entity_id);
            let mut state_effects = self.get_state_render_effects(
                &trait_def,
                &current_state.current_state,
                &ctx,
                &entity_data,
            )?;
            drop(render_steps);
            if held.is_empty() {
                self.record_renders(trait_name, entity_id, sources, &mut state_effects, &ctx);
            } else {
                let mut slots: Vec<String> = Vec::new();
                for er in &state_effects {
                    if let Effect::RenderUi { slot, .. } = &er.effect {
                        if !slots.contains(slot) {
                            slots.push(slot.clone());
                        }
                    }
                }
                state_effects = slots
                    .into_iter()
                    .filter_map(|slot| {
                        let painted = held.iter().find(|(held_slot, _)| *held_slot == slot);
                        match painted {
                            Some((_, content)) => Some(EffectResult::executed(Effect::RenderUi {
                                slot,
                                content: content.clone(),
                            })),
                            None => state_effects
                                .iter()
                                .rev()
                                .find(|er| matches!(&er.effect, Effect::RenderUi { slot: s, .. } if *s == slot))
                                .cloned(),
                        }
                    })
                    .collect();
            }

            Ok(ProcessEventResult {
                cost: None,
                event: None,
                executed: false,
                previous_state: current_state.current_state.clone(),
                new_state: current_state.current_state.clone(),
                effects_executed: 0,
                effect_results: state_effects,
                entity_data,
                linked_entity: entity_type.to_string(),
                payload: payload.clone(),
                entry: None,
                fired_arm: None,
                transition_index: None,
                entity_id: entity_id.to_string(),
                state_entity_id: entity_id.to_string(),
                guards: result.guards.clone(),
                effect_runs: Vec::new(),
                cascade_dropped: Vec::new(),
                cascade_cut: None,
                collapsed: Vec::new(),
                consumed_emits: Vec::new(),
                emit_source: self.emit_source_on(trait_name, entity_id),
                failure: None,
                written: SharedEntity::null(),
                callsite_payload: None,
            })
        }
    }
}

/// A step replayed after its transition was committed provisionally (G-CROSS-259): it starts from the state it left
/// while the table keeps the state it entered (EXEC-QUEUE-11, G-ORBITAL-CORE-256). Ending without its transition, it
/// hands the commit to the next pass when it suspended again, or puts an unmoved trait back to the state it left.
struct Replay<'a> {
    kernel: &'a RuntimeKernel,
    commit: Option<ProvisionalCommit>,
}

impl Drop for Replay<'_> {
    fn drop(&mut self) {
        let Some(commit) = self.commit.take() else { return };
        if self.kernel.step_io().suspended() {
            *self.kernel.scratch().suspended_commit.write() = Some(commit);
        } else {
            self.kernel.return_unmoved(&commit);
        }
    }
}
