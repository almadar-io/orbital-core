//! The slot walks that read each trait use's linked body: the non-`main` slot transitions, the open paths of every
//! modal, and the traits that render only into overlays. The slot contract itself is `orbital_core_base::slots`.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::link::linked;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::slots::{slot_role, SlotRole};

/// A transition whose `render-ui` effects render into a non-`main` slot — i.e. an
/// "open this modal/drawer/overlay/toast/hud" transition. The canonical enumerator
/// over a resolved schema, shared by the L1 planner (`orbital-verify`) and the L2
/// render probe (`orbital-client`) so there is one walk, not two.
#[derive(Debug, Clone)]
pub struct SlotTransition {
    pub trait_name: String,
    pub linked_entity: Option<String>,
    pub from: String,
    pub event: String,
    pub slot: String,
    pub guarded: bool,
}

/// Enumerate every transition across `schema` whose effects target a non-`main` slot
/// with REAL content — i.e. an "open this modal/drawer/overlay/toast/hud" transition.
/// A `(render-ui <slot> null)` effect *clears* the slot (the closed-circuit convention
/// every `CLOSE`/`SAVE`/`CANCEL` arm uses to tear the overlay back down) and must NOT
/// count as an open path (§104 ledger): `modal_open_paths` drives each entry here as a
/// literal top-level dispatch with a synthesized/empty payload, so a close transition
/// admitted here fires that close event (and any `listens { Trait.CLOSE -> ... }` bare
/// route riding it) with an unrealistic empty payload the real event would never carry —
/// a render_probe artifact, not a genuine payload-forwarding defect (confirmed: a real,
/// non-empty payload forwards through a bare route unchanged — `bare_listen_route_
/// forwards_source_payload_unchanged` in `tests/cross_trait_dispatch.rs`).
/// Effects are parsed through the canonical [`orbital_core_base::effect_types::parse_effect`]. One entry
/// per (transition source state, distinct non-main slot).
pub fn non_main_slot_transitions(
    schema: &OrbitalSchema,
) -> Result<Vec<SlotTransition>, orbital_core_base::language_data::LanguageDataError> {
    use std::collections::BTreeSet;
    let mut out = Vec::new();
    for orbital in &schema.orbitals {
        for tr in &orbital.traits {
            let Some(td) = linked(tr) else {
                continue;
            };
            for t in &td.state_machine.transitions {
                let Some(effects) = &t.effects else { continue };
                let mut slots: BTreeSet<String> = BTreeSet::new();
                for eff in effects {
                    if let Some(orbital_core_base::effect_types::Effect::RenderUi { slot, content }) =
                        orbital_core_base::effect_types::parse_effect(eff)?
                    {
                        if slot_role(&slot) != SlotRole::Main && !content.is_null() {
                            slots.insert(slot);
                        }
                    }
                }
                for slot in slots {
                    for from in t.from.states() {
                        out.push(SlotTransition {
                            trait_name: td.name.clone(),
                            linked_entity: td.linked_entity.clone(),
                            from: from.to_string(),
                            event: t.event.clone(),
                            slot: slot.clone(),
                            guarded: t.guard.is_some(),
                        });
                    }
                }
            }
        }
    }
    Ok(out)
}

/// How a non-`main` slot is actually opened at runtime: the user event a button emits
/// (`source_event` from `source_trait`) which — directly or via a `listens` entry —
/// drives the `modal_trait`'s transition that renders into `slot`. The L2 probe drives
/// `source_event` from `source_trait` so it exercises the SAME cross-trait routing the
/// GUI uses (not the modal trait in isolation, which masked RS-G20).
#[derive(Debug, Clone)]
pub struct ModalOpenPath {
    pub source_trait: String,
    pub source_event: String,
    pub modal_trait: String,
    pub slot: String,
    /// The modal trait's own event the open fires (the listen's `triggers`, or the source event).
    pub modal_event: String,
    /// The listen's declared payload mapping from the source event into `modal_event`.
    pub payload_mapping: Option<orbital_core_base::schema::sexpr::SObject>,
}

