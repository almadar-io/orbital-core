//! Running a step's effects: the traced run, effect expressions, and each leaf effect.

use super::*;
use super::hop::{DeclaredByRef, DeclaredKind, HopFacts, HopKind, HopOutcome};
use crate::effects::executor::ArgError;

#[cfg(test)]
thread_local! {
    pub(super) static CREDENTIAL_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A step's effects as they ran: the results, the `set` fields, how each authored effect ran, the thrown failure and the
/// `let` scope of each `render-ui` result by its position.
pub(super) type StepRun = (Vec<EffectResult>, Value, Vec<EffectRun>, Option<String>, Vec<(usize, orbital_core_eval::evaluator::context::LocalScope)>);

/// A [`StepRun`] with what its viewer may be shown of the rows it read.
pub(super) type DrawnRun = (StepRun, Option<Box<super::drawing::Drawing>>);

/// Whether a step records how each authored effect ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunTrace {
    Kept,
    Dropped,
}

/// The entity a fetch's `entityName:` names under `ctx` (EXEC-FETCH-7): the one rule of the step that runs the fetch
/// and of the owners fact.
pub(super) fn fetch_entity_named(name: &Value, ctx: &BindingContext, declared: impl FnOnce(&str) -> bool) -> Result<String, ArgError> {
    let resolved = match ctx.resolve_data_checked(name).map(std::borrow::Cow::into_owned) {
        Ok(Value::String(text)) => text.into_inner(),
        Ok(other) => return Err(ArgError::Refused(format!("fetch `entityName` resolved to {other:?}, which is not a string"))),
        Err(fault) => return Err(ArgError::Unevaluated(format!("fetch `entityName` failed to evaluate: {fault}"))),
    };
    if !declared(&resolved) {
        return Err(ArgError::Refused(format!("fetch `entityName` names `{resolved}`, which is not a declared entity")));
    }
    Ok(resolved)
}

