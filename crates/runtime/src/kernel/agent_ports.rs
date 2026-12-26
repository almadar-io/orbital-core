//! `program/inputs`, `program/dispatch` and `persist/read-named` (EXEC-AGENT-1): the abilities an LLM tool loop
//! is written with. The kernel owns what each one means; the pure half (reflection, JSON Schema, argument
//! checks, address resolution, the dispatch plan) is `orbital_core_base::agent_ports`, shared with the JS twin.
//!
//! - `program/inputs` reflects the registered programs' declared external inputs, and on request the running states
//!   of one orbital, the kernel's counters and the host's last trace steps. Only `trace` asks the host.
//! - `program/dispatch { inbound, body, headers }` delivers to an inbound handler; the kernel runs it and asks no
//!   host (`dispatch_inbound`, EXEC-INBOUND-1).
//! - `persist/read-named` reads a persisted entity of the program by a name chosen at run time, through the
//!   ordinary `fetch` (read policy for the dispatch's viewer, default row order).
//! - `program/dispatch` dispatches a declared input AS THE DISPATCH'S VIEWER through its ordinary input channel
//!   (guards, grants and entity policies apply, never a bypass). The kernel posts it itself (`dispatch_own`),
//!   keyed or not.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::session_grant::Act;
use super::RuntimeKernel;
use crate::effects::executor::SubstrateHandler;
use crate::entity_access::{apply_read_access, read_gate, ReadScope, ReadSite};
use orbital_core_base::agent_ports::{
    inputs_reads, plan_dispatch, plan_inputs, read_named_result, read_named_target,
    store_sample_result, store_sample_target, AgentPortFailure, SampleMisfit, DispatchPlan, InputsReads,
};
use orbital_core_base::effect_types::{
    Effect, EffectOutcome, EffectResult, FetchDeliver, FetchEmit,
};
use orbital_core_base::error::OrbitalError;
use orbital_core_base::value::{Value, ValueMap};
use orbital_core_eval::evaluator::context::{BindingContext, StepRole};

/// Whether a binding token (`@trait.X`) stands unresolved in `resolved` where the program wrote it in `written`: such an
/// argument is not JSON data and fails the call. A binding's value is data and is never searched: a program handed to
/// `program/open` holds tokens of its own.
fn left_unresolved(written: &Value, resolved: &Value, ctx: &BindingContext) -> bool {
    match (written, resolved) {
        (Value::String(token), Value::String(left)) => {
            token == left && BindingContext::binding_token_end(token, 0) == Some(token.len()) && ctx.resolve_binding(token).is_none()
        }
        (Value::Array(written), Value::Array(resolved)) => {
            let (written, resolved) = (written.as_boxed().unwrap_or(&[]), resolved.as_boxed().unwrap_or(&[]));
            written.iter().zip(resolved).any(|(written, resolved)| left_unresolved(written, resolved, ctx))
        }
        (Value::Object(written), Value::Object(resolved)) => written
            .iter()
            .any(|(key, written)| resolved.get(key).is_some_and(|resolved| left_unresolved(written, resolved, ctx))),
        _ => false,
    }
}

