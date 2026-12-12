//! `program/inputs`, `program/dispatch` and `persist/read-named` (EXEC-AGENT-1): the abilities an LLM tool loop
//! is written with. The kernel owns what each one means; the pure half (reflection, JSON Schema, argument
//! checks, address resolution, the dispatch plan) is `orbital_core_base::agent_ports`, shared with the JS twin.
//!
//! - `program/inputs` reflects the registered programs' declared external inputs, and on request the running states
//!   of one orbital, the kernel's counters and the host's last trace steps. Only `trace` asks the host.
//! - `program/dispatch { inbound, body, headers }` asks the host to deliver to an inbound handler (EXEC-INBOUND-1).
//! - `persist/read-named` reads a persisted entity of the program by a name chosen at run time, through the
//!   ordinary `fetch` (read policy for the dispatch's viewer, default row order).
//! - `program/dispatch` asks the host, once and journaled, to dispatch a declared input AS THE DISPATCH'S
//!   VIEWER through its ordinary input channel (guards, grants and entity policies apply, never a bypass). The
//!   kernel sends the qualified address and the checked payload only, never a principal: the host runs the
//!   dispatch as the viewer it started this dispatch for, and answers the outcome the model is told.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::RuntimeKernel;
use crate::effects::executor::SubstrateHandler;
use orbital_core_base::agent_ports::{
    inputs_reads, plan_dispatch, plan_inputs, read_named_result, read_named_target,
    readable_entities_of, AgentPortFailure, DispatchPlan, InputsReads,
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
        Value::Array(items) => items.iter().for_each(|item| binding_tokens(item, out)),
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
            .iter()
            .any(|item| leaves_unresolved(item, written, ctx)),
        Value::Object(map) => map
            .values()
            .any(|item| leaves_unresolved(item, written, ctx)),
        _ => false,
    }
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
        let mut out: Vec<String> = Vec::new();
        for schema in self.registry.schemas.read().values() {
            for name in readable_entities_of(schema) {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// The orbital and trait whose step is running: the position a relative address resolves from.
    pub(super) fn caller_position(&self) -> (Option<String>, String) {
        let (caller_trait, _) = self.step.step_site.read().clone().unwrap_or_default();
        let caller_orbital = self.emit_source(&caller_trait).orbital;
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
                match plan_inputs(
                    &resolved,
                    &self.external_inputs(),
                    &self.readable_entities(),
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
                match self.tick_guest(&handle) {
                    Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                    Err(failure) => failure_result(effect, failure),
                }
            }
            "persist/read-named" => self.run_read_named(effect, &resolved, ctx),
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
            .filter(|o| self.get_orbital(o).is_none())
        {
            return Err(AgentPortFailure::plain(format!(
                "program/inputs: '{orbital}' is not a registered orbital"
            )));
        }
        if let Some(orbital) = &reads.state {
            let detail = self.get_orbital(orbital).ok_or_else(|| {
                AgentPortFailure::plain(format!(
                    "program/inputs: '{orbital}' is not a registered orbital"
                ))
            })?;
            let mut traits = Vec::new();
            for trait_name in &detail.traits {
                // The instance table is a hash map: a trait's rows are answered in the order of their ids, never in table order.
                let mut instances: Vec<(Option<String>, String)> = self
                    .state_manager
                    .read()
                    .get_instances_for_trait(trait_name)
                    .into_iter()
                    .filter_map(|s| {
                        Some((
                            self.session_instance_id(s.entity_id.as_deref())?,
                            s.current_state.clone(),
                        ))
                    })
                    .collect();
                instances.sort();
                for (entity_id, state) in instances {
                    let snapshot = self.snapshot_trait(trait_name, entity_id.as_deref());
                    let entity = match (reads.frames, &entity_id) {
                        (true, id) => self.step_frame(trait_name, id.as_deref().unwrap_or(crate::process_result::RUNTIME_SINGLETON)).to_value(),
                        (false, _) => snapshot.entity,
                    };
                    let mut row = ValueMap::default();
                    row.insert("trait".into(), Value::string(trait_name.clone()));
                    row.insert(
                        "entityId".into(),
                        Value::string(entity_id.map_or_else(
                            || "singleton".to_string(),
                            |id| crate::process_result::public_entity_id(&id).to_string(),
                        )),
                    );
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
            answer.insert("owners".into(), self.owners_fact());
        }
        if let Some(sessions) = &reads.ended {
            let ended: Vec<Value> = sessions.iter().filter(|session| self.session_ended(session)).map(|session| Value::string(session.clone())).collect();
            answer.insert("ended".into(), Value::array(ended));
        }
        if reads.turns {
            let turns = self.turn_stats().into_iter().map(|(owner, t)| {
                let mut row = ValueMap::default();
                row.insert("owner".into(), Value::string(owner));
                row.insert("entries".into(), Value::Number(t.entries as f64));
                row.insert("waits".into(), Value::Number(t.waits as f64));
                row.insert("waitedMs".into(), Value::Number(t.waited_ns as f64 / 1e6));
                row.insert("heldMs".into(), Value::Number(t.held_ns as f64 / 1e6));
                row.insert("parkedMs".into(), Value::Number(t.parked_ns as f64 / 1e6));
                Value::object(row)
            });
            answer.insert("turns".into(), Value::array(turns.collect::<Vec<_>>()));
            let steps = self.step_costs().into_iter().map(|(owner, trait_name, event, count, ns)| {
                let mut row = ValueMap::default();
                row.insert("owner".into(), Value::string(owner));
                row.insert("trait".into(), Value::string(trait_name));
                row.insert("event".into(), Value::string(event));
                row.insert("count".into(), Value::Number(count as f64));
                row.insert("ms".into(), Value::Number(ns as f64 / 1e6));
                Value::object(row)
            });
            answer.insert("steps".into(), Value::array(steps.collect::<Vec<_>>()));
        }
        if reads.stats {
            let stats = self.stats();
            let mut counters = ValueMap::default();
            for (name, count) in [
                ("registeredSchemas", stats.registered_schemas),
                ("registeredTraits", stats.registered_traits),
                ("activeInstances", stats.active_instances),
                ("cachedEntities", stats.cached_entities),
            ] {
                counters.insert(name.to_string().into(), Value::Number(count as f64));
            }
            let held = self.held_bytes();
            let mut tables = ValueMap::default();
            for (name, bytes) in [("rows", held.rows), ("frames", held.frames), ("guests", held.guests), ("arenas", held.arenas)] {
                tables.insert(name.to_string().into(), Value::Number(bytes as f64));
            }
            counters.insert("heldBytes".to_string().into(), Value::object(tables));
            counters.insert("traits".to_string().into(), Value::array(self.instances_by_trait()));
            answer.insert("stats".into(), Value::object(counters));
        }
        if let Some(steps) = reads.trace {
            let mut ask = ValueMap::default();
            ask.insert("trace".into(), Value::Number(steps as f64));
            let trace = self
                .io
                .run("program/inputs", &[Value::object(ask)])
                .map_err(|failure| AgentPortFailure {
                    error: failure.message,
                    errors: failure.errors,
                })?;
            answer.insert("trace".into(), trace);
        }
        Ok(Value::Object(answer))
    }

    /// `program/inputs { stats }`'s `traits`: every trait holding an instance, by name, with its instance count, the
    /// sessions they are held under, the entities they key and how many sit in each state, so a count that keeps climbing
    /// names its trait and where its instances stopped.
    fn instances_by_trait(&self) -> Vec<Value> {
        let mut names: Vec<String> = self.registry.trait_definitions.read().keys().cloned().collect();
        names.sort();
        let manager = self.state_manager.read();
        names
            .into_iter()
            .filter_map(|name| {
                let held = manager.get_instances_for_trait(&name);
                if held.is_empty() {
                    return None;
                }
                let mut sessions = std::collections::BTreeSet::new();
                let mut entities = std::collections::BTreeSet::new();
                let mut in_state: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
                for state in &held {
                    *in_state.entry(state.current_state.as_str()).or_default() += 1;
                    let key = state.entity_id.as_deref().unwrap_or_default();
                    let (entity, session) = key.split_once(super::dispatch_scope::SESSION_SEPARATOR).unwrap_or((key, ""));
                    sessions.insert(session.to_string());
                    entities.insert(entity.to_string());
                }
                let mut row = ValueMap::default();
                row.insert("trait".into(), Value::string(name));
                row.insert("instances".into(), Value::Number(held.len() as f64));
                row.insert("sessions".into(), Value::Number(sessions.len() as f64));
                row.insert("entities".into(), Value::Number(entities.len() as f64));
                let states: Vec<Value> = in_state
                    .into_iter()
                    .map(|(name, count)| {
                        let mut at = ValueMap::default();
                        at.insert("state".into(), Value::string(name.to_string()));
                        at.insert("instances".into(), Value::Number(count as f64));
                        Value::object(at)
                    })
                    .collect();
                row.insert("states".into(), Value::array(states));
                Some(Value::object(row))
            })
            .collect()
    }

    /// `program/self`: the resolved program the calling orbital belongs to, as a value.
    fn running_program(&self) -> Result<Value, String> {
        let (caller_orbital, _) = self.caller_position();
        let orbital = caller_orbital.ok_or("program/self: no orbital is running")?;
        let (key, schema) = {
            let schemas = self.registry.schemas.read();
            schemas
                .iter()
                .find(|(_, schema)| schema.orbitals.iter().any(|o| o.name == orbital))
                .map(|(key, schema)| (key.clone(), std::sync::Arc::clone(schema)))
                .ok_or_else(|| format!("program/self: '{orbital}' belongs to no registered program"))?
        };
        if let Some((held, value)) = self.registry.program_values.read().get(&key) {
            if std::sync::Arc::ptr_eq(held, &schema) {
                return Ok(value.clone());
            }
        }
        let value = orbital_core_base::value_serialize::to_value(schema.as_ref())
            .map_err(|e| format!("program/self: the program does not serialize: {e}"))?;
        self.registry.program_values.write().insert(key, (schema, value.clone()));
        Ok(value)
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
                    read_named_result(&entity, rows.into_inner()),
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

    fn run_dispatch(&self, effect: &Effect, args: &[Value]) -> EffectResult {
        let (caller_orbital, caller_trait) = self.caller_position();
        let plan = plan_dispatch(
            args,
            &self.external_inputs(),
            caller_orbital.as_deref(),
            &caller_trait,
        );
        let ask = match plan {
            DispatchPlan::Failed(failure) => return failure_result(effect, failure),
            DispatchPlan::Refused(answer) => {
                return EffectResult::executed_with_value(effect.clone(), answer)
            }
            DispatchPlan::Dispatch { input, payload, reply: None } => vec![
                Value::string(format!(
                    "{}.{}.{}",
                    input.orbital, input.trait_name, input.event
                )),
                payload,
            ],
            DispatchPlan::Dispatch { input, payload, reply: Some(reply) } => {
                if !self.io.keyed_call() {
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
                    if !self.io.keyed_call() {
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
        match self
            .io
            .run("program/dispatch", &ask)
            .and_then(|answer| crate::agent_ports::program_answer("program/dispatch", &ask, answer))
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

/// An agent-port effect's declared completion: `emit.success` carries `{ result }` (the one writing both paths share),
/// `emit.failure` `{ error, errors? }`.
pub(super) fn agent_port_completion_emit(
    emit: &FetchEmit,
    result: &EffectResult,
    key: Option<&str>,
) -> Option<EffectResult> {
    match &result.outcome {
        EffectOutcome::Executed => {
            let op = match &result.effect {
                Effect::Custom { name, .. } => name.as_str(),
                _ => "",
            };
            let value = result.return_value.clone().unwrap_or(Value::Null);
            Some(EffectResult::executed(Effect::Emit {
                event: emit.success.clone()?,
                payload: super::with_key(crate::agent_ports::completion_result(op, value), key),
            }))
        }
        EffectOutcome::Failed => super::substrate_completion_emit(emit, result, key).map(|mut done| {
            let kind = match &result.return_value {
                Some(Value::Array(issues)) => crate::agent_ports::guest_failure_kind(issues),
                _ => None,
            };
            if let (Effect::Emit { payload: Value::Object(fields), .. }, Some(kind)) = (&mut done.effect, kind) {
                fields.insert("kind".into(), kind);
            }
            done
        }),
        EffectOutcome::NoOp(_) | EffectOutcome::Delegated(_) | EffectOutcome::HostAsked => None,
    }
}