/// For every non-`main` slot transition, resolve the (source trait, source event) that
/// opens it: if the modal trait `listens` for the transition's event from another trait,
/// that emitter is the source; otherwise the modal trait opens it directly.
pub fn modal_open_paths(
    schema: &OrbitalSchema,
) -> Result<Vec<ModalOpenPath>, orbital_core_base::language_data::LanguageDataError> {
    type ListenRoute = (String, String, Option<orbital_core_base::schema::sexpr::SObject>);
    let mut listen_index: std::collections::HashMap<(String, String), Vec<ListenRoute>> =
        std::collections::HashMap::new();
    for orbital in &schema.orbitals {
        for tr in &orbital.traits {
            let Some(td) = linked(tr) else {
                continue;
            };
            let Some(listens) = &td.listens else { continue };
            for l in listens {
                let triggers = l.triggers.as_deref().unwrap_or(&l.event);
                if let Some(src) = listen_source_trait(&l.source) {
                    listen_index
                        .entry((td.name.clone(), triggers.to_string()))
                        .or_default()
                        .push((src.to_string(), l.event.to_string(), l.payload_mapping.clone()));
                }
            }
        }
    }

    let mut paths = Vec::new();
    for st in non_main_slot_transitions(schema)? {
        match listen_index.get(&(st.trait_name.clone(), st.event.clone())) {
            Some(routes) => {
                for (src_trait, src_event, mapping) in routes {
                    paths.push(ModalOpenPath {
                        source_trait: src_trait.clone(),
                        source_event: src_event.clone(),
                        payload_mapping: mapping.clone(),
                        modal_trait: st.trait_name.clone(),
                        slot: st.slot.clone(),
                        modal_event: st.event.clone(),
                    });
                }
            }
            None => paths.push(ModalOpenPath {
                source_trait: st.trait_name.clone(),
                source_event: st.event.clone(),
                modal_trait: st.trait_name,
                slot: st.slot,
                modal_event: st.event,
                payload_mapping: None,
            }),
        }
    }
    Ok(paths)
}

fn listen_source_trait(source: &Option<orbital_core_base::schema::types::ListenSource>) -> Option<&str> {
    use orbital_core_base::schema::types::ListenSource;
    match source {
        Some(ListenSource::Trait { trait_name, .. }) | Some(ListenSource::Orbital { trait_name, .. }) => {
            Some(trait_name.as_str())
        }
        _ => None,
    }
}

