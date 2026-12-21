//! The per-use overrides a trait use applies to a copied body, shared by the compiler's inliner and `instantiate`:
//! call-site config knobs, `@config.<emit>` resolution, call-site listens and the emit scope.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::collections::IndexMap;
use orbital_core_base::schema::instantiate::InstantiateError;
use orbital_core_base::schema::{
    config_ref_event_knob, resolve_config_ref_event_name, ConfigField, EventScope, ListenDefinition, NonEmptyText,
    SExpression, SObject, TraitDefinition,
};

/// A call-site `config { <traitKnob>: none }` override is plain-wiring: L1 cannot see the atom's declared field
/// type, so the bare identifier lowers to the string `"none"`. The atom's declared type (`base_field_type`) is first
/// known here, so a `trait`-typed knob canonicalizes that string to `Null`, the language's one "unbound" value.
pub fn canonicalize_unbound_trait_override(base_field_type: &str, value: SExpression) -> SExpression {
    match &value {
        SExpression::String(s) if base_field_type == "trait" && s == "none" => SExpression::Null,
        _ => value,
    }
}

/// Fold a call-site config override onto a declared `config {}` map: every DECLARED knob survives with its default
/// replaced by the override's value when one is supplied; an override key naming an UNDECLARED knob is absent from
/// the result. `None` declared gives `None`. One owner for the orbital-level rung and the alias rung of the fold.
pub fn fold_declared_config_override(
    declared: Option<&IndexMap<String, ConfigField>>,
    overrides: Option<&IndexMap<String, ConfigField>>,
) -> Option<IndexMap<String, ConfigField>> {
    declared.map(|decl| {
        decl.iter()
            .map(|(k, field)| {
                let mut field = field.clone();
                if let Some(over) = overrides.and_then(|o| o.get(k)) {
                    field.default = over.default.clone();
                    field.ref_id = over.ref_id.clone();
                }
                (k.clone(), field)
            })
            .collect()
    })
}

/// Fold one call-site knob onto the atom's declared knob: a value replaces the default and carries its forwarding
/// provenance and id; an annotation (`label`, `description`, `synonyms`, `tier`) replaces the declared one.
pub fn fold_call_site_knob(field: &mut ConfigField, call_site: &ConfigField) {
    if let Some(value) = &call_site.default {
        field.default = Some(canonicalize_unbound_trait_override(&field.field_type, value.clone()));
        field.forwarded_from = call_site.forwarded_from.clone();
        field.nested_forwarded_from = call_site.nested_forwarded_from.clone();
        field.ref_id = call_site.ref_id.clone();
    }
    if call_site.label.is_some() {
        field.label = call_site.label.clone();
    }
    if call_site.description.is_some() {
        field.description = call_site.description.clone();
    }
    if call_site.synonyms.is_some() {
        field.synonyms = call_site.synonyms.clone();
    }
    if call_site.tier.is_some() {
        field.tier = call_site.tier.clone();
    }
}

