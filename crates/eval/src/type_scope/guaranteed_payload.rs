//! The payload fields every producer of an event guarantees.
//!
//! An event delivered only by effect-slot failures (`persist` / `fetch` `emit: { failure: E }`) carries the
//! fields that slot's contract marks required, however loosely the trait restates the event. The contract
//! (`emit_contract`) is the single source; this pass only intersects it over every producer in the program and
//! gives up on any event something outside the effect slots can deliver.

use std::collections::{BTreeSet, HashMap, HashSet};

type Fast<V> = orbital_core_base::collections::HashMap<String, V>;
type Fields = BTreeSet<String>;

use orbital_core_base::schema::{ListenSource, OrbitalSchema, SExpression, TraitReference};

use super::fired_events::collect_schema_fired_events;
use super::produced_shape::produced_failure_payload;

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    pub static RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Default)]
struct Producers {
    slot_fields: Fast<Option<Fields>>,
    unguaranteed: Fast<()>,
}

impl Producers {
    fn narrow(&mut self, event: &str, guaranteed: Fields) {
        self.slot_fields
            .entry(event.to_string())
            .and_modify(|held| {
                if let Some(held) = held {
                    held.retain(|f| guaranteed.contains(f));
                }
            })
            .or_insert(Some(guaranteed));
    }
}

/// Per event name: the payload fields every producer in the program sets. An event with no effect-slot producer,
/// or one anything else can deliver (a control, an orbital-level listen, a dispatch, a producer whose shape is
/// undecidable), is absent. An `external` emit only publishes the event; it is no producer. A field filled from a
/// guaranteed field (a route's mapping, an emit forwarding `@payload.x`) is guaranteed too, so the pass repeats
/// until nothing more is learned; each round only adds, so it ends.
pub fn guaranteed_payload_fields(
    schema: &OrbitalSchema,
) -> HashMap<String, HashSet<String>> {
    #[cfg(any(test, feature = "test-hooks"))]
    RUNS.with(|r| r.set(r.get() + 1));
    let linked = crate::link::linked_program(schema);
    let schema = &*linked;
    if schema
        .orbitals
        .iter()
        .flat_map(|o| o.traits.iter())
        .any(|t| !matches!(t, TraitReference::Inline(_)))
    {
        return HashMap::new();
    }
    // `Trait.EVENT` -> the payload fields that trait's emit declares required (enforced at each of its emit sites).
    let declared: Fast<Fields> = schema
        .orbitals
        .iter()
        .flat_map(|o| o.traits.iter())
        .filter_map(|t| match t {
            TraitReference::Inline(td) => Some(td),
            _ => None,
        })
        .flat_map(|td| {
            td.emits.iter().flatten().map(move |emit| {
                let required = emit
                    .payload_schema
                    .iter()
                    .flatten()
                    .filter(|f| f.required == Some(true))
                    .map(|f| f.name.clone())
                    .collect();
                (format!("{}.{}", td.name, emit.event), required)
            })
        })
        .collect();
    let controls = collect_schema_fired_events(schema);
    let mut known = Fast::<Fields>::default();
    loop {
        let next = one_round(schema, &known, &declared, &controls);
        if next == known {
            return next
                .into_iter()
                .map(|(event, fields)| (event, fields.into_iter().collect::<HashSet<String>>()))
                .collect();
        }
        known = next;
    }
}

struct Scope<'a> {
    event: Option<&'a str>,
    known: &'a Fast<Fields>,
}

impl Scope<'_> {
    /// A payload value certainly present: a set literal or call, or `@payload.<f>` of a field this scope's
    /// triggering event guarantees.
    fn sets(&self, value: &SExpression) -> bool {
        is_set_literal(value)
            || matches!(value, SExpression::String(s) if s.strip_prefix("@payload.").is_some_and(|field| {
                !field.contains('.') && self.event.and_then(|e| self.known.get(e)).is_some_and(|f| f.contains(field))
            }))
    }
}

