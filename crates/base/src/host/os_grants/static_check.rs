//! The static `os/` grant check over a lowered program (`program/os-grants`): every `os/` call is covered by the
//! grants of the orbital that makes it (app level plus the orbital's own), its targets are literals, and a declared
//! entry is well formed and used. The requirement derivation and the coverage are this module's siblings; this one
//! walks the program and answers typed findings, and the std lint words them.

use super::{
    anchored_sexpr, concat_static_prefix, os_possible_uses, os_requirements_deferring, DevResource, KernelKind, MemKind, OsGrants,
    OsRequirement,
};
use crate::collections::IndexMap;
use crate::os::{split_envelope, OsOp};
use crate::schema::types::{ListenDefinition, ListenSource, TickDefinition, TransitionDefinition};
use crate::schema::{ConfigField, OrbitalSchema, SExpression, TraitDefinition, TraitReference};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use serde::{Deserialize, Serialize};

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OsGrantFindingCode {
    Missing,
    Unused,
    EntryInvalid,
    TargetNotStatic,
    ShaderInvalid,
    BindingMismatch,
    ConfigEnvUngranted,
}

/// One finding. `entry` is what the call needs (`missing`), the granted entry (`unused`) or the problem
/// (`entry-invalid`); `grant` is the entry to add for a `missing` one and `app` says the app-level bracket takes it
/// too; `argument` is the 1-based argument of a `target-not-static` call; `via` says how a finding of the finished
/// program arose (`config`, `config-unresolvable`, `computed-path`) and is absent for one of the program as written;
/// `bounded` is set on a `missing` finding: `false` when the need's target is chosen per call (a host-pattern `net`
/// need), `true` when the need names a literal target.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsGrantFinding {
    pub code: OsGrantFindingCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orbital: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    pub site: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<OsGrantVia>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounded: Option<bool>,
}

/// How a finding of the finished program arose.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OsGrantVia {
    Config,
    ConfigUnresolvable,
    ComputedPath,
}

/// What `program/os-grants` answers: the findings of one pass.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsGrantsReport {
    pub findings: Vec<OsGrantFinding>,
}

/// Which pass: the program as written, or the finished program, where a config-fed target is a literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsGrantPass {
    Written,
    Final,
}

/// The one list of call heads the grant analysis reads; `each_os_call`, `program_uses`, `guest_needs`,
/// `opens_declared_guest` and `grant_relevant` all classify through it.
enum GrantHead {
    Os(OsOp),
    ProgramOpen,
    ProgramDispatch,
    ProgramInputs,
    HmacSha,
    Granted,
    Plain,
}

fn registry_grant(head: &str) -> Option<&'static [crate::os_grants::OsGrantNeed]> {
    crate::language::registry::try_get_operator(head).and_then(|operator| operator.grant.as_deref())
}

fn grant_head(head: &str) -> GrantHead {
    if let Some(op) = OsOp::from_name(head) {
        return GrantHead::Os(op);
    }
    match head {
        "program/open" => GrantHead::ProgramOpen,
        "program/dispatch" => GrantHead::ProgramDispatch,
        "program/inputs" => GrantHead::ProgramInputs,
        "hmac/sha" => GrantHead::HmacSha,
        _ if registry_grant(head).is_some() => GrantHead::Granted,
        _ => GrantHead::Plain,
    }
}

/// The one list of object keys the grant analysis reads.
fn grant_trigger_key(key: &str) -> bool {
    matches!(key, "credential" | "anchor")
}

