//! What a client may send a program, and what it reads of each trait's frame (EXEC-DIST-8, G-CROSS-959): one pure
//! function over the program's traits. The kernel's client gate and frame narrowing read it, and so does the lint
//! index (`program/read { origin }`), so the gate and `orb validate` cannot disagree.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::dispatch_mode::DispatchMode;
use crate::runs_on::{effect_site, Residence, RunsOn};
use crate::schema::sexpr::SExpression;
use crate::schema::types::{split_event_address, ListenSource, TickDefinition, TraitDefinition};
use std::collections::{HashMap, HashSet};

pub const LIFECYCLE: [&str; 4] = ["INIT", "LOAD", "$MOUNT", "$UNMOUNT"];

/// Why a client may send an event to a trait. An event with no origin is internal: only the program sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `INIT`, `LOAD`, `$MOUNT` or `$UNMOUNT`.
    Lifecycle,
    /// A rendered control names it, or the trait's render tree is a binding.
    Control,
    /// A step of a client-run trait a route page places.
    ClientStep,
    /// A browser-fired tick of a routed trait emits it to the trait's own arm (EXEC-TICK-2).
    Tick,
    /// A server listener of an emit the browser makes (EXEC-DIST-2).
    Leg,
    /// A declared external input of a trait a route page places.
    Input,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Lifecycle => "lifecycle",
            Origin::Control => "control",
            Origin::ClientStep => "client-step",
            Origin::Tick => "tick",
            Origin::Leg => "leg",
            Origin::Input => "input",
        }
    }
}

/// The fields of a frame the browser reads.
#[derive(Debug, Clone, PartialEq)]
pub enum BrowserFields {
    All,
    Named(HashSet<String>),
}

impl BrowserFields {
    pub fn keeps(&self, field: &str) -> bool {
        match self {
            Self::All => true,
            Self::Named(names) => field == "id" || names.contains(field),
        }
    }

    /// Whether `field` is one of these, `id` included only when named.
    pub fn names(&self, field: &str) -> bool {
        match self {
            Self::All => true,
            Self::Named(names) => names.contains(field),
        }
    }

    pub fn union(&mut self, other: &Self) {
        match (&mut *self, other) {
            (Self::All, _) => {}
            (_, Self::All) => *self = Self::All,
            (Self::Named(held), Self::Named(more)) => held.extend(more.iter().cloned()),
        }
    }
}

/// Origins by trait name, then event, so a lookup borrows both.
type ByTrait = HashMap<String, HashMap<String, Origin>>;

/// The client origin table of a program.
#[derive(Debug, Clone, Default)]
pub struct ClientOrigin {
    sendable: ByTrait,
    /// The credentialed steps a client would otherwise reach, with the first route that would have admitted it.
    credential_refused: ByTrait,
    /// The fields of each trait's frame the browser reads, by trait name.
    pub reads: HashMap<String, BrowserFields>,
    /// The fields of each trait's frame a step the browser runs writes, by trait name.
    pub writes: HashMap<String, BrowserFields>,
    /// The events some effect's pattern prop names.
    pub pattern_events: HashSet<String>,
    /// By event, the traits that render a pattern whose event-subscription prop names it literally.
    pub pattern_listeners: HashMap<String, HashSet<String>>,
}

impl ClientOrigin {
    /// Why a client may send `event` to `trait_name`; `None` when only the program may.
    pub fn origin(&self, trait_name: &str, event: &str) -> Option<Origin> {
        self.sendable.get(trait_name)?.get(event).copied()
    }

    pub fn can_send(&self, trait_name: &str, event: &str) -> bool {
        self.origin(trait_name, event).is_some()
    }

    /// Every `(trait, event, origin)` a client may send, sorted by trait and event.
    pub fn entries(&self) -> Vec<(&str, &str, Origin)> {
        sorted_entries(&self.sendable)
    }

    /// Every credentialed `(trait, event)` a client would reach by `origin` and the kernel refuses (G-CROSS-959),
    /// sorted by trait and event.
    pub fn credential_refusals(&self) -> Vec<(&str, &str, Origin)> {
        sorted_entries(&self.credential_refused)
    }
}

fn sorted_entries(map: &ByTrait) -> Vec<(&str, &str, Origin)> {
    let mut out: Vec<(&str, &str, Origin)> = map.iter().flat_map(|(t, events)| events.iter().map(move |(e, o)| (t.as_str(), e.as_str(), *o))).collect();
    out.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    out
}

/// What the browser-site part of an expression reads of `@entity` and which events it names.
#[derive(Debug, Default)]
struct Part {
    reads: HashSet<String>,
    whole: bool,
    /// What its `set`s target.
    writes: HashSet<String>,
    writes_whole: bool,
    /// Events the part emits or routes a completion to, on its own trait.
    emits: Vec<String>,
    /// An emit whose event is an expression.
    any_emit: bool,
    /// It holds a server-site effect.
    server: bool,
    /// It holds a `persist`.
    saves: bool,
    /// Events a server-site effect routes its answer to.
    routed: Vec<String>,
}

impl Part {
    fn fields(&self) -> BrowserFields {
        if self.whole {
            BrowserFields::All
        } else {
            BrowserFields::Named(self.reads.clone())
        }
    }

