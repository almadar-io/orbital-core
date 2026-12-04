//! The fields of each frame the browser reads (EXEC-DIST-8): what a session's delta sends it of a frame. Built once
//! per registration from the trait definitions; `client_view` narrows a delta's ops to it.

use super::*;
use crate::effects::frame_delta::{FrameDelta, FrameOp};
use orbital_core_base::runs_on::{effect_site, Residence, RunsOn};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::schema::types::{split_event_address, ListenSource};

const LIFECYCLE: [&str; 4] = ["INIT", "LOAD", "$MOUNT", "$UNMOUNT"];

/// What the browser can use of a program, built once per registration: the fields it reads of each frame key, and
/// the events some effect's pattern prop names (`client_view` keeps such an emit).
pub(super) struct BrowserFacts {
    pub(super) reads: HashMap<String, BrowserFields>,
    pub(super) pattern_events: HashSet<String>,
    /// Each (trait, event) step the browser can run: what a client may send a server trait (G-CROSS-959).
    pub(super) steps: HashSet<(String, String)>,
    /// Each declared external input as (trait, event): a request names its trait anywhere in the program.
    pub(super) inputs: HashSet<(String, String)>,
}

/// The fields of a frame the browser reads.
#[derive(Debug, Clone, PartialEq)]
pub enum BrowserFields {
    All,
    Named(HashSet<String>),
}

impl BrowserFields {
    pub(super) fn keeps(&self, field: &str) -> bool {
        match self {
            Self::All => true,
            Self::Named(names) => field == "id" || names.contains(field),
        }
    }

    fn union(&mut self, other: &Self) {
        match (&mut *self, other) {
            (Self::All, _) => {}
            (_, Self::All) => *self = Self::All,
            (Self::Named(held), Self::Named(more)) => held.extend(more.iter().cloned()),
        }
    }
}

/// What the browser-site part of an expression reads of `@entity` and which events it names.
#[derive(Default)]
struct Part {
    reads: HashSet<String>,
    whole: bool,
    /// Events the part emits or routes a completion to, on its own trait.
    emits: Vec<String>,
    /// An emit whose event is an expression.
    any_emit: bool,
}

impl Part {
    fn fields(&self) -> BrowserFields {
        if self.whole {
            BrowserFields::All
        } else {
            BrowserFields::Named(self.reads.clone())
        }
    }

    /// Every `@entity` token in `text`, by the binding grammar (`@` root, then `.field`): a bare `@entity` is the
    /// whole row.
    fn read_text(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        for (at, _) in text.match_indices("@entity") {
            if at > 0 && ident(bytes[at - 1]) {
                continue;
            }
            let rest = &bytes[at + "@entity".len()..];
            match rest.first() {
                Some(b) if ident(*b) => {}
                Some(b'.') if rest.get(1).is_some_and(|b| ident(*b)) => {
                    let len = rest[1..].iter().take_while(|b| ident(**b)).count();
                    self.reads.insert(String::from_utf8_lossy(&rest[1..1 + len]).into_owned());
                }
                _ => self.whole = true,
            }
        }
    }

    /// The browser part of `expr`: a server-site effect is the host's, its arguments and routes unread here.
    fn walk(&mut self, expr: &SExpression, residence: &Residence) {
        match expr {
            SExpression::String(text) => self.read_text(text),
            SExpression::Array(items) => {
                let head = items.first().and_then(SExpression::as_str);
                if let Some(op) = head {
                    if op != "render-ui" && effect_site(op, &items[1..], residence) == RunsOn::Server {
                        return;
                    }
                }
                let skip = match (head, items.get(1)) {
                    (Some("set"), Some(SExpression::String(target))) if target.starts_with("@entity") => {
                        // The browser holds what a step it runs writes, so a carried row keeps that field (seed_leg).
                        self.read_text(target);
                        2
                    }
                    (Some("emit"), Some(SExpression::String(event))) if !event.starts_with('@') => {
                        self.emits.push(event.to_string());
                        2
                    }
                    (Some("emit"), Some(_)) => {
                        self.any_emit = true;
                        1
                    }
                    _ => 0,
                };
                items.iter().skip(skip).for_each(|item| self.walk(item, residence));
            }
            SExpression::Object(fields) => {
                if let Some(SExpression::Object(routes)) = fields.get("emit") {
                    for route in routes.values() {
                        match route {
                            SExpression::String(event) if !event.starts_with('@') => self.emits.push(event.to_string()),
                            _ => self.any_emit = true,
                        }
                    }
                }
                fields.values().for_each(|value| self.walk(value, residence));
            }
            _ => {}
        }
    }
}

