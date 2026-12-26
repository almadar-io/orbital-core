//! The linker: the trait a use stands for, and every pass that reads or edits uses through their linked bodies.
//! The data types are base's (`TraitReference`, `TraitBinding`, `TraitDefinition`) and so are the pure renames a
//! binding applies (`orbital_core_base::schema::instantiate`); this module runs them over a use.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

pub mod override_fold;
pub mod overrides;

use orbital_core_base::collections::IndexMap;
use orbital_core_base::schema::instantiate::{
    live_renames, map_config_event_addresses, map_effect_event_addresses, rename_entities_in_trait, rename_events_in_trait,
    resolve_event_scope_renames, rewrite_entity_fields_in_trait, rewrite_persist_data_keys,
    rewrite_role_literals_in_trait, rewrite_trait_embed_tokens, rewrite_trait_navigate_targets, swap_event_ids,
    InstantiateError,
};
use orbital_core_base::schema::{
    EntityRef, FieldDefinition, ListenSource, ListenSourceRetarget, NonEmptyText, OrbitalSchema, TraitBinding, TraitDefinition, TraitReference,
};
use orbital_core_base::schema::PayloadField;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// The trait this use stands for: an inline body as is, a bound body instantiated by its binding, `None` for an
/// unresolved reference or a binding the body refuses.
pub fn linked(reference: &TraitReference) -> Option<Arc<TraitDefinition>> {
    match reference {
        TraitReference::Inline(def) => Some(Arc::clone(def)),
        TraitReference::Bound { body, binding } => instantiate(body, binding).ok(),
        TraitReference::Reference { .. } => None,
    }
}

/// The program with every bound use linked, for a pass that reads a program it does not own: the program itself when
/// it holds no bound use, else a linked copy. A binding the body refuses never reaches here on the validate path
/// (`ORB_LOAD_LINK_REFUSED`) or the kernel path (`LinkFailed`); if one does, the program is kept as is and the error is logged.
pub fn linked_program(schema: &OrbitalSchema) -> std::borrow::Cow<'_, OrbitalSchema> {
    if !schema.orbitals.iter().flat_map(|o| &o.traits).any(|t| matches!(t, TraitReference::Bound { .. })) {
        return std::borrow::Cow::Borrowed(schema);
    }
    let mut owned = schema.clone();
    match link(&mut owned) {
        Ok(()) => std::borrow::Cow::Owned(owned),
        Err(refused) => {
            tracing::error!(%refused, "linked_program met a binding its body refuses; validate and registration refuse such a program first");
            std::borrow::Cow::Borrowed(schema)
        }
    }
}

fn changes_nothing(body: &TraitDefinition, binding: &TraitBinding) -> bool {
    binding.name.as_ref().is_none_or(|name| *name == body.name)
        && binding.id.as_ref().is_none_or(|id| body.id.as_ref() == Some(id))
        && binding.linked_entity.as_ref().is_none_or(|e| body.linked_entity.as_ref() == Some(e))
        && binding.linked_entity_id.as_ref().is_none_or(|id| body.linked_entity_id.as_ref() == Some(id))
        && binding.config.as_ref().is_none_or(|config| config.is_empty())
        && live_renames(&binding.entities).is_empty()
        && live_renames(&binding.events).is_empty()
        && live_renames(&binding.fields).is_empty()
        && live_renames(&binding.trait_refs).is_empty()
        && live_renames(&binding.page_paths).is_empty()
        && binding.roles.as_ref().is_none_or(|roles| roles.is_empty())
        && binding.listens.is_none()
        && binding.emits_scope.is_none()
        && binding.source_behavior.is_none()
        && live_renames(&binding.event_id_renames).is_empty()
        && binding.event_names.as_ref().is_none_or(|names| names.is_empty())
        && binding.dispatch.is_none_or(|mode| body.dispatch == Some(mode))
        && binding.listen_sources.as_ref().is_none_or(|sources| sources.is_empty())
        && binding.event_scope.is_none()
        && live_renames(&binding.trait_subs).is_empty()
        && live_renames(&binding.type_renames).is_empty()
        && binding.type_args.as_ref().is_none_or(|args| args.is_empty())
        && binding.source_entity_definition.is_none()
        && binding.bake != Some(true)
}

/// The trait a use of `body` stands for: the body copied once and rewritten by the use's binding. A binding that
/// changes nothing answers the body itself.
pub fn instantiate(body: &Arc<TraitDefinition>, binding: &TraitBinding) -> Result<Arc<TraitDefinition>, InstantiateError> {
    instantiate_outcome(body, binding).map(|(td, _)| td)
}

/// `instantiate`, answering also what baking the use's config learned (empty when the binding does not bake).
pub fn instantiate_outcome(
    body: &Arc<TraitDefinition>,
    binding: &TraitBinding,
) -> Result<(Arc<TraitDefinition>, overrides::OverrideOutcome), InstantiateError> {
    if changes_nothing(body, binding) {
        return Ok((Arc::clone(body), overrides::OverrideOutcome::default()));
    }
    let mut td = (**body).clone();
    let original_name = td.name.clone();
    if let Some(name) = &binding.name {
        td.name = name.clone();
    }
    if let Some(id) = &binding.id {
        td.id = Some(id.clone());
    }
    if let Some(args) = binding.type_args.as_ref().filter(|args| !args.is_empty()) {
        td.type_args = Some(args.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
    }
    let type_renames = live_renames(&binding.type_renames);
    if !type_renames.is_empty() {
        orbital_core_base::schema::type_rename::rename_types_in_trait(&mut td, &type_renames);
    }
    let renamed = td.name != original_name;
    if renamed {
        let new_name = td.name.clone();
        map_config_event_addresses(&mut td, &mut |event, source| {
            let ListenSource::Trait { trait_name, .. } = source else {
                return None;
            };
            if *trait_name != original_name {
                return None;
            }
            Some((event.to_string(), ListenSource::Trait { trait_name: new_name.clone(), trait_id: None }))
        });
    }

    let trait_refs = live_renames(&binding.trait_refs);
    if !trait_refs.is_empty() {
        rewrite_trait_embed_tokens(&mut td, &trait_refs);
    }

    let mut entity_subs = live_renames(&binding.entities);
    if let (Some(to), Some(from)) = (&binding.linked_entity, &td.linked_entity) {
        if to != from {
            entity_subs.insert(from.clone(), to.clone());
        }
    }
    let mut entity_ids = live_renames(&binding.entity_ids);
    if let (Some(name), Some(id)) = (&binding.linked_entity, &binding.linked_entity_id) {
        entity_ids.insert(name.clone(), id.clone());
    }
    rename_entities_in_trait(&mut td, &entity_subs, &entity_ids);
    if let Some(entity) = &binding.linked_entity {
        td.linked_entity = Some(entity.clone());
        td.linked_entity_id = binding.linked_entity_id.clone().or_else(|| entity_ids.get(entity).cloned());
    } else if binding.linked_entity_id.is_some() {
        td.linked_entity_id = binding.linked_entity_id.clone();
    }

    if let Some(source) = &binding.source_entity_definition {
        td.source_entity_definition = Some(Arc::clone(source));
    }

    if let Some(roles) = &binding.roles {
        let role_fields = binding.role_fields.clone().unwrap_or_default();
        rewrite_role_literals_in_trait(&mut td, &role_fields, roles);
    }

    let field_subs = live_renames(&binding.fields);
    if !field_subs.is_empty() {
        rewrite_entity_fields_in_trait(&mut td, &field_subs);
        rewrite_persist_keys(&mut td, &field_subs);
    }

    let page_paths = live_renames(&binding.page_paths);
    if !page_paths.is_empty() {
        rewrite_trait_navigate_targets(&mut td, &page_paths);
    }

    if let Some(config) = &binding.config {
        if let Some(declared) = td.config.as_mut() {
            for (knob, call_site) in config {
                let Some(field) = declared.get_mut(knob) else {
                    continue;
                };
                override_fold::fold_call_site_knob(field, call_site);
            }
        }
        for (knob, call_site) in config {
            let declared = td.config.as_ref().is_some_and(|m| m.contains_key(knob));
            if !declared && call_site.is_declaration_form() {
                td.config.get_or_insert_with(Default::default).insert(knob.clone(), call_site.clone());
            }
        }
    }

    let event_subs = live_renames(&binding.events);
    if !event_subs.is_empty() {
        if let Some(ids) = &binding.event_ids {
            td.state_machine.edit_if(
                |machine| {
                    machine
                        .events
                        .iter()
                        .flatten()
                        .any(|event| event.id.is_none() && ids.contains_key(event.key.as_str()))
                        .then_some(())
                },
                |machine, ()| {
                    for event in machine.events.iter_mut().flatten() {
                        if event.id.is_none() {
                            event.id = ids.get(event.key.as_str()).map(|id| id.to_string());
                        }
                    }
                },
            );
        }
        let scope = match &binding.event_scope {
            Some(scope) => scope.clone(),
            None => resolve_event_scope_renames([&td], &event_subs)?,
        };
        let mut subs: IndexMap<String, String> = live_renames(&binding.trait_subs);
        if renamed {
            subs.insert(original_name, td.name.clone());
        }
        orbital_core_base::schema::instantiate::fold_emit_knob_renames(&mut td, None, &event_subs);
        rename_events_in_trait(&mut td, &event_subs, &subs, &scope)?;
    }

    if let Some(retargets) = binding.listen_sources.as_ref().filter(|sources| !sources.is_empty()) {
        retarget_listen_sources(&mut td, retargets);
    }
    finish(&mut td, binding)?;
    if let Some(names) = binding.event_names.as_ref().filter(|names| !names.is_empty()) {
        td.state_machine.edit(|machine| {
            for event in machine.events.iter_mut().flatten() {
                if let Some(name) = names.get(event.key.as_str()) {
                    event.name = name.clone();
                }
            }
        });
    }
    let id_renames = live_renames(&binding.event_id_renames);
    if !id_renames.is_empty() {
        swap_event_ids(&mut td, &|id| id_renames.get(id).cloned());
    }
    let mut outcome = overrides::OverrideOutcome::default();
    if binding.bake == Some(true) {
        outcome = bake_binding_config(&mut td, binding);
    }
    Ok((Arc::new(td), outcome))
}

/// Substitute the use's effective `@config` into `td`: its declared defaults under the knobs only the use declares.
fn bake_binding_config(td: &mut TraitDefinition, binding: &TraitBinding) -> overrides::OverrideOutcome {
    let undeclared: Option<IndexMap<String, _>> = binding.config.as_ref().map(|config| {
        config
            .iter()
            .filter(|(knob, _)| !td.config.as_ref().is_some_and(|declared| declared.contains_key(knob.as_str())))
            .map(|(knob, field)| (knob.clone(), field.clone()))
            .collect()
    });
    let mut effective = overrides::declared_effective_config(td, undeclared.as_ref());
    overrides::mark_effective_lists(td, &mut effective);
    overrides::bake_config(td, &effective)
}

fn rewrite_persist_keys(td: &mut TraitDefinition, field_subs: &IndexMap<String, String>) {
    if field_subs.is_empty() {
        return;
    }
    let Some(bound) = td.linked_entity.clone() else {
        return;
    };
    td.state_machine.edit(|machine| {
        for transition in machine.transitions.iter_mut() {
            for effect in transition.effects.iter_mut().flatten() {
                rewrite_persist_data_keys(effect, field_subs, &bound);
            }
        }
    });
    for tick in td.ticks.iter_mut().flatten() {
        for effect in tick.effects.iter_mut() {
            rewrite_persist_data_keys(effect, field_subs, &bound);
        }
    }
}

/// What the compiler's per-use pass holds beyond the binding: the consumer's entity ids, whether an import load
/// defers `@config` substitution, the declaring atom's types, and the edits only the
/// composing orbital knows, run right after the overrides.
pub struct InstantiateContext<'a> {
    pub entity_ids: &'a IndexMap<String, String>,
    pub defer_config_subst: bool,
    pub declared_types: Option<&'a BTreeMap<String, Vec<PayloadField>>>,
    pub after_overrides: &'a mut dyn FnMut(&mut TraitDefinition),
}

