//! What a step may show the viewer it runs for: the rows a drawing reads are judged by their entity's `@read` before
//! the drawing is evaluated (EXEC-DIST-21).

use super::*;
use crate::entity_access::{Judge, ReadFault};
use orbital_core_eval::evaluator::context::{binding_may_hold_rows, LocalScope};

/// The judged side of the step in hand. Held only by a step whose trait declares rows in its entity's fields, or that
/// was delivered a row its viewer may not read.
pub(crate) struct Drawing {
    trait_name: String,
    /// Who the drawings are for.
    viewer: Value,
    /// The payload the trait was composed with and the config made from it, as the viewer may read them; `None` when
    /// nothing was refused.
    composed: Option<(Value, Value)>,
    /// The delivered payload and its `@event` record as the viewer may read them; `None` when nothing was refused.
    payload: Option<(Value, Value)>,
    /// The judged `let` bindings in scope, when a judged `let` is open.
    scope: Option<LocalScope>,
    /// The judged scope each drawing ran under, by its position in the step's results.
    scopes: Vec<(usize, LocalScope)>,
    fault: Option<Fault>,
}

/// Whether `expr` reads a binding that may hold a row.
fn may_read_rows(expr: &SExpression) -> bool {
    match expr {
        SExpression::String(text) => text.strip_prefix('@').is_some_and(binding_may_hold_rows),
        SExpression::Array(items) => items.iter().any(may_read_rows),
        SExpression::Object(fields) => fields.iter().any(|(_, value)| may_read_rows(value)),
        _ => false,
    }
}

/// A step's drawings resolved for the viewer they are for.
pub(super) struct Painted {
    /// What they resolved over, when that is less than the step's own context.
    pub(super) drawn: Option<BindingContext>,
    pub(super) sources: Vec<RenderSource>,
    pub(super) effect_results: Vec<EffectResult>,
}

impl Drawing {
    /// The id of the viewer the drawings are for; null for the anonymous one.
    pub(super) fn viewer_id(&self) -> &Value {
        self.viewer.get("id").unwrap_or(&Value::Null)
    }

    /// The payload the trait was composed with as the viewer may read it, when rows of it were refused.
    pub(super) fn composed_payload(&self) -> Option<&Value> {
        self.composed.as_ref().map(|(payload, _)| payload)
    }

    /// `scopes` with the judged ones in place of those of the drawings that ran under a judged `let`.
    pub(super) fn judged_scopes(&self, mut scopes: Vec<(usize, LocalScope)>) -> Vec<(usize, LocalScope)> {
        for (at, judged) in &self.scopes {
            if let Some((_, scope)) = scopes.iter_mut().find(|(index, _)| index == at) {
                *scope = judged.clone();
            }
        }
        scopes
    }
}

/// `judged`, but nothing where the judging parked the step: a parked step's drawings are never sent, and its replay judges
/// them again.
pub(super) fn unless_parked<T>(judged: Result<Option<T>, Fault>) -> Result<Option<T>, Fault> {
    match judged {
        Err(Fault::Suspended) => Ok(None),
        judged => judged,
    }
}

fn withheld(what: &str) {
    tracing::debug!(target: "almadar:trace:access", drawing = %what, reason = super::hop::HopReason::ReadRefused.as_str(), "drawing withheld");
}