/// Traits that render NOTHING in their initial state and render ONLY into overlay
/// slots (modal/drawer/overlay/…) for the rest of their lifetime — a `std-modal`
/// `closed` or `std-confirmation` `idle` composed purely to be opened later. Such a
/// trait's content is legitimately absent from a plain post-INIT walk; the L2 render
/// probe's overlay-open pass (`modal_open_paths`) is the check that actually drives
/// and verifies it, so the main coverage pass must not flag its unresolved `<trait.X/>`
/// embed as a miss.
///
/// A trait qualifies when: (1) its `INIT` transition(s) out of the initial state — the
/// boot-time render Pass 1's `trait_content()` snapshot actually captures — carry no
/// `render-ui` effect, and (2) every `render-ui` effect anywhere in the trait (INIT or
/// otherwise, including a later close/cancel arm that CLEARS the overlay) targets a
/// non-`main` slot (`slot_role` != `SlotRole::Main`) — so it never has, and never will,
/// inline content of its own. Condition (1) is scoped to `INIT` (not "any transition
/// landing on initial") because a modal's own close arm legitimately lands back on the
/// initial state WITH a `render-ui <overlay> null` clearing effect — that must not
/// disqualify it.
pub fn overlay_only_traits(
    schema: &OrbitalSchema,
) -> Result<std::collections::HashSet<String>, orbital_core_base::language_data::LanguageDataError> {
    let mut out = std::collections::HashSet::new();
    for orbital in &schema.orbitals {
        for tr in &orbital.traits {
            let Some(td) = linked(tr) else {
                continue;
            };
            let sm = &td.state_machine;
            let Some(initial) = sm.states.iter().find(|s| s.is_initial.unwrap_or(false)) else {
                continue;
            };

            let mut initial_has_render = false;
            let mut render_slots: Vec<String> = Vec::new();
            for t in &sm.transitions {
                let Some(effects) = &t.effects else { continue };
                for eff in effects {
                    if let Some(orbital_core_base::effect_types::Effect::RenderUi { slot, .. }) =
                        orbital_core_base::effect_types::parse_effect(eff)?
                    {
                        if t.event == "INIT" && t.from.matches(&initial.name) {
                            initial_has_render = true;
                        }
                        render_slots.push(slot);
                    }
                }
            }

            let only_overlay =
                !render_slots.is_empty() && render_slots.iter().all(|s| slot_role(s) != SlotRole::Main);
            if !initial_has_render && only_overlay {
                out.insert(td.name.clone());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    /// §104: a `(render-ui <slot> null)` CLOSE arm must never be counted as an "open"
    /// path — only the transition that renders real content into the modal slot is.
    /// Before this fix `non_main_slot_transitions` admitted both `OPEN` and `SAVE`
    /// (both target the `modal` slot), so `modal_open_paths` drove `SAVE` directly with
    /// an empty payload as if it opened something, cascading a bare `listens { X.SAVE ->
    /// ... }` route with no data — the L2 render-probe artifact behind the spurious
    /// `@Create denied` / `unresolved binding '@payload.id'` lines on `std-realtime-chat`.
    #[test]
    fn non_main_slot_transitions_excludes_null_content_close_arms() {
        let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
            "name": "App",
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Modal",
                    "linkedEntity": "Item",
                    "stateMachine": {
                        "states": [
                            { "name": "closed", "isInitial": true },
                            { "name": "open" }
                        ],
                        "transitions": [
                            { "from": "closed", "to": "open", "event": "OPEN",
                              "effects": [["render-ui", "modal", { "type": "form" }]] },
                            { "from": "open", "to": "closed", "event": "SAVE",
                              "effects": [["render-ui", "modal", null]] },
                            { "from": "open", "to": "closed", "event": "CLOSE",
                              "effects": [["render-ui", "modal", null]] }
                        ]
                    }
                }]
            }]
        })))
        .unwrap();

        let transitions = non_main_slot_transitions(&schema).expect("table");
        let events: Vec<&str> = transitions.iter().map(|t| t.event.as_str()).collect();
        assert_eq!(
            events,
            vec!["OPEN"],
            "only the real-content OPEN transition should be enumerated, got {events:?}"
        );
    }

    fn modal_only_schema(closed: serde_json::Value) -> OrbitalSchema {
        from_json_value(&(serde_json::json!({
            "name": "App",
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Modal",
                    "linkedEntity": "Item",
                    "stateMachine": {
                        "states": [closed, { "name": "open" }],
                        "transitions": [
                            { "from": "closed", "to": "open", "event": "OPEN",
                              "effects": [["render-ui", "modal", { "type": "form" }]] }
                        ]
                    }
                }]
            }]
        })))
        .unwrap()
    }

    #[test]
    fn a_machine_with_no_initial_state_is_not_read_as_overlay_only() {
        let schema = modal_only_schema(serde_json::json!({ "name": "closed" }));
        assert!(overlay_only_traits(&schema).expect("table").is_empty());
    }

    #[test]
    fn control_a_machine_with_a_marked_initial_state_is_overlay_only() {
        let schema = modal_only_schema(serde_json::json!({ "name": "closed", "isInitial": true }));
        assert!(overlay_only_traits(&schema).expect("table").contains("Modal"));
    }

    #[test]
    fn g_orb_068_a_modal_opened_from_two_routes_keeps_both() {
        let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
            "name": "App",
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Modal",
                    "linkedEntity": "Item",
                    "stateMachine": {
                        "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
                        "transitions": [
                            { "from": "closed", "to": "open", "event": "OPEN",
                              "effects": [["render-ui", "modal", { "type": "form" }]] }
                        ]
                    },
                    "listens": [
                        { "event": "TAG_SELECTED", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Browse" } },
                        { "event": "RELATION_OPEN", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Details" } }
                    ]
                }]
            }]
        })))
        .unwrap();
        let mut routes: Vec<(String, String)> = modal_open_paths(&schema)
            .expect("table")
            .into_iter()
            .map(|p| (p.source_trait, p.source_event))
            .collect();
        routes.sort();
        assert_eq!(
            routes,
            vec![
                ("Browse".to_string(), "TAG_SELECTED".to_string()),
                ("Details".to_string(), "RELATION_OPEN".to_string())
            ]
        );
    }
}
