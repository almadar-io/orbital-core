//! What a waiting step will draw, read off the program's declared chain without running it: nothing is written, emitted
//! or posted (EXEC-RENDER-12).

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::step_effects::{set_value, write_nested, SetValue};
use super::*;
use orbital_core_base::runs_on::{effect_site, Residence, RunsOn};
use orbital_core_base::schema::sexpr::SObject;
use orbital_core_eval::evaluator::operators::get_operator;

/// The path every field of a server effect's answer is below.
const ANSWER: &str = "payload";

/// The props that say whether a node shows at all: leaving one out could show what the answer hides.
const VISIBILITY: [&str; 2] = ["className", "hidden"];

/// The arm and the place in it that raised a delivery: a program declares a finite number of them, which bounds the walk.
type Origin = Option<(String, usize, usize)>;

struct Delivery {
    trait_name: String,
    event: String,
    payload: Value,
    /// The paths below `@payload` the answer has not given yet.
    missing: Vec<String>,
    row: String,
    origin: Origin,
}

struct Raised {
    trait_name: String,
    event: String,
    payload: Value,
    row: String,
    origin: Origin,
    /// The payload's missing paths.
    missing: Vec<String>,
    /// The emitter's `@user`, `@entity` and that entity's missing paths, which a listen's `with` reads.
    user: Value,
    entity: SharedEntity,
    entity_missing: Vec<String>,
}

enum Item {
    Direct(Delivery),
    Emit(Raised),
}

#[derive(Clone)]
struct Held {
    entity: SharedEntity,
    missing: Vec<String>,
}

struct Drawn {
    trait_name: String,
    slot: String,
    wave: usize,
    /// `None`: the same wait drew two different things here.
    drawing: Option<Value>,
}

struct Walk {
    now: f64,
    residence: core::cell::OnceCell<Residence>,
    evaluator: Evaluator,
    states: HashMap<String, String>,
    /// By frame key, so traits reading one `[shared]` frame see one another's `set`s.
    entities: HashMap<String, Held>,
    visited: HashSet<(String, String, String, Origin)>,
    ready: VecDeque<Item>,
    /// What the answers of the server effects met so far raise: the next wave.
    later: VecDeque<Item>,
    wave: usize,
    drawn: Vec<Drawn>,
}

impl Walk {
    fn draw(&mut self, trait_name: &str, slot: String, drawing: Value) {
        match self.drawn.iter_mut().find(|d| d.trait_name == trait_name && d.slot == slot) {
            Some(held) if held.wave == self.wave && held.drawing.as_ref().is_some_and(|d| *d != drawing) => held.drawing = None,
            Some(_) => {}
            None => self.drawn.push(Drawn { trait_name: trait_name.to_string(), slot, wave: self.wave, drawing: Some(drawing) }),
        }
    }
}

/// What a guard or an arm of one instance reads.
struct At<'a> {
    row: &'a str,
    state: &'a str,
    payload: &'a Value,
    user: &'a Value,
    entity: &'a SharedEntity,
}

/// One arm being followed.
struct Arm<'d> {
    trait_name: &'d str,
    row: &'d str,
    index: usize,
    raised: usize,
    user: Value,
    entity: SharedEntity,
    /// Missing paths: below `@payload`, below `@entity`, and `let` names.
    missing: Vec<String>,
}

impl Arm<'_> {
    fn raise(&mut self, event: String, payload: Value, missing: Vec<String>) -> Raised {
        let origin = Some((self.trait_name.to_string(), self.index, self.raised));
        self.raised += 1;
        Raised {
            trait_name: self.trait_name.to_string(),
            event,
            payload,
            row: self.row.to_string(),
            origin,
            missing,
            user: self.user.clone(),
            entity: self.entity.clone(),
            entity_missing: below_root(&self.missing, "entity"),
        }
    }
}

fn root_of(path: &str) -> &str {
    path.split(['.', '[']).next().unwrap_or(path)
}

fn below_root(missing: &[String], root: &str) -> Vec<String> {
    missing.iter().filter(|m| root_of(m) == root).cloned().collect()
}

fn below(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent).is_some_and(|rest| rest.starts_with(['.', '[']))
}

/// Whether `text` names a missing path, a prefix of one or a path below one.
fn string_reads(text: &str, missing: &[String]) -> bool {
    !missing.is_empty()
        && text.match_indices('@').any(|(at, _)| {
            BindingContext::binding_token_end(text, at).is_some_and(|end| {
                let path = &text[at + 1..end];
                missing.iter().any(|m| m == path || below(m, path) || below(path, m))
            })
        })
}

fn expr_reads(expr: &SExpression, missing: &[String]) -> bool {
    expr.any_string(|text| string_reads(text, missing))
}

fn value_reads(value: &Value, missing: &[String]) -> bool {
    match value {
        Value::String(text) => string_reads(text, missing),
        Value::Array(list) => list.view().iter().any(|item| value_reads(&item, missing)),
        Value::Object(fields) => fields.values().any(|field| value_reads(field, missing)),
        _ => false,
    }
}

fn holds_nodes(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.contains_key("type"),
        Value::Array(list) => list.view().iter().any(|item| holds_nodes(&item)),
        _ => false,
    }
}

/// A drawing's part with what reads a missing value taken out: `kept` is `None` when it is left out, `lost` when a list
/// it is in lost a child, which the node holding the list says.
struct Part {
    kept: Option<Value>,
    lost: bool,
}

impl Part {
    fn kept(value: Value) -> Self {
        Self { kept: Some(value), lost: false }
    }

    const OUT: Part = Part { kept: None, lost: true };