impl crate::kernel::Turn<'_> {
    /// Resolve the bindings of a step's results: each drawing over what its viewer may read, everything else over the
    /// step's own context. A drawing that evaluates only with a row its viewer may not read shows nothing in its slot,
    /// and the step did not fail; one that evaluates for nobody fails as it does without a viewer.
    pub(super) fn paint(
        &self,
        (trait_name, event_name, entity_id): (&str, &str, &str),
        effect_results: Vec<EffectResult>,
        scopes: Vec<(usize, LocalScope)>,
        drawing: Option<&Drawing>,
        ctx: &BindingContext,
    ) -> Result<Painted, Fault> {
        let drawn = unless_parked(self.drawn_ctx(drawing, ctx))?;
        let shown = drawn.as_ref().unwrap_or(ctx);
        let whole = drawn.is_some().then(|| scopes.clone());
        let scopes = match drawing {
            Some(drawing) => drawing.judged_scopes(scopes),
            None => scopes,
        };
        let mut sources = render_sources(&effect_results, &scopes);
        let mut shared = sources.iter_mut();
        let effect_results = effect_results
            .into_iter()
            .enumerate()
            .map(|(index, er)| {
                if !matches!(er.effect, Effect::RenderUi { .. }) {
                    return self.resolve_render_result(trait_name, event_name, entity_id, er, &scoped(ctx, scope_at(&scopes, index)), &mut shared);
                }
                let judged = whole.as_ref().map(|whole| (whole, er.clone()));
                let resolved = self.resolve_render_result(trait_name, event_name, entity_id, er, &scoped(shown, scope_at(&scopes, index)), &mut shared);
                match (judged, &resolved.effect) {
                    (Some((whole, er)), Effect::RenderUi { slot, .. }) if resolved.is_failed() => {
                        if resolve_effect_result(er, &scoped(ctx, scope_at(whole, index))).is_failed() {
                            return resolved;
                        }
                        withheld(slot);
                        EffectResult::executed(Effect::RenderUi { slot: slot.clone(), content: Value::Null })
                    }
                    _ => resolved,
                }
            })
            .collect();
        Ok(Painted { drawn, sources, effect_results })
    }

    /// `effect`, which its viewer receives, with its arguments resolved over what that viewer may read; `None` when it
    /// resolves only with a row it may not read, so it is not sent.
    pub(super) fn sent_to_viewer(&self, effect: &Effect, ctx: &BindingContext) -> Option<BindingContext> {
        let Some(drawn) = self.drawn_now(ctx) else { return Some(ctx.clone()) };
        if resolve_effect_bindings(effect.clone(), &drawn).is_err() && resolve_effect_bindings(effect.clone(), ctx).is_ok() {
            withheld(effect.operator());
            return None;
        }
        Some(drawn)
    }

    /// The judged side of the step `ctx` belongs to, `event` being the one it was dispatched; `None` when no viewer
    /// could be refused a row it reads. One that was refused none is kept too: what is drawn is that viewer's alone. A client's own kernel holds only what its viewer was given.
    pub(super) fn begin_drawing(&self, event: Option<&str>, ctx: &BindingContext) -> Result<Option<Box<Drawing>>, Fault> {
        if self.kernel().effect_executor.environment().is_client() {
            return Ok(None);
        }
        let kernel = self.kernel();
        let (trait_name, delivered, composed) = {
            let scratch = self.scratch();
            let site = scratch.step_site.read();
            let Some((trait_name, _)) = site.as_ref() else { return Ok(None) };
            let delivered = event.is_some_and(|event| kernel.delivers_judged_rows(trait_name, event, &ctx.event));
            let holds = kernel.holds_judged_rows(trait_name);
            let composed = kernel.any_judged(&scratch.composed_rows.read()) || self.composed_over_judged_rows(trait_name, scratch.step_frame.read().as_deref());
            if !delivered && !holds && !composed {
                return Ok(None);
            }
            (trait_name.clone(), delivered, composed)
        };
        let user = self.receiving_viewer()?;
        let viewer = Judge { user: &user, program: false, step: Some(ctx) };
        let payload = match event.filter(|_| delivered) {
            Some(event) => self.judged(kernel.drawn_payload(&trait_name, event, ctx, viewer))?,
            None => None,
        };
        let composed = match composed {
            true => self.judged(self.drawn_composition(&trait_name, ctx, viewer))?,
            false => None,
        };
        Ok(Some(Box::new(Drawing { viewer: user, composed, trait_name, payload, scope: None, scopes: Vec::new(), fault: None })))
    }

    /// The payload `trait_name` was composed with, and its config, as `viewer` may read them; `None` when it reads both
    /// whole.
    fn drawn_composition(&self, trait_name: &str, ctx: &BindingContext, viewer: Judge<'_>) -> Result<Option<(Value, Value)>, ReadFault> {
        let program = self.program();
        let Some(def) = program.trait_definitions.get(trait_name) else { return Ok(None) };
        let mut payload = Value::clone(&ctx.callsite_payload);
        let rows = self.scratch().composed_rows.read().clone();
        let refused = self.kernel().cut_rows(&rows, &mut payload, viewer)?;
        let row = self.scratch().step_frame.read().clone();
        let config = self.drawn_config(def, &ctx.user, row.as_deref(), viewer)?;
        let whole = self.step_config(def, &ctx.user, row.as_deref());
        Ok(match config == whole {
            true if !refused => None,
            true => Some((payload, Value::clone(&ctx.config))),
            false => Some((payload, config)),
        })
    }

    /// The config a repaint of `def` reads for `viewer`.
    pub(super) fn config_for(&self, def: &TraitDefinition, user: &Value, viewer: Option<&Value>) -> Value {
        let anonymous = Value::object(ValueMap::default());
        let judge = Judge { user: viewer.unwrap_or(&anonymous), program: false, step: None };
        self.drawn_config(def, user, None, judge).unwrap_or_else(|fault| {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %def.name, %fault, "repaint: the rows a trait was composed over could not be judged");
            anonymous
        })
    }

    /// `ctx` over the rows the step's viewer may read, inside the judged `let`s `drawing` has open; `None` when it reads
    /// the same as `ctx`.
    pub(super) fn drawn_ctx(&self, drawing: Option<&Drawing>, ctx: &BindingContext) -> Result<Option<BindingContext>, Fault> {
        let Some(drawing) = drawing else { return Ok(None) };
        let entity = match ctx.entity.is_null() || !self.kernel().holds_judged_rows(&drawing.trait_name) {
            true => None,
            false => {
                let viewer = Judge { user: &drawing.viewer, program: false, step: Some(ctx) };
                self.judged(self.kernel().drawn_entity(&drawing.trait_name, &ctx.entity, viewer))?
            }
        };
        if entity.is_none() && drawing.payload.is_none() && drawing.composed.is_none() && drawing.scope.is_none() {
            return Ok(None);
        }
        let mut drawn = match &drawing.scope {
            Some(scope) => ctx.with_local_scope(scope),
            None => ctx.clone(),
        };
        if let Some(entity) = entity {
            drawn.set_entity_shared(entity);
        }
        if let Some((payload, event)) = &drawing.payload {
            drawn.set_payload(payload.clone());
            drawn.event = Arc::new(event.clone());
        }
        if let Some((payload, config)) = &drawing.composed {
            drawn.set_callsite_payload(payload.clone());
            drawn.set_config(config.clone());
        }
        Ok(Some(drawn))
    }

    /// [`Self::drawn_ctx`] of the step in hand. A read that could not be judged fails the step once its effects ran.
    pub(super) fn drawn_now(&self, ctx: &BindingContext) -> Option<BindingContext> {
        let drawing = self.scratch().drawing.write().take()?;
        let (drawn, fault) = match self.drawn_ctx(Some(&drawing), ctx) {
            Ok(drawn) => (drawn, None),
            Err(fault) => (None, Some(fault)),
        };
        let mut drawing = drawing;
        if fault.is_some() && drawing.fault.is_none() {
            drawing.fault = fault;
        }
        *self.scratch().drawing.write() = Some(drawing);
        drawn
    }

    /// Bind `name` in the judged `let` `drawn` beside the step's own: an expression that reads no row keeps `value`, so
    /// one that draws entropy is drawn once.
    pub(super) fn bind_drawn(&self, drawn: &mut BindingContext, evaluator: &Evaluator, name: &str, expr: &SExpression, value: &Value) {
        let shown = match may_read_rows(expr) {
            false => value.clone(),
            true => evaluator.evaluate(expr, drawn).unwrap_or_else(|error| {
                tracing::debug!(target: "almadar:trace:access", site = %self.effect_site(), binding = %name, %error, "a binding over the rows the viewer may read did not evaluate");
                Value::Null
            }),
        };
        drawn.set_local(name, shown);
    }

    /// Open the judged `let` `drawn` for its body; [`Self::close_drawn_let`] takes the answer back.
    pub(super) fn open_drawn_let(&self, drawn: &BindingContext) -> Option<LocalScope> {
        self.scratch().drawing.write().as_mut().and_then(|drawing| std::mem::replace(&mut drawing.scope, drawn.local_scope()))
    }

    pub(super) fn close_drawn_let(&self, outer: Option<LocalScope>) {
        if let Some(drawing) = self.scratch().drawing.write().as_mut() {
            drawing.scope = outer;
        }
    }

    /// Note that the drawing at `index` of the step's results ran under the judged `let` open now.
    pub(super) fn note_drawing_scope(&self, index: usize) {
        if let Some(drawing) = self.scratch().drawing.write().as_mut() {
            if let Some(scope) = drawing.scope.clone() {
                drawing.scopes.push((index, scope));
            }
        }
    }

    /// The step's judged side taken off its scratch, with `outer`, the enclosing step's, put back.
    pub(super) fn end_drawing(&self, outer: Option<Box<Drawing>>) -> Result<Option<Box<Drawing>>, Fault> {
        let mut drawing = std::mem::replace(&mut *self.scratch().drawing.write(), outer);
        match drawing.as_mut().and_then(|drawing| drawing.fault.take()) {
            None | Some(Fault::Suspended) => Ok(drawing),
            Some(fault) => Err(fault),
        }
    }

    /// `entity` of `trait_name` as the viewer a repaint is for may read it.
    pub(super) fn repainted_entity(&self, trait_name: &str, entity: SharedEntity, user: Option<&Value>) -> Result<SharedEntity, ReadFault> {
        if self.kernel().effect_executor.environment().is_client() || !self.kernel().holds_judged_rows(trait_name) {
            return Ok(entity);
        }
        let anonymous = Value::object(ValueMap::default());
        let viewer = Judge { user: user.unwrap_or(&anonymous), program: false, step: None };
        Ok(self.kernel().drawn_entity(trait_name, &entity, viewer)?.unwrap_or(entity))
    }

    /// A judging that met an ask its host answers later parks the step (EXEC-CONC-9a).
    fn judged<T>(&self, judged: Result<T, ReadFault>) -> Result<T, Fault> {
        judged.map_err(|fault| match self.step_io().suspended() {
            true => Fault::Suspended,
            false => Fault::Kernel(KernelError::Internal(fault.to_string())),
        })
    }
}
