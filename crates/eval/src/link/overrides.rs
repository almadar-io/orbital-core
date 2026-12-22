//! The per-use override routine: the edits a use's binding makes to the trait it stands for (rebinds, renames,
//! config folds, `@config` substitution), beside `instantiate`.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::{RefusalLog, ShareRefusal};
use super::override_fold::{canonicalize_unbound_trait_override, fold_call_site_knob, resolve_config_ref_emit_names};
use crate::evaluator::{parse_iso, IsoShape};
use orbital_core_base::collections::IndexMap;
use orbital_core_base::schema::instantiate::{
    rename_entities_in_trait, rename_events_in_trait, resolve_event_scope_renames, rewrite_entity_fields_in_trait,
    rewrite_entity_ref_ids, rewrite_trait_expressions, InstantiateError,
};
use orbital_core_base::schema::{
    ConfigField, ConfigProvenanceRecord, FieldDefinition, FieldType, PayloadField, SExpression,
    TraitBinding, TraitDefinition,
};
use std::collections::{BTreeMap, HashMap, HashSet};

/// What a use's overrides refuse.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LinkError {
    #[error(
        "Trait '{trait_name}' wires config knob '{knob}' from a source of type `{wired}`, but the knob is declared `{declared}`"
    )]
    ConfigWiringTypeMismatch { trait_name: String, knob: String, wired: String, declared: String },

    #[error(
        "Trait '{trait_name}' keeps config knob '{knob}' typed `unknown` after inlining; a call-site value takes the callee knob's declared type, so the callee must declare one"
    )]
    UnstampedConfigKnob { trait_name: String, knob: String },

    #[error("{0:?}")]
    Instantiate(InstantiateError),
}

impl From<InstantiateError> for LinkError {
    fn from(error: InstantiateError) -> Self {
        LinkError::Instantiate(error)
    }
}

/// A `ConfigField.field_type` tag normalized to the vocabulary
/// `set_value_type_compatible` speaks. That predicate's vocabulary targets
/// entity/struct field types (`string`/`number`/`money`/`node`/PascalCase
/// names/…); a handful of config-knob-specific tags are STRINGS at the
/// binding level but aren't in that vocabulary — `event`/`slot`/`pattern`/
/// `icon`/`component`/`secret`/`asset` (mirrors `check_primitive_shape`'s own
/// `type_tag` handling below, and `FieldType::Slot | FieldType::Pattern |
/// FieldType::Event => BindingType::String` in the render-ui binding
/// resolver). `None` defers entirely for a handful of tags this file has no
/// static opinion on (an unresolved `@trait.X`-only tag, or a generic form
/// like `Map<string,string>`) — permissive by design, matching this file's
/// posture of skipping opaque types it doesn't know how to validate.
pub fn config_declared_kind(field_type: &str) -> Option<&str> {
    match field_type {
        "event" | "field" | "slot" | "pattern" | "icon" | "component" | "secret" | "asset" => Some("string"),
        "int" | "float" => Some("number"),
        width if orbital_core_base::num_width::NumWidth::from_name(width).is_some() => Some("number"),
        "trait" => None,
        // `Map K V` is a real dictionary type, not an opaque generic: it lowers
        // to a `Map<K,V>` tag with the VALUE shape in `items`, and codegen
        // emits `Record<K,V>`. Reporting it as `object` lets a bound
        // `@entity.X` be type-compared (an object/json binding fits, a string
        // does not) instead of opting out of the check entirely. Guarded on
        // the `Map<` PREFIX, never `contains("Map")` — `[MapViewMarkersItem]`
        // is an array of a struct that merely starts with those letters.
        s if s.starts_with("Map<") => Some("object"),
        s if s.contains('<') => None,
        other => Some(other),
    }
}

/// Whether a declared type is a list whose items may differ in kind: a list of a union, of `SExpr` or of `trait` nodes.
pub fn needs_declaration(ty: &orbital_core_base::ir::OirType) -> bool {
    use orbital_core_base::ir::OirType;
    use orbital_core_base::signature::unwrap_optional;
    match unwrap_optional(ty) {
        OirType::Array { inner } => matches!(unwrap_optional(inner), OirType::Union { .. } | OirType::SExpr | OirType::Trait),
        _ => false,
    }
}

/// Names the entity in every `@entity(<knob>)` record and relation of a definition tree, through `named`.
pub fn name_knob_records(def: &mut FieldDefinition, named: &dyn Fn(&Option<String>) -> Option<String>) {
    if let Some(name) = named(&def.record) {
        def.record = Some(name);
    }
    if let Some(relation) = def.relation.as_mut() {
        if let Some(name) = named(&Some(relation.entity.clone())) {
            relation.entity = name;
        }
    }
    if let Some(item) = def.items.as_deref_mut() {
        name_knob_records(item, named);
    }
    if let Some(additional) = def.additional_properties.as_deref_mut() {
        name_knob_records(additional, named);
    }
    for member in def.properties.iter_mut().flat_map(|p| p.values_mut()) {
        name_knob_records(member, named);
    }
}

/// Whether a wired source of kind `source` fits a knob declared `target`: a union alias of the declaring atom
/// is resolved in that atom's own types, everything else goes straight to the one type relation.
fn wired_source_fits_knob(
    target: &str,
    source: &str,
    declared_types: Option<&BTreeMap<String, Vec<PayloadField>>>,
) -> bool {
    use orbital_core_base::type_compat::{
        parse_compat_type, set_value_type_compatible, sub_compat, CompatType,
    };
    let union = declared_types
        .and_then(|types| types.get(target))
        .and_then(|members| orbital_core_base::ir::types::declared_alias_shape(members).ok())
        .filter(|shape| matches!(shape, orbital_core_base::ir::types::OirType::Union { .. }));
    match union {
        Some(shape) => sub_compat(&parse_compat_type(source), &CompatType::Ty(shape))
            .is_some_and(|c| !c.requires_cast()),
        None => set_value_type_compatible(target, source),
    }
}

/// The edits one use makes to the trait it stands for.
pub struct Overrides<'a> {
    pub linked_entity: Option<&'a String>,
    // Consumer-scope entity name → dual-carry id map. When a `linked_entity`
    // rebind rewrites the trait's `linkedEntity` NAME, the id sibling
    // (`linked_entity_id`) MUST be rewritten in the same operation to the id of
    // the rebind target in the consumer arena — otherwise the cloned trait keeps
    // the SOURCE file's entity id, which resolves to no node in the composed
    // schema (`ORB_ID_UNKNOWN_REF`). Empty map = no id remap (test / legacy
    // id-free callers); an unresolved target clears the id (justified: the
    // rebind target is not a node in the composed graph — a dangling foreign id
    // is never the right carry).
    pub entity_ids: &'a IndexMap<String, String>,
    pub config: Option<&'a IndexMap<String, ConfigField>>,
    pub name: Option<&'a str>,
    pub events: Option<&'a IndexMap<String, String>>,
    // Per-key `@entity.<old>` → `@entity.<new>` field rename map. Mirrors
    // `events`: rewrites every entity-field read inside the resolved trait so a
    // DATA field the trait reads is satisfied by a differently-named field on
    // the rebind target. Also rewrites the trait's `entity_contract.requires`.
    pub fields: Option<&'a IndexMap<String, String>>,
    // When true, fold call-site config overrides into the trait's declared
    // `config[k].default` (so they carry forward) but DO NOT substitute the
    // `@config.X` strings in the state machine. Used when resolving an import,
    // so a downstream consumer can still override those bindings. When false
    // (top-level target), the `@config.X` strings are baked to their effective
    // values as before.
    pub defer_config_subst: bool,
    pub declared_types: Option<&'a BTreeMap<String, Vec<PayloadField>>>,
}

impl<'a> Overrides<'a> {
    /// No edits, baking `@config`.
    pub fn new(entity_ids: &'a IndexMap<String, String>) -> Self {
        Overrides {
            linked_entity: None,
            entity_ids,
            config: None,
            name: None,
            events: None,
            fields: None,
            defer_config_subst: false,
            declared_types: None,
        }
    }
}