/// Rewrite every `emits[*].event` that is a `@config.<knob>` reference to its
/// resolved literal, and mirror the rewrite onto the matching
/// `stateMachine.events[*].key` entries (L1 lowering unions emit keys into the
/// events registry, so the raw token appears there too). `listens` does not
/// share this surface yet — the parser only accepts the reference sigil where
/// an emit event name is expected in `emits {}`; `listens {}` handler dispatch
/// still requires a leading `Identifier` token (source or bare event), so a
/// config-ref there would need parser work of its own (not part of this change).
///
/// Returns the knob names that were resolved, so the caller can propagate a
/// later `events:` rename onto the SAME `effective_config` entry — a
/// render-ui body literal bound to `@config.<knob>` (e.g. ButtonRender's
/// `action: @config.action`) is substituted from `effective_config` too, and
/// must end up holding the FINAL (resolved-then-renamed) event name, not
/// just the resolved default, or `ORB_X_RENDER_UI_EVENT_LITERAL_STALE` fires.
pub fn resolve_config_ref_emit_names(
    trait_def: &mut TraitDefinition,
    effective_config: &SObject,
) -> Vec<String> {
    let mut resolved_triples: Vec<(String, String, String)> = Vec::new();
    {
        let Some(emits) = trait_def.emits.as_ref() else {
            return Vec::new();
        };
        for emit in emits.iter() {
            let Some(knob) = config_ref_event_knob(&emit.event) else {
                continue;
            };
            match resolve_config_ref_event_name(
                &emit.event,
                effective_config,
                trait_def.config.as_ref(),
            ) {
                Ok(resolved) => {
                    resolved_triples.push((knob.to_string(), emit.event.clone(), resolved))
                }
                // Left unresolved on error; the validation phase's
                // EmitConfigRefInvalid check reports the specific contract
                // clause that failed (unknown knob / non-string / no default).
                Err(_) => {}
            }
        }
    }
    if resolved_triples.is_empty() {
        return Vec::new();
    }
    // A knob resolved to `""` is an unfulfilled optional event slot ("empty means no event"):
    // it declares no event and fires no emit, so both entries go.
    let unfulfilled = |name: &str| {
        resolved_triples
            .iter()
            .any(|(_, from, to)| from == name && to.is_empty())
    };
    if let Some(emits) = trait_def.emits.as_mut() {
        emits.retain(|emit| !unfulfilled(&emit.event));
        for emit in emits.iter_mut() {
            if let Some((_, _, to)) = resolved_triples
                .iter()
                .find(|(_, from, _)| from == &emit.event)
            {
                emit.event = to.clone();
            }
        }
    }
    if let Some(events) = trait_def.state_machine.events.as_mut() {
        events.retain(|ev| !unfulfilled(&ev.key));
        for ev in events.iter_mut() {
            if let Some((_, _, to)) = resolved_triples.iter().find(|(_, from, _)| from == &ev.key) {
                ev.key = to.clone();
            }
        }
    }
    resolved_triples
        .into_iter()
        .map(|(knob, ..)| knob)
        .collect()
}

/// Phase F.7: Apply post-substitution structural overrides to a resolved
/// `TraitDefinition`. These differ from `apply_overrides_to_trait` in that
/// they do NOT rewrite identifiers — they replace whole structural fields
/// with caller-supplied values:
///
/// - **`listens`** — replace the trait's `listens` array entirely with the
///   caller-supplied list. The common case in agent molecules is `[]`,
///   which clears the upstream's external event listeners. The inliner
///   accepts any caller list, including non-empty ones, but does not merge
///   with the upstream — it's a full replacement.
///
/// - **`emits_scope`** — set the `scope` field on every existing emit to
///   the caller-supplied value (`Internal` or `External`). The common case
///   in agent molecules is `Internal`, which confines the trait's emits to
///   the orbital's internal bus instead of broadcasting them. The inliner
///   does NOT add new emit declarations; it only modifies the scope of
///   what's already there.
///
/// Both overrides are applied AFTER `apply_overrides_to_trait` has run, so
/// any rename / linkedEntity / events substitutions are already in effect
/// by the time these structural changes apply.
pub fn apply_post_subst_overrides(
    trait_def: &mut TraitDefinition,
    listens: Option<&Vec<ListenDefinition>>,
    emits_scope: Option<&EventScope>,
) -> Result<(), InstantiateError> {
    if let Some(new_listens) = listens {
        let delivered = |l: &ListenDefinition| {
            l.triggers.as_ref().unwrap_or(&l.event).to_string()
        };
        let keyed: Vec<String> = trait_def
            .listens
            .iter()
            .flatten()
            .filter(|l| l.key.is_some())
            .map(delivered)
            .collect();
        if let Some(dropped) = new_listens
            .iter()
            .find(|l| l.key.is_none() && keyed.contains(&delivered(l)))
        {
            return Err(InstantiateError::ListenKeyDropped {
                trait_name: trait_def.name.clone(),
                trigger: delivered(dropped),
            });
        }
        let dropped: Vec<ListenDefinition> = trait_def
            .listens
            .iter()
            .flatten()
            .filter(|l| !new_listens.iter().any(|n| delivered(n) == delivered(l)))
            .cloned()
            .collect();
        if !dropped.is_empty() {
            trait_def.dropped_listens = Some(dropped.into());
        }
        let mut new_listens = new_listens.clone();
        stamp_call_site_triggers(&mut new_listens, trait_def);
        trait_def.listens = Some(new_listens.into());
    }
    if let Some(scope) = emits_scope {
        if let Some(emits) = trait_def.emits.as_mut() {
            for emit in emits.iter_mut() {
                emit.scope = Some(scope.clone());
                // Call-site provenance: this scope is the COMPOSITION's own
                // statement, not the atom's default — the dead-control check
                // treats only this form as a consumer's deferral.
                emit.scope_overridden = Some(true);
            }
        }
    }
    Ok(())
}