/// `instantiate` for a body still carrying live `@config` knobs: the overrides routine folds and substitutes the
/// binding's config, then the binding's structural fields land as in `instantiate`. The use's type arguments
/// and source entity replace the body's outright. Answers what the use's substitution learned.
pub fn instantiate_in(
    body: Arc<TraitDefinition>,
    binding: &TraitBinding,
    cx: &mut InstantiateContext<'_>,
) -> Result<(Arc<TraitDefinition>, overrides::OverrideOutcome), overrides::LinkError> {
    let mut td = Arc::unwrap_or_clone(body);
    let plain = |map: &IndexMap<orbital_core_base::schema::NonEmptyText, orbital_core_base::schema::NonEmptyText>| {
        map.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<IndexMap<String, String>>()
    };
    let events = binding.events.as_ref().map(plain);
    let fields = binding.fields.as_ref().map(plain);
    let outcome = overrides::apply_overrides_to_trait(
        &mut td,
        &overrides::Overrides {
            linked_entity: binding.linked_entity.as_ref(),
            entity_ids: cx.entity_ids,
            config: binding.config.as_ref(),
            name: binding.name.as_deref(),
            events: events.as_ref(),
            fields: fields.as_ref(),
            defer_config_subst: cx.defer_config_subst,
            declared_types: cx.declared_types,
        },
    )?;
    rename_entities_in_trait(&mut td, &live_renames(&binding.entities), cx.entity_ids);
    (cx.after_overrides)(&mut td);
    td.type_args = binding.type_args.as_ref().map(plain);
    finish(&mut td, binding)?;
    // Call-site listens land after the overrides baked the body, so they alone are baked here.
    if !cx.defer_config_subst && binding.listens.is_some() {
        let mut late = td.clone();
        bake_binding_config(&mut late, binding);
        td.listens = late.listens;
    }
    td.source_entity_definition = binding.source_entity_definition.clone();
    Ok((Arc::new(td), outcome))
}

fn finish(td: &mut TraitDefinition, binding: &TraitBinding) -> Result<(), InstantiateError> {
    override_fold::apply_post_subst_overrides(td, binding.listens.as_ref(), binding.emits_scope.as_ref())?;
    td.dispatch = binding.dispatch.or(td.dispatch);
    if let Some(source) = &binding.source_behavior {
        td.source_behavior = Some(source.clone());
    }
    Ok(())
}

fn retarget_source(source: &ListenSource, retargets: &IndexMap<String, ListenSourceRetarget>) -> Option<ListenSource> {
    match source {
        ListenSource::Any => None,
        ListenSource::Trait { trait_name, .. } => {
            let to = retargets.get(trait_name)?;
            Some(ListenSource::Trait { trait_name: to.trait_name.clone(), trait_id: to.trait_id.clone() })
        }
        ListenSource::Orbital { orbital, trait_name, .. } => {
            let to = retargets.get(&format!("{orbital}.{trait_name}"))?;
            Some(ListenSource::Orbital {
                orbital: to.orbital.clone().unwrap_or_else(|| orbital.clone()),
                orbital_id: None,
                trait_name: to.trait_name.clone(),
                trait_id: to.trait_id.clone(),
            })
        }
    }
}

pub fn retarget_listen_sources(td: &mut TraitDefinition, retargets: &IndexMap<String, ListenSourceRetarget>) {
    if let Some(listens) = td.listens.as_mut() {
        listens.edit(|listens| {
            for listen in listens.iter_mut() {
                if let Some(to) = listen.source.as_ref().and_then(|source| retarget_source(source, retargets)) {
                    listen.source = Some(to);
                }
            }
        });
    }
    map_config_event_addresses(td, &mut |event, source| retarget_source(source, retargets).map(|to| (event.to_string(), to)));
    map_effect_event_addresses(td, &mut |event, source| retarget_source(source, retargets).map(|to| (event.to_string(), to)));
}

type Renames = IndexMap<NonEmptyText, NonEmptyText>;

fn rename_pairs(map: &Option<Renames>) -> impl Iterator<Item = (&NonEmptyText, &NonEmptyText)> {
    map.iter().flatten()
}

fn rewrites(binding: &TraitBinding) -> bool {
    let live = |map: &Option<Renames>| rename_pairs(map).any(|(from, to)| from != to);
    binding.name.is_some()
        || binding.linked_entity.is_some()
        || binding.linked_entity_id.is_some()
        || live(&binding.entities)
        || live(&binding.events)
        || live(&binding.fields)
        || live(&binding.trait_refs)
        || live(&binding.page_paths)
        || live(&binding.type_renames)
        || live(&binding.trait_subs)
        || live(&binding.event_id_renames)
        || binding.roles.as_ref().is_some_and(|roles| !roles.is_empty())
        || binding.listens.is_some()
        || binding.listen_sources.as_ref().is_some_and(|sources| !sources.is_empty())
}