    fn written(&self) -> BrowserFields {
        if self.writes_whole {
            BrowserFields::All
        } else {
            BrowserFields::Named(self.writes.clone())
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
                        self.server = true;
                        self.saves |= op == "persist";
                        items.iter().for_each(|item| routed_events(item, &mut self.routed));
                        return;
                    }
                }
                self.saves |= head == Some("persist");
                let skip = match (head, items.get(1)) {
                    (Some("set"), Some(SExpression::String(target))) if target.starts_with("@entity") => {
                        // The browser holds what a step it runs writes, so a carried row keeps that field (seed_leg).
                        let mut set = Part::default();
                        set.read_text(target);
                        self.whole |= set.whole;
                        self.writes_whole |= set.whole;
                        self.writes.extend(set.reads.iter().cloned());
                        self.reads.extend(set.reads);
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

/// The events the `emit` routes in `expr` name.
fn routed_events(expr: &SExpression, out: &mut Vec<String>) {
    match expr {
        SExpression::Array(items) => items.iter().for_each(|item| routed_events(item, out)),
        SExpression::Object(fields) => {
            if let Some(SExpression::Object(routes)) = fields.get("emit") {
                out.extend(routes.values().filter_map(SExpression::as_str).map(str::to_string));
            }
            fields.values().for_each(|value| routed_events(value, out));
        }
        _ => {}
    }
}

/// Whether `expr` calls an operator with a credential in one of its `credentialSlots`, wherever the call sits.
fn uses_credential(expr: &SExpression) -> bool {
    match expr {
        SExpression::Array(items) => {
            let credential_call = items
                .first()
                .and_then(SExpression::as_str)
                .and_then(crate::language::registry::try_get_operator)
                .is_some_and(|op| {
                    op.credential_slots.iter().any(|slot| {
                        items.get(slot.operand).is_some()
                            && slot
                                .when_key_form
                                .as_ref()
                                .is_none_or(|form| items.get(form.operand).and_then(SExpression::as_str) == Some(form.literal.as_str()))
                    })
                });
            credential_call || items.iter().any(uses_credential)
        }
        SExpression::Object(fields) => fields.values().any(uses_credential),
        _ => false,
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

/// A `render-ui` whose tree, config resolved, is still a binding, directly or as an operand of an expression.
fn render_tree_is_bound(render: &serde_json::Value) -> bool {
    fn bound(tree: &serde_json::Value) -> bool {
        match tree {
            serde_json::Value::Array(items) => items.iter().skip(1).any(bound),
            other => other.as_str().is_some_and(|text| text.starts_with('@')),
        }
    }
    render.get(2).is_some_and(bound)
}

/// The open default: a screen built at run time makes every event of its trait reachable (EXEC-DIST-8).
fn screen_built_at_run_time(screen: &serde_json::Value, unnamed_event: bool) -> bool {
    unnamed_event || render_tree_is_bound(screen)
}

/// The key of a `@config.<key>` forward to another knob.
fn config_forward(value: &SExpression) -> Option<&str> {
    crate::secrets::config_knob(value.as_str()?)
}

/// The program's config values: what `@config.<knob>` is in a trait's screen (EXEC-DIST-8).
struct ConfigScope<'a> {
    /// Sorted by name, the order a forward is resolved in.
    traits: Vec<&'a TraitDefinition>,
    /// The trait whose screen embeds each `@trait.<Name>` child.
    composers: HashMap<String, &'a TraitDefinition>,
}

impl<'a> ConfigScope<'a> {
    fn new(traits: &[&'a TraitDefinition]) -> Self {
        let mut sorted = traits.to_vec();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        let mut composers: HashMap<String, &'a TraitDefinition> = HashMap::new();
        for &def in &sorted {
            let mut found = Vec::new();
            def.state_machine.transitions.iter().flat_map(|t| t.effects.iter().flatten()).for_each(|e| renders(e, &mut found));
            def.ticks.iter().flatten().flat_map(|t| t.effects.iter()).for_each(|e| renders(e, &mut found));
            let mut embedded = HashSet::new();
            found.into_iter().for_each(|render| embedded_traits(render, &mut embedded));
            for child in embedded {
                composers.entry(child).or_insert(def);
            }
        }
        Self { traits: sorted, composers }
    }

    fn substitute(&self, value: &SExpression, owner: &TraitDefinition, seen: &mut Vec<(String, String)>) -> SExpression {
        match value {
            SExpression::String(_) => value
                .binding_path()
                .and_then(|binding| {
                    let mut path = binding.split('.');
                    if path.next() != Some("config") {
                        return None;
                    }
                    let mut held = self.knob(path.next()?, owner, seen)?;
                    for segment in path {
                        let SExpression::Object(fields) = &held else { return None };
                        held = fields.get(segment)?.clone();
                    }
                    Some(held)
                })
                .unwrap_or_else(|| value.clone()),
            SExpression::Array(items) => {
                SExpression::Array(crate::value::Shared::new(items.iter().map(|item| self.substitute(item, owner, seen)).collect()))
            }
            SExpression::Object(fields) => SExpression::Object(crate::value::Shared::new(
                fields.iter().map(|(key, item)| (key.clone(), self.substitute(item, owner, seen))).collect(),
            )),
            other => other.clone(),
        }
    }

    /// `owner`'s value of `key`; a wired default reads its composer's knobs. `None` when no value is declared.
    fn knob(&self, key: &str, owner: &TraitDefinition, seen: &mut Vec<(String, String)>) -> Option<SExpression> {
        let held = (owner.name.clone(), key.to_string());
        if seen.contains(&held) {
            return None;
        }
        let field = owner.config.as_ref()?.get(key)?;
        let default = field.default.as_ref()?;
        let composer = self.composers.get(&owner.name).copied().filter(|_| field.wired);
        seen.push(held);
        let value = match (config_forward(default), composer) {
            (Some(next), Some(composer)) => self.knob(next, composer, seen),
            (Some(next), None) => self.declared(next, seen, &mut HashSet::new()),
            (None, composer) => Some(self.substitute(default, composer.unwrap_or(owner), seen)),
        };
        seen.pop();
        value
    }

    /// The first concrete default any trait declares for `key`, following forwards.
    fn declared(&self, key: &str, seen: &mut Vec<(String, String)>, visited: &mut HashSet<String>) -> Option<SExpression> {
        if !visited.insert(key.to_string()) {
            return None;
        }
        let mut next: Option<String> = None;
        for def in &self.traits {
            let Some(default) = def.config.as_ref().and_then(|c| c.get(key)).and_then(|f| f.default.as_ref()) else { continue };
            match config_forward(default) {
                Some(forward) if forward != key => {
                    next.get_or_insert_with(|| forward.to_string());
                }
                Some(_) => {}
                None => return Some(self.substitute(default, def, seen)),
            }
        }
        self.declared(&next?, seen, visited)
    }
}

/// The traits a render embeds as `@trait.<Name>` children.
fn embedded_traits(expr: &SExpression, out: &mut HashSet<String>) {
    match expr {
        SExpression::Array(items) => items.iter().for_each(|item| embedded_traits(item, out)),
        SExpression::Object(fields) => fields.values().for_each(|value| embedded_traits(value, out)),
        other => {
            if let Some(name) = other.as_str().and_then(crate::schema::trait_ref_name) {
                out.insert(name.to_string());
            }
        }
    }
}

fn listen_source_matches(source: Option<&ListenSource>, emitter: &str) -> bool {
    match source {
        None => false,
        Some(ListenSource::Any) => true,
        Some(ListenSource::Trait { trait_name, .. }) | Some(ListenSource::Orbital { trait_name, .. }) => trait_name == emitter,
    }
}

/// Every event-naming pattern prop in `value` (registry kind `event`, `event-ref`, `event-listen`, `event-list`,
/// `event-map`), as `(kind, event field, value)`.
fn event_props(value: &serde_json::Value, each: &mut dyn FnMut(&str, &str, &serde_json::Value)) {
    use crate::language::pattern_props::PATTERN_EVENT_NAME_PROPS;
    match value {
        serde_json::Value::Object(map) => {
            let props = map.get("type").and_then(serde_json::Value::as_str).and_then(|pattern| PATTERN_EVENT_NAME_PROPS.get(pattern));
            for (prop, (kind, field)) in props.into_iter().flatten() {
                if let Some(named) = map.get(*prop) {
                    each(kind, field, named);
                }
            }
            map.values().for_each(|v| event_props(v, each));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| event_props(v, each)),
        _ => {}
    }
}

/// The names written bare in a pattern prop.
fn written_event_names(value: &serde_json::Value, out: &mut HashSet<String>) {
    let mut name = |named: Option<&serde_json::Value>| {
        if let Some(event) = named.and_then(serde_json::Value::as_str).filter(|event| !event.starts_with('@')) {
            out.insert(event.to_string());
        }
    };
    event_props(value, &mut |kind, field, named| match (kind, named) {
        ("event-list", serde_json::Value::Array(items)) if !items.first().is_some_and(serde_json::Value::is_string) => {
            items.iter().for_each(|item| name(item.get(field)));
        }
        ("event-map", serde_json::Value::Object(entries)) => entries.values().for_each(|entry| name(Some(entry))),
        _ => name(Some(named)),
    });
}

/// What an event prop's value stands for.
#[derive(Clone, Copy)]
enum Shape<'f> {
    Name,
    List(&'f str),
    Item(&'f str),
    Map,
}

/// The events a screen declares: a name is declared when every value the expression can yield names its event
/// with a literal (EXEC-DIST-8). `unnamed` is set by a value computed at run time.
struct Declared<'o> {
    out: &'o mut HashSet<String>,
    unnamed: bool,
}

impl Declared<'_> {
    fn screen(&mut self, screen: &serde_json::Value) {
        event_props(screen, &mut |kind, field, named| {
            let shape = match kind {
                "event-list" => Shape::List(field),
                "event-map" => Shape::Map,
                _ => Shape::Name,
            };
            self.read(shape, named, &[]);
        });
    }

    fn read<'v>(&mut self, shape: Shape<'_>, value: &'v serde_json::Value, lets: &[(&'v str, &'v serde_json::Value)]) {
        use serde_json::Value as Json;
        match value {
            Json::Null => {}
            Json::String(text) => match text.strip_prefix('@') {
                // A knob still unsubstituted here has no declared value, so it names nothing.
                Some(binding) if binding.starts_with("config.") => {}
                Some(binding) => match lets.iter().rposition(|(name, _)| *name == binding) {
                    Some(at) => self.read(shape, lets[at].1, &lets[..at]),
                    None => self.unnamed = true,
                },
                None if matches!(shape, Shape::Map) => self.unnamed = true,
                None => {
                    self.out.insert(text.clone());
                }
            },
            Json::Object(fields) => match shape {
                Shape::Item(field) => {
                    if let Some(named) = fields.get(field) {
                        self.read(Shape::Name, named, lets);
                    }
                }
                Shape::Map => fields.values().for_each(|named| self.read(Shape::Name, named, lets)),
                Shape::Name | Shape::List(_) => self.unnamed = true,
            },
            Json::Array(items) => self.expression(shape, items, lets),
            Json::Bool(_) | Json::Number(_) => self.unnamed = true,
        }
    }

    fn expression<'v>(&mut self, shape: Shape<'_>, items: &'v [serde_json::Value], lets: &[(&'v str, &'v serde_json::Value)]) {
        let head = items.first().and_then(serde_json::Value::as_str);
        let args = items.get(1..).unwrap_or(&[]);
        match (head, shape) {
            (Some("if"), _) => args.iter().skip(1).for_each(|arm| self.read(shape, arm, lets)),
            (Some("default"), _) => args.iter().for_each(|arm| self.read(shape, arm, lets)),
            (Some("let"), _) => {
                let mut bound = lets.to_vec();
                for pair in args.first().and_then(serde_json::Value::as_array).into_iter().flatten() {
                    if let (Some(name), Some(held)) = (pair.get(0).and_then(serde_json::Value::as_str), pair.get(1)) {
                        bound.push((name, held));
                    }
                }
                match args.last() {
                    Some(body) if args.len() > 1 => self.read(shape, body, &bound),
                    _ => self.unnamed = true,
                }
            }
            (Some("list"), Shape::List(field)) => args.iter().for_each(|item| self.read(Shape::Item(field), item, lets)),
            (Some("array/filter" | "array/sort" | "array/reverse" | "array/take" | "array/drop" | "array/slice"), Shape::List(_)) => {
                match args.first() {
                    Some(source) => self.read(shape, source, lets),
                    None => self.unnamed = true,
                }
            }
            (Some("array/concat"), Shape::List(_)) => args.iter().for_each(|list| self.read(shape, list, lets)),
            (Some("array/map"), Shape::List(field)) => match args.get(1).and_then(|lambda| lambda.get(2)) {
                Some(body) => self.read(Shape::Item(field), body, lets),
                None => self.unnamed = true,
            },
            (Some("object/merge"), Shape::Item(field)) => {
                for operand in args.iter().rev() {
                    if let Some(named) = operand.get(field) {
                        self.read(Shape::Name, named, lets);
                        return;
                    }
                    self.read(shape, operand, lets);
                }
            }
            (head, Shape::List(field)) if head.and_then(crate::language::registry::try_get_operator).is_none() => {
                items.iter().for_each(|item| self.read(Shape::Item(field), item, lets));
            }
            _ => self.unnamed = true,
        }
    }
}

/// What each trait of a program says on its own, by trait name, read where the program's rows and operators reside.
#[derive(Debug, Default)]
pub struct OwnByTrait {
    residence: Residence,
    /// Whether the operator table was installed when the definitions were read: until then no operator is known.
    operators_known: bool,
    traits: HashMap<String, std::sync::Arc<OwnFacts>>,
}

impl OwnByTrait {
    /// `held` is what an earlier program's traits said: a definition both hold, residing alike, is not read again.
    pub fn of(defs: &HashMap<String, std::sync::Arc<TraitDefinition>>, residence: &Residence, held: Option<&OwnByTrait>) -> Self {
        let operators_known = crate::language::registry::try_operators_json().is_ok();
        let held = held.filter(|held| held.residence == *residence && held.operators_known == operators_known);
        let mut traits = HashMap::with_capacity(defs.len());
        for (name, def) in defs {
            let kept = held.and_then(|held| held.traits.get(name)).filter(|own| std::sync::Arc::ptr_eq(&own.def, def)).cloned();
            traits.insert(name.clone(), kept.unwrap_or_else(|| std::sync::Arc::new(OwnFacts::of(std::sync::Arc::clone(def), residence))));
        }
        Self { residence: residence.clone(), operators_known, traits }
    }
}

/// What a trait's definition says on its own, whatever program holds it, where the program's rows and operators reside alike.
#[derive(Debug)]
struct OwnFacts {
    /// The definition read.
    def: std::sync::Arc<TraitDefinition>,
    /// What its renders read.
    painted: Part,
    /// The traits its renders embed.
    embeds: HashSet<String>,
    /// Its transitions by event, each with what it reads, writes and emits.
    steps: Vec<(String, Part)>,
    /// The events its effects' pattern props name.
    pattern_events: HashSet<String>,
    /// The events a pattern it renders subscribes to by a literal prop.
    listened: HashSet<String>,
    /// The events of its steps that hand an operator a credential.
    credentialed: HashSet<String>,
}

impl OwnFacts {
    fn of(def: std::sync::Arc<TraitDefinition>, residence: &Residence) -> Self {
        let mut own = Self {
            def: std::sync::Arc::clone(&def),
            painted: Part::default(),
            embeds: HashSet::new(),
            steps: Vec::new(),
            pattern_events: HashSet::new(),
            listened: HashSet::new(),
            credentialed: HashSet::new(),
        };
        for render in renders_of(&def) {
            own.painted.walk(render, residence);
            embedded_traits(render, &mut own.embeds);
        }
        own.steps.extend(def.state_machine.transitions.iter().map(|transition| {
            let mut part = Part::default();
            transition.guard.iter().for_each(|g| part.walk(g, residence));
            transition.effects.iter().flatten().for_each(|e| part.walk(e, residence));
            transition.ensures.iter().flatten().for_each(|e| part.walk(e, residence));
            (transition.event.clone(), part)
        }));
        let transitions = def.state_machine.transitions.iter().flat_map(|t| t.effects.iter().flatten());
        for effect in transitions.chain(def.ticks.iter().flatten().flat_map(|t| t.effects.iter())) {
            if let Ok(json) = serde_json::to_value(effect) {
                written_event_names(&json, &mut own.pattern_events);
                event_props(&json, &mut |kind, _, named| {
                    if let ("event-listen", Some(event)) = (kind, named.as_str()) {
                        own.listened.insert(event.to_string());
                    }
                });
            }
        }
        let credentialed = def.state_machine.transitions.iter().filter(|t| t.guard.iter().chain(t.effects.iter().flatten()).chain(t.ensures.iter().flatten()).any(uses_credential));
        own.credentialed.extend(credentialed.map(|t| t.event.clone()));
        own
    }
}

/// The client origin table of a program: `traits` are its trait definitions, `residence` its browser-stored entities,
/// `routed` the traits a route page places or embeds (EXEC-ENDPOINT-3a: a client-run trait is the browser's only
/// there) and `inputs` its declared external inputs as `(trait, event)`.
pub fn client_origin(
    traits: &[&TraitDefinition],
    residence: &Residence,
    program: &ProgramWalk<'_>,
    routed: &HashSet<String>,
    inputs: impl IntoIterator<Item = (String, String)>,
) -> ClientOrigin {
    let collected = &program.0;
    let client_ticks = client_run_ticks(traits, residence);
    let reachable = reachable_steps(traits, collected, &client_ticks);

    // A client-run trait is the browser's only where a route page places it or a route trait embeds it
    // (EXEC-ENDPOINT-3a); on a boot or stdio page the host runs it, so no client starts its steps.
    let client_traits: HashSet<String> = traits.iter().filter(|d| client_run(d) && routed.contains(&d.name)).map(|d| d.name.clone()).collect();
    // What a client may send (G-CROSS-959): a step it starts (a client-run trait's, a lifecycle or control event)
    // and a leg (EXEC-DIST-2): a server listener of a client-run emitter. A server-awaited step's emits ride the
    // host's cascade, so they are never followed here.
    let mut admission = Admission::new(collected.own);
    let legs = admission.admit_steps(traits, collected, &client_traits);
    let mut pressed = admission.admit_controls(traits, collected);
    let browser_ticks = admission.admit_ticks(traits, residence, routed, collected);
    let mut declared: Vec<(String, String)> = Vec::new();
    // A declared input is a client's only where a route page places its trait; on a boot or endpoint page the program
    // alone sends it.
    for (trait_name, event) in inputs.into_iter().filter(|(trait_name, _)| routed.contains(trait_name)) {
        admission.admit(&trait_name, &event, Origin::Input);
        declared.push((trait_name, event));
    }
    for (trait_name, event) in declared {
        pressed.entry(trait_name).or_default().emits.push(event);
    }
    // A browser part hands an event it is given to that event's listeners, whether or not it has an arm for it
    // (EXEC-DIST-8), so what a client may give it is heard as what it emits.
    pressed.retain(|name, _| client_traits.contains(name));
    traits.iter().filter(|def| !browser_only(def)).for_each(|def| drop(pressed.remove(&def.name)));
    // A credentialed step's leg is refused and a bus-excluded event is never handed on: neither reaches a listener.
    pressed.iter_mut().for_each(|(name, part)| {
        part.emits.retain(|event| !crate::events::is_bus_excluded_event(event) && !admission.credentialed.contains(&(name.clone(), event.clone())))
    });
    let heard = client_ticks.iter().chain(&browser_ticks).map(|(name, part)| (name, part)).chain(&pressed);
    admission.admit_legs(traits, collected, &client_traits, heard, legs);

    let (reads, writes) = browser_reads(traits, residence, collected, &client_ticks, &reachable);
    let pattern_events = collected.own.traits.values().flat_map(|own| own.pattern_events.iter().cloned()).collect();
    let mut pattern_listeners: HashMap<String, HashSet<String>> = HashMap::new();
    for (name, own) in &collected.own.traits {
        for event in &own.listened {
            pattern_listeners.entry(event.clone()).or_default().insert(name.clone());
        }
    }
    ClientOrigin { sendable: admission.sendable, credential_refused: admission.refused, reads, writes, pattern_events, pattern_listeners }
}

/// The `(trait, event)` steps that need a server: their own effects do, or a step their emits reach does. What a page with
/// no server runs itself is every other step (EXEC-DIST-6). `unheld` are the listens of host-run traits the caller does not
/// hold yet: what they would run is unknown, so a step they hear needs a server.
pub fn steps_needing_server<'a>(program: &ProgramWalk<'_>, unheld: impl Iterator<Item = &'a crate::schema::ListenDefinition>) -> HashMap<String, HashSet<String>> {
    let collected = &program.0;
    let unheld = Unheld::of(unheld);
    steps_leading_to(collected, |trait_name, part| part.server || unheld.hears(trait_name, part), |trait_name, part, next| next.follow(trait_name, part, collected))
}

/// The listens of traits the caller does not hold yet.
struct Unheld(Listens);

impl Unheld {
    fn of<'a>(listens: impl Iterator<Item = &'a crate::schema::ListenDefinition>) -> Self {
        Unheld(Listens::of(listens.map(|listen| Heard::of(listen, String::new())).collect()))
    }