/// Every `render-ui` in `expr`, wherever it sits.
fn renders<'e>(expr: &'e SExpression, out: &mut Vec<&'e SExpression>) {
    match expr {
        SExpression::Array(items) => {
            if items.first().and_then(SExpression::as_str) == Some("render-ui") {
                out.push(expr);
                return;
            }
            items.iter().for_each(|item| renders(item, out));
        }
        SExpression::Object(fields) => fields.values().for_each(|value| renders(value, out)),
        _ => {}
    }
}

/// A `render-ui` whose tree is a binding (`@config.bodyContent`), directly or as an operand of an expression: its
/// controls are not literal in the IR, so every event of its trait is reachable (EXEC-DIST-8).
fn render_tree_is_bound(render: &SExpression) -> bool {
    fn bound(tree: &SExpression) -> bool {
        match tree {
            SExpression::Array(items) => items.iter().skip(1).any(bound),
            other => other.as_str().is_some_and(|text| text.starts_with('@')),
        }
    }
    match render {
        SExpression::Array(items) => items.get(2).is_some_and(bound),
        _ => false,
    }
}

/// The traits a render embeds as `@trait.<Name>` children.
fn embedded_traits(expr: &SExpression, out: &mut HashSet<String>) {
    match expr {
        SExpression::Array(items) => items.iter().for_each(|item| embedded_traits(item, out)),
        SExpression::Object(fields) => fields.values().for_each(|value| embedded_traits(value, out)),
        other => {
            if let Some(name) = other.as_str().and_then(|text| text.strip_prefix("@trait.")) {
                out.insert(name.to_string());
            }
        }
    }
}

fn listen_source_matches(source: Option<&ListenSource>, emitter: &str) -> bool {
    match source {
        None | Some(ListenSource::Any) => true,
        Some(ListenSource::Trait { trait_name, .. }) | Some(ListenSource::Orbital { trait_name, .. }) => trait_name == emitter,
    }
}

impl RuntimeKernel {
    /// What the browser can use of the program, built on first use after a registration.
    pub(super) fn browser_facts(&self) -> Arc<BrowserFacts> {
        if let Some(facts) = self.registry.browser_reads.read().as_ref() {
            return Arc::clone(facts);
        }
        let (reads, steps) = self.build_browser_reads();
        let inputs = self.external_inputs().into_iter().map(|i| (i.trait_name, i.event)).collect();
        let facts = Arc::new(BrowserFacts { reads, pattern_events: self.build_pattern_events(), steps, inputs });
        *self.registry.browser_reads.write() = Some(Arc::clone(&facts));
        facts
    }

    /// Whether a client may send `event` to `trait_name` of `orbital`: a step the browser can run (EXEC-DIST-8) or a
    /// declared external input (G-CROSS-959).
    pub(super) fn client_can_send(&self, trait_name: &str, event: &str) -> bool {
        let facts = self.browser_facts();
        let key = (trait_name.to_string(), event.to_string());
        facts.steps.contains(&key) || facts.inputs.contains(&key)
    }

    /// The refusal of a client's request for `event` to `trait_name`, or none when a client may send it (G-CROSS-959).
    /// One check for the client channel and for a `program/step` request played as a client.
    pub(crate) fn client_refusal(&self, trait_name: &str, event: &str) -> Option<EventResponse> {
        (!self.client_can_send(trait_name, event)).then(|| EventResponse::not_client_sendable(trait_name, event))
    }

    /// The events named by a pattern prop anywhere in a transition's or tick's effects.
    fn build_pattern_events(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        let mut dynamic = false;
        for def in self.registry.trait_definitions.read().values() {
            let transitions = def.state_machine.transitions.iter().flat_map(|t| t.effects.iter().flatten());
            let ticks = def.ticks.iter().flatten().flat_map(|t| t.effects.iter());
            for effect in transitions.chain(ticks) {
                if let Ok(json) = serde_json::to_value(effect) {
                    Self::pattern_event_props(&json, &mut out, &mut dynamic);
                }
            }
        }
        out
    }