fn compose_renames(inner: &Option<Renames>, outer: &Option<Renames>) -> Option<Renames> {
    if inner.is_none() && outer.is_none() {
        return None;
    }
    let mut out = Renames::default();
    let mut targets: Vec<&NonEmptyText> = Vec::new();
    for (from, to) in rename_pairs(inner) {
        let end = outer.as_ref().and_then(|outer| outer.get(to)).unwrap_or(to);
        out.insert(from.clone(), end.clone());
        targets.push(to);
    }
    for (from, to) in rename_pairs(outer) {
        if !targets.contains(&from) && !out.contains_key(from) {
            out.insert(from.clone(), to.clone());
        }
    }
    Some(out)
}

fn retarget_key(from: &str, to: &ListenSourceRetarget) -> String {
    match from.split_once('.') {
        Some((orbital, _)) => format!("{}.{}", to.orbital.as_deref().unwrap_or(orbital), to.trait_name),
        None => to.trait_name.clone(),
    }
}

fn compose_listen_sources(
    inner: &Option<IndexMap<String, ListenSourceRetarget>>,
    outer: &Option<IndexMap<String, ListenSourceRetarget>>,
) -> Option<IndexMap<String, ListenSourceRetarget>> {
    if inner.is_none() && outer.is_none() {
        return None;
    }
    let mut out: IndexMap<String, ListenSourceRetarget> = IndexMap::default();
    let mut targets: Vec<String> = Vec::new();
    for (from, first) in inner.iter().flatten() {
        let key = retarget_key(from, first);
        let step = match outer.as_ref().and_then(|outer| outer.get(&key)) {
            Some(second) => ListenSourceRetarget {
                trait_name: second.trait_name.clone(),
                trait_id: second.trait_id.clone(),
                orbital: second.orbital.clone().or_else(|| first.orbital.clone()),
            },
            None => first.clone(),
        };
        out.insert(from.clone(), step);
        targets.push(key);
    }
    for (from, to) in outer.iter().flatten() {
        if !targets.contains(from) && !out.contains_key(from) {
            out.insert(from.clone(), to.clone());
        }
    }
    Some(out)
}

fn compose_event_names(
    inner: &Option<IndexMap<NonEmptyText, Option<String>>>,
    outer: &Option<IndexMap<NonEmptyText, Option<String>>>,
    events: &Option<Renames>,
) -> Option<IndexMap<NonEmptyText, Option<String>>> {
    if inner.is_none() && outer.is_none() {
        return None;
    }
    let mut out = IndexMap::default();
    for (key, name) in inner.iter().flatten() {
        let end = events.as_ref().and_then(|events| events.get(key)).unwrap_or(key);
        out.insert(end.clone(), name.clone());
    }
    for (key, name) in outer.iter().flatten() {
        out.insert(key.clone(), name.clone());
    }
    Some(out)
}

/// The one binding that does what `inner` then `outer` do: `instantiate(body, compose(inner, outer))` is
/// `instantiate(instantiate(body, inner), outer)`. `None` when a field of the pair cannot be composed exactly,
/// and the caller then materializes the use.
pub fn compose(inner: &TraitBinding, outer: &TraitBinding) -> Option<TraitBinding> {
    let non_empty = |map: &Option<IndexMap<NonEmptyText, NonEmptyText>>| map.as_ref().is_some_and(|map| !map.is_empty());
    let inner_events_live = rename_pairs(&inner.events).any(|(from, to)| from != to);
    if inner.event_scope.is_some()
        || inner.event_ids.is_some()
        || outer.event_ids.is_some()
        || (outer.event_scope.is_some() && inner_events_live)
    {
        return None;
    }
    let inner_config = inner.config.as_ref().is_some_and(|config| !config.is_empty());
    let outer_config = outer.config.as_ref().is_some_and(|config| !config.is_empty());
    if (inner_config && (outer_config || rewrites(outer))) || (outer_config && rewrites(inner)) {
        return None;
    }
    let inner_roles = inner.roles.is_some() || inner.role_fields.is_some();
    let outer_roles = outer.roles.is_some() || outer.role_fields.is_some();
    if (inner_roles && (outer_roles || rewrites(outer))) || (outer_roles && rewrites(inner)) {
        return None;
    }
    if inner.listens.is_some() && outer.listens.is_none() && rewrites(outer) {
        return None;
    }
    let source_entity_definition = match (&outer.source_entity_definition, &inner.source_entity_definition) {
        (Some(outer_source), _) => Some(Arc::clone(outer_source)),
        (None, Some(_)) if outer.linked_entity.is_some() || outer.linked_entity_id.is_some() => return None,
        (None, Some(inner_source)) => {
            let (subs, ids) = (live_renames(&outer.entities), live_renames(&outer.entity_ids));
            if subs.is_empty() {
                Some(Arc::clone(inner_source))
            } else {
                let mut renamed = (**inner_source).clone();
                orbital_core_base::schema::instantiate::rename_source_entity(&mut renamed, &subs, &ids);
                Some(Arc::new(renamed))
            }
        }
        (None, None) => None,
    };

    let entities = compose_renames(&inner.entities, &outer.entities);
    let mut entity_ids = None;
    if non_empty(&inner.entity_ids) || non_empty(&outer.entity_ids) {
        let mut ids = Renames::default();
        for (name, id) in rename_pairs(&inner.entity_ids) {
            match outer.entities.as_ref().and_then(|outer| outer.get(name)).filter(|to| *to != name) {
                Some(to) if !outer.entity_ids.as_ref().is_some_and(|ids| ids.contains_key(to)) => return None,
                Some(_) => {}
                None => {
                    if !outer.entity_ids.as_ref().is_some_and(|ids| ids.contains_key(name)) {
                        ids.insert(name.clone(), id.clone());
                    }
                }
            }
        }
        for (name, id) in rename_pairs(&outer.entity_ids) {
            ids.insert(name.clone(), id.clone());
        }
        entity_ids = Some(ids);
    }
    let linked_entity = match (&outer.linked_entity, &inner.linked_entity) {
        (Some(entity), _) => Some(entity.clone()),
        (None, Some(entity)) => Some(
            outer
                .entities
                .as_ref()
                .and_then(|outer| outer.get(entity.as_str()))
                .map_or_else(|| entity.clone(), |to| to.to_string()),
        ),
        (None, None) => None,
    };
    let linked_entity_id = match (&outer.linked_entity, &outer.linked_entity_id, &inner.linked_entity_id) {
        (Some(entity), id, _) => {
            let from_ids = entity_ids.as_ref().and_then(|ids| ids.get(entity.as_str())).map(|id| id.to_string());
            let outer_from_ids = outer.entity_ids.as_ref().and_then(|ids| ids.get(entity.as_str())).map(|id| id.to_string());
            if id.is_none() && from_ids != outer_from_ids {
                return None;
            }
            id.clone()
        }
        (None, Some(id), _) => Some(id.clone()),
        (None, None, Some(id)) => {
            let renamed_to = inner
                .linked_entity
                .as_deref()
                .and_then(|entity| outer.entities.as_ref().and_then(|outer| outer.get(entity)));
            match renamed_to {
                Some(to) => Some(outer.entity_ids.as_ref().and_then(|ids| ids.get(to.as_str()))?.to_string()),
                None => Some(id.clone()),
            }
        }
        (None, None, None) => None,
    };

    let events = compose_renames(&inner.events, &outer.events);
    let event_names = compose_event_names(&inner.event_names, &outer.event_names, &outer.events);
    Some(TraitBinding {
        id: outer.id.clone().or_else(|| inner.id.clone()),
        name: outer.name.clone().or_else(|| inner.name.clone()),
        linked_entity,
        linked_entity_id,
        config: if outer_config { outer.config.clone() } else { inner.config.clone() },
        events,
        event_ids: None,
        fields: compose_renames(&inner.fields, &outer.fields),
        listens: outer.listens.clone().or_else(|| inner.listens.clone()),
        emits_scope: outer.emits_scope.clone().or_else(|| inner.emits_scope.clone()),
        type_args: if non_empty(&outer.type_args) { outer.type_args.clone() } else { inner.type_args.clone() },
        dispatch: outer.dispatch.or(inner.dispatch),
        entities,
        entity_ids,
        trait_refs: compose_renames(&inner.trait_refs, &outer.trait_refs),
        roles: if outer_roles { outer.roles.clone() } else { inner.roles.clone() },
        role_fields: if outer_roles { outer.role_fields.clone() } else { inner.role_fields.clone() },
        page_paths: compose_renames(&inner.page_paths, &outer.page_paths),
        source_behavior: outer.source_behavior.clone().or_else(|| inner.source_behavior.clone()),
        event_id_renames: compose_renames(&inner.event_id_renames, &outer.event_id_renames),
        event_names,
        listen_sources: compose_listen_sources(&inner.listen_sources, &outer.listen_sources),
        event_scope: outer.event_scope.clone(),
        trait_subs: compose_renames(&inner.trait_subs, &outer.trait_subs),
        type_renames: compose_renames(&inner.type_renames, &outer.type_renames),
        source_entity_definition,
        bake: outer.bake.or(inner.bake),
    })
}