fn each_os_call<'a>(expr: &'a SExpression, visit: &mut dyn FnMut(OsOp, &'a [SExpression]) -> Result<(), crate::language_data::LanguageDataError>) -> Result<(), crate::language_data::LanguageDataError> {
    match expr {
        SExpression::Array(arr) => {
            if let Some(SExpression::String(head)) = arr.first() {
                if let GrantHead::Os(op) = grant_head(head) {
                    visit(op, &arr[1..])?;
                }
            }
            for item in arr {
                each_os_call(item, visit)?;
            }
        }
        SExpression::Object(obj) => {
            for v in obj.values() {
                each_os_call(v, visit)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// A target read from the composing call site's `config`: the binding `@config.*`, or a call whose data
/// argument (its first) is one.
fn config_rooted(expr: &SExpression) -> bool {
    match expr {
        SExpression::Array(arr) if expr.is_call() => arr.get(1).is_some_and(config_rooted),
        _ => expr
            .binding_path()
            .is_some_and(|path| path.split('.').next() == Some("config")),
    }
}

/// A target fed by the composing call site's config in the program as written: a `config_rooted` read, or a
/// declared-knob read the inline phase substituted for one (its value is the knob's default, which the composer may
/// replace).
fn knob_fed(expr: &SExpression) -> bool {
    match expr {
        SExpression::Array(arr) if expr.declared_knob_literal().is_none() && expr.is_call() => {
            arr.get(1).is_some_and(knob_fed)
        }
        _ => config_rooted(expr) || expr.declared_knob_literal().is_some(),
    }
}

/// The `path` of an anchored argument when it depends on the composing call site's config.
fn deferred_anchored_path(arg: &SExpression) -> Option<&SExpression> {
    let (_, path) = anchored_sexpr(arg).ok().flatten()?;
    let path = path?;
    let concat_has_config = matches!(path, SExpression::Array(pieces)
        if pieces.first().and_then(SExpression::as_str) == Some("str/concat") && pieces[1..].iter().any(config_rooted));
    (config_rooted(path) || concat_has_config).then_some(path)
}

/// The anchored paths an argument carries: itself when it is one, else each field of an options object that is
/// one (`os/spawn`'s `cwd`), with the field's key.
fn anchored_slots(arg: &SExpression) -> Vec<(Option<&str>, &SExpression)> {
    if anchored_sexpr(arg).ok().flatten().is_some() {
        return vec![(None, arg)];
    }
    match arg {
        SExpression::Object(fields) => fields
            .iter()
            .filter(|(_, value)| anchored_sexpr(value).ok().flatten().is_some())
            .map(|(key, value)| (Some(key.as_str()), value))
            .collect(),
        _ => Vec::new(),
    }
}

/// What the calls of `op` could still require once their deferred anchored paths are known: each such path read
/// as far as its leading literal directory, so a grant a deferred call can reach is not unused.
fn deferred_reach(op: OsOp, positional: &[SExpression]) -> Vec<OsRequirement> {
    let mut pieces: Vec<&SExpression> = Vec::new();
    for arg in positional {
        let candidates: Vec<&SExpression> = match arg {
            SExpression::Object(fields) if anchored_sexpr(arg).ok().flatten().is_none() => {
                fields.values().collect()
            }
            _ => vec![arg],
        };
        for candidate in candidates {
            if let Some(path) = deferred_anchored_path(candidate) {
                pieces.push(path);
                if let SExpression::Array(parts) = path {
                    pieces.extend(parts[1..].iter());
                }
            }
        }
    }
    if pieces.is_empty() {
        return Vec::new();
    }
    os_requirements_deferring(op, positional, &|expr| {
        config_rooted(expr) && !pieces.iter().any(|piece| std::ptr::eq(*piece, expr))
    })
    .unwrap_or_default()
}

/// Every path an anchored `path` can take in the finished program: each config piece replaced by each value its
/// knob can hold. `None` when a piece cannot be read as text.
fn anchored_path_values(
    path: &SExpression,
    config: &IndexMap<String, ConfigField>,
) -> Option<Vec<SExpression>> {
    let readable = |value: &SExpression| matches!(value, SExpression::String(s) if !s.starts_with('@'));
    let SExpression::Array(arr) = path else {
        let values = config_values(path, config)?;
        return values.iter().all(readable).then_some(values);
    };
    if arr.first().and_then(SExpression::as_str) != Some("str/concat") {
        let values = config_values(path, config)?;
        return values.iter().all(readable).then_some(values);
    }
    let mut built: Vec<Vec<SExpression>> = vec![vec![SExpression::string("str/concat")]];
    for piece in &arr[1..] {
        let options = if config_rooted(piece) {
            config_values(piece, config)?
        } else {
            vec![piece.clone()]
        };
        if !options.iter().all(|o| readable(o) || !config_rooted(piece)) {
            return None;
        }
        let mut next = Vec::new();
        for head in &built {
            for option in &options {
                let mut grown = head.clone();
                grown.push(option.clone());
                next.push(grown);
            }
        }
        built = next;
    }
    Some(built.into_iter().map(SExpression::array).collect())
}

fn sites_where<'a>(
    trait_def: &'a TraitDefinition,
    path: &str,
    transition_runs: impl Fn(&TransitionDefinition) -> bool,
    tick_runs: impl Fn(&TickDefinition) -> bool,
) -> Vec<(&'a SExpression, String)> {
    let mut sites = Vec::new();
    for (i, transition) in trait_def.state_machine.transitions.iter().enumerate() {
        if transition
            .guard
            .as_ref()
            .is_some_and(SExpression::is_statically_false)
            || !transition_runs(transition)
        {
            continue;
        }
        for (j, effect) in transition.effects.iter().flatten().enumerate() {
            sites.push((
                effect,
                format!("{path}.stateMachine.transitions[{i}].effects[{j}]"),
            ));
        }
    }
    for (i, tick) in trait_def.ticks.iter().flatten().enumerate() {
        if !tick_runs(tick) {
            continue;
        }
        for (j, effect) in tick.effects.iter().enumerate() {
            sites.push((effect, format!("{path}.ticks[{i}].effects[{j}]")));
        }
    }
    sites
}

type Raised<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;

fn mentions<'a>(expr: &'a SExpression, out: &mut BTreeSet<&'a str>) {
    match expr {
        SExpression::String(_) => out.extend(expr.as_str()),
        SExpression::Array(items) => items.iter().for_each(|item| mentions(item, out)),
        SExpression::Object(fields) => fields.values().for_each(|value| mentions(value, out)),
        _ => {}
    }
}

fn is_lifecycle(event: &str) -> bool {
    event == "INIT" || event.starts_with('$')
}

struct Reach {
    events: BTreeSet<String>,
    states: BTreeSet<String>,
    any_state: bool,
}

impl Reach {
    fn in_state(&self, state: &str) -> bool {
        self.any_state || state == "*" || self.states.contains(state)
    }

    fn tick_runs(&self, tick: &TickDefinition) -> bool {
        match tick.applies_to.as_deref() {
            None | Some([]) => true,
            Some(states) => states.iter().any(|state| self.in_state(state)),
        }
    }

    fn transition_runs(&self, transition: &TransitionDefinition) -> bool {
        self.events.contains(&transition.event) && transition.from.states().into_iter().any(|from| self.in_state(from))
    }
}

/// The events and states of `trait_def` that can run in the finished program. An event with a `listens` edge runs
/// only when one edge is live: its source is outside the orbital or unnamed, or a sibling trait whose effects
/// (outside a statically false guard) or ticks name the event. A transition runs when its event is live and one of
/// its `from` states is reachable (the initial state, or a `to` of a running transition); a tick runs when it names
/// no state or a reachable one. What a running transition or tick effect names becomes a live event, until nothing
/// new runs. An event no edge triggers and no effect of the trait names is an entry, as is a lifecycle event. A
/// machine with no initial state counts every state as reachable.
fn live_reach<'a>(siblings: &'a [(usize, Arc<TraitDefinition>)], trait_def: &'a TraitDefinition, raised_cache: &mut Raised<'a>) -> Reach {
    let listens: Vec<&ListenDefinition> = trait_def.listens.iter().flat_map(|l| l.iter()).collect();
    let trait_named = |name: &str| {
        siblings.iter().map(|(_, td)| &**td).find(|td| td.name == name)
    };
    let mut raised_by = |source: &'a TraitDefinition, event: &str| {
        raised_cache
            .entry(source.name.as_str())
            .or_insert_with(|| {
                let mut named = BTreeSet::new();
                for transition in source.state_machine.transitions.iter() {
                    if transition.guard.as_ref().is_some_and(SExpression::is_statically_false) {
                        continue;
                    }
                    transition.effects.iter().flatten().for_each(|effect| mentions(effect, &mut named));
                }
                for tick in source.ticks.iter().flatten() {
                    tick.effects.iter().for_each(|effect| mentions(effect, &mut named));
                }
                named
            })
            .contains(event)
    };
    let mut live: BTreeSet<String> = BTreeSet::new();
    let mut listened: BTreeSet<&str> = BTreeSet::new();
    for listen in &listens {
        let trigger = listen.triggers.as_deref().unwrap_or(listen.event.as_str());
        listened.insert(trigger);
        let reaches = match &listen.source {
            Some(ListenSource::Trait { trait_name, .. }) => match trait_named(trait_name) {
                Some(source) => raised_by(source, listen.event.as_str()),
                None => true,
            },
            _ => true,
        };
        if reaches {
            live.insert(trigger.to_string());
        }
    }
    let transition_mentions: Vec<BTreeSet<&str>> = trait_def
        .state_machine
        .transitions
        .iter()
        .map(|transition| {
            let mut named: BTreeSet<&str> = BTreeSet::new();
            transition.effects.iter().flatten().for_each(|effect| mentions(effect, &mut named));
            named
        })
        .collect();
    let tick_mentions: Vec<BTreeSet<&str>> = trait_def
        .ticks
        .iter()
        .flatten()
        .map(|tick| {
            let mut named: BTreeSet<&str> = BTreeSet::new();
            tick.effects.iter().for_each(|effect| mentions(effect, &mut named));
            named
        })
        .collect();
    let named_here: BTreeSet<&str> = transition_mentions.iter().chain(&tick_mentions).flatten().copied().collect();
    for transition in trait_def.state_machine.transitions.iter() {
        let event = transition.event.as_str();
        if is_lifecycle(event) || !(listened.contains(event) || named_here.contains(event)) {
            live.insert(event.to_string());
        }
    }
    let initial: Vec<&str> = trait_def.state_machine.states.iter().filter(|s| s.is_initial == Some(true)).map(|s| s.name.as_str()).collect();
    let mut reach = Reach {
        events: live,
        states: initial.iter().map(|s| s.to_string()).collect(),
        any_state: initial.is_empty(),
    };
    loop {
        let before = (reach.events.len(), reach.states.len());
        let mut raised: BTreeSet<&str> = BTreeSet::new();
        let mut entered = BTreeSet::new();
        for (transition, named) in trait_def.state_machine.transitions.iter().zip(&transition_mentions) {
            if reach.transition_runs(transition) && !transition.guard.as_ref().is_some_and(SExpression::is_statically_false) {
                raised.extend(named.iter().copied());
                entered.insert(transition.to.clone());
            }
        }
        for (tick, named) in trait_def.ticks.iter().flatten().zip(&tick_mentions) {
            if reach.tick_runs(tick) {
                raised.extend(named.iter().copied());
            }
        }
        for event in raised {
            if !reach.events.contains(event) {
                reach.events.insert(event.to_string());
            }
        }
        reach.states.extend(entered);
        if (reach.events.len(), reach.states.len()) == before {
            return reach;
        }
    }
}

fn reachable_effect_sites<'a>(siblings: &'a [(usize, Arc<TraitDefinition>)], trait_def: &'a TraitDefinition, path: &str, raised_cache: &mut Raised<'a>) -> Vec<(&'a SExpression, String)> {
    let reach = live_reach(siblings, trait_def, raised_cache);
    sites_where(trait_def, path, |transition| reach.transition_runs(transition), |tick| reach.tick_runs(tick))
}

fn trait_path(
    orbital_index: usize,
    orbital_name: &str,
    trait_index: usize,
    trait_ref: &TraitReference,
) -> String {
    let name = match trait_ref {
        TraitReference::Inline(td) => td.name.as_str(),
        TraitReference::Bound { body, binding } => binding.name.as_deref().unwrap_or(body.name.as_str()),
        TraitReference::Reference {
            binding, reference, ..
        } => binding
            .name
            .as_deref()
            .or(reference.as_deref())
            .unwrap_or("<anonymous>"),
    };
    format!("orbitals[{orbital_index} ({orbital_name})].traits[{trait_index} ({name})]")
}