    fn hears(&self, emitter: &str, part: &Part) -> bool {
        (part.any_emit && self.0.from(emitter).next().is_some()) || part.emits.iter().any(|event| self.0.heard(emitter, event).next().is_some())
    }
}

/// The steps `direct` holds for, and every step that leads to one of them by what `follow` reaches from it.
fn steps_leading_to(collected: &Collected<'_>, direct: impl Fn(&str, &Part) -> bool, follow: impl Fn(&str, &Part, &mut Reached)) -> HashMap<String, HashSet<String>> {
    let mut found = Reached::default();
    let mut led_from: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
    for (trait_name, own) in &collected.own.traits {
        for (event, part) in &own.steps {
            if direct(trait_name, part) {
                found.reach(trait_name, event);
            }
            let mut next = Reached::default();
            follow(trait_name, part, &mut next);
            for reached in next.work {
                led_from.entry(reached).or_default().push((trait_name.clone(), event.clone()));
            }
        }
    }
    while let Some(step) = found.work.pop() {
        for (trait_name, event) in led_from.get(&step).into_iter().flatten() {
            found.reach(trait_name, event);
        }
    }
    let mut by_trait: HashMap<String, HashSet<String>> = HashMap::new();
    for (trait_name, event) in found.reachable {
        by_trait.entry(trait_name).or_default().insert(event);
    }
    by_trait
}

