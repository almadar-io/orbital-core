//! Processing an event on a trait: the composed step and its payload checks.

use super::*;
use super::drawing::Painted;
use super::hop::{DeclaredByRef, DeclaredKind, HopFacts, HopKind, HopOutcome, HopReason};
use orbital_core_eval::evaluator::context::StepFacts;
use orbital_core_eval::state_machine::core::StateMachineCore;

impl crate::kernel::Turn<'_> {
    /// The one place a trait instance of row `row` is created: held in the record of the process that owns the row at its
    /// initial state, and, when `row` is an open store call's key, held by that frame's record so the frame's exit drops
    /// it (EXEC-STORE-4). The instance, made or already there, is a copy.
    pub(super) fn create_instance(&self, trait_name: &str, row: &str, now_ms: i64) -> Result<TraitState, OrbitalError> {
        self.create_instance_then(trait_name, row, now_ms, |state| state.clone())
    }

    /// [`Self::create_instance`] with `f` applied to the instance under the same hold of its record.
    pub(super) fn create_instance_then<R>(&self, trait_name: &str, row: &str, now_ms: i64, f: impl FnOnce(&mut TraitState) -> R) -> Result<R, OrbitalError> {
        let trait_def = self
            .kernel().program()
            .trait_definitions
            .get(trait_name)
            .cloned()
            .ok_or_else(|| OrbitalError::StateMachine(format!("Trait not found: {}", trait_name)))?;
        let (created, applied) = self
            .write_states(trait_name, row, |states| {
                let created = states.get_state_mut(trait_name, Some(row)).is_none();
                if created {
                    states.get_or_create_state(&trait_def, Some(row), now_ms)?;
                }
                let state = states
                    .get_state_mut(trait_name, Some(row))
                    .ok_or_else(|| OrbitalError::StateMachine(format!("Trait instance not held: {}", trait_name)))?;
                Ok::<_, OrbitalError>((created, f(state)))
            })
            .ok_or_else(|| OrbitalError::StateMachine(format!("No process holds {trait_name} at {row}")))??;
        if created {
            self.kernel().records.hold_in_frame(row, trait_name);
        }
        Ok(applied)
    }
}

/// One trait's event as [`RuntimeKernel::process_event_composed`] steps it.
pub(super) struct ComposedStep<'a> {
    pub(super) trait_name: &'a str,
    pub(super) entity_id: Option<&'a str>,
    /// The id the state is held under, when it is not the row's (EXEC-TICK-5).
    pub(super) state_id: Option<&'a str>,
    pub(super) event_name: &'a str,
    pub(super) payload: Arc<Value>,
    pub(super) view: Option<&'a DispatchView>,
    pub(super) follow_on: bool,
    /// An explicit `@callsitePayload`; `None` reads the one the trait was last composed with.
    pub(super) callsite: Option<&'a super::dispatch_scope::Composed>,
}

impl RuntimeKernel {
    /// What evaluating `trait_name`'s guards and transitions needs, held apart from the states: the step evaluates with
    /// no lock on them, so owners stepping other instances evaluate at once, and `commit_transition` writes the state
    /// chosen (P-057).
    pub(super) fn evaluator_for(&self, trait_name: &str) -> Result<(StateMachineCore, Arc<TraitDefinition>), OrbitalError> {
        let trait_def = self
            .program()
            .trait_definitions
            .get(trait_name)
            .cloned()
            .ok_or_else(|| OrbitalError::StateMachine(format!("Trait not found: {}", trait_name)))?;
        Ok((self.machine.clone(), trait_def))
    }

