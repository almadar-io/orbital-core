//! `program/inputs`, `program/dispatch` and `persist/read-named` (EXEC-AGENT-1): the abilities an LLM tool loop
//! is written with. The kernel owns what each one means; the pure half (reflection, JSON Schema, argument
//! checks, address resolution, the dispatch plan) is `orbital_core_base::agent_ports`, shared with the JS twin.
//!
//! - `program/inputs` reflects the registered programs' declared external inputs, and on request the running states
//!   of one orbital, the kernel's counters and the host's last trace steps. Only `trace` asks the host.
//! - `program/dispatch { inbound, body, headers }` asks the host to deliver to an inbound handler (EXEC-INBOUND-1).
//! - `persist/read-named` reads a persisted entity of the program by a name chosen at run time, through the
//!   ordinary `fetch` (read policy for the dispatch's viewer, default row order).
//! - `program/dispatch` dispatches a declared input AS THE DISPATCH'S VIEWER through its ordinary input channel
//!   (guards, grants and entity policies apply, never a bypass). Unkeyed, the kernel posts it itself
//!   (`dispatch_own`); keyed, it asks the host, once and journaled, with the qualified address and the checked
//!   payload only, never a principal.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::RuntimeKernel;
use crate::effects::executor::SubstrateHandler;
use orbital_core_base::agent_ports::{
    inputs_reads, plan_dispatch, plan_inputs, read_named_result, read_named_target,
    store_sample_result, store_sample_target, AgentPortFailure, SampleMisfit, DispatchPlan, InputsReads,
};
use orbital_core_base::effect_types::{
    Effect, EffectOutcome, EffectResult, FetchDeliver, FetchEmit,
};
use orbital_core_base::error::OrbitalError;
use orbital_core_base::value::{Value, ValueMap};
use orbital_core_eval::evaluator::context::BindingContext;

/// Every string of `value` that is, whole, one binding token (`@payload.x`): what the program wrote.
fn binding_tokens(value: &Value, out: &mut std::collections::HashSet<String>) {
    match value {
        Value::String(s) if BindingContext::binding_token_end(s, 0) == Some(s.len()) => {
            out.insert(s.clone().into_inner());
        }
        Value::Array(items) => items.as_boxed().unwrap_or(&[]).iter().for_each(|item| binding_tokens(item, out)),
        Value::Object(map) => map.values().for_each(|item| binding_tokens(item, out)),
        _ => {}
    }
}

/// Whether a resolved argument still holds a binding token the program wrote and the context cannot resolve.
/// The JS interpreter hands such an argument over as `undefined`, which is not JSON data and fails the call.
fn leaves_unresolved(
    value: &Value,
    written: &std::collections::HashSet<String>,
    ctx: &BindingContext,
) -> bool {
    match value {
        Value::String(s) => written.contains(s.as_str()) && ctx.resolve_binding(s).is_none(),
        Value::Array(items) => items
            .as_boxed()
            .unwrap_or(&[])
            .iter()
            .any(|item| leaves_unresolved(item, written, ctx)),
        Value::Object(map) => map
            .values()
            .any(|item| leaves_unresolved(item, written, ctx)),
        _ => false,
    }
}

/// `program/inputs`'s options without `session`, and the client session it names: its `state` read lists that session's
/// instances (EXEC-DIST-9), so it needs `state`.
pub(super) fn inputs_session(args: &[Value]) -> Result<(Vec<Value>, Option<String>), AgentPortFailure> {
    let viewer = super::guests::session_option(args.first(), "program/inputs")?;
    let Some(name) = viewer else {
        return Ok((args.to_vec(), None));
    };
    let mut own = args.to_vec();
    if let Some(Value::Object(options)) = own.first_mut() {
        if !options.contains_key("state") {
            return Err(AgentPortFailure::plain("program/inputs: session names whose instances the state read lists; it needs state"));
        }
        options.shift_remove("session");
    }
    Ok((own, Some(name)))
}

/// `[{<key>: name, instances: count}]`, in name order.
fn counted<N: Into<String>>(key: &'static str, counts: std::collections::BTreeMap<N, usize>) -> Value {
    Value::array(
        counts
            .into_iter()
            .map(|(name, count)| {
                let mut at = ValueMap::default();
                at.insert(key.into(), Value::string(name.into()));
                at.insert("instances".into(), Value::Number(count as f64));
                Value::object(at)
            })
            .collect::<Vec<Value>>(),
    )
}