/// A guest's read for the asking step: the asker's step meter and islands, with the guest's own `@user`.
fn guest_read_ctx(asker: &BindingContext, user: Value) -> BindingContext {
    let mut ctx = BindingContext::new();
    if let Some(meter) = asker.step_meter() {
        ctx.set_step_meter(std::sync::Arc::clone(meter));
    }
    if let Some(islands) = asker.islands() {
        ctx.set_islands(islands.clone());
    }
    ctx.set_user(user);
    ctx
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
                super::process::ProcessId::Program => "program",
                super::process::ProcessId::Session(_) => "session",
                super::process::ProcessId::Row(..) => "row",
                super::process::ProcessId::StoreCall(_) if record.frame.open => "frame",
                super::process::ProcessId::StoreCall(_) => "retiredFrame",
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
    fn sample_cells(&self, effect: &Effect, args: &[Value], reader: &BindingContext, step: Option<&BindingContext>) -> EffectResult {
        let sample = match store_sample_target(args, &self.readable_entities()) {
            Ok(sample) => sample,
            Err(failure) => return failure_result(effect, failure),
        };
        let policies = self.program().entity_policies.get(&sample.entity).cloned();
        let scope = read_gate(policies.as_ref(), &sample.entity, ReadSite::of(reader));
        if let ReadScope::Refused(message) = &scope {
            return EffectResult::failed(effect.clone(), &format!("store/sample: {message}"));
        }
        match self.effect_executor.sample_rows(&sample.entity, sample.limit, step) {
            Ok(mut rows) => {
                if let ReadScope::Scoped(policy) = &scope {
                    let judged = self
                        .step_held_read_ctx(reader, &[policy.value()], reader)
                        .and_then(|bound| apply_read_access(&mut rows, Some(policy), None, &bound, &sample.entity));
                    if let Err(fault) = judged {
                        return EffectResult::failed(effect.clone(), &format!("store/sample: {fault}"));
                    }
                }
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
    /// guest's own viewer, or as the guest's viewer in the session `session` names (G-STD-451).
    fn read_named_of_guest(&self, effect: &Effect, args: &[Value], handle: &Value, asker: &BindingContext) -> EffectResult {
        let session = match self.guest(handle, "persist/read-named") {
            Ok(session) => session,
            Err(failure) => return failure_result(effect, failure),
        };
        let viewer = match super::guests::session_option(args.get(1), "persist/read-named") {
            Ok(viewer) => viewer,
            Err(failure) => return failure_result(effect, failure),
        };
        if let Err(error) = self.kernel().may_name_session(
            self.caller_position().0.as_deref().unwrap_or(""),
            viewer.as_deref(),
            self.thread_session().as_deref(),
            Act::Read,
        ) {
            let refused = crate::agent_ports::guest_failure(error.kind, format!("persist/read-named: {}", error.message));
            return failure_result(effect, AgentPortFailure { error: refused.message, errors: refused.errors });
        }
        let guest = session.kernel.clone();
        let user = match guest.host_turn(viewer.as_deref()).session_user() {
            Ok(user) => user,
            Err(fault) => return EffectResult::failed(effect.clone(), &format!("persist/read-named: the guest's viewer could not be read: {}", fault.into_kernel())),
        };
        guest.run_read_named(effect, args.get(..1).unwrap_or(&[]), &guest_read_ctx(asker, user))
    }

    /// `store/sample { entity, fields, limit, guest? }`: up to `limit` raw rows of the entity through the store (the guest's when
    /// `guest` names one), those the entity's read gate lets the asking step read, the named fields of each as cells, with no
    /// row-shape check. A viewer's step without program authority is refused.
    fn run_store_sample(&self, effect: &Effect, args: &[Value], ctx: &BindingContext) -> EffectResult {
        if !self.step_holds_authority() && ctx.step_role().viewer.is_some() {
            return failure_result(
                effect,
                AgentPortFailure::plain("store/sample: only a program-session step may sample the store (not-program-session)"),
            );
        }
        match super::guests::guest_option("store/sample", args) {
            Some(handle) => match self.guest(handle, "store/sample") {
                Ok(session) => {
                    let user = match session.kernel.program_turn().session_user() {
                        Ok(user) => user,
                        Err(fault) => return EffectResult::failed(effect.clone(), &format!("store/sample: the guest's viewer could not be read: {}", fault.into_kernel())),
                    };
                    let asking = ctx.step_role();
                    let mut viewer = match user {
                        Value::Object(fields) => (*fields).clone(),
                        _ => ValueMap::default(),
                    };
                    if asking.program_step {
                        viewer.insert("program".into(), Value::Bool(true));
                    } else {
                        viewer.shift_remove("program");
                    }
                    let mut reader = guest_read_ctx(ctx, Value::object(viewer));
                    reader.set_step_role(StepRole { program_step: asking.program_step, client_step: asking.client_step, ..StepRole::default() });
                    session.kernel.sample_cells(effect, args, &reader, None)
                }
                Err(failure) => failure_result(effect, failure),
            },
            None => self.kernel().sample_cells(effect, args, ctx, Some(ctx)),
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
        if args.iter().zip(&resolved).any(|(written, resolved)| left_unresolved(written, resolved, ctx)) {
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
                if let Err(failure) = self.may_name_at_guest_door("program/inputs", viewer.as_deref(), Act::Read) {
                    return failure_result(effect, failure);
                }
                match inputs_reads(&resolved) {
                    Ok(reads) if reads.trace.is_some() => {
                        if let Err(failure) = self.may_read_traces_here("program/inputs") {
                            return failure_result(effect, failure);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => return failure_result(effect, AgentPortFailure::plain(error)),
                }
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
            "program/dispatch" => match super::guests::refuse_unaddressed_seed(&resolved) {
                Some(failure) => failure_result(effect, failure),
                None => self.run_dispatch(effect, &resolved),
            },
            other => EffectResult::noop(
                effect.clone(),
                &format!("{other} is not an agent-port effect"),
            ),
        }
    }

    /// `op` reads a trace: failed `denied` unless the calling orbital may (EXEC-BOUND-7).
    pub(super) fn may_read_traces_here(&self, op: &str) -> Result<(), AgentPortFailure> {
        let (orbital, _) = self.caller_position();
        // A step with no orbital holds only the app's grants.
        let orbital = orbital.as_deref().map_or("", |name| name);
        self.kernel().may_read_traces(orbital).map_err(|refused| {
            let failure = crate::agent_ports::guest_failure(refused.kind, format!("{op}: {}", refused.message));
            AgentPortFailure { error: failure.message, errors: failure.errors }
        })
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
            if reads.held {
                let held = self.kernel().held_bytes().map_err(|e| AgentPortFailure::plain(format!("program/inputs: held bytes: {e}")))?;
                let mut tables = ValueMap::default();
                for (name, bytes) in [("rows", held.rows), ("frames", held.frames), ("program", held.program), ("guests", held.guests), ("arenas", held.arenas), ("resolvedCacheBytes", held.host)] {
                    tables.insert(name.to_string().into(), Value::Number(bytes as f64));
                }
                counters.insert("heldBytes".to_string().into(), Value::object(tables));
            }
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
            DispatchPlan::Dispatch { input, payload, reply } => {
                let reply = match reply {
                    None => None,
                    Some(_) if !self.step_io().keyed_call() => {
                        return failure_result(
                            effect,
                            AgentPortFailure::plain("program/dispatch: a reply is waited for only on a keyed call (give the call a key and routes)"),
                        );
                    }
                    Some(reply) => match super::reply_wait::dispatch_reply(&reply, &payload) {
                        Ok(wanted) => Some(wanted),
                        Err(message) => return failure_result(effect, AgentPortFailure::plain(message)),
                    },
                };
                return match self.dispatch_own(input, payload, reply) {
                    Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                    Err(failure) => failure_result(effect, failure),
                };
            }
            DispatchPlan::Request { payload, options } => {
                if let Err(failure) = self.may_name_at_guest_door("program/dispatch", options.get("clientId").and_then(Value::as_str), Act::Act) {
                    return failure_result(effect, failure);
                }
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
            DispatchPlan::Inbound { name, body, headers, client_id } => {
                if let Err(failure) = self.may_name_at_guest_door("program/dispatch", client_id.as_deref(), Act::Act) {
                    return failure_result(effect, failure);
                }
                return match self.dispatch_inbound(name, headers, body, client_id) {
                    Ok(answer) => EffectResult::executed_with_value(effect.clone(), answer),
                    Err(failure) => failure_result(effect, failure),
                };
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
mod unresolved_argument_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn left(args: serde_json::Value, payload: serde_json::Value) -> bool {
        let mut ctx = BindingContext::new();
        ctx.set_payload(from_json_value(&payload).unwrap());
        let written: Value = from_json_value(&args).unwrap();
        let resolved = ctx.resolve_data_checked(&written).unwrap().into_owned();
        left_unresolved(&written, &resolved, &ctx)
    }

    #[test]
    fn a_program_holding_the_text_of_a_token_the_call_writes_is_data() {
        let program = json!({ "traits": [{ "log": "@payload.absent" }], "body": ["@trait.Row", "@payload.absent"] });
        assert!(!left(json!({ "program": "@payload.program", "log": "@payload.absent" }), json!({ "program": program })));
    }

    #[test]
    fn control_a_trait_token_nothing_resolves_is_left_where_it_was_written() {
        assert!(left(json!({ "program": "@payload.program", "rows": ["@trait.Row"] }), json!({ "program": {} })));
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