pub fn apply_overrides_to_trait(
    trait_def: &mut TraitDefinition,
    overrides: &Overrides<'_>,
) -> Result<OverrideOutcome, LinkError> {
    let original_name = trait_def.name.clone();
    // 1. Direct name rename — applied first so all subsequent operations
    //    refer to the final name in any error messages.
    if let Some(new_name) = overrides.name {
        if new_name != trait_def.name {
            trait_def.name = new_name.to_string();
        }
    }
    let entity_ids = overrides.entity_ids;
    rebind_entities(trait_def, overrides.linked_entity, entity_ids);

    // 3. Build the event substitution map directly from the caller args.
    //    Empty entries (or self-mapped no-ops) are pruned to keep the walker
    //    from doing redundant work.
    let event_subs = live_subs(overrides.events);
    // 3b. Build the entity-field rename map. Each `from → to` rewrites the
    //     trait's `@entity.<from>` reads (and `(set @entity.<from> ...)`) to
    //     `@entity.<to>` so a renamed DATA field on the rebind target satisfies
    //     the read. Self-mapped no-ops and empty entries are pruned.
    let field_subs = live_subs(overrides.fields);
    // Before the config snapshot, so field-named knob defaults substitute renamed into bodies.
    rewrite_entity_fields_in_trait(trait_def, &field_subs);
    super::rewrite_persist_keys(trait_def, &field_subs);

    let tagged_config = retag_callsite_captures(trait_def, overrides.config);
    let config = tagged_config.as_ref();

    // 3c. Build the effective config map (key → concrete SExpression value)
    //     EARLY — same precedence `effective_config` always uses (declared
    //     defaults, then call-site overrides) — and resolve any
    //     `@config.<knob>` emit-name reference to its concrete literal
    //     BEFORE the event-key rename pass below (step 5). Pinned contract:
    //     `events: {...}` renames target the RESOLVED emit name (e.g.
    //     ButtonRender's `emits { @config.action -> ... }` resolves to its
    //     declared default "ACTION", and a call-site `events: {ACTION:
    //     UPGRADE_WIDGET}` renames THAT). Resolving first means the later
    //     `rewrite_trait_event_fields` walk (which matches `event_subs`
    //     keys against the trait's declared event names) sees "ACTION", not
    //     the still-raw "@config.action" token. Gated the same as the body
    //     substitution below: a deferred import load leaves the reference
    //     live for the downstream consumer's own resolution pass.
    follow_own_name_in_event_knobs(trait_def, &original_name, &event_subs);
    let mut effective_config = declared_effective_config(trait_def, config);
    retarget_entity_knobs(trait_def, &effective_config, entity_ids);
    // Fold an `events:` rename of a `@config.<knob>` emit name into BOTH the
    // knob's `effective_config` entry (so the step-6 body substitution emits
    // the final name everywhere `@config.<knob>` is read) AND the knob's
    // DECLARED default. The declared default is the only carrier that
    // survives a deferred import load: there the structural resolution below
    // is gated off (emits stay raw `@config.<knob>` for the consumer's own
    // pass) and the step-5 rename walk matches nothing against the raw
    // token, so without this fold the rename is silently dropped and every
    // consumer's button emits the raw pattern slot
    // (S-EVENTS-RENAME-LOST-WHEN-AN-ATOM-IS-IMPORTED).
    for (knob, renamed) in orbital_core_base::schema::instantiate::fold_emit_knob_renames(
        trait_def,
        Some(&effective_config),
        &event_subs,
    ) {
        effective_config.insert(knob.as_str().into(), renamed);
    }

    // 6. Phase 3.A: Substitute `@config.<param>` bindings with concrete
    //    SExpression values supplied by the caller. Unlike entity/event
    //    substitution (which only rewrites strings), config substitution can
    //    replace a whole node with an arbitrary SExpression (array, object,
    //    number, bool, null). The walk runs AFTER the identifier pass so
    //    any `@config.X` that references a renamed entity is still
    //    referenced by the entity rewriter's output (though in practice
    //    `@config.X` is a flat key so entity renames don't interact).
    //
    //    Missing params are left as-is — the downstream binding validator
    //    will flag unresolved `@config.X` so composers see a clean error.
    // Merge call-site config overrides with the atom's declared config-field
    // defaults so that `@config.X` references for params the molecule didn't
    // override still resolve to a concrete literal at compile time. Without
    // this, server-side codegen falls back to `user?.X` (no UserContext.X
    // exists) and trips TS2339; client-side falls back to `mergedConfig?.X`
    // which works at runtime but loses constant-fold opportunities. Merging
    // keeps both paths consistent and prunes dead branches via the eq-fold.
    // `effective_config` (key → concrete SExpression value, declared
    // defaults overridden by call-site values) was already built in step 3c
    // above — reused here for the body substitution below.
    //
    // Wrap string-headed array values bound for literal-array slots in the
    // `list` constructor so they are never mis-read as S-expression calls
    // (see `mark_literal_list_in_place`). Type-directed off each slot's
    // declared `field_type`.
    mark_effective_lists(trait_def, &mut effective_config);
    if let Some(cfg) = config {
        fold_call_site_config(trait_def, cfg, overrides.declared_types)?;
    }

    // Declared `@typeWhen` payload-field conditionals (§61 OPEN 1's
    // replacement): the GAP-AG-VALUE-DRIFT fold just above already baked the
    // call site's resolved override into `trait_def.config[<knob>].default`,
    // so this is the first point where a condition's knob value is knowable.
    apply_payload_type_conditionals(trait_def);

    // The `event`-TYPED twin of the step-3c emit-driven fold (gap #30/C1
    // root fix): a knob declared `: event` holds an event-name REFERENCE,
    // so an `events:` rename must rewrite its settled value the same way it
    // rewrites the trait's own event keys — the emit-driven fold can't see
    // these (nothing in `emits` points at the knob; the value is read from
    // a render prop). Runs AFTER the GAP-AG-VALUE-DRIFT merge above so a
    // call-site override spelling the canonical (pre-rename) name is folded
    // too, not clobbered back; before the fold, only the NEW-name spelling
    // validated (probe 2026-08-30 A/B/C). Dual-write like step 3c:
    // `effective_config` for the body substitution below, the DECLARED
    // default as the carrier that survives serialization.
    if !event_subs.is_empty() {
        fold_event_knob_renames(trait_def, &event_subs, &mut effective_config);
        fold_event_member_renames(trait_def, &event_subs, &mut effective_config);
    }
    // After the knob folds above, which read the unrenamed defaults.
    let event_scope = resolve_event_scope_renames([&*trait_def], &event_subs)?;
    let mut own_name: IndexMap<String, String> = IndexMap::default();
    if trait_def.name != original_name {
        own_name.insert(original_name.clone(), trait_def.name.clone());
    }
    rename_events_in_trait(trait_def, &event_subs, &own_name, &event_scope)?;

    Ok(if overrides.defer_config_subst {
        OverrideOutcome::default()
    } else {
        bake_config(trait_def, &effective_config)
    })
}

/// The entries of a rename map that change a name.
fn live_subs(map: Option<&IndexMap<String, String>>) -> IndexMap<String, String> {
    map.into_iter()
        .flatten()
        .filter(|(from, to)| from != to && !from.is_empty() && !to.is_empty())
        .map(|(from, to)| (from.clone(), to.clone()))
        .collect()
}

fn rebind_entities(
    trait_def: &mut TraitDefinition,
    linked_entity: Option<&String>,
    entity_ids: &IndexMap<String, String>,
) {
    // 2. Build the entity substitution map. The `linked_entity` arg means
    //    "the atom thinks its canonical entity is X; rebind it to Y". The
    //    pre-existing `trait_def.linked_entity` IS the from-key.
    let mut entity_subs: IndexMap<String, String> = IndexMap::default();
    // Secondary (non-`linked_entity`) positional references this trait
    // carries — independent of whether `linked_entity` itself changes here —
    // that already name an id the CONSUMER's own roster knows under a
    // different name. Inserted FIRST so a genuine `linked_entity` delta
    // below still wins on an overlapping key (it never should: a secondary
    // reference and the primary bound entity carry different ids by
    // construction, but the ordering keeps the primary rebind authoritative
    // if that ever changes).
    for (from, to) in consumer_known_entity_rebind_subs(trait_def, entity_ids) {
        entity_subs.insert(from, to);
    }
    if let Some(new_entity) = linked_entity {
        // V4 leverage-ids (id-primary, name-fallback): recover any stale
        // token name the `entity_ref_ids` side-map ties to this trait's bound
        // entity id, so a token that kept its OLD name after the bound entity
        // declaration was renamed is still rebound to `new_entity`. Inserted
        // FIRST so the name-derived `orig` mapping below can override on the
        // exact-name key (same value anyway); absent side-map = empty = the
        // name path is unchanged.
        for (from, to) in stale_entity_rebind_subs(trait_def, new_entity) {
            entity_subs.insert(from, to);
        }
        if let Some(orig) = trait_def.linked_entity.clone() {
            if &orig != new_entity {
                entity_subs.insert(orig, new_entity.clone());
            }
        }
        trait_def.linked_entity = Some(new_entity.clone());
        // Keep the dual-carry id sibling in lockstep with the rebound name.
        trait_def.linked_entity_id = entity_ids.get(new_entity).cloned();
    }
    // Keep `entity_ref_ids` in lockstep with the rebind too: every stale
    // key `entity_subs` just resolved (whether from the direct
    // `linked_entity` rename or a recovered stale-token entry) must key the
    // REBOUND name and carry that entity's CURRENT id (`entity_ids`), not
    // the atom's original id — same rule the orbital-import splice enforces
    // in `phases/inline/orbital.rs::rename_entities_in_trait`.
    // Runs BEFORE step 3c snapshots `trait_def.config` defaults into `effective_config`, so the
    // `@config.<knob>` body substitution at step 6 never bakes in a pre-rebind name.
    rename_entities_in_trait(trait_def, &entity_subs, entity_ids);
    rewrite_entity_ref_ids(trait_def, &entity_subs, entity_ids);
}

/// The call-site config with each payload capture tagged against the knob's local payload fields.
fn retag_callsite_captures(
    trait_def: &TraitDefinition,
    config: Option<&IndexMap<String, ConfigField>>,
) -> Option<IndexMap<String, ConfigField>> {
    // 3b'. Call-site payload capture — SCOPE-AWARE. A `@payload.<field>` in this
    //      reference's call-site config is a capture from the COMPOSING effect's
    //      event ONLY when the child's own transition that renders the bound knob
    //      does not itself declare `<field>`. A render-ui body knob the child
    //      renders in its own data-load transition (e.g. `galleryBodyContent`
    //      under `BrowseItemLoaded { data }`) resolves `@payload.data` locally —
    //      blanket-tagging it `@callsitePayload` mis-validated it against the
    //      wrapper's events (G-RUI-CALLSITE-PAYLOAD-OVERRIDE). `retag_callsite_payload`
    //      re-derives the tag per field from `local_payload_fields_for_knob`,
    //      idempotent and source-agnostic (a lower-time eager tag, a baked/
    //      untagged `.orb`, both converge). The capture then flows into
    //      `effective_config` + the folded declared default below, and
    //      `contains_callsite_payload` (step 6) keeps a still-captured knob out
    //      of the child body.
    config.map(|c| {
        c.iter()
            .map(|(k, cf)| {
                let mut cf = cf.clone();
                if let Some(default) = cf.default.as_mut() {
                    let local = local_payload_fields_for_knob(trait_def, k);
                    orbital_core_base::schema::retag_callsite_payload(default, &local);
                }
                (k.clone(), cf)
            })
            .collect()
    })
}

/// An `event` knob addressing the atom's OWN trait (`PageWatch.ITEM_FOUND`)
/// follows the rename and the event renames before `@config` reaches effects.
fn follow_own_name_in_event_knobs(
    trait_def: &mut TraitDefinition,
    original_name: &str,
    event_subs: &IndexMap<String, String>,
) {
    if trait_def.name != original_name {
        let new_name = trait_def.name.clone();
        orbital_core_base::schema::instantiate::map_config_event_addresses(trait_def, &mut |event, source| {
            let orbital_core_base::schema::ListenSource::Trait { trait_name, .. } = source else {
                return None;
            };
            if *trait_name != original_name {
                return None;
            }
            let event = event_subs
                .get(event)
                .cloned()
                .unwrap_or_else(|| event.to_string());
            Some((
                event,
                orbital_core_base::schema::ListenSource::Trait {
                    trait_name: new_name.clone(),
                    trait_id: None,
                },
            ))
        });
    }
}