/// The steps and ticks that save rows: their own `persist` does, or one of a step they lead to by an emit or by the
/// answer to an effect. What a viewer sends after one of them is handled after it (EXEC-CONC-8).
#[derive(Debug, Clone, Default)]
pub struct Saves {
    steps: HashMap<String, HashSet<String>>,
    ticks: HashMap<String, HashSet<String>>,
}

impl Saves {
    /// `unheld` are the listens of traits the caller does not hold yet: what they would run is unknown, so a step they
    /// hear may save.
    pub fn of<'a>(traits: &[&TraitDefinition], residence: &Residence, program: &ProgramWalk<'_>, unheld: impl Iterator<Item = &'a crate::schema::ListenDefinition>) -> Self {
        let collected = &program.0;
        let unheld = Unheld::of(unheld);
        let direct = |trait_name: &str, part: &Part| part.saves || unheld.hears(trait_name, part);
        let follow = |trait_name: &str, part: &Part, next: &mut Reached| {
            next.follow(trait_name, part, collected);
            next.follow(trait_name, &Part { emits: part.routed.clone(), ..Part::default() }, collected);
        };
        let steps = steps_leading_to(collected, direct, follow);
        let mut ticks: HashMap<String, HashSet<String>> = HashMap::new();
        for def in traits {
            for tick in def.ticks.iter().flatten() {
                let part = tick_part(tick, residence);
                let mut next = Reached::default();
                follow(&def.name, &part, &mut next);
                if direct(&def.name, &part) || next.work.iter().any(|(trait_name, event)| steps.get(trait_name).is_some_and(|events| events.contains(event))) {
                    ticks.entry(def.name.clone()).or_default().insert(tick.name.to_string());
                }
            }
        }
        Saves { steps, ticks }
    }

    pub fn step(&self, trait_name: &str, event: &str) -> bool {
        self.steps.get(trait_name).is_some_and(|events| events.contains(event))
    }

    pub fn tick(&self, trait_name: &str, tick: &str) -> bool {
        self.ticks.get(trait_name).is_some_and(|ticks| ticks.contains(tick))
    }

    /// Whether any trait's step of `event` saves.
    pub fn any_step(&self, event: &str) -> bool {
        self.steps.values().any(|events| events.contains(event))
    }
}

fn client_run(def: &TraitDefinition) -> bool {
    def.dispatch_mode(None, &Residence::none()) != DispatchMode::PersistedAwaited
}

/// Whether the browser alone steps `def`: a `[client]` trait.
fn browser_only(def: &TraitDefinition) -> bool {
    def.dispatch_mode(None, &Residence::none()) == DispatchMode::HybridClientOnly
}

/// A listen: `listener` hears `event` from `source` (`None` hears no trait) and runs `triggers`.
struct Heard {
    source: Option<ListenSource>,
    event: String,
    listener: String,
    triggers: String,
}

impl Heard {
    fn of(listen: &crate::schema::ListenDefinition, listener: String) -> Self {
        let (event, legacy) = split_event_address(&listen.event);
        let source = listen.source.clone().or(legacy);
        let triggers = listen.triggers.as_ref().map_or_else(|| event.clone(), ToString::to_string);
        Self { source, event, listener, triggers }
    }
}

/// Listens, looked up by the event they hear and by the trait they hear it from.
struct Listens {
    all: Vec<Heard>,
    by_event: HashMap<String, Vec<usize>>,
    by_emitter: HashMap<String, Vec<usize>>,
    from_any: Vec<usize>,
}

impl Listens {
    fn of(all: Vec<Heard>) -> Self {
        let (mut by_event, mut by_emitter, mut from_any) = (HashMap::<String, Vec<usize>>::new(), HashMap::<String, Vec<usize>>::new(), Vec::new());
        for (at, listen) in all.iter().enumerate() {
            match &listen.source {
                None => continue,
                Some(ListenSource::Any) => from_any.push(at),
                Some(ListenSource::Trait { trait_name, .. }) | Some(ListenSource::Orbital { trait_name, .. }) => by_emitter.entry(trait_name.clone()).or_default().push(at),
            }
            by_event.entry(listen.event.clone()).or_default().push(at);
        }
        Self { all, by_event, by_emitter, from_any }
    }

    /// The listens that hear `event` from `emitter`.
    fn heard<'a>(&'a self, emitter: &'a str, event: &str) -> impl Iterator<Item = &'a Heard> {
        self.by_event.get(event).into_iter().flatten().map(|at| &self.all[*at]).filter(move |listen| listen_source_matches(listen.source.as_ref(), emitter))
    }

    /// The listens that name `emitter`.
    fn naming(&self, emitter: &str) -> impl Iterator<Item = &Heard> {
        self.by_emitter.get(emitter).into_iter().flatten().map(|at| &self.all[*at])
    }

    /// The listens that hear any event of `emitter`.
    fn from(&self, emitter: &str) -> impl Iterator<Item = &Heard> {
        self.naming(emitter).chain(self.from_any.iter().map(|at| &self.all[*at]))
    }
}

/// What the traits of a program render, step through and hear, walked once for every table read from it.
pub struct ProgramWalk<'a>(Collected<'a>);

impl<'a> ProgramWalk<'a> {
    pub fn of(traits: &[&TraitDefinition], own: &'a OwnByTrait) -> Self {
        ProgramWalk(collect(traits, own))
    }
}

struct Collected<'a> {
    own: &'a OwnByTrait,
    ui_events: HashSet<String>,
    ui_of: HashMap<String, HashSet<String>>,
    every_event: HashSet<String>,
    listens: Listens,
}