    /// The refusal text when `payload` does not satisfy the `payloadSchema` any of `targets` (trait, the event it
    /// receives) declares, including nested fields and program-defined types. `None` when it does.
    pub fn payload_rejection<'a>(
        &self,
        targets: impl IntoIterator<Item = (&'a str, &'a str)>,
        payload: &Value,
    ) -> Option<String> {
        let mut failures = Vec::new();
        let program = self.program();
        let definitions = &program.trait_definitions;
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
            if failures.is_empty() {
                if let Some(broken) = self.row_invariant_rejection(trait_name, event, schema, payload) {
                    drop(program);
                    return Some(broken);
                }
            }
        }
        drop(program);
        (!failures.is_empty())
            .then(|| crate::payload_validation::format_payload_failures(&failures))
    }

    /// `ORB_PAYLOAD_ROW_INVARIANT`: a payload field typed as an entity carries a row, and the row must satisfy that
    /// entity's `@invariant`s at intake (G-ORB-377), judged by the evaluator the guards use.
    fn row_invariant_rejection(
        &self,
        trait_name: &str,
        event: &str,
        schema: &[orbital_core_base::schema::types::PayloadField],
        payload: &Value,
    ) -> Option<String> {
        use orbital_core_eval::evaluator::{context::BindingContextBuilder, Evaluator};
        let program = self.program();
        let fields = payload.as_object()?;
        for field in schema {
            let (entity, listed) = match field.field_type.strip_prefix('[').and_then(|inner| inner.strip_suffix(']')) {
                Some(inner) => (inner, true),
                None => (field.field_type.as_str(), false),
            };
            let Some(invariants) = program.entity_definitions.get(entity).and_then(|def| def.invariants.as_ref()) else {
                continue;
            };
            let Some(value) = fields.get(&field.name) else { continue };
            let rows: Vec<(String, &Value)> = match (listed, value.as_boxed_list()) {
                (true, Some(items)) => items.iter().enumerate().map(|(i, item)| (format!("{}[{i}]", field.name), item)).collect(),
                (true, None) => continue,
                (false, _) => vec![(field.name.clone(), value)],
            };
            let evaluator = Evaluator::new();
            for (at, row) in rows {
            if row.as_object().is_none() { continue; }
            let ctx = BindingContextBuilder::new().entity(row.clone()).build();
            for invariant in invariants {
                let shown = orbital_core_base::schema::format_sexpr(invariant);
                let held = matches!(evaluator.evaluate(invariant, &ctx), Ok(Value::Bool(true)));
                if !held {
                    let message = format!(
                        "ORB_PAYLOAD_ROW_INVARIANT: event '{event}' of {trait_name}: field '{at}' is a {entity} row that breaks its invariant `{shown}`"
                    );
                    tracing::warn!("{message}");
                    return Some(message);
                }
            }
            }
        }
        None
    }

    /// The refusal text when an emit `result` made contradicts the emitting trait's declaration of that emit: each emit
    /// is checked once, where it is emitted, against its emitter's type; a listener's declared payload is a view it
    /// reads through (EXEC-EVAL-10).
    pub(crate) fn emit_rejection(&self, trait_name: &str, result: Option<&ProcessEventResult>) -> Option<String> {
        let result = result?;
        let definition = self.program().trait_definitions.get(trait_name).cloned()?;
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

    /// The fields of `payload` that break `schema`, `trait_name`'s declaration of `event`.
    fn payload_failures(
        &self,
        trait_name: &str,
        event: &str,
        schema: &[orbital_core_base::schema::types::PayloadField],
        payload: &Value,
    ) -> Vec<crate::payload_validation::PayloadFailure> {
        crate::payload_validation::validate_with_shapes(event, payload, schema, &|field| self.payload_shape(trait_name, field))
    }

    /// `field`'s declared shape in `trait_name`'s declaration, built once per registered program and found by the
    /// field's place: the snapshot holds its declarations alive, so no other field can be at that place.
    fn payload_shape(&self, trait_name: &str, field: &orbital_core_base::schema::types::PayloadField) -> crate::payload_validation::FieldShape {
        let program = self.program();
        let place = field as *const orbital_core_base::schema::types::PayloadField as usize;
        let build = || self.with_payload_types(trait_name, |resolve, entity_row| crate::payload_validation::field_shape(field, resolve, entity_row));
        match program.facts.payload_shapes.get(trait_name).and_then(|fields| fields.get(&place)) {
            Some(slot) => slot.get_or_init(build).clone(),
            None => build(),
        }
    }

    /// The declared instants of each emit `result` made, in the rendered form, by its emitter's declaration.
    pub(crate) fn canonical_emits(&self, trait_name: &str, result: Option<&mut ProcessEventResult>) {
        let Some(result) = result else { return };
        let program = self.program();
        let Some(declared) = program.trait_definitions.get(trait_name).and_then(|definition| definition.emits.as_deref()) else { return };
        for er in &mut result.effect_results {
            let Effect::Emit { event, payload } = &mut er.effect else { continue };
            let Some(schema) = declared.iter().find(|emit| &emit.event == event).and_then(|emit| emit.payload_schema.as_deref()) else {
                continue;
            };
            if let Some(canonical) = crate::payload_validation::canonical_with_shapes(payload, schema, &|field| self.payload_shape(trait_name, field)) {
                *payload = canonical;
            }
        }
    }

    /// Run `read` with the types of the trait's program: an orbital's own type shadows the program's, which shadows an
    /// entity of the same name.
    fn with_payload_types<R>(
        &self,
        trait_name: &str,
        read: impl FnOnce(
            &dyn Fn(&str) -> Result<Option<orbital_core_base::ir::types::OirType>, orbital_core_base::ir::types::ShapeError>,
            &dyn Fn(&str) -> Option<Result<orbital_core_base::ir::types::OirType, orbital_core_base::ir::types::ShapeError>>,
        ) -> R,
    ) -> R {
        use orbital_core_base::ir::types::declared_alias_shape;
        let registered = self.program();
        let entities = &registered.entity_definitions;
        let schemas = &registered.schemas;
        let homes = &registered.trait_homes;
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
                None => entities.get(name).map(|def| orbital_core_base::ir::types::entity_row_type(def)).transpose(),
            }
        };
        let entity_row = |name: &str| entities.get(name).map(|def| orbital_core_base::ir::types::entity_payload_row_type(def));
        read(&resolve, &entity_row)
    }

    /// The entry check of an external event, a client's UI event included: a payload that does not satisfy its
    /// declared event is refused before any transition runs (G-CROSS-335). One that does has its declared instants
    /// put in the rendered form.
    pub(crate) fn require_payload<'a>(
        &self,
        targets: impl IntoIterator<Item = (&'a str, &'a str)>,
        payload: &mut Value,
    ) -> Result<(), KernelError> {
        let targets: Vec<(&'a str, &'a str)> = targets.into_iter().collect();
        for (trait_name, _) in &targets {
            self.ensure_trait_loaded(trait_name)?;
        }
        match self.payload_rejection(targets.iter().copied(), payload) {
            Some(message) => {
                self.refusals.note(super::refusals::RefusalKind::EntryPayload);
                Err(KernelError::PayloadInvalid(message))
            }
            None => {
                let program = self.program();
                for (trait_name, event) in targets {
                    let Some(schema) = program
                        .trait_definitions
                        .get(trait_name)
                        .and_then(|definition| definition.state_machine.events.as_ref())
                        .and_then(|events| events.iter().find(|declared| declared.key == event))
                        .and_then(|declared| declared.payload_schema.as_deref())
                    else {
                        continue;
                    };
                    if let Some(canonical) = crate::payload_validation::canonical_with_shapes(payload, schema, &|field| self.payload_shape(trait_name, field)) {
                        *payload = canonical;
                    }
                }
                Ok(())
            }
        }
    }

    /// The entry check of a posted delivery (EXEC-DIST-17): what it says its emitter sent satisfies that emitter's own
    /// declaration of the event, since the listens applied to it read it.
    pub(crate) fn require_sent(&self, delivery: Option<&DeliveryRecord>) -> Result<(), KernelError> {
        let Some((record, emitter)) = delivery.and_then(|record| Some((record, record.source.r#trait.as_deref()?))) else { return Ok(()) };
        self.ensure_trait_loaded(emitter)?;
        let definition = self.program().trait_definitions.get(emitter).cloned();
        let declared = definition.as_ref().and_then(|definition| definition.emits.as_deref()).into_iter().flatten().find(|emit| emit.event == record.event);
        let Some(schema) = declared.and_then(|emit| emit.payload_schema.as_deref()) else { return Ok(()) };
        let failures = self.payload_failures(emitter, &record.event, schema, record.payload.as_ref().unwrap_or(&Value::Null));
        if failures.is_empty() {
            return Ok(());
        }
        self.refusals.note(super::refusals::RefusalKind::EntryPayload);
        Err(KernelError::PayloadInvalid(crate::payload_validation::format_payload_failures(&failures)))
    }

    /// The payload `payloadSchema` `trait_name` declares for `event`, when it declares one.
    pub fn event_payload_schema(
        &self,
        trait_name: &str,
        event: &str,
    ) -> Option<orbital_core_base::value::Shared<Vec<orbital_core_base::schema::types::PayloadField>>> {
        self.program().trait_definitions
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
    /// `written` without the fields another dispatch changed while the replayed step was suspended, and the entity as it
    /// stands now: those writes stand (G-CROSS-1146), as a state another dispatch moved the trait to does (G-CROSS-259).
    fn unmoved_fields(
        &self,
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
        before: &SharedEntity,
        written: SharedEntity,
    ) -> (SharedEntity, SharedEntity) {
        let now = self.kernel().with_store_ask_id(self.read_trait_entity(trait_name, entity_type, entity_id), entity_id);
        let Some(fields) = written.fields() else {
            return (written, now);
        };
        let mut kept = SharedEntity::empty_object();
        for (name, value) in fields.iter() {
            if now.get(name) == before.get(name) {
                kept.set_field(name.clone(), (**value).clone());
            }
        }
        (kept, now)
    }

    /// `f` over the states of the record that owns `trait_name`'s instance `row`, made when it has none, to change that
    /// instance.
    pub(super) fn write_states<R>(&self, trait_name: &str, row: &str, f: impl FnOnce(&mut StateMachineManager) -> R) -> Option<R> {
        let process = self.row_process(trait_name, row)?;
        Some(self.kernel().records.write_instance(&process, trait_name, row, f))
    }

    /// The number of the step just run on `trait_name`'s instance `row`, among those its process ran.
    pub(super) fn number_step(&self, trait_name: &str, row: &str) -> u64 {
        self.row_process(trait_name, row).map_or(0, |process| self.kernel().records.number_step(process.borrowed()))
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
        ctx.set_program_memo(Arc::clone(&self.kernel().program_memo));
        ctx.set_step_meter(self.steps());
        self.hold_islands(&mut ctx);
        ctx
    }

    /// Make `ctx` evaluate under this run's step budget, for a context built outside [`Self::step_context`].
    pub(crate) fn meter(&self, ctx: &mut BindingContext) {
        ctx.set_step_meter(self.steps());
        self.hold_islands(ctx);
    }

    /// This run's islands, when it has any.
    pub(crate) fn islands(&self) -> Option<orbital_core_eval::evaluator::islands::RunIslands> {
        self.scratch().islands(&self.kernel().own_islands).cloned()
    }

    fn hold_islands(&self, ctx: &mut BindingContext) {
        if let Some(islands) = self.islands() {
            ctx.set_islands(islands);
        }
    }

    /// This run's step meter.
    pub(crate) fn steps(&self) -> Arc<orbital_core_eval::evaluator::steps::StepMeter> {
        Arc::clone(self.scratch().steps())
    }

    /// The facts of a step of `trait_def` in `state` at `now`: `payload` is the event's, `user` the viewer, the config the
    /// trait's resolved defaults with its `@user` forwards bound.
    pub(super) fn step_facts(&self, trait_def: &TraitDefinition, row: Option<&str>, state: &str, payload: Value, user: &Value, now: f64) -> StepFacts {
        StepFacts {
            now,
            payload,
            state: Value::string(state.to_string()),
            user: user.clone(),
            current_theme: Value::String(self.current_theme_key_for_trait(&trait_def.name).into()),
            pages: self.program().nav_pages.0.clone(),
            config: self.step_config(trait_def, user, row),
        }
    }

    /// Process an event for a specific entity.
    pub(crate) fn process_event(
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
        let (trait_name, entity_id, event_name) = (trait_name.to_string(), entity_id.map(str::to_string), event_name.to_string());
        let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: trait_name.clone(), event: event_name.clone() };
        self.host_entry()?.value(name, move |kernel| kernel.process_event_in_turn(&trait_name, entity_id.as_deref(), &event_name, payload))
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
        self.process_event_composed(ComposedStep { trait_name, entity_id, state_id: None, event_name, payload, view, follow_on, callsite: None })
    }

    /// [`Self::process_event_in_dispatch`] with an explicit `@callsitePayload` (a repaint of an embedded
    /// child under its composer's payload); `None` reads the payload the trait was last composed with.
    pub(super) fn process_event_composed(&self, step: ComposedStep<'_>) -> Result<ProcessEventResult, Fault> {
        let ComposedStep { trait_name, entity_id, state_id, event_name, .. } = step;
        let started = self.cost_begin();
        let notice_mark = self.cost_notice_mark(&started);
        let began = super::scheduler::clock_ns();
        // A hop's time is read from the hop clock, which a browser host installs; the scheduler clock reads 0 there.
        let hop_began = self.hop_clock();
        let weight = self.kernel().payload_weight(&step.payload);
        let stepped = self.process_event_unmetered(step);
        let weight = weight + self.kernel().results_weight(stepped.as_ref().ok());
        self.kernel().settle_after_heavy_step(weight);
        let spent = super::scheduler::clock_ns().saturating_sub(began);
        {
            let place = self.owner_index();
            let shard = place.map_or(0, |p| p % 63 + 1);
            let mut costs = self.kernel().step_costs[shard].lock();
            let by_trait = match costs.get_mut(&place) {
                Some(found) => found,
                None => costs.entry(place).or_default(),
            };
            let by_event = match by_trait.get_mut(trait_name) {
                Some(found) => found,
                None => by_trait.entry(trait_name.to_string()).or_default(),
            };
            let entry = match by_event.get_mut(event_name) {
                Some(found) => found,
                None => by_event.entry(event_name.to_string()).or_default(),
            };
            entry.0 += 1;
            entry.1 += spent;
        }
        if hop_began.is_some() && !self.scratch().guards_only.load(core::sync::atomic::Ordering::Relaxed) {
            self.step_hop(trait_name, state_id.or(entity_id), event_name, &stepped, hop_began, self.hop_clock());
        }
        let mut result = stepped?;
        if started.is_some() {
            result.notices = self.cost_notices_since(notice_mark);
        }
        result.cost = started.map(orbital_core_base::cost::CostStart::finish);
        Ok(result)
    }

    /// The hop of one stepped trait. A parked step names its states only once its transition was committed.
    fn step_hop(&self, trait_name: &str, entity_id: Option<&str>, event_name: &str, stepped: &Result<ProcessEventResult, Fault>, t_in_ns: Option<u64>, t_out_ns: Option<u64>) {
        let entity_id = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let committed = match stepped {
            Err(Fault::Suspended) => self
                .scratch()
                .suspended_commit
                .read()
                .as_ref()
                .filter(|commit| commit.trait_name == trait_name && commit.entity_id == entity_id)
                .map(|commit| (commit.from.current_state.clone(), commit.to.clone())),
            _ => None,
        };
        let (outcome, kind, from, to) = match stepped {
            Ok(result) => {
                let (outcome, kind) = if result.executed {
                    (HopOutcome::Ok, DeclaredKind::Transition)
                } else if result.guards.iter().any(|arm| arm.guard.error.is_some()) {
                    // A guard that could not be evaluated is a fault of the program, not its declared no.
                    (HopOutcome::Failed, DeclaredKind::Guard)
                } else if result.guards.is_empty() {
                    (HopOutcome::Declined, DeclaredKind::None)
                } else {
                    (HopOutcome::Declined, DeclaredKind::Guard)
                };
                (outcome, kind, Some(result.previous_state.as_str()), Some(result.new_state.as_str()))
            }
            Err(Fault::Suspended) => match &committed {
                Some((from, to)) => (HopOutcome::Parked, DeclaredKind::Transition, Some(from.as_str()), Some(to.as_str())),
                None => (HopOutcome::Parked, DeclaredKind::None, None, None),
            },
            Err(_) => (HopOutcome::Failed, DeclaredKind::None, None, None),
        };
        let declared_by = match kind {
            DeclaredKind::None => DeclaredByRef::default(),
            kind => DeclaredByRef { kind, trait_name: Some(trait_name), event: Some(event_name), ..Default::default() },
        };
        let reason = (outcome == HopOutcome::Declined).then_some(match kind {
            DeclaredKind::Guard => HopReason::GuardRejected,
            _ => HopReason::NoMatchingTransition,
        });
        self.hop(HopKind::Step, HopFacts {
            trait_name: Some(trait_name),
            event: Some(event_name),
            from,
            to,
            t_in_ns,
            t_out_ns,
            outcome,
            reason,
            declared_by,
            ..Default::default()
        });
    }

    fn process_event_unmetered(&self, step: ComposedStep<'_>) -> Result<ProcessEventResult, Fault> {
        let ComposedStep { trait_name, entity_id, state_id, event_name, payload, view, follow_on, callsite } = step;
        // An id-less event (`entity_id: None`) still needs somewhere to keep
        // `@entity` writes across transitions, so the kernel keys a per-trait
        // frame under the literal id "singleton" — one frame per (trait,
        // "singleton") pair, not per row. The compiled TS server reproduces
        // the same view via `@almadar/core`'s `resolveEntityView` (`frame <
        // row < id` precedence), with `OirEntity::frame_fields()` (the
        // `@intrinsic` fields) as the one allow-list for what belongs in the
        // frame tier on both paths.
        let entity_id = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let state_id = state_id.unwrap_or(entity_id);
        let stamp = self.begin_dispatch();
        let _transition = tracing::trace_span!(target: orbital_core_base::logging::ns::RUNTIME_EFFECTS, "transition", trait_name = %trait_name, event = %event_name).entered();
        let _log_tags = self.kernel().settings.log_tags.read().clone().map(orbital_core_base::logging::log_tags);

        debug!(
            trait_name = %trait_name,
            entity_id = %entity_id,
            event = %event_name,
            "Processing event"
        );
        tracing::trace!(trait_name = %trait_name, event = %event_name, payload = ?payload, "event payload");

        self.load_trait(trait_name)?;
        self.settle_deferred_asks(trait_name, entity_id, event_name, &payload);
        let trait_def = self
            .kernel().program().trait_definitions
            .get(trait_name)
            .cloned()
            .ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))?;

        let handed = {
            let scratch = self.scratch();
            let mut slot = scratch.suspended_commit.write();
            if slot.as_ref().is_some_and(|c| c.trait_name == trait_name && c.entity_id == state_id) {
                slot.take()
            } else {
                None
            }
        };
        let pinned = handed.as_ref().map(|commit| commit.entity_before.clone());
        let mut replay = handed.map(|commit| Replay { turn: self, commit: Some(commit) });
        let current_state = match replay.as_ref().and_then(|r| r.commit.as_ref()) {
            Some(commit) => commit.from.clone(),
            None => {
                match self.held_state(trait_name, state_id) {
                    Some(state) => state,
                    None => self
                        .create_instance(trait_name, state_id, stamp.now as i64)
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

        // An event no arm takes from this state runs no guard and no effect, so it reads no viewer.
        let has_arm = orbital_core_eval::state_machine::core::StateMachineCore::arms(&trait_def.state_machine, &current_state.current_state, event_name).next().is_some();
        let user = if has_arm { self.arm_user_value(Some(trait_name), trait_def.declared_step_owner())? } else { Default::default() };
        let mut ctx = self.step_context(self.step_facts(
            &trait_def,
            Some(entity_id),
            &current_state.current_state,
            effective_payload.clone(),
            &user,
            stamp.now,
        ));
        self.note_frame(trait_name, &current_state.current_state, event_name, entity_id, stamp.now);
        let capture = callsite
            .cloned()
            .or_else(|| self.composed_of(trait_name, entity_id));
        let site = StepSite::enter(self, &ctx, trait_name, entity_id, follow_on).composed(capture.as_ref());
        if let Some(view) = view {
            view.apply(&mut ctx);
        }
        if let Some(capture) = &capture {
            ctx.set_callsite_payload(capture.payload.clone());
        }

        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(trait_name);
        let entity_data = self.read_trait_entity(trait_name, entity_type, entity_id);
        if self.step_io().suspended() {
            return Err(Fault::Suspended);
        }
        let entity_data = pinned.clone().unwrap_or(entity_data);
        let entity_before = entity_data.clone();
        let entity_data = self.kernel().with_store_ask_id(entity_data, entity_id);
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
        self.kernel().trait_first_step(trait_name);
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.schedule_point("guard-begin");
        let (machine, definition) = self.kernel().evaluator_for(trait_name).map_err(|e| KernelError::Internal(e.to_string()))?;
        let result = machine
            .process_event_shared(&definition, &current_state.current_state, &event_payload, &ctx.child())
            .map_err(|e| KernelError::Internal(e.to_string()))?;
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.schedule_point("guard-end");
        if self.scratch().guards_only.load(core::sync::atomic::Ordering::Relaxed) {
            drop(unit_steps);
            return Ok(ProcessEventResult {
                ran_as: self.run_viewer(),
                step: 0,
                cost: None,
                notices: Vec::new(),
                event: None,
                executed: false,
                previous_state: current_state.current_state.clone(),
                new_state: current_state.current_state.clone(),
                effects_executed: 0,
                effect_results: Vec::new(),
                entity_data: SharedEntity::empty_object(),
                linked_entity: entity_type.to_string(),
                payload: payload.clone(),
                entry: None,
                fired_arm: result.fired_arm,
                transition_index: result.transition_index,
                entity_id: entity_id.to_string(),
                state_entity_id: entity_id.to_string(),
                guards: result.guards.clone(),
                effect_runs: Vec::new(),
                cascade_dropped: Vec::new(),
                cascade_cut: None,
                consumed_emits: Vec::new(),
                emit_source: self.kernel().emit_source_on(trait_name, entity_id),
                failure: None,
                written: SharedEntity::null(),
                callsite_payload: None,
                drew: None,
            });
        }
        let mut step = 0;
        if result.executed {
            let committed = replay.as_mut().and_then(|r| r.commit.take());
            step = committed.as_ref().map_or(0, |commit| commit.step);
            match (committed, &result.new_state) {
                (Some(commit), Some(new_state)) => self.kernel().commit_replayed(commit, new_state, ctx.now_millis() as i64),
                (Some(commit), None) => self.kernel().return_unmoved(&commit),
                (None, Some(new_state)) => {
                    self.write_states(trait_name, state_id, |states| states.commit_transition(&definition, Some(state_id), new_state, ctx.now_millis() as i64))
                        .ok_or_else(|| KernelError::ProcessNotFound { trait_name: trait_name.to_string(), entity_id: state_id.to_string() })?
                        .map_err(|e| KernelError::Internal(e.to_string()))?;
                }
                (None, None) => {}
            }
            if step == 0 {
                step = self.number_step(trait_name, state_id);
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
            let traced = self.execute_effects_traced(result.effects(), &ctx, Some((trait_name, event_name)), super::step_effects::RunTrace::Kept);
            drop(site);
            let ((effect_results, captured_entity_data, effect_runs, failure, scopes), drawing) = traced?;
            drop(unit_steps);

            // Effective entity = read entity with Set-effect fields merged in. Persist
            // the MERGED entity (read-modify-write), never the partial
            // `captured_entity_data` (only the Set-touched fields): a replace-write of
            // the partial would drop every untouched field, so a later re-render's
            // `@entity.<untouched-field>` (tabs `activeTab: @entity.filterKind`, board
            // `current*` card fields, …) reverts to a literal token. The merged value is
            // also what render-ui resolves against below and what the client receives.
            let captured_entity_data = SharedEntity::from_value(captured_entity_data);
            let (captured_entity_data, effective_base) = match &pinned {
                Some(before) => self.unmoved_fields(trait_name, entity_type, entity_id, before, captured_entity_data),
                None => (captured_entity_data, entity_data.clone()),
            };
            let written = captured_entity_data.clone();
            let effective_entity = effective_base.merged(&captured_entity_data);

            // Resolve EVERY binding (@payload.X / @entity.X / @config.X / @state / @user)
            // in the client-facing effects against the full context, through the ONE
            // canonical resolver — `@payload` is a typed payload so `X` is arbitrary; no
            // per-field special-cases. The entity is the post-Set effective entity.
            ctx.set_entity_shared(effective_entity.clone());
            let Painted { drawn, sources, mut effect_results, row_refused } = self.paint((trait_name, event_name, entity_id), effect_results, scopes, drawing.as_deref(), &ctx)?;
            let shown = drawn.as_ref().unwrap_or(&ctx);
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
            self.stamp_render_fields(trait_name, &mut effect_results);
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
                .kernel().settings.record_entity_after
                .load(std::sync::atomic::Ordering::Relaxed)
                .then(|| {
                    self.read_trait_entity(trait_name, entity_type, entity_id)
                        .merged(&captured_entity_data)
                });
            let saves_refused = self.saves_refused(&effect_results, &ctx);
            if self.step_io().suspended() {
                // The transition is committed before its effects' I/O answers: an overlapping dispatch sees the
                // state it entered. The replay runs the step again from `from` (G-CROSS-259).
                *self.scratch().suspended_commit.write() = Some(ProvisionalCommit {
                    trait_name: trait_name.to_string(),
                    entity_id: state_id.to_string(),
                    from: current_state,
                    to: new_state,
                    entity_before,
                    process: self.row_process(trait_name, state_id),
                    step,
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

            let drew = self.drew((trait_name, entity_id), drawing.as_deref(), &sources, (saves_refused, row_refused));
            self.record_renders(trait_name, entity_id, sources, &mut effect_results, shown, drawing.as_deref());

            Ok(ProcessEventResult {
                ran_as: self.run_viewer(),
                step,
                cost: None,
                notices: Vec::new(),
                executed: true,
                previous_state: current_state.current_state.clone(),
                new_state,
                effects_executed: u32::try_from(effect_results.len()).unwrap_or(u32::MAX),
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
                state_entity_id: state_id.to_string(),
                guards: result.guards.clone(),
                effect_runs,
                cascade_dropped: Vec::new(),
                cascade_cut: None,
                consumed_emits: Vec::new(),
                emit_source: self.kernel().emit_source_on(trait_name, entity_id),
                failure,
                written,
                drew,
                callsite_payload: capture.map(|composed| Box::new(drawing.as_ref().and_then(|drawing| drawing.composed_payload()).cloned().unwrap_or(composed.payload))),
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
            let drawing = self.begin_drawing(Some(event_name), &ctx)?;
            let held_under = self.session_eid(entity_id);
            // An instance several viewers share may hold what it drew over the rows another one reads.
            let reader = match self.kernel().renders.holds_judged(trait_name, &held_under) {
                true => Some(self.receiving_viewer()?.get("id").cloned().unwrap_or(Value::Null)),
                false => None,
            };
            let drawn = self.drawn_ctx(drawing.as_deref(), &ctx)?;
            let shown = drawn.as_ref().unwrap_or(&ctx);
            let held = self.kernel().renders.shown(self.thread_session().as_deref(), trait_name, &held_under, reader.as_ref());
            let sources = state_render_sources(&trait_def, &current_state.current_state)?
                .into_iter()
                .map(|(slot, content)| (slot, content, None))
                .collect();
            let render_steps = self.enter_unit_steps(trait_name, event_name, entity_id);
            let mut state_effects = self.kernel().get_state_render_effects(
                &trait_def,
                &current_state.current_state,
                shown,
                &entity_data,
            )?;
            drop(render_steps);
            if held.is_empty() {
                // Another viewer's drawing stays what the instance holds.
                if reader.is_none() {
                    self.record_renders(trait_name, entity_id, sources, &mut state_effects, shown, drawing.as_deref());
                }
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
                ran_as: self.run_viewer(),
                step: self.number_step(trait_name, state_id),
                cost: None,
                notices: Vec::new(),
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
                state_entity_id: state_id.to_string(),
                guards: result.guards.clone(),
                effect_runs: Vec::new(),
                cascade_dropped: Vec::new(),
                cascade_cut: None,
                consumed_emits: Vec::new(),
                emit_source: self.kernel().emit_source_on(trait_name, entity_id),
                failure: None,
                written: SharedEntity::null(),
                callsite_payload: None,
                drew: None,
            })
        }
    }
}

/// A step replayed after its transition was committed provisionally (G-CROSS-259): it starts from the state it left
/// while the table keeps the state it entered (EXEC-QUEUE-11, G-ORBITAL-CORE-256). Ending without its transition, it
/// hands the commit to the next pass when it suspended again, or puts an unmoved trait back to the state it left.
/// Read through its turn, never the thread, when it drops.
struct Replay<'a, 't> {
    turn: &'a crate::kernel::Turn<'t>,
    commit: Option<ProvisionalCommit>,
}

impl Drop for Replay<'_, '_> {
    fn drop(&mut self) {
        let Some(commit) = self.commit.take() else { return };
        if self.turn.step_io().suspended() {
            *self.turn.scratch().suspended_commit.write() = Some(commit);
        } else {
            self.turn.kernel().return_unmoved(&commit);
        }
    }
}

/// The trait and row a step runs for, set from the first ask the step can make (its entity read and guards) to the end
/// of its effects, so a recorded step and its replay key every keyed ask on the same site (G-ORBITAL-CORE-327).
pub(super) struct StepSite<'a, 'k> {
    turn: &'a crate::kernel::Turn<'k>,
    ledger: Option<Arc<dyn orbital_core_eval::evaluator::context::StepLedgerRef>>,
    outer_site: Option<(String, bool)>,
    outer_frame: Option<Option<String>>,
    outer_rows: Option<Arc<[super::row_gate::RowSite]>>,
}

impl<'a, 'k> StepSite<'a, 'k> {
    pub(super) fn enter(turn: &'a crate::kernel::Turn<'k>, ctx: &orbital_core_eval::evaluator::context::BindingContext, trait_name: &str, entity_id: &str, follow_on: bool) -> Self {
        let mut site = Self::enter_unframed(turn, ctx, trait_name, entity_id, follow_on);
        site.outer_frame = Some(turn.scratch().step_frame.write().replace(entity_id.to_string()));
        site
    }

    /// A tick's site: the trait and the owner stamp, with the run's frame left as the tick's drive set it.
    pub(super) fn enter_unframed(turn: &'a crate::kernel::Turn<'k>, ctx: &orbital_core_eval::evaluator::context::BindingContext, trait_name: &str, entity_id: &str, follow_on: bool) -> Self {
        let outer_site = turn.scratch().step_site.write().replace((trait_name.to_string(), follow_on));
        let ledger = ctx.step_role().ledger.clone();
        if let Some(step) = &ledger {
            crate::resumable::IoPort::stamp_step_owner(step.as_ref(), Some((trait_name, entity_id)));
        }
        let outer_rows = turn.scratch().composed_rows.write().take();
        Self { turn, ledger, outer_site, outer_frame: None, outer_rows }
    }

    /// The step was composed with `composed`.
    pub(super) fn composed(self, composed: Option<&super::dispatch_scope::Composed>) -> Self {
        *self.turn.scratch().composed_rows.write() = composed.and_then(|composed| composed.rows.clone());
        self
    }
}

impl Drop for StepSite<'_, '_> {
    fn drop(&mut self) {
        if let Some(step) = &self.ledger {
            crate::resumable::IoPort::stamp_step_owner(step.as_ref(), None);
        }
        *self.turn.scratch().step_site.write() = self.outer_site.take();
        *self.turn.scratch().composed_rows.write() = self.outer_rows.take();
        if let Some(outer) = self.outer_frame.take() {
            *self.turn.scratch().step_frame.write() = outer;
        }
    }
}

#[cfg(test)]
mod step_site_tests {
    use super::StepSite;
    use crate::config::KernelConfig;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::RuntimeKernel;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_eval::evaluator::context::BindingContext;
    use std::sync::Arc;

    fn site_of(turn: &crate::kernel::Turn<'_>) -> (Option<(String, bool)>, Option<String>) {
        (turn.scratch().step_site.read().clone(), turn.scratch().step_frame.read().clone())
    }

    // P-086 R5: an event's declared payload field is shaped once per registered program, not on every check.
    #[test]
    fn a_declared_payload_fields_shape_is_built_once_per_program() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Card", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Board", "linkedEntity": "Card", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "MOVE", "name": "Move", "payloadSchema": [{ "name": "x", "type": "number", "required": true }, { "name": "label", "type": "string" }] }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "MOVE" }] } }] }] }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let turn = kernel.program_turn();
        let program = turn.kernel().program();
        let copied = program.trait_definitions["Board"].state_machine.events.as_ref().unwrap()[0].payload_schema.as_ref().unwrap()[0].clone();
        drop(program);
        let payload = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "x": 1, "label": "a" })).unwrap();
        assert_eq!(turn.kernel().payload_rejection([("Board", "MOVE")], &payload), None);
        let first = turn.kernel().payload_shape("Board", &turn.kernel().program().trait_definitions["Board"].state_machine.events.as_ref().unwrap()[0].payload_schema.as_ref().unwrap()[0]).unwrap();
        assert_eq!(turn.kernel().payload_rejection([("Board", "MOVE")], &payload), None);
        let again = turn.kernel().payload_shape("Board", &turn.kernel().program().trait_definitions["Board"].state_machine.events.as_ref().unwrap()[0].payload_schema.as_ref().unwrap()[0]).unwrap();
        assert!(Arc::ptr_eq(&first, &again), "the field's shape was built again");
        let wrong = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "x": "one" })).unwrap();
        assert!(turn.kernel().payload_rejection([("Board", "MOVE")], &wrong).is_some(), "control: a cached shape still refuses a wrong payload");
        let copy = turn.kernel().payload_shape("Board", &copied).unwrap();
        assert!(!Arc::ptr_eq(&first, &copy), "control: a field held elsewhere is shaped for itself");
        assert_eq!(copy.declared.ty, first.declared.ty);
    }

    #[test]
    fn a_nested_in_place_step_leaves_the_outer_steps_site_intact() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let turn = kernel.program_turn();
        let ctx = BindingContext::new();
        let outer = StepSite::enter(&turn, &ctx, "Outer", "o-1", false);
        {
            let _inner = StepSite::enter(&turn, &ctx, "Inner", "i-1", true);
            assert_eq!(site_of(&turn), (Some(("Inner".to_string(), true)), Some("i-1".to_string())));
        }
        assert_eq!(site_of(&turn), (Some(("Outer".to_string(), false)), Some("o-1".to_string())), "the outer step still runs at its own site");
        drop(outer);
        assert_eq!(site_of(&turn), (None, None), "control: the outermost step leaves none");
    }

    #[test]
    fn a_ticks_site_names_its_trait_and_leaves_the_runs_frame_as_it_was() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let turn = kernel.program_turn();
        let ctx = BindingContext::new();
        *turn.scratch().step_frame.write() = Some("held".to_string());
        {
            let _tick = StepSite::enter_unframed(&turn, &ctx, "Ticker", "t-1", false);
            assert_eq!(site_of(&turn), (Some(("Ticker".to_string(), false)), Some("held".to_string())));
        }
        assert_eq!(site_of(&turn), (None, Some("held".to_string())), "a tick's end left its site or moved the frame");
    }
}