/// A call-site override of an `entity`-typed knob retargets every effect that names `@config.<knob>`; the
/// `entity_ref_ids` side-map still carries the knob DEFAULT's entity, which names no node in the consumer's
/// program. Follow the override like a rebind: the old key goes, the override's entity joins under its current id.
fn retarget_entity_knobs(
    trait_def: &mut TraitDefinition,
    effective_config: &orbital_core_base::schema::SObject,
    entity_ids: &IndexMap<String, String>,
) {
    let knob_retargets: IndexMap<String, String> = trait_def
        .config
        .as_ref()
        .map(|declared| {
            declared
                .iter()
                .filter(|(_, field)| field.field_type == "entity")
                .filter_map(|(knob, field)| {
                    let SExpression::String(default) = field.default.as_ref()? else {
                        return None;
                    };
                    let SExpression::String(chosen) = effective_config.get(knob)? else {
                        return None;
                    };
                    (chosen != default).then(|| (default.to_string(), chosen.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    if !knob_retargets.is_empty() {
        let mut refs = trait_def.entity_ref_ids.take().unwrap_or_default();
        for (default, chosen) in &knob_retargets {
            if refs.shift_remove(default).is_some() {
                if let Some(id) = entity_ids.get(chosen) {
                    refs.insert(chosen.clone(), id.clone());
                }
            }
        }
        trait_def.entity_ref_ids = (!refs.is_empty()).then_some(refs);
    }
}

/// Folds the call site's config block into the trait's declared config schema.
fn fold_call_site_config(
    trait_def: &mut TraitDefinition,
    cfg: &IndexMap<String, ConfigField>,
    declared_types: Option<&BTreeMap<String, Vec<PayloadField>>>,
) -> Result<(), LinkError> {
    // GAP-AG-VALUE-DRIFT: fold call-site overrides AND annotations into the
    // atom's declared config schema so the inlined trait carries the
    // organism's intent end-to-end. For each call-site `ConfigField`:
    //   - `default` → replaces the atom's declared default (existing
    //     behaviour); `forwarded_from` rides along with it (a resolved
    //     forward's provenance, or `None` for a plain concrete override —
    //     either way it replaces whatever the atom's own declared field
    //     carried, since `default` itself just changed); so does
    //     `nested_forwarded_from` (G-CROSS-024).
    //   - `label`/`description`/`synonyms`/`tier` when `Some` → overwrite
    //     the atom's declared value (organism wins). This is the NEW behaviour
    //     for annotated call-site entries; plain wiring entries (no annotations)
    //     are unchanged.
    if let Some(declared) = trait_def.config.as_mut() {
        for (k, cf) in cfg.iter() {
            if let Some(field) = declared.get_mut(k) {
                check_wired_knob(&trait_def.name, k, cf, field, declared_types)?;
                fold_call_site_knob(field, cf);
            }
        }
    }
    if let Some(declared) = trait_def.config.as_ref() {
        refuse_unstamped_knobs(&trait_def.name, cfg, declared)?;
    }
    // A reference's config block can DECLARE a brand-new knob rather
    // than override one of the wrapped trait's (e.g. an alias trait
    // adding its own `steps : [StepSpec] = [...]`). Those entries have
    // no match in `declared` above (the wrapped trait never declared
    // them) and are structurally a declaration, not a plain wiring
    // value — insert them so the resolved trait carries them as its
    // OWN declared config. This is what makes the alias's knob surface
    // visible to any downstream call site that references the ALIAS
    // (not the wrapped trait): the E1 unknown-call-site-key check reads
    // `trait_def.config` off whatever `ctx.get_trait` resolves.
    for (k, cf) in cfg.iter() {
        let already_declared = trait_def.config.as_ref().is_some_and(|m| m.contains_key(k));
        if !already_declared && cf.is_declaration_form() {
            trait_def
                .config
                .get_or_insert_with(IndexMap::default)
                .insert(k.clone(), cf.clone());
        }
    }
    Ok(())
}

/// A wired call-site knob's source kind must fit the declared knob.
fn check_wired_knob(
    trait_name: &str,
    knob: &str,
    wired: &ConfigField,
    declared: &ConfigField,
    declared_types: Option<&BTreeMap<String, Vec<PayloadField>>>,
) -> Result<(), LinkError> {
    if !wired.wired {
        return Ok(());
    }
    let (Some(source), Some(target)) = (
        config_declared_kind(&wired.field_type).filter(|_| wired.field_type != "unknown"),
        config_declared_kind(&declared.field_type),
    ) else {
        return Ok(());
    };
    if wired_source_fits_knob(target, source, declared_types) {
        return Ok(());
    }
    Err(LinkError::ConfigWiringTypeMismatch {
        trait_name: trait_name.to_string(),
        knob: knob.to_string(),
        wired: wired.field_type.clone(),
        declared: declared.field_type.clone(),
    })
}

fn refuse_unstamped_knobs(
    trait_name: &str,
    call_site: &IndexMap<String, ConfigField>,
    declared: &IndexMap<String, ConfigField>,
) -> Result<(), LinkError> {
    match call_site
        .keys()
        .find(|knob| declared.get(*knob).is_some_and(|field| field.field_type == "unknown"))
    {
        Some(knob) => Err(LinkError::UnstampedConfigKnob { trait_name: trait_name.to_string(), knob: knob.clone() }),
        None => Ok(()),
    }
}

/// Renames the settled value of every `: event` knob.
fn fold_event_knob_renames(
    trait_def: &mut TraitDefinition,
    event_subs: &IndexMap<String, String>,
    effective_config: &mut orbital_core_base::schema::SObject,
) {
        // A-UNIFY: a DEFINER knob's value CREATES the event name — it is
        // never a reference into the event set, so a call-site `events:`
        // rename must not fold onto it (that would rewrite the DEFINITION,
        // not a reference to it).
        let definer_knobs = orbital_core_base::schema::definer_knobs_for_trait(trait_def);
        let event_knob_renames: Vec<(String, String)> = trait_def
            .config
            .as_ref()
            .map(|cfg| {
                cfg.iter()
                    .filter(|(knob, field)| {
                        field.field_type == "event" && !definer_knobs.contains(knob.as_str())
                    })
                    .filter_map(|(knob, field)| {
                        let current = match field.default.as_ref() {
                            Some(SExpression::String(s)) if !s.is_empty() => s,
                            _ => match effective_config.get(knob) {
                                Some(SExpression::String(s)) if !s.is_empty() => s,
                                _ => return None,
                            },
                        };
                        let renamed = event_subs.get(current.as_str())?;
                        Some((knob.clone(), renamed.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (knob, renamed) in event_knob_renames {
            effective_config.insert(knob.as_str().into(), SExpression::string(renamed.clone()));
            if let Some(cfg) = trait_def.config.as_mut() {
                if let Some(field) = cfg.get_mut(&knob) {
                    field.default = Some(SExpression::string(renamed));
                }
            }
        }
}

/// Renames the `event`-typed members of every knob's settled value.
fn fold_event_member_renames(
    trait_def: &mut TraitDefinition,
    event_subs: &IndexMap<String, String>,
    effective_config: &mut orbital_core_base::schema::SObject,
) {
        // The STRUCT-MEMBER twin of the scalar fold above: a knob declared
        // `[RecordAction]` whose element schema types a member `event` holds
        // event-name REFERENCES in exactly the same sense. The effect walk in
        // step 4 cannot reach them — a render-ui node forwards the prop as the
        // STRING `"@config.actions"` and the literal array lives here — so
        // without this an authored `events { EDIT: … }` renamed the trait's
        // transitions and emits while its own action buttons kept firing the
        // pre-rename keys, and nothing handled them
        // (SCAN-DETAIL-PANEL-ACTIONS-UNTAGGED-1).
        //
        // Same dual-write as above: `effective_config` drives the step-6 body
        // substitution, the DECLARED default is the carrier that survives a
        // deferred import load. Definer knobs are irrelevant here — a struct
        // member can never sit in a definer position, so it is always a
        // reference.
        let member_folds: Vec<(String, SExpression)> = trait_def
            .config
            .as_ref()
            .map(|cfg| {
                cfg.iter()
                    .filter_map(|(knob, field)| {
                        let items = field.items.as_deref()?;
                        let mut value = effective_config
                            .get(knob)
                            .cloned()
                            .or_else(|| field.default.clone())?;
                        orbital_core_base::schema::instantiate::fold_event_typed_members(
                            &mut value,
                            Some(items),
                            &event_subs,
                        )
                        .then_some((knob.clone(), value))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (knob, folded) in member_folds {
            effective_config.insert(knob.as_str().into(), folded.clone());
            if let Some(cfg) = trait_def.config.as_mut() {
                if let Some(field) = cfg.get_mut(&knob) {
                    field.default = Some(folded);
                }
            }
        }
}

/// The knob values a use sees: declared defaults overlaid by the call site's, unset optional knobs bound.
pub fn declared_effective_config(
    trait_def: &TraitDefinition,
    config: Option<&IndexMap<String, ConfigField>>,
) -> orbital_core_base::schema::SObject {
    let mut effective_config = orbital_core_base::schema::SObject::new();
    if let Some(declared) = trait_def.config.as_ref() {
        for (k, field) in declared.iter() {
            if let Some(default) = field.default.as_ref() {
                effective_config.insert(k.as_str().into(), default.clone());
            }
        }
    }
    if let Some(cfg) = config {
        for (k, cf) in cfg.iter() {
            if let Some(v) = cf.default.as_ref() {
                let base_field_type = trait_def
                    .config
                    .as_ref()
                    .and_then(|d| d.get(k))
                    .map(|f| f.field_type.as_str())
                    .unwrap_or("");
                effective_config.insert(
                    k.as_str().into(),
                    canonicalize_unbound_trait_override(base_field_type, v.clone()),
                );
            }
        }
    }
    if let Some(declared) = trait_def.config.as_ref() {
        bind_unset_optional_knobs(declared, &mut effective_config);
    }
    effective_config
}

/// Wraps string-headed array values bound for literal-array slots in the `list` constructor so they are never
/// read as S-expression calls (see `mark_literal_list_in_place`), directed by each slot's declared `field_type`.
pub fn mark_effective_lists(trait_def: &TraitDefinition, effective_config: &mut orbital_core_base::schema::SObject) {
    if let Some(declared) = trait_def.config.as_ref() {
        for (k, value) in effective_config.iter_mut() {
            if let Some(field) = declared.get(k.as_str()) {
                mark_config_literal_lists(value, field);
            }
        }
    }
}

/// Substitutes the effective `@config` values into the body: emit-name knobs resolve, trait-knob conditions coerce,
/// call-site captures and secret knobs stay `@config`, and every other read becomes its literal.
pub fn bake_config(trait_def: &mut TraitDefinition, effective_config: &orbital_core_base::schema::SObject) -> OverrideOutcome {
    let mut outcome = OverrideOutcome::default();
    resolve_config_ref_emit_names(trait_def, effective_config);
    if effective_config.is_empty() {
        return outcome;
    }
    outcome.provenance = record_config_provenance(trait_def, effective_config);
    // Call-site payload captures stay UNSUBSTITUTED in the child body:
    // a knob whose effective value is a `@callsitePayload.<field>` capture
    // must remain `@config.<knob>` in the child's render so each engine
    // resolves the capture against the COMPOSING effect's event payload at
    // the call site and passes the literal into the child's config (the
    // capture value is retained on the child's declared config-field default
    // above, where the call site reads it). Baking it into the child body
    // would (mis)evaluate it in the child's own INIT scope.
    //
    // A `trait`-typed knob's condition-of-`(if|when @config.<knob> ...)`
    // slot is resolved to a plain `Bool` (is it bound?) BEFORE the
    // general substitution below bakes the raw `@trait.<Name>`/`Null`
    // value into every OTHER position — correctly, e.g. a render-ui
    // children entry, which is exactly what lets the compiled
    // TypeScript backend keep baking a bound knob into a static
    // `<TraitFrame>`-equivalent import. See
    // `coerce_trait_knob_conditions`'s doc comment for the full
    // rationale (a raw `@trait.X` string landing in a guard condition
    // is rejected by `ORB_BINDING_TRAIT_OUTSIDE_RENDER_UI` — a
    // render-only primitive has no boolean truth value).
    let trait_knobs: HashSet<String> = trait_def
        .config
        .as_ref()
        .map(|c| {
            c.iter()
                .filter(|(_, f)| f.field_type == "trait")
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    coerce_trait_knob_conditions(trait_def, &trait_knobs, effective_config);
    let secret = |knob: &str| {
        trait_def
            .config
            .as_ref()
            .and_then(|c| c.get(knob))
            .is_some_and(|f| f.field_type == SECRET_KNOB_TYPE)
    };
    let subst_config = without_callsite_captures(effective_config, |k| !secret(k));
    let declared = declared_list_types(trait_def.config.as_ref(), &subst_config);
    outcome.knob_reads = effect_knob_reads(trait_def, &subst_config);
    outcome.gated_os_uses = rewrite_trait_config_bindings(trait_def, &subst_config, &declared);
    outcome
}

/// What an import load's use (`defer_config_subst`) reads off its body and binding without copying the body: the
/// call-site config checks `apply_overrides_to_trait` makes while folding, and the per-use side results. A deferred
/// load never bakes `@config`, so there are no knob reads, provenance or gated `os/` uses to report.
pub fn override_outcome(
    body: &TraitDefinition,
    binding: &TraitBinding,
    declared_types: Option<&BTreeMap<String, Vec<PayloadField>>>,
) -> Result<OverrideOutcome, LinkError> {
    let (Some(call_site), Some(declared)) = (binding.config.as_ref(), body.config.as_ref()) else {
        return Ok(OverrideOutcome::default());
    };
    let trait_name = binding.name.clone().unwrap_or_else(|| body.name.clone());
    for (knob, cf) in call_site {
        if let Some(field) = declared.get(knob) {
            check_wired_knob(&trait_name, knob, cf, field, declared_types)?;
        }
    }
    refuse_unstamped_knobs(&trait_name, call_site, declared)?;
    Ok(OverrideOutcome::default())
}

/// The binding a deferred use stands on when `instantiate(body, binding)` alone reproduces what
/// `apply_overrides_to_trait` plus the type-argument and source-entity replacement make of the use: the consumer's
/// entity ids it reads ride in `entity_ids`, call-site payload captures are retagged, the use's id is the caller's.
/// Refused when the use needs a write `instantiate` cannot express (consumer-roster entity rebinds beyond the bound
/// entity, entity-typed knob retargets, payload `@typeWhen`, a
/// source entity or type arguments the body carries and the binding does not replace), so it stays a copy.
pub fn bind_deferred_use(
    body: &TraitDefinition,
    binding: TraitBinding,
    entity_ids: &IndexMap<String, String>,
    log: &mut RefusalLog,
) -> Result<TraitBinding, ShareRefusal> {
    bind_deferred_use_unrecorded(body, binding, entity_ids).inspect_err(|reason| log.record("bind_deferred_use", *reason))
}

fn bind_deferred_use_unrecorded(
    body: &TraitDefinition,
    mut binding: TraitBinding,
    entity_ids: &IndexMap<String, String>,
) -> Result<TraitBinding, ShareRefusal> {
    match binding.type_args.as_ref() {
        Some(args) if args.is_empty() => return Err(ShareRefusal::TypeArgs),
        None if body.type_args.is_some() => return Err(ShareRefusal::TypeArgs),
        _ => {}
    }
    if binding.source_entity_definition.is_none() && body.source_entity_definition.is_some() {
        return Err(ShareRefusal::SourceEntityUnbound);
    }
    let conditional = |fields: &Option<orbital_core_base::value::Shared<Vec<PayloadField>>>| fields.iter().flat_map(|f| f.iter()).any(|f| f.type_when.is_some());
    if body.emits.iter().flat_map(|emits| emits.iter()).any(|emit| conditional(&emit.payload_schema))
        || body.state_machine.events.iter().flatten().any(|event| conditional(&event.payload_schema))
    {
        return Err(ShareRefusal::TypeWhenPayload);
    }
    let declared = body.config.as_ref();
    let has_call_site_config = binding.config.as_ref().is_some_and(|c| !c.is_empty());
    if has_call_site_config && declared.is_some_and(|c| c.values().any(|f| f.field_type == "entity")) {
        return Err(ShareRefusal::EntityTypedKnob);
    }
    if !consumer_known_entity_rebind_subs(body, entity_ids).is_empty() {
        return Err(ShareRefusal::EntityRebindConsumerKnown);
    }
    let mut subs: IndexMap<String, String> = orbital_core_base::schema::instantiate::live_renames(&binding.entities);
    if let Some(new_entity) = binding.linked_entity.as_deref() {
        if stale_entity_rebind_subs(body, new_entity).keys().any(|key| body.linked_entity.as_ref() != Some(key)) {
            return Err(ShareRefusal::StaleEntityKey);
        }
        if let Some(orig) = body.linked_entity.as_ref().filter(|orig| orig.as_str() != new_entity) {
            subs.insert(orig.clone(), new_entity.to_string());
        }
    }
    let mut roster: IndexMap<orbital_core_base::schema::NonEmptyText, orbital_core_base::schema::NonEmptyText> =
        IndexMap::default();
    let mut want = |name: &str| -> Result<(), ShareRefusal> {
        if let Some(id) = entity_ids.get(name) {
            let unnamed = ShareRefusal::EntityRosterName;
            roster.insert(
                orbital_core_base::schema::NonEmptyText::new(name.to_string()).map_err(|_| unnamed)?,
                orbital_core_base::schema::NonEmptyText::new(id.clone()).map_err(|_| unnamed)?,
            );
        }
        Ok(())
    };
    for (from, old_id) in body.entity_ref_ids.iter().flatten() {
        let name = subs.get(from).unwrap_or(from);
        if subs.is_empty() {
            if entity_ids.get(name).is_some_and(|id| id != old_id) {
                return Err(ShareRefusal::LiveEntityRefIds);
            }
        } else {
            want(name)?;
        }
    }
    if !subs.is_empty() {
        for field in declared.into_iter().flat_map(|c| c.values()).filter(|f| f.field_type == "entity") {
            if let Some(SExpression::String(name)) = field.default.as_ref() {
                if let Some(to) = subs.get(name.as_str()) {
                    want(to)?;
                }
            }
        }
        if let Some(new_entity) = binding.linked_entity.as_deref() {
            want(new_entity)?;
        }
    }
    if let Some(new_entity) = binding.linked_entity.as_deref() {
        binding.linked_entity_id = entity_ids.get(new_entity).cloned();
    }
    binding.entity_ids = (!roster.is_empty()).then_some(roster);
    if let Some(config) = binding.config.as_mut() {
        for (knob, field) in config.iter_mut() {
            if let Some(default) = field.default.as_mut() {
                let local = local_payload_fields_for_knob(body, knob);
                orbital_core_base::schema::retag_callsite_payload(default, &local);
            }
        }
    }
    Ok(binding)
}

/// §61 OPEN 1 replacement: resolve every emit payload field AND matching
/// `stateMachine.events[]` payload field's declared `@typeWhen` conditionals
/// (`PayloadField.type_when`) against the trait's DECLARED config (already
/// carrying the call site's resolved override via the GAP-AG-VALUE-DRIFT
/// fold just above). On a literal match, `field_type` is rewritten to the
/// condition's `ty`; a forwarded/unresolved knob matches nothing and leaves
/// the field's declared type as-is. `type_when` itself is left in place here
/// (not cleared) — `rewrite_narrowed_number_display_writes` below is the one
/// whole-schema pass that both clears it for good (the emitted `.orb` must
/// carry only the resolved truth) and needs to know a field WAS
/// knob-conditional to gate the display-buffer wrap; clearing here would
/// erase that signal before it's read. ZERO knob-name or pattern-name
/// knowledge: the conditions are authored data, this only evaluates them —
/// any future `@typeWhen` declaration on any field gets the same treatment.
fn apply_payload_type_conditionals(trait_def: &mut TraitDefinition) {
    let config = trait_def.config.clone();
    let resolve_fields = |fields: &mut [orbital_core_base::schema::PayloadField]| {
        for f in fields.iter_mut() {
            let Some(conditions) = f.type_when.as_ref() else {
                continue;
            };
            if let Some(ty) =
                orbital_core_base::schema::resolve_payload_type_when(conditions, config.as_ref())
            {
                f.field_type = ty;
            }
        }
    };
    if let Some(emits) = trait_def.emits.as_mut() {
        emits.edit(|emits| {
            for emit in emits.iter_mut() {
                if let Some(fields) = emit.payload_schema.as_mut() {
                    resolve_fields(fields);
                }
            }
        });
    }
    trait_def.state_machine.edit(|machine| {
        for ev in machine.events.iter_mut().flatten() {
            if let Some(fields) = ev.payload_schema.as_mut() {
                resolve_fields(fields);
            }
        }
    });
}

/// Payload fields that resolve in the CHILD's own scope for a given call-site
/// knob: the INTERSECTION of the `payloadSchema` fields of every event whose
/// transition (in the child's own state machine) renders `@config.<knob>`. A
/// field the child reads locally must resolve in every arm that renders the
/// knob; one missing from any rendering arm (a detail panel's INIT arms carry no
/// `data`) can only be the composing host's capture (G-ORB-033). When the child
/// renders the knob under `BrowseItemLoaded { data, totalCount }`, a
/// `@payload.data` in the override reads the child's own loaded data — local,
/// not a call-site capture. Empty when the child never renders the knob itself
/// (the knob flows up to a composing parent) — then every payload field stays a
/// call-site capture, preserving the leaf-embed error case
/// (`content={?error}` on a TypographyRender rendered under `INIT {}`).
pub fn local_payload_fields_for_knob(trait_def: &TraitDefinition, knob: &str) -> HashSet<String> {
    let event_fields: HashMap<&str, &Vec<PayloadField>> = trait_def
        .state_machine
        .events
        .as_ref()
        .map(|events| {
            events
                .iter()
                .filter_map(|e| e.payload_schema.as_deref().map(|p| (e.key.as_str(), p)))
                .collect()
        })
        .unwrap_or_default();

    let token = format!("@config.{knob}");
    let mut local: Option<HashSet<String>> = None;
    for tr in &trait_def.state_machine.transitions {
        let renders = tr
            .effects
            .as_ref()
            .is_some_and(|effs| effs.iter().any(|e| e.any_string(|s| s == token)));
        if !renders {
            continue;
        }
        let declared: HashSet<String> = event_fields
            .get(tr.event.as_str())
            .map(|fields| fields.iter().map(|f| f.name.clone()).collect())
            .unwrap_or_default();
        local = Some(match local {
            None => declared,
            Some(prev) => prev.intersection(&declared).cloned().collect(),
        });
    }
    local.unwrap_or_default()
}

/// V4 leverage-ids reader: given a resolved inline trait and a rebind target
/// entity name, return the extra `stale-token-name → new_entity` entity
/// substitutions implied by the trait's `entity_ref_ids` side-map.
///
/// When the trait's bound entity declaration was RENAMED (its stable id is
/// unchanged but the `@entity`/`fetch`/`persist` tokens in the
/// trait body kept the OLD name), the side-map ties that stale token name to
/// the bound entity's id (`linked_entity_id`). Matching every side-map entry
/// whose id equals the bound id recovers those stale names so the existing
/// `rewrite_identifiers` entity pass still rebinds them — the token no longer
/// has to physically match `linked_entity`.
///
/// ADDITIVE: returns an empty map when the side-map or `linked_entity_id` is
/// absent (old imports, id-free callers), leaving the name path — the caller's
/// `trait_def.linked_entity` → `new_entity` substitution — the sole driver, so
/// resolution is byte-identical to before wherever ids are not populated.
///
/// Deliberately does NOT exclude an entry whose `token_name` already equals
/// `new_entity`: the atom's own copy of that entry still carries the ATOM's
/// bound-entity id (e.g. baked when a shared generic was last stamped
/// standalone), which is foreign to whatever schema this trait is being
/// resolved into now — this is what lets the identity entry through so
/// `rewrite_entity_ref_ids` (the caller's next step) still refreshes its
/// VALUE to the consumer's `entity_ids[new_entity]`, even though the token's
/// NAME needs no rewrite. Without this, a same-name rebind (the atom's own
/// entity happens to already be called `new_entity`) left the id stale —
/// found on `std-notes`' `NoteSubpages = PageAtom.traits.NoteSubpages ->
/// Note`, whose `entityRefIds["Note"]` kept naming an id no orbital in the
/// composed schema carries, exactly the class of bug `ORB_ID_UNKNOWN_REF`'s
/// new `entityRefIds` coverage was added to catch.
pub fn stale_entity_rebind_subs(trait_def: &TraitDefinition, new_entity: &str) -> IndexMap<String, String> {
    let mut out = IndexMap::default();
    if let (Some(bound_id), Some(map)) = (
        trait_def.linked_entity_id.as_deref(),
        trait_def.entity_ref_ids.as_ref(),
    ) {
        for (token_name, entity_id) in map {
            if entity_id == bound_id {
                out.insert(token_name.clone(), new_entity.to_string());
            }
        }
    }
    out
}

/// General case of `stale_entity_rebind_subs`, for a positional (non-`@entity`,
/// non-`linked_entity`) reference a trait carries to a SECONDARY entity — one
/// its own rebind never touches because that rebind only retargets the
/// PRIMARY `linked_entity`. `entity_ref_ids` already carries this reference's
/// id (the atom's own side-map, unrelated to `linked_entity_id`); when the
/// CONSUMER orbital independently declares an entity with that SAME id under
/// a DIFFERENT name (`consumer_entity_ids`, this orbital's own name→id
/// roster), the atom's positional token is stale and must follow the
/// consumer's name — the id is the only honest join key across a rename, and
/// this is the reachable-anywhere-in-effects general case `stale_entity_
/// rebind_subs` only covers for the trait's OWN bound entity.
///
/// Reproduces `WikiRevisionCapture` (std-wiki): rebound `-> WikiPage`
/// (`linked_entity`, a no-op — the atom's own copy is already `WikiPage`), so
/// `linked_entity`-driven `entity_subs` is empty, yet its `(persist create
/// WikiPageRevision {…})` positional target names the SAME id the SIBLING
/// `WikiHistory` pull rebound to `WikiRevision` (their `entity_ref_ids`
/// values coincide — both trace to the ORGANISM's single revision entity).
/// No cross-trait bookkeeping needed: each pull independently resolves its
/// own stale positional names against the one CONSUMER roster every pull
/// already receives.
pub fn consumer_known_entity_rebind_subs(
    trait_def: &TraitDefinition,
    consumer_entity_ids: &IndexMap<String, String>,
) -> IndexMap<String, String> {
    let mut out = IndexMap::default();
    let Some(refs) = trait_def.entity_ref_ids.as_ref() else {
        return out;
    };
    // id -> consumer name. Built once per call; a genuine id collision across
    // two differently-named consumer entities is a separate id-integrity bug
    // for another gate to catch, not something to guess between here.
    let mut id_to_consumer_name: HashMap<&str, &str> = HashMap::new();
    for (name, id) in consumer_entity_ids {
        id_to_consumer_name
            .entry(id.as_str())
            .or_insert(name.as_str());
    }
    for (token_name, entity_id) in refs {
        if let Some(consumer_name) = id_to_consumer_name.get(entity_id.as_str()) {
            if *consumer_name != token_name {
                out.insert(token_name.clone(), (*consumer_name).to_string());
            }
        }
    }
    out
}

/// Disambiguate a literal list from an S-expression call.
///
/// A string-headed array bound for a literal-array config slot (declared
/// `field_type` like `[string]`) is structurally identical to an S-expression
/// call — e.g. `["path", "method", …]` is indistinguishable from the `path`
/// operator call `(path method …)`. When the head collides with a registered
/// operator name the runtime mis-evaluates the list and collapses it to a
/// scalar. Wrap such values in the `list` literal constructor (`["list", …]`),
/// which both evaluators return verbatim, so the value is unambiguously data.
///
/// A value that contains a binding anywhere in its tree (`@entity.X`,
/// `@config.X`, `@payload.X`, …) is NOT literal data — it is a live
/// expression the runtime must evaluate (e.g. a reactive `drawables` S-expr
/// composed into `ui-canvas`'s `[json]` slot). Wrapping those froze composed
/// canvases: the painter received the raw `["list", "array/concat", …]` tree
/// instead of evaluated descriptors. Skip the wrap when any string in the
/// tree starts with `@` — the runtime treats those strings as bindings
/// regardless of wrapping, so the value cannot be pure data.
///
/// Type-directed + deterministic: the declared array type decides, never the
/// kind of the first item. Every non-empty literal in an array-typed slot is
/// marked; the empty list stays `[]`.
pub fn mark_literal_list_in_place(value: &mut SExpression, field_type: &str) {
    if !(field_type.starts_with('[') && field_type.ends_with(']')) {
        return;
    }
    let should_wrap = matches!(
        value,
        SExpression::Array(elems)
            if !elems.is_empty() && !matches!(elems.first(), Some(SExpression::String(s)) if s == "list")
    ) && !sexpr_tree_contains_binding(value);
    if should_wrap {
        if let SExpression::Array(elems) = value {
            let mut wrapped = Vec::with_capacity(elems.len() + 1);
            wrapped.push(SExpression::string("list"));
            wrapped.append(elems);
            *value = SExpression::Array(wrapped.into());
        }
    }
}

/// `mark_literal_list_in_place` applied through a config value's whole declared
/// shape: the top-level slot, then every nested array/object member the typed
/// carriers (`items` / `properties`) describe. A string-headed array nested in a
/// struct (`sections: [{ fields: ["count", "slug"] }]`) is as ambiguous as a
/// top-level one — unwrapped, `(count slug)` evaluates as a call.
pub fn mark_config_literal_lists(value: &mut SExpression, field: &ConfigField) {
    if field.items.as_deref().is_none_or(element_admits_string) {
        mark_literal_list_in_place(value, &field.field_type);
    }
    let Some(shape) = field.items.as_deref() else {
        if let (Some(props), SExpression::Object(map)) = (&field.properties, value) {
            mark_object_members(map, props);
        }
        return;
    };
    if field.field_type.starts_with("Map<") {
        if let SExpression::Object(map) = value {
            for entry in map.values_mut() {
                mark_field_literal_lists(entry, shape);
            }
        }
        return;
    }
    if let SExpression::Array(elems) = value {
        for elem in literal_list_elements_mut(elems) {
            mark_field_literal_lists(elem, shape);
        }
    }
}

/// Whether a string can be an element of this array: when it cannot, a
/// string-headed value is a call, never literal data, and is left unwrapped.
fn element_admits_string(shape: &FieldDefinition) -> bool {
    !matches!(
        shape.field_type,
        FieldType::Number
            | FieldType::Int
            | FieldType::Sized(_)
            | FieldType::Instant
            | FieldType::Boolean
            | FieldType::Money
            | FieldType::File
            | FieldType::Bytes
            | FieldType::Array
            | FieldType::Object
            | FieldType::Tuple
    )
}

fn mark_field_literal_lists(value: &mut SExpression, shape: &FieldDefinition) {
    match shape.field_type {
        FieldType::Array => {
            if shape.items.as_deref().is_none_or(element_admits_string) {
                mark_literal_list_in_place(value, "[]");
            }
            if let (Some(inner), SExpression::Array(elems)) = (shape.items.as_deref(), value) {
                for elem in literal_list_elements_mut(elems) {
                    mark_field_literal_lists(elem, inner);
                }
            }
        }
        FieldType::Object => {
            if let (Some(props), SExpression::Object(map)) = (&shape.properties, value) {
                mark_object_members(map, props);
            }
        }
        _ => {}
    }
}

fn mark_object_members(
    map: &mut orbital_core_base::schema::SObject,
    props: &IndexMap<String, FieldDefinition>,
) {
    for (key, member) in map.iter_mut() {
        if let Some(member_shape) = props.get(key.as_str()) {
            mark_field_literal_lists(member, member_shape);
        }
    }
}

fn literal_list_elements_mut(elems: &mut [SExpression]) -> &mut [SExpression] {
    match elems.first() {
        Some(SExpression::String(s)) if s == "list" => &mut elems[1..],
        _ => elems,
    }
}

/// Deep check: does any leaf in the tree resolve as a binding (`@…`)? A
/// binding makes the value a live expression the evaluator must resolve, not
/// inert data. Leaf test routes to the canonical `SExpression::is_binding`
/// (the same `@`-prefix contract the evaluator keys on) — no local duplicate.
fn sexpr_tree_contains_binding(value: &SExpression) -> bool {
    if value.is_binding() {
        return true;
    }
    match value {
        SExpression::Array(items) => items.iter().any(sexpr_tree_contains_binding),
        SExpression::Object(map) => map.values().any(sexpr_tree_contains_binding),
        _ => false,
    }
}

/// Substitute every `@config.X` binding in an inline trait's transitions
/// (and ticks, if any) with the trait's own declared config-field default.
/// A `secret` knob's reads stay `@config.<knob>` in the resolved program, so its secret-flow rules hold there too; the
/// knob's effective value is its declared default, which the kernel binds at run time.
pub const SECRET_KNOB_TYPE: &str = "secret";

/// An optional knob (`T?`, not `!`) with no default that nothing bound is null at run time (EXEC-STEP-1, EXEC-EVAL-2);
/// binding it null here lets `(= @config.knob null)` fold like an explicit `knob: null`.
pub fn bind_unset_optional_knobs(
    declared: &IndexMap<String, ConfigField>,
    effective_config: &mut orbital_core_base::schema::SObject,
) {
    for (k, field) in declared.iter() {
        let optional = field.nullable == Some(true)
            && field.required != Some(true)
            && field.default.is_none()
            && field.field_type != SECRET_KNOB_TYPE
            && field.field_type != "trait";
        if optional && effective_config.get(k.as_str()).is_none() {
            effective_config.insert(k.as_str().into(), SExpression::Null);
        }
    }
}

/// The knobs of `cfg` that may be baked into a body: `keep` admits a knob by name, and a knob whose value is a
/// `@callsitePayload.<field>` capture is never baked (the callsite resolves it against the composing payload).
pub fn without_callsite_captures(
    cfg: &orbital_core_base::schema::SObject,
    keep: impl Fn(&str) -> bool,
) -> orbital_core_base::schema::SObject {
    cfg.iter()
        .filter(|(k, v)| keep(k) && !orbital_core_base::schema::contains_callsite_payload(v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// A `trait`-typed config knob's raw value is a render-only composition
/// token — a `@trait.<Name>` embed string, or `Null` for the unbound `none`
/// sentinel (owner ruling 2026-09-13) — never a runtime boolean. But the
/// generic `@config.<knob>` substitution below (`rewrite_config_bindings`) is
/// a blind, position-agnostic text walk: baking the raw value into a
/// `(if @config.<knob> ...)` guard condition would land a bare `@trait.X`
/// string (or a bare `Null`, itself not a `boolean`-typed literal per the
/// `if` operator's declared param type) directly in a boolean slot, which
/// `ORB_BINDING_TRAIT_OUTSIDE_RENDER_UI` correctly rejects — a
/// render-only primitive has no truth value.
///
/// This pass runs FIRST and resolves ONLY the condition slot of every
/// `(if|when @config.<knob> ...)` node — for each `<knob>` in `trait_knobs`
/// — to a literal `Bool`: `true` when the knob's `effective_config` value is
/// a bound `@trait.<Name>` string, `false` when it is `Null` (or otherwise
/// unresolved). Every OTHER occurrence of `@config.<knob>` (e.g. a
/// render-ui `children` entry) is untouched here and flows through the
/// normal substitution afterward exactly as before — which is what lets the
/// compiled TypeScript backend keep baking a bound knob into a static
/// `<TraitFrame>`-equivalent import (`codegen/pattern/registry.rs`'s
/// `child_to_jsx`) and the interpreted path keep resolving it via
/// `@almadar/ui`'s `trait-binding-resolver.ts`.
pub fn coerce_trait_knob_conditions(
    trait_def: &mut TraitDefinition,
    trait_knobs: &HashSet<String>,
    effective_config: &orbital_core_base::schema::SObject,
) {
    if trait_knobs.is_empty() {
        return;
    }
    fn is_bound(value: Option<&SExpression>) -> bool {
        matches!(value, Some(SExpression::String(_)))
    }
    fn walk(
        expr: &mut SExpression,
        trait_knobs: &HashSet<String>,
        effective_config: &orbital_core_base::schema::SObject,
    ) {
        let SExpression::Array(arr) = expr else {
            return;
        };
        if arr.len() >= 2 {
            if let Some(SExpression::String(op)) = arr.first() {
                if op == "if" || op == "when" {
                    if let SExpression::String(cond) = &arr[1] {
                        if let Some(knob) = cond.strip_prefix("@config.") {
                            if trait_knobs.contains(knob) {
                                let bound = is_bound(effective_config.get(knob));
                                arr[1] = SExpression::Bool(bound);
                            }
                        }
                    }
                }
            }
        }
        for item in arr.iter_mut() {
            walk(item, trait_knobs, effective_config);
        }
    }
    trait_def.state_machine.edit(|machine| {
        for p in machine.propositions_mut() {
            walk(p, trait_knobs, effective_config);
        }
        for transition in machine.transitions.iter_mut() {
            if let Some(guard) = transition.guard.as_mut() {
                walk(guard, trait_knobs, effective_config);
            }
            if let Some(effects) = transition.effects.as_mut() {
                for effect in effects.iter_mut() {
                    walk(effect, trait_knobs, effective_config);
                }
            }
        }
    });
    if let Some(ticks) = trait_def.ticks.as_mut() {
        for tick in ticks.iter_mut() {
            if let Some(guard) = tick.guard.as_mut() {
                walk(guard, trait_knobs, effective_config);
            }
            for effect in tick.effects.iter_mut() {
                walk(effect, trait_knobs, effective_config);
            }
        }
    }
}

/// Whether a literal default of the declared type `ty` is inferred narrower than the type: a `Map` (the literal reads as
/// a record of its keys), or a record, or a list of records, that declares an optional field the literal may omit or a
/// field a literal reads wider than (a closed string set, a fixed width, a point in time).
fn literal_reads_narrower(ty: &orbital_core_base::ir::OirType) -> bool {
    use orbital_core_base::ir::OirType;
    use orbital_core_base::signature::unwrap_optional;
    fn record(t: &OirType) -> bool {
        match unwrap_optional(t) {
            // A field name written as a string literal reads as a string, not as the field reference it is.
            OirType::Map { .. } | OirType::FieldRef { .. } => true,
            OirType::Array { inner } => record(inner),
            OirType::Struct { fields, .. } => fields.iter().any(|f| {
                !f.required
                    || record(&f.field_type)
                    || matches!(
                        unwrap_optional(&f.field_type),
                        OirType::Enum { .. }
                            | OirType::Sized { .. }
                            | OirType::Date
                            | OirType::DateTime
                            | OirType::Instant
                    )
            }),
            _ => false,
        }
    }
    match unwrap_optional(ty) {
        OirType::Array { inner } => record(inner),
        other => record(other),
    }
}

/// The declared-type side-map: for each knob whose declared type is a list whose items may differ in kind
/// (`[CliCommand]`, `[SExpr]`) and whose value is a non-empty literal, the declared type as JSON text. An operator
/// reading the knob gets its literal bound by a declaring `let` (see [`declared_read`]), so the checker reads the
/// knob's type instead of one inferred from the items.
pub fn declared_list_types(
    declared: Option<&IndexMap<String, ConfigField>>,
    config_subs: &orbital_core_base::schema::SObject,
) -> orbital_core_base::schema::SObject {
    let mut out = orbital_core_base::schema::SObject::new();
    let Some(declared) = declared else {
        return out;
    };
    for (knob, value) in config_subs.iter() {
        let Some(field) = declared.get(knob.as_str()) else {
            continue;
        };
        let point_in_time = match (value, field.field_type.as_str()) {
            (SExpression::String(text), "date") => {
                parse_iso(text).is_some_and(|(_, shape)| shape == IsoShape::Date)
            }
            (SExpression::String(text), "datetime" | "instant") => {
                parse_iso(text).is_some_and(|(_, shape)| shape == IsoShape::DateTime)
            }
            _ => false,
        };
        if point_in_time {
            // A knob type with no shape is refused where the trait's config schema resolves.
            let Ok(ty) = crate::type_scope::declared_types::config_field_carried_type(field) else {
                continue;
            };
            if let Ok(text) = serde_json::to_string(&ty) {
                out.insert(knob.clone(), SExpression::string(text));
            }
            continue;
        }
        let literal = match value {
            SExpression::Array(items) => !items.is_empty(),
            SExpression::Object(_) => true,
            _ => false,
        };
        // A list or record knob whose default reads a context binding (`@pages`) is read as its declared type, like a
        // literal; a scalar knob reads the binding as it is.
        let binding = value.is_binding()
            && !value.as_str().is_some_and(|text| text.starts_with("@config."))
            && (matches!(field.field_type.as_str(), "array" | "object" | "list")
                || field.field_type.starts_with('[')
                || field.items.is_some()
                || field.properties.is_some());
        if !binding && !literal {
            continue;
        }
        let mut field = field.clone();
        let named = |record: &Option<String>| -> Option<String> {
            let knob = record
                .as_deref()?
                .strip_prefix("@entity(")?
                .strip_suffix(')')?;
            match config_subs.get(knob)? {
                SExpression::String(name) => Some(name.clone().into_inner()),
                _ => None,
            }
        };
        if let Some(item) = field.items.as_deref_mut() {
            name_knob_records(item, &named);
        }
        for member in field.properties.iter_mut().flat_map(|p| p.values_mut()) {
            name_knob_records(member, &named);
        }
        let Ok(ty) = crate::type_scope::declared_types::config_field_carried_type(&field) else {
            continue;
        };
        let list_type = matches!(&ty, orbital_core_base::ir::OirType::Array { .. })
            || matches!(&ty, orbital_core_base::ir::OirType::Optional { inner } if matches!(**inner, orbital_core_base::ir::OirType::Array { .. }));
        if !binding
            && (matches!(value, SExpression::Array(_)) != list_type
                || (!needs_declaration(&ty)
                    && !literal_reads_narrower(&ty)
                    && !ty.is_optional()))
        {
            continue;
        }
        let Ok(text) = serde_json::to_string(&ty) else {
            continue;
        };
        out.insert(knob.clone(), SExpression::string(text));
    }
    out
}

/// The local a knob's declared literal is bound to in [`declared_read`].
fn declared_local(knob: &str) -> String {
    format!("knob_{knob}")
}

/// `(let ((knob_<k> <literal> <declared type>)) @knob_<k>)`: the knob's literal read as its declared type.
fn declared_read(knob: &str, literal: &SExpression, shape: &SExpression) -> SExpression {
    let local = declared_local(knob);
    SExpression::Array(vec![
        SExpression::string("let"),
        SExpression::Array(vec![SExpression::Array(vec![
            SExpression::string(local.clone()),
            literal.clone(),
            shape.clone(),
        ].into())].into()),
        SExpression::string(format!("@{local}")),
    ].into())
}

/// [`rewrite_config_bindings`] over every expression a trait carries. Answers what the `os/` calls behind a
/// knob-reading guard need, noted where a guard reading `@config` becomes a literal.
pub fn rewrite_trait_config_bindings(
    trait_def: &mut TraitDefinition,
    cfg: &orbital_core_base::schema::SObject,
    declared: &orbital_core_base::schema::SObject,
) -> GatedOsUses {
    let fields = trait_def.config.clone();
    let knob_uses = orbital_core_base::schema::config_use::KnobUses::of(trait_def);
    let guarded = knob_uses.guarded_transitions();
    let knobs = knob_uses.guard_knobs(&guarded);
    rewrite_trait_expressions(trait_def, |e| e.any_string(|t| t.contains("@config.")), &mut |expr| {
        if let Some(wrapped) = wrapped_os_targets(expr, cfg, declared, fields.as_ref()) {
            *expr = wrapped;
        }
        rewrite_config_bindings(expr, cfg, declared)
    });
    let mut gated = GatedOsUses::default();
    if !guarded.is_empty() {
        gated.note(crate::os_grants::config_gated_uses(trait_def, &guarded, &knobs));
    }
    gated
}

/// The `os/` calls behind knob-reading guards that folds of trait knobs found, deduplicated in first-seen order,
/// with the first error a fold met. The orbital being inlined stamps the uses on its grants.
#[derive(Default)]
pub struct GatedOsUses {
    uses: Vec<orbital_core_base::os_grants::ConfigGatedUse>,
    error: Option<orbital_core_base::language_data::LanguageDataError>,
}

impl GatedOsUses {
    fn note(&mut self, found: Result<Vec<orbital_core_base::os_grants::ConfigGatedUse>, orbital_core_base::language_data::LanguageDataError>) {
        match found {
            Ok(found) => {
                for need in found {
                    if !self.uses.contains(&need) {
                        self.uses.push(need);
                    }
                }
            }
            Err(error) => {
                self.error.get_or_insert(error);
            }
        }
    }

    pub fn absorb(&mut self, other: GatedOsUses) {
        self.note(Ok(other.uses));
        if let Some(error) = other.error {
            self.error.get_or_insert(error);
        }
    }

    pub fn finish(self) -> Result<Vec<orbital_core_base::os_grants::ConfigGatedUse>, orbital_core_base::language_data::LanguageDataError> {
        match self.error {
            Some(error) => Err(error),
            None => Ok(self.uses),
        }
    }
}

/// What one use's overrides learned beyond the edited trait: the binding knobs its effects read, the config
/// provenance of the knobs substituted, and the `os/` needs of its knob-reading guards.
#[derive(Default)]
pub struct OverrideOutcome {
    pub knob_reads: Vec<EffectKnobRead>,
    pub provenance: Vec<ConfigProvenanceRecord>,
    pub gated_os_uses: GatedOsUses,
}

/// `expr` with every bare `@config.<knob>` read in an `os/` call's target position (the positions the kernel's
/// requirement table names) whose value is a plain literal replaced by the declared-knob read, so the grant check
/// can tell a composer-set target from one the atom wrote itself. `None` when nothing changes.
fn wrapped_os_targets(
    expr: &SExpression,
    cfg: &orbital_core_base::schema::SObject,
    declared: &orbital_core_base::schema::SObject,
    fields: Option<&IndexMap<String, ConfigField>>,
) -> Option<SExpression> {
    let SExpression::Array(items) = expr else {
        return None;
    };
    let targets = items
        .first()
        .and_then(SExpression::as_str)
        .and_then(orbital_core_base::os::OsOp::from_name)
        .map(orbital_core_base::os_grants::requirement_target_positions)
        .unwrap_or_default();
    let mut changed: Option<Vec<SExpression>> = None;
    for (at, item) in items.iter().enumerate() {
        let replacement = at
            .checked_sub(1)
            .filter(|position| targets.contains(position))
            .and_then(|_| target_knob_read(item, cfg, declared, fields))
            .or_else(|| wrapped_os_targets(item, cfg, declared, fields));
        if let Some(replacement) = replacement {
            changed.get_or_insert_with(|| items.iter().cloned().collect())[at] = replacement;
        }
    }
    changed.map(|items| SExpression::Array(items.into()))
}

fn target_knob_read(
    item: &SExpression,
    cfg: &orbital_core_base::schema::SObject,
    declared: &orbital_core_base::schema::SObject,
    fields: Option<&IndexMap<String, ConfigField>>,
) -> Option<SExpression> {
    let SExpression::String(text) = item else {
        return None;
    };
    let knob = text.strip_prefix("@config.")?;
    if declared.contains_key(knob) {
        return None;
    }
    let literal = cfg.get(knob)?;
    if !matches!(literal, SExpression::String(_) | SExpression::Number(_)) || sexpr_tree_contains_binding(literal) {
        return None;
    }
    let ty = target_knob_type(fields?.get(knob)?)?;
    let shape = SExpression::string(serde_json::to_string(&ty).ok()?);
    Some(declared_read(knob, literal, &shape))
}

/// The type an os target knob is read as. A knob naming a type alias (`host : HostPart`) lowers the alias's name
/// beside its members' shapes, which cannot say whether the alias is a record or a union, so it is read by name and
/// the recording pass gives it the alias's own definition; any other knob is the type its carriers spell out.
fn target_knob_type(field: &ConfigField) -> Option<orbital_core_base::ir::OirType> {
    use orbital_core_base::ir::OirType;
    let named = field.values.is_none() && field.properties.is_some() && field.items.is_none() && field.field_type != "object";
    if !named {
        return crate::type_scope::declared_types::config_field_carried_type(field).ok();
    }
    let name = OirType::TypeRef { name: field.field_type.clone() };
    Some(if field.nullable == Some(true) { OirType::optional(name) } else { name })
}

/// Phase 3.A: Substitute `@config.<param>` binding strings with concrete
/// SExpression values. All other SExpression variants recurse so nested
/// `@config.X` strings inside render-ui payloads, array literals, etc. are
/// rewritten in one walk. An operator's operand reading a knob of `declared` takes that knob's literal bound by a
/// declaring `let`, and a `let` binding of one carries the declared type as its third item (see [`declared_list_types`]).
pub fn rewrite_config_bindings(
    expr: &mut SExpression,
    config_subs: &orbital_core_base::schema::SObject,
    declared: &orbital_core_base::schema::SObject,
) {
    if config_subs.is_empty()
        || !expr.any_string(|text| {
            text.strip_prefix("@config.").is_some_and(|rest| {
                config_subs.contains_key(rest)
                    || config_subs.contains_key(&rest[..rest.find('.').unwrap_or(rest.len())])
            })
        })
    {
        return;
    }
    rewrite_config_bindings_inner(expr, config_subs, declared, false, &mut Vec::new());
}

fn rewrite_config_bindings_inner(
    expr: &mut SExpression,
    config_subs: &orbital_core_base::schema::SObject,
    declared: &orbital_core_base::schema::SObject,
    consumed: bool,
    in_progress: &mut Vec<String>,
) {
    if config_subs.is_empty() {
        return;
    }
    // The operands an operator's result is drawn from (`if` branches, `default` operands, …) hand a literal on to
    // whatever reads the result (a rendered prop), so there it stays the plain literal.
    let result_operands: Vec<usize> = expr
        .value_source_slots(&orbital_core_base::value_walk::all_sources())
        .into_iter()
        .flatten()
        .map(|slot| match slot {
            orbital_core_base::schema::ValueSlot::Arg(i)
            | orbital_core_base::schema::ValueSlot::LambdaBody(i) => i,
        })
        .collect();
    match expr {
        SExpression::Null | SExpression::Bool(_) | SExpression::Number(_) => {}
        SExpression::String(s) => {
            // Only `@config.<param>` bindings are substituted. Bare `@config`
            // with no param is NOT a valid form (the binding validator
            // rejects it) so we don't handle it here.
            if let Some(rest) = s.strip_prefix("@config.") {
                // Split on the first `.` so `@config.foo` matches key "foo"
                // and `@config.foo.bar` matches key "foo" with trailing
                // path "bar".
                let (param, trailing) = match rest.find('.') {
                    Some(idx) => (&rest[..idx], Some(&rest[idx + 1..])),
                    None => (rest, None),
                };
                if let Some(value) = config_subs
                    .get(param)
                    .filter(|_| !in_progress.iter().any(|active| active == param))
                {
                    match trailing {
                        None => {
                            // Bare `@config.<param>` — replace the whole node with the
                            // value and resolve the knobs the value reads. A knob already
                            // being substituted is not read again: its value's own
                            // `@config.<param>` belongs to the embedder's rung, so the walk
                            // ends at one substitution per knob (a self-read, or a cycle
                            // through other knobs, never recurses).
                            let param = param.to_string();
                            *expr = value.clone();
                            in_progress.push(param);
                            rewrite_config_bindings_inner(expr, config_subs, declared, consumed, in_progress);
                            in_progress.pop();
                        }
                        Some(path) => {
                            // `@config.<param>.<path>` — if the value is an
                            // object, walk the path and substitute the leaf.
                            // Otherwise leave the binding as-is so the
                            // validator can flag the shape mismatch.
                            if let SExpression::Object(_) = value {
                                if let Some(leaf) = resolve_object_path(value, path) {
                                    let leaf = leaf.clone();
                                    in_progress.push(param.to_string());
                                    *expr = leaf;
                                    rewrite_config_bindings_inner(expr, config_subs, declared, consumed, in_progress);
                                    in_progress.pop();
                                }
                            }
                        }
                    }
                }
            }
        }
        SExpression::Array(items) => {
            // An operator checks each argument against its signature. An empty list read there stays
            // `@config.<knob>`, typed by the knob's declaration: `[]` has no element type of its own. A list with
            // elements types itself and is substituted, as is any literal anywhere else (a render prop, an effect
            // option, a written row).
            if head_is_config_read(items.first(), config_subs) {
                items.insert(0, SExpression::String("list".into()));
            }
            let head = items.first().and_then(|h| h.as_str()).map(str::to_string);
            let is_let = head.as_deref() == Some("let");
            let reads_as_operand = head
                .as_deref()
                .is_some_and(crate::type_infer::is_value_operator);
            let lambda_positions: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, item)| matches!(item.as_array().and_then(|form| form.first()).and_then(|h| h.as_str()), Some("fn" | "lambda")))
                .map(|(at, _)| at)
                .collect();
            for (at, item) in items.iter_mut().enumerate() {
                if reads_as_operand && is_empty_list_knob(item, config_subs) {
                    continue;
                }
                // `(let ((name <value>) …) body)`: each value is read by the body as the name's type. A binding
                // whose value is a declared knob takes the knob's declared type as its own third item.
                if is_let && at == 1 {
                    if let SExpression::Array(pairs) = item {
                        for pair in pairs.iter_mut() {
                            if let SExpression::Array(parts) = pair {
                                if parts.len() == 2 {
                                    if let Some((knob, shape)) = declared_knob(&parts[1], declared)
                                    {
                                        if let Some(literal) = config_subs.get(knob) {
                                            parts[1] = literal.clone();
                                            parts.push(shape);
                                            continue;
                                        }
                                    }
                                }
                                for part in parts.iter_mut().skip(1) {
                                    if !is_empty_list_knob(part, config_subs) {
                                        rewrite_config_bindings_inner(part, config_subs, declared, true, in_progress);
                                    }
                                }
                                continue;
                            }
                            rewrite_config_bindings_inner(pair, config_subs, declared, true, in_progress);
                        }
                        continue;
                    }
                }
                let read_by_lambda = items_after_are_lambdas(&lambda_positions, at);
                if reads_as_operand
                    && !(at >= 1 && result_operands.contains(&(at - 1)) && !consumed && !read_by_lambda)
                    && take_declared(item, config_subs, declared)
                {
                    continue;
                }
                let handed_on = at >= 1 && result_operands.contains(&(at - 1));
                let written = head.as_deref() == Some("set") && at == 2;
                let item_consumed = if reads_as_operand { !handed_on || consumed || read_by_lambda } else { written || (is_let && consumed) };
                rewrite_config_bindings_inner(item, config_subs, declared, item_consumed, in_progress);
            }
        }
        SExpression::Object(map) => {
            for (_k, v) in map.iter_mut() {
                rewrite_config_bindings_inner(v, config_subs, declared, false, in_progress);
            }
        }
    }
}

/// Whether an array's first item is a substituted `@config.<knob>` read: a config read is never an operator
/// position, so the written array is a list, and the value must not turn it into a call.
fn head_is_config_read(
    head: Option<&SExpression>,
    config_subs: &orbital_core_base::schema::SObject,
) -> bool {
    let Some(SExpression::String(s)) = head else {
        return false;
    };
    s.strip_prefix("@config.")
        .is_some_and(|rest| config_subs.contains_key(rest.split('.').next().unwrap_or(rest)))
}

/// Whether `expr` is a bare `@config.<knob>` whose value is the empty list.
/// The knob of a bare `@config.<knob>` that `declared` holds a declared type for.
fn declared_knob<'a>(
    expr: &'a SExpression,
    declared: &orbital_core_base::schema::SObject,
) -> Option<(&'a str, SExpression)> {
    let SExpression::String(s) = expr else {
        return None;
    };
    let knob = s.strip_prefix("@config.")?;
    declared.get(knob).map(|shape| (knob, shape.clone()))
}

/// Replace a bare `@config.<knob>` of `declared` with the knob's literal bound by a declaring `let`; whether it did.
fn take_declared(
    expr: &mut SExpression,
    config_subs: &orbital_core_base::schema::SObject,
    declared: &orbital_core_base::schema::SObject,
) -> bool {
    let Some((knob, shape)) = declared_knob(expr, declared) else {
        return false;
    };
    let Some(literal) = config_subs.get(knob) else {
        return false;
    };
    *expr = declared_read(knob, literal, &shape);
    true
}

/// Whether a lambda follows the operand at `at`: the lambda reads each element of it, so the operand is read as its
/// declared type whatever the operator's result is handed to.
fn items_after_are_lambdas(lambda_positions: &[usize], at: usize) -> bool {
    lambda_positions.iter().any(|lambda| *lambda > at)
}

fn is_empty_list_knob(
    expr: &SExpression,
    config_subs: &orbital_core_base::schema::SObject,
) -> bool {
    let SExpression::String(s) = expr else {
        return false;
    };
    s.strip_prefix("@config.")
        .and_then(|knob| config_subs.get(knob))
        .is_some_and(|value| matches!(value, SExpression::Array(items) if items.is_empty()))
}

/// The binding-valued knobs one transition effect of a composed trait read before its `@config.<knob>` reads were
/// replaced: what a diagnostic on that effect names.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectKnobRead {
    pub transition: usize,
    pub effect: usize,
    pub knobs: Vec<(String, String)>,
}

/// Each transition effect of `trait_def` that reads a knob of `cfg` whose value is a binding (`@…`).
pub fn effect_knob_reads(
    trait_def: &TraitDefinition,
    cfg: &orbital_core_base::schema::SObject,
) -> Vec<EffectKnobRead> {
    let mut reads = Vec::new();
    for (t, transition) in trait_def.state_machine.transitions.iter().enumerate() {
        for (e, effect) in transition.effects.iter().flatten().enumerate() {
            let mut knobs: Vec<(String, String)> = Vec::new();
            effect.any_string(|text| {
                if let Some(rest) = text.strip_prefix("@config.") {
                    let knob = rest.split('.').next().unwrap_or(rest);
                    if let Some(SExpression::String(value)) = cfg.get(knob) {
                        if value.starts_with('@') && !knobs.iter().any(|(k, _)| k == knob) {
                            knobs.push((knob.to_string(), value.to_string()));
                        }
                    }
                }
                false
            });
            if !knobs.is_empty() {
                reads.push(EffectKnobRead { transition: t, effect: e, knobs });
            }
        }
    }
    reads
}

/// Config→knob provenance recording (Studio contextual-edit source map): record provenance for every `@config.X`
/// binding inside the trait's render-ui effects, for knobs present in `cfg` (those about to be substituted).
pub fn record_config_provenance(
    trait_def: &TraitDefinition,
    cfg: &orbital_core_base::schema::SObject,
) -> Vec<ConfigProvenanceRecord> {
    let mut recorder = Vec::new();
    let trait_name = trait_def.name.as_str();
    for transition in &trait_def.state_machine.transitions {
        if let Some(effects) = transition.effects.as_ref() {
            for effect in effects {
                record_render_ui_effect(effect, cfg, trait_name, &mut recorder);
            }
        }
    }
    if let Some(ticks) = trait_def.ticks.as_ref() {
        for tick in ticks {
            for effect in &tick.effects {
                record_render_ui_effect(effect, cfg, trait_name, &mut recorder);
            }
        }
    }
    recorder
}

/// Detect a `["render-ui", slot, {pattern}]` effect and walk its pattern tree.
fn record_render_ui_effect(
    effect: &SExpression,
    cfg: &orbital_core_base::schema::SObject,
    trait_name: &str,
    recorder: &mut Vec<ConfigProvenanceRecord>,
) {
    if let SExpression::Array(items) = effect {
        if items.len() >= 3 {
            if let (SExpression::String(head), SExpression::Object(pattern)) =
                (&items[0], &items[2])
            {
                if head == "render-ui" {
                    record_pattern_node(pattern, cfg, trait_name, "root", recorder);
                }
            }
        }
    }
}

/// Walk a render-ui pattern node. `children` arrays descend as nested nodes
/// (path `<path>.children.<index>`, matching the runtime `UISlotRenderer`);
/// every other prop is scanned for `@config.X` bindings attributed to this
/// node + prop key.
fn record_pattern_node(
    pattern: &orbital_core_base::schema::SObject,
    cfg: &orbital_core_base::schema::SObject,
    trait_name: &str,
    path: &str,
    recorder: &mut Vec<ConfigProvenanceRecord>,
) {
    for (prop_key, value) in pattern.iter() {
        if prop_key == "children" {
            if let SExpression::Array(items) = value {
                for (idx, child) in items.iter().enumerate() {
                    if let SExpression::Object(child_obj) = child {
                        let child_path = format!("{}.children.{}", path, idx);
                        record_pattern_node(child_obj, cfg, trait_name, &child_path, recorder);
                    }
                }
            }
        } else {
            scan_config_in_value(value, cfg, trait_name, path, prop_key, recorder);
        }
    }
}

/// Record `{path, prop, knob}` for each `@config.<knob>` string found anywhere
/// under a node prop's value (including nested data arrays/objects), for knobs
/// present in `cfg`. Does not cross into child render-ui nodes (`children` is
/// walked separately by `record_pattern_node`).
fn scan_config_in_value(
    value: &SExpression,
    cfg: &orbital_core_base::schema::SObject,
    trait_name: &str,
    path: &str,
    prop_key: &str,
    recorder: &mut Vec<ConfigProvenanceRecord>,
) {
    match value {
        SExpression::String(s) => {
            if let Some(rest) = s.strip_prefix("@config.") {
                let knob = rest.split('.').next().unwrap_or(rest);
                if cfg.contains_key(knob) {
                    recorder.push(ConfigProvenanceRecord {
                        trait_name: trait_name.to_string(),
                        pattern_path: Some(path.to_string()),
                        prop: prop_key.to_string(),
                        knob: knob.to_string(),
                    });
                }
            }
        }
        SExpression::Array(items) => {
            for item in items {
                scan_config_in_value(item, cfg, trait_name, path, prop_key, recorder);
            }
        }
        SExpression::Object(map) => {
            for v in map.values() {
                scan_config_in_value(v, cfg, trait_name, path, prop_key, recorder);
            }
        }
        _ => {}
    }
}

/// Walk a dotted path through an SExpression::Object tree. Returns the leaf
/// SExpression if the full path resolves to an object entry; returns None
/// when any intermediate segment is missing or non-object.
fn resolve_object_path<'a>(value: &'a SExpression, path: &str) -> Option<&'a SExpression> {
    let mut current = value;
    for segment in path.split('.') {
        match current {
            SExpression::Object(map) => {
                current = map.get(segment)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

#[cfg(test)]
mod config_self_read_tests {
    use orbital_core_base::json_value::from_json_value;
    use super::*;
    use serde_json::json;

    fn expr(v: serde_json::Value) -> SExpression {
        from_json_value(&v).expect("expression fixture")
    }

    fn subs(items: serde_json::Value) -> orbital_core_base::schema::SObject {
        from_json_value(&items).expect("subs fixture")
    }

    #[test]
    fn a_knob_value_reading_its_own_name_is_substituted_once_and_the_inner_read_stays() {
        let mut body = expr(json!(["str/join", "@config.items", ","]));
        let inner = json!(["array/map", "@config.items", ["fn", "x", "@x"]]);
        let cfg = subs(json!({ "items": inner }));
        rewrite_config_bindings(&mut body, &cfg, &orbital_core_base::schema::SObject::new());
        assert_eq!(
            body,
            expr(json!(["str/join", ["array/map", "@config.items", ["fn", "x", "@x"]], ","]))
        );
    }

    #[test]
    fn a_two_knob_cycle_stops_at_the_knob_being_substituted() {
        let mut body = expr(json!(["+", "@config.a", 1]));
        let cfg = subs(json!({ "a": ["+", "@config.b", 1], "b": ["+", "@config.a", 1] }));
        rewrite_config_bindings(&mut body, &cfg, &orbital_core_base::schema::SObject::new());
        assert_eq!(body, expr(json!(["+", ["+", ["+", "@config.a", 1], 1], 1])));
    }

    #[test]
    fn a_list_headed_by_a_knob_naming_an_operator_stays_a_list() {
        let mut body = expr(json!(["emit", "GO", { "xs": ["@config.k"] }]));
        let cfg = subs(json!({ "k": "set" }));
        rewrite_config_bindings(&mut body, &cfg, &orbital_core_base::schema::SObject::new());
        assert_eq!(body, expr(json!(["emit", "GO", { "xs": ["list", "set"] }])));
    }

    #[test]
    fn a_list_headed_by_a_knob_is_a_list_whatever_the_knob_holds() {
        let mut body = expr(json!(["emit", "GO", { "xs": ["@config.k", "b"] }]));
        let cfg = subs(json!({ "k": "wireEvent" }));
        rewrite_config_bindings(&mut body, &cfg, &orbital_core_base::schema::SObject::new());
        assert_eq!(body, expr(json!(["emit", "GO", { "xs": ["list", "wireEvent", "b"] }])));
    }

    #[test]
    fn control_a_knob_value_reading_another_knob_resolves_through_it() {
        let mut body = expr(json!(["str/concat", "@config.a", "!"]));
        let cfg = subs(json!({ "a": ["str/concat", "@config.b", "?"], "b": "x" }));
        rewrite_config_bindings(&mut body, &cfg, &orbital_core_base::schema::SObject::new());
        assert_eq!(body, expr(json!(["str/concat", ["str/concat", "x", "?"], "!"])));
    }
}
