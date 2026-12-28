//! What a step may show the viewer it runs for: the rows a drawing reads are judged by their entity's `@read` before
//! the drawing is evaluated (EXEC-DIST-21).

use super::*;
use crate::entity_access::{Judge, ReadFault};
use orbital_core_eval::evaluator::context::{binding_may_hold_rows, LocalScope};

/// The bindings of one `let` around a drawing: each name, its expression, and the value the step gave it.
pub(crate) type LetBindings = Vec<(String, SExpression, Value)>;

/// What a step leaves for whoever shows it on.
#[derive(Debug, Clone, Default)]
pub(crate) struct Drew {
    /// Each `render-ui` it ran: what a watching session draws again for its own viewer. Kept only for a shown row.
    pub(crate) redraws: Vec<Redraw>,
    /// [`crate::kernel::Turn::saves_refused`]
    pub(crate) saves_refused: Box<[bool]>,
    /// Whether the asker may not read the row this step left; `None` where the seal judges it.
    pub(crate) row_refused: Option<bool>,
}

/// One `render-ui` a step ran, as a watching session draws it again for its own viewer: its slot, its unresolved content
/// and the `let`s around it, outermost first.
#[derive(Debug, Clone)]
pub(crate) struct Redraw {
    pub(crate) slot: String,
    pub(crate) content: Value,
    pub(crate) lets: LetBindings,
}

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
    /// The `let`s around each drawing, by its place among the step's drawings; kept only while a page has the row open.
    lets: Vec<(usize, LetBindings)>,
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
    /// [`Drew::row_refused`]
    pub(super) row_refused: Option<bool>,
}

impl Drawing {
    /// The judged side of a drawing no step is composing: rows of `trait_name`'s entity cut to what `viewer` may read.
    pub(super) fn for_viewer(trait_name: &str, viewer: Value) -> Self {
        Drawing { trait_name: trait_name.to_string(), viewer, composed: None, payload: None, scope: None, scopes: Vec::new(), lets: Vec::new(), fault: None }
    }