impl crate::kernel::Turn<'_> {
    /// `ctx` as the running step's effects read it: where the step runs, on top of the program-step flag and run its
    /// context already carries. A trait's declared `stepOwner` decides the flag first.
    fn step_effects_context<'a>(&self, ctx: &'a BindingContext) -> std::borrow::Cow<'a, BindingContext> {
        let client_step = self.step_runs_in_client();
        let role = ctx.step_role();
        let owner = self.step_declared_owner();
        let program_step = self.authority_or(role.program_step);
        let fact_holds = match &*ctx.user {
            Value::Object(fields) if program_step => fields.get("program") == Some(&Value::Bool(true)),
            Value::Object(fields) => !fields.contains_key("program"),
            _ => !program_step,
        };
        if role.client_step == client_step && role.program_step == program_step && role.owner == owner && fact_holds {
            return std::borrow::Cow::Borrowed(ctx);
        }
        let mut stepped = match &*ctx.user {
            _ if fact_holds => ctx.clone(),
            _ if program_step => crate::entity_access::with_program_fact(ctx),
            Value::Object(fields) => {
                let mut fields = (**fields).clone();
                fields.shift_remove("program");
                let mut stripped = ctx.clone();
                stripped.set_user(Value::object(fields));
                stripped
            }
            _ => ctx.clone(),
        };
        stepped.set_step_role(orbital_core_eval::evaluator::context::StepRole { client_step, program_step, owner, ..role.clone() });
        std::borrow::Cow::Owned(stepped)
    }

    /// Execute effects and capture Set-effect data, also reporting the thrown failure and how each authored effect ran.
    pub(super) fn execute_effects_traced(
        &self,
        effects: &[SExpression],
        ctx: &BindingContext,
        site: Option<(&str, &str)>,
        trace: RunTrace,
    ) -> Result<DrawnRun, Fault> {
        let drawing = super::drawing::unless_parked(self.begin_drawing(site.map(|(_, event)| event), ctx))?;
        let outer = std::mem::replace(&mut *self.scratch().drawing.write(), drawing);
        let ran = self.run_step_effects(effects, ctx, site, trace);
        let drawing = self.end_drawing(outer);
        let ran = ran?;
        Ok((ran, drawing?))
    }

    pub(super) fn run_step_effects(
        &self,
        effects: &[SExpression],
        ctx: &BindingContext,
        site: Option<(&str, &str)>,
        trace: RunTrace,
    ) -> Result<StepRun, KernelError> {
        let keep_runs = trace == RunTrace::Kept;
        let stepped = self.step_effects_context(ctx);
        let ctx: &BindingContext = &stepped;
        let outer_scopes = std::mem::take(&mut *self.scratch().render_scopes.write());
        let evaluator = Evaluator::new();
        let mut effect_results = Vec::new();
        let mut entity_data = PendingSets::new(ctx);
        let mut runs = Vec::with_capacity(if keep_runs { effects.len() } else { 0 });
        let mut failure = None;

        let mut run_results: HashMap<usize, EffectResult> = HashMap::new();
        for (index, effect_expr) in effects.iter().enumerate() {
            let _effect = tracing::trace_span!(target: orbital_core_base::logging::ns::RUNTIME_EFFECTS, "effect", op = ?effect_expr.operator()).entered();
            let _peak = EffectPeak::open(effect_expr, || self.scratch().step_site.read().clone().unwrap_or_default().0);
            if failure.is_some() {
                if keep_runs {
                    runs.push(skipped_run(effect_expr));
                }
                continue;
            }
            let io = self.step_io();
            io.set_fetch_group(fetch_group(effects, index).map(|start| (effects.as_ptr() as usize, start)));
            let hop_began = self.hop_clock();
            let started = self.cost_begin();
            let before = effect_results.len();
            let mut nested = Vec::new();
            if !run_results.contains_key(&index) {
                let run = match persist_run(effects, index) {
                    Ok(run) => run,
                    Err(fault) => {
                        *self.scratch().render_scopes.write() = outer_scopes;
                        return Err(fault.into());
                    }
                };
                if run.len() >= 2 {
                    let mirrored = entity_data.apply(ctx);
                    let results = self.kernel().effect_executor.execute_persist_run(&run, &mirrored);
                    run_results
                        .extend(results.into_iter().enumerate().map(|(k, r)| (index + k, r)));
                }
            }
            if let Some(result) = run_results.remove(&index) {
                let declared = match orbital_core_base::effect_types::parse_effect(effect_expr) {
                    Ok(declared) => declared,
                    Err(fault) => {
                        *self.scratch().render_scopes.write() = outer_scopes;
                        return Err(fault.into());
                    }
                };
                let result = match declared.as_ref().and_then(Effect::emit_routes) {
                    Some(routes) => result.with_declared_routes(routes),
                    None => result,
                };
                let completion = match declared {
                    Some(effect @ Effect::Persist { .. }) => match &effect {
                        Effect::Persist {
                            emit: Some(persist_emit),
                            ..
                        } if !persist_emit.is_empty() => {
                            persist_completion_emit(persist_emit, &effect, &result, ctx)
                        }
                        _ => None,
                    },
                    _ => None,
                };
                effect_results.push(result);
                effect_results.extend(completion.map(EffectResult::as_completion));
            } else if let Err(fault) = self.exec_effect_expr(
                effect_expr,
                ctx,
                &evaluator,
                &mut effect_results,
                &mut entity_data,
                keep_runs.then_some(&mut nested),
            ) {
                if let Some(began) = hop_began {
                    self.effect_hop(index, effect_expr, site, began, HopOutcome::Failed, None);
                }
                *self.scratch().render_scopes.write() = outer_scopes;
                return Err(fault.into());
            }
            let ran = &effect_results[before..];
            if let Some(began) = hop_began {
                let outcome = if self.step_io().suspended() {
                    HopOutcome::Parked
                } else if ran.iter().any(EffectResult::is_failed) {
                    HopOutcome::Failed
                } else {
                    HopOutcome::Ok
                };
                // A failure is accounted for only when every failed result of the effect names its declared route.
                let mut failed = ran.iter().filter(|result| result.is_failed()).peekable();
                let route = failed.peek().and_then(|first| first.routed_failure());
                let handled = route.filter(|_| failed.all(|result| result.has_routed_failure()));
                self.effect_hop(index, effect_expr, site, began, outcome, handled.as_deref());
            }
            if keep_runs {
                let mut run = effect_run(effect_expr, ran, is_compound(effect_expr).then_some(nested));
                run.cost = started.map(orbital_core_base::cost::CostStart::finish);
                runs.push(run);
            }
            if failure.is_none() {
                failure = ran
                    .iter()
                    .find(|r| is_thrown_failure(r))
                    .map(|thrown| thrown.error.clone().unwrap_or_default());
            }
        }

        if let (Some((trait_name, _)), Some(collector)) = (site, self.kernel().server_leg_collector()) {
            if effect_results.iter().any(EffectResult::is_delegated) {
                collector.attribute(trait_name);
            }
        }
        self.step_io().set_fetch_group(None);
        let mut scopes = std::mem::replace(&mut *self.scratch().render_scopes.write(), outer_scopes);
        if failure.is_some() {
            effect_results.retain(is_thrown_failure);
            scopes.clear();
        }

        Ok((
            effect_results,
            Value::object(entity_data.sets),
            runs,
            failure,
            scopes,
        ))
    }

    /// The hop of the effect at `index` of a step's effects; `site` is the trait and event that declare it, `None` for
    /// effects no transition declares (a tick).
    fn effect_hop(&self, index: usize, effect_expr: &SExpression, site: Option<(&str, &str)>, began: u64, outcome: HopOutcome, handled_by: Option<&str>) {
        let (trait_name, event) = match site {
            Some((trait_name, event)) => (Some(trait_name.to_string()), Some(event)),
            None => (self.scratch().step_site.read().as_ref().map(|(trait_name, _)| trait_name.clone()), None),
        };
        let trait_name = trait_name.as_deref();
        self.hop(HopKind::Effect, HopFacts {
            effect: u32::try_from(index).ok(),
            trait_name,
            event,
            name: effect_expr.operator(),
            t_in_ns: Some(began),
            t_out_ns: self.hop_clock(),
            outcome,
            declared_by: DeclaredByRef { kind: DeclaredKind::Effect, trait_name, event, ..Default::default() },
            handled_by,
            ..Default::default()
        });
    }

    /// Execute a single top-level effect expression.
    ///
    /// Leaf effects (`set`/`render-ui`/`emit`/`fetch`/…) go through the normal
    /// effect handler so entity writes + render flushing happen. The compound
    /// forms `let`/`if`/`do`/`when` are control flow, not effects: their parts
    /// are evaluated through the canonical `Evaluator` (the same `LetOp`/`IfOp`
    /// scope rules `eval_expr` uses) and their body effects are dispatched
    /// recursively, so a top-level `(let ((a v)…) (do (set …) (render-ui …)))`
    /// — a physics tick — actually runs instead of being dropped as a no-op
    /// `Effect::Custom`.
    pub(super) fn exec_effect_expr(
        &self,
        effect_expr: &SExpression,
        ctx: &BindingContext,
        evaluator: &Evaluator,
        effect_results: &mut Vec<EffectResult>,
        entity_data: &mut PendingSets,
        mut nested: Option<&mut Vec<EffectRun>>,
    ) -> Result<(), orbital_core_base::language_data::LanguageDataError> {
        let secreted = self.with_operator_credentials(effect_expr, ctx, evaluator);
        let ctx = secreted.as_ref().unwrap_or(ctx);
        // Only control flow reads the mirrored `@entity` here; a leaf mirrors it itself so it can
        // release the view before its `set` writes into it in place.
        if let SExpression::Array(items) = effect_expr {
            if let Some(SExpression::String(head)) = items.first() {
                if matches!(head.as_str(), "let" | "do" | "if" | "when") {
                    let mirrored = entity_data.apply(ctx);
                    let ctx: &BindingContext = &mirrored;
                    match head.as_str() {
                        "let" => {
                            // [ "let", [[name, valExpr], …], body… ]
                            let mut child_ctx = ctx.child();
                            let mut drawn = self.drawn_now(ctx).map(|drawn| drawn.child());
                            if let Some(SExpression::Array(bindings)) = items.get(1) {
                                for binding in bindings {
                                    if let SExpression::Array(pair) = binding {
                                        if let (Some(SExpression::String(name)), Some(value_expr)) =
                                            (pair.first(), pair.get(1))
                                        {
                                            match evaluator.evaluate(value_expr, &child_ctx) {
                                                Ok(value) => {
                                                    if let Some(drawn) = drawn.as_mut() {
                                                        self.bind_drawn(drawn, evaluator, name, value_expr, &value);
                                                    }
                                                    child_ctx.set_local(name, value);
                                                }
                                                Err(err) => {
                                                    tracing::error!(site = %self.effect_site(), binding = %name, error = %err, "kernel: let binding failed to evaluate");
                                                    if let Some(effect) = orbital_core_base::effect_types::parse_effect(effect_expr)? {
                                                        effect_results.push(EffectResult::failed(effect, &err.to_string()));
                                                    }
                                                    return Ok(());
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            let outer = drawn.as_ref().map(|drawn| self.open_drawn_let(drawn));
                            let mut ran = Ok(());
                            let from = effect_results.len();
                            for body in items.iter().skip(2) {
                                ran = self.trace_child(body, &child_ctx, evaluator, effect_results, entity_data, nested.as_deref_mut());
                                if ran.is_err() || effect_results.iter().any(is_thrown_failure) {
                                    break;
                                }
                            }
                            if let Some(outer) = outer {
                                self.close_drawn_let(outer);
                            }
                            self.keep_let(items.get(1), &child_ctx, effect_results, from);
                            ran?;
                        }
                        "do" => {
                            for body in items.iter().skip(1) {
                                self.trace_child(body, ctx, evaluator, effect_results, entity_data, nested.as_deref_mut())?;
                                if effect_results.iter().any(is_thrown_failure) {
                                    break;
                                }
                            }
                        }
                        "if" => {
                            // [ "if", cond, then, else? ]
                            if let Some(cond) = items.get(1) {
                                let Some(holds) =
                                    condition_holds(effect_expr, cond, ctx, evaluator, effect_results, || self.effect_site())?
                                else {
                                    return Ok(());
                                };
                                let branch = if holds { items.get(2) } else { items.get(3) };
                                if let Some(branch) = branch {
                                    self.trace_child(branch, ctx, evaluator, effect_results, entity_data, nested.as_deref_mut())?;
                                }
                            }
                        }
                        "when" => {
                            // [ "when", cond, body… ]
                            if let Some(cond) = items.get(1) {
                                let Some(holds) =
                                    condition_holds(effect_expr, cond, ctx, evaluator, effect_results, || self.effect_site())?
                                else {
                                    return Ok(());
                                };
                                if holds {
                                    for body in items.iter().skip(2) {
                                        self.trace_child(body, ctx, evaluator, effect_results, entity_data, nested.as_deref_mut())?;
                                        if effect_results.iter().any(is_thrown_failure) {
                                            break;
                                        }
                                    }
                                }
                            }
                            return Ok(());
                        }
                        _ => {}
                    }
                    return Ok(());
                }
            }
        }

        self.exec_leaf_effect(effect_expr, ctx, evaluator, effect_results, entity_data)
    }

    /// One body effect of a compound, run and, when the step keeps runs, recorded in `runs` under it.
    fn trace_child(
        &self,
        body: &SExpression,
        ctx: &BindingContext,
        evaluator: &Evaluator,
        effect_results: &mut Vec<EffectResult>,
        entity_data: &mut PendingSets,
        runs: Option<&mut Vec<EffectRun>>,
    ) -> Result<(), orbital_core_base::language_data::LanguageDataError> {
        let Some(runs) = runs else {
            return self.exec_effect_expr(body, ctx, evaluator, effect_results, entity_data, None);
        };
        let before = effect_results.len();
        let mut inner = Vec::new();
        self.exec_effect_expr(body, ctx, evaluator, effect_results, entity_data, Some(&mut inner))?;
        runs.push(effect_run(body, &effect_results[before..], is_compound(body).then_some(inner)));
        Ok(())
    }

    /// `ctx` with the value of every credential an operator in `CREDENTIAL_OPERATORS` names in `expr`, resolved through the
    /// host's `Secret` ask. The value lives only in the evaluation context: it is not a binding and never reaches program
    /// data. `None` when `expr` names no credential or every one is already held.
    pub(super) fn with_operator_credentials(
        &self,
        expr: &SExpression,
        ctx: &BindingContext,
        evaluator: &Evaluator,
    ) -> Option<BindingContext> {
        let operands = match expr {
            SExpression::Array(list) => self.credential_operands(list),
            _ => Vec::new(),
        };
        let mut held: Option<BindingContext> = None;
        for operand in &operands {
            let current = held.as_ref().unwrap_or(ctx);
            let Ok(Value::String(name)) = evaluator.evaluate(operand, current) else {
                continue;
            };
            if current.secret(&name).is_some() {
                continue;
            }
            if let Ok(Some(value)) = self.step_io().secret(&name, None) {
                if !value.expose().is_empty() {
                    held = Some(current.clone().with_secret(&name, value));
                }
            }
        }
        held
    }

    /// The credential operands every call form in `list` and its nested lists names, walked once per call list the program holds.
    fn credential_operands(&self, list: &orbital_core_base::value::Shared<Vec<SExpression>>) -> Vec<SExpression> {
        self.kernel().step_memo().credential_operands_of(list, || self.walk_credential_operands(list))
    }

    fn walk_credential_operands(&self, list: &orbital_core_base::value::Shared<Vec<SExpression>>) -> Vec<SExpression> {
        #[cfg(test)]
        CREDENTIAL_WALKS.with(|walks| walks.set(walks.get() + 1));
        let mut found = Vec::new();
        if let Some(SExpression::String(head)) = list.first() {
            let literal_at = |index: usize| match list.get(index) {
                Some(SExpression::String(text)) => Some(text.as_str()),
                _ => None,
            };
            let entry = orbital_core_base::secrets::CREDENTIAL_OPERATORS
                .iter()
                .find(|entry| entry.operator == head && entry.applies(literal_at));
            if let Some(entry) = entry {
                found.extend(list.get(entry.operand).cloned());
            }
        
        }
        for item in list.iter() {
            if let SExpression::Array(child) = item {
                found.extend(self.credential_operands(child));
            }
        }
        found
    }

    /// The owner the running step's trait states by its `stepOwner` knob (EXEC-OWNER-1); a tick's step states only `program`.
    fn step_declared_owner(&self) -> Option<orbital_core_base::schema::types::StepOwner> {
        let tick = self.step_is_tick();
        let program = self.program();
        let declared = self.scratch().step_site.read().as_ref().and_then(|(trait_name, _)| program.trait_definitions.get(trait_name).and_then(|def| def.declared_step_owner()));
        declared.filter(|owner| !tick || *owner == orbital_core_base::schema::types::StepOwner::Program)
    }

    /// Whether the running step holds program authority ([`crate::kernel::viewer_scope::step_authority_of`]).
    /// Authority only; never a choice of placement.
    pub(crate) fn step_holds_authority(&self) -> bool {
        self.authority_or(self.program_step())
    }

    fn authority_or(&self, recorded: bool) -> bool {
        let declared = self.step_declared_owner();
        let scratch = self.scratch();
        let site = scratch.step_site.read();
        self.step_authority(site.as_ref().map(|(trait_name, _)| trait_name.as_str()), declared, recorded)
    }

    /// Whether the running step's trait runs in the client (`[client]`): the step the read gate refuses an `@read server` entity (`entity_access::read_gate`).
    fn step_runs_in_client(&self) -> bool {
        let scratch = self.scratch();
        let site = scratch.step_site.read();
        let Some((trait_name, _)) = &*site else {
            return false;
        };
        self.kernel().trait_dispatch_mode(trait_name) == Some(DispatchMode::HybridClientOnly)
    }

    /// A fetch that carries `entityName:` becomes a fetch of the entity the expression names at this step; the name must
    /// be a declared entity, else the fetch fails with the reason and reads nothing (EXEC-FETCH-7). Any other effect
    /// passes through. Policies, row predicates and limits then apply to the resolved entity as to a static one.
    fn resolve_fetch_entity(&self, effect: Arc<Effect>, ctx: &BindingContext) -> Result<Arc<Effect>, (Arc<Effect>, ArgError)> {
        let Effect::Fetch { entity_name: Some(name), .. } = &*effect else {
            return Ok(effect);
        };
        let declared = |entity: &str| self.program().entity_definitions.contains_key(entity);
        let resolved = match fetch_entity_named(name, ctx, declared) {
            Ok(resolved) => resolved,
            Err(error) => return Err((effect, error)),
        };
        let mut effect = effect;
        if let Effect::Fetch { entity_type, entity_name, .. } = Arc::make_mut(&mut effect) {
            *entity_type = resolved;
            *entity_name = None;
        }
        Ok(effect)
    }

    /// The effect a leaf expression parses to, parsed once per call list the program holds.
    pub(super) fn parsed_leaf_effect(&self, expr: &SExpression) -> Result<Option<Arc<Effect>>, orbital_core_base::language_data::LanguageDataError> {
        let SExpression::Array(list) = expr else {
            return Ok(orbital_core_base::effect_types::parse_effect(expr)?.map(Arc::new));
        };
        self.kernel().step_memo().try_effect_of(list, || Ok(orbital_core_base::effect_types::parse_effect(expr)?.map(Arc::new)))
    }

    /// Execute a single leaf effect (`set`/`render-ui`/`emit`/`fetch`/…) via the
    /// canonical effect handler, capturing Set-effect data.
    pub(super) fn exec_leaf_effect(
        &self,
        effect_expr: &SExpression,
        ctx: &BindingContext,
        evaluator: &Evaluator,
        effect_results: &mut Vec<EffectResult>,
        entity_data: &mut PendingSets,
    ) -> Result<(), orbital_core_base::language_data::LanguageDataError> {
        let mirrored = entity_data.apply(ctx);
        let ctx: &BindingContext = &mirrored;
        let Some(effect) = self.parsed_leaf_effect(effect_expr)? else {
            if matches!(effect_expr, SExpression::Null) {
                return Ok(());
            }
            let name = effect_expr
                .as_array()
                .and_then(|items| items.first())
                .and_then(SExpression::as_str)
                .unwrap_or("<not a call>")
                .to_string();
            let message = format!("effect '{name}' is malformed and cannot be run");
            tracing::error!(site = %self.effect_site(), effect = %name, "kernel: {message}");
            effect_results.push(EffectResult::failed(
                Effect::Custom { name, args: Vec::new(), key: None, emit: None },
                &message,
            ));
            return Ok(());
        };
        let effect = match self.resolve_fetch_entity(effect, ctx) {
            Ok(effect) => effect,
            Err((effect, refused)) => {
                let effect: &Effect = &effect;
                tracing::error!(site = %self.effect_site(), effect = "fetch", error = %refused, "kernel: fetch entityName refused");
                let failed = refused.into_result(effect.clone());
                match effect {
                    Effect::Fetch { emit: Some(routes), key, .. } if !routes.is_empty() => {
                        match key.as_ref().map(|k| resolve_call_key(k, ctx)).transpose() {
                            Ok(key) => {
                                let failed = failed.with_declared_routes(routes);
                                let completion = fetch_completion_emit(routes, &failed, key.as_ref().and_then(Value::as_str));
                                push_with_completion(effect_results, failed, completion);
                            }
                            Err(fault) => {
                                tracing::error!(site = %self.effect_site(), effect = "fetch", error = %fault, "kernel: effect arguments failed to evaluate");
                                push_eval_failure(effect, fault, ctx, effect_results);
                            }
                        }
                    }
                    _ => effect_results.push(failed),
                }
                return Ok(());
            }
        };
        let effect: &Effect = &effect;
        match effect {
            Effect::Set { path, value } => {
                let source = effect_expr.arguments().and_then(|args| args.get(1));
                let Some(evaluated_value) =
                    set_value(SetValue { effect, path, value, source, ctx, evaluator }, effect_results, || self.effect_site())
                else {
                    return Ok(());
                };
                let field_path = path.strip_prefix("@entity.").unwrap_or(path);
                let (field_name, evaluated_value) = match field_path.split_once('.') {
                    None => (field_path, evaluated_value),
                    Some((top, rest)) => {
                        let parent = mirrored.entity.get_path_owned(top).unwrap_or(Value::Null);
                        match write_nested(parent, rest, evaluated_value) {
                            Ok(updated) => (top, updated),
                            Err(why) => {
                                let refusal = format!("set {path}: {why}");
                                tracing::error!(site = %self.effect_site(), path = %path, error = %refusal, "kernel: set refused");
                                effect_results.push(EffectResult::failed(effect.clone(), &refusal));
                                return Ok(());
                            }
                        }
                    }
                };
                if evaluated_value.is_null() {
                    if let Some(refusal) = self.null_refused_by(field_name) {
                        tracing::error!(site = %self.effect_site(), path = %path, error = %refusal, "kernel: set refused");
                        self.kernel().refusals.note(crate::kernel::refusals::RefusalKind::NullField);
                        effect_results.push(EffectResult::failed(effect.clone(), &refusal));
                        return Ok(());
                    }
                }
                drop(mirrored);
                let field = if field_name.len() == path.len() { path.clone() } else { orbital_core_base::value::Shared::new(field_name.to_string()) };
                entity_data.insert(field, evaluated_value.clone());
                effect_results.push(EffectResult::executed(Effect::Set {
                    path: path.clone(),
                    value: evaluated_value,
                }));
            }
            Effect::Fetch { emit, key, .. } => {
                let key = match key.as_ref().map(|k| resolve_call_key(k, ctx)).transpose() {
                    Ok(key) => key,
                    Err(fault) => {
                        tracing::error!(site = %self.effect_site(), effect = "fetch", error = %fault, "kernel: effect arguments failed to evaluate");
                        push_eval_failure(effect, fault, ctx, effect_results);
                        return Ok(());
                    }
                };
                let result = self.kernel().effect_executor.execute(effect, ctx);
                match emit.as_ref().filter(|routes| !routes.is_empty()) {
                    Some(routes) => {
                        let result = result.with_declared_routes(routes);
                        let completion = fetch_completion_emit(routes, &result, key.as_ref().and_then(Value::as_str));
                        push_with_completion(effect_results, result, completion);
                    }
                    None => effect_results.push(result),
                }
            }
            Effect::Persist {
                emit: Some(routes), ..
            }
            | Effect::PersistBatch {
                emit: Some(routes), ..
            } if !routes.is_empty() => {
                let result = self
                    .kernel().effect_executor
                    .execute(effect, ctx)
                    .with_declared_routes(routes);
                let completion = persist_completion_emit(routes, effect, &result, ctx);
                push_with_completion(effect_results, result, completion);
            }
            Effect::CallService { emit, .. } => {
                self.exec_call_service(effect, emit, ctx, effect_results)
            }
            // A browser kernel's `kv/` store is its host's (IndexedDB), asked as a host-ask once the asking orbital's
            // grant covers it; a server kernel's is the native kv answerer, which checks the same grant.
            Effect::Os { op: kv_op @ (orbital_core_base::os::OsOp::KvGet | orbital_core_base::os::OsOp::KvPut | orbital_core_base::os::OsOp::KvDelete | orbital_core_base::os::OsOp::KvScan | orbital_core_base::os::OsOp::KvBatch), emit, .. }
                if self.kernel().effect_executor.environment().is_client() =>
            {
                use orbital_core_base::os_grants::{KvMode, OsRequirement};
                if let Some(resolved) = resolved_or_failed(effect, ctx, effect_results, || self.effect_site()) {
                    let (orbital, _) = self.caller_position();
                    let store = match &resolved {
                        Effect::Os { args, .. } => args.first().and_then(Value::as_str).unwrap_or_default().to_string(),
                        _ => String::new(),
                    };
                    let mode = if matches!(kv_op, orbital_core_base::os::OsOp::KvGet | orbital_core_base::os::OsOp::KvScan) { KvMode::Read } else { KvMode::Write };
                    if self.kernel().os_grants_of(orbital.as_deref()).allows(&OsRequirement::Kv { store: store.clone(), mode }) {
                        effect_results.push(EffectResult::host_asked(resolved));
                    } else {
                        let denied = format!("no kv grant covers {} on store {store:?}", mode.name());
                        self.exec_call(effect, emit.as_ref(), ctx, effect_results, CallShape::OS, |e, _| EffectResult::failed(e.clone(), &denied));
                    }
                }
            }
            // A browser kernel's fetch is its host's, asked as a host-ask as `kv/` is, once the kernel's own egress policy
            // admits the url. The host answers a host ask once, so a streamed fetch (read with `os/recv`) is refused here.
            Effect::Os { op: orbital_core_base::os::OsOp::Fetch, emit, .. } if self.kernel().effect_executor.environment().is_client() => {
                if let Some(resolved) = resolved_or_failed(effect, ctx, effect_results, || self.effect_site()) {
                    let (orbital, _) = self.caller_position();
                    let args = match &resolved {
                        Effect::Os { args, .. } => args.clone(),
                        _ => Vec::new(),
                    };
                    let streamed = args.get(2).and_then(|request| request.get_path("stream")).is_some_and(|s| matches!(*s, Value::Bool(true)));
                    let refusal = if streamed {
                        Some("os/fetch: a browser kernel's host answers a fetch once, so a streamed fetch read with os/recv is not available here".to_string())
                    } else {
                        self.kernel().fetch_refusal(orbital_core_base::os::OsOp::Fetch, &args, orbital.as_deref())
                            .map(|error| error.message)
                    };
                    match refusal {
                        None => effect_results.push(EffectResult::host_asked(resolved)),
                        Some(message) => self.exec_call(effect, emit.as_ref(), ctx, effect_results, CallShape::OS, |e, _| EffectResult::failed(e.clone(), &message)),
                    }
                }
            }
            Effect::Os { emit, .. } => self.exec_call(
                effect,
                emit.as_ref(),
                ctx,
                effect_results,
                CallShape::OS,
                |e, _| self.run_os(e, ctx),
            ),
            Effect::BrowserPrompt { emit, .. } | Effect::BrowserEmbed { emit, .. } => self
                .exec_call(
                    effect,
                    emit.as_ref(),
                    ctx,
                    effect_results,
                    CallShape::BROWSER,
                    |e, key| self.run_on_device_model(e, key),
                ),
            Effect::BrowserTab { emit, .. } => self.exec_call(
                effect,
                emit.as_ref(),
                ctx,
                effect_results,
                CallShape::BROWSER,
                |e, _| self.run_browser_tab(e),
            ),
            Effect::AccessCheck { emit, .. } => self.exec_call(
                effect,
                emit.as_ref(),
                ctx,
                effect_results,
                CallShape::HOST,
                |e, _| self.kernel().run_access_check(e, ctx),
            ),
            // A browser kernel's page is its host's: the facts are asked as a host-ask once the kernel has checked their names.
            Effect::BrowserPageFacts { emit, .. } if self.kernel().effect_executor.environment().is_client() => {
                if let Some(resolved) = resolved_or_failed(effect, ctx, effect_results, || self.effect_site()) {
                    let checked = match &resolved {
                        Effect::BrowserPageFacts { fields, .. } => super::effect_bindings::page_fact_fields(fields).map(|_| ()),
                        _ => Ok(()),
                    };
                    match checked {
                        Ok(()) => effect_results.push(EffectResult::host_asked(resolved)),
                        Err(message) => self.exec_call(effect, emit.as_ref(), ctx, effect_results, CallShape::PAGE_FACTS, |e, _| EffectResult::failed(e.clone(), &message)),
                    }
                }
            }
            Effect::BrowserPageFacts { emit, .. } => self.exec_call(
                effect,
                emit.as_ref(),
                ctx,
                effect_results,
                CallShape::PAGE_FACTS,
                |e, _| self.run_page_facts(e),
            ),
            Effect::Custom { name, .. } if orbital_core_base::viewer::is_identity_effect(name) => {
                self.exec_identity(effect, ctx, effect_results)
            }
            Effect::Custom { name, .. } if orbital_core_base::viewer::is_theme_effect(name) => {
                self.exec_theme(effect, ctx, effect_results)
            }
            Effect::Custom { name, .. } if orbital_core_base::viewer::is_locale_effect(name) => {
                self.exec_locale(effect, ctx, effect_results)
            }
            Effect::Custom { name, emit, .. }
                if orbital_core_base::agent_ports::is_agent_port_operator(name) =>
            {
                self.exec_agent_port(effect, emit, ctx, effect_results)
            }
            Effect::Custom { name, emit, .. } if name == "program/tick" => {
                self.exec_agent_port(effect, emit, ctx, effect_results)
            }
            Effect::Custom {
                emit: Some(op_emit),
                ..
            } if !op_emit.is_empty() || op_emit.on_message.is_some() => {
                self.exec_substrate_op(effect, op_emit, ctx, effect_results)
            }
            Effect::Custom { .. } => {
                let Some(resolved) = resolved_custom_or_failed(effect, ctx, effect_results) else {
                    return Ok(());
                };
                effect_results.push(self.execute_gated(&resolved, ctx));
            }
            Effect::RandomBytes { emit, .. }
            | Effect::CredentialStatus { emit, .. }
            | Effect::CredentialForget { emit, .. }
            | Effect::CredentialConnect { emit, .. }
            | Effect::CredentialAdmin { emit, .. } => self.exec_call(
                effect,
                emit.as_ref(),
                ctx,
                effect_results,
                CallShape::HOST,
                |e, _| self.run_host_effect(e, ctx),
            ),
            // An emit resolves now, against this leaf's scope (`let` locals, earlier sets), as JS does at emit time.
            Effect::CancelCall { .. } | Effect::Emit { .. } | Effect::Log { .. } => {
                if let Some(resolved) = resolved_or_failed(effect, ctx, effect_results, || self.effect_site()) {
                    let result = self.kernel().effect_executor.execute(&resolved, ctx);
                    if let (Effect::CancelCall { key }, EffectOutcome::Executed) = (&resolved, &result.outcome) {
                        let keys: Vec<&str> = match key {
                            Value::Array(named) => named.as_boxed().unwrap_or(&[]).iter().filter_map(|k| k.as_str()).collect(),
                            single => single.as_str().into_iter().collect(),
                        };
                        #[cfg(feature = "wire-drivers")]
                        self.cancel_socket_ops(&keys);
                        let site = self.scratch().step_site.read().clone();
                        if let Some((trait_name, _)) = site {
                            let row = self.scratch().step_frame.read().clone().unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
                            for key in &keys {
                                self.cancel_asks_of_row_key(&trait_name, &row, &self.step_io().host_key(key));
                            }
                        }
                    }
                    effect_results.push(result);
                }
            }
            Effect::RenderUi { .. } => {
                if let Some(scope) = ctx.local_scope() {
                    self.scratch().render_scopes.write().push((effect_results.len(), scope));
                    self.note_drawing_scope(effect_results.len());
                }
                effect_results.push(self.kernel().effect_executor.execute(effect, ctx));
            }
            Effect::Navigate { .. } => {
                let Some(shown) = self.sent_to_viewer(effect, ctx) else { return Ok(()) };
                if let Some(resolved) = resolved_or_failed(effect, &shown, effect_results, || self.effect_site()) {
                    effect_results.push(self.kernel().effect_executor.execute(&resolved, ctx));
                }
            }
            Effect::Despawn { .. } => {
                if let Some(resolved) = resolved_or_failed(effect, ctx, effect_results, || self.effect_site()) {
                    effect_results.push(self.kernel().effect_executor.execute(&resolved, ctx));
                }
            }
            _ => effect_results.push(self.kernel().effect_executor.execute(effect, ctx)),
        }
        Ok(())
    }

    /// A call-shaped effect: resolve it, run it (in place on the client role when its shape says so), settle its
    /// verdict, then deliver its completion.
    fn exec_call(
        &self,
        effect: &Effect,
        emit: Option<&FetchEmit>,
        ctx: &BindingContext,
        effect_results: &mut Vec<EffectResult>,
        shape: CallShape,
        run: impl FnOnce(&Effect, Option<&str>) -> EffectResult,
    ) {
        let Some(resolved) = resolved_or_failed(effect, ctx, effect_results, || self.effect_site()) else {
            return;
        };
        let key = resolved.call_key().map(str::to_string);
        let delegated = shape.client_executes
            && self.kernel().effect_executor.environment().is_client()
            && !(shape.runs_any_host_op_here && orbital_core_base::runs_on::runs_on_known(resolved.operator(), &self.program().operator_sites).unwrap_or(orbital_core_base::runs_on::RunsOn::Any) == orbital_core_base::runs_on::RunsOn::Any);
        let (mut result, verdict) =
            if delegated {
                (self.kernel().effect_executor.execute(&resolved, ctx), None)
            } else {
                let io = self.step_io();
                if shape.at_call_site {
                    io.set_call_site(self.call_site_of(emit));
                }
                let result = run(&resolved, key.as_deref());
                let verdict = shape.settles.and_then(|_| io.take_call_verdict());
                if shape.at_call_site {
                    io.set_call_site(None);
                }
                (result, verdict)
            };
        if verdict == Some(CallVerdict::Deferred) {
            self.note_deferred_ask(key.as_deref(), emit);
        }
        if verdict.is_some_and(|v| shape.settles.is_some_and(|settles| settles.contains(&v))) {
            result = EffectResult::executed(resolved);
        }
        let echoed = if shape.echoes_key {
            key.as_deref()
        } else {
            None
        };
        let completion = emit.and_then(|e| keyed_call_completion_emit(e, &result, verdict, echoed));
        push_with_completion(effect_results, result, completion);
    }

    /// `call-service`: a key already used in this step fails the call; otherwise it runs at its call site.
    fn exec_call_service(
        &self,
        effect: &Effect,
        emit: &Option<FetchEmit>,
        ctx: &BindingContext,
        effect_results: &mut Vec<EffectResult>,
    ) {
        let Some(resolved) = resolved_or_failed(effect, ctx, effect_results, || self.effect_site()) else {
            return;
        };
        let key = resolved.call_key().map(str::to_string);
        let reused = key.as_deref().is_some_and(|k| {
            effect_results.iter().any(|r| {
                matches!(&r.effect, Effect::CallService { key: Some(prev), .. } if prev.as_str() == Some(k))
            })
        });
        let (mut result, verdict) = if reused {
            let message = format!(
                "call-service key '{}' is already used by another call in this step",
                key.as_deref().unwrap_or_default()
            );
            (EffectResult::failed(resolved.clone(), &message), None)
        } else {
            let io = self.step_io();
            io.set_call_site(self.call_site_of(emit.as_ref()));
            let result = self.kernel().effect_executor.execute(&resolved, ctx);
            let verdict = io.take_call_verdict();
            io.set_call_site(None);
            (result, verdict)
        };
        if verdict == Some(CallVerdict::Deferred) {
            self.note_deferred_ask(key.as_deref(), emit.as_ref());
            // A keyless call gets no `deferred` hop: no event of its own would pair it.
            if let (Effect::CallService { service, .. }, Some(_), Some(_)) = (&resolved, &key, self.hop_clock()) {
                let stepping = self.scratch().step_site.read().as_ref().map(|(trait_name, _)| trait_name.clone());
                let trait_name = stepping.as_deref();
                let declared_by = DeclaredByRef { kind: DeclaredKind::CallKey, trait_name, ..Default::default() };
                self.hop(HopKind::Deferred, HopFacts { trait_name, name: Some(service), declared_by, ..Default::default() });
            }
        }
        if verdict == Some(CallVerdict::Cancelled) {
            result = EffectResult::executed(resolved);
        } else if let Effect::CallService { emit: routes, .. } = &mut result.effect {
            routes.clone_from(emit);
        }
        let completion = emit
            .as_ref()
            .and_then(|e| keyed_call_completion_emit(e, &result, verdict, key.as_deref()));
        push_with_completion(effect_results, result, completion);
    }

    /// An agent-port operator: a substrate call keyed by its evaluated key; a deferred call completes later.
    fn exec_agent_port(
        &self,
        effect: &Effect,
        emit: &Option<FetchEmit>,
        ctx: &BindingContext,
        effect_results: &mut Vec<EffectResult>,
    ) {
        if let Some(left) = self.browser_answered(effect) {
            effect_results.push(left);
            return;
        }
        let key = match effect {
            Effect::Custom { key: Some(key), .. } => match resolve_call_key(key, ctx) {
                Ok(key) => key.as_str().map(str::to_string),
                Err(fault) => {
                    tracing::error!(site = %self.effect_site(), effect = %effect.operator(), error = %fault, "kernel: effect arguments failed to evaluate");
                    push_eval_failure(effect, fault, ctx, effect_results);
                    return;
                }
            },
            _ => None,
        };
        let io = self.step_io();
        io.set_substrate_call(self.call_site_of(emit.as_ref()), key.clone());
        let kernel_answers = matches!(effect, Effect::Custom { name, args, .. }
            if orbital_core_base::runs_on::is_local_mounted_reflection(name, args)
                || orbital_core_base::runs_on::is_loaded_reflection(name, args)
                || orbital_core_base::runs_on::is_owners_reflection(name, args)
                || orbital_core_base::runs_on::is_local_guest(name, args));
        let mut result = if self.kernel().effect_executor.environment().is_client() && !kernel_answers {
            self.kernel().effect_executor.execute(effect, ctx)
        } else {
            self.run_agent_port(effect, ctx)
        };
        let verdict = io.take_call_verdict();
        io.set_call_site(None);
        if verdict == Some(CallVerdict::Deferred) {
            self.note_deferred_ask(key.as_deref(), emit.as_ref());
        }
        if let Effect::Custom { emit: routes, .. } = &mut result.effect {
            routes.clone_from(emit);
        }
        let completion = emit
            .as_ref()
            .filter(|_| verdict != Some(CallVerdict::Deferred))
            .and_then(|e| agent_ports::agent_port_completion_emit(e, &result, key.as_deref()));
        push_with_completion(effect_results, result, completion);
    }

    /// Run `effect` unless the program's egress refuses the url it leaves for.
    fn execute_gated(&self, effect: &Effect, ctx: &BindingContext) -> EffectResult {
        if let Some(refused) = self.leaving_url_refusal(effect).or_else(|| self.substrate_session_refusal(effect)) {
            return refused;
        }
        match self.behavior_file_read(effect) {
            Ok(None) => self.kernel().effect_executor.execute(effect, ctx),
            Ok(Some(placed)) => {
                let mut result = self.kernel().effect_executor.execute(&placed, ctx);
                result.effect = effect.clone();
                result
            }
            Err(refused) => *refused,
        }
    }

    /// Every call that reads the behaviors its value names passes their `fs` read grants here. A
    /// `behavior/describe|source|resolve` naming a file carries the absolute path that was judged as `judgedPath`,
    /// beside `behavior` as written, and the port reads that path; a caller's own `judgedPath` never passes. `None` for
    /// a call passed on as written. A server kernel judges, where it is read.
    fn behavior_file_read(&self, effect: &Effect) -> Result<Option<Effect>, Box<EffectResult>> {
        let Effect::Custom { name, args, .. } = effect else { return Ok(None) };
        let client = self.kernel().effect_executor.environment().is_client();
        match name.as_str() {
            "behavior/describe" | "behavior/source" | "behavior/resolve" => {
                let judged = if client { None } else { self.judged_behavior_path(effect, name, args)? };
                Ok(with_judged_path(effect, judged))
            }
            "program/compose" | "behavior/dependencies" if !client => {
                let programs = args.first().map(|value| value.as_boxed_list().unwrap_or(std::slice::from_ref(value))).unwrap_or_default();
                match programs.iter().flat_map(imported_specifiers).find(|specifier| !self.import_is_granted(specifier)) {
                    Some(specifier) => Err(ungranted_read(effect, name, &specifier)),
                    None => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    /// The file a behavior value names, judged against the `fs` read grants; `None` when it names no file.
    fn judged_behavior_path(&self, effect: &Effect, name: &str, args: &[Value]) -> Result<Option<String>, Box<EffectResult>> {
        use orbital_core_base::schema::behavior_value::{specifier_member, specifier_source, SpecifierSource};
        let Some(behavior) = args.first().and_then(|value| value.get_path("behavior")) else { return Ok(None) };
        let Some(specifier) = behavior.as_str() else { return Ok(None) };
        // The port appends `.orbitals.<orbital>`: a value that is not a member name would name another file.
        let orbital = args.first().and_then(|value| value.get_path("orbital")).and_then(|v| v.as_str().map(str::to_string));
        let names_a_member = orbital.is_none_or(|orbital| specifier_member(&format!("_.orbitals.{orbital}")).0 == "_");
        let granted = match specifier_source(specifier) {
            SpecifierSource::Installed => return Ok(None),
            SpecifierSource::File(path) if names_a_member => self.granted_behavior_file(path),
            SpecifierSource::File(_) | SpecifierSource::Scoped => None,
        };
        match granted {
            Some(file) => Ok(Some(file)),
            None => Err(ungranted_read(effect, name, specifier)),
        }
    }

    /// Whether the port may read the import `specifier` as written: it takes a relative one from the process folder, so
    /// a relative path is granted only where that is the folder the grant is judged from.
    fn import_is_granted(&self, specifier: &str) -> bool {
        use orbital_core_base::schema::behavior_value::{specifier_source, SpecifierSource};
        match specifier_source(specifier) {
            SpecifierSource::Installed => true,
            SpecifierSource::Scoped => false,
            SpecifierSource::File(path) => self.read_where_judged(path) && self.granted_behavior_file(path).is_some(),
        }
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32"), any(unix, windows)))]
    fn read_where_judged(&self, path: &str) -> bool {
        std::path::Path::new(path).is_absolute()
            || std::env::current_dir().is_ok_and(|cwd| self.kernel().os_anchors().start.as_ref() == Some(&cwd))
    }

    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"), any(unix, windows))))]
    fn read_where_judged(&self, _path: &str) -> bool {
        false
    }

    /// The absolute `.orb` the loader is handed for the file `named`, when the running orbital's `fs` read grants cover
    /// it and its `.lolo` source, as written and as their links resolve (as an `os/fs` read is judged).
    #[cfg(all(feature = "std", not(target_arch = "wasm32"), any(unix, windows)))]
    fn granted_behavior_file(&self, named: &str) -> Option<String> {
        use crate::os_host::fs::ops::{lexical, resolve};
        use orbital_core_base::os_grants::FsMode;
        let (orbital, _) = self.caller_position();
        let anchors = self.kernel().os_anchors();
        let (grants, _) = self.kernel().os_grants_of(orbital.as_deref()).resolve_anchors(&anchors);
        let named = std::path::Path::new(named);
        let placed = if named.is_absolute() { named.to_path_buf() } else { anchors.start.as_ref()?.join(named) };
        let normal = lexical(&placed)?;
        let orb = if normal.extension().is_some_and(|e| e == "orb") { normal } else { normal.with_extension("orb") };
        let covers = |path: &std::path::Path| grants.fs_allows_at(path, FsMode::Read, &anchors);
        for read in [orb.clone(), orb.with_extension("lolo")] {
            if !covers(&read) || !covers(&resolve(&read, true).ok()?) {
                return None;
            }
        }
        orb.into_os_string().into_string().ok()
    }

    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"), any(unix, windows))))]
    fn granted_behavior_file(&self, _named: &str) -> Option<String> {
        None
    }

    /// A substrate trace read, or a read for the `clientId` its options name: failed `denied` when this step may not.
    fn substrate_session_refusal(&self, effect: &Effect) -> Option<EffectResult> {
        let Effect::Custom { name, args, .. } = effect else { return None };
        let options = match name.as_str() {
            "program/resolve-rows" => args.get(1),
            "program/live" => args.first(),
            _ => return None,
        };
        let Some(Value::Object(options)) = options else { return None };
        let traced = name == "program/live" && options.get("kind").and_then(Value::as_str) == Some("trace");
        let named = options.get("clientId").and_then(Value::as_str);
        let failure = traced
            .then(|| self.may_read_traces_here(name).err())
            .flatten()
            .or_else(|| self.may_name_at_guest_door(name, named, super::session_grant::Act::Read).err())?;
        let mut refused = EffectResult::failed(effect.clone(), &failure.error);
        refused.return_value = Some(Value::array(failure.errors));
        Some(refused)
    }

    /// A `browser/beacon` whose url the program's egress does not admit: failed `denied` before any host hears it.
    fn leaving_url_refusal(&self, effect: &Effect) -> Option<EffectResult> {
        let Effect::Custom { name, args, .. } = effect else { return None };
        if name != "browser/beacon" {
            return None;
        }
        let (orbital, _) = self.caller_position();
        let refusal = self.kernel().egress_refusal(name, args.first(), orbital.as_deref())?;
        let failure = crate::agent_ports::guest_failure(refusal.kind, refusal.message);
        let mut refused = EffectResult::failed(effect.clone(), &failure.message);
        refused.return_value = Some(Value::array(failure.errors));
        Some(refused)
    }

    /// A routed substrate operator (`emit:` or `onMessage`): a substrate call; a deferred call completes later.
    fn exec_substrate_op(
        &self,
        effect: &Effect,
        op_emit: &FetchEmit,
        ctx: &BindingContext,
        effect_results: &mut Vec<EffectResult>,
    ) {
        let Some(resolved) = resolved_custom_or_failed(effect, ctx, effect_results) else {
            return;
        };
        if let Some(left) = self.browser_answered(&resolved) {
            effect_results.push(left);
            return;
        }
        let key = custom_key(&resolved);
        let io = self.step_io();
        io.set_substrate_call(self.call_site_of(Some(op_emit)), key.clone());
        let mut result = self.execute_gated(&resolved, ctx);
        let verdict = io.take_call_verdict();
        io.set_call_site(None);
        if verdict == Some(CallVerdict::Deferred) {
            self.note_deferred_ask(key.as_deref(), Some(op_emit));
        }
        if let Effect::Custom { emit: routes, .. } = &mut result.effect {
            *routes = Some(op_emit.clone());
        }
        let completion = (verdict != Some(CallVerdict::Deferred))
            .then(|| substrate_completion_emit(op_emit, &result, key.as_deref()))
            .flatten();
        push_with_completion(effect_results, result, completion);
    }

    /// A host replaying a step of a trait the browser runs (EXEC-ENDPOINT-3a) runs only the step's server work: the
    /// browser already answered the step's own page reflection (EXEC-DIST-15) and opened its trace of browser traits
    /// (EXEC-DIST-14), judged as the browser judges them, so the host leaves both to it.
    fn browser_answered(&self, effect: &Effect) -> Option<EffectResult> {
        let Effect::Custom { name, args, .. } = effect else { return None };
        if self.kernel().effect_executor.environment().is_client() {
            return None;
        }
        let reflection = orbital_core_base::runs_on::is_local_mounted_reflection(name, args)
            || orbital_core_base::runs_on::is_loaded_reflection(name, args);
        let browser_trace = orbital_core_base::runs_on::is_trace_subscription(name, args)
            && matches!(self.kernel().effect_executor.trace_site(args), Ok(orbital_core_base::runs_on::RunsOn::Client));
        if !reflection && !browser_trace {
            return None;
        }
        let (stepping, _) = self.scratch().step_site.read().clone()?;
        if !self.kernel().browser_run_traits().contains(&stepping) {
            return None;
        }
        Some(EffectResult::noop(
            effect.clone(),
            &format!("{name}: {stepping} runs in the browser, which answered this; the host runs only its server work (EXEC-ENDPOINT-3a)"),
        ))
    }

    /// Stamp each field-bearing node of a `render-ui` with its entity's field meta.
    pub(super) fn stamp_render_fields(&self, trait_name: &str, results: &mut [EffectResult]) {
        let registered = self.program();
        let linked = registered
            .trait_definitions
            .get(trait_name)
            .and_then(|def| def.linked_entity.as_deref())
            .unwrap_or(trait_name);
        let defs = &registered.entity_definitions;
        // A form whose fields a knob names reaches here as bare names the compiler's resolve-time stamp never saw.
        // Built on the first render of the step: a step that renders nothing reads no field meta.
        let mut stamps = None;
        for result in results {
            if let Effect::RenderUi { content, .. } = &mut result.effect {
                let stamps = stamps.get_or_insert_with(|| {
                    let slot = registered.facts.field_stamps.get(linked);
                    if let Some(kept) = slot.and_then(|slot| slot.get()) {
                        return Ok(kept.clone());
                    }
                    let built = defs
                        .get(linked)
                        .map(|entity| orbital_core_base::language::field_stamp::EntityFieldStamps::of(entity))
                        .transpose()?
                        .map(Arc::new);
                    Ok::<_, orbital_core_base::language::field_stamp::FieldStampError>(match slot {
                        Some(slot) => slot.get_or_init(|| built).clone(),
                        None => built,
                    })
                });
                match stamps {
                    Ok(stamps) => {
                        if let Some(stamps) = stamps {
                            stamps.stamp_tree(content);
                        }
                        orbital_core_base::language::pattern_props::strip_null_optional_props(content);
                    }
                    Err(error) => {
                        tracing::error!(site = %self.effect_site(), effect = "render-ui", error = %error, "kernel: field meta could not be read");
                        let message = error.to_string();
                        *result = EffectResult::failed(result.effect.clone(), &message);
                    }
                }
            }
        }
    }

    /// The call site of a `call-service` made by the step in flight.
    pub(super) fn call_site_of(&self, emit: Option<&FetchEmit>) -> Option<CallSite> {
        let (trait_name, follow_on) = self.scratch().step_site.read().clone()?;
        let entity_id = self
            .scratch()
            .step_frame
            .read()
            .clone()
            .unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
        let orbital = self.kernel().emit_source(&trait_name).orbital;
        let routes = emit.map_or_else(CallRoutes::default, |e| CallRoutes {
            success: e.success.clone(),
            failure: e.failure.clone(),
            cancelled: e.cancelled.clone(),
            on_message: e.on_message.clone(),
        });
        Some(CallSite {
            orbital,
            trait_name,
            follow_on,
            entity_id,
            emit: routes,
        })
    }

    /// The seed an unseeded `prob/*` stream of this dispatch takes: one journaled `Random` ask, made on first use, so a
    /// replay from the journal draws the same values and two dispatches draw different ones. It asks through the
    /// port as the step in flight sees it, so the draw is journaled in that step.
    pub(super) fn prob_entropy(&self) -> EntropySource {
        dispatch_scope::entropy_from(self.step_io())
    }

    /// The boundary a cryptographic operator that draws entropy runs through: the entropy is fresh and never journaled,
    /// the journal records the operator's output, and a replay returns it without running the operator.
    pub(super) fn sealed_outputs(&self) -> SealedOutputs {
        dispatch_scope::sealed_from(self.step_io())
    }
}

/// `let` / `do` / `if` / `when`: control flow whose body effects are traced under it.
/// The behaviors a program value has the port load: its `uses` and its orbital values' `behavior`, its own and each
/// orbital's.
fn imported_specifiers(program: &Value) -> Vec<String> {
    fn of(node: &Value, found: &mut Vec<String>) {
        found.extend(node.get_path("behavior").and_then(|v| v.as_str().map(str::to_string)));
        if let Some(uses) = node.get_path("uses") {
            let froms = uses.as_boxed_list().into_iter().flatten().filter_map(|u| u.get_path("from"));
            found.extend(froms.filter_map(|v| v.as_str().map(str::to_string)));
        }
    }
    let mut found = Vec::new();
    of(program, &mut found);
    if let Some(orbitals) = program.get_path("orbitals") {
        for orbital in orbitals.as_boxed_list().into_iter().flatten() {
            of(orbital, &mut found);
        }
    }
    found
}

/// `effect` with its value's `judgedPath` set to `judged` and any other removed; `None` when that changes nothing.
fn with_judged_path(effect: &Effect, judged: Option<String>) -> Option<Effect> {
    let Effect::Custom { name, args, key, emit } = effect else { return None };
    let fields = args.first().and_then(Value::as_object)?;
    if judged.is_none() && !fields.iter().any(|(k, _)| k.as_str() == "judgedPath") {
        return None;
    }
    let value = Value::object(orbital_core_base::value::ValueMap::from_iter(
        fields
            .iter()
            .filter(|(k, _)| k.as_str() != "judgedPath")
            .map(|(k, v)| (k.clone(), v.clone()))
            .chain(judged.map(|path| ("judgedPath".into(), Value::String(path.into())))),
    ));
    let mut args = args.clone();
    args[0] = value;
    Some(Effect::Custom { name: name.clone(), args, key: key.clone(), emit: emit.clone() })
}

fn ungranted_read(effect: &Effect, name: &str, specifier: &str) -> Box<EffectResult> {
    let failure = crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Denied, format!("{name}: no fs read grant covers {specifier:?}"));
    let mut refused = EffectResult::failed(effect.clone(), &failure.message);
    refused.return_value = Some(Value::array(failure.errors));
    Box::new(refused)
}

fn is_compound(expr: &SExpression) -> bool {
    matches!(expr, SExpression::Array(items)
        if matches!(items.first(), Some(SExpression::String(head)) if matches!(head.as_str(), "let" | "do" | "if" | "when")))
}

#[cfg(test)]
thread_local! { pub(super) static BUILT_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn skipped_run(effect: &SExpression) -> EffectRun {
    #[cfg(test)]
    BUILT_RUNS.with(|n| n.set(n.get() + 1));
    EffectRun {
        cost: None,
        effect: effect.clone(),
        status: EffectRunStatus::Skipped,
        error: None,
        code: None,
        routed: false,
        nested: is_compound(effect).then(Vec::new),
    }
}

/// How one authored effect ran, from the results it produced. A compound ran when its body produced any result
/// (EXEC-STEP-2: effects run in written order); it is skipped only when no branch ran.
fn effect_run(effect: &SExpression, ran: &[EffectResult], nested: Option<Vec<EffectRun>>) -> EffectRun {
    #[cfg(test)]
    BUILT_RUNS.with(|n| n.set(n.get() + 1));
    let failed = ran.iter().find(|r| r.is_failed());
    let status = if failed.is_some() {
        EffectRunStatus::Failed
    } else if nested.is_some() {
        if ran.is_empty() { EffectRunStatus::Skipped } else { EffectRunStatus::Executed }
    } else if ran.iter().any(|r| r.is_executed() || r.is_delegated() || r.is_host_asked() || (r.is_noop() && matches!(r.effect, Effect::Emit { .. }))) {
        EffectRunStatus::Executed
    } else {
        EffectRunStatus::Skipped
    };
    EffectRun {
        cost: None,
        effect: effect.clone(),
        status,
        error: failed.and_then(|r| r.error.clone()),
        code: failed.and_then(|r| r.code),
        routed: failed.is_some_and(|r| r.has_routed_failure()),
        nested,
    }
}

/// How a call-shaped effect runs around its runner.
#[derive(Clone, Copy)]
struct CallShape {
    /// The client role hands the effect to its executor (which delegates a server-site one to the leg) instead of
    /// running it.
    client_executes: bool,
    /// Even in the client role, a call whose operator runs on any host runs here (EXEC-METAL-1, EXEC-GPU-1).
    runs_any_host_op_here: bool,
    /// The call records its call site while it runs.
    at_call_site: bool,
    /// When set, the call's verdict is read, and these verdicts leave the effect executed with no answer.
    settles: Option<&'static [CallVerdict]>,
    /// The completion echoes the call's key.
    echoes_key: bool,
}

impl CallShape {
    const OS: CallShape = CallShape {
        client_executes: true,
        runs_any_host_op_here: true,
        at_call_site: true,
        settles: Some(&[CallVerdict::Cancelled]),
        echoes_key: true,
    };
    const BROWSER: CallShape = CallShape {
        client_executes: false,
        runs_any_host_op_here: false,
        at_call_site: false,
        settles: Some(&[CallVerdict::Cancelled]),
        echoes_key: true,
    };
    const HOST: CallShape = CallShape {
        client_executes: true,
        runs_any_host_op_here: false,
        at_call_site: false,
        settles: None,
        echoes_key: false,
    };
    const PAGE_FACTS: CallShape = CallShape {
        client_executes: false,
        runs_any_host_op_here: false,
        at_call_site: false,
        settles: None,
        echoes_key: false,
    };
}

/// The trait (and its orbital) whose step is running an effect, as a failure log line names it.
pub(super) struct EffectSite {
    pub trait_name: Option<String>,
    pub orbital: Option<String>,
}

impl std::fmt::Display for EffectSite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.trait_name, &self.orbital) {
            (Some(t), Some(o)) => write!(f, "trait {t} in orbital {o}"),
            (Some(t), None) => write!(f, "trait {t}"),
            (None, _) => f.write_str("no trait step in flight"),
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// The refusal of a null written to `field` of the step's own entity when that field declares no null (`T?`),
    /// EXEC-STEP-3: validate refuses every unguarded write that can carry one, so a validated program never reaches it.
    fn null_refused_by(&self, field: &str) -> Option<String> {
        let (trait_name, _) = self.scratch().step_site.read().clone()?;
        let entity = self.kernel().linked_entity_of(&trait_name).unwrap_or(trait_name);
        let definitions = self.program().entity_definitions.clone();
        let declared = definitions
            .get(&entity)?
            .fields
            .iter()
            .find(|f| f.name.as_deref() == Some(field))?;
        (declared.nullable != Some(true)).then(|| format!("set @entity.{field}: null written into `{field}` of {entity}, which declares no null (`T?`)"))
    }

    pub(super) fn effect_site(&self) -> EffectSite {
        let trait_name = self.scratch().step_site.read().clone().map(|(t, _)| t);
        let orbital = trait_name.as_deref().and_then(|t| self.kernel().emit_source(t).orbital);
        EffectSite { trait_name, orbital }
    }
}

/// An `if`/`when` condition: a boolean, or the form fails the step (a non-boolean is never read as false).
fn condition_holds(
    form: &SExpression,
    cond: &SExpression,
    ctx: &BindingContext,
    evaluator: &Evaluator,
    effect_results: &mut Vec<EffectResult>,
    site: impl FnOnce() -> EffectSite,
) -> Result<Option<bool>, orbital_core_base::language_data::LanguageDataError> {
    match evaluator.evaluate(cond, ctx).map_err(|err| err.to_string()).and_then(|v| v.boolean().map_err(|err| err.to_string())) {
        Ok(holds) => Ok(Some(holds)),
        Err(message) => {
            tracing::error!(site = %site(), error = %message, "kernel: effect condition is not a boolean");
            if let Some(effect) = orbital_core_base::effect_types::parse_effect(form)? {
                effect_results.push(EffectResult::failed(effect, &message));
            }
            Ok(None)
        }
    }
}

/// The `set` effect being stored and what evaluates it.
pub(super) struct SetValue<'a> {
    pub(super) effect: &'a Effect,
    pub(super) path: &'a str,
    pub(super) value: &'a Value,
    pub(super) source: Option<&'a SExpression>,
    pub(super) ctx: &'a BindingContext,
    pub(super) evaluator: &'a Evaluator,
}

/// The value a `set` stores: a list or map literal is evaluated, a whole binding resolves (to null when it resolves to
/// nothing; its text is never stored), and a value that fails to evaluate fails the effect.
pub(super) fn set_value(set: SetValue<'_>, effect_results: &mut Vec<EffectResult>, site: impl FnOnce() -> EffectSite) -> Option<Value> {
    let SetValue { effect, path, value, source, ctx, evaluator } = set;
    if value.as_list().is_some() || value.as_object().is_some() {
        // The effect's own expression when the caller has it: turning the parsed value back into an expression cost
        // a layout event more than evaluating it.
        let evaluated = match source {
            Some(expr) => evaluator.evaluate(expr, ctx),
            None => value_to_sexpr(value).map_err(Into::into).and_then(|expr| evaluator.evaluate(&expr, ctx)),
        };
        match evaluated {
            Ok(v) => Some(v),
            Err(err) => {
                tracing::error!(site = %site(), path = %path, error = %err, "kernel: set value failed to evaluate");
                effect_results.push(EffectResult::failed(effect.clone(), &err.to_string()));
                None
            }
        }
    } else if let Some(s) = value.as_str() {
        if BindingContext::binding_token_end(s, 0) == Some(s.len()) {
            Some(ctx.resolve_binding(s).unwrap_or(Value::Null))
        } else if s.starts_with('@') {
            Some(ctx.resolve_value(value).into_owned())
        } else {
            Some(value.clone())
        }
    } else {
        Some(value.clone())
    }
}

/// An effect whose own operands do not evaluate fails as any failed effect does: its declared failure route fires.
pub(super) fn push_eval_failure(effect: &Effect, fault: EvalError, ctx: &BindingContext, effect_results: &mut Vec<EffectResult>) {
    let failed = EffectResult::unevaluated(effect.clone(), &OrbitalError::Eval(fault).to_string());
    let completion = effect.emit_routes().and_then(|routes| {
        let declared = match effect {
            Effect::Fetch { key, .. }
            | Effect::CallService { key, .. }
            | Effect::RandomBytes { key, .. }
            | Effect::Os { key, .. }
            | Effect::BrowserPageFacts { key, .. }
            | Effect::BrowserPrompt { key, .. }
            | Effect::BrowserEmbed { key, .. }
            | Effect::BrowserTab { key, .. }
            | Effect::Custom { key, .. } => key.as_ref(),
            _ => None,
        };
        // A key that does not resolve to text has nothing to echo; the failure above still reaches the route.
        let key = declared.and_then(|key| match resolve_call_key(key, ctx) {
            Ok(text) => text.as_str().map(str::to_string),
            Err(_) => None,
        });
        match effect {
            Effect::Fetch { .. } => fetch_completion_emit(routes, &failed, key.as_deref()),
            Effect::Custom { .. } => substrate_completion_emit(routes, &failed, key.as_deref()),
            _ => keyed_call_completion_emit(routes, &failed, None, key.as_deref()),
        }
    });
    push_with_completion(effect_results, failed, completion);
}

pub(super) fn push_with_completion(
    effect_results: &mut Vec<EffectResult>,
    result: EffectResult,
    completion: Option<EffectResult>,
) {
    effect_results.push(result);
    effect_results.extend(completion.map(EffectResult::as_completion));
}

/// The events that end a keyed ask declared with `emit`: success, failure and cancelled routes.
pub(super) fn routes_of(emit: &FetchEmit) -> Vec<String> {
    [&emit.success, &emit.failure, &emit.cancelled].into_iter().flatten().cloned().collect()
}

/// The bytes one effect peaks at, logged as it ends where the binary counts allocations (P-049).
struct EffectPeak(Option<(orbital_core_base::alloc_meter::PeakWindow, String, String)>);

impl EffectPeak {
    fn open(effect: &orbital_core_base::schema::sexpr::SExpression, trait_name: impl FnOnce() -> String) -> Self {
        let read = orbital_core_base::alloc_meter::metering() && tracing::enabled!(target: "almadar:runtime:mem", tracing::Level::DEBUG);
        Self(read.then(|| {
            (orbital_core_base::alloc_meter::PeakWindow::open(), effect.operator().unwrap_or_default().to_string(), trait_name())
        }))
    }
}

impl Drop for EffectPeak {
    fn drop(&mut self) {
        if let Some((window, op, trait_name)) = self.0.take() {
            if let Some(peak_bytes) = window.close() {
                tracing::debug!(target: "almadar:runtime:mem", trait_name = %trait_name, op = %op, peak_bytes, "effect peak");
            }
        }
    }
}

#[cfg(test)]
mod nested_run_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    #[test]
    fn a_kept_step_records_each_compound_body_under_it_and_an_unkept_step_records_none() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let turn = kernel.program_turn();
        let effect = orbital_core_base::json_value::from_json_value(&serde_json::json!(["do", ["if", true, ["set", "@entity.n", 1]], ["when", false, ["set", "@entity.n", 2]]])).expect("an effect");
        let effects = [effect];
        let (_, _, runs, _, _) = turn.run_step_effects(&effects, &BindingContext::new(), None, RunTrace::Kept).expect("runs");
        let body = runs[0].nested.as_ref().expect("a compound");
        assert_eq!(body.len(), 2);
        assert_eq!(body[0].nested.as_ref().map(Vec::len), Some(1));
        assert_eq!(body[1].nested.as_ref().map(Vec::len), Some(0));
        let before = BUILT_RUNS.with(std::cell::Cell::get);
        let (results, _, unkept, _, _) = turn.run_step_effects(&effects, &BindingContext::new(), None, RunTrace::Dropped).expect("runs");
        assert_eq!(BUILT_RUNS.with(std::cell::Cell::get), before);
        assert!(unkept.is_empty());
        assert_eq!(results.len(), 1, "control: the unkept step still runs the set");
    }
}

#[cfg(test)]
mod hop_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use core::num::NonZeroUsize;
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "Hops", "typeContractVersion": 1, "orbitals": [{
                "name": "Page",
                "entity": { "name": "View", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
                "traits": [{ "name": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }],
                    "transitions": [{ "from": "idle", "to": "saved", "event": "SAVE",
                        "effects": [["set", "@entity.text", "a"], ["emit", "DONE", {}]] }] } }] }] }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn save(kernel: &RuntimeKernel) {
        kernel.program_turn().dispatch("Note", None, "SAVE", orbital_core_base::json_value::from_json_value(&serde_json::json!({})).unwrap()).unwrap();
    }

    #[test]
    fn a_dispatch_writes_its_step_and_effect_hops_only_to_a_subscriber() {
        let unheard = kernel();
        save(&unheard);
        let late = unheard.hop_feed().subscribe(NonZeroUsize::new(16).unwrap(), Box::new(|| {}));
        assert!(late.take_all().is_none(), "a dispatch with no subscriber left a hop");

        let kernel = kernel();
        let subscription = kernel.hop_feed().subscribe(NonZeroUsize::new(16).unwrap(), Box::new(|| {}));
        save(&kernel);
        let mut hops = subscription.take_all().expect("hops").hops;
        hops.retain(|hop| matches!(hop.kind, HopKind::Step | HopKind::Effect));
        hops.sort_by_key(|hop| hop.t_in_ns);
        let named: Vec<_> = hops.iter().map(|hop| (hop.kind, hop.name.as_deref(), hop.effect, hop.outcome)).collect();
        assert_eq!(named, [
            (HopKind::Step, None, None, HopOutcome::Ok),
            (HopKind::Effect, Some("set"), Some(0), HopOutcome::Ok),
            (HopKind::Effect, Some("emit"), Some(1), HopOutcome::Ok),
        ]);
        assert_eq!((hops[0].from.as_deref(), hops[0].to.as_deref()), (Some("idle"), Some("saved")));
        assert!(hops.iter().all(|hop| hop.trait_name.as_deref() == Some("Note") && hop.event.as_deref() == Some("SAVE")));
        assert_eq!(hops[0].declared_by.kind, DeclaredKind::Transition);
        assert_eq!(hops[1].declared_by.kind, DeclaredKind::Effect);
    }
}

#[cfg(test)]
mod parsed_effect_cache_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn effect_list(n: usize) -> SExpression {
        orbital_core_base::json_value::from_json_value(&serde_json::json!(["emit", "DONE", { "n": n }])).expect("an effect")
    }

    #[test]
    fn the_credential_walk_visits_each_nested_list_once_and_a_repeat_walks_none() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let turn = kernel.program_turn();
        let effect = orbital_core_base::json_value::from_json_value(&serde_json::json!(["if", true, ["do", ["set", "@entity.n", 1], ["set", "@entity.n", 2]]])).expect("an effect");
        let SExpression::Array(list) = &effect else { panic!("a call") };
        CREDENTIAL_WALKS.with(|walks| walks.set(0));
        assert!(turn.credential_operands(list).is_empty());
        assert_eq!(CREDENTIAL_WALKS.with(std::cell::Cell::get), 4, "if, do and the two sets are each walked once");
        assert!(turn.credential_operands(list).is_empty());
        assert_eq!(CREDENTIAL_WALKS.with(std::cell::Cell::get), 4, "a repeat reads the memo");
    }

    // G-CROSS-1219: an effect list built for one request and dropped after it is not kept alive by the parse cache
    // (it held a strong handle on every list, so a scheduler thread kept every per-request effect for the process).
    #[test]
    fn g_cross_1219_an_effect_list_built_per_request_is_not_kept_alive_by_the_parse_cache() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let turn = kernel.program_turn();
        let held = effect_list(0);
        assert!(turn.parsed_leaf_effect(&held).expect("parses").is_some());
        let mut dropped = Vec::new();
        for n in 1..500 {
            let transient = effect_list(n);
            assert!(turn.parsed_leaf_effect(&transient).expect("parses").is_some());
            if let SExpression::Array(items) = &transient {
                dropped.push(orbital_core_base::value::Shared::downgrade(items).expect("counted"));
            }
        }
        assert!(dropped.iter().all(|weak| weak.strong_count() == 0), "the cache kept a dropped effect list alive");
        let kept = kernel.program_memo.held_plans();
        assert!(kept <= 1 + orbital_core_base::value::BY_ALLOCATION_DEAD_SLACK + 1, "the cache holds {kept} entries");
        let SExpression::Array(items) = &held else { unreachable!() };
        assert!(kernel.program_memo.holds_plan(items), "control: a list still held stays cached");
    }

    #[test]
    fn a_list_parses_once_across_turns_of_one_kernel_and_again_after_a_new_epoch() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let list = effect_list(0);
        let first = kernel.program_turn().parsed_leaf_effect(&list).expect("parses").expect("an effect");
        let second = kernel.program_turn().parsed_leaf_effect(&list).expect("parses").expect("an effect");
        assert!(Arc::ptr_eq(&first, &second), "a second turn re-parsed the list");
        kernel.program_memo.forget_plans();
        let third = kernel.program_turn().parsed_leaf_effect(&list).expect("parses").expect("an effect");
        assert!(!Arc::ptr_eq(&first, &third), "control: a new epoch parses again");
    }
}