fn failure_result(effect: &Effect, failure: AgentPortFailure) -> EffectResult {
    let mut result = EffectResult::failed(effect.clone(), &failure.error);
    if !failure.errors.is_empty() {
        result.return_value = Some(Value::array(failure.errors));
    }
    result
}

impl RuntimeKernel {
    /// The persisted entities of every registered program, once, in schema order.
    pub fn readable_entities(&self) -> Vec<String> {
        self.program().readable_entities()
    }

    /// `program/inputs { stats }`'s `traits`: every trait holding an instance, by name, with its instance count, the
    /// sessions they are held under, the entities they key and how many sit in each state, so a count that keeps climbing
    /// names its trait and where its instances stopped.
    pub(super) fn instances_by_trait(&self) -> Vec<Value> {
        let mut names: Vec<String> = self.program().trait_definitions.keys().cloned().collect();
        names.sort();
        #[derive(Default)]
        struct Held {
            instances: usize,
            sessions: std::collections::BTreeSet<String>,
            entities: std::collections::BTreeSet<String>,
            in_state: std::collections::BTreeMap<String, usize>,
            in_process: std::collections::BTreeMap<&'static str, usize>,
            waiting_on: std::collections::BTreeMap<String, usize>,
        }
        let mut held: std::collections::BTreeMap<String, Held> = std::collections::BTreeMap::new();
        self.records.each(|process, record| {
            let kind = match process {
                super::process::ProcessKey::Program => "program",
                super::process::ProcessKey::Session(_) => "session",
                super::process::ProcessKey::Row(..) => "row",
                super::process::ProcessKey::Frame(_) if record.frame.open => "frame",
                super::process::ProcessKey::Frame(_) => "retiredFrame",
            };
            for state in record.states.instances() {
                let at = held.entry(state.trait_name.clone()).or_default();
                at.instances += 1;
                *at.in_process.entry(kind).or_default() += 1;
                let row = state.entity_id.clone().unwrap_or_default();
                let on = record
                    .deferred_asks
                    .get(&(state.trait_name.clone(), row))
                    .and_then(|asks| asks.first())
                    .map(|ask| format!("{} {}", ask.call.operator, ask.routes.first().map(String::as_str).unwrap_or_default()))
                    .unwrap_or_else(|| "nothing".to_string());
                *at.waiting_on.entry(format!("{kind}: {on}")).or_default() += 1;
                *at.in_state.entry(state.current_state.clone()).or_default() += 1;
                at.sessions.insert(process.viewer_id().unwrap_or_default().to_string());
                at.entities.insert(state.entity_id.clone().unwrap_or_default());
            }
        });
        names
            .into_iter()
            .filter_map(|name| {
                let held = held.remove(&name)?;
                let mut row = ValueMap::default();
                row.insert("trait".into(), Value::string(name));
                row.insert("instances".into(), Value::Number(held.instances as f64));
                row.insert("sessions".into(), Value::Number(held.sessions.len() as f64));
                row.insert("entities".into(), Value::Number(held.entities.len() as f64));
                row.insert("states".into(), counted("state", held.in_state));
                row.insert("processes".into(), counted("process", held.in_process));
                row.insert("waits".into(), counted("on", held.waiting_on));
                Some(Value::object(row))
            })
            .collect()
    }

    /// The cells `store/sample` reads of this kernel's own store.
    fn sample_cells(&self, effect: &Effect, args: &[Value], ctx: Option<&BindingContext>) -> EffectResult {
        let sample = match store_sample_target(args, &self.readable_entities()) {
            Ok(sample) => sample,
            Err(failure) => return failure_result(effect, failure),
        };
        match self.effect_executor.sample_rows(&sample.entity, sample.limit, ctx) {
            Ok(rows) => {
                let misfits: Vec<SampleMisfit> = rows
                    .iter()
                    .flat_map(|row| {
                        let id = row.get_path("id").as_deref().and_then(Value::as_str).unwrap_or_default().to_string();
                        self.row_field_misfits(&sample.entity, row)
                            .into_iter()
                            .map(move |(field, reason)| SampleMisfit { id: id.clone(), field, reason })
                    })
                    .collect();
                EffectResult::executed_with_value(effect.clone(), store_sample_result(&sample, &rows, &misfits))
            }
            Err(error) => EffectResult::failed(effect.clone(), &format!("store/sample: {error}")),
        }
    }