    /// The renders `sources` of a step, each with the `let`s around it.
    pub(super) fn redraws(drawing: Option<&Drawing>, sources: &[RenderSource]) -> Vec<Redraw> {
        let lets = |at: usize| drawing.and_then(|drawing| drawing.lets.iter().find(|(held, _)| *held == at)).map(|(_, lets)| lets.clone()).unwrap_or_default();
        sources.iter().enumerate().map(|(at, (slot, content, _))| Redraw { slot: slot.clone(), content: content.clone(), lets: lets(at) }).collect()
    }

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
        // A step nobody asked for draws for no one: the push to each page that has the row open judges it.
        // The row judged is the one drawn, as this step leaves it: its frame is written only after the paint.
        let judged = self.asking_session().is_some().then(|| self.row_refused(trait_name, entity_id, &ctx.entity, Some(ctx)));
        let hidden = judged == Some(true);
        // No row, no verdict: the seal judges the one it finds held.
        let row_refused = judged.filter(|_| !ctx.entity.is_null() && self.kernel().reads_by_membership() && self.judges_row(trait_name, entity_id));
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
                if let (true, Effect::RenderUi { slot, .. }) = (hidden, &resolved.effect) {
                    withheld(slot);
                    return EffectResult::executed(Effect::RenderUi { slot: slot.clone(), content: Value::Null });
                }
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
        Ok(Painted { drawn, sources, effect_results, row_refused })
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
        Ok(Some(Box::new(Drawing { viewer: user, composed, trait_name, payload, scope: None, scopes: Vec::new(), lets: Vec::new(), fault: None })))
    }

    /// The `let` just left, `bindings` as `bound` holds them, is around each drawing from `from` on in `results`. Kept for
    /// a watcher to evaluate again, only for a step no session asked for on a row some page has open.
    pub(super) fn keep_let(&self, bindings: Option<&SExpression>, bound: &BindingContext, results: &[EffectResult], from: usize) {
        let drawn = |results: &[EffectResult]| results.iter().filter(|result| matches!(result.effect, Effect::RenderUi { .. })).count();
        if drawn(&results[from..]) == 0 || self.asking_session().is_some() {
            return;
        }
        let Some(SExpression::Array(bindings)) = bindings else { return };
        let scratch = self.scratch();
        let mut drawing = scratch.drawing.write();
        let Some(drawing) = drawing.as_mut() else { return };
        let row = scratch.step_frame.read().clone();
        let row = row.as_deref().unwrap_or(RUNTIME_SINGLETON);
        if !self.kernel().a_shown_row(&drawing.trait_name, row) || self.kernel().watchers_of(&drawing.trait_name, row).is_empty() {
            return;
        }
        let outer: LetBindings = bindings
            .iter()
            .filter_map(|binding| {
                let SExpression::Array(pair) = binding else { return None };
                let (Some(SExpression::String(name)), Some(expr)) = (pair.first(), pair.get(1)) else { return None };
                Some((name.to_string(), expr.clone(), bound.resolve(name).unwrap_or(Value::Null)))
            })
            .collect();
        for at in drawn(&results[..from])..drawn(results) {
            match drawing.lets.iter_mut().find(|(held, _)| *held == at) {
                Some((_, inner)) => drop(inner.splice(0..0, outer.iter().cloned())),
                None => drawing.lets.push((at, outer.clone())),
            }
        }
    }

    /// The drawing of a step another process ran, made for `viewer`: the step's payload judged as its own drawing judges
    /// it, and each `let` around a render evaluated again over what `viewer` may read. With it, the scope each render
    /// ran under, for [`Self::paint`].
    pub(super) fn watched_drawing(&self, trait_name: &str, event: &str, viewer: Value, ctx: &BindingContext, drew: &[Redraw]) -> Result<(Drawing, Vec<(usize, LocalScope)>), Fault> {
        let mut drawing = Drawing::for_viewer(trait_name, viewer);
        if self.kernel().delivers_judged_rows(trait_name, event, &ctx.event) {
            let judge = Judge { user: &drawing.viewer, program: false, step: Some(ctx) };
            drawing.payload = self.judged(self.kernel().drawn_payload(trait_name, event, ctx, judge))?;
        }
        let mut scopes = Vec::new();
        if drew.iter().all(|redraw| redraw.lets.is_empty()) {
            return Ok((drawing, scopes));
        }
        let shown = self.drawn_ctx(Some(&drawing), ctx)?;
        let evaluator = Evaluator::new();
        for (at, redraw) in drew.iter().enumerate().filter(|(_, redraw)| !redraw.lets.is_empty()) {
            let mut whole = ctx.child();
            let mut drawn = shown.as_ref().unwrap_or(ctx).child();
            for (name, expr, value) in &redraw.lets {
                self.bind_drawn(&mut drawn, &evaluator, name, expr, value);
                whole.set_local(name.as_str(), value.clone());
            }
            scopes.extend(whole.local_scope().map(|scope| (at, scope)));
            drawing.scopes.extend(drawn.local_scope().map(|scope| (at, scope)));
        }
        Ok((drawing, scopes))
    }

    /// The payload of a step on `trait_name` as the viewer a push is for may read it; null when it cannot be judged.
    pub(super) fn watched_payload(&self, trait_name: &str, event: &str, payload: &Value) -> Value {
        let kernel = self.kernel();
        let rows = self.program().trait_definitions.get(trait_name).and_then(|def| kernel.composed_rows(def, event));
        if !kernel.any_judged(&rows) {
            return payload.clone();
        }
        let mut shown = payload.clone();
        let judged = self.receiving_viewer().and_then(|user| self.judged(kernel.cut_rows(&rows, &mut shown, Judge { user: &user, program: false, step: None })));
        match judged {
            Ok(_) => shown,
            Err(_) => {
                tracing::error!(target: "almadar:trace:access", trait_name, event, "a payload could not be judged; it is withheld");
                Value::Null
            }
        }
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

    /// Whether `trait_name`'s instance `row` is a shared row (a process of its own) that the viewer this turn answers may
    /// not read: the one judgment of a shared row's own fields, asked by the seal, the paint and the push to the pages that
    /// have it open. A row that cannot be judged is withheld.
    pub(in crate::kernel) fn row_hidden(&self, trait_name: &str, row: &str, stepped: &SharedEntity) -> bool {
        if !self.judges_row(trait_name, row) {
            return false;
        }
        // A row dropped when quiet (EXEC-STEP-1b) holds no frame: the row its step ran on is judged.
        let held = self.held_frame_entity(trait_name, row);
        self.row_refused(trait_name, row, if held.is_null() { stepped } else { &held }, None)
    }

    /// [`Self::row_hidden`] for a step whose own emits and states are sent: the row that step left is judged, not one a
    /// later step left.
    pub(in crate::kernel) fn step_row_hidden(&self, trait_name: &str, row: &str, stepped: &SharedEntity) -> bool {
        if stepped.is_null() {
            return self.row_hidden(trait_name, row, stepped);
        }
        self.row_refused(trait_name, row, stepped, None)
    }

    /// [`Self::step_row_hidden`], or the row held now where a later step left another: the frames carry its values.
    pub(in crate::kernel) fn step_or_held_row_hidden(&self, trait_name: &str, row: &str, stepped: &SharedEntity) -> bool {
        if self.step_row_hidden(trait_name, row, stepped) {
            return true;
        }
        if stepped.is_null() || !self.judges_row(trait_name, row) {
            return false;
        }
        let held = self.held_frame_entity(trait_name, row);
        !held.is_null() && held != *stepped && self.row_refused(trait_name, row, &held, None)
    }

    fn judges_row(&self, trait_name: &str, row: &str) -> bool {
        let kernel = self.kernel();
        !kernel.effect_executor.environment().is_client() && kernel.a_scheduled_row(trait_name, row) && !kernel.program().endpoint_traits.contains(trait_name)
    }

    /// Whether the viewer this turn answers may not read `entity` as `trait_name`'s shared row `row`.
    fn row_refused(&self, trait_name: &str, row: &str, entity: &SharedEntity, step: Option<&BindingContext>) -> bool {
        self.judges_row(trait_name, row) && self.refused_to_viewer(trait_name, row, entity, step)
    }

    /// What `@read` is asked of for `entity` as `trait_name`'s shared row `row`; `None` where it is not judged.
    pub(in crate::kernel) fn row_asked(&self, trait_name: &str, row: &str, entity: &SharedEntity) -> Option<(String, Value)> {
        if !self.judges_row(trait_name, row) {
            return None;
        }
        self.asked_of(trait_name, entity)
    }

    /// What `@read` is asked of for `entity`, which `trait_name` would give a viewer; `None` for no row.
    pub(in crate::kernel) fn asked_of(&self, trait_name: &str, entity: &SharedEntity) -> Option<(String, Value)> {
        (!entity.is_null()).then(|| (self.kernel().linked_entity_of(trait_name).unwrap_or_else(|| trait_name.to_string()), entity.to_value()))
    }

    /// Whether `trait_name`'s instance `row` is a copy the session this turn runs for is given by its own instance. A
    /// row's own instance is judged where the row is shown.
    pub(in crate::kernel) fn session_copy_judged(&self, trait_name: &str, row: &str) -> bool {
        let kernel = self.kernel();
        !kernel.effect_executor.environment().is_client()
            && self.thread_session().is_some()
            && !kernel.a_scheduled_row(trait_name, row)
            && !kernel.program().endpoint_traits.contains(trait_name)
    }

    /// Whether the session this turn runs for may not be given `saved` by its own instance `trait_name`: as the step that
    /// saved it judged (`by_step`), else judged in place.
    pub(in crate::kernel) fn session_copy_refused(&self, trait_name: &str, row: &str, saved: &Value, by_step: Option<bool>) -> bool {
        self.session_copy_judged(trait_name, row) && by_step.unwrap_or_else(|| self.refused_to_viewer(trait_name, row, &super::live::saved_row(saved), None))
    }

    /// What a step of `trait_name`'s `row` leaves for whoever shows it on; `None` when that is nothing.
    pub(super) fn drew(&self, (trait_name, row): (&str, &str), drawing: Option<&Drawing>, sources: &[(String, Value, Option<LocalScope>)], (saves_refused, row_refused): (Vec<bool>, Option<bool>)) -> Option<Box<Drew>> {
        let shown = !sources.is_empty() && self.kernel().a_shown_row(trait_name, row);
        let redraws = if shown { Drawing::redraws(drawing, sources) } else { Vec::new() };
        (!redraws.is_empty() || !saves_refused.is_empty() || row_refused.is_some()).then(|| Box::new(Drew { redraws, saves_refused: saves_refused.into_boxed_slice(), row_refused }))
    }

    /// [`Self::step_row_hidden`] of the row `outcome` left, as its step judged it where it could wait.
    pub(in crate::kernel) fn outcome_row_hidden(&self, trait_name: &str, outcome: &ProcessEventResult) -> bool {
        let judged = outcome.drew.as_deref().and_then(|drew| drew.row_refused);
        judged.unwrap_or_else(|| self.step_row_hidden(trait_name, &outcome.entity_id, &outcome.entity_data))
    }

    /// The step's verdict while the row held now holds nothing but what the step judged.
    pub(in crate::kernel) fn held_row_judged(&self, trait_name: &str, outcome: &ProcessEventResult) -> Option<bool> {
        let judged = outcome.drew.as_deref()?.row_refused?;
        let held = self.held_frame_entity(trait_name, &outcome.entity_id);
        let same = match held.fields() {
            Some(fields) => fields.iter().all(|(field, value)| outcome.entity_data.get(field.as_str()).is_some_and(|left| left.equals_sharing(value))),
            None => held.is_null(),
        };
        same.then_some(judged)
    }

    /// For each row `results` saved by an update, in their order: whether the viewer this step answers may not read it.
    /// Its page's other parts copy the row only when it may. Judged here where a membership may be asked of a store that
    /// answers later (EXEC-STORE-4): the step can wait, the seal of its answer cannot. Empty where the seal judges.
    pub(super) fn saves_refused(&self, results: &[EffectResult], ctx: &BindingContext) -> Vec<bool> {
        let kernel = self.kernel();
        if kernel.effect_executor.environment().is_client() || !kernel.reads_by_membership() || self.asking_session().is_none() {
            return Vec::new();
        }
        results
            .iter()
            .filter_map(super::view_record::saved_update)
            .map(|(entity_type, saved)| kernel.judges(entity_type) && self.refused_row(entity_type, saved.clone(), Some(ctx), || (entity_type.to_string(), String::new())))
            .collect()
    }

    /// Whether the viewer this turn answers is refused `entity` of `trait_name`: judged as `step`, which may wait for the
    /// answer, else in place.
    fn refused_to_viewer(&self, trait_name: &str, row: &str, entity: &SharedEntity, step: Option<&BindingContext>) -> bool {
        if entity.is_null() {
            return false;
        }
        let entity_type = self.kernel().linked_entity_of(trait_name).unwrap_or_else(|| trait_name.to_string());
        if !self.kernel().judges(&entity_type) {
            return false;
        }
        self.refused_row(&entity_type, entity.to_value(), step, || (trait_name.to_string(), row.to_string()))
    }

    /// `row` names what is judged in the log. A step parked on the answer judges again when it is replayed.
    fn refused_row(&self, entity_type: &str, value: Value, step: Option<&BindingContext>, row: impl Fn() -> (String, String)) -> bool {
        let judged = self.receiving_viewer().and_then(|user| self.judged(self.kernel().read_refuses(entity_type, value, &user, step)));
        match judged {
            Ok(hidden) => hidden,
            Err(Fault::Suspended) if step.is_some() => true,
            Err(_) => {
                let (of, row) = row();
                tracing::error!(target: "almadar:trace:access", trait_name = %of, row = %row, "a row could not be judged; it is withheld");
                true
            }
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

impl crate::kernel::RuntimeKernel {
    /// `@read` of `entity_type` over `value` for `user`: the one judgment of a row given to a viewer. With `step`, a
    /// membership a store holds is asked as that step, so the asker may park (EXEC-STORE-4).
    pub(in crate::kernel) fn read_refuses(&self, entity_type: &str, value: Value, user: &Value, step: Option<&BindingContext>) -> Result<bool, ReadFault> {
        let mut rows = vec![value];
        self.retain_readable_by(entity_type, &mut rows, Judge { user, program: false, step })?;
        Ok(rows.is_empty())
    }
}