fn describe(need: &OsRequirement) -> String {
    match need {
        OsRequirement::Fs { path, mode } => format!("fs {path:?} {}", mode.name()),
        OsRequirement::FsTree { root, mode } => format!("fs \"{root}**\" {}", mode.name()),
        OsRequirement::FsAnchored { anchor, path, mode } => {
            format!("fs {} {path:?} {}", anchor.label(), mode.name())
        }
        OsRequirement::FsAnchoredTree { anchor, root, mode } => {
            format!("fs {} \"{root}**\" {}", anchor.label(), mode.name())
        }
        OsRequirement::Exec { command } => format!("exec {command:?}"),
        OsRequirement::ExecAnchored { anchor, path } => match path {
            Some(path) => format!("exec {} {path:?}", anchor.label()),
            None => format!("exec {}", anchor.label()),
        },
        OsRequirement::Net { host, port, kinds } => {
            let kinds: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
            format!("net \"{host}:{port}\" {}", kinds.join(" or "))
        }
        OsRequirement::NetPattern { port, kinds } => {
            let kinds: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
            format!("net a host chosen per call at port {port} {}", kinds.join(" or "))
        }
        OsRequirement::NetAnchored { host, port, kinds } => {
            let kinds: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
            format!(
                "net {}, {} {}",
                host.label(),
                port.label(),
                kinds.join(" or ")
            )
        }
        OsRequirement::Env { name } => format!("env {name:?}"),
        OsRequirement::Stdio { kind } => format!("stdio {}", kind.name()),
        OsRequirement::Sys { kind } => format!("sys {}", kind.name()),
        OsRequirement::Desktop { kind } => format!("desktop {}", kind.name()),
        OsRequirement::Kv { store, mode } => format!("kv {store:?} {}", mode.name()),
        OsRequirement::Dev { resource, kind } => {
            format!("dev {} {}", dev_resource_label(resource), kind.name())
        }
        OsRequirement::Mem { kind: MemKind::Atomic, .. } => "mem atomic cells of a shared arena".to_string(),
        OsRequirement::Mem { kind, capacity: Some(n) } => format!("mem arena of {n} bytes {}", kind.name()),
        OsRequirement::Mem { kind, capacity: None } => format!("mem arena {}", kind.name()),
        OsRequirement::MemShared { capacity: Some(n) } => format!("mem shared arena of {n} bytes create"),
        OsRequirement::MemShared { capacity: None } => "mem shared arena create".to_string(),
        OsRequirement::Kernel { kind: KernelKind::Call, operator: Some(name) } => format!("kernel apply {name:?}"),
        OsRequirement::Kernel { kind, operator: None } => format!("kernel {}", kind.name()),
        OsRequirement::Kernel { kind, operator: Some(name) } => format!("kernel {} {name:?}", kind.name()),
        OsRequirement::Ffi { library, symbol } => format!("ffi {library:?} {symbol}"),
        OsRequirement::Gpu { kind } => format!("gpu device {}", kind.name()),
        OsRequirement::Proc { kind } => format!("proc {}", kind.name()),
        OsRequirement::Sched { kind } => format!("sched {}", kind.name()),
        OsRequirement::Clock { kind } => format!("clock {}", kind.name()),
    }
}

/// The grant entry that would cover `need`, and whether the app-level bracket takes it as well as the orbital's.
fn grant_entry(need: &OsRequirement) -> (String, bool) {
    match need {
        OsRequirement::Fs { path, mode } if !path.starts_with('/') => (
            format!("fs: {{ \"<absolute glob covering {path}>\": [{}] }} (a grant entry is an absolute glob; {path:?} is relative)", mode.name()),
            true,
        ),
        OsRequirement::FsTree { root, mode } if !root.starts_with('/') => (
            format!("fs: {{ \"<absolute glob covering {root}**>\": [{}] }} (a grant entry is an absolute glob; {root:?} is relative)", mode.name()),
            true,
        ),
        OsRequirement::Fs { path, mode } => {
            (format!("fs: {{ {path:?}: [{}] }}", mode.name()), true)
        }
        OsRequirement::FsTree { root, mode } => {
            (format!("fs: {{ \"{root}**\": [{}] }}", mode.name()), true)
        }
        OsRequirement::FsAnchored { anchor, path, mode } => (
            format!("fs: {{ {}: {path:?}: [{}] }}", anchor.label(), mode.name()),
            true,
        ),
        OsRequirement::FsAnchoredTree { anchor, root, mode } => (
            format!(
                "fs: {{ {}: \"{root}**\": [{}] }}",
                anchor.label(),
                mode.name()
            ),
            true,
        ),
        OsRequirement::Exec { command } => (format!("exec: [{command:?}]"), false),
        OsRequirement::ExecAnchored { anchor, path } => match path {
            Some(path) => (format!("exec: [{} {path:?}]", anchor.label()), false),
            None => (format!("exec: [{}]", anchor.label()), false),
        },
        OsRequirement::NetAnchored { host, port, kinds } => (
            format!(
                "net: {{ {}, {}: [{}] }}",
                host.label(),
                port.label(),
                kinds.first().map_or("tcp", |k| k.name())
            ),
            false,
        ),
        OsRequirement::NetPattern { port, kinds } => (
            format!(
                "net: {{ \"*.<domain>:{port}\": [{}] }}",
                kinds.first().map_or("tcp", |k| k.name())
            ),
            false,
        ),
        OsRequirement::Net { host, port, kinds } => (
            format!(
                "net: {{ \"{host}:{port}\": [{}] }}",
                kinds.first().map_or("tcp", |k| k.name())
            ),
            false,
        ),
        OsRequirement::Env { name } => (format!("env: [{name:?}]"), false),
        OsRequirement::Stdio { kind } => (format!("stdio: [{}]", kind.name()), false),
        OsRequirement::Sys { kind } => (format!("sys: [{}]", kind.name()), false),
        OsRequirement::Desktop { kind } => (format!("desktop: [{}]", kind.name()), false),
        OsRequirement::Dev { resource, kind } => (
            format!(
                "dev: {{ \"{}\": [{}] }}",
                dev_grant_target(resource),
                kind.name()
            ),
            true,
        ),
        OsRequirement::MemShared { capacity } => (
            match capacity {
                Some(n) => format!("mem: {{ \"shared:{n}\": [create] }}"),
                None => "mem: { \"shared:<maxBytes>\": [create] }".to_string(),
            },
            true,
        ),
        OsRequirement::Kernel { kind, operator } => (
            match (kind, operator) {
                (KernelKind::Call, Some(name)) => format!("kernel: {{ \"apply:{name}\": [call] }}"),
                (KernelKind::Call, None) => "kernel: { \"apply:<operator>\": [call] }".to_string(),
                (KernelKind::Reorder, _) => "kernel: { \"queue\": [reorder] }".to_string(),
                (KernelKind::Read, _) => "kernel: { \"introspect\": [read] }".to_string(),
                (KernelKind::Spawn, _) => "kernel: { \"guest\": [spawn] }".to_string(),
                (KernelKind::Declared, _) => "kernel: { \"guest\": [spawn, declared] }".to_string(),
                (KernelKind::Program, _) => "kernel: { \"guest\": [spawn, program] }".to_string(),
                (KernelKind::Step, _) => "kernel: { \"guest\": [step] }".to_string(),
            },
            true,
        ),
        OsRequirement::Ffi { library, symbol } => (format!("ffi: {{ {library:?}: {{ {symbol}: \"<signature>\" }} }}"), true),
        OsRequirement::Gpu { kind } => (format!("gpu: {{ \"device:<maxBytes>\": [{}] }}", kind.name()), true),
        OsRequirement::Proc { kind } => (format!("proc: {{ \"{}\": [{}] }}", kind.target().name(), kind.name()), true),
        OsRequirement::Sched { kind } => (format!("sched: {{ \"{}\": [{}] }}", kind.target().name(), kind.name()), true),
        OsRequirement::Clock { kind } => (format!("clock: {{ \"{}\": [{}] }}", kind.target().name(), kind.name()), true),
        OsRequirement::Mem { kind: MemKind::Atomic, .. } => ("mem: { \"shared:<maxBytes>\": [atomic] }".to_string(), true),
        OsRequirement::Mem { kind, capacity } => (
            match capacity {
                Some(n) => format!("mem: {{ \"arena:{n}\": [{}] }}", kind.name()),
                None => format!("mem: {{ \"arena:<maxBytes>\": [{}] }}", kind.name()),
            },
            true,
        ),
        OsRequirement::Kv { store, mode } => {
            (format!("kv: {{ {store:?}: [{}] }}", mode.name()), true)
        }
    }
}