fn text(value: &str) -> Option<NonEmptyText> {
    NonEmptyText::new(value.to_string()).ok()
}

/// The binding that turns `body` into `linked` when the two differ only in name, id, entity, event keys and ids,
/// config values and provenance; refused when they differ in shape (event count, or a knob the use dropped).
pub fn bind_by_diff(body: &TraitDefinition, linked: &TraitDefinition, log: &mut RefusalLog) -> Result<TraitBinding, ShareRefusal> {
    bind_by_diff_unrecorded(body, linked).inspect_err(|reason| log.record("bind_by_diff", *reason))
}

fn bind_by_diff_unrecorded(body: &TraitDefinition, linked: &TraitDefinition) -> Result<TraitBinding, ShareRefusal> {
    let unstamped = ShareRefusal::EventKeyUnstamped;
    let body_events = body.state_machine.events.as_deref().unwrap_or_default();
    let linked_events = linked.state_machine.events.as_deref().unwrap_or_default();
    if body_events.len() != linked_events.len() {
        return Err(ShareRefusal::EventCountMismatch);
    }
    let mut binding = TraitBinding::default();
    if linked.name != body.name {
        binding.name = Some(linked.name.clone());
    }
    if linked.id != body.id {
        binding.id = linked.id.clone();
    }
    if linked.linked_entity != body.linked_entity {
        binding.linked_entity = linked.linked_entity.clone();
    }
    if linked.linked_entity_id != body.linked_entity_id {
        binding.linked_entity_id = linked.linked_entity_id.clone();
    }
    let mut events = IndexMap::default();
    let mut names = IndexMap::default();
    let mut id_renames = IndexMap::default();
    for (from, to) in body_events.iter().zip(linked_events) {
        if from.name != to.name {
            names.insert(text(to.key.as_str()).ok_or(unstamped)?, to.name.clone());
        }
        if from.key != to.key {
            events.insert(text(from.key.as_str()).ok_or(unstamped)?, text(to.key.as_str()).ok_or(unstamped)?);
        }
        if from.id != to.id {
            id_renames.insert(
                text(from.id.as_deref().ok_or(unstamped)?).ok_or(unstamped)?,
                text(to.id.as_deref().ok_or(unstamped)?).ok_or(unstamped)?,
            );
        }
    }
    if !events.is_empty() {
        binding.events = Some(events);
    }
    if !id_renames.is_empty() {
        binding.event_id_renames = Some(id_renames);
    }
    if !names.is_empty() {
        binding.event_names = Some(names);
    }
    let body_config = body.config.as_ref();
    let linked_config = linked.config.as_ref();
    if body_config.is_some_and(|config| config.keys().any(|key| !linked_config.is_some_and(|l| l.contains_key(key)))) {
        return Err(ShareRefusal::DroppedKnob);
    }
    let mut config = IndexMap::default();
    for (key, field) in linked_config.into_iter().flatten() {
        if body_config.and_then(|b| b.get(key)).is_none_or(|declared| declared != field) {
            config.insert(key.clone(), field.clone());
        }
    }
    if !config.is_empty() {
        binding.config = Some(config);
    }
    if body.type_args != linked.type_args {
        let args = linked.type_args.as_ref().ok_or(ShareRefusal::TypeArgsDiff)?;
        binding.type_args = Some(
            args.iter()
                .map(|(k, v)| Some((text(k)?, text(v)?)))
                .collect::<Option<_>>()
                .ok_or(ShareRefusal::TypeArgsDiff)?,
        );
    }
    if body.source_entity_definition != linked.source_entity_definition {
        binding.source_entity_definition =
            Some(Arc::clone(linked.source_entity_definition.as_ref().ok_or(ShareRefusal::SourceEntityDiff)?));
    }
    if body.source_behavior != linked.source_behavior {
        binding.source_behavior = linked.source_behavior.clone();
    }
    Ok(binding)
}

/// Why a use stays a copy instead of binding to a shared body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ShareRefusal {
    EntityRebindConsumerKnown,
    StaleEntityKey,
    EntityTypedKnob,
    LiveEntityRefIds,
    EntityRosterName,
    TypeWhenPayload,
    TypeArgs,
    SourceEntityUnbound,
    BodyTouched,
    LocalTypes,
    ConfigForward,
    ConfigForwardTopLevel,
    OrbitalConfigOverride,
    OrbitalTraitOverride,
    ListenedTrait,
    ComposeRefused,
    EventCountMismatch,
    EventKeyUnstamped,
    DroppedKnob,
    TypeArgsDiff,
    SourceEntityDiff,
    DiffMismatch,
    DiffNotInstantiable,
}

/// How often each link phase refused to share a use, by reason; one log per program resolve.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefusalLog(BTreeMap<(&'static str, ShareRefusal), usize>);

impl RefusalLog {
    pub fn record(&mut self, phase: &'static str, reason: ShareRefusal) {
        *self.0.entry((phase, reason)).or_default() += 1;
    }