    fn build_browser_reads(&self) -> (HashMap<String, BrowserFields>, HashSet<(String, String)>) {
        let defs: Vec<Arc<TraitDefinition>> = self.registry.trait_definitions.read().values().cloned().collect();
        let residence = Residence::of_entities(self.registry.entity_definitions.read().values());
        let client_run = |def: &TraitDefinition| self.dispatch_mode_of(def) != DispatchMode::PersistedAwaited;

        let mut ui_events: HashSet<String> = HashSet::new();
        let mut ui_of: HashMap<String, HashSet<String>> = HashMap::new();
        let mut embeds_of: HashMap<String, HashSet<String>> = HashMap::new();
        let mut every_event: HashSet<String> = HashSet::new();
        let mut render_reads: HashMap<String, Part> = HashMap::new();
        let mut steps: HashMap<String, Vec<(String, Part)>> = HashMap::new();
        // (emitter or None for any, event) -> (listener, triggered event)
        let mut listens: Vec<(Option<ListenSource>, String, String, String)> = Vec::new();
        for def in &defs {
            let mut painted = Part::default();
            let mut dynamic_ui = false;
            let mut found = Vec::new();
            for transition in &def.state_machine.transitions {
                transition.effects.iter().flatten().for_each(|e| renders(e, &mut found));
            }
            def.ticks.iter().flatten().flat_map(|t| t.effects.iter()).for_each(|e| renders(e, &mut found));
            for render in found {
                painted.walk(render, &residence);
                if render_tree_is_bound(render) {
                    dynamic_ui = true;
                }
                embedded_traits(render, embeds_of.entry(def.name.clone()).or_default());
                if let Ok(json) = serde_json::to_value(render) {
                    Self::pattern_event_props(&json, ui_of.entry(def.name.clone()).or_default(), &mut dynamic_ui);
                }
            }
            ui_events.extend(ui_of.get(&def.name).into_iter().flatten().cloned());
            if dynamic_ui {
                every_event.insert(def.name.clone());
            }
            render_reads.insert(def.name.clone(), painted);
            let held: Vec<(String, Part)> = def
                .state_machine
                .transitions
                .iter()
                .map(|transition| {
                    let mut part = Part::default();
                    transition.guard.iter().for_each(|g| part.walk(g, &residence));
                    transition.effects.iter().flatten().for_each(|e| part.walk(e, &residence));
                    transition.ensures.iter().flatten().for_each(|e| part.walk(e, &residence));
                    (transition.event.clone(), part)
                })
                .collect();
            steps.insert(def.name.clone(), held);
            for listen in def.listens.iter().flat_map(|l| l.iter()) {
                let (event, legacy) = split_event_address(&listen.event);
                let source = listen.source.clone().or(legacy);
                let triggers = listen.triggers.clone().unwrap_or_else(|| event.clone());
                listens.push((source, event, def.name.clone(), triggers));
            }
        }

        let mut reachable: HashSet<(String, String)> = HashSet::new();
        let mut work: Vec<(String, String)> = Vec::new();
        let mut reach = |trait_name: &str, event: &str, work: &mut Vec<(String, String)>| {
            if reachable.insert((trait_name.to_string(), event.to_string())) {
                work.push((trait_name.to_string(), event.to_string()));
            }
        };
        for def in &defs {
            let all = client_run(def) || every_event.contains(&def.name);
            for (event, _) in steps.get(&def.name).into_iter().flatten() {
                if all || LIFECYCLE.contains(&event.as_str()) || ui_events.contains(event) {
                    reach(&def.name, event, &mut work);
                }
            }
        }
        let mut emitted_any: HashSet<String> = HashSet::new();
        let mut client_ticks: Vec<(String, Part)> = Vec::new();
        for def in defs.iter().filter(|d| client_run(d)) {
            for tick in def.ticks.iter().flatten() {
                let mut part = Part::default();
                tick.guard.iter().for_each(|g| part.walk(g, &residence));
                tick.effects.iter().for_each(|e| part.walk(e, &residence));
                client_ticks.push((def.name.clone(), part));
            }
        }
        let mut follow = |emitter: &str, part: &Part, work: &mut Vec<(String, String)>, emitted_any: &mut HashSet<String>| {
            for event in &part.emits {
                reach(emitter, event, work);
                for (source, heard, listener, triggers) in &listens {
                    if heard == event && listen_source_matches(source.as_ref(), emitter) {
                        reach(listener, triggers, work);
                    }
                }
            }
            if part.any_emit && emitted_any.insert(emitter.to_string()) {
                for (event, _) in steps.get(emitter).into_iter().flatten() {
                    reach(emitter, event, work);
                }
                for (source, _, listener, triggers) in &listens {
                    if listen_source_matches(source.as_ref(), emitter) {
                        reach(listener, triggers, work);
                    }
                }
            }
        };
        for (emitter, part) in &client_ticks {
            follow(emitter, part, &mut work, &mut emitted_any);
        }
        while let Some((trait_name, event)) = work.pop() {
            for (step_event, part) in steps.get(&trait_name).into_iter().flatten() {
                if *step_event == event {
                    follow(&trait_name, part, &mut work, &mut emitted_any);
                }
            }
        }

        // What a client may send (G-CROSS-959): a step it starts (a client-run trait's, a lifecycle or control event)
        // and a leg (EXEC-DIST-2): a server listener of a client-run emitter. A server-awaited step's emits ride the
        // host's cascade, so they are never followed here.
        // A client-run trait is the browser's only where a route page places it or a route trait embeds it
        // (EXEC-ENDPOINT-3a); on a boot or stdio page the host runs it, so no client starts its steps.
        let routed = self.route_page_traits();
        let client_traits: HashSet<String> = defs.iter().filter(|d| client_run(d) && routed.contains(&d.name)).map(|d| d.name.clone()).collect();
        let mut sendable: HashSet<(String, String)> = HashSet::new();
        let mut legs: Vec<(String, String)> = Vec::new();
        for def in &defs {
            let all = client_traits.contains(&def.name) || every_event.contains(&def.name);
            for (event, _) in steps.get(&def.name).into_iter().flatten() {
                if (all || LIFECYCLE.contains(&event.as_str()) || ui_events.contains(event)) && sendable.insert((def.name.clone(), event.clone())) && client_traits.contains(&def.name) {
                    legs.push((def.name.clone(), event.clone()));
                }
            }
        }
        // A control's event the trait has no arm for is published to its listeners, so the trait that renders the
        // control (or, with a bound tree, any listen heard from it) takes it from a client.
        // An embedded `@trait` child's controls post to the trait that embeds it, at any depth.
        let mut publishers: HashSet<String> = every_event.clone();
        for def in &defs {
            let mut seen: HashSet<String> = HashSet::new();
            let mut stack = vec![def.name.clone()];
            while let Some(name) = stack.pop() {
                if !seen.insert(name.clone()) {
                    continue;
                }
                for event in ui_of.get(&name).into_iter().flatten() {
                    sendable.insert((def.name.clone(), event.clone()));
                }
                if every_event.contains(&name) {
                    publishers.insert(def.name.clone());
                    for (event, _) in steps.get(&def.name).into_iter().flatten() {
                        sendable.insert((def.name.clone(), event.clone()));
                    }
                }
                stack.extend(embeds_of.get(&name).into_iter().flatten().cloned());
            }
        }
        for (source, heard, _, _) in &listens {
            for emitter in &publishers {
                if !matches!(source, None | Some(ListenSource::Any)) && listen_source_matches(source.as_ref(), emitter) {
                    sendable.insert((emitter.clone(), heard.clone()));
                }
            }
        }
        // G-CROSS-979: the browser fires every routed trait's tick that is not `[background]` (a server-awaited one
        // included) and posts what it emits, so the trait's own arm for that emit is client-sendable (EXEC-TICK-2).
        let mut browser_ticks: Vec<(String, Part)> = Vec::new();
        for def in defs.iter().filter(|d| routed.contains(&d.name)) {
            for tick in def.ticks.iter().flatten().filter(|tick| !tick.background) {
                let mut part = Part::default();
                tick.guard.iter().for_each(|g| part.walk(g, &residence));
                tick.effects.iter().for_each(|e| part.walk(e, &residence));
                for event in &part.emits {
                    if steps.get(&def.name).is_some_and(|held| held.iter().any(|(step, _)| step == event)) {
                        sendable.insert((def.name.clone(), event.clone()));
                    }
                }
                browser_ticks.push((def.name.clone(), part));
            }
        }
        let mut hear = |emitter: &str, part: &Part, legs: &mut Vec<(String, String)>| {
            for (source, heard, listener, triggers) in &listens {
                let heard_here = (part.any_emit || part.emits.contains(heard)) && listen_source_matches(source.as_ref(), emitter);
                if heard_here && sendable.insert((listener.clone(), triggers.clone())) && client_traits.contains(listener) {
                    legs.push((listener.clone(), triggers.clone()));
                }
            }
        };
        for (emitter, part) in client_ticks.iter().chain(&browser_ticks) {
            hear(emitter, part, &mut legs);
        }
        while let Some((trait_name, event)) = legs.pop() {
            for (step_event, part) in steps.get(&trait_name).into_iter().flatten() {
                if *step_event == event {
                    hear(&trait_name, part, &mut legs);
                }
            }
        }

        let mut by_trait: HashMap<String, BrowserFields> = HashMap::new();
        for def in &defs {
            let mut fields = render_reads.get(&def.name).map_or(BrowserFields::Named(HashSet::new()), Part::fields);
            let mut ran = false;
            for (event, part) in steps.get(&def.name).into_iter().flatten() {
                if reachable.contains(&(def.name.clone(), event.clone())) {
                    ran = true;
                    fields.union(&part.fields());
                }
            }
            for (name, part) in &client_ticks {
                if *name == def.name {
                    ran = true;
                    fields.union(&part.fields());
                }
            }
            for listen in def.listens.iter().flat_map(|l| l.iter()) {
                let triggers = listen.triggers.clone().unwrap_or_else(|| split_event_address(&listen.event).0);
                if reachable.contains(&(def.name.clone(), triggers)) {
                    let mut part = Part::default();
                    listen.guard.iter().for_each(|g| part.walk(g, &residence));
                    listen.key.iter().for_each(|k| part.walk(k, &residence));
                    if let Some(mapping) = &listen.payload_mapping {
                        mapping.values().for_each(|v| part.walk(v, &residence));
                    }
                    fields.union(&part.fields());
                }
            }
            if ran {
                let mut part = Part::default();
                def.state_machine.states.iter().filter_map(|s| s.holds.as_ref()).for_each(|h| part.walk(h, &residence));
                fields.union(&part.fields());
            }
            by_trait.insert(def.name.clone(), fields);
        }

        let mut table: HashMap<String, BrowserFields> = HashMap::new();
        for def in &defs {
            let fields = &by_trait[&def.name];
            table.entry(self.trait_frame_key(&def.name)).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(fields);
            table.entry(def.name.clone()).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(fields);
        }
        (table, sendable)
    }

    /// `delta` narrowed to what the browser reads (EXEC-DIST-8), but a stateless host's unversioned delta, which is the
    /// state its browser carries back.
    pub(super) fn browser_frames(&self, delta: &mut FrameDelta) {
        if delta.session.is_none() && !self.stateful.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let facts = self.browser_facts();
        let keep = |frame: &str, fields: &mut ValueMap| {
            let key = frame.split('\u{1e}').next().unwrap_or(frame);
            if let Some(read) = facts.reads.get(key) {
                fields.retain(|field, _| read.keeps(field.as_str()));
            }
        };
        for op in &mut delta.ops {
            match op {
                FrameOp::Put { frame, fields } => keep(frame, fields),
                FrameOp::Set { frames } => frames.iter_mut().for_each(|(frame, fields)| keep(frame, fields)),
                FrameOp::Del { .. } | FrameOp::Clear | FrameOp::State { .. } => {}
            }
        }
        delta.ops.retain(|op| !matches!(op, FrameOp::Set { frames } if frames.iter().all(|(_, f)| f.is_empty())));
        for op in &mut delta.ops {
            if let FrameOp::Set { frames } = op {
                frames.retain(|(_, fields)| !fields.is_empty());
            }
        }
    }
}