    fn unless(value: &Value, missing: &[String]) -> Self {
        match value_reads(value, missing) {
            true => Part::OUT,
            false => Part::kept(value.clone()),
        }
    }
}

/// The `@config` knobs whose value reads a missing path; a knob holding drawings is cut where it is drawn.
fn forwarding_knobs(ctx: &BindingContext, missing: &[String]) -> Vec<String> {
    let Value::Object(knobs) = &*ctx.config else { return Vec::new() };
    knobs.iter().filter(|(_, value)| !holds_nodes(value) && value_reads(value, missing)).map(|(knob, _)| format!("config.{}", knob.as_str())).collect()
}

struct Pruning<'a> {
    ctx: &'a BindingContext,
    missing: &'a [String],
    /// The `@config` trees being expanded: one that names itself stays as written.
    expanding: Vec<String>,
}

impl Pruning<'_> {
    fn part(&mut self, value: &Value) -> Part {
        match value {
            Value::String(text) => self.text(value, text),
            Value::Array(list) => {
                let items: Vec<Value> = list.view().iter().map(|item| Value::clone(&item)).collect();
                match items.first().and_then(Value::as_str) {
                    Some("if") if items.len() >= 3 => self.branch(&items),
                    Some(head) if head == "fn" || get_operator(head).is_some() => Part::unless(value, self.missing),
                    _ => {
                        let mut lost = false;
                        let kept: Vec<Value> = items
                            .iter()
                            .filter_map(|item| {
                                let part = self.part(item);
                                lost |= part.lost;
                                part.kept
                            })
                            .collect();
                        Part { kept: Some(Value::array(kept)), lost }
                    }
                }
            }
            Value::Object(fields) => {
                let Some(kind) = fields.get("type") else { return Part::unless(value, self.missing) };
                if value_reads(kind, self.missing) {
                    return Part::OUT;
                }
                let mut node = ValueMap::default();
                let mut lost = false;
                for (key, field) in fields.iter() {
                    let part = match key.as_str() == "children" || holds_nodes(field) || field.as_str().is_some() {
                        true => self.part(field),
                        false => Part::unless(field, self.missing),
                    };
                    if part.kept.is_none() && VISIBILITY.contains(&key.as_str()) {
                        return Part::OUT;
                    }
                    lost |= part.lost;
                    if let Some(kept) = part.kept {
                        node.insert(key.clone(), kept);
                    }
                }
                if lost {
                    node.insert("isLoading".into(), Value::Bool(true));
                }
                Part::kept(Value::object(node))
            }
            other => Part::kept(other.clone()),
        }
    }

    fn text(&mut self, value: &Value, text: &str) -> Part {
        let whole_config = text.starts_with("@config.") && BindingContext::binding_token_end(text, 0) == Some(text.len());
        if whole_config && !self.expanding.iter().any(|t| t.as_str() == text) {
            if let Some(held @ (Value::Object(_) | Value::Array(_))) = self.ctx.resolve_binding(text) {
                self.expanding.push(text.to_string());
                let part = self.part(&held);
                self.expanding.pop();
                return part;
            }
        }
        Part::unless(value, self.missing)
    }

    fn branch(&mut self, items: &[Value]) -> Part {
        if value_reads(&items[1], self.missing) {
            return Part::OUT;
        }
        match self.ctx.resolve_value_checked(&items[1]).ok().and_then(|held| held.as_bool()) {
            Some(true) => self.part(&items[2]),
            Some(false) => items.get(3).map_or_else(|| Part::kept(Value::Null), |other| self.part(other)),
            None => Part::OUT,
        }
    }
}

/// `content` as it can be drawn now; `None` when nothing of it can.
fn drawing_of(content: &Value, ctx: &BindingContext, missing: &[String]) -> Option<Value> {
    let pruned = Pruning { ctx, missing, expanding: Vec::new() }.part(content).kept?;
    let drawing = match ctx.resolve_value_checked(&pruned) {
        Ok(drawing) => drawing.into_owned(),
        Err(error) => {
            tracing::warn!(target: "almadar::kernel", %error, "awaited drawing did not resolve");
            return None;
        }
    };
    (drawing.as_str().is_some() || drawing.get_path("type").is_some()).then_some(drawing)
}

/// A payload's record taken field by field: a field that reads a missing value is missing, the others are known.
fn known_fields(payload: &Value, ctx: &BindingContext, missing: &[String]) -> (Value, Vec<String>) {
    let empty = || Value::object(ValueMap::default());
    let resolved = |value: &Value| (!value_reads(value, missing)).then(|| ctx.resolve_data_checked(value).ok().map(|v| v.into_owned())).flatten();
    match payload {
        Value::Null => (empty(), Vec::new()),
        Value::Object(fields) => {
            let mut known = ValueMap::default();
            let mut gone = Vec::new();
            for (key, value) in fields.iter() {
                match resolved(value) {
                    Some(value) => {
                        known.insert(key.clone(), value);
                    }
                    None => gone.push(format!("{ANSWER}.{}", key.as_str())),
                }
            }
            (Value::object(known), gone)
        }
        other => resolved(other).map_or_else(|| (empty(), vec![ANSWER.to_string()]), |value| (value, Vec::new())),
    }
}

