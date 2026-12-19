//! The program tables `kernel/index` answers beyond the per-trait lookups: the transition rows, the listens routes, the page
//! mounts and the embedding hosts, each in the shape std-machine builds from the resolved program.

use super::*;
use orbital_core_base::schema::types::{ListenSource, StringOrArray};

fn record<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

fn texts(items: impl IntoIterator<Item = String>) -> Value {
    Value::array(items.into_iter().map(Value::string).collect::<Vec<Value>>())
}

impl RuntimeKernel {
    /// Each orbital once, first declaration winning, with its inline traits' definitions in declaration order.
    fn declared_orbitals(&self) -> Vec<(String, Vec<Arc<TraitDefinition>>)> {
        let program = self.program();
        self.orbital_trait_names()
            .into_iter()
            .map(|(orbital, names)| (orbital, names.iter().filter_map(|name| program.trait_definitions.get(name).map(Arc::clone)).collect()))
            .collect()
    }

    /// std-machine's MACHINE_ANSWERED rows: orbital by orbital, trait by trait, each (from, event) group's arms.
    pub(super) fn index_transitions(&self) -> Value {
        let mut rows: Vec<Value> = Vec::new();
        for (orbital, traits) in self.declared_orbitals() {
            for def in traits {
                let machine = &def.state_machine;
                let mut arms: Vec<(String, &str, &str, bool)> = Vec::new();
                for transition in &machine.transitions {
                    let from: Vec<&str> = match &transition.from {
                        StringOrArray::Single(state) => vec![state.as_str()],
                        StringOrArray::Multiple(states) => states.iter().map(String::as_str).collect(),
                    };
                    for state in from {
                        arms.push((state.to_string(), transition.event.as_str(), transition.to.as_str(), transition.guard.is_some()));
                    }
                }
                let mut keys: Vec<(&str, &str)> = Vec::new();
                for (from, event, _, _) in &arms {
                    if !keys.contains(&(from.as_str(), *event)) {
                        keys.push((from.as_str(), *event));
                    }
                }
                for (from, event) in keys {
                    let group: Vec<&(String, &str, &str, bool)> = arms.iter().filter(|arm| arm.0 == from && arm.1 == event).collect();
                    let picked: Vec<&&(String, &str, &str, bool)> = if group.iter().any(|arm| arm.3) {
                        group.iter().collect()
                    } else {
                        let mut targets: Vec<&str> = Vec::new();
                        group.iter().filter(|arm| if targets.contains(&arm.2) { false } else { targets.push(arm.2); true }).collect()
                    };
                    let slots = machine
                        .events
                        .iter()
                        .flatten()
                        .find(|declared| declared.key == event)
                        .and_then(|declared| declared.payload_schema.as_ref())
                        .map(|fields| {
                            fields
                                .iter()
                                .map(|field| {
                                    let mut slot = ValueMap::default();
                                    slot.insert("name".into(), Value::string(field.name.as_str()));
                                    slot.insert("type".into(), Value::string(field.field_type.as_str()));
                                    slot.insert("required".into(), Value::Bool(field.required.unwrap_or(false)));
                                    if let Some(values) = &field.values {
                                        slot.insert("values".into(), texts(values.iter().cloned()));
                                    }
                                    if let Some(entity) = &field.entity {
                                        slot.insert("entity".into(), Value::string(AsRef::<str>::as_ref(entity)));
                                    }
                                    Value::object(slot)
                                })
                                .collect::<Vec<Value>>()
                        })
                        .unwrap_or_default();
                    for arm in picked {
                        rows.push(record([
                            ("orbital", Value::string(orbital.as_str())),
                            ("trait", Value::string(def.name.as_str())),
                            ("from", Value::string(arm.0.as_str())),
                            ("event", Value::string(arm.1)),
                            ("to", Value::string(arm.2)),
                            ("guarded", Value::Bool(arm.3)),
                            ("payload", Value::array(slots.clone())),
                        ]));
                    }
                }
            }
        }
        Value::array(rows)
    }