    fn run_read_named(
        &self,
        effect: &Effect,
        args: &[Value],
        ctx: &BindingContext,
    ) -> EffectResult {
        let entity = match read_named_target(args, &self.readable_entities()) {
            Ok(entity) => entity,
            Err(failure) => return failure_result(effect, failure),
        };
        let fetch = Effect::Fetch {
            entity_type: entity.clone(),
            entity_name: None,
            id: None,
            filter: None,
            limit: None,
            offset: None,
            order_by: None,
            include: None,
            deliver: FetchDeliver::Rows,
            total: None,
            nearest: None,
            key: None,
            emit: None,
        };
        let fetched = self.effect_executor.execute(&fetch, ctx);
        match (&fetched.outcome, fetched.return_value) {
            (EffectOutcome::Executed, Some(Value::Array(rows))) => {
                EffectResult::executed_with_value(
                    effect.clone(),
                    read_named_result(&entity, rows.into_inner().into_vec()),
                )
            }
            (EffectOutcome::Executed, _) => EffectResult::failed(
                effect.clone(),
                &format!("persist/read-named: reading '{entity}' returned no rows"),
            ),
            (EffectOutcome::Failed, _) => EffectResult::failed(
                effect.clone(),
                &fetched
                    .error
                    .unwrap_or_else(|| format!("persist/read-named: reading '{entity}' failed")),
            ),
            (_, _) => EffectResult::failed(
                effect.clone(),
                &format!(
                    "persist/read-named: '{entity}' cannot be read here: no store is configured"
                ),
            ),
        }
    }

}