fn one_round(
    schema: &OrbitalSchema,
    known: &Fast<Fields>,
    declared: &Fast<Fields>,
    controls: &super::fired_events::FiredEvents,
) -> Fast<Fields> {
    let mut producers = Producers::default();
    for orbital in &schema.orbitals {
        for listen in orbital.listens.iter().flatten() {
            producers.unguaranteed.insert(
                listen
                    .triggers
                    .as_ref()
                    .map_or_else(|| listen.event.to_string(), ToString::to_string),
                (),
            );
        }
        for trait_ref in &orbital.traits {
            let TraitReference::Inline(td) = trait_ref else {
                continue;
            };
            for listen in td.listens.iter().flatten() {
                let trigger = listen
                    .triggers
                    .as_ref()
                    .map_or_else(|| listen.event.to_string(), ToString::to_string);
                if trigger == listen.event && listen.payload_mapping.is_none() {
                    continue;
                }
                // A route delivers what its emitter declares; an emitter this program does not hold guarantees nothing.
                let emitter = match &listen.source {
                    Some(
                        ListenSource::Trait { trait_name, .. }
                        | ListenSource::Orbital { trait_name, .. },
                    ) => declared.get(&format!("{trait_name}.{}", listen.event)),
                    Some(ListenSource::Any) => None,
                    None => declared.get(listen.event.as_str()),
                };
                let Some(required) = emitter else {
                    producers.unguaranteed.insert(trigger, ());
                    continue;
                };
                match &listen.payload_mapping {
                    None => producers.narrow(&trigger, required.clone()),
                    Some(mapping) => {
                        let source = Fast::<Fields>::from_iter([(listen.event.to_string(), required.clone())]);
                        let scope = Scope {
                            event: Some(listen.event.as_str()),
                            known: &source,
                        };
                        let set = mapping
                            .iter()
                            .filter(|(_, v)| scope.sets(v))
                            .map(|(k, _)| k.as_str().to_string())
                            .collect();
                        producers.narrow(&trigger, set);
                    }
                }
            }
            for transition in &td.state_machine.transitions {
                let scope = Scope {
                    event: Some(transition.event.as_str()),
                    known,
                };
                transition
                    .effects
                    .iter()
                    .flatten()
                    .for_each(|e| walk(e, &mut producers, &scope));
            }
            let none = Scope { event: None, known };
            for tick in td.ticks.iter().flatten() {
                tick.effects
                    .iter()
                    .for_each(|e| walk(e, &mut producers, &none));
            }
            for field in td.config.iter().flat_map(|c| c.values()) {
                if let Some(default) = &field.default {
                    walk(default, &mut producers, &none);
                }
            }
        }
    }
    producers
        .slot_fields
        .into_iter()
        .filter(|(event, _)| {
            !producers.unguaranteed.contains_key(event)
                && !controls.by_control.iter().any(|(_, e)| e == event)
        })
        .filter_map(|(event, fields)| fields.filter(|f| !f.is_empty()).map(|f| (event, f)))
        .collect()
}

fn walk(expr: &SExpression, producers: &mut Producers, scope: &Scope<'_>) {
    match expr {
        SExpression::Object(fields) => fields.values().for_each(|v| walk(v, producers, scope)),
        SExpression::Array(items) => {
            let op = items.first().and_then(SExpression::as_str);
            match (op, items.get(1), items.get(2)) {
                (Some("emit"), Some(SExpression::String(event)), payload) => {
                    let set = match payload {
                        Some(SExpression::Object(literal)) => literal
                            .iter()
                            .filter(|(_, v)| scope.sets(v))
                            .map(|(k, _)| k.as_str().to_string())
                            .collect(),
                        _ => Fields::new(),
                    };
                    producers.narrow(event.as_str(), set);
                }
                (Some("program/dispatch"), Some(SExpression::String(address)), _) => {
                    if let Some(SExpression::Object(options)) = items.get(3) {
                        if let Some(event) = orbital_core_base::agent_ports::calling_trait_event(
                            address,
                            options.keys().map(|k| k.as_str()),
                        ) {
                            producers.unguaranteed.insert(event.to_string(), ());
                        }
                    }
                }
                _ => {}
            }
            if let Some(op) = op {
                for item in items {
                    let SExpression::Object(options) = item else {
                        continue;
                    };
                    let Some(SExpression::Object(routes)) = options.get("emit") else {
                        continue;
                    };
                    for (key, route) in routes.iter() {
                        let SExpression::String(event) = route else {
                            continue;
                        };
                        // A table fault leaves the event unguaranteed; `validate_emit_success_return` reports it on the same call.
                        match (key.as_str(), produced_failure_payload(op, items.as_slice()).ok().flatten()) {
                            ("failure", Some(shape)) => {
                                producers.narrow(
                                    event.as_str(),
                                    shape
                                        .into_iter()
                                        .filter(|f| f.required == Some(true))
                                        .map(|f| f.name)
                                        .collect(),
                                );
                            }
                            _ => {
                                producers.unguaranteed.insert(event.to_string(), ());
                            }
                        }
                    }
                }
            }
            items.iter().for_each(|item| walk(item, producers, scope));
        }
        _ => {}
    }
}

/// A payload value that is certainly not null: a non-binding string, a number, a boolean, or a call to an operator
/// that answers a value or raises (neither failable nor declared to return null), so an emit that runs carries it.
fn is_set_literal(value: &SExpression) -> bool {
    match value {
        SExpression::String(s) => !s.starts_with('@'),
        SExpression::Number(_) | SExpression::Bool(_) => true,
        SExpression::Array(items) => items
            .first()
            .and_then(SExpression::as_str)
            .and_then(orbital_core_base::language::registry::get_operator)
            .is_some_and(|op| {
                op.failable.is_none() && !op.has_side_effects && !answers_null(&op.return_type)
            }),
        _ => false,
    }
}

fn answers_null(ty: &orbital_core_base::language::registry::OperatorTypeRef) -> bool {
    use orbital_core_base::language::registry::{
        OperatorTypeRef as Ref, OperatorTypeRefKind as Kind,
    };
    match ty {
        Ref::Tagged(Kind::Union { of }) => of.iter().any(answers_null),
        Ref::Tagged(Kind::Literal { value }) => value.is_null(),
        _ => false,
    }
}