impl Collected<'_> {
    fn steps_of(&self, trait_name: &str) -> impl Iterator<Item = &(String, Part)> {
        self.own.traits.get(trait_name).into_iter().flat_map(|own| &own.steps)
    }
}

/// Every `render-ui` of `def`'s steps and ticks.
fn renders_of(def: &TraitDefinition) -> Vec<&SExpression> {
    let mut found = Vec::new();
    for transition in &def.state_machine.transitions {
        transition.effects.iter().flatten().for_each(|e| renders(e, &mut found));
    }
    def.ticks.iter().flatten().flat_map(|t| t.effects.iter()).for_each(|e| renders(e, &mut found));
    found
}

fn collect<'a>(traits: &[&TraitDefinition], own: &'a OwnByTrait) -> Collected<'a> {
    let mut ui_events: HashSet<String> = HashSet::new();
    let mut ui_of: HashMap<String, HashSet<String>> = HashMap::new();
    let mut every_event: HashSet<String> = HashSet::new();
    let mut listens: Vec<Heard> = Vec::new();
    let config = ConfigScope::new(traits);
    for def in traits {
        let mut dynamic_ui = false;
        for render in renders_of(def) {
            if let Ok(screen) = serde_json::to_value(config.substitute(render, def, &mut Vec::new())) {
                let mut declared = Declared { out: ui_of.entry(def.name.clone()).or_default(), unnamed: false };
                declared.screen(&screen);
                dynamic_ui |= screen_built_at_run_time(&screen, declared.unnamed);
            }
        }
        ui_events.extend(ui_of.get(&def.name).into_iter().flatten().cloned());
        if dynamic_ui {
            every_event.insert(def.name.clone());
        }
        listens.extend(def.listens.iter().flat_map(|l| l.iter()).map(|listen| Heard::of(listen, def.name.clone())));
    }
    Collected { own, ui_events, ui_of, every_event, listens: Listens::of(listens) }
}

fn tick_part(tick: &TickDefinition, residence: &Residence) -> Part {
    let mut part = Part::default();
    tick.guard.iter().for_each(|g| part.walk(g, residence));
    tick.effects.iter().for_each(|e| part.walk(e, residence));
    part
}

/// The ticks of the client-run traits, by trait name.
fn client_run_ticks(traits: &[&TraitDefinition], residence: &Residence) -> Vec<(String, Part)> {
    let mut client_ticks: Vec<(String, Part)> = Vec::new();
    for def in traits.iter().filter(|d| client_run(d)) {
        for tick in def.ticks.iter().flatten() {
            client_ticks.push((def.name.clone(), tick_part(tick, residence)));
        }
    }
    client_ticks
}

/// The `(trait, event)` steps the browser may run, and the work list still to follow.
#[derive(Default)]
struct Reached {
    reachable: HashSet<(String, String)>,
    work: Vec<(String, String)>,
    emitted_any: HashSet<String>,
}

impl Reached {
    fn reach(&mut self, trait_name: &str, event: &str) {
        if self.reachable.insert((trait_name.to_string(), event.to_string())) {
            self.work.push((trait_name.to_string(), event.to_string()));
        }
    }

    fn follow(&mut self, emitter: &str, part: &Part, collected: &Collected<'_>) {
        for event in &part.emits {
            self.reach(emitter, event);
            for listen in collected.listens.heard(emitter, event) {
                self.reach(&listen.listener, &listen.triggers);
            }
        }
        if part.any_emit && self.emitted_any.insert(emitter.to_string()) {
            for (event, _) in collected.steps_of(emitter) {
                self.reach(emitter, event);
            }
            for listen in collected.listens.from(emitter) {
                self.reach(&listen.listener, &listen.triggers);
            }
        }
    }
}

fn reachable_steps(traits: &[&TraitDefinition], collected: &Collected<'_>, client_ticks: &[(String, Part)]) -> HashSet<(String, String)> {
    let mut reached = Reached::default();
    for def in traits {
        let all = client_run(def) || collected.every_event.contains(&def.name);
        for (event, _) in collected.steps_of(&def.name) {
            if all || LIFECYCLE.contains(&event.as_str()) || collected.ui_events.contains(event) {
                reached.reach(&def.name, event);
            }
        }
    }
    for (emitter, part) in client_ticks {
        reached.follow(emitter, part, collected);
    }
    while let Some((trait_name, event)) = reached.work.pop() {
        for (step_event, part) in collected.steps_of(&trait_name) {
            if *step_event == event {
                reached.follow(&trait_name, part, collected);
            }
        }
    }
    reached.reachable
}

/// The sendable table being built, and the credentialed steps it refuses.
struct Admission {
    credentialed: HashSet<(String, String)>,
    sendable: ByTrait,
    refused: ByTrait,
}

impl Admission {
    /// A step that hands an operator a credential is the program's alone, by every route but a declared input; a
    /// lifecycle event passes the gate anyway, since it dispatches nothing a client chose (G-CROSS-959, EXEC-FIELD-3).
    fn new(own: &OwnByTrait) -> Self {
        let credentialed = own.traits.iter().flat_map(|(name, own)| own.credentialed.iter().map(move |event| (name.clone(), event.clone()))).collect();
        Self { credentialed, sendable: ByTrait::new(), refused: ByTrait::new() }
    }

    /// Whether this call added the event: the first origin that admits it stays.
    fn admit(&mut self, trait_name: &str, event: &str, origin: Origin) -> bool {
        if !matches!(origin, Origin::Input | Origin::Lifecycle) && self.credentialed.contains(&(trait_name.to_string(), event.to_string())) {
            self.refused.entry(trait_name.to_string()).or_default().entry(event.to_string()).or_insert(origin);
            return false;
        }
        match self.sendable.entry(trait_name.to_string()).or_default().entry(event.to_string()) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(origin);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    }

    /// Admits each trait's own steps; returns the client-run ones as the first legs to follow.
    fn admit_steps(&mut self, traits: &[&TraitDefinition], collected: &Collected<'_>, client_traits: &HashSet<String>) -> Vec<(String, String)> {
        let mut legs: Vec<(String, String)> = Vec::new();
        for def in traits {
            let own = client_traits.contains(&def.name);
            let all = own || collected.every_event.contains(&def.name);
            for (event, _) in collected.steps_of(&def.name) {
                let origin = if LIFECYCLE.contains(&event.as_str()) {
                    Origin::Lifecycle
                } else if own {
                    Origin::ClientStep
                } else if all || collected.ui_events.contains(event) {
                    Origin::Control
                } else {
                    continue;
                };
                if self.admit(&def.name, event, origin) && own {
                    legs.push((def.name.clone(), event.clone()));
                }
            }
        }
        legs
    }

    /// A control's event the trait has no arm for is published to its listeners, so the trait that renders the
    /// control (or, with a bound tree, any listen heard from it) takes it from a client.
    /// An embedded `@trait` child's controls post to the trait that embeds it, at any depth.
    /// Answers the controls each trait takes.
    fn admit_controls(&mut self, traits: &[&TraitDefinition], collected: &Collected<'_>) -> HashMap<String, Part> {
        let mut pressed: HashMap<String, Part> = HashMap::new();
        let mut publishers: HashSet<String> = collected.every_event.clone();
        for def in traits {
            let mut seen: HashSet<String> = HashSet::new();
            let mut stack = vec![def.name.clone()];
            while let Some(name) = stack.pop() {
                if !seen.insert(name.clone()) {
                    continue;
                }
                for event in collected.ui_of.get(&name).into_iter().flatten() {
                    self.admit(&def.name, event, Origin::Control);
                    pressed.entry(def.name.clone()).or_default().emits.push(event.clone());
                }
                if collected.every_event.contains(&name) {
                    publishers.insert(def.name.clone());
                    for (event, _) in collected.steps_of(&def.name) {
                        self.admit(&def.name, event, Origin::Control);
                        pressed.entry(def.name.clone()).or_default().emits.push(event.clone());
                    }
                }
                stack.extend(collected.own.traits.get(&name).into_iter().flat_map(|own| own.embeds.iter().cloned()));
            }
        }
        for emitter in &publishers {
            for listen in collected.listens.naming(emitter) {
                self.admit(emitter, &listen.event, Origin::Control);
                pressed.entry(emitter.clone()).or_default().emits.push(listen.event.clone());
            }
        }
        pressed
    }