fn dev_resource_label(resource: &DevResource) -> String {
    match resource {
        DevResource::Mmio {
            base,
            offset,
            width,
        } => format!("mmio {base:#x}+{offset:#x} ({width} bytes)"),
        DevResource::Irq { line } => format!("irq {line}"),
    }
}

fn dev_grant_target(resource: &DevResource) -> String {
    match resource {
        DevResource::Mmio {
            base,
            offset,
            width,
        } => format!("mmio:{base:#x}+{:#x}", offset + width),
        DevResource::Irq { line } => format!("irq:{line}"),
    }
}

/// The guest grants a `program/open` or `program/dispatch` whose options are written literally needs, each with the call
/// that needs it. A call whose options are computed is left out: what it needs is not decidable here.
fn guest_needs(expr: &SExpression, out: &mut Vec<(&'static str, OsRequirement)>) {
    let SExpression::Array(items) = expr else {
        if let SExpression::Object(fields) = expr {
            fields.iter().for_each(|(_, value)| guest_needs(value, out));
        }
        return;
    };
    let kernel = |kind| OsRequirement::Kernel { kind, operator: None };
    let literal = |at: usize| match items.get(at) {
        Some(SExpression::Object(fields)) => Some(fields),
        _ => None,
    };
    match items.first() {
        Some(SExpression::String(head)) if matches!(grant_head(head), GrantHead::ProgramOpen) => {
            if let Some(options) = literal(2) {
                let held = |key: &str| options.get(key).is_some();
                if ["grants", "arenas", "declared", "program", "env"].iter().any(|key| held(key)) {
                    out.push(("program/open", kernel(KernelKind::Spawn)));
                }
                if held("declared") {
                    out.push(("program/open", kernel(KernelKind::Declared)));
                }
                if held("program") {
                    out.push(("program/open", kernel(KernelKind::Program)));
                }
            }
        }
        Some(SExpression::String(head)) if matches!(grant_head(head), GrantHead::ProgramDispatch) => {
            if literal(3).is_some_and(|options| options.get("guest").is_some()) {
                out.push(("program/dispatch", kernel(KernelKind::Spawn)));
            }
        }
        _ => {}
    }
    items.iter().for_each(|item| guest_needs(item, out));
}

/// A guest opened `declared: true` under a `kernel: { guest: [declared] }` grant may declare any `fs`, `env` or `net`
/// entry its opener holds (the host narrows the guest's declared grants to the opener's), so each such entry is used.
fn declared_ceiling_uses(atom: &OsGrants) -> bool {
    !(atom.fs.is_empty()
        && atom.exec.is_empty()
        && atom.env.is_empty()
        && atom.net.is_empty()
        && atom.mem.is_empty()
        && atom.anchored.fs.is_empty()
        && atom.anchored.exec.is_empty()
        && atom.anchored.net.is_empty())
}

fn opens_declared_guest(expr: &SExpression) -> bool {
    match expr {
        SExpression::Array(items) => {
            let declared = items.first().and_then(SExpression::as_str).is_some_and(|head| matches!(grant_head(head), GrantHead::ProgramOpen))
                && match items.get(2) {
                    Some(SExpression::Object(options)) => options.get("declared").is_some(),
                    None => false,
                    Some(_) => true,
                };
            declared || items.iter().any(opens_declared_guest)
        }
        SExpression::Object(fields) => fields.iter().any(|(_, value)| opens_declared_guest(value)),
        _ => false,
    }
}

fn used_by_any(atom: &OsGrants, needs: &[OsRequirement], declared_guest: bool) -> bool {
    (declared_guest && declared_ceiling_uses(atom)) || needs.iter().any(|need| {
        atom.allows(need)
            || matches!(need, OsRequirement::Mem { kind: MemKind::Create, capacity: None } if atom.mem_may_create())
            || matches!(need, OsRequirement::FsTree { root, mode } if atom.fs_tree_reachable(std::path::Path::new(root), *mode))
            || matches!(need, OsRequirement::NetPattern { port, kinds } if atom.net_port_reachable(*port, kinds))
    })
}

/// What a call that is not an `os/` call uses of the grants: a pure read whose operator-table entry carries a `grant` (`sched/queues`, `proc/table`), a guest it opens, reads or dispatches into
/// (`kernel: { guest: [...] }`) and a credential it names (the `env` grant of the same name), literally or through the
/// knob the composing call site sets.
fn program_uses(expr: &SExpression, config: &IndexMap<String, ConfigField>, out: &mut Vec<OsRequirement>) {
    match expr {
        SExpression::Array(items) => {
            if let Some(SExpression::String(head)) = items.first() {
                let kernel = |kind| OsRequirement::Kernel { kind, operator: None };
                let option = |at: usize, key: &str| matches!(items.get(at), Some(SExpression::Object(fields)) if fields.get(key).is_some());
                match grant_head(head) {
                    GrantHead::ProgramOpen => {
                        let opaque = !matches!(items.get(2), None | Some(SExpression::Object(_)));
                        let held = |key: &str| opaque || option(2, key);
                        if ["grants", "arenas", "declared", "program", "env"].iter().any(|key| held(key)) {
                            out.push(kernel(KernelKind::Spawn));
                        }
                        if held("declared") {
                            out.push(kernel(KernelKind::Declared));
                        }
                        if held("program") {
                            out.push(kernel(KernelKind::Program));
                        }
                        if let Some(SExpression::Object(options)) = items.get(2) {
                            if let Some(grants) = options.get("grants") {
                                forwarded_env_uses(grants, config, out);
                            }
                        }
                    }
                    GrantHead::ProgramDispatch if option(3, "guest") || !matches!(items.get(3), None | Some(SExpression::Object(_))) => {
                        out.push(kernel(KernelKind::Spawn));
                    }
                    GrantHead::ProgramInputs => {
                        out.push(kernel(KernelKind::Spawn));
                        out.push(kernel(KernelKind::Declared));
                    }
                    GrantHead::HmacSha if items.get(2).and_then(SExpression::as_str) == Some("credential") => {
                        if let Some(name) = items.get(3) {
                            credential_uses(name, config, out);
                        }
                    }
                    GrantHead::Os(_) => {}
                    _ => {
                        if let Some(grant) = registry_grant(head) {
                            for need in grant {
                                out.extend(super::requirements::need_of(need, &items[1..], &|_| false).unwrap_or_default());
                            }
                        }
                    }
                }
            }
            items.iter().for_each(|item| program_uses(item, config, out));
        }
        SExpression::Object(fields) => {
            for (key, value) in fields.iter() {
                match key.as_str() {
                    _ if !grant_trigger_key(key) => program_uses(value, config, out),
                    "credential" => credential_uses(value, config, out),
                    "anchor" => match value {
                        SExpression::Object(anchor) => match anchor.get("env") {
                            Some(SExpression::String(name)) if !name.starts_with('@') => out.push(OsRequirement::Env { name: name.to_string() }),
                            Some(name) => credential_uses(name, config, out),
                            None => program_uses(value, config, out),
                        },
                        _ => program_uses(value, config, out),
                    },
                    _ => program_uses(value, config, out),
                }
            }
        }
        _ => {}
    }
}

/// The `env` grant a credential operand names: the literal, or each value the knob it reads is set to.
fn credential_uses(name: &SExpression, config: &IndexMap<String, ConfigField>, out: &mut Vec<OsRequirement>) {
    match name {
        SExpression::String(literal) if !literal.starts_with('@') => out.push(OsRequirement::Env { name: literal.to_string() }),
        _ => {
            for value in config_values(name, config).unwrap_or_default() {
                if let SExpression::String(resolved) = value {
                    if !resolved.is_empty() {
                        out.push(OsRequirement::Env { name: resolved.to_string() });
                    }
                }
            }
        }
    }
}

/// The `env` grants a guest is opened with: the opener uses each name it forwards, written in place or read from a knob.
fn forwarded_env_uses(grants: &SExpression, config: &IndexMap<String, ConfigField>, out: &mut Vec<OsRequirement>) {
    let resolved = |expr: &SExpression| match expr {
        SExpression::Object(_) => vec![expr.clone()],
        SExpression::Array(_) if expr.operator() == Some("list") => vec![expr.clone()],
        _ => config_values(expr, config).unwrap_or_default(),
    };
    for granted in resolved(grants) {
        let SExpression::Object(fields) = granted else { continue };
        let Some(env) = fields.get("env") else { continue };
        for names in resolved(env) {
            let SExpression::Array(items) = names else { continue };
            let listed = match items.first().and_then(SExpression::as_str) {
                Some("list") => &items[1..],
                _ => &items[..],
            };
            for name in listed {
                if let SExpression::String(name) = name {
                    if !name.is_empty() && !name.starts_with('@') {
                        out.push(OsRequirement::Env { name: name.to_string() });
                    }
                }
            }
        }
    }
}

fn missing(
    orbital: &str,
    op: OsOp,
    need: &OsRequirement,
    site: &str,
    via: Option<OsGrantVia>,
) -> OsGrantFinding {
    missing_call(orbital, op.name(), need, site, via)
}

fn missing_call(
    orbital: &str,
    call: &str,
    need: &OsRequirement,
    site: &str,
    via: Option<OsGrantVia>,
) -> OsGrantFinding {
    let (grant, app) = grant_entry(need);
    OsGrantFinding {
        code: OsGrantFindingCode::Missing,
        orbital: Some(orbital.to_string()),
        call: Some(call.to_string()),
        entry: Some(describe(need)),
        site: site.to_string(),
        grant: Some(grant),
        app: Some(app),
        argument: None,
        via,
        bounded: Some(!matches!(need, OsRequirement::NetPattern { .. })),
    }
}

fn not_static(
    orbital: &str,
    op: OsOp,
    argument: usize,
    site: &str,
    via: Option<OsGrantVia>,
) -> OsGrantFinding {
    OsGrantFinding {
        code: OsGrantFindingCode::TargetNotStatic,
        orbital: Some(orbital.to_string()),
        call: Some(op.name().to_string()),
        entry: None,
        site: site.to_string(),
        grant: None,
        app: None,
        argument: Some(argument),
        via,
        bounded: None,
    }
}

fn unused(site: String, label: &str, orbital: Option<&str>) -> OsGrantFinding {
    OsGrantFinding {
        code: OsGrantFindingCode::Unused,
        orbital: orbital.map(str::to_string),
        call: None,
        entry: Some(label.to_string()),
        site,
        grant: None,
        app: None,
        argument: None,
        via: None,
        bounded: None,
    }
}

fn check_entries(
    grants: &OsGrants,
    at: &str,
    orbital: Option<&str>,
    out: &mut Vec<OsGrantFinding>,
) {
    for problem in grants.entry_problems() {
        out.push(OsGrantFinding {
            code: OsGrantFindingCode::EntryInvalid,
            orbital: orbital.map(str::to_string),
            call: None,
            entry: Some(problem.message),
            site: format!("{at}.{}", problem.path),
            grant: None,
            app: None,
            argument: None,
            via: None,
            bounded: None,
        });
    }
}

/// A `gpu/shader-create` WGSL source naga refuses.
#[cfg(feature = "wgsl")]
fn shader_invalid(orbital: &str, source: &str, site: &str) -> Option<OsGrantFinding> {
    let message = crate::gpu_wgsl::check_wgsl(source).err()?;
    Some(OsGrantFinding {
        code: OsGrantFindingCode::ShaderInvalid,
        orbital: Some(orbital.to_string()),
        call: Some(OsOp::GpuShaderCreate.name().to_string()),
        entry: Some(message),
        site: site.to_string(),
        grant: None,
        app: None,
        argument: Some(2),
        via: None,
        bounded: None,
    })
}

/// The WGSL argument of a `gpu/shader-create` when it is written as a literal; the as-written pass checks it.
#[cfg(feature = "wgsl")]
fn literal_wgsl(op: OsOp, positional: &[SExpression]) -> Option<&str> {
    match (op, positional.get(1)?) {
        (OsOp::GpuShaderCreate, SExpression::String(source)) if !source.starts_with('@') => Some(source),
        _ => None,
    }
}

/// The findings of the program as written: an `os/` call not covered by the grants of its orbital, a computed
/// target, a malformed entry, an entry no call uses.
fn written(schema: &OrbitalSchema) -> Result<Vec<OsGrantFinding>, crate::language_data::LanguageDataError> {
    let mut out = Vec::new();
    if let Some(app) = &schema.os_grants {
        check_entries(app, "osGrants", None, &mut out);
    }
    for (i, orbital) in schema.orbitals.iter().enumerate() {
        let at = format!("orbitals[{i} ({})]", orbital.name);
        if let Some(own) = &orbital.os_grants {
            check_entries(
                own,
                &format!("{at}.osGrants"),
                Some(&orbital.name),
                &mut out,
            );
        }
        let grants = schema.orbital_os_grants(orbital);
        let linked: Vec<(usize, Arc<TraitDefinition>)> =
            orbital.traits.iter().enumerate().filter_map(|(j, reference)| reference.linked().map(|td| (j, td))).collect();
        let mut raised_cache = Raised::new();
        for (j, trait_def) in &linked {
            let trait_ref = &orbital.traits[*j];
            let path = trait_path(i, &orbital.name, *j, trait_ref);
            for (effect, site) in reachable_effect_sites(&linked, trait_def, &path, &mut raised_cache) {
                each_os_call(effect, &mut |op, args| {
                    let (positional, _) = split_envelope(op, args)?;
                    #[cfg(feature = "wgsl")]
                    if let Some(source) = literal_wgsl(op, positional) {
                        out.extend(shader_invalid(&orbital.name, source, &site));
                    }
                    match os_requirements_deferring(op, positional, &knob_fed) {
                        Err(arg) => out.push(not_static(&orbital.name, op, arg + 1, &site, None)),
                        Ok(found) => {
                            for need in found {
                                for need in literal_suffix_needs(positional, need) {
                                    if !grants.allows(&need) {
                                        out.push(missing(&orbital.name, op, &need, &site, None));
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                })?;
            }
        }
    }
    Ok(out)
}

/// An unanchored `str/concat` target `<dir/> <dynamic...> <suffix>` whose literal suffix holds no `/` needs
/// `<dir/>**/*<suffix>` (and `<dir/>*<suffix>` for the zero-directory case), not the whole tree under `<dir/>`.
fn literal_suffix_needs(positional: &[SExpression], need: OsRequirement) -> Vec<OsRequirement> {
    let OsRequirement::FsTree { root, mode } = &need else {
        return vec![need];
    };
    for arg in positional {
        let SExpression::Array(arr) = arg else {
            continue;
        };
        let Some(prefix) = concat_static_prefix(arg, &knob_fed) else {
            continue;
        };
        let written: String = prefix.iter().filter_map(SExpression::as_str).collect();
        let pieces = &arr[1..];
        let literal = |piece: &SExpression| matches!(piece, SExpression::String(s) if !s.starts_with('@'));
        if written != *root || pieces.iter().all(literal) {
            continue;
        }
        let mut tail: Vec<&str> = pieces
            .iter()
            .rev()
            .take_while(|piece| literal(piece))
            .filter_map(|piece| piece.as_str())
            .collect();
        tail.reverse();
        let suffix: String = tail.concat();
        if suffix.is_empty() || suffix.contains('/') {
            continue;
        }
        return vec![
            OsRequirement::Fs { path: format!("{root}**/*{suffix}"), mode: *mode },
            OsRequirement::Fs { path: format!("{root}*{suffix}"), mode: *mode },
        ];
    }
    vec![need]
}

/// The values a config-fed `os/` target can take in the finished program, read from the trait's composed knob
/// defaults. `@config.k.p` reads a knob and a path into it; `array/nth` with a literal index takes that element and
/// with any other index every element; `object/get` with a literal key takes that field of each object. `None` for
/// anything else; a knob with no value yields no candidate.
pub(super) fn config_values(
    expr: &SExpression,
    config: &IndexMap<String, ConfigField>,
) -> Option<Vec<SExpression>> {
    if let Some(literal) = expr.declared_knob_literal() {
        return Some(vec![literal.clone()]);
    }
    if let SExpression::Array(arr) = expr {
        if expr.is_call() {
            return match arr.first().and_then(SExpression::as_str)? {
                "array/nth" | "nth" => {
                    let mut found = Vec::new();
                    for source in config_values(arr.get(1)?, config)? {
                        let SExpression::Array(items) = source else {
                            return None;
                        };
                        let items = match items.first().and_then(SExpression::as_str) {
                            Some("list") => items[1..].to_vec().into(),
                            _ => items,
                        };
                        match arr.get(2) {
                            Some(SExpression::Number(at)) if *at >= 0.0 && at.fract() == 0.0 => {
                                found.extend(items.get(*at as usize).cloned());
                            }
                            _ => found.extend(items),
                        }
                    }
                    Some(found)
                }
                "object/merge" => {
                    let overlays = arr
                        .get(2..)?
                        .iter()
                        .map(|overlay| match overlay {
                            SExpression::Object(fields) => Some(fields),
                            _ => None,
                        })
                        .collect::<Option<Vec<_>>>()?;
                    let mut found = Vec::new();
                    for source in config_values(arr.get(1)?, config)? {
                        let SExpression::Object(mut fields) = source else {
                            return None;
                        };
                        for overlay in &overlays {
                            for (key, value) in overlay.iter() {
                                fields.insert(key.clone(), value.clone());
                            }
                        }
                        found.push(SExpression::Object(fields));
                    }
                    Some(found)
                }
                "object/get" => {
                    let key = arr.get(2)?.as_str()?;
                    let mut found = Vec::new();
                    for source in config_values(arr.get(1)?, config)? {
                        let SExpression::Object(fields) = source else {
                            return None;
                        };
                        found.extend(fields.get(key).cloned());
                    }
                    Some(found)
                }
                _ => None,
            };
        }
    }
    let path = expr.binding_path()?;
    let mut parts = path.split('.');
    if parts.next() != Some("config") {
        return None;
    }
    let Some(mut value) = config.get(parts.next()?)?.default.clone() else {
        return Some(Vec::new());
    };
    for part in parts {
        let SExpression::Object(fields) = value else {
            return None;
        };
        value = fields.get(part)?.clone();
    }
    Some(vec![value])
}

/// The directory prefixes a `str/concat` file target can take in the finished program: its static prefix with
/// every config piece replaced by each string the knob can hold, as a `str/concat` of literals.
fn concat_roots(
    expr: &SExpression,
    config: &IndexMap<String, ConfigField>,
) -> Option<Vec<SExpression>> {
    let mut roots: Vec<Vec<SExpression>> = vec![vec![SExpression::string("str/concat")]];
    for piece in concat_static_prefix(expr, &config_rooted)? {
        let options = if config_rooted(piece) {
            config_values(piece, config)?
        } else {
            vec![piece.clone()]
        };
        let mut next = Vec::new();
        for root in &roots {
            for option in &options {
                match option {
                    SExpression::String(text) if !text.starts_with('@') => {
                        let mut grown = root.clone();
                        grown.push(option.clone());
                        next.push(grown);
                    }
                    _ => return None,
                }
            }
        }
        roots = next;
    }
    Some(roots.into_iter().map(SExpression::array).collect())
}

/// The positional index and list of each `array/map` in a `spawn` options object's `env` that maps every element `n` to
/// `[n null]` (as `object/fromEntries` turns into variables the child inherits from the host): the names it inherits
/// are the list's elements, known only when the list is a literal or a knob the composer sets.
fn env_inherit_lists<'a>(op: OsOp, positional: &'a [SExpression]) -> Vec<(usize, &'a SExpression)> {
    fn collect<'a>(expr: &'a SExpression, at: usize, out: &mut Vec<(usize, &'a SExpression)>) {
        let SExpression::Array(items) = expr else {
            return;
        };
        if items.len() == 3 && items[0].as_str() == Some("array/map") && inherits_each(&items[2]) {
            out.push((at, &items[1]));
            return;
        }
        items.iter().for_each(|item| collect(item, at, out));
    }
    let Ok(table) = super::try_os_grant_needs(op) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for need in table {
        if let super::OsGrantNeed::Exec { options, .. } = need {
            if let Some(SExpression::Object(fields)) = positional.get(*options) {
                fields.get("env").iter().for_each(|env| collect(env, *options, &mut found));
            }
        }
    }
    found
}

/// A lambda `(fn n [n null])`.
fn inherits_each(lambda: &SExpression) -> bool {
    let Some([SExpression::String(head), params, body]) = lambda.as_array().map(|a| a.as_slice()) else {
        return false;
    };
    let param = match params {
        SExpression::String(name) => name.as_str(),
        SExpression::Array(names) => match names.as_slice() {
            [SExpression::String(name)] => name.as_str(),
            _ => return false,
        },
        _ => return false,
    };
    let Some(entry) = body.as_array().map(|a| a.as_slice()) else {
        return false;
    };
    let entry = match entry.first().and_then(SExpression::as_str) {
        Some("list") => &entry[1..],
        _ => entry,
    };
    head == "fn" && matches!(entry, [SExpression::String(name), SExpression::Null] if name.strip_prefix('@') == Some(param))
}

/// The strings of a literal list (`["list", "A", "B"]` or `["A", "B"]`); `None` when it holds anything else.
fn list_of_names(list: &SExpression) -> Option<Vec<String>> {
    let items = list.as_array()?.as_slice();
    let items = match items.first().and_then(SExpression::as_str) {
        Some("list") => &items[1..],
        _ => items,
    };
    items.iter().map(|item| item.as_str().map(str::to_string)).collect()
}

/// Where the findings of a needs pass go: `None` when the caller reads only the needs, so no finding is built.
struct FindingSink<'a>(Option<&'a mut Vec<OsGrantFinding>>);

impl FindingSink<'_> {
    fn push_with(&mut self, build: impl FnOnce() -> OsGrantFinding) {
        if let Some(out) = self.0.as_deref_mut() {
            out.push(build());
        }
    }

    fn push_new_with(&mut self, build: impl FnOnce() -> OsGrantFinding) {
        if let Some(out) = self.0.as_deref_mut() {
            let finding = build();
            if !out.contains(&finding) {
                out.push(finding);
            }
        }
    }

    fn extend_with<I: IntoIterator<Item = OsGrantFinding>>(&mut self, build: impl FnOnce() -> I) {
        if let Some(out) = self.0.as_deref_mut() {
            out.extend(build());
        }
    }
}

/// The needs of one trait's `sites` against `grants`, with the findings a config-fed target or a missing guest grant
/// raises; shared by the finished-program pass and the stamp of the sites a knob-gated guard hides.
fn trait_needs(
    orbital_name: &str,
    grants: &OsGrants,
    trait_def: &TraitDefinition,
    sites: Vec<(&SExpression, String)>,
    needs: &mut Vec<OsRequirement>,
    declared_guest: &mut bool,
    mut out: FindingSink<'_>,
) -> Result<(), crate::language_data::LanguageDataError> {
    let config = trait_def.config.clone().unwrap_or_default();
    for (effect, site) in sites {
        program_uses(effect, &config, needs);
        *declared_guest |= opens_declared_guest(effect);
        let mut guest = Vec::new();
        guest_needs(effect, &mut guest);
        for (call, need) in guest {
            if !grants.allows(&need) {
                out.push_new_with(|| missing_call(orbital_name, call, &need, &site, None));
            }
        }
        each_os_call(effect, &mut |op, args| {
            let (positional, _) = split_envelope(op, args)?;
            let as_written = os_requirements_deferring(op, positional, &knob_fed)
                .unwrap_or_default();
            needs.extend(as_written.iter().cloned());
            needs.extend(os_possible_uses(op, positional));
            needs.extend(deferred_reach(op, positional));
    for (at, list) in env_inherit_lists(op, positional) {
        let names = if knob_fed(list) {
            config_values(list, &config).filter(|values| !values.is_empty()).and_then(|values| values.iter().map(list_of_names).collect::<Option<Vec<_>>>())
        } else {
            list_of_names(list).map(|names| vec![names])
        };
        let Some(names) = names else {
            if knob_fed(list) {
                out.push_with(|| not_static(orbital_name, op, at + 1, &site, Some(OsGrantVia::ConfigUnresolvable)));
            }
            continue;
        };
        for name in names.into_iter().flatten() {
            let need = OsRequirement::inherited_env(&name);
            needs.push(need.clone());
            if !grants.allows(&need) {
                out.push_new_with(|| missing(orbital_name, op, &need, &site, Some(OsGrantVia::Config)));
            }
        }
    }
            #[cfg(feature = "wgsl")]
            if op == OsOp::GpuShaderCreate && literal_wgsl(op, positional).is_none() {
                for value in positional.get(1).and_then(|arg| config_values(arg, &config)).unwrap_or_default() {
                    if let SExpression::String(source) = value {
                        out.extend_with(|| shader_invalid(orbital_name, &source, &site));
                    }
                }
            }
            for (at, arg) in positional.iter().enumerate() {
                for (key, anchored) in anchored_slots(arg) {
                    let Some(path) = deferred_anchored_path(anchored) else {
                        continue;
                    };
                    let SExpression::Object(anchored_fields) = anchored else {
                        continue;
                    };
                    let Some(values) = anchored_path_values(path, &config) else {
                        out.push_with(|| not_static(
                            orbital_name,
                            op,
                            at + 1,
                            &site,
                            Some(OsGrantVia::ConfigUnresolvable),
                        ));
                        continue;
                    };
                    for value in values {
                        let mut fields = anchored_fields.clone();
                        fields.insert("path".to_string().into(), value);
                        let mut substituted = positional.to_vec();
                        substituted[at] = match (key, arg) {
                            (Some(key), SExpression::Object(options)) => {
                                let mut options = options.clone();
                                options.insert(key.to_string().into(), SExpression::Object(fields));
                                SExpression::Object(options)
                            }
                            _ => SExpression::Object(fields),
                        };
                        let Ok(found) =
                            os_requirements_deferring(op, &substituted, &knob_fed)
                        else {
                            continue;
                        };
                        needs.extend(found.iter().cloned());
                        needs.extend(os_possible_uses(op, &substituted));
                        for need in found.into_iter().filter(|need| !as_written.contains(need))
                        {
                            if !grants.allows(&need) {
                                out.push_with(|| missing(
                                    orbital_name,
                                    op,
                                    &need,
                                    &site,
                                    Some(OsGrantVia::Config),
                                ));
                            }
                        }
                    }
                }
            }
            for (at, arg) in positional.iter().enumerate().filter(|(_, a)| {
                knob_fed(a)
                    || concat_static_prefix(a, &config_rooted)
                        .is_some_and(|prefix| prefix.iter().any(config_rooted))
            }) {
                let concat = concat_static_prefix(arg, &config_rooted).is_some();
                let resolved = if concat {
                    concat_roots(arg, &config)
                } else {
                    config_values(arg, &config)
                };
                let Some(values) = resolved else {
                    out.push_with(|| not_static(
                        orbital_name,
                        op,
                        at + 1,
                        &site,
                        Some(OsGrantVia::ConfigUnresolvable),
                    ));
                    continue;
                };
                let later: Vec<(usize, Vec<SExpression>)> = positional
                    .iter()
                    .enumerate()
                    .skip(at + 1)
                    .filter(|(_, a)| knob_fed(a))
                    .filter_map(|(i, a)| Some((i, config_values(a, &config)?)))
                    .collect();
                let mut combos: Vec<Vec<SExpression>> = values.into_iter().map(|v| vec![v]).collect();
                for (_, options) in &later {
                    combos = combos
                        .into_iter()
                        .flat_map(|prefix| {
                            options.iter().map(move |o| {
                                let mut next = prefix.clone();
                                next.push(o.clone());
                                next
                            })
                        })
                        .collect();
                }
                for combo in combos {
                    let mut substituted = positional.to_vec();
                    substituted[at] = combo[0].clone();
                    for ((i, _), value) in later.iter().zip(&combo[1..]) {
                        substituted[*i] = value.clone();
                    }
                    let found =
                        match os_requirements_deferring(op, &substituted, &knob_fed) {
                            Ok(found) if !(concat && found.is_empty()) => found,
                            Err(_) if !concat => continue,
                            _ => {
                                out.push_with(|| not_static(
                                    orbital_name,
                                    op,
                                    at + 1,
                                    &site,
                                    Some(OsGrantVia::ComputedPath),
                                ));
                                break;
                            }
                        };
                    needs.extend(found.iter().cloned());
                    needs.extend(os_possible_uses(op, &substituted));
                    for need in found.into_iter().filter(|need| !as_written.contains(need))
                    {
                        if !grants.allows(&need) {
                            out.push_new_with(|| missing(orbital_name, op, &need, &site, Some(OsGrantVia::Config)));
                        }
                    }
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// What the `os/` calls of the transitions at `guarded` need (the result of [`crate::schema::config_use::KnobUses::guarded_transitions`] read before
/// the fold, `trait_def` read after it so the targets are literals). The inline phase stamps it on the orbital's grants
/// (`OsGrants::config_gated`) so the unused-entry check counts the entries that cover it as used.
pub fn config_gated_uses(trait_def: &TraitDefinition, guarded: &[usize], knobs: &[String]) -> Result<Vec<super::ConfigGatedUse>, crate::language_data::LanguageDataError> {
    // The chain a gated transition starts (the events its effects raise, and theirs) is gated by the same knob.
    let transitions = &trait_def.state_machine.transitions;
    let mut chain: BTreeSet<usize> = guarded.iter().copied().filter(|i| *i < transitions.len()).collect();
    loop {
        let mut raised = BTreeSet::new();
        chain.iter().for_each(|i| transitions[*i].effects.iter().flatten().for_each(|effect| mentions(effect, &mut raised)));
        let before = chain.len();
        chain.extend(transitions.iter().enumerate().filter(|(_, t)| raised.contains(t.event.as_str())).map(|(i, _)| i));
        if chain.len() == before {
            break;
        }
    }
    let sites: Vec<(&SExpression, String)> = chain
        .iter()
        .filter_map(|i| trait_def.state_machine.transitions.get(*i).map(|transition| (*i, transition)))
        .flat_map(|(i, transition)| {
            transition
                .effects
                .iter()
                .flatten()
                .enumerate()
                .map(move |(j, effect)| (effect, format!("stateMachine.transitions[{i}].effects[{j}]")))
        })
        .collect();
    let (mut needs, mut declared_guest) = (Vec::new(), false);
    trait_needs("", &OsGrants::default(), trait_def, sites, &mut needs, &mut declared_guest, FindingSink(None))?;
    let mut unique: Vec<OsRequirement> = Vec::new();
    for need in needs {
        if !unique.contains(&need) {
            unique.push(need);
        }
    }
    Ok(unique.into_iter().map(|need| super::ConfigGatedUse { need, knobs: knobs.to_vec() }).collect())
}

/// What each orbital of the finished program needs from its grants, per orbital, and whether it opens a declared guest.
struct Needs {
    by_orbital: Vec<Vec<OsRequirement>>,
    declared: Vec<bool>,
}

#[cfg(test)]
thread_local! {
    pub(super) static NEEDS_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    pub(super) static TRAIT_BODIES_ANALYSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether `expr` holds a call or key the grant analysis reads: an `os/` operator, a guest-opening or credential
/// call (`program_uses`, `guest_needs`), an operator whose table entry carries a `grant`, or a `credential`/`anchor` key.
fn grant_relevant(expr: &SExpression) -> bool {
    match expr {
        SExpression::Array(items) => {
            let head = matches!(items.first(), Some(SExpression::String(head)) if !matches!(grant_head(head), GrantHead::Plain));
            head || items.iter().any(grant_relevant)
        }
        SExpression::Object(fields) => fields.iter().any(|(key, value)| grant_trigger_key(key) || grant_relevant(value)),
        _ => false,
    }
}

fn body_grant_relevant(trait_def: &TraitDefinition) -> bool {
    trait_def.state_machine.transitions.iter().flat_map(|transition| transition.effects.iter().flatten()).any(grant_relevant)
        || trait_def.ticks.iter().flatten().flat_map(|tick| tick.effects.iter()).any(grant_relevant)
}

fn needs(schema: &OrbitalSchema, mut out: FindingSink<'_>) -> Result<Needs, crate::language_data::LanguageDataError> {
    #[cfg(test)]
    NEEDS_RUNS.with(|runs| runs.set(runs.get() + 1));
    let mut needs_by_orbital: Vec<Vec<OsRequirement>> = Vec::new();
    let mut declared_by_orbital: Vec<bool> = Vec::new();
    let mut relevant: BTreeMap<*const TraitDefinition, (Arc<TraitDefinition>, bool)> = BTreeMap::new();
    for (i, orbital) in schema.orbitals.iter().enumerate() {
        let grants = schema.orbital_os_grants(orbital);
        let mut needs: Vec<OsRequirement> = Vec::new();
        let mut declared_guest = false;
        let linked: Vec<(usize, Arc<TraitDefinition>)> =
            orbital.traits.iter().enumerate().filter_map(|(j, reference)| reference.linked().map(|td| (j, td))).collect();
        let mut raised_cache = Raised::new();
        for (j, trait_def) in &linked {
            let trait_ref = &orbital.traits[*j];
            let path = trait_path(i, &orbital.name, *j, trait_ref);
            let config = trait_def.config.clone().unwrap_or_default();
            for knob in config.values() {
                knob.default.iter().for_each(|default| program_uses(default, &config, &mut needs));
                if let Some(name) = knob.default.as_ref().and_then(super::is_env_value) {
                    needs.push(OsRequirement::Env { name: name.to_string() });
                }
            }
            let (_, is_relevant) = relevant
                .entry(Arc::as_ptr(trait_def))
                .or_insert_with(|| (Arc::clone(trait_def), body_grant_relevant(trait_def)));
            if !*is_relevant {
                continue;
            }
            #[cfg(test)]
            TRAIT_BODIES_ANALYSED.with(|runs| runs.set(runs.get() + 1));
            trait_needs(&orbital.name, &grants, trait_def, reachable_effect_sites(&linked, trait_def, &path, &mut raised_cache), &mut needs, &mut declared_guest, FindingSink(out.0.as_deref_mut()))?;
        }
        needs.extend(grants.config_gated.iter().map(|gated| gated.need.clone()));
        needs_by_orbital.push(needs);
        declared_by_orbital.push(declared_guest);
    }
    Ok(Needs { by_orbital: needs_by_orbital, declared: declared_by_orbital })
}

/// The findings of the finished program: a config-fed `os/` target is a literal once the program is composed, so
/// every value it can take is checked against the orbital's grants like a written one; one the pass cannot resolve
/// is not static.
fn finished(schema: &OrbitalSchema) -> Result<Vec<OsGrantFinding>, crate::language_data::LanguageDataError> {
    let mut out = Vec::new();
    let found = needs(schema, FindingSink(Some(&mut out)))?;
    for (i, orbital) in schema.orbitals.iter().enumerate() {
        if let Some(own) = &orbital.os_grants {
            for atom in own.atoms() {
                if !used_by_any(&atom.grants, &found.by_orbital[i], found.declared[i]) {
                    out.push(unused(
                        format!("orbitals[{i} ({})].osGrants.{}", orbital.name, atom.path),
                        &atom.label,
                        Some(&orbital.name),
                    ));
                }
            }
        }
    }
    if let Some(app) = &schema.os_grants {
        let all: Vec<OsRequirement> = found.by_orbital.iter().flatten().cloned().collect();
        let any_declared = found.declared.iter().any(|d| *d);
        for atom in app.atoms() {
            if !used_by_any(&atom.grants, &all, any_declared) {
                out.push(unused(format!("osGrants.{}", atom.path), &atom.label, None));
            }
        }
    }
    Ok(out)
}

/// Drops from each orbital the grants composition copied onto it that no `os/` call of that orbital uses (EXEC-GRANTS-2:
/// a grant lands only on the orbital whose calls need it). `authored` holds, per orbital name, the grants the program
/// itself wrote on that orbital: those stay (an unused one is still reported by the final pass). The use is the
/// final pass's own: the same per-orbital needs that `ORB_OS_GRANT_UNUSED` reads.
pub fn prune_composed_unused_grants(schema: &mut OrbitalSchema, authored: &IndexMap<String, OsGrants>) -> Result<(), crate::language_data::LanguageDataError> {
    if schema.orbitals.iter().all(|orbital| orbital.os_grants.is_none()) {
        return Ok(());
    }
    let found = needs(schema, FindingSink(None))?;
    for ((orbital, needs), declared) in schema.orbitals.iter_mut().zip(found.by_orbital).zip(found.declared) {
        let Some(own) = orbital.os_grants.as_ref() else {
            continue;
        };
        let written = authored.get(&orbital.name).map(OsGrants::atoms).unwrap_or_default();
        let mut kept = OsGrants { config_gated: own.config_gated.clone(), ..OsGrants::default() };
        let mut dropped = false;
        for atom in own.atoms() {
            let stays = written.iter().any(|w| w.grants == atom.grants)
                || used_by_any(&atom.grants, &needs, declared);
            if stays {
                kept.union(&atom.grants);
            } else {
                dropped = true;
            }
        }
        if dropped {
            orbital.os_grants = (!kept.is_empty()).then_some(kept);
        }
    }
    Ok(())
}

/// The typed findings of one pass of the static `os/` grant check over a lowered program.
pub fn os_grant_findings(schema: &OrbitalSchema, pass: OsGrantPass) -> Result<Vec<OsGrantFinding>, crate::language_data::LanguageDataError> {
    match pass {
        OsGrantPass::Written => written(schema),
        #[cfg(feature = "wgsl")]
        OsGrantPass::Final => {
            let mut found = finished(schema)?;
            found.extend(config_env_os_findings(schema));
            found.extend(super::gpu_bindings::binding_mismatches(schema)?);
            Ok(found)
        }
        #[cfg(not(feature = "wgsl"))]
        OsGrantPass::Final => {
            let mut found = finished(schema)?;
            found.extend(config_env_os_findings(schema));
            Ok(found)
        }
    }
}

fn config_env_os_findings(schema: &OrbitalSchema) -> Vec<OsGrantFinding> {
    super::config_env_findings(schema)
        .into_iter()
        .map(|f| OsGrantFinding {
            code: OsGrantFindingCode::ConfigEnvUngranted,
            orbital: Some(f.orbital.clone()),
            call: None,
            entry: Some(format!("knob {} of trait {} reads env {}", f.knob, f.trait_name, f.variable)),
            site: format!("{}.{}.config.{}", f.orbital, f.trait_name, f.knob),
            grant: None,
            app: None,
            argument: None,
            via: None,
            bounded: None,
        })
        .collect()
}