impl crate::kernel::Turn<'_> {
    /// `persist/read-named entity { guest, session? }`: the guest's rows under the guest's own `@read`, read as the
    /// asking viewer (`@user` of the asking step, carried in its context) or as the client session `session` names (G-STD-451).
    fn read_named_of_guest(&self, effect: &Effect, args: &[Value], handle: &Value, asker: &BindingContext) -> EffectResult {
        let session = match self.guest(handle, "persist/read-named") {
            Ok(session) => session,
            Err(failure) => return failure_result(effect, failure),
        };
        let viewer = match super::guests::session_option(args.get(1), "persist/read-named") {
            Ok(viewer) => viewer,
            Err(failure) => return failure_result(effect, failure),
        };
        let guest = session.kernel.clone();
        let user = match (&viewer, &*asker.user) {
            (None, asking) if !matches!(asking, Value::Null) => asking.clone(),
            _ => match guest.host_turn(viewer.as_deref()).session_user() {
                Ok(user) => user,
                Err(fault) => return EffectResult::failed(effect.clone(), &format!("persist/read-named: the guest's viewer could not be read: {}", fault.into_kernel())),
            },
        };
        let mut ctx = BindingContext::new();
        if let Some(meter) = asker.step_meter() {
            ctx.set_step_meter(std::sync::Arc::clone(meter));
        }
        if let Some(islands) = asker.islands() {
            ctx.set_islands(islands.clone());
        }
        ctx.set_user(user);
        guest.run_read_named(effect, args.get(..1).unwrap_or(&[]), &ctx)
    }

    /// `store/sample { entity, fields, limit, guest? }`: up to `limit` raw rows of the entity through the store (the guest's when
    /// `guest` names one), the named fields of each as cells, with no policy and no row-shape check. Only a program-session step
    /// may ask; a client is refused.
    fn run_store_sample(&self, effect: &Effect, args: &[Value], ctx: &BindingContext) -> EffectResult {
        if self.thread_session().is_some() {
            return failure_result(
                effect,
                AgentPortFailure::plain("store/sample: only a program-session step may sample the store (not-program-session)"),
            );
        }
        match super::guests::guest_option("store/sample", args) {
            Some(handle) => match self.guest(handle, "store/sample") {
                Ok(session) => session.kernel.sample_cells(effect, args, None),
                Err(failure) => failure_result(effect, failure),
            },
            None => self.kernel().sample_cells(effect, args, Some(ctx)),
        }
    }

    /// The orbital and trait whose step is running: the position a relative address resolves from.
    pub(super) fn caller_position(&self) -> (Option<String>, String) {
        let (caller_trait, _) = self.scratch().step_site.read().clone().unwrap_or_default();
        let caller_orbital = self.kernel().emit_source(&caller_trait).orbital;
        (caller_orbital, caller_trait)
    }

    /// Run one agent-port effect (a `Custom` effect named by `is_agent_port_operator`), its arguments resolved
    /// against the step's bindings.
    pub(super) fn run_agent_port(&self, effect: &Effect, ctx: &BindingContext) -> EffectResult {
        let Effect::Custom { name, args, .. } = effect else {
            return EffectResult::noop(effect.clone(), "not an agent-port effect");
        };
        let mut resolved: Vec<Value> = Vec::with_capacity(args.len());
        for arg in args {
            match ctx.resolve_data_checked(arg) {
                Ok(value) => resolved.push(value.into_owned()),
                Err(fault) => {
                    return EffectResult::failed(
                        effect.clone(),
                        &OrbitalError::Eval(fault).to_string(),
                    );
                }
            }
        }
        let mut written = std::collections::HashSet::new();
        for arg in args {
            binding_tokens(arg, &mut written);
        }
        if resolved
            .iter()
            .any(|arg| leaves_unresolved(arg, &written, ctx))
        {
            return EffectResult::failed(
                effect.clone(),
                &format!("{name}: arguments must be JSON data"),
            );
        }
        match name.as_str() {
            "program/open" => match self.open_guest(&resolved) {
                Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                Err(failure) => failure_result(effect, failure),
            },
            "program/navigate" => match self.navigate_guest(&resolved) {
                Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                Err(failure) => failure_result(effect, failure),
            },
            "program/lazy" => match self.lazy_guest_page(&resolved) {
                Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                Err(failure) => failure_result(effect, failure),
            },
            "program/close" => match self.close_guest(&resolved) {
                Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                Err(failure) => failure_result(effect, failure),
            },
            "program/dispatch" | "program/inputs"
                if super::guests::guest_option(name.as_str(), &resolved).is_some() =>
            {
                let handle = super::guests::guest_option(name.as_str(), &resolved)
                    .cloned()
                    .unwrap_or(Value::Null);
                let answered = if name.as_str() == "program/dispatch" {
                    self.dispatch_guest(&resolved, &handle)
                } else {
                    self.inputs_of_guest(&resolved, &handle)
                };
                match answered {
                    Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                    Err(failure) => failure_result(effect, failure),
                }
            }
            "program/inputs" => {
                let (caller_orbital, caller_trait) = self.caller_position();
                let (resolved, viewer) = match inputs_session(&resolved) {
                    Ok(taken) => taken,
                    Err(failure) => return failure_result(effect, failure),
                };
                let _viewer = viewer.as_deref().map(|name| self.enter_session(name));
                match plan_inputs(
                    &resolved,
                    &self.kernel().external_inputs(),
                    &self.kernel().readable_entities(),
                    caller_orbital.as_deref(),
                    &caller_trait,
                ) {
                    Ok(reflection) => match self.with_runtime_reads(reflection, &resolved) {
                        Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                        Err(failure) => failure_result(effect, failure),
                    },
                    Err(failure) => failure_result(effect, failure),
                }
            }
            "program/tick" if super::guests::guest_option(name.as_str(), &resolved).is_some() => {
                let handle = super::guests::guest_option(name.as_str(), &resolved).cloned().unwrap_or(Value::Null);
                match self.tick_guest(&resolved, &handle) {
                    Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                    Err(failure) => failure_result(effect, failure),
                }
            }
            "program/tick" => match self.tick_own(&resolved) {
                Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                Err(failure) => failure_result(effect, failure),
            },
            "persist/read-named" => match super::guests::guest_option(name.as_str(), &resolved) {
                Some(handle) => self.read_named_of_guest(effect, &resolved, handle, ctx),
                None => self.kernel().run_read_named(effect, &resolved, ctx),
            },
            "store/sample" => self.run_store_sample(effect, &resolved, ctx),
            "program/self"
                if orbital_core_base::runs_on::is_mounted_reflection(name, &resolved)
                    && super::guests::guest_option(name.as_str(), &resolved).is_some() =>
            {
                let handle = super::guests::guest_option(name.as_str(), &resolved).cloned().unwrap_or(Value::Null);
                match self.mounted_of_guest(&handle) {
                    Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                    Err(failure) => failure_result(effect, failure),
                }
            }
            "program/self" if super::guests::guest_option(name.as_str(), &resolved).is_some() => {
                let handle = super::guests::guest_option(name.as_str(), &resolved).cloned().unwrap_or(Value::Null);
                match self.program_of_guest(&handle) {
                    Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                    Err(failure) => failure_result(effect, failure),
                }
            }
            "program/self" if orbital_core_base::runs_on::is_mounted_reflection(name, &resolved) => {
                match self.mounted_tree() {
                    Ok(tree) => EffectResult::executed_with_value(effect.clone(), tree),
                    Err(error) => EffectResult::failed(effect.clone(), &error),
                }
            }
            "program/self" => match self.running_program() {
                Ok(program) => EffectResult::executed_with_value(effect.clone(), program),
                Err(error) => EffectResult::failed(effect.clone(), &error),
            },
            "program/dispatch" => self.run_dispatch(effect, &resolved),
            other => EffectResult::noop(
                effect.clone(),
                &format!("{other} is not an agent-port effect"),
            ),
        }
    }

    /// `reflection` with the runtime reads the options ask for: `state` (each running instance of the orbital's traits,
    /// its state and entity), `stats` (the kernel's counters) and `trace` (the host's last n dispatch steps, asked of
    /// the host, which keeps the trace).
    pub(super) fn with_runtime_reads(
        &self,
        reflection: Value,
        args: &[Value],
    ) -> Result<Value, AgentPortFailure> {
        let reads: InputsReads = inputs_reads(args).map_err(AgentPortFailure::plain)?;
        let Value::Object(mut answer) = reflection else {
            return Ok(reflection);
        };
        if let Some(orbital) = reads
            .state
            .as_deref()
            .filter(|o| self.kernel().get_orbital(o).is_none())
        {
            return Err(AgentPortFailure::plain(format!(
                "program/inputs: '{orbital}' is not a registered orbital"
            )));
        }
        if let Some(orbital) = &reads.state {
            let detail = self.kernel().get_orbital(orbital).ok_or_else(|| {
                AgentPortFailure::plain(format!(
                    "program/inputs: '{orbital}' is not a registered orbital"
                ))
            })?;
            let mut traits = Vec::new();
            for trait_name in &detail.traits {
                // The instance table is a hash map: a trait's rows are answered in the order of their ids, never in table order.
                let mut instances: Vec<(String, String)> = self.session_key().map(|session| self.kernel().records.instances_of(&session, trait_name)).unwrap_or_default();
                instances.sort();
                for (entity_id, state) in instances {
                    let snapshot = self.snapshot_trait(trait_name, Some(entity_id.as_str()));
                    let entity = if reads.frames { self.step_frame(trait_name, &entity_id).to_value() } else { snapshot.entity };
                    let mut row = ValueMap::default();
                    row.insert("trait".into(), Value::string(trait_name.clone()));
                    row.insert("entityId".into(), Value::string(crate::process_result::public_entity_id(&entity_id).to_string()));
                    row.insert("state".into(), Value::string(state));
                    row.insert("entity".into(), entity);
                    traits.push(Value::object(row));
                }
            }
            let mut state = ValueMap::default();
            state.insert("orbital".into(), Value::string(detail.name));
            state.insert("traits".into(), Value::array(traits));
            answer.insert("state".into(), Value::object(state));
        }
        if reads.owners {
            answer.insert("owners".into(), self.kernel().owners_fact());
        }
        if let Some(sessions) = &reads.ended {
            let ended: Vec<Value> = sessions.iter().filter(|session| self.kernel().session_ended(session)).map(|session| Value::string(session.clone())).collect();
            answer.insert("ended".into(), Value::array(ended));
        }
        if reads.turns {
            let turns = self.kernel().turn_stats().into_iter().map(|(owner, t)| {
                let mut row = ValueMap::default();
                row.insert("owner".into(), Value::string(owner));
                row.insert("entries".into(), Value::Number(t.entries as f64));
                row.insert("heldMs".into(), Value::Number(t.held_ns as f64 / 1e6));
                Value::object(row)
            });
            answer.insert("turns".into(), Value::array(turns.collect::<Vec<_>>()));
            let steps = self.kernel().step_costs().into_iter().map(|(owner, trait_name, event, count, ns)| {
                let mut row = ValueMap::default();
                row.insert("owner".into(), Value::string(owner));
                row.insert("trait".into(), Value::string(trait_name));
                row.insert("event".into(), Value::string(event));
                row.insert("count".into(), Value::Number(count as f64));
                row.insert("ms".into(), Value::Number(ns as f64 / 1e6));
                Value::object(row)
            });
            answer.insert("steps".into(), Value::array(steps.collect::<Vec<_>>()));
            answer.insert("tables".into(), self.kernel().tables_fact());
        }
        if reads.stats {
            let stats = self.kernel().stats();
            let mut counters = ValueMap::default();
            for (name, count) in [
                ("registeredSchemas", stats.registered_schemas),
                ("registeredTraits", stats.registered_traits),
                ("activeInstances", stats.active_instances),
            ] {
                counters.insert(name.to_string().into(), Value::Number(count as f64));
            }
            match &stats.cached_entities {
                Ok(count) => counters.insert("cachedEntities".to_string().into(), Value::Number(*count as f64)),
                Err(error) => counters.insert("cachedEntitiesError".to_string().into(), Value::String(error.as_str().into())),
            };
            let held = self.kernel().held_bytes().map_err(|e| AgentPortFailure::plain(format!("program/inputs: held bytes: {e}")))?;
            let mut tables = ValueMap::default();
            for (name, bytes) in [("rows", held.rows), ("frames", held.frames), ("program", held.program), ("guests", held.guests), ("arenas", held.arenas), ("resolvedCacheBytes", held.host)] {
                tables.insert(name.to_string().into(), Value::Number(bytes as f64));
            }
            counters.insert("heldBytes".to_string().into(), Value::object(tables));
            counters.insert("traits".to_string().into(), Value::array(self.kernel().instances_by_trait()));
            answer.insert("stats".into(), Value::object(counters));
        }
        if let Some(steps) = reads.trace {
            let mut ask = ValueMap::default();
            ask.insert("trace".into(), Value::Number(steps as f64));
            let trace = self
                .step_io()
                .run("program/inputs", &[Value::object(ask)])
                .map_err(|failure| AgentPortFailure {
                    error: failure.message,
                    errors: failure.errors,
                })?;
            answer.insert("trace".into(), trace);
        }
        Ok(Value::Object(answer))
    }

    /// `program/self`: the resolved program the calling orbital belongs to, as a value.
    fn running_program(&self) -> Result<Value, String> {
        let (caller_orbital, _) = self.caller_position();
        let orbital = caller_orbital.ok_or("program/self: no orbital is running")?;
        let program = self.kernel().program();
        let (key, schema) = {
            program
                .schemas
                .iter()
                .find(|(_, schema)| schema.orbitals.iter().any(|o| o.name == orbital))
                .map(|(key, schema)| (key.clone(), std::sync::Arc::clone(schema)))
                .ok_or_else(|| format!("program/self: '{orbital}' belongs to no registered program"))?
        };
        if let Some((held, value)) = program.program_values.read().get(&key) {
            if std::sync::Arc::ptr_eq(held, &schema) {
                return Ok(value.clone());
            }
        }
        let value = orbital_core_base::value_serialize::to_value(schema.as_ref())
            .map_err(|e| format!("program/self: the program does not serialize: {e}"))?;
        program.program_values.write().insert(key, (schema, value.clone()));
        Ok(value)
    }

    fn run_dispatch(&self, effect: &Effect, args: &[Value]) -> EffectResult {
        let (caller_orbital, caller_trait) = self.caller_position();
        let plan = plan_dispatch(
            args,
            &self.kernel().external_inputs(),
            caller_orbital.as_deref(),
            &caller_trait,
        );
        let ask = match plan {
            DispatchPlan::Failed(failure) => return failure_result(effect, failure),
            DispatchPlan::Refused(answer) => {
                return EffectResult::executed_with_value(effect.clone(), answer)
            }
            // A keyed call's completion is still the host's to run; an unkeyed one is the kernel's own message.
            DispatchPlan::Dispatch { input, payload, reply: None } if !self.step_io().keyed_call() => {
                return match self.dispatch_own(input, payload) {
                    Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                    Err(failure) => failure_result(effect, failure),
                }
            }
            DispatchPlan::Dispatch { input, payload, reply: None } => vec![
                Value::string(format!(
                    "{}.{}.{}",
                    input.orbital, input.trait_name, input.event
                )),
                payload,
            ],
            DispatchPlan::Dispatch { input, payload, reply: Some(reply) } => {
                if !self.step_io().keyed_call() {
                    return failure_result(
                        effect,
                        AgentPortFailure::plain("program/dispatch: a reply is waited for only on a keyed call (give the call a key and routes)"),
                    );
                }
                if let Err(message) = super::reply_wait::dispatch_reply(&reply, &payload) {
                    return failure_result(effect, AgentPortFailure::plain(message));
                }
                let mut options = ValueMap::default();
                options.insert("reply".into(), Value::object(reply));
                vec![
                    Value::string(format!("{}.{}.{}", input.orbital, input.trait_name, input.event)),
                    payload,
                    Value::object(options),
                ]
            }
            DispatchPlan::Request { payload, options } => {
                if let Some(Value::Object(reply)) = options.get("reply") {
                    if !self.step_io().keyed_call() {
                        return failure_result(
                            effect,
                            AgentPortFailure::plain("program/dispatch: a reply is waited for only on a keyed call (give the call a key and routes)"),
                        );
                    }
                    if let Err(message) = super::reply_wait::dispatch_reply(reply, &payload) {
                        return failure_result(effect, AgentPortFailure::plain(message));
                    }
                }
                vec![
                    args.first().cloned().unwrap_or(Value::Null),
                    payload,
                    Value::object(options),
                ]
            }
            DispatchPlan::Inbound { client_id: Some(_), .. } if self.thread_session().is_some() => {
                return failure_result(
                    effect,
                    AgentPortFailure::plain(
                        "program/dispatch: only a program-session step names the session an inbound delivery runs as (not-program-session)",
                    ),
                )
            }
            DispatchPlan::Inbound { name, body, headers, client_id } => {
                vec![Value::object(orbital_core_base::agent_ports::inbound_ask_of(name, body, headers, client_id))]
            }
        };
        let io = self.step_io();
        match io
            .run("program/dispatch", &ask)
            .and_then(|answer| if io.call_deferred() { Ok(answer) } else { crate::agent_ports::program_answer("program/dispatch", &ask, answer) })
        {
            Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
            Err(failure) => failure_result(
                effect,
                AgentPortFailure {
                    error: failure.message,
                    errors: failure.errors,
                },
            ),
        }
    }
}