    pub fn absorb(&mut self, other: RefusalLog) {
        for (key, n) in other.0 {
            *self.0.entry(key).or_default() += n;
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&(&'static str, ShareRefusal), &usize)> {
        self.0.iter()
    }
}

static MATERIALIZED: std::sync::Mutex<BTreeMap<(&'static str, u32), usize>> = std::sync::Mutex::new(BTreeMap::new());

/// Counts a bound use a pass turned into an inline copy, by the pass's call site.
pub fn record_materialized(caller: &'static std::panic::Location<'static>) {
    let mut counts = MATERIALIZED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *counts.entry((caller.file(), caller.line())).or_default() += 1;
}

pub fn take_materialized() -> Vec<((&'static str, u32), usize)> {
    let mut counts = MATERIALIZED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::take(&mut *counts).into_iter().collect()
}

/// What `share_uses` did to a program's trait uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareCount {
    pub shared: usize,
    pub kept_inline: usize,
}

/// Turn the uses of one trait declaration (the traits that carry one `sourceDeclaration`, at least two of them) into
/// `Bound` uses of one shared body when a binding reproduces each use exactly; a use it cannot reproduce stays inline.
pub fn share_uses(schema: &mut OrbitalSchema, log: &mut RefusalLog) -> Result<ShareCount, InstantiateError> {
    let declaration = |td: &TraitDefinition| td.source_declaration.as_ref().map(|d| (d.trait_id.clone(), d.fingerprint.clone()));
    let mut uses: HashMap<(String, String), usize> = HashMap::new();
    for reference in schema.orbitals.iter().flat_map(|o| &o.traits) {
        match reference {
            TraitReference::Inline(td) => {
                if let Some(key) = declaration(td) {
                    *uses.entry(key).or_default() += 1;
                }
            }
            TraitReference::Bound { .. } | TraitReference::Reference { .. } => {}
        }
    }
    // The shared body of a declaration is its first use, so what every use gained from the passes after the copy
    // (effect rows, stamps) is held once and the bindings hold only what differs between uses.
    let mut bodies: HashMap<(String, String), Arc<TraitDefinition>> = HashMap::new();
    let mut candidates: Vec<(usize, usize, Arc<TraitDefinition>, Arc<TraitDefinition>)> = Vec::new();
    for (i, orbital) in schema.orbitals.iter().enumerate() {
        for (j, reference) in orbital.traits.iter().enumerate() {
            let TraitReference::Inline(td) = reference else {
                continue;
            };
            let Some(key) = declaration(td) else {
                continue;
            };
            if uses.get(&key).is_none_or(|n| *n < 2) {
                continue;
            }
            let body = Arc::clone(bodies.entry(key).or_insert_with(|| Arc::clone(td)));
            candidates.push((i, j, body, Arc::clone(td)));
        }
    }
    // Each use is checked on its own (its binding must rebuild it exactly), so the checks run on worker threads; each
    // worker keeps its own refusal log and the caller's log absorbs them.
    let check = |(_, _, body, td): &(usize, usize, Arc<TraitDefinition>, Arc<TraitDefinition>), log: &mut RefusalLog| -> Option<TraitBinding> {
        match bind_by_diff(body, td, log) {
            Ok(binding) => match instantiate(body, &binding) {
                Ok(linked)
                    if Arc::ptr_eq(&linked, td)
                        || matches!((serde_json::to_value(&*linked), serde_json::to_value(&**td)), (Ok(a), Ok(b)) if a == b) =>
                {
                    Some(binding)
                }
                Ok(_) => {
                    log.record("share_uses", ShareRefusal::DiffMismatch);
                    None
                }
                Err(_) => {
                    log.record("share_uses", ShareRefusal::DiffNotInstantiable);
                    None
                }
            },
            Err(_) => None,
        }
    };
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let decided: Vec<Option<TraitBinding>> = if workers < 2 || candidates.len() < 256 {
        candidates.iter().map(|candidate| check(candidate, log)).collect()
    } else {
        let size = candidates.len().div_ceil(workers);
        let chunks: Vec<(Vec<Option<TraitBinding>>, RefusalLog)> = std::thread::scope(|scope| {
            let handles: Vec<_> = candidates
                .chunks(size)
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut log = RefusalLog::default();
                        let decided = chunk.iter().map(|candidate| check(candidate, &mut log)).collect::<Vec<_>>();
                        (decided, log)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
        });
        let mut decided = Vec::with_capacity(candidates.len());
        for (chunk, chunk_log) in chunks {
            decided.extend(chunk);
            log.absorb(chunk_log);
        }
        decided
    };
    let mut count = ShareCount { shared: 0, kept_inline: 0 };
    for ((i, j, body, _), bound) in candidates.into_iter().zip(decided) {
        match bound {
            Some(binding) => {
                schema.orbitals[i].traits[j] = TraitReference::Bound { body, binding: Arc::new(binding) };
                count.shared += 1;
            }
            None => count.kept_inline += 1,
        }
    }
    tracing::info!(shared = count.shared, kept_inline = count.kept_inline, "share_uses");
    Ok(count)
}

/// Run `edit` on one use's linked trait. An inline trait is edited in place; a bound use stays bound unless `edit`
/// changed what its binding makes, and then it becomes that changed trait, inline (materialize on change).
#[track_caller]
pub fn edit_linked(
    reference: &mut TraitReference,
    edit: impl FnOnce(&mut Arc<TraitDefinition>),
) -> Result<(), InstantiateError> {
    let caller = std::panic::Location::caller();
    match reference {
        TraitReference::Inline(td) => edit(td),
        TraitReference::Bound { body, binding } => {
            let linked = instantiate(body, binding)?;
            let mut edited = Arc::clone(&linked);
            edit(&mut edited);
            if !Arc::ptr_eq(&edited, &linked) {
                record_materialized(caller);
                *reference = TraitReference::Inline(edited);
            }
        }
        TraitReference::Reference { .. } => {}
    }
    Ok(())
}

/// Run `edit` once per trait body of the program: each inline trait, and each distinct shared body however many uses
/// bind it, so a body-only pass keeps every use of one body pointing at the one edited body.
pub fn edit_bodies(schema: &mut OrbitalSchema, mut edit: impl FnMut(&mut Arc<TraitDefinition>)) {
    // The original body is held beside its edit so its address is never reused while it keys the map.
    let mut edited: HashMap<*const TraitDefinition, (Arc<TraitDefinition>, Arc<TraitDefinition>)> = HashMap::new();
    for orbital in &mut schema.orbitals {
        for reference in &mut orbital.traits {
            match reference {
                TraitReference::Inline(td) => edit(td),
                TraitReference::Bound { body, .. } => {
                    let key = Arc::as_ptr(body);
                    let (_, next) = edited.entry(key).or_insert_with(|| {
                        let mut copy = Arc::clone(body);
                        edit(&mut copy);
                        (Arc::clone(body), copy)
                    });
                    *body = Arc::clone(next);
                }
                TraitReference::Reference { .. } => {}
            }
        }
    }
}

/// Turn every `Bound` trait of the program into the `Inline` trait its binding makes, then settle what depends on the
/// bodies as they now stand: unlinked traits bind their host's entity and embed ids follow the resolved embeds.
pub fn link(schema: &mut OrbitalSchema) -> Result<(), InstantiateError> {
    let mut linked_any = false;
    for orbital in &mut schema.orbitals {
        for reference in &mut orbital.traits {
            let linked = match reference {
                TraitReference::Bound { body, binding } => Some(instantiate(body, binding)?),
                _ => None,
            };
            if let Some(td) = linked {
                *reference = TraitReference::Inline(td);
                linked_any = true;
            }
        }
    }
    bind_unlinked_traits_to_host_entity(schema)?;
    if linked_any {
        crate::stamp::refresh_trait_embed_ids(schema)?;
    }
    Ok(())
}

/// An orbital's inline trait with no `linkedEntity` binds its host orbital's
/// entity (name + id) — the default `@almadar/runtime`'s `buildTraitIndex`
/// applies, settled once so the kernel, every shell and every validator
/// read one declared binding.
pub fn bind_unlinked_traits_to_host_entity(schema: &mut OrbitalSchema) -> Result<(), InstantiateError> {
    for orbital in &mut schema.orbitals {
        let EntityRef::Inline(host) = &orbital.entity else {
            continue;
        };
        let (name, id) = (host.name.clone(), host.id.clone());
        for t in &mut orbital.traits {
            edit_linked(t, |td| {
                if td.linked_entity.is_none() {
                    let td = Arc::make_mut(td);
                    td.linked_entity = Some(name.clone());
                    td.linked_entity_id = id.clone();
                }
            })?;
        }
    }
    Ok(())
}

/// Canonicalize every flat `fn` lambda in the schema to the grouped form
/// (see [`orbital_core_base::schema::SExpression::normalize_fn_shapes`]). Walks the SExpr-bearing
/// positions: inline-trait transition guards + effects and tick guards +
/// effects, reference-trait `config` values, and entity-field defaults
/// (recursing into array/object field shapes). Idempotent.
///
/// Called from the lolo lowerer (so the emitted/baked `.orb` is canonical) and
/// post-inline in the compiler (so raw `.orb` input is canonicalized before
/// validation + codegen).
pub fn normalize_fn_shapes(schema: &mut OrbitalSchema) {
    edit_bodies(schema, |td| normalize_trait_body(Arc::make_mut(td)));
    for orbital in &mut schema.orbitals {
        normalize_entity_ref_defaults(&mut orbital.entity);
        for tref in &mut orbital.traits {
            match tref {
                TraitReference::Inline(_) => {}
                TraitReference::Bound { binding, .. } => {
                    if let Some(cfg) = Arc::make_mut(binding).config.as_mut() {
                        for field in cfg.values_mut() {
                            if let Some(default) = field.default.as_mut() {
                                default.normalize_fn_shapes();
                            }
                        }
                    }
                }
                TraitReference::Reference { binding, .. } => {
                    if let Some(cfg) = binding.config.as_mut() {
                        for field in cfg.values_mut() {
                            if let Some(default) = field.default.as_mut() {
                                default.normalize_fn_shapes();
                            }
                        }
                    }
                }
            }
        }
    }
}

fn normalize_trait_body(td: &mut TraitDefinition) {
    td.state_machine.edit(|machine| {
        for p in machine.propositions_mut() {
            p.normalize_fn_shapes();
        }
        for tr in &mut machine.transitions {
            if let Some(g) = tr.guard.as_mut() {
                g.normalize_fn_shapes();
            }
            if let Some(effs) = tr.effects.as_mut() {
                for e in effs.iter_mut() {
                    e.normalize_fn_shapes();
                }
            }
        }
    });
    if let Some(ticks) = td.ticks.as_mut() {
        for tk in ticks.iter_mut() {
            if let Some(g) = tk.guard.as_mut() {
                g.normalize_fn_shapes();
            }
            for e in tk.effects.iter_mut() {
                e.normalize_fn_shapes();
            }
        }
    }
}

fn normalize_entity_ref_defaults(eref: &mut EntityRef) {
    match eref {
        EntityRef::Inline(ed) => {
            for f in &mut ed.fields {
                normalize_field_default(f);
            }
        }
        EntityRef::Extends(ere) => {
            if let Some(fields) = ere.fields.as_mut() {
                for f in fields.iter_mut() {
                    normalize_field_default(f);
                }
            }
        }
        EntityRef::Reference(_) => {}
    }
}

fn normalize_field_default(f: &mut FieldDefinition) {
    if let Some(d) = f.default.as_mut() {
        d.normalize_fn_shapes();
    }
    if let Some(items) = f.items.as_mut() {
        normalize_field_default(items);
    }
    if let Some(props) = f.properties.as_mut() {
        for p in props.values_mut() {
            normalize_field_default(p);
        }
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;
    use orbital_core_base::json_value::{from_json_value, program_document};
    use orbital_core_base::schema::sexpr::SExpression;

    fn body_json() -> serde_json::Value {
        serde_json::json!({
            "name": "Rail",
            "linkedEntity": "E",
            "description": "unique-body-marker",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "OPEN", "name": "OPEN", "id": "ev_open" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "eventId": "ev_open", "effects": [["emit", "OPEN"]] }]
            },
            "emits": [{ "event": "OPEN", "eventId": "ev_open" }]
        })
    }

    fn body() -> Arc<TraitDefinition> {
        Arc::new(from_json_value(&body_json()).expect("body"))
    }

    fn binding(wire: serde_json::Value) -> TraitBinding {
        match from_json_value::<TraitReference>(&serde_json::json!({ "body": body_json(), "binding": wire })).expect("bound") {
            TraitReference::Bound { binding, .. } => (*binding).clone(),
            _ => panic!("bound"),
        }
    }

    fn schema_of(traits: Vec<serde_json::Value>) -> OrbitalSchema {
        from_json_value(&serde_json::json!({
            "name": "P",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": traits,
                "pages": []
            }]
        }))
        .expect("schema")
    }

    fn bound(binding: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "body": body_json(), "binding": binding })
    }

    fn inline_of(schema: &OrbitalSchema, at: usize) -> Arc<TraitDefinition> {
        match &schema.orbitals[0].traits[at] {
            TraitReference::Inline(td) => Arc::clone(td),
            _ => panic!("inline"),
        }
    }

    fn configured_body_json() -> serde_json::Value {
        let mut value = body_json();
        value["config"] = serde_json::json!({ "label": { "type": "string", "default": "Open" } });
        value
    }

    fn renamed_copy_json(name: &str, id: &str) -> serde_json::Value {
        let mut value = configured_body_json();
        value["name"] = serde_json::json!(name);
        value["config"]["label"]["default"] = serde_json::json!("Add");
        value["stateMachine"]["events"] = serde_json::json!([{ "key": "ADD", "name": "ADD", "id": id }]);
        value["stateMachine"]["transitions"] = serde_json::json!([{ "from": "idle", "to": "idle", "event": "ADD", "eventId": id, "effects": [["emit", "ADD"]] }]);
        value["emits"] = serde_json::json!([{ "event": "ADD", "eventId": id }]);
        value["sourceBehavior"] = serde_json::json!({ "behavior": "std-rail", "alias": "R", "originalName": "Rail" });
        value["sourceDeclaration"] = serde_json::json!({ "traitId": "trt_rail", "fingerprint": "rail-print" });
        value
    }

    fn trait_of(value: &serde_json::Value) -> TraitDefinition {
        from_json_value(value).expect("trait")
    }

    fn bound_with(body: serde_json::Value, wire: serde_json::Value) -> (Arc<TraitDefinition>, TraitBinding) {
        match from_json_value::<TraitReference>(&serde_json::json!({ "body": body, "binding": wire })).expect("bound") {
            TraitReference::Bound { body, binding } => (body, (*binding).clone()),
            _ => panic!("bound"),
        }
    }

    fn entity_json(name: &str) -> serde_json::Value {
        serde_json::json!({ "name": name, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] })
    }

    #[test]
    fn listen_sources_retarget_trait_and_orbital_sources() {
        let mut body = body_json();
        body["listens"] = serde_json::json!([
            { "event": "PING", "source": { "kind": "trait", "trait": "Other" } },
            { "event": "PONG", "source": { "kind": "orbital", "orbital": "Up", "orbitalId": "o1", "trait": "Other" } }
        ]);
        let wire = serde_json::json!({ "listenSources": {
            "Other": { "traitName": "Prefixed", "traitId": "t1" },
            "Up.Other": { "traitName": "Deep", "orbital": "Mid" }
        } });
        let (body, binding) = bound_with(body, wire);
        assert!(!changes_nothing(&body, &binding));
        let out = instantiate(&body, &binding).expect("instantiate");
        let listens = out.listens.as_ref().expect("listens");
        assert_eq!(
            listens[0].source,
            Some(ListenSource::Trait { trait_name: "Prefixed".into(), trait_id: Some("t1".into()) })
        );
        assert_eq!(
            listens[1].source,
            Some(ListenSource::Orbital { orbital: "Mid".into(), orbital_id: None, trait_name: "Deep".into(), trait_id: None })
        );
    }

    #[test]
    fn event_scope_replaces_the_local_resolution() {
        let wire = serde_json::json!({
            "events": { "OPEN": "ADD" },
            "eventScope": { "renames": [{ "id": "ev_open", "from": "OPEN", "to": "ADD" }], "toById": { "ev_open": "ADD" }, "renamedFrom": ["OPEN"] }
        });
        let (body, binding) = bound_with(body_json(), wire);
        assert!(binding.event_scope.is_some());
        assert!(!changes_nothing(&body, &binding));
        let out = instantiate(&body, &binding).expect("instantiate");
        assert_eq!(out.state_machine.transitions[0].event, "ADD");
    }

    #[test]
    fn trait_subs_and_type_renames_are_never_a_no_op() {
        let (body, binding) = bound_with(body_json(), serde_json::json!({ "traitSubs": { "A": "B" } }));
        assert!(!changes_nothing(&body, &binding));
        assert!(instantiate(&body, &binding).is_ok());
        let (body, binding) = bound_with(body_json(), serde_json::json!({ "typeRenames": { "T": "U" } }));
        assert!(!changes_nothing(&body, &binding));
    }

    #[test]
    fn a_type_rename_retypes_the_payload_of_the_instantiated_trait() {
        let mut json = body_json();
        json["stateMachine"]["events"] = serde_json::json!([{ "key": "PICK", "payloadSchema": [{ "name": "item", "type": "[Old?]" }] }]);
        let (body, binding) = bound_with(json, serde_json::json!({ "typeRenames": { "Old": "New" } }));
        let out = instantiate(&body, &binding).expect("instantiate");
        let out = serde_json::to_value(&*out).expect("serializes");
        assert_eq!(out["stateMachine"]["events"][0]["payloadSchema"][0]["type"], "[New?]", "{out}");
    }

    #[test]
    fn type_args_land_on_the_instantiated_trait() {
        let (body, binding) = bound_with(body_json(), serde_json::json!({ "typeArgs": { "V": "string" } }));
        assert!(!changes_nothing(&body, &binding));
        let out = instantiate(&body, &binding).expect("instantiate");
        assert_eq!(out.type_args.as_ref().and_then(|a| a.get("V")).map(String::as_str), Some("string"));
    }

    #[test]
    fn source_entity_definition_is_set_by_the_binding() {
        let (body, binding) = bound_with(body_json(), serde_json::json!({ "sourceEntityDefinition": entity_json("Src") }));
        assert!(!changes_nothing(&body, &binding));
        let out = instantiate(&body, &binding).expect("instantiate");
        assert_eq!(out.source_entity_definition.as_ref().map(|e| e.name.as_str()), Some("Src"));
    }

    #[test]
    fn entity_rename_follows_into_the_source_entity_definition() {
        let mut declared = entity_json("Src");
        declared["fields"] = serde_json::json!([{ "name": "owner", "type": "relation", "relation": { "entity": "Src", "cardinality": "one" } }]);
        let mut body = body_json();
        body["sourceEntityDefinition"] = declared;
        let (body, binding) = bound_with(body, serde_json::json!({ "entities": { "Src": "Dst" } }));
        let out = instantiate(&body, &binding).expect("instantiate");
        let source = out.source_entity_definition.as_ref().expect("source");
        assert_eq!(source.name, "Dst");
        assert_eq!(source.fields[0].relation.as_ref().map(|r| r.entity.as_str()), Some("Dst"));
    }

    #[test]
    fn bind_by_diff_carries_type_args_and_source_entity_definition() {
        let body = trait_of(&body_json());
        let mut linked_json = body_json();
        linked_json["typeArgs"] = serde_json::json!({ "V": "string" });
        linked_json["sourceEntityDefinition"] = entity_json("Src");
        let linked = trait_of(&linked_json);
        let binding = bind_by_diff(&body, &linked, &mut RefusalLog::default()).expect("binding");
        assert!(binding.type_args.is_some() && binding.source_entity_definition.is_some());
        let out = instantiate(&Arc::new(body), &binding).expect("instantiate");
        assert_eq!(serde_json::to_value(&*out).unwrap(), serde_json::to_value(&linked).unwrap());
    }

    #[test]
    fn bind_by_diff_of_a_renamed_copy_reproduces_it() {
        let mut declared = configured_body_json();
        declared["sourceDeclaration"] = serde_json::json!({ "traitId": "trt_rail", "fingerprint": "rail-print" });
        let body = Arc::new(trait_of(&declared));
        let copy = trait_of(&renamed_copy_json("SideRail", "ev_add"));
        let binding = bind_by_diff(&body, &copy, &mut RefusalLog::default()).expect("binding");
        assert!(binding.event_id_renames.is_some() && binding.events.is_some() && binding.source_behavior.is_some());
        let out = instantiate(&body, &binding).expect("instantiate");
        assert_eq!(serde_json::to_value(&*out).unwrap(), serde_json::to_value(&copy).unwrap());
    }

    #[test]
    fn bind_by_diff_keeps_a_knob_that_differs_only_in_forward_source() {
        let body = trait_of(&configured_body_json());
        let mut linked = body.clone();
        for field in linked.config.as_mut().expect("config").values_mut() {
            field.forward_source = Some(SExpression::from("@config.title"));
        }
        let binding = bind_by_diff(&body, &linked, &mut RefusalLog::default()).expect("binding");
        assert!(binding.config.is_some_and(|config| config.contains_key("label")));
    }

    #[test]
    fn share_uses_shares_two_copies_of_one_body() {
        let copies = vec![renamed_copy_json("First", "ev_a"), renamed_copy_json("Second", "ev_b")];
        let mut schema = schema_of(copies.clone());
        let mut log = RefusalLog::default();
        let count = share_uses(&mut schema, &mut log).expect("share");
        assert_eq!(count, ShareCount { shared: 2, kept_inline: 0 });
        assert_eq!(log, RefusalLog::default());
        let (TraitReference::Bound { body: a, .. }, TraitReference::Bound { body: b, .. }) =
            (&schema.orbitals[0].traits[0], &schema.orbitals[0].traits[1])
        else {
            panic!("bound")
        };
        assert!(Arc::ptr_eq(a, b));
        link(&mut schema).expect("link");
        for (at, copy) in copies.iter().enumerate() {
            assert_eq!(serde_json::to_value(&*inline_of(&schema, at)).unwrap(), serde_json::to_value(trait_of(copy)).unwrap());
        }
    }

    #[test]
    fn control_a_copy_the_binding_cannot_reproduce_stays_inline() {
        let mut differs = renamed_copy_json("Second", "ev_b");
        differs["stateMachine"]["transitions"][0]["effects"] = serde_json::json!([["emit", "ADD"], ["emit", "ADD"]]);
        let mut schema = schema_of(vec![renamed_copy_json("First", "ev_a"), differs]);
        let mut log = RefusalLog::default();
        let count = share_uses(&mut schema, &mut log).expect("share");
        assert_eq!(count, ShareCount { shared: 1, kept_inline: 1 });
        assert_eq!(log.iter().map(|(key, n)| (*key, *n)).collect::<Vec<_>>(), vec![(("share_uses", ShareRefusal::DiffMismatch), 1)]);
        assert!(matches!(schema.orbitals[0].traits[1], TraitReference::Inline(_)));
    }

    #[test]
    fn an_identity_binding_returns_the_same_body() {
        let body = body();
        let same = binding(serde_json::json!({ "name": "Rail", "linkedEntity": "E" }));
        let out = instantiate(&body, &same).expect("instantiate");
        assert!(Arc::ptr_eq(&body, &out));
    }

    #[test]
    fn a_name_and_event_rename_binding_renames_only_the_copy() {
        let body = body();
        let renamed = binding(serde_json::json!({ "name": "SideRail", "events": { "OPEN": "ADD" } }));
        let out = instantiate(&body, &renamed).expect("instantiate");
        assert_eq!(out.name, "SideRail");
        assert_eq!(out.state_machine.transitions[0].event, "ADD");
        assert_eq!(out.emits.as_ref().expect("emits")[0].event, "ADD");
        assert_eq!(body.name, "Rail");
        assert_eq!(body.state_machine.transitions[0].event, "OPEN");
        assert_eq!(body.emits.as_ref().expect("emits")[0].event, "OPEN");
    }

    #[test]
    fn a_bound_reference_round_trips_and_two_uses_share_one_body() {
        let schema = schema_of(vec![bound(serde_json::json!({ "name": "First" })), bound(serde_json::json!({ "name": "Second" }))]);
        let (a, b) = match (&schema.orbitals[0].traits[0], &schema.orbitals[0].traits[1]) {
            (TraitReference::Bound { body: a, .. }, TraitReference::Bound { body: b, .. }) => (Arc::clone(a), Arc::clone(b)),
            _ => panic!("bound"),
        };
        assert!(!Arc::ptr_eq(&a, &b));
        let shared = {
            let mut schema = schema;
            let TraitReference::Bound { body, .. } = schema.orbitals[0].traits[0].clone() else { panic!("bound") };
            schema.orbitals[0].traits[1] = match schema.orbitals[0].traits[1].clone() {
                TraitReference::Bound { binding, .. } => TraitReference::Bound { body, binding },
                other => other,
            };
            schema
        };
        let text = program_document(&shared).expect("document");
        assert_eq!(text.matches("unique-body-marker").count(), 1, "{text}");
        let back: OrbitalSchema = orbital_core_base::json_value::program_from_json(text.as_bytes()).expect("read back");
        let (x, y) = match (&back.orbitals[0].traits[0], &back.orbitals[0].traits[1]) {
            (TraitReference::Bound { body: x, .. }, TraitReference::Bound { body: y, .. }) => (Arc::clone(x), Arc::clone(y)),
            _ => panic!("bound"),
        };
        assert!(Arc::ptr_eq(&x, &y));
    }

    #[test]
    fn link_is_idempotent() {
        let mut schema = schema_of(vec![bound(serde_json::json!({ "name": "First", "events": { "OPEN": "ADD" } }))]);
        link(&mut schema).expect("link");
        let once = program_document(&schema).expect("document");
        link(&mut schema).expect("link again");
        assert_eq!(once, program_document(&schema).expect("document"));
    }

    #[test]
    fn link_turns_every_bound_into_inline() {
        let mut schema = schema_of(vec![bound(serde_json::json!({ "name": "First" })), bound(serde_json::json!({ "name": "Second" }))]);
        link(&mut schema).expect("link");
        assert!(schema.orbitals[0].traits.iter().all(|t| matches!(t, TraitReference::Inline(_))));
        assert_eq!(inline_of(&schema, 0).name, "First");
        assert_eq!(inline_of(&schema, 1).name, "Second");
    }

    fn wire_of<T: serde::Serialize>(value: &T) -> serde_json::Value {
        serde_json::to_value(value).expect("serialize")
    }

    #[test]
    fn composed_renames_equal_instantiating_twice() {
        let inner = binding(serde_json::json!({
            "name": "NoteView",
            "events": { "OPEN": "SHOW" },
            "eventIdRenames": { "ev_open": "ev_show" },
            "entities": { "E": "Note" }
        }));
        let outer = binding(serde_json::json!({
            "name": "FirstNoteView",
            "events": { "SHOW": "FIRST_SHOW", "CLOSE": "FIRST_CLOSE" },
            "eventIdRenames": { "ev_show": "ev_first" },
            "entities": { "Note": "FirstNote", "Other": "FirstOther" }
        }));
        let composed = compose(&inner, &outer).expect("composes");
        let once = instantiate(&body(), &composed).expect("composed");
        let twice = instantiate(&instantiate(&body(), &inner).expect("inner"), &outer).expect("outer");
        assert_eq!(wire_of(&*once), wire_of(&*twice));
        assert_eq!(once.name, "FirstNoteView");
        assert_eq!(once.linked_entity.as_deref(), Some("FirstNote"));
        let events = once.state_machine.events.as_deref().expect("events");
        assert_eq!(events[0].key.as_str(), "FIRST_SHOW");
    }

    #[test]
    fn compose_refuses_what_it_cannot_express() {
        let inner = binding(serde_json::json!({ "config": { "label": { "type": "string", "default": "Add" } } }));
        let outer = binding(serde_json::json!({ "name": "Renamed" }));
        assert!(compose(&inner, &outer).is_none());
        let scoped = binding(serde_json::json!({
            "events": { "OPEN": "ADD" },
            "eventScope": { "renames": [{ "id": "ev_open", "from": "OPEN", "to": "ADD" }], "toById": { "ev_open": "ADD" }, "renamedFrom": ["OPEN"] }
        }));
        assert!(compose(&scoped, &outer).is_none());
    }

    fn one_body_twice() -> OrbitalSchema {
        let mut schema = schema_of(vec![bound(serde_json::json!({ "name": "First" })), bound(serde_json::json!({ "name": "Second" }))]);
        let TraitReference::Bound { body, .. } = schema.orbitals[0].traits[0].clone() else { panic!("bound") };
        if let TraitReference::Bound { body: second, .. } = &mut schema.orbitals[0].traits[1] {
            *second = body;
        }
        schema
    }

    fn body_of(schema: &OrbitalSchema, at: usize) -> Arc<TraitDefinition> {
        match &schema.orbitals[0].traits[at] {
            TraitReference::Bound { body, .. } => Arc::clone(body),
            _ => panic!("bound"),
        }
    }

    #[test]
    fn an_edit_that_changes_nothing_keeps_the_use_bound() {
        let mut schema = one_body_twice();
        edit_linked(&mut schema.orbitals[0].traits[0], |td| assert_eq!(td.name, "First")).expect("edit");
        assert!(matches!(schema.orbitals[0].traits[0], TraitReference::Bound { .. }));
    }

    #[test]
    fn an_edit_that_changes_a_use_makes_only_that_use_inline() {
        let mut schema = one_body_twice();
        edit_linked(&mut schema.orbitals[0].traits[0], |td| Arc::make_mut(td).description = Some("changed".into())).expect("edit");
        assert_eq!(inline_of(&schema, 0).description.as_deref(), Some("changed"));
        assert_eq!(inline_of(&schema, 0).name, "First");
        assert!(matches!(schema.orbitals[0].traits[1], TraitReference::Bound { .. }));
        assert_eq!(body_of(&schema, 1).description.as_deref(), Some("unique-body-marker"));
    }

    #[test]
    fn a_body_edit_runs_once_per_shared_body_and_both_uses_keep_sharing_it() {
        let mut schema = one_body_twice();
        let mut runs = 0;
        edit_bodies(&mut schema, |td| {
            runs += 1;
            Arc::make_mut(td).description = Some("edited".into());
        });
        assert_eq!(runs, 1);
        assert!(Arc::ptr_eq(&body_of(&schema, 0), &body_of(&schema, 1)));
        assert_eq!(body_of(&schema, 0).description.as_deref(), Some("edited"));
    }

    #[test]
    fn an_events_rename_of_an_emit_knob_binds_and_links_to_the_override_copy() {
        let mut value = body_json();
        value["config"] = serde_json::json!({ "action": { "type": "event", "default": "ACTION" } });
        value["stateMachine"]["events"] = serde_json::json!([
            { "key": "CLICK", "name": "CLICK", "id": "ev_click" },
            { "key": "ACTION", "name": "ACTION", "id": "ev_action" }
        ]);
        value["stateMachine"]["transitions"] = serde_json::json!([{
            "from": "idle", "to": "idle", "event": "CLICK", "eventId": "ev_click",
            "effects": [["emit", "@config.action"]]
        }]);
        value["emits"] = serde_json::json!([{ "event": "@config.action" }]);
        let entity_ids: IndexMap<String, String> = IndexMap::default();
        for (to, call_site) in [("SAVE", None), ("DELETE", None), ("DELETE", Some("ACTION"))] {
            let mut wire = serde_json::json!({ "events": { "ACTION": to } });
            if let Some(knob) = call_site {
                wire["config"] = serde_json::json!({ "action": { "type": "event", "default": knob } });
            }
            let (body, binding) = bound_with(value.clone(), wire);
            let bound_binding = overrides::bind_deferred_use(&body, binding.clone(), &entity_ids, &mut RefusalLog::default()).expect("binds");
            let linked = instantiate(&body, &bound_binding).expect("instantiates");
            let mut copy = (*body).clone();
            let events: IndexMap<String, String> = [("ACTION".to_string(), to.to_string())].into_iter().collect();
            let edits = overrides::Overrides {
                config: binding.config.as_ref(),
                events: Some(&events),
                defer_config_subst: true,
                ..overrides::Overrides::new(&entity_ids)
            };
            overrides::apply_overrides_to_trait(&mut copy, &edits).expect("overrides");
            assert_eq!(serde_json::to_value(&*linked).unwrap(), serde_json::to_value(&copy).unwrap());
            let knob = linked.config.as_ref().and_then(|c| c.get("action")).and_then(|f| f.default.clone());
            assert_eq!(knob, Some(orbital_core_base::schema::SExpression::string(to.to_string())));
        }
    }

    #[test]
    fn a_baking_binding_links_to_what_the_overrides_routine_bakes() {
        let mut value = body_json();
        value["config"] = serde_json::json!({
            "x": { "type": "string", "default": "Open" },
            "slot": { "type": "trait", "default": "@trait.Panel" }
        });
        value["stateMachine"]["transitions"] = serde_json::json!([{
            "from": "idle", "to": "idle", "event": "OPEN", "eventId": "ev_open",
            "guard": ["if", "@config.slot", true, false],
            "effects": [["set", "@entity.title", "@config.x"]]
        }]);
        let body: Arc<TraitDefinition> = Arc::new(from_json_value(&value).expect("body"));
        let wire = serde_json::json!({ "config": { "x": { "type": "string", "default": "Close" } }, "bake": true });
        let bound = match from_json_value::<TraitReference>(&serde_json::json!({ "body": value, "binding": wire })).expect("bound") {
            TraitReference::Bound { binding, .. } => (*binding).clone(),
            _ => panic!("bound"),
        };
        assert_eq!(bound.bake, Some(true));
        let baked = instantiate(&body, &bound).expect("instantiates");
        let mut copy = (*body).clone();
        let no_ids = IndexMap::default();
        let edits = overrides::Overrides { config: bound.config.as_ref(), ..overrides::Overrides::new(&no_ids) };
        overrides::apply_overrides_to_trait(&mut copy, &edits).expect("overrides");
        let baked_json = serde_json::to_value(&*baked).expect("serializes");
        assert_eq!(baked_json, serde_json::to_value(&copy).expect("serializes"));
        let text = baked_json.to_string();
        assert!(text.contains("Close") && !text.contains("@config.x"), "{text}");
    }

    #[test]
    fn a_call_site_listen_reads_the_uses_knob_when_the_use_is_a_copy() {
        let mut value = body_json();
        value["config"] = serde_json::json!({ "keys": { "type": "[string]", "default": ["a"] } });
        let wire = serde_json::json!({
            "config": { "keys": { "type": "[string]", "default": ["b"] } },
            "listens": [{ "event": "PING", "triggers": "OPEN", "source": { "kind": "any" },
                          "payloadMapping": { "k": "@config.keys" } }],
            "bake": true
        });
        let (body, binding) = bound_with(value, wire);
        let no_ids = IndexMap::default();
        let copy = |defer_config_subst: bool| {
            let mut keep = |_: &mut TraitDefinition| {};
            let mut cx = InstantiateContext { entity_ids: &no_ids, defer_config_subst, declared_types: None, after_overrides: &mut keep };
            let (td, _) = instantiate_in(Arc::clone(&body), &binding, &mut cx).expect("copies");
            serde_json::to_value(&td.listens).expect("serializes")
        };
        let baked = copy(false);
        assert!(!baked.to_string().contains("@config.keys"), "{baked}");
        let linked = instantiate(&body, &binding).expect("instantiates");
        assert_eq!(baked, serde_json::to_value(&linked.listens).expect("serializes"));
        assert!(copy(true).to_string().contains("@config.keys"), "control: a deferred load leaves the read");
    }
}