    /// G-CROSS-979: the browser fires every routed trait's tick that is not `[background]` (a server-awaited one
    /// included) and posts what it emits, so the trait's own arm for that emit is client-sendable (EXEC-TICK-2).
    fn admit_ticks(&mut self, traits: &[&TraitDefinition], residence: &Residence, routed: &HashSet<String>, collected: &Collected<'_>) -> Vec<(String, Part)> {
        let mut browser_ticks: Vec<(String, Part)> = Vec::new();
        for def in traits.iter().filter(|d| routed.contains(&d.name)) {
            for tick in def.ticks.iter().flatten().filter(|tick| !tick.background) {
                let part = tick_part(tick, residence);
                for event in &part.emits {
                    if collected.steps_of(&def.name).any(|(step, _)| step == event) {
                        self.admit(&def.name, event, Origin::Tick);
                    }
                }
                browser_ticks.push((def.name.clone(), part));
            }
        }
        browser_ticks
    }

    /// Admits the listeners of what `emitter`'s `part` emits; a client-run listener is a further leg.
    fn hear(&mut self, emitter: &str, part: &Part, collected: &Collected<'_>, client_traits: &HashSet<String>, legs: &mut Vec<(String, String)>) {
        let any = part.any_emit.then(|| collected.listens.from(emitter)).into_iter().flatten();
        for listen in any.chain(part.emits.iter().flat_map(|event| collected.listens.heard(emitter, event))) {
            if self.admit(&listen.listener, &listen.triggers, Origin::Leg) && client_traits.contains(&listen.listener) {
                legs.push((listen.listener.clone(), listen.triggers.clone()));
            }
        }
    }

    fn admit_legs<'p>(
        &mut self,
        traits: &[&TraitDefinition],
        collected: &Collected<'_>,
        client_traits: &HashSet<String>,
        heard: impl Iterator<Item = (&'p String, &'p Part)>,
        mut legs: Vec<(String, String)>,
    ) {
        // Only a `[client]` emitter's listeners are legs a client sends (EXEC-DIST-2).
        let client_only: HashSet<&str> = traits
            .iter()
            .filter(|d| browser_only(d))
            .map(|d| d.name.as_str())
            .collect();
        for (emitter, part) in heard {
            self.hear(emitter, part, collected, client_traits, &mut legs);
        }
        while let Some((trait_name, event)) = legs.pop() {
            if !client_only.contains(trait_name.as_str()) {
                continue;
            }
            for (step_event, part) in collected.steps_of(&trait_name) {
                if *step_event == event {
                    self.hear(&trait_name, part, collected, client_traits, &mut legs);
                }
            }
        }
    }
}