/// An agent-port effect's declared completion: `emit.success` carries the answer (the one writing both paths share),
/// `emit.failure` `{ error, errors? }`.
pub(super) fn agent_port_completion_emit(
    emit: &FetchEmit,
    result: &EffectResult,
    key: Option<&str>,
) -> Option<EffectResult> {
    match &result.outcome {
        EffectOutcome::Executed => {
            let value = result.return_value.clone().unwrap_or(Value::Null);
            Some(EffectResult::executed(Effect::Emit {
                event: emit.success.clone()?,
                payload: super::keyed(crate::resumable::CompletionKind::Substrate, false, value, key),
            }))
        }
        EffectOutcome::Failed => super::substrate_completion_emit(emit, result, key),
        EffectOutcome::NoOp(_) | EffectOutcome::Delegated(_) | EffectOutcome::HostAsked => None,
    }
}

#[cfg(test)]
mod counted_tests {
    use super::*;

    #[test]
    fn counted_rows_name_their_key_and_count_in_name_order() {
        let counts = std::collections::BTreeMap::from([("row", 2), ("frame", 1)]);
        let row = |name: &str, count: f64| {
            let mut at = ValueMap::default();
            at.insert("process".into(), Value::string(name.to_string()));
            at.insert("instances".into(), Value::Number(count));
            Value::object(at)
        };
        assert_eq!(counted("process", counts), Value::array(vec![row("frame", 1.0), row("row", 2.0)]));
    }
}