impl crate::kernel::Turn<'_> {
    /// Each non-local trait a dispatch's local run executed, by its first firing (the web
    /// client kernel's `awaitingEntries`).
    pub(super) fn awaiting_of(&self, outcomes: &[(String, ProcessEventResult)]) -> Vec<AwaitingTrait> {
        let defs = self.program().trait_definitions.clone();
        let mut out: Vec<AwaitingTrait> = Vec::new();
        for (name, result) in outcomes {
            let Some(event) = result.event.as_ref().filter(|_| result.executed) else {
                continue;
            };
            if out.iter().any(|a| &a.trait_name == name) {
                continue;
            }
            let local = defs.get(name).is_some_and(|def| matches!(self.kernel().dispatch_mode_of(def), DispatchMode::HybridClientOnly));
            if local {
                continue;
            }
            out.push(self.awaiting_trait(name, event, result.previous_state.clone(), &result.entity_id, &result.payload));
        }
        out
    }

    /// The one lookup of what a server leg of `event` from `from` will draw.
    pub(super) fn awaiting_trait(&self, trait_name: &str, event: &str, from: String, row: &str, payload: &Value) -> AwaitingTrait {
        let renders = self.awaited_drawings(trait_name, event, &from, row, payload);
        AwaitingTrait { trait_name: trait_name.to_string(), event: event.to_string(), from, renders }
    }

    fn awaited_drawings(&self, trait_name: &str, event: &str, from: &str, row: &str, payload: &Value) -> Vec<AwaitedDrawing> {
        let mut walk = Walk {
            now: self.stamp_now(),
            residence: core::cell::OnceCell::new(),
            evaluator: Evaluator::new(),
            states: HashMap::new(),
            entities: HashMap::new(),
            visited: HashSet::new(),
            ready: VecDeque::new(),
            later: VecDeque::new(),
            wave: 0,
            drawn: Vec::new(),
        };
        // An instance not held yet starts where its step would create it.
        if !from.is_empty() {
            walk.states.insert(trait_name.to_string(), from.to_string());
        }
        let payload = match payload {
            Value::Null => Value::object(ValueMap::default()),
            other => other.clone(),
        };
        walk.ready.push_back(Item::Direct(Delivery {
            trait_name: trait_name.to_string(),
            event: event.to_string(),
            payload,
            missing: Vec::new(),
            row: row.to_string(),
            origin: None,
        }));
        loop {
            while let Some(item) = walk.ready.pop_front() {
                match item {
                    Item::Direct(delivery) => self.follow_delivery(&mut walk, delivery),
                    Item::Emit(raised) => self.follow_emit(&mut walk, raised),
                }
            }
            if walk.later.is_empty() {
                break;
            }
            core::mem::swap(&mut walk.ready, &mut walk.later);
            walk.wave += 1;
        }
        walk.drawn
            .into_iter()
            .filter_map(|d| d.drawing.map(|drawing| AwaitedDrawing { trait_name: d.trait_name, slot: d.slot, drawing }))
            .collect()
    }

    fn entity_residence(&self) -> Residence {
        Residence::of_entities(self.program().entity_definitions.values()).with_operator_sites(Arc::clone(&self.program().operator_sites))
    }

    fn walk_state(&self, walk: &Walk, def: &TraitDefinition, row: &str) -> Option<String> {
        walk.states
            .get(&def.name)
            .cloned()
            .or_else(|| self.held_state(&def.name, row).map(|held| held.current_state.to_string()))
            .or_else(|| StateMachineCore::get_trait_initial_state(def).map(str::to_string))
    }

    fn walk_frame_key(&self, def: &TraitDefinition) -> String {
        self.kernel().frame_key_for(&def.name, def.linked_entity.as_deref().unwrap_or(&def.name)).into_owned()
    }

    /// The `@entity` of `def`'s instance as this walk has it: as held, then what the walk `set`. An instance the program or a
    /// row owns may have run elsewhere: until it is held here, none of its `@entity` is known.
    fn walk_held(&self, walk: &Walk, def: &TraitDefinition, row: &str) -> Held {
        let key = self.walk_frame_key(def);
        walk.entities.get(&key).cloned().unwrap_or_else(|| {
            let known = self.kernel().owner_class(&def.name) == super::owners::OwnerClass::Session || self.held_state(&def.name, row).is_some();
            Held {
                entity: self.held_entity_under(&key, &def.name, def.linked_entity.as_deref().unwrap_or(&def.name), row),
                missing: if known { Vec::new() } else { self.fields_of(def.linked_entity.as_deref().unwrap_or(&def.name)) },
            }
        })
    }

    fn fields_of(&self, entity: &str) -> Vec<String> {
        self.program().entity_definitions.get(entity).map_or_else(|| vec!["entity".to_string()], |decl| decl.fields.iter().filter_map(|field| field.name.as_ref()).map(|name| format!("entity.{name}")).collect())
    }

    fn walk_ctx(&self, walk: &Walk, def: &TraitDefinition, at: At<'_>) -> BindingContext {
        let At { row, state, payload, user, entity } = at;
        let mut ctx = BindingContext::for_step(self.step_facts(def, Some(row), state, payload.clone(), user, walk.now)).build();
        self.apply_viewer_i18n(&mut ctx);
        self.meter(&mut ctx);
        if let Some(capture) = self.composed_of(&def.name, row) {
            ctx.set_callsite_payload(capture.payload);
        }
        if !entity.is_null() {
            ctx.set_entity_shared(entity.clone());
        }
        ctx
    }

    fn follow_delivery(&self, walk: &mut Walk, delivery: Delivery) {
        let Delivery { trait_name, event, payload, missing, row, origin } = delivery;
        let Some(def) = self.program().trait_definitions.get(&trait_name).cloned() else { return };
        let Some(state) = self.walk_state(walk, &def, &row) else { return };
        if !walk.visited.insert((trait_name.clone(), event.clone(), state.clone(), origin)) {
            return;
        }
        let Ok(user) = self.arm_user_value(Some(&trait_name), def.declared_step_owner()) else { return };
        let Held { entity, missing: mut unread } = self.walk_held(walk, &def, &row);
        unread.extend(missing);
        let mut ctx = self.walk_ctx(walk, &def, At { row: &row, state: &state, payload: &payload, user: &user, entity: &entity });
        let _steps = self.enter_unit_steps(&trait_name, &event, &row);
        unread.extend(forwarding_knobs(&ctx, &unread));
        let mut chosen = None;
        for (index, transition) in StateMachineCore::arms(&def.state_machine, &state, &event) {
            let Some(guard) = &transition.guard else {
                chosen = Some((index, transition));
                break;
            };
            if expr_reads(guard, &unread) {
                return;
            }
            match self.guard_passes(guard, &ctx) {
                Ok(true) => {
                    chosen = Some((index, transition));
                    break;
                }
                Ok(false) => {}
                Err(_) => return,
            }
        }
        let Some((index, transition)) = chosen else { return };
        walk.states.insert(trait_name.clone(), transition.to.clone());
        ctx.set_state(Value::string(transition.to.clone()));
        let mut arm = Arm { trait_name: &trait_name, row: &row, index, raised: 0, user, entity, missing: unread };
        for effect in transition.effects.iter().flatten() {
            self.follow_effect(walk, &mut arm, effect, &mut ctx);
        }
        let key = self.walk_frame_key(&def);
        walk.entities.insert(key, Held { entity: arm.entity, missing: below_root(&arm.missing, "entity") });
    }

    fn follow_effect(&self, walk: &mut Walk, arm: &mut Arm<'_>, expr: &SExpression, ctx: &mut BindingContext) {
        let Some(items) = expr.as_array() else { return };
        let holds = |walk: &Walk, arm: &Arm<'_>, cond: &SExpression, ctx: &BindingContext| match expr_reads(cond, &arm.missing) {
            true => None,
            false => walk.evaluator.evaluate(cond, ctx).ok().and_then(|v| v.boolean().ok()),
        };
        match items.first().and_then(SExpression::as_str) {
            Some("do") => {
                for body in &items[1..] {
                    self.follow_effect(walk, arm, body, ctx);
                }
            }
            Some("if") => {
                let Some(holds) = items.get(1).and_then(|cond| holds(walk, arm, cond, ctx)) else { return };
                if let Some(branch) = items.get(if holds { 2 } else { 3 }) {
                    self.follow_effect(walk, arm, branch, ctx);
                }
            }
            Some("when") => {
                if items.get(1).and_then(|cond| holds(walk, arm, cond, ctx)) == Some(true) {
                    for body in &items[2..] {
                        self.follow_effect(walk, arm, body, ctx);
                    }
                }
            }
            Some("let") => self.follow_let(walk, arm, items, ctx),
            _ => self.follow_leaf(walk, arm, expr, ctx),
        }
    }

    fn follow_let(&self, walk: &mut Walk, arm: &mut Arm<'_>, items: &[SExpression], ctx: &mut BindingContext) {
        let pairs: Vec<(&str, &SExpression)> = items
            .get(1)
            .and_then(SExpression::as_array)
            .into_iter()
            .flatten()
            .filter_map(|binding| match binding.as_array().map(Vec::as_slice) {
                Some([name, value, ..]) => name.as_str().map(|name| (name, value)),
                _ => None,
            })
            .collect();
        let named = |path: &str| pairs.iter().any(|(name, _)| root_of(path) == *name);
        let shadowed: Vec<String> = arm.missing.iter().filter(|m| named(m)).cloned().collect();
        arm.missing.retain(|m| !named(m));
        let mut child = ctx.child();
        for (name, value) in &pairs {
            let held = (!expr_reads(value, &arm.missing)).then(|| walk.evaluator.evaluate(value, &child).ok()).flatten();
            match held {
                Some(held) => {
                    child.set_local(*name, held);
                }
                None => arm.missing.push((*name).to_string()),
            }
        }
        for body in items.iter().skip(2) {
            self.follow_effect(walk, arm, body, &mut child);
        }
        arm.missing.retain(|m| !named(m));
        arm.missing.extend(shadowed);
        if !arm.entity.is_null() {
            ctx.set_entity_shared(arm.entity.clone());
        }
    }

    fn follow_leaf(&self, walk: &mut Walk, arm: &mut Arm<'_>, expr: &SExpression, ctx: &mut BindingContext) {
        let Ok(Some(effect)) = self.parsed_leaf_effect(expr) else { return };
        match &*effect {
            Effect::RenderUi { slot, content } => {
                if content.is_null() || string_reads(slot, &arm.missing) {
                    return;
                }
                let Ok(slot) = resolve_render_slot(slot.clone(), ctx) else { return };
                if let Some(drawing) = drawing_of(content, ctx, &arm.missing) {
                    walk.draw(arm.trait_name, slot, drawing);
                }
            }
            Effect::Emit { event, payload } => {
                if string_reads(event, &arm.missing) {
                    return;
                }
                let Ok(event) = resolve_emit_event(event.clone(), ctx) else { return };
                let (payload, gone) = known_fields(payload, ctx, &arm.missing);
                let raised = arm.raise(event, payload, gone);
                walk.ready.push_back(Item::Emit(raised));
            }
            Effect::Set { path, value } => self.follow_set(walk, arm, (expr, &*effect, path.as_str(), value), ctx),
            // Only a read is drawn ahead: what any other effect leads to says it succeeded, and that is not known yet.
            Effect::Fetch { emit, .. } => {
                let Some(success) = emit.as_ref().and_then(|routes| routes.success.as_ref()) else { return };
                let Some(operator) = expr.as_array().and_then(|items| items.first()).and_then(SExpression::as_str) else { return };
                if effect_site(operator, expr.arguments().unwrap_or_default(), walk.residence.get_or_init(|| self.entity_residence())) == RunsOn::Client {
                    return;
                }
                let Ok(event) = resolve_emit_event(success.clone(), ctx) else { return };
                let raised = arm.raise(event, Value::object(ValueMap::default()), vec![ANSWER.to_string()]);
                walk.later.push_back(Item::Emit(raised));
            }
            _ => {}
        }
    }

    fn follow_set(&self, walk: &Walk, arm: &mut Arm<'_>, set: (&SExpression, &Effect, &str, &Value), ctx: &mut BindingContext) {
        let (expr, effect, path, value) = set;
        let written = path.strip_prefix('@').unwrap_or(path);
        let written = if root_of(written) == "entity" { written.to_string() } else { format!("entity.{written}") };
        let field = written.strip_prefix("entity.").unwrap_or(&written);
        let held = (!value_reads(value, &arm.missing))
            .then(|| {
                let source = expr.arguments().and_then(|args| args.get(1));
                set_value(
                    SetValue { effect, path, value, source, ctx, evaluator: &walk.evaluator },
                    &mut Vec::new(),
                    || self.effect_site(),
                )
            })
            .flatten();
        let stored = held.and_then(|held| match field.split_once('.') {
            None => Some((field.to_string(), held)),
            Some((top, rest)) => {
                let parent = arm.entity.get_path_owned(top).unwrap_or(Value::Null);
                write_nested(parent, rest, held).ok().map(|updated| (top.to_string(), updated))
            }
        });
        let Some((top, stored)) = stored else {
            arm.missing.push(written);
            arm.missing.extend(forwarding_knobs(ctx, &arm.missing));
            return;
        };
        if arm.entity.is_null() {
            arm.entity = SharedEntity::empty_object();
        }
        arm.entity.set_field(top, stored);
        arm.missing.retain(|m| *m != written && !below(m, &written));
        ctx.set_entity_shared(arm.entity.clone());
    }

    /// The deliveries one emit makes: the emitter's own arm, then each listener the cascade would hand it to, a browser-run
    /// one included since nothing has been delivered to it. A keyed listener's row is not known before it runs.
    fn follow_emit(&self, walk: &mut Walk, raised: Raised) {
        let Raised { trait_name, event, payload, row, origin, missing, user, entity, entity_missing } = raised;
        walk.ready.push_back(Item::Direct(Delivery {
            trait_name: trait_name.clone(),
            event: event.clone(),
            payload: payload.clone(),
            missing: missing.clone(),
            row: row.clone(),
            origin: origin.clone(),
        }));
        let source = self.kernel().emit_source_on(&trait_name, &row);
        let listeners = self.on_open_page(&event, self.kernel().local_only(self.program().listeners.matching(&event, &source)));
        let listener_row = if source.instance_key.is_some() { RUNTIME_SINGLETON.to_string() } else { row };
        let read_by_with: Vec<String> = missing.iter().chain(&entity_missing).cloned().collect();
        for listener in listeners.into_iter().filter(|l| l.key.is_none()) {
            let Some(def) = self.program().trait_definitions.get(&listener.trait_name).cloned() else { continue };
            if let Some(guard) = listener.guard.as_deref() {
                let Some(state) = self.walk_state(walk, &def, &listener_row) else { continue };
                let Ok(viewer) = self.arm_user_value(None, None) else { continue };
                let held = self.walk_held(walk, &def, &listener_row);
                let mut read: Vec<String> = missing.iter().chain(&held.missing).cloned().collect();
                let ctx = self.walk_ctx(walk, &def, At { row: &listener_row, state: &state, payload: &payload, user: &viewer, entity: &held.entity });
                read.extend(forwarding_knobs(&ctx, &read));
                if expr_reads(guard, &read) || !matches!(self.guard_passes(guard, &ctx), Ok(true)) {
                    continue;
                }
            }
            let (mapped, gone) = match listener.payload_mapping.as_deref() {
                None => (payload.clone(), missing.clone()),
                Some(mapping) => self.walk_mapping(walk, &def, mapping, &payload, (&user, &entity), &read_by_with),
            };
            walk.ready.push_back(Item::Direct(Delivery {
                trait_name: listener.trait_name,
                event: listener.triggers,
                payload: mapped,
                missing: gone,
                row: listener_row.clone(),
                origin: origin.clone(),
            }));
        }
    }

    fn walk_mapping(
        &self,
        walk: &Walk,
        def: &TraitDefinition,
        mapping: &SObject,
        payload: &Value,
        emitter: (&Value, &SharedEntity),
        missing: &[String],
    ) -> (Value, Vec<String>) {
        let mut ctx = self.mapping_context(payload, Some((emitter.0, emitter.1.to_value())));
        let config = self.step_config(def, &ctx.user, None);
        ctx.set_config(config);
        let mut mapped = ValueMap::default();
        let mut gone = Vec::new();
        for (key, expr) in mapping {
            match (!expr_reads(expr, missing)).then(|| walk.evaluator.evaluate(expr, &ctx).ok()).flatten() {
                Some(value) => {
                    mapped.insert(key.to_string().into(), value);
                }
                None => gone.push(format!("{ANSWER}.{key}")),
            }
        }
        (Value::object(mapped), gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::{json, Value as Json};

    fn kernel(traits: Json) -> Arc<RuntimeKernel> {
        let placed: Vec<Json> = traits.as_array().into_iter().flatten().map(|t| json!({ "ref": t["name"] })).collect();
        placed_kernel(traits, json!([{ "name": "Home", "path": "/", "traits": placed }]))
    }

    fn placed_kernel(traits: Json, pages: Json) -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Shelf", "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string" }, { "name": "rows", "type": "string", "default": "none yet" } ] },
                "traits": traits,
                "pages": pages
            }, {
                "name": "People", "traits": [], "pages": [],
                "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }
            }]
        }))
        .unwrap();
        let environment = RuntimeEnvironment::Client;
        let kernel = RuntimeKernel::new(
            environment,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            crate::config::KernelConfig { environment, ..crate::support::config() },
        );
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn machine(transitions: Json) -> Json {
        json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions })
    }

    fn arm(event: &str, effects: Json) -> Json {
        json!({ "from": "idle", "to": "idle", "event": event, "effects": effects })
    }

    fn fetch() -> Json {
        json!(["fetch", "Shelf", { "emit": { "success": "GOT", "failure": "FAILED" } }])
    }

    fn render(content: Json) -> Json {
        json!(["render-ui", "main", content])
    }

    fn one_trait(transitions: Json) -> Arc<RuntimeKernel> {
        kernel(json!([{ "name": "Desk", "linkedEntity": "Shelf", "stateMachine": machine(transitions),
            "config": { "mode": { "type": "string", "default": "cards" }, "look": { "type": "string", "default": ["if", "@payload.ok", "hidden", ""] } } }]))
    }

    /// `(trait, slot, drawing)` of what `trait_name`'s INIT will draw.
    fn drawn(kernel: &RuntimeKernel, trait_name: &str) -> Vec<(String, String, Json)> {
        kernel
            .program_turn()
            .awaiting_trait(trait_name, "INIT", String::new(), RUNTIME_SINGLETON, &Value::Null)
            .renders
            .into_iter()
            .map(|r| (r.trait_name, r.slot, serde_json::to_value(&r.drawing).unwrap()))
            .collect()
    }

    fn only(kernel: &RuntimeKernel, trait_name: &str) -> Json {
        let mut drawings = drawn(kernel, trait_name);
        assert_eq!(drawings.len(), 1, "{drawings:?}");
        drawings.remove(0).2
    }

    #[test]
    fn a_prop_that_reads_the_answer_is_left_out_and_its_node_says_it_is_loading() {
        let kernel = one_trait(json!([
            arm("INIT", json!([fetch()])),
            arm("GOT", json!([render(json!({ "type": "data-table", "title": "Notes", "columns": ["name"], "items": "@payload.data" }))])),
            arm("FAILED", json!([render(json!({ "type": "error-state", "title": "Failed" }))])),
        ]));
        assert_eq!(only(&kernel, "Desk"), json!({ "type": "data-table", "title": "Notes", "columns": ["name"], "isLoading": true }));
    }

    #[test]
    fn a_list_mapped_over_the_answer_is_left_out_and_its_container_says_it_is_loading() {
        let rows = json!(["array/map", "@payload.data", ["fn", "r", { "type": "text", "content": "@r.name" }]]);
        let kernel = one_trait(json!([
            arm("INIT", json!([fetch()])),
            arm("GOT", json!([render(json!({ "type": "stack", "children": [{ "type": "heading", "content": "Notes" }, rows] }))])),
        ]));
        assert_eq!(
            only(&kernel, "Desk"),
            json!({ "type": "stack", "isLoading": true, "children": [{ "type": "heading", "content": "Notes" }] })
        );
    }

    #[test]
    fn a_guard_that_reads_the_answer_draws_nothing() {
        let kernel = one_trait(json!([
            arm("INIT", json!([fetch()])),
            { "from": "idle", "to": "idle", "event": "GOT", "guard": [">", ["array/len", "@payload.data"], 0],
              "effects": [render(json!({ "type": "heading", "content": "Notes" }))] },
        ]));
        assert!(drawn(&kernel, "Desk").is_empty());
    }

    #[test]
    fn a_guard_on_config_decides_the_arm() {
        let shows = |mode: &str| {
            json!({ "from": "idle", "to": "idle", "event": "GOT", "guard": ["=", "@config.mode", mode],
              "effects": [render(json!({ "type": "heading", "content": mode }))] })
        };
        let kernel = one_trait(json!([arm("INIT", json!([fetch()])), shows("table"), shows("cards")]));
        assert_eq!(only(&kernel, "Desk")["content"], "cards");
    }

    #[test]
    fn two_different_drawings_of_one_wait_draw_nothing() {
        let kernel = one_trait(json!([
            arm("INIT", json!([fetch()])),
            arm("GOT", json!([render(json!({ "type": "heading", "content": "a" })), render(json!({ "type": "heading", "content": "b" }))])),
        ]));
        assert!(drawn(&kernel, "Desk").is_empty());
    }

    #[test]
    fn a_cycle_of_emits_ends() {
        let kernel = one_trait(json!([
            arm("INIT", json!([["emit", "PING", {}]])),
            arm("PING", json!([["emit", "PONG", {}], fetch()])),
            arm("PONG", json!([["emit", "PING", {}]])),
            arm("GOT", json!([["emit", "PING", {}]])),
        ]));
        assert!(drawn(&kernel, "Desk").is_empty());
    }

    /// std-browse's shape: the model emits a scene, the view has an arm per phase.
    fn browse(phases: &[&str]) -> Arc<RuntimeKernel> {
        let scene = |phase: &str, rows: Json| json!(["emit", "SCENE", { "phase": phase, "rows": rows }]);
        let shown: Vec<Json> = phases
            .iter()
            .chain(&["empty", "failed", "refused"])
            .map(|phase| {
                json!(["when", ["=", "@payload.phase", phase],
                    render(json!({ "type": "data-table", "title": phase, "columns": ["name"], "items": "@payload.rows" }))])
            })
            .collect();
        kernel(json!([
            { "name": "Model", "linkedEntity": "Shelf", "stateMachine": machine(json!([
                arm("INIT", json!([scene("opening", json!([])), fetch()])),
                arm("GOT", json!([scene("loaded", json!("@payload.data"))])),
            ])) },
            { "name": "View", "linkedEntity": "Shelf",
              "listens": [{ "event": "SCENE", "triggers": "SCENE", "source": { "kind": "trait", "trait": "Model" } }],
              "stateMachine": machine(json!([arm("SCENE", Json::Array(shown))])) },
        ]))
    }

    #[test]
    fn the_opening_scene_is_drawn_when_it_draws() {
        let drawing = only(&browse(&["opening", "loaded"]), "Model");
        assert_eq!(drawing, json!({ "type": "data-table", "title": "opening", "columns": ["name"], "items": [] }));
    }

    #[test]
    fn the_loaded_scene_is_drawn_when_the_opening_draws_nothing() {
        let drawing = only(&browse(&["loaded"]), "Model");
        assert_eq!(drawing, json!({ "type": "data-table", "title": "loaded", "columns": ["name"], "isLoading": true }));
    }

    #[test]
    fn what_a_save_or_a_call_leads_to_is_not_drawn_before_it_is_answered() {
        let verified = render(json!({ "type": "heading", "content": "Email verified" }));
        for effect in [
            json!(["persist", "create", "Shelf", { "rows": "x" }, { "emit": { "success": "GOT", "failure": "FAILED" } }]),
            json!(["call-service", "mail", "verify", { "emit": { "success": "GOT", "failure": "FAILED" } }]),
        ] {
            let kernel = one_trait(json!([arm("INIT", json!([effect])), arm("GOT", json!([verified]))]));
            assert!(drawn(&kernel, "Desk").is_empty(), "{effect}");
        }
        let read = one_trait(json!([arm("INIT", json!([fetch()])), arm("GOT", json!([render(json!({ "type": "heading", "content": "Notes" }))]))]));
        assert_eq!(only(&read, "Desk")["content"], "Notes");
    }

    fn shown_with(prop: &str, value: Json) -> Json {
        let kernel = one_trait(json!([
            arm("INIT", json!([fetch()])),
            arm("GOT", json!([render(json!({ "type": "stack", "children": [
                { "type": "heading", "content": "Notes" }, { "type": "alert", "title": "Paid", prop: value }] }))])),
        ]));
        only(&kernel, "Desk")["children"].clone()
    }

    #[test]
    fn a_part_whose_look_hangs_on_the_answer_is_left_out() {
        let heading = json!({ "type": "heading", "content": "Notes" });
        let hides = json!(["if", ["=", "@payload.url", ""], "hidden", ""]);
        for (prop, value) in [
            ("className", hides.clone()),
            ("className", json!(["str/concat", "mt-2 ", hides])),
            ("hidden", json!(["=", ["array/len", "@payload.data"], 0])),
            ("className", json!("@config.look")),
        ] {
            assert_eq!(shown_with(prop, value.clone()), json!([heading]), "{prop} {value}");
        }
    }

    #[test]
    fn control_a_part_that_only_shows_the_answer_stays_and_loads() {
        for (prop, value) in [
            ("message", json!("@payload.url")),
            ("message", json!(["if", "@payload.ok", "Paid in full", "Open"])),
            ("disabled", json!(["=", "@payload.url", ""])),
        ] {
            assert_eq!(shown_with(prop, value.clone())[1], json!({ "type": "alert", "title": "Paid", "isLoading": true }), "{value}");
        }
        assert_eq!(shown_with("className", json!(["if", ["=", "@config.mode", "cards"], "mt-2", "hidden"]))[1]["className"], "mt-2");
        assert_eq!(shown_with("isLoading", json!(["=", "@payload.url", ""]))[1], json!({ "type": "alert", "title": "Paid", "isLoading": true }));
    }

    #[test]
    fn a_knob_that_forwards_the_answer_is_missing_too() {
        let made = |guarded: bool| {
            let mut got = arm("GOT", json!([render(json!({ "type": "data-table", "title": "Notes", "items": "@config.items" }))]));
            if guarded {
                got["guard"] = json!(["=", ["array/len", "@config.items"], 0]);
            }
            kernel(json!([{ "name": "Desk", "linkedEntity": "Shelf", "stateMachine": machine(json!([arm("INIT", json!([fetch()])), got])),
                "config": { "items": { "type": "[object]", "default": "@payload.data" } } }]))
        };
        assert_eq!(only(&made(false), "Desk"), json!({ "type": "data-table", "title": "Notes", "isLoading": true }));
        assert!(drawn(&made(true), "Desk").is_empty());
    }

    #[test]
    fn a_guard_on_the_viewer_waits_for_who_it_is_as_the_step_does() {
        use crate::kernel::page_circuit::HostCredential;
        let member = json!(["!=", "@user.role", "anonymous"]);
        let heading = |text: &str| render(json!({ "type": "heading", "content": text }));
        let guarded = |mut arm: Json| {
            arm["guard"] = member.clone();
            arm
        };
        let on_arm = json!([{ "name": "Model", "linkedEntity": "Shelf",
            "stateMachine": machine(json!([arm("INIT", json!([fetch()])), guarded(arm("GOT", json!([heading("members")]))), arm("GOT", json!([heading("everyone")]))])) }]);
        let on_listen = json!([
            { "name": "Model", "linkedEntity": "Shelf", "stateMachine": machine(json!([arm("INIT", json!([fetch()])), arm("GOT", json!([["emit", "SCENE", {}]]))])) },
            { "name": "View", "linkedEntity": "Shelf", "stateMachine": machine(json!([arm("SCENE", json!([heading("members")]))])),
              "listens": [guarded(json!({ "event": "SCENE", "triggers": "SCENE", "source": { "kind": "trait", "trait": "Model" } }))] },
        ]);
        let shown = |traits: &Json, credential| -> Vec<String> {
            let kernel = kernel(traits.clone());
            kernel.set_host_credential(credential);
            let renders = kernel.host_turn(Some("tab-a")).awaiting_trait("Model", "INIT", String::new(), RUNTIME_SINGLETON, &Value::Null).renders;
            renders.iter().filter_map(|r| r.drawing.get_path("content").and_then(|text| text.as_str().map(str::to_string))).collect()
        };
        for credential in [HostCredential::Held, HostCredential::Absent] {
            assert_eq!(shown(&on_arm, credential.clone()), ["everyone"]);
            assert!(shown(&on_listen, credential).is_empty());
        }
    }

    /// Every part of `ahead` is in `real`, in the same order, and says the same; what it lacks it says is loading.
    fn agrees(ahead: &Json, real: &Json, at: &str) {
        match (ahead, real) {
            (Json::Object(ahead), Json::Object(real)) => {
                for (key, value) in ahead.iter().filter(|(key, _)| *key != "isLoading") {
                    agrees(value, real.get(key).unwrap_or_else(|| panic!("{at}.{key} is not in the real drawing")), &format!("{at}.{key}"));
                }
                assert!(real.keys().all(|key| ahead.contains_key(key)) || ahead.get("isLoading") == Some(&json!(true)), "{at} lacks a part and does not say so");
            }
            (Json::Array(ahead), Json::Array(real)) if ahead.iter().any(Json::is_object) => {
                let mut rest = real.iter();
                for part in ahead {
                    let same = rest.find(|r| r["type"] == part["type"]).unwrap_or_else(|| panic!("{at}: {part} is not in the real drawing"));
                    agrees(part, same, at);
                }
            }
            _ => assert_eq!(ahead, real, "{at}"),
        }
    }

    /// EXEC-RENDER-12.
    #[test]
    fn what_is_drawn_ahead_is_part_of_what_the_step_draws() {
        let kernel = one_trait(json!([
            arm("INIT", json!([fetch()])),
            { "from": "idle", "to": "idle", "event": "GOT", "guard": ["=", "@config.mode", "table"], "effects": [render(json!({ "type": "heading", "content": "no" }))] },
            arm("GOT", json!([
                ["set", "@entity.rows", ["array/len", "@payload.data"]],
                ["let", [["mode", "@config.mode"], ["count", ["array/len", "@payload.data"]]],
                    ["when", ["=", "@mode", "cards"], render(json!({ "type": "stack", "children": [
                        { "type": "heading", "content": ["str/concat", "Notes as ", "@mode"] },
                        { "type": "stat-display", "label": "In all", "value": "@count" },
                        { "type": "alert", "title": "Empty", "className": ["if", ["=", "@count", 0], "", "hidden"] },
                        { "type": "data-table", "columns": ["name"], "items": "@payload.data" }] }))]],
            ])),
        ]));
        let ahead = only(&kernel, "Desk");
        let answer = from_json_value(&json!({ "data": [{ "id": "a", "name": "one" }] })).unwrap();
        let outcomes = kernel.program_turn().dispatch("Desk", None, "GOT", answer).unwrap();
        let real = crate::effects::response::EventResponse::from_process_results(&outcomes, "Desk", "GOT")
            .client_effects()
            .iter()
            .find_map(|e| match e {
                orbital_core_base::client_effect::ClientEffect::RenderUi { config, .. } => config.as_ref().map(|config| serde_json::to_value(config).unwrap()),
                _ => None,
            })
            .expect("the step draws");
        assert_eq!(ahead["children"].as_array().map(Vec::len), Some(3));
        agrees(&ahead, &real, "main");
    }

    #[test]
    fn a_state_the_program_owns_is_not_known_until_it_is_held() {
        let shows = json!([{ "name": "Board", "linkedEntity": "Shelf", "stateMachine": machine(json!([
            arm("INIT", json!([render(json!({ "type": "stat-display", "label": "Rows", "value": "@entity.rows" }))]))])) }]);
        let boot = json!([{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Board" }] },
            { "name": "Home", "path": "/", "traits": [] }]);
        assert_eq!(only(&placed_kernel(shows.clone(), boot.clone()), "Board"), json!({ "type": "stat-display", "label": "Rows", "isLoading": true }));
        assert_eq!(only(&kernel(shows), "Board")["value"], "none yet");
        let sets = json!([{ "name": "Board", "linkedEntity": "Shelf", "stateMachine": machine(json!([
            arm("INIT", json!([["set", "@entity.rows", "three"], render(json!({ "type": "stat-display", "label": "Rows", "value": "@entity.rows" }))]))])) }]);
        assert_eq!(only(&placed_kernel(sets, boot), "Board"), json!({ "type": "stat-display", "label": "Rows", "value": "three" }));
    }

    #[test]
    fn following_the_chain_writes_nothing() {
        let kernel = one_trait(json!([
            arm("INIT", json!([["set", "@entity.rows", "walked"], fetch()])),
            arm("GOT", json!([["set", "@entity.rows", "@payload.data"], render(json!({ "type": "heading", "content": "@entity.rows" }))])),
        ]));
        let held = || {
            let turn = kernel.program_turn();
            (turn.get_state("Desk", None).map(|s| s.current_state.to_string()), turn.snapshot_trait("Desk", None).entity)
        };
        let before = held();
        assert_eq!(only(&kernel, "Desk"), json!({ "type": "heading", "isLoading": true }));
        assert_eq!(held(), before);
    }
}