/// The fields of each trait's frame the browser reads, and those its steps write.
fn browser_reads(
    traits: &[&TraitDefinition],
    residence: &Residence,
    collected: &Collected<'_>,
    client_ticks: &[(String, Part)],
    reachable: &HashSet<(String, String)>,
) -> (HashMap<String, BrowserFields>, HashMap<String, BrowserFields>) {
    let mut reads: HashMap<String, BrowserFields> = HashMap::new();
    let mut writes: HashMap<String, BrowserFields> = HashMap::new();
    for def in traits {
        let mut written = BrowserFields::Named(HashSet::new());
        let mut fields = collected.own.traits.get(&def.name).map_or(BrowserFields::Named(HashSet::new()), |own| own.painted.fields());
        let mut ran = false;
        let runs_here = client_run(def);
        for (event, part) in collected.steps_of(&def.name).filter(|_| runs_here) {
            if reachable.contains(&(def.name.clone(), event.clone())) {
                ran = true;
                fields.union(&part.fields());
                written.union(&part.written());
            }
        }
        for (name, part) in client_ticks {
            if *name == def.name {
                ran = true;
                fields.union(&part.fields());
                written.union(&part.written());
            }
        }
        for listen in def.listens.iter().flat_map(|l| l.iter()).filter(|_| runs_here) {
            let triggers = listen.triggers.as_ref().map_or_else(|| split_event_address(&listen.event).0, ToString::to_string);
            if reachable.contains(&(def.name.clone(), triggers)) {
                let mut part = Part::default();
                listen.guard.iter().for_each(|g| part.walk(g, residence));
                listen.key.iter().for_each(|k| part.walk(k, residence));
                if let Some(mapping) = &listen.payload_mapping {
                    mapping.values().for_each(|v| part.walk(v, residence));
                }
                fields.union(&part.fields());
            }
        }
        if ran {
            let mut part = Part::default();
            def.state_machine.states.iter().filter_map(|s| s.holds.as_ref()).for_each(|h| part.walk(h, residence));
            fields.union(&part.fields());
        }
        reads.insert(def.name.clone(), fields);
        writes.insert(def.name.clone(), written);
    }
    (reads, writes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;

    fn own_of(traits: &[&TraitDefinition]) -> OwnByTrait {
        let defs = traits.iter().map(|def| (def.name.clone(), std::sync::Arc::new((*def).clone()))).collect();
        OwnByTrait::of(&defs, &Residence::none(), None)
    }

    fn origin_table(traits: &[&TraitDefinition], routed: &HashSet<String>, inputs: impl IntoIterator<Item = (String, String)>) -> ClientOrigin {
        client_origin(traits, &Residence::none(), &ProgramWalk::of(traits, &own_of(traits)), routed, inputs)
    }

    fn def(value: serde_json::Value) -> TraitDefinition {
        from_json_value(&value).expect("trait fixture")
    }

    fn machine(transitions: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions })
    }

    /// A routed client-run Form whose SUBMIT emits PICKED; a server Uploader rendering a Refresh button and hearing
    /// PICKED as UPLOAD; a composed Signer with SIGN that nothing a client makes reaches; an Api trait declaring
    /// PING as an input.
    fn program() -> (Vec<TraitDefinition>, HashSet<String>) {
        let traits = vec![
            def(serde_json::json!({ "name": "Form", "dispatch": "client", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["emit", "PICKED", {}]] }])) })),
            def(serde_json::json!({ "name": "Uploader",
                "listens": [{ "event": "PICKED", "triggers": "UPLOAD", "source": { "kind": "trait", "trait": "Form" } }],
                "stateMachine": machine(serde_json::json!([
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "button", "label": "Refresh", "action": "REFRESH" }]] },
                    { "from": "idle", "to": "idle", "event": "REFRESH", "effects": [] },
                    { "from": "idle", "to": "idle", "event": "UPLOAD", "effects": [["emit", "SIGN_ASK", {}]] }])) })),
            def(serde_json::json!({ "name": "Signer",
                "listens": [{ "event": "SIGN_ASK", "triggers": "SIGN", "source": { "kind": "trait", "trait": "Uploader" } }],
                "stateMachine": machine(serde_json::json!([
                    { "from": "idle", "to": "idle", "event": "SIGN", "effects": [] }])) })),
            def(serde_json::json!({ "name": "Api", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "PING", "effects": [] }])) })),
        ];
        (traits, ["Form", "Uploader", "Api"].into_iter().map(str::to_string).collect())
    }

    fn origin_of(trait_name: &str, event: &str) -> Option<Origin> {
        let (traits, routed) = program();
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        origin_table(&refs, &routed, [("Api".to_string(), "PING".to_string())]).origin(trait_name, event)
    }

    #[test]
    fn a_composed_signers_sign_event_is_internal() {
        assert_eq!(origin_of("Signer", "SIGN"), None, "a server step only the program's cascade reaches is no client's");
    }

    #[test]
    fn a_render_ui_buttons_event_is_a_control() {
        assert_eq!(origin_of("Uploader", "REFRESH"), Some(Origin::Control));
    }

    /// Whether a client may send SAVE and PURGE to a server trait with one `knob` rendering `tree`.
    fn screen_origins(knob: serde_json::Value, tree: serde_json::Value) -> [Option<Origin>; 2] {
        let traits = [def(serde_json::json!({ "name": "Menu", "config": { "menu": { "type": "[object]", "default": knob } },
            "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", tree]] },
                { "from": "idle", "to": "idle", "event": "SAVE", "effects": [] },
                { "from": "idle", "to": "idle", "event": "PURGE", "effects": [] }])) }))];
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let table = origin_table(&refs, &HashSet::from(["Menu".to_string()]), []);
        [table.origin("Menu", "SAVE"), table.origin("Menu", "PURGE")]
    }

    #[test]
    fn q7_a_filtered_menu_admits_only_the_events_it_names() {
        let tree = serde_json::json!({ "type": "dashboard-layout", "topBarActions": ["array/filter", "@config.menu", ["fn", "a", true]] });
        assert_eq!(screen_origins(serde_json::json!([{ "label": "Save", "event": "SAVE" }]), tree), [Some(Origin::Control), None]);
    }

    #[test]
    fn q7_a_config_resolved_button_is_sendable() {
        let tree = serde_json::json!({ "type": "button", "label": "Save", "action": "@config.menu" });
        assert_eq!(screen_origins(serde_json::json!("SAVE"), tree), [Some(Origin::Control), None]);
    }

    #[test]
    fn q7_a_config_bound_screen_declares_what_the_config_value_names() {
        let button = serde_json::json!({ "type": "button", "label": "Save", "action": "SAVE" });
        assert_eq!(screen_origins(button, serde_json::json!("@config.menu")), [Some(Origin::Control), None]);
    }

    #[test]
    fn control_q7_a_screen_built_at_run_time_is_still_open() {
        let open = [Some(Origin::Control), Some(Origin::Control)];
        assert_eq!(screen_origins(serde_json::json!([]), serde_json::json!("@entity.screen")), open);
    }

    #[test]
    fn each_origin_names_why_a_client_may_send_it() {
        assert_eq!(origin_of("Uploader", "INIT"), Some(Origin::Lifecycle));
        assert_eq!(origin_of("Form", "SUBMIT"), Some(Origin::ClientStep));
        assert_eq!(origin_of("Uploader", "UPLOAD"), Some(Origin::Leg), "a server listener of a client-run emit");
        assert_eq!(origin_of("Api", "PING"), Some(Origin::Input));
    }

    #[test]
    fn a_declared_input_of_a_trait_no_route_page_places_is_no_clients() {
        let (traits, mut routed) = program();
        routed.remove("Api");
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let table = origin_table(&refs, &routed, [("Api".to_string(), "PING".to_string())]);
        assert_eq!(table.origin("Api", "PING"), None, "only the program sends it (EXEC-FIELD-3)");
        assert_eq!(origin_of("Api", "PING"), Some(Origin::Input), "control: a route page places Api");
    }

    #[test]
    fn a_client_run_trait_no_route_page_places_starts_no_step() {
        let (traits, _) = program();
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let table = origin_table(&refs, &HashSet::new(), []);
        assert_eq!(table.origin("Form", "SUBMIT"), None, "on a boot page the host runs it (EXEC-ENDPOINT-3a)");
        assert_eq!(table.origin("Uploader", "UPLOAD"), None, "so its emit is no leg either");
    }

    fn heard_upload(listen: serde_json::Value) -> Option<Origin> {
        let traits = [
            def(serde_json::json!({ "name": "Form", "dispatch": "client", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["emit", "PICKED", {}]] }])) })),
            def(serde_json::json!({ "name": "Uploader", "listens": [listen], "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "UPLOAD", "effects": [] }])) })),
        ];
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let routed: HashSet<String> = ["Form", "Uploader"].into_iter().map(str::to_string).collect();
        origin_table(&refs, &routed, []).origin("Uploader", "UPLOAD")
    }

    #[test]
    fn c72_a_listen_naming_no_source_is_no_leg() {
        assert_eq!(heard_upload(serde_json::json!({ "event": "PICKED", "triggers": "UPLOAD" })), None);
    }

    #[test]
    fn control_c72_a_wildcard_listen_is_a_leg() {
        let listen = serde_json::json!({ "event": "PICKED", "triggers": "UPLOAD", "source": { "kind": "any" } });
        assert_eq!(heard_upload(listen), Some(Origin::Leg));
    }

    fn signing_origin(upload: serde_json::Value, refresh: serde_json::Value, ping: serde_json::Value) -> [Option<Origin>; 3] {
        let traits = vec![
            def(serde_json::json!({ "name": "Form", "dispatch": "client", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["emit", "PICKED", {}]] }])) })),
            def(serde_json::json!({ "name": "Uploader",
                "listens": [{ "event": "PICKED", "triggers": "UPLOAD", "source": { "kind": "trait", "trait": "Form" } }],
                "stateMachine": machine(serde_json::json!([
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "button", "label": "Refresh", "action": "REFRESH" }]] },
                    { "from": "idle", "to": "idle", "event": "REFRESH", "effects": [refresh] },
                    { "from": "idle", "to": "idle", "event": "UPLOAD", "effects": [upload] }])) })),
            def(serde_json::json!({ "name": "Api", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "PING", "effects": [ping] }])) })),
        ];
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let routed: HashSet<String> = ["Form", "Uploader", "Api"].into_iter().map(str::to_string).collect();
        let table = origin_table(&refs, &routed, [("Api".to_string(), "PING".to_string())]);
        [table.origin("Uploader", "UPLOAD"), table.origin("Uploader", "REFRESH"), table.origin("Api", "PING")]
    }

    #[test]
    fn the_table_names_each_credentialed_step_a_client_would_reach_and_by_which_route() {
        let traits = vec![
            def(serde_json::json!({ "name": "Form", "dispatch": "client", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["emit", "PICKED", {}]] }])) })),
            def(serde_json::json!({ "name": "Uploader",
                "listens": [{ "event": "PICKED", "triggers": "UPLOAD", "source": { "kind": "trait", "trait": "Form" } }],
                "stateMachine": machine(serde_json::json!([
                    { "from": "idle", "to": "idle", "event": "UPLOAD", "effects": [["ed25519/sign", "@config.signingKey", "payload"]] }])) })),
        ];
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let routed: HashSet<String> = ["Form", "Uploader"].into_iter().map(str::to_string).collect();
        let table = origin_table(&refs, &routed, []);
        assert_eq!(table.credential_refusals(), vec![("Uploader", "UPLOAD", Origin::Leg)]);
        assert!(table.credential_refusals().iter().all(|(t, _, _)| *t != "Form"), "control: the client's own step is no refusal");
    }

    #[test]
    fn a_step_that_hands_an_operator_a_credential_is_no_clients_by_any_route_but_a_declared_input() {
        let sign = serde_json::json!(["let", [["s", ["ed25519/sign", "@config.signingKey", "payload"]]], ["emit", "SIGNED", { "s": "@s" }]]);
        assert_eq!(signing_origin(sign.clone(), sign.clone(), sign), [None, None, Some(Origin::Input)], "neither a leg nor a control reaches it; a declared input still does");
        let keyed_hmac = serde_json::json!(["hmac/sha", "sha256", "credential", "@config.hookSecret", "body"]);
        assert_eq!(signing_origin(keyed_hmac.clone(), keyed_hmac, serde_json::json!(["emit", "PONG", {}])), [None, None, Some(Origin::Input)], "an hmac keyed by a credential");
        let plain_hmac = serde_json::json!(["hmac/sha", "sha256", "text", "k", "body"]);
        assert_eq!(
            signing_origin(plain_hmac.clone(), plain_hmac, serde_json::json!(["emit", "PONG", {}])),
            [Some(Origin::Leg), Some(Origin::Control), Some(Origin::Input)],
            "control: an hmac over a plain key carries no credential"
        );
    }

    #[test]
    fn a_credentialed_client_step_and_a_credentialed_browser_tick_arm_are_refused_by_their_own_routes() {
        let sign = serde_json::json!(["ed25519/sign", "@config.signingKey", "payload"]);
        let traits = vec![
            def(serde_json::json!({ "name": "Form", "dispatch": "client", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [sign.clone()] },
                { "from": "idle", "to": "idle", "event": "PLAIN", "effects": [] }])) })),
            def(serde_json::json!({ "name": "Beat",
                "ticks": [{ "name": "beat", "interval": 1000, "effects": [["emit", "BEAT", {}]] }],
                "stateMachine": machine(serde_json::json!([
                    { "from": "idle", "to": "idle", "event": "BEAT", "effects": [sign] }])) })),
        ];
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let routed: HashSet<String> = ["Form", "Beat"].into_iter().map(str::to_string).collect();
        let table = origin_table(&refs, &routed, []);
        assert_eq!(table.origin("Form", "SUBMIT"), None);
        assert_eq!(table.origin("Beat", "BEAT"), None);
        assert_eq!(table.credential_refusals(), vec![("Beat", "BEAT", Origin::Tick), ("Form", "SUBMIT", Origin::ClientStep)]);
        assert_eq!(table.origin("Form", "PLAIN"), Some(Origin::ClientStep), "control: an uncredentialed step of the same trait is sendable");
    }

    #[test]
    fn the_entries_are_sorted_by_trait_and_event() {
        let (traits, routed) = program();
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let table = origin_table(&refs, &routed, []);
        let keys: Vec<(&str, &str)> = table.entries().into_iter().map(|(t, e, _)| (t, e)).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert!(table.pattern_events.contains("REFRESH"));
    }

    #[test]
    fn a_literal_event_subscription_prop_names_its_trait_under_the_event_once_at_load() {
        use crate::language::pattern_props::PATTERN_EVENT_NAME_PROPS;
        let listen = PATTERN_EVENT_NAME_PROPS.iter().find_map(|(pattern, props)| props.iter().find(|(_, (kind, _))| *kind == "event-listen").map(|(prop, _)| (*pattern, *prop)));
        let mut traits = program().0;
        if let Some((pattern, prop)) = listen {
            traits.push(def(serde_json::json!({ "name": "Watcher", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": pattern, prop: "PICKED" }]] }])) })));
        }
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let table = origin_table(&refs, &HashSet::new(), []);
        let expected: HashMap<String, HashSet<String>> = listen.map(|_| ("PICKED".to_string(), ["Watcher".to_string()].into_iter().collect())).into_iter().collect();
        assert_eq!(table.pattern_listeners, expected, "a button's action is an emit, never a subscription");
    }

    fn reads_of(traits: Vec<TraitDefinition>) -> HashMap<String, BrowserFields> {
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let routed: HashSet<String> = ["Stage", "Session"].into_iter().map(str::to_string).collect();
        origin_table(&refs, &routed, []).reads
    }

    #[test]
    fn g_cross_1233_a_server_traits_steps_add_no_field_to_what_the_browser_holds() {
        let reads = reads_of(vec![
            def(serde_json::json!({ "name": "Stage", "dispatch": "client", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "HELD", {}]] }])) })),
            def(serde_json::json!({ "name": "Session",
                "listens": [{ "event": "HELD", "triggers": "HELD", "source": { "kind": "trait", "trait": "Stage" } }],
                "stateMachine": machine(serde_json::json!([
                    { "from": "idle", "to": "idle", "event": "HELD", "effects": [["set", "@entity.cache", "payload"]] }])) })),
        ]);
        assert!(!reads["Session"].keeps("cache"), "the browser never runs a server trait's step");
    }

    #[test]
    fn control_a_client_traits_step_still_holds_what_it_writes() {
        let reads = reads_of(vec![def(serde_json::json!({ "name": "Stage", "dispatch": "client", "stateMachine": machine(serde_json::json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.note", "payload"]] }])) }))]);
        assert!(reads["Stage"].keeps("note"));
    }

    fn listener_of(form_effects: serde_json::Value, tree: serde_json::Value, source: serde_json::Value, heard: &str) -> Option<Origin> {
        let traits = [
            def(serde_json::json!({ "name": "Form", "dispatch": "client", "stateMachine": machine(serde_json::json!([
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", tree]] },
                { "from": "idle", "to": "idle", "event": "SAVE", "effects": form_effects }])) })),
            def(serde_json::json!({ "name": "Uploader",
                "listens": [{ "event": heard, "triggers": "UPLOAD", "source": source }],
                "stateMachine": machine(serde_json::json!([{ "from": "idle", "to": "idle", "event": "UPLOAD", "effects": [] }])) })),
        ];
        let refs: Vec<&TraitDefinition> = traits.iter().collect();
        let routed: HashSet<String> = ["Form", "Uploader"].into_iter().map(str::to_string).collect();
        origin_table(&refs, &routed, []).origin("Uploader", "UPLOAD")
    }

    fn save_button() -> serde_json::Value {
        serde_json::json!({ "type": "button", "label": "Save", "action": "SAVE" })
    }

    fn from_form() -> serde_json::Value {
        serde_json::json!({ "kind": "trait", "trait": "Form" })
    }

    #[test]
    fn a_press_whose_step_takes_a_credential_opens_no_listener() {
        let sign = serde_json::json!([["ed25519/sign", "@config.signingKey", "payload"]]);
        assert_eq!(listener_of(sign, save_button(), from_form(), "SAVE"), None);
    }

    #[test]
    fn control_a_press_whose_step_takes_no_credential_opens_its_listener() {
        assert_eq!(listener_of(serde_json::json!([]), save_button(), from_form(), "SAVE"), Some(Origin::Leg));
    }

    #[test]
    fn a_wildcard_listener_takes_an_arm_event_a_run_time_screen_may_raise() {
        let any = serde_json::json!({ "kind": "any" });
        assert_eq!(listener_of(serde_json::json!([]), serde_json::json!("@entity.screen"), any, "SAVE"), Some(Origin::Leg));
    }

    #[test]
    fn control_a_wildcard_listener_of_an_event_the_run_time_screen_has_no_arm_for_stays_internal() {
        let any = serde_json::json!({ "kind": "any" });
        assert_eq!(listener_of(serde_json::json!([]), serde_json::json!("@entity.screen"), any, "SETTLED"), None);
    }

    /// Which of `Form`'s steps save: `SAVE` persists, `ASK` routes its answer to `SAVE`, `TELL` emits `TOLD`, `IDLE` does nothing.
    fn saving_steps(heard: &[&str]) -> Vec<&'static str> {
        let step = |event: &str, effects: serde_json::Value| serde_json::json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
        let form = def(serde_json::json!({ "name": "Form", "stateMachine": machine(serde_json::json!([
            step("SAVE", serde_json::json!([["when", true, ["persist", "create", "Note", { "id": "n1" }]]])),
            step("ASK", serde_json::json!([["os/getenv", "HOME", { "emit": { "success": "SAVE" } }]])),
            step("TELL", serde_json::json!([["emit", "TOLD", {}]])),
            step("IDLE", serde_json::json!([]))])) }));
        let listens: Vec<crate::schema::ListenDefinition> =
            heard.iter().map(|event| crate::json_value::from_json_value(&serde_json::json!({ "event": event, "triggers": "HEAR", "source": from_form() })).unwrap()).collect();
        let saves = Saves::of(&[&form], &Residence::none(), &ProgramWalk::of(&[&form], &own_of(&[&form])), listens.iter());
        ["SAVE", "ASK", "TELL", "IDLE"].into_iter().filter(|event| saves.step("Form", event)).collect()
    }

    #[test]
    fn a_step_saves_by_its_own_persist_or_by_the_step_its_answer_leads_to() {
        assert_eq!(saving_steps(&[]), ["SAVE", "ASK"]);
    }

    #[test]
    fn a_step_heard_by_a_trait_not_loaded_yet_may_save() {
        assert_eq!(saving_steps(&["TOLD"]), ["SAVE", "ASK", "TELL"]);
    }

    #[test]
    fn control_a_trait_not_loaded_yet_that_hears_another_event_changes_nothing() {
        assert_eq!(saving_steps(&["OTHER"]), ["SAVE", "ASK"]);
    }

    /// Whether what `Form` says on its own is the held reading once `change` was made to its definitions and residence.
    fn kept(change: impl FnOnce(&mut HashMap<String, std::sync::Arc<TraitDefinition>>, &mut Residence)) -> bool {
        let form = def(serde_json::json!({ "name": "Form", "stateMachine": machine(serde_json::json!([])) }));
        let mut defs = HashMap::from([("Form".to_string(), std::sync::Arc::new(form))]);
        let mut residence = Residence::none();
        let held = OwnByTrait::of(&defs, &residence, None);
        change(&mut defs, &mut residence);
        std::sync::Arc::ptr_eq(&held.traits["Form"], &OwnByTrait::of(&defs, &residence, Some(&held)).traits["Form"])
    }

    #[test]
    fn a_definition_the_next_program_still_holds_is_not_read_again() {
        assert!(kept(|defs, _| {
            let list = def(serde_json::json!({ "name": "List", "stateMachine": machine(serde_json::json!([])) }));
            defs.insert("List".to_string(), std::sync::Arc::new(list));
        }));
    }

    #[test]
    fn control_a_replaced_definition_is_read_again() {
        assert!(!kept(|defs, _| {
            let again = (*defs["Form"]).clone();
            defs.insert("Form".to_string(), std::sync::Arc::new(again));
        }));
    }

    #[test]
    fn control_operators_that_reside_elsewhere_are_read_again() {
        let sites = std::collections::BTreeMap::from([("app/act".to_string(), RunsOn::Server)]);
        assert!(!kept(|_, residence| *residence = Residence::none().with_operator_sites(std::sync::Arc::new(sites))));
    }
}