/// `value` written at the dotted `path` inside `parent`, every other member kept; a parent that is not an object, or a
/// middle segment that is not one, refuses.
pub(super) fn write_nested(parent: Value, path: &str, value: Value) -> Result<Value, String> {
    let Some(mut fields) = parent.as_object().cloned() else {
        return Err("the parent is not a record (null or missing), so there is nothing to write into".to_string());
    };
    let (head, rest) = match path.split_once('.') {
        Some((head, rest)) => (head, Some(rest)),
        None => (path, None),
    };
    let next = match rest {
        None => value,
        Some(rest) => {
            let inner = fields.get(head).cloned().unwrap_or(Value::Null);
            write_nested(inner, rest, value).map_err(|why| format!("`{head}`: {why}"))?
        }
    };
    fields.insert(orbital_core_base::value::Shared::new(head.to_string()), next);
    Ok(Value::object(fields))
}

#[cfg(test)]
mod call_key_fault_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn run(effect: serde_json::Value) -> Vec<EffectResult> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let turn = kernel.program_turn();
        let effects: [SExpression; 1] = [orbital_core_base::json_value::from_json_value(&effect).expect("an effect")];
        let (results, _, _, _, _) = turn.run_step_effects(&effects, &BindingContext::new(), None, RunTrace::Dropped).expect("runs");
        results
    }

    fn names_the_key(results: &[EffectResult]) -> bool {
        results.iter().any(|r| r.error.as_deref().is_some_and(|e| e.contains("call key must evaluate to a non-empty string")))
    }

    fn emits(results: &[EffectResult], name: &str) -> bool {
        results.iter().any(|r| matches!(&r.effect, Effect::Emit { event, .. } if event.as_str() == name))
    }

    fn describe_with_fs_grant(behavior: &str) -> Vec<EffectResult> {
        describe_started_in("/srv/start", behavior)
    }

    fn describe_started_in(start: &str, behavior: &str) -> Vec<EffectResult> {
        describe_on(start, behavior, crate::support::config())
    }

    #[derive(Default)]
    struct AskedBehaviors(std::sync::Mutex<Vec<String>>);

    impl crate::effects::SubstrateHandler for AskedBehaviors {
        fn run(&self, _op: &str, args: &[Value]) -> Result<Value, crate::effects::SubstrateFailure> {
            for field in ["behavior", "judgedPath"] {
                let asked = args.first().and_then(|v| v.get_path(field)).and_then(|b| b.as_str().map(str::to_string));
                self.0.lock().expect("asked").extend(asked);
            }
            Ok(Value::Null)
        }
    }

    fn describe_on(start: &str, behavior: &str, config: crate::kernel::KernelConfig) -> Vec<EffectResult> {
        reading_on(start, "behavior/describe", serde_json::json!({ "behavior": behavior }), config)
    }

    fn reading_on(start: &str, op: &str, value: serde_json::Value, config: crate::kernel::KernelConfig) -> Vec<EffectResult> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
        kernel.set_os_anchors(orbital_core_base::os_grants::OsAnchors { start: Some(start.into()), ..Default::default() });
        let schema = orbital_core_base::json_value::from_json_value::<orbital_core_base::schema::OrbitalSchema>(&serde_json::json!({
            "name": "p",
            "typeContractVersion": 1,
            "osGrants": { "fs": [{ "glob": "./mine/**", "modes": ["read"] }] },
            "orbitals": [{ "name": "O", "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "pages": [], "traits": [] }]
        }))
        .expect("a schema");
        kernel.register_schema(schema).expect("registers");
        let effect = orbital_core_base::json_value::from_json_value(&serde_json::json!([op, value, { "emit": { "success": "OK", "failure": "BAD" } }])).expect("an effect");
        let (results, _, _, _, _) = kernel.program_turn().run_step_effects(&[effect], &BindingContext::new(), None, RunTrace::Dropped).expect("runs");
        results
    }

    fn refused_for_the_grant(results: &[EffectResult]) -> bool {
        results.iter().any(|r| r.error.as_deref().is_some_and(|e| e.contains("no fs read grant covers")))
    }

    #[test]
    fn c10_a_behavior_path_without_an_fs_grant_is_refused() {
        for path in ["./theirs/app", "../mine/app", "./mine/../theirs/app", "/srv/theirs/app"] {
            let results = describe_with_fs_grant(path);
            assert!(refused_for_the_grant(&results) && emits(&results, "BAD") && !emits(&results, "OK"), "{path}: {results:?}");
        }
    }

    #[test]
    fn control_c10_a_granted_path_is_read() {
        for behavior in ["./mine/app", "std/behaviors/std-list"] {
            let results = describe_with_fs_grant(behavior);
            assert!(!results.is_empty() && !refused_for_the_grant(&results), "{behavior}: {results:?}");
        }
    }

    #[test]
    fn c10_an_absolute_or_parent_path_under_a_granted_root_is_read() {
        for path in ["/srv/start/mine/app", "../start/mine/app"] {
            let results = describe_started_in("/srv/start", path);
            assert!(!results.is_empty() && !refused_for_the_grant(&results), "{path}: {results:?}");
        }
    }

    #[test]
    fn c10_a_bare_or_scoped_file_name_without_an_fs_grant_is_refused() {
        for path in ["secret", "secret.lolo", "secret.traits.View", "@kits/secret.lolo"] {
            let results = describe_with_fs_grant(path);
            assert!(refused_for_the_grant(&results), "{path}: {results:?}");
        }
    }

    fn importing(op: &str, from: &str) -> Vec<EffectResult> {
        let program = serde_json::json!({ "name": "q", "orbitals": [{ "name": "Q", "uses": [{ "from": from, "as": "A" }] }] });
        let value = if op == "program/compose" { serde_json::json!([program]) } else { program };
        reading_on("/srv/start", op, value, crate::support::config())
    }

    #[test]
    fn c10_an_import_of_an_ungranted_file_is_refused() {
        for op in ["program/compose", "behavior/dependencies"] {
            for from in ["./theirs/app", "/srv/theirs/app", "secret", "@kits/secret"] {
                let results = importing(op, from);
                assert!(refused_for_the_grant(&results), "{op} {from}: {results:?}");
            }
        }
    }

    #[test]
    fn control_c10_a_granted_or_installed_import_is_loaded() {
        for op in ["program/compose", "behavior/dependencies"] {
            for from in ["std/behaviors/std-list", "/srv/start/mine/app"] {
                let results = importing(op, from);
                assert!(!results.is_empty() && !refused_for_the_grant(&results), "{op} {from}: {results:?}");
            }
        }
    }

    #[test]
    fn c10_an_orbital_name_that_reaches_another_file_is_refused() {
        let value = |orbital: &str| serde_json::json!({ "behavior": "./mine/app", "orbital": orbital });
        let escaped = reading_on("/srv/start", "behavior/describe", value("a/../../theirs/secret.orbitals.X"), crate::support::config());
        assert!(refused_for_the_grant(&escaped), "{escaped:?}");
        let named = reading_on("/srv/start", "behavior/describe", value("Shop"), crate::support::config());
        assert!(!named.is_empty() && !refused_for_the_grant(&named), "control: {named:?}");
    }

    #[test]
    fn control_c10_an_installed_name_needs_no_grant() {
        for behavior in ["almadar-std/std-list", "almadar-std/std-list.traits.ListView", "@std/atoms/std-list.lolo"] {
            let results = describe_with_fs_grant(behavior);
            assert!(!results.is_empty() && !refused_for_the_grant(&results), "{behavior}: {results:?}");
        }
    }

    #[test]
    fn c10_the_port_reads_the_path_the_grant_was_judged_on() {
        let asked = Arc::new(AskedBehaviors::default());
        let config = crate::kernel::KernelConfig { substrate_handler: Some(asked.clone()), ..crate::support::config() };
        describe_on("/srv/start", "./mine/app.traits.View", config);
        assert_eq!(*asked.0.lock().expect("asked"), vec!["./mine/app.traits.View".to_string(), "/srv/start/mine/app.orb".to_string()]);
    }

    #[test]
    fn c10_a_callers_own_judged_path_never_reaches_the_port() {
        for behavior in ["./mine/app", "almadar-std/std-list"] {
            let asked = Arc::new(AskedBehaviors::default());
            let config = crate::kernel::KernelConfig { substrate_handler: Some(asked.clone()), ..crate::support::config() };
            reading_on("/srv/start", "behavior/describe", serde_json::json!({ "behavior": behavior, "judgedPath": "/srv/theirs/app.orb" }), config);
            let asked = asked.0.lock().expect("asked");
            assert!(!asked.is_empty() && !asked.iter().any(|p| p.contains("theirs")), "{behavior}: {asked:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn c10_a_link_out_of_the_granted_root_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("root");
        std::fs::create_dir_all(root.join("mine")).expect("mine");
        std::fs::write(root.join("secret.lolo"), "").expect("secret");
        std::os::unix::fs::symlink(root.join("secret.lolo"), root.join("mine/app.lolo")).expect("link");
        let start = root.to_str().expect("utf8");
        assert!(refused_for_the_grant(&describe_started_in(start, "./mine/app")));
        assert!(!refused_for_the_grant(&describe_started_in(start, "./mine/other")), "control: no link");
    }

    #[test]
    fn control_c10_a_path_outside_the_granted_root_stays_refused() {
        for path in ["/srv/theirs/app", "../mine/app", "/srv/start/mine/../theirs/app"] {
            let results = describe_started_in("/srv/start", path);
            assert!(refused_for_the_grant(&results), "{path}: {results:?}");
        }
    }

    #[test]
    fn a_fetch_refused_for_its_key_fires_its_declared_failure_route() {
        let results = run(serde_json::json!(["fetch", "Task", { "key": 7, "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(names_the_key(&results) && results.len() == 2 && emits(&results, "BAD") && !emits(&results, "OK"), "{results:?}");
        assert!(failure_error(&results, "BAD").is_some_and(|payload| payload.get_path("key").is_none()), "{results:?}");
    }

    fn step(effects: serde_json::Value) -> (Vec<EffectResult>, Option<String>) {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let turn = kernel.program_turn();
        let effects: Vec<SExpression> = effects
            .as_array()
            .expect("a list of effects")
            .iter()
            .map(|effect| orbital_core_base::json_value::from_json_value(effect).expect("an effect"))
            .collect();
        let (results, _, _, failure, _) = turn.run_step_effects(&effects, &BindingContext::new(), None, RunTrace::Dropped).expect("runs");
        (results, failure)
    }

    #[test]
    fn a_fetch_refused_for_its_key_with_no_route_fails_the_step_and_reads_no_rows() {
        let (results, failure) = step(serde_json::json!([["fetch", "Task", { "key": 7 }]]));
        assert!(failure.is_some(), "{results:?}");
        assert!(names_the_key(&results) && results.len() == 1 && results[0].is_failed() && results[0].return_value.is_none(), "{results:?}");
    }

    #[test]
    fn an_unrouted_fetch_whose_key_does_not_evaluate_fails_the_step_and_later_effects_do_not_run() {
        let (results, failure) = step(serde_json::json!([["fetch", "Task", { "key": 7 }], ["emit", "LATER"]]));
        assert!(failure.is_some() && names_the_key(&results) && !emits(&results, "LATER"), "{results:?}");
    }

    #[test]
    fn control_an_unrouted_fetch_miss_is_handled_and_later_effects_run() {
        let (results, failure) = step(serde_json::json!([["fetch", "Task", { "id": "nope" }], ["emit", "LATER"]]));
        assert!(failure.is_none() && results[0].is_failed() && emits(&results, "LATER"), "{results:?}");
    }

    #[test]
    fn control_a_fetch_with_a_text_key_and_no_route_is_not_refused_for_it() {
        let results = run(serde_json::json!(["fetch", "Task", { "key": "k" }]));
        assert!(!names_the_key(&results) && results.len() == 1, "{results:?}");
    }

    #[test]
    fn control_a_fetch_with_a_text_key_is_not_refused_for_it() {
        let results = run(serde_json::json!(["fetch", "Task", { "key": "k", "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(!names_the_key(&results) && results.len() == 2, "{results:?}");
    }

    #[test]
    fn a_substrate_call_whose_key_is_not_text_fails_and_is_not_run_unkeyed() {
        let results = run(serde_json::json!(["program/inputs", {}, { "key": 7, "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(names_the_key(&results) && emits(&results, "BAD") && !emits(&results, "OK"), "{results:?}");
    }

    #[test]
    fn control_a_substrate_call_with_a_text_key_is_run() {
        let results = run(serde_json::json!(["program/inputs", {}, { "key": "inputs", "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(results.len() == 2 && results[0].is_executed() && emits(&results, "OK"), "{results:?}");
        assert!(results[0].return_value.as_ref().is_some_and(|answer| answer.get_path("inputs").is_some()), "{results:?}");
    }

    #[test]
    fn a_custom_call_whose_key_is_not_text_fails_and_is_not_run_unkeyed() {
        let results = run(serde_json::json!(["audio/schedule", [], { "key": 7, "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(names_the_key(&results) && emits(&results, "BAD") && !emits(&results, "OK"), "{results:?}");
    }

    #[test]
    fn control_a_custom_call_with_a_text_key_is_run() {
        let results = run(serde_json::json!(["audio/schedule", [], { "key": "k", "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(results.len() == 2 && results[0].is_failed() && emits(&results, "BAD"), "{results:?}");
        assert!(results[0].error.as_deref().is_some_and(|e| e.contains("audio/schedule")), "the operator never ran: {results:?}");
    }

    fn failure_error<'a>(results: &'a [EffectResult], name: &str) -> Option<&'a Value> {
        results.iter().find_map(|r| match &r.effect {
            Effect::Emit { event, payload } if event.as_str() == name => Some(payload),
            _ => None,
        })
    }

    #[test]
    fn an_argument_fault_fires_the_effects_declared_failure_route() {
        for effect in [
            serde_json::json!(["random-bytes", ["+", "a", 1], { "emit": { "success": "OK", "failure": "BAD" } }]),
            serde_json::json!(["audio/schedule", [["+", "a", 1]], { "emit": { "success": "OK", "failure": "BAD" } }]),
        ] {
            let results = run(effect);
            assert!(results.len() == 2 && results[0].is_failed() && !emits(&results, "OK"), "{results:?}");
            let error = failure_error(&results, "BAD").and_then(|payload| payload.get_path("error"));
            assert_eq!(error.map(|e| e.to_string_value()), results[0].error, "{results:?}");
        }
    }

    #[test]
    fn control_the_same_effect_with_a_good_argument_fires_no_failure_route() {
        let results = run(serde_json::json!(["random-bytes", 8, { "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(results.len() == 2 && results[0].is_executed() && emits(&results, "OK") && !emits(&results, "BAD"), "{results:?}");
    }

    fn reported(effect: &Effect, ctx: &BindingContext) -> (serde_json::Value, bool) {
        let result = resolve_effect_result(EffectResult::executed(effect.clone()), ctx);
        (serde_json::to_value(&result.effect).expect("serializes"), result.is_failed())
    }

    fn data(value: serde_json::Value) -> Value {
        orbital_core_base::json_value::from_json_value(&value).expect("a value")
    }

    #[test]
    fn a_credential_connect_requests_data_is_not_evaluated_a_second_time() {
        let effect = Effect::CredentialConnect {
            request: data(serde_json::json!({ "scopes": ["+", 1, 2], "code": "@entity.x" })),
            emit: None,
        };
        let sent = serde_json::to_value(&effect).expect("serializes");
        assert_eq!(reported(&effect, &BindingContext::new()), (sent, false));
    }

    #[test]
    fn browser_embed_texts_are_not_evaluated_a_second_time() {
        let effect = Effect::BrowserEmbed { texts: data(serde_json::json!(["concat", "a", "@entity.x"])), key: None, emit: None };
        let sent = serde_json::to_value(&effect).expect("serializes");
        assert_eq!(reported(&effect, &BindingContext::new()), (sent, false));
    }

    #[test]
    fn control_a_render_uis_bindings_are_resolved_exactly_once() {
        let ctx = BindingContextBuilder::new().payload(data(serde_json::json!({ "t": "@entity.x" }))).build();
        let effect = Effect::RenderUi { slot: "main".to_string(), content: data(serde_json::json!({ "content": "@payload.t" })) };
        let once = Effect::RenderUi { slot: "main".to_string(), content: data(serde_json::json!({ "content": "@entity.x" })) };
        assert_eq!(reported(&effect, &ctx), (serde_json::to_value(&once).expect("serializes"), false));
    }

    #[test]
    fn a_refused_fetch_reports_a_key_that_is_not_text() {
        let results = run(serde_json::json!(["fetch", "Task", { "entityName": "Nope", "key": 7, "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(names_the_key(&results) && results.len() == 2 && emits(&results, "BAD"), "{results:?}");
    }

    #[test]
    fn an_on_device_call_refused_for_its_key_fires_its_declared_failure_route() {
        for effect in [
            serde_json::json!(["browser/prompt", "t", "s", { "key": 7, "emit": { "success": "OK", "failure": "BAD" } }]),
            serde_json::json!(["browser/embed", ["t"], { "key": 7, "emit": { "success": "OK", "failure": "BAD" } }]),
        ] {
            let results = run(effect);
            assert!(names_the_key(&results) && results.len() == 2 && results[0].is_failed() && emits(&results, "BAD"), "{results:?}");
            assert!(failure_error(&results, "BAD").is_some_and(|payload| payload.get_path("key").is_none()), "{results:?}");
        }
    }

    #[test]
    fn control_an_on_device_call_with_a_text_key_is_not_refused_for_it() {
        let results = run(serde_json::json!(["browser/prompt", "t", "s", { "key": "k", "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(!names_the_key(&results) && results.len() == 2, "{results:?}");
    }

    #[test]
    fn control_a_refused_fetch_with_a_text_key_reaches_its_failure_route() {
        let results = run(serde_json::json!(["fetch", "Task", { "entityName": "Nope", "key": "k", "emit": { "success": "OK", "failure": "BAD" } }]));
        assert!(!names_the_key(&results) && results.len() == 2, "{results:?}");
    }
}