/// Call-site listens are authored where no stamper sees the composed trait: each one's `triggers` takes the id of the
/// trait's own declared event of that name, the same edge the stamper draws for an inline trait, so a later id-based
/// rename reaches them.
fn stamp_call_site_triggers(
    listens: &mut [ListenDefinition],
    trait_def: &TraitDefinition,
) {
    for listen in listens.iter_mut().filter(|l| l.triggers_id.is_none()) {
        let Some(trigger) = listen.triggers.as_deref() else {
            continue;
        };
        listen.triggers_id = trait_def
            .state_machine
            .events
            .iter()
            .flatten()
            .find(|ev| ev.key == trigger)
            .and_then(|ev| ev.id.as_ref().and_then(|id| NonEmptyText::new(id.clone()).ok()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::instantiate::{resolve_event_scope_renames, rewrite_trait_event_fields};
    use serde_json::json;

    /// The orbital-level fold replaces a declared knob's default with the call-site value; the `refId` follows the
    /// value. Control: a knob the call site does not name keeps its default and id.
    #[test]
    fn a_folded_entity_knob_takes_the_call_sites_ref_id() {
        let knob = |default: &str, ref_id: Option<&str>| -> ConfigField {
            let mut field: ConfigField =
                from_json_value(&json!({ "type": "entity", "default": default })).expect("config field deserializes");
            field.ref_id = ref_id.map(str::to_string);
            field
        };
        let declared = <IndexMap<_, _>>::from_iter([
            ("who".to_string(), knob("AtomRow", Some("ent_atom"))),
            ("kept".to_string(), knob("AtomRow", Some("ent_atom"))),
        ]);
        let named = <IndexMap<_, _>>::from_iter([("who".to_string(), knob("AppRow", Some("ent_app")))]);
        let folded = fold_declared_config_override(Some(&declared), Some(&named)).expect("declared folds");
        assert_eq!(folded["who"].default, Some(SExpression::string("AppRow")));
        assert_eq!(folded["who"].ref_id.as_deref(), Some("ent_app"));
        assert_eq!(folded["kept"].ref_id.as_deref(), Some("ent_atom"), "control: untouched knob");

        let unstamped = <IndexMap<_, _>>::from_iter([("who".to_string(), knob("AppRow", None))]);
        let folded = fold_declared_config_override(Some(&declared), Some(&unstamped)).expect("declared folds");
        assert_eq!(folded["who"].ref_id, None, "an unstamped call-site value drops the atom's id");
    }

    #[test]
    fn overriding_a_field_knob_keeps_its_declared_field_type() {
        let declared: IndexMap<String, ConfigField> = from_json_value(
            &json!({ "searchField": { "type": "field", "record": "@entity", "default": "name" } }),
        )
        .expect("declared");
        let over: IndexMap<String, ConfigField> =
            from_json_value(&json!({ "searchField": { "type": "unknown", "default": "title" } })).expect("override");
        let folded = fold_declared_config_override(Some(&declared), Some(&over)).expect("declared folds");
        assert_eq!(folded["searchField"].field_type, "field");
        assert_eq!(folded["searchField"].default, Some(SExpression::string("title")));
        let mut knob = declared["searchField"].clone();
        fold_call_site_knob(&mut knob, &over["searchField"]);
        assert_eq!(knob.field_type, "field");
    }

    #[test]
    fn a_none_override_of_a_trait_knob_is_unbound_and_other_knobs_keep_the_string() {
        let value = SExpression::string("none");
        assert_eq!(canonicalize_unbound_trait_override("trait", value.clone()), SExpression::Null);
        assert_eq!(canonicalize_unbound_trait_override("string", value.clone()), value);
    }


    /// A trait that emits `@config.onEventClick`, declared in its events registry too (as L1
    /// lowering leaves it), with the knob defaulting to `""`: "empty means not clickable".
    fn calendar_trait() -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Calendar",
            "linkedEntity": "Note",
            "config": { "onEventClick": { "type": "event", "default": "" } },
            "emits": [
                { "event": "@config.onEventClick", "scope": "external" },
                { "event": "DAY_SELECTED", "scope": "external" }
            ],
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [
                    { "key": "@config.onEventClick", "name": "on event click" },
                    { "key": "DAY_SELECTED", "name": "day selected" }
                ],
                "transitions": []
            }
        }))
        .expect("trait deserializes")
    }

    #[test]
    fn a_knob_resolved_to_empty_declares_no_event_and_no_emit() {
        let mut td = calendar_trait();
        let config = SObject::from([(
            "onEventClick".into(),
            SExpression::String(String::new().into()),
        )]);
        resolve_config_ref_emit_names(&mut td, &config);
        let emits: Vec<&str> = td
            .emits
            .as_ref()
            .expect("emits")
            .iter()
            .map(|e| e.event.as_str())
            .collect();
        assert_eq!(emits, vec!["DAY_SELECTED"]);
        let events: Vec<&str> = td
            .state_machine
            .events
            .as_ref()
            .expect("events")
            .iter()
            .map(|e| e.key.as_str())
            .collect();
        assert_eq!(events, vec!["DAY_SELECTED"]);
    }

    #[test]
    fn control_a_knob_resolved_to_a_name_renames_both() {
        let mut td = calendar_trait();
        let config = SObject::from([(
            "onEventClick".into(),
            SExpression::String(("OPEN_NOTE".to_string()).into()),
        )]);
        resolve_config_ref_emit_names(&mut td, &config);
        let emits: Vec<&str> = td
            .emits
            .as_ref()
            .expect("emits")
            .iter()
            .map(|e| e.event.as_str())
            .collect();
        assert_eq!(emits, vec!["OPEN_NOTE", "DAY_SELECTED"]);
        let events: Vec<&str> = td
            .state_machine
            .events
            .as_ref()
            .expect("events")
            .iter()
            .map(|e| e.key.as_str())
            .collect();
        assert_eq!(events, vec!["OPEN_NOTE", "DAY_SELECTED"]);
    }

    fn atom() -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "PersonaLlmApi",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "LLM_EXTRACT", "name": "LLM_EXTRACT", "id": "evt_extract" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "LLM_EXTRACT", "eventId": "evt_extract", "effects": [] }]
            }
        }))
        .expect("trait")
    }

    fn listen(triggers: &str) -> ListenDefinition {
        from_json_value(&serde_json::json!({ "event": "EXTRACT", "triggers": triggers }))
            .expect("listen")
    }

    #[test]
    fn a_call_site_listen_takes_the_id_of_the_event_it_triggers_and_a_later_rename_reaches_it() {
        let mut td = atom();
        apply_post_subst_overrides(&mut td, Some(&vec![listen("LLM_EXTRACT")]), None)
            .unwrap();
        assert_eq!(
            td.listens.as_ref().unwrap()[0].triggers_id.as_deref(),
            Some("evt_extract")
        );
        let mut renames = IndexMap::default();
        renames.insert("LLM_EXTRACT".to_string(), "ORIGINATOR_EXTRACT".to_string());
        let scope =
            resolve_event_scope_renames([&td], &renames).expect("stamped");
        rewrite_trait_event_fields(&mut td, &scope, None)
            .expect("the call-site listen is renamed by id");
        assert_eq!(
            td.listens.as_ref().unwrap()[0].triggers.as_deref(),
            Some("ORIGINATOR_EXTRACT")
        );
    }

    #[test]
    fn control_a_call_site_listen_triggering_no_declared_event_stays_unstamped() {
        let mut td = atom();
        apply_post_subst_overrides(&mut td, Some(&vec![listen("UNDECLARED")]), None)
            .unwrap();
        assert_eq!(td.listens.as_ref().unwrap()[0].triggers_id, None);
    }

    fn keyed_atom() -> TraitDefinition {
        let mut td = atom();
        td.listens = Some(
            vec![from_json_value(&serde_json::json!({ "event": "SEND", "triggers": "LLM_EXTRACT", "key": "@payload.key" })).expect("listen")].into(),
        );
        td
    }

    #[test]
    fn a_call_site_listen_that_restates_the_per_clause_keeps_it() {
        let keyed: ListenDefinition =
            from_json_value(&serde_json::json!({ "event": "EXTRACT", "triggers": "LLM_EXTRACT", "key": "@payload.key" })).expect("listen");
        let mut td = keyed_atom();
        apply_post_subst_overrides(&mut td, Some(&vec![keyed]), None).unwrap();
        assert_eq!(
            td.listens.as_ref().unwrap()[0].key,
            Some(SExpression::string(
                "@payload.key"
            ))
        );
    }

    #[test]
    fn a_call_site_listen_that_routes_a_keyed_trigger_without_per_is_refused() {
        let mut td = keyed_atom();
        let refused =
            apply_post_subst_overrides(&mut td, Some(&vec![listen("LLM_EXTRACT")]), None)
                .unwrap_err();
        assert_eq!(
            refused,
            InstantiateError::ListenKeyDropped { trait_name: "PersonaLlmApi".to_string(), trigger: "LLM_EXTRACT".to_string() }
        );
    }

    #[test]
    fn control_a_call_site_listen_on_a_trigger_the_atom_never_keyed_needs_no_per() {
        let mut td = keyed_atom();
        td.listens = Some(Vec::new().into());
        apply_post_subst_overrides(&mut td, Some(&vec![listen("LLM_EXTRACT")]), None)
            .unwrap();
        assert_eq!(td.listens.as_ref().unwrap()[0].key, None);
        let mut other = keyed_atom();
        apply_post_subst_overrides(&mut other, Some(&vec![listen("OTHER")]), None)
            .unwrap();
    }

    fn routed_atom() -> TraitDefinition {
        let mut td: TraitDefinition = from_json_value(&serde_json::json!({
            "name": "OrbStatsReader",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "UPTIME_DONE", "name": "UPTIME_DONE", "id": "evt_done", "listened": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "UPTIME_DONE", "eventId": "evt_done", "effects": [] }]
            }
        }))
        .expect("trait");
        td.listens = Some(
            vec![from_json_value(&serde_json::json!({ "event": "CLI_DONE", "triggers": "UPTIME_DONE", "source": { "kind": "trait", "trait": "OrbUptimeRunner" } })).expect("listen")].into(),
        );
        td
    }

    fn dropped_listens(td: &TraitDefinition) -> serde_json::Value {
        serde_json::to_value(td).expect("trait json")["droppedListens"].clone()
    }

    #[test]
    fn g_cross_436_a_call_site_listens_that_drops_a_route_records_it_with_its_source() {
        let mut td = routed_atom();
        apply_post_subst_overrides(&mut td, Some(&vec![listen("OTHER")]), None).unwrap();
        let dropped = dropped_listens(&td);
        assert_eq!(dropped.as_array().map(Vec::len), Some(1));
        assert_eq!(dropped[0]["event"], "CLI_DONE");
        assert_eq!(dropped[0]["triggers"], "UPTIME_DONE");
        assert_eq!(dropped[0]["source"]["trait"], "OrbUptimeRunner");
    }

    #[test]
    fn g_cross_436_a_call_site_listens_that_drops_a_route_keeps_the_listened_flag() {
        let mut td = routed_atom();
        apply_post_subst_overrides(&mut td, Some(&vec![listen("OTHER")]), None).unwrap();
        let listened = td.state_machine.events.as_ref().expect("events")[0].listened;
        assert_eq!(listened, Some(true));
    }

    #[test]
    fn control_g_cross_436_a_call_site_listens_that_restates_the_route_records_nothing() {
        let mut td = routed_atom();
        let restated: ListenDefinition =
            from_json_value(&serde_json::json!({ "event": "CLI_DONE", "triggers": "UPTIME_DONE", "source": { "kind": "trait", "trait": "OrbUptimeRunner" } })).expect("listen");
        apply_post_subst_overrides(&mut td, Some(&vec![restated]), None).unwrap();
        assert!(dropped_listens(&td).is_null());
    }
}