    /// std-machine's `routes`: one per listens entry of every trait, at the entry's position among the trait's listens.
    pub(super) fn index_routes(&self) -> Value {
        let mut routes: Vec<Value> = Vec::new();
        for (orbital, traits) in self.declared_orbitals() {
            for def in traits {
                for (at, listen) in def.listens.iter().flat_map(|listens| listens.iter()).enumerate() {
                    let event: &str = listen.event.as_ref();
                    let (kind, source_orbital, source_trait) = match &listen.source {
                        None | Some(ListenSource::Any) => ("any", "", ""),
                        Some(ListenSource::Trait { trait_name, .. }) => ("trait", orbital.as_str(), trait_name.as_str()),
                        Some(ListenSource::Orbital { orbital: from, trait_name, .. }) => ("orbital", from.as_str(), trait_name.as_str()),
                    };
                    routes.push(record([
                        ("orbital", Value::string(orbital.as_str())),
                        ("trait", Value::string(def.name.as_str())),
                        ("at", Value::Int(i64::try_from(at).unwrap_or(i64::MAX))),
                        ("trigger", Value::string(listen.triggers.as_ref().map_or(event, |triggers| triggers.as_ref()))),
                        ("event", Value::string(event)),
                        ("sourceKind", Value::string(kind)),
                        ("sourceOrbital", Value::string(source_orbital)),
                        ("sourceTrait", Value::string(source_trait)),
                        ("keyed", Value::Bool(listen.key.is_some())),
                        ("guarded", Value::Bool(listen.guard.is_some())),
                        ("mapped", Value::Bool(listen.payload_mapping.is_some())),
                    ]));
                }
            }
        }
        Value::array(routes)
    }

    /// One row per trait: the owner its `stepOwner` knob declares ("" when it declares none) and its first `per` key, `keyed` when any listens entry carries one.
    pub(super) fn index_owners(&self) -> Value {
        let mut rows: Vec<Value> = Vec::new();
        for (orbital, traits) in self.declared_orbitals() {
            for def in traits {
                let per = def.listens.iter().flatten().find_map(|listen| listen.key.as_ref());
                let per_value = per
                    .and_then(|expr| serde_json::to_value(expr).ok())
                    .and_then(|json| orbital_core_base::json_value::from_json_value::<Value>(&json).ok())
                    .unwrap_or(Value::Null);
                rows.push(record([
                    ("orbital", Value::string(orbital.as_str())),
                    ("trait", Value::string(def.name.as_str())),
                    ("stepOwner", Value::string(def.declared_step_owner().map_or("", |owner| owner.as_str()))),
                    ("per", per_value),
                    ("keyed", Value::Bool(per.is_some())),
                ]));
            }
        }
        Value::array(rows)
    }

    /// std-machine's `mounts`: one per page of every orbital, with the traits it lists and the traits those embed.
    pub(super) fn index_mounts(&self) -> Value {
        let program = self.program();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut mounts: Vec<Value> = Vec::new();
        let initial = self.initial_route_page();
        for schema in program.schemas.values() {
            for orbital in &schema.orbitals {
                if !seen.insert(orbital.name.as_str()) {
                    continue;
                }
                for page in orbital.pages.iter().flatten().filter_map(|page| page.as_inline()) {
                    let listed: Vec<String> = page.traits.iter().flatten().filter_map(|t| t.trait_name()).map(str::to_string).collect();
                    let embedded: Vec<String> = program
                        .trait_refs_from(&listed)
                        .into_iter()
                        .filter(|name| program.trait_definitions.contains_key(name) && !listed.contains(name))
                        .collect();
                    mounts.push(record([
                        ("orbital", Value::string(orbital.name.as_str())),
                        ("page", Value::string(page.name.as_str())),
                        ("path", Value::string(page.path.as_str())),
                        ("protocol", Value::string(page.protocol.as_ref().map_or("", |protocol| protocol.as_ref()))),
                        ("listed", texts(listed)),
                        ("embedded", texts(embedded)),
                        ("initial", Value::Bool(initial.as_ref().is_some_and(|(o, p)| *o == orbital.name && *p == page.name))),
                    ]));
                }
            }
        }
        Value::array(mounts)
    }

    /// std-machine's `hosts`: each embedded trait, in trait-name order, with its chain of embedding traits innermost first.
    pub(super) fn index_hosts(&self) -> Value {
        let program = self.program();
        let mut names: Vec<&String> = program.trait_definitions.keys().collect();
        names.sort();
        Value::array(
            names
                .into_iter()
                .filter_map(|name| {
                    let chain = program.embed_index.ancestors(name);
                    (!chain.is_empty()).then(|| record([("trait", Value::string(name.as_str())), ("chain", texts(chain.iter().cloned()))]))
                })
                .collect::<Vec<Value>>(),
        )
    }

    /// The traits this kernel leaves to the other half, sorted (EXEC-ENDPOINT-3a, EXEC-DIST-1): the one rule the cascade filter reads.
    pub(super) fn index_browser(&self) -> Value {
        let mut names: Vec<String> = self.host_browser_traits().into_iter().collect();
        names.sort();
        texts(names)
    }
}
