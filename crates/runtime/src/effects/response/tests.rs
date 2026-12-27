#[test]
fn a_bus_event_source_round_trips_pending_key() {
    let wire = serde_json::json!({ "trait": "Form", "pendingKey": "k-1" });
    let parsed: super::BusEventSource = from_json_value(&wire).expect("parses");
    assert_eq!(parsed.pending_key.as_deref(), Some("k-1"));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
    let bare = serde_json::to_value(super::BusEventSource::from_trait("Form")).unwrap();
    assert_eq!(bare, serde_json::json!({ "trait": "Form" }));
}

#[test]
fn a_mount_seed_accepts_only_lifecycle_events() {
    for e in ["INIT", "LOAD", "$MOUNT"] {
        let wire = serde_json::json!({ "trait": "T", "event": e });
        let seed: super::MountSeed =
            from_json_value(&wire).expect("lifecycle parses");
        assert_eq!(seed.event.as_str(), e);
        assert_eq!(serde_json::to_value(&seed).unwrap(), wire);
    }
    let bad = serde_json::json!({ "trait": "T", "event": "SAVE" });
    assert!(from_json_value::<super::MountSeed>(&bad).is_err());
}

#[test]
fn an_effect_failed_rejection_has_the_core_wire_shape() {
    let wire = serde_json::json!({ "code": "effect-failed", "trait": "Preview", "from": "idle", "event": "INIT", "error": "boom" });
    let parsed: super::TransitionRejection =
        from_json_value(&wire).expect("parses");
    assert_eq!(parsed.code, super::TransitionRejectionCode::EffectFailed);
    assert_eq!(parsed.error.as_deref(), Some("boom"));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
}

#[test]
fn control_a_rejection_without_an_error_omits_the_field() {
    let wire = serde_json::json!({ "code": "no-matching-transition", "trait": "Preview", "event": "SAVE" });
    let parsed: super::TransitionRejection =
        from_json_value(&wire).expect("parses");
    assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
}

fn painted(trait_name: &str, slot: &str) -> (String, Effect) {
    (
        trait_name.to_string(),
        Effect::RenderUi {
            slot: slot.to_string(),
            content: Value::Null,
        },
    )
}

fn response_of(paints: &[(String, Effect)]) -> EventResponse {
    let mut r = EventResponse::default();
    for (t, e) in paints {
        let ce = ClientEffect::from_effect(e).unwrap();
        r.client_effects_by_trait
            .get_or_insert_with(Vec::new)
            .push(ClientEffectByTrait {
                trait_name: t.clone(),
                effect: ce,
                event: None,
                from_state: None,
                callsite_payload: None,
                repaint: None,
            });
    }
    r
}

#[test]
fn drop_renders_of_removes_only_the_named_trait_slot_from_both_lists() {
    let mut r = response_of(&[
        painted("Hud", "hud"),
        painted("Hud", "side"),
        painted("Other", "hud"),
    ]);
    r.drop_renders_of(
        &[("Hud".to_string(), "hud".to_string())]
            .into_iter()
            .collect(),
    );
    let kept: Vec<_> = r
        .client_effects_by_trait
        .as_ref()
        .unwrap()
        .iter()
        .map(|e| e.trait_name.clone())
        .collect();
    assert_eq!(kept, vec!["Hud", "Other"]);
    assert_eq!(r.client_effects().len(), 2);
}

#[test]
fn control_drop_renders_of_an_empty_set_changes_nothing() {
    let mut r = response_of(&[painted("Hud", "hud")]);
    let before = r.clone();
    r.drop_renders_of(&Default::default());
    assert_eq!(r, before);
}

#[test]
fn bus_event_source_fields_are_exactly_the_wire_keys() {
    let full = BusEventSource {
        orbital: Some(String::new()),
        orbital_id: Some(orbital_core_base::identity::OrbitalId::try_from("orb_a").unwrap()),
        r#trait: Some(String::new()),
        trait_id: Some(orbital_core_base::identity::TraitId::try_from("trt_a").unwrap()),
        event_id: Some(orbital_core_base::identity::EventId::try_from("evt_a").unwrap()),
        transition: Some("".into()),
        tick: Some("".into()),
        from_bridge: Some(true),
        dispatched: Some(true),
        origin_client_id: Some(String::new()),
        pending_key: Some("".into()),
        persist_success: Some(true),
        persist_before: Some(true),
        rows: Some(orbital_core_base::bus_event::RowTag::Batch),
        instance_key: Some(String::new()),
        declared_emits: None,
    };
    let json = serde_json::to_value(full).unwrap();
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    // `pendingKey` is a UI activation key and `persistSuccess`/`persistBefore`/`rows` live-push marks: on the wire,
    // but not `@event.source` bindings.
    let mut declared = super::BUS_EVENT_SOURCE_FIELDS.to_vec();
    declared.push("pendingKey");
    declared.push("persistSuccess");
    declared.push("persistBefore");
    declared.push("rows");
    declared.sort_unstable();
    assert_eq!(keys, declared);
}

#[test]
fn a_row_tag_is_on_the_wire_only_when_set() {
    use orbital_core_base::bus_event::RowTag;
    let bare = BusEventSource::from_trait("Notes");
    assert_eq!(serde_json::to_value(&bare).unwrap(), serde_json::json!({ "trait": "Notes" }));
    for (tag, wire) in [(RowTag::Entity("Note".into()), serde_json::json!({ "entity": "Note" })), (RowTag::Batch, serde_json::json!("batch"))] {
        let tagged = BusEventSource { rows: Some(tag), ..bare.clone() };
        let json = serde_json::to_value(&tagged).unwrap();
        assert_eq!(json["rows"], wire);
        assert_eq!(orbital_core_base::json_value::from_json_value::<BusEventSource>(&json).unwrap(), tagged);
    }
}

use orbital_core_base::json_value::from_json_value;
use super::*;
use crate::process_result::ProcessEventResult;

/// `@almadar/core` `ClientEffectByTrait.callsitePayload` (2026-09-30, G-ORB-025): an
/// embedded child's frame carries the payload it was composed with; absent stays absent.
#[test]
fn client_effect_by_trait_carries_the_optional_callsite_payload() {
    let wire = serde_json::json!({
        "traitName": "Body",
        "effect": ["render-ui", "main", { "type": "timeline" }],
        "callsitePayload": { "data": [{ "id": "e1" }] }
    });
    let parsed: ClientEffectByTrait = from_json_value(&wire).expect("wire shape");
    assert!(parsed.callsite_payload.is_some());
    assert_eq!(
        serde_json::to_value(&parsed).unwrap()["callsitePayload"],
        wire["callsitePayload"]
    );

    let bare = serde_json::json!({ "traitName": "Body", "effect": ["render-ui", "main", { "type": "timeline" }] });
    let parsed: ClientEffectByTrait = from_json_value(&bare).expect("wire shape");
    assert!(parsed.callsite_payload.is_none());
    assert!(serde_json::to_value(&parsed)
        .unwrap()
        .get("callsitePayload")
        .is_none());
}

fn denied_persist() -> ServerEffectResult {
    ServerEffectResult {
        effect: ServerEffectKind::Persist,
        action: Some("create".into()),
        entity_type: Some("Note".into()),
        name: None,
        data: None,
        success: false,
        denied: Some(true),
        error: Some("access denied".into()),
        code: None,
        target: None,
        routed: None,
        persist_before: false,
    }
}

#[test]
fn a_server_denied_persist_appears_on_the_settled_response() {
    let posted = EventResponse {
        success: true,
        effect_results: Some(vec![denied_persist()]),
        ..Default::default()
    };
    let settled = EventResponse::success("idle").with_server_effect_results(&posted);
    assert_eq!(settled.effect_results, Some(vec![denied_persist()]));
}

#[test]
fn the_server_results_follow_the_local_ones() {
    let local = ServerEffectResult {
        success: true,
        denied: None,
        error: None,
        ..denied_persist()
    };
    let mut base = EventResponse::success("idle");
    base.effect_results = Some(vec![local.clone()]);
    let posted = EventResponse {
        effect_results: Some(vec![denied_persist()]),
        ..Default::default()
    };
    let settled = base.with_server_effect_results(&posted);
    assert_eq!(settled.effect_results, Some(vec![local, denied_persist()]));
}

#[test]
fn control_a_server_answer_with_no_outcomes_adds_none() {
    let settled =
        EventResponse::success("idle").with_server_effect_results(&EventResponse::default());
    assert_eq!(settled.effect_results, None);
    let empty = EventResponse {
        effect_results: Some(Vec::new()),
        ..Default::default()
    };
    assert_eq!(
        EventResponse::success("idle")
            .with_server_effect_results(&empty)
            .effect_results,
        None
    );
}

const SESSION_STEP: OwnerStep = OwnerStep { owner: OwnerClass::Session, crossing: false };

/// Pin: the wire spells each owner class in lowercase.
#[test]
fn a_hop_owner_serializes_as_its_class_name() {
    for (owner, text) in [(OwnerClass::Session, "session"), (OwnerClass::Shared, "shared"), (OwnerClass::Row, "row")] {
        let hops = TransitionHop::of_outcomes_owned(&[("Grid".to_string(), fired_with_one_effect())], &[OwnerStep { owner, crossing: true }], false);
        let wire = serde_json::to_value(&hops[0]).unwrap();
        assert_eq!((&wire["owner"], &wire["crossing"]), (&serde_json::json!(text), &serde_json::json!(true)));
    }
}

/// Pin: a frame names only the traits that moved; a dispatch names every one.
#[test]
fn a_frame_answer_names_moved_states_only() {
    let outcomes = [("Still".to_string(), empty_result("idle", true)), ("Moved".to_string(), empty_result("ready", true))];
    let frame = EventResponse::from_frame_results(&outcomes);
    assert_eq!(frame.states.keys().map(String::as_str).collect::<Vec<_>>(), ["Moved"]);
    assert_eq!(EventResponse::from_process_results(&outcomes, "Still", "GO").states.len(), 2);
}

fn empty_result(new_state: &str, executed: bool) -> ProcessEventResult {
    ProcessEventResult {
        ran_as: Default::default(),
        step: 0,
        cost: None,
        notices: Vec::new(),
        event: None,
        executed,
        previous_state: "idle".to_string(),
        new_state: new_state.to_string(),
        effects_executed: 0,
        effect_results: Vec::new(),
        entity_data: crate::shared_entity::SharedEntity::null(),
        linked_entity: "Note".to_string(),
        payload: std::sync::Arc::new(Value::Null),
        entry: None,
        fired_arm: None,
        transition_index: None,
        entity_id: "singleton".into(),
        state_entity_id: "singleton".into(),
        guards: Vec::new(),
        effect_runs: Vec::new(),
        cascade_dropped: Vec::new(),
        cascade_cut: None,
        consumed_emits: Vec::new(),
        emit_source: Default::default(),
        failure: None,
        callsite_payload: None,
        written: crate::shared_entity::SharedEntity::null(),
        drew: None,
    }
}

#[test]
fn a_hop_names_its_fired_arm_without_entity_recording() {
    let mut fired = empty_result("editing", true);
    fired.event = Some("KEY".to_string());
    fired.fired_arm = Some(2);
    let hops = TransitionHop::of_outcomes_owned(&[("Modes".to_string(), fired)], &[SESSION_STEP], true);
    assert_eq!(hops.len(), 1);
    assert_eq!(hops[0].fired_arm, Some(2));
    assert_eq!(hops[0].observed, None);
}

fn fired_with_one_effect() -> ProcessEventResult {
    let mut fired = empty_result("ready", true);
    fired.event = Some("RASM_PLACE".to_string());
    fired.effect_runs = vec![crate::process_result::EffectRun {
        effect: orbital_core_base::schema::sexpr::SExpression::Array(
            vec![
                orbital_core_base::schema::sexpr::SExpression::string("emit"),
                orbital_core_base::schema::sexpr::SExpression::string("RASM_PAINT"),
            ]
            .into(),
        ),
        status: crate::process_result::EffectRunStatus::Executed,
        error: None,
        code: None,
        routed: false,
        nested: None,
        cost: None,
    }];
    fired
}

/// A hop names what ran (trait, from, to, event, arm) for the client fold; its effects are a verifier's (P-049).
#[test]
fn a_hop_without_effect_recording_carries_its_identity_and_no_effects() {
    let hops = TransitionHop::of_outcomes_owned(&[("Grid".to_string(), fired_with_one_effect())], &[SESSION_STEP], false);
    assert_eq!(hops.len(), 1);
    assert_eq!((hops[0].trait_name.as_str(), hops[0].from.as_str(), hops[0].to.as_str(), hops[0].event.as_deref().unwrap_or_default()), ("Grid", "idle", "ready", "RASM_PLACE"));
    assert!(hops[0].effects.is_empty());
}

#[test]
fn control_a_hop_with_effect_recording_carries_its_effects() {
    let hops = TransitionHop::of_outcomes_owned(&[("Grid".to_string(), fired_with_one_effect())], &[SESSION_STEP], true);
    assert_eq!(hops[0].effects.len(), 1);
}

#[test]
fn a_hop_reports_a_compound_effects_nested_effects() {
    use crate::process_result::{EffectRun, EffectRunStatus};
    use orbital_core_base::schema::sexpr::SExpression as S;
    let leaf = |name: &str| EffectRun {
        effect: S::Array(vec![S::string(name)].into()),
        status: EffectRunStatus::Executed,
        error: None,
        code: None,
        routed: false,
        nested: None,
        cost: None,
    };
    let mut fired = empty_result("ready", true);
    fired.event = Some("GO".to_string());
    fired.effect_runs = vec![EffectRun { effect: S::Array(vec![S::string("do")].into()), nested: Some(vec![leaf("set"), leaf("emit")]), ..leaf("do") }, leaf("render-ui")];
    let hops = TransitionHop::of_outcomes_owned(&[("Grid".to_string(), fired)], &[SESSION_STEP], true);
    let nested = hops[0].effects[0].nested.as_ref().expect("a compound carries its nested list");
    assert_eq!(nested.iter().map(|e| e.effect_type.as_str()).collect::<Vec<_>>(), ["set", "emit"]);
    assert_eq!(hops[0].effects[1].nested, None);
}

#[test]
fn control_an_unfired_step_is_no_hop() {
    let mut blocked = empty_result("idle", false);
    blocked.event = Some("KEY".to_string());
    assert!(TransitionHop::of_outcomes_owned(&[("Modes".to_string(), blocked)], &[SESSION_STEP], true).is_empty());
}

fn bulk_value(rows: usize) -> Value {
    let rows: Vec<serde_json::Value> = (0..rows).map(|i| serde_json::json!({ "id": format!("u{i}"), "name": "unit" })).collect();
    from_json_value(&serde_json::Value::Array(rows)).expect("rows parse")
}

fn persist_create(rows: usize) -> Effect {
    Effect::Persist {
        operation: orbital_core_base::effect_types::PersistOperation::Create,
        entity_type: "Unit".to_string(),
        data: bulk_value(rows),
        id: Some("u0".to_string()),
        emit: None,
        guard: None,
        before: false,
    }
}

fn persist_batch(rows: usize) -> Effect {
    Effect::PersistBatch { ops: bulk_value(rows), emit: None, targets: None }
}

fn result_with(effects: Vec<EffectResult>) -> ProcessEventResult {
    let mut result = empty_result("idle", true);
    result.effects_executed = u32::try_from(effects.len()).unwrap();
    result.effect_results = effects;
    result
}

#[test]
fn control_an_unreleased_result_holds_its_persist_rows() {
    let result = result_with(vec![
        EffectResult::executed(persist_create(500)),
        EffectResult::executed(persist_batch(500)),
    ]);
    assert!(matches!(&result.effect_results[0].effect, Effect::Persist { data, .. } if !data.is_null()));
    assert!(matches!(&result.effect_results[1].effect, Effect::PersistBatch { ops, .. } if !ops.is_null()));
}

#[test]
fn a_released_result_no_longer_holds_a_persists_data() {
    let released = result_with(vec![EffectResult::executed(persist_create(500))]).released();
    let Effect::Persist { data, .. } = &released.effect_results[0].effect else {
        panic!("the persist stays in the results");
    };
    assert!(data.is_null(), "the row data of a finished persist is not kept for the whole dispatch");
}

#[test]
fn a_released_result_no_longer_holds_a_persist_batchs_rows() {
    let released = result_with(vec![EffectResult::executed(persist_batch(500))]).released();
    let Effect::PersistBatch { ops, .. } = &released.effect_results[0].effect else {
        panic!("the batch stays in the results");
    };
    assert!(ops.is_null(), "the rows of a finished batch are not kept for the whole dispatch");
}

#[test]
fn a_released_zero_row_batch_stays_a_batch_with_no_rows() {
    let released = result_with(vec![EffectResult::executed(persist_batch(0))]).released();
    let Effect::PersistBatch { ops, .. } = &released.effect_results[0].effect else {
        panic!("the batch stays in the results");
    };
    assert!(ops.is_null() || ops.as_list().is_some_and(|rows| rows.is_empty()));
    assert_eq!(released.effect_results.len(), 1);
}

#[test]
fn a_released_result_keeps_what_a_later_reader_needs_of_a_persist() {
    let mut persist = EffectResult::executed(persist_create(500));
    persist.entity_type = Some("Unit".to_string());
    let released = result_with(vec![persist, EffectResult::executed(persist_batch(3))]).released();
    assert_eq!(released.effects_executed, 2);
    let first = &released.effect_results[0];
    assert!(first.is_executed());
    assert_eq!(first.entity_type.as_deref(), Some("Unit"));
    assert!(matches!(
        &first.effect,
        Effect::Persist { operation: orbital_core_base::effect_types::PersistOperation::Create, entity_type, id: Some(id), .. }
            if entity_type == "Unit" && id == "u0"
    ));
    assert!(released.effect_results[1].is_executed());
    let response = EventResponse::from_process_results(&[("Units".to_string(), released)], "Units", "LOAD");
    let reported = response.effect_results.expect("both persists are reported");
    assert_eq!(reported.len(), 2);
    assert_eq!(reported[0].entity_type.as_deref(), Some("Unit"));
    assert_eq!(reported[0].action.as_deref(), Some("create"));
    assert_eq!(reported[1].action.as_deref(), Some("batch"));
}

#[test]
fn control_a_released_delegated_persist_keeps_its_rows_for_the_leg_that_runs_it() {
    let delegated = EffectResult::delegated(persist_create(500), orbital_core_base::effect_types::RuntimeEnvironment::Server);
    let released = result_with(vec![delegated]).released();
    assert!(matches!(&released.effect_results[0].effect, Effect::Persist { data, .. } if !data.is_null()));
}

#[test]
fn success_and_error_constructors_compile_and_default() {
    let ok = EventResponse::success("browsing");
    assert!(ok.success);
    assert!(ok.emitted_events.is_empty());

    let err = EventResponse::error("Guard failed");
    assert!(!err.success);
    assert_eq!(err.error, Some("Guard failed".to_string()));
}

#[test]
fn from_process_results_fills_states_and_transitioned() {
    let outcomes = [("NoteAppLayout".to_string(), empty_result("browsing", true))];
    let resp = EventResponse::from_process_results(&outcomes, "NoteAppLayout", "INIT");
    assert!(resp.success);
    assert!(resp.transitioned);
    assert_eq!(
        resp.states.get("NoteAppLayout"),
        Some(&"browsing".to_string())
    );
    assert!(resp.guard_failed.is_none());
}

#[test]
fn from_process_results_sets_guard_failed_on_seed_rejection() {
    let outcomes = [("NotePersistor".to_string(), empty_result("idle", false))];
    let resp = EventResponse::from_process_results(&outcomes, "NotePersistor", "CREATE_DRAFT");
    assert_eq!(
        resp.guard_failed.as_deref(),
        Some("NotePersistor.CREATE_DRAFT")
    );
}

#[test]
fn from_process_results_does_not_set_guard_failed_for_non_seed_no_op() {
    // A tolerated no-op host (embed bubble) must not poison guard_failed.
    let outcomes = vec![
        ("Child".to_string(), empty_result("open", true)),
        ("Host".to_string(), empty_result("idle", false)),
    ];
    let resp = EventResponse::from_process_results(&outcomes, "Child", "CREATE_DRAFT");
    assert!(resp.guard_failed.is_none());
}

fn result_of(event: &str, new_state: &str, executed: bool) -> ProcessEventResult {
    ProcessEventResult { event: Some(event.to_string()), ..empty_result(new_state, executed) }
}

/// G-CROSS-1084: the seed ran; a later event of its own trait that found no arm is that event's, not the seed's guard.
#[test]
fn from_process_results_reads_only_the_seed_event_for_guard_failed() {
    let outcomes = vec![
        ("Finder".to_string(), result_of("SEARCH", "loading", true)),
        ("Finder".to_string(), result_of("LOADED", "idle", false)),
    ];
    let resp = EventResponse::from_process_results(&outcomes, "Finder", "SEARCH");
    assert!(resp.guard_failed.is_none(), "{:?}", resp.guard_failed);
}

#[test]
fn control_from_process_results_sets_guard_failed_when_the_seed_event_found_no_arm() {
    let outcomes = [("Finder".to_string(), result_of("SEARCH", "idle", false))];
    let resp = EventResponse::from_process_results(&outcomes, "Finder", "SEARCH");
    assert_eq!(resp.guard_failed.as_deref(), Some("Finder.SEARCH"));
}

fn guard_refused() -> ProcessEventResult {
    use orbital_core_eval::state_machine::types::{ArmGuard, GuardResult};
    let guard = GuardResult {
        passed: false,
        guard: std::sync::Arc::new(orbital_core_base::schema::sexpr::SExpression::Bool(false)),
        value: Value::Bool(false),
        error: None,
    };
    ProcessEventResult { guards: vec![ArmGuard { arm: 0, guard }], ..empty_result("idle", false) }
}

#[test]
fn c55_a_downstream_guard_refusal_is_in_the_programs_answer() {
    let outcomes = [("Entry".to_string(), empty_result("sent", true)), ("Writer".to_string(), guard_refused())];
    let resp = EventResponse::from_process_results(&outcomes, "Entry", "GO");
    let rejections = resp.rejections.expect("the program is told");
    assert_eq!(rejections.len(), 1);
    assert_eq!(rejections[0].code, TransitionRejectionCode::DownstreamGuardRejected);
    assert_eq!(rejections[0].trait_name.as_deref(), Some("Writer"));
    assert!(resp.guard_failed.is_none());
}

#[test]
fn control_c55_a_client_answer_lists_only_the_addressed_traits_refusal() {
    let outcomes = [("Entry".to_string(), guard_refused()), ("Writer".to_string(), guard_refused())];
    let mut resp = EventResponse::from_process_results(&outcomes, "Entry", "GO");
    resp.drop_downstream_refusals();
    let rejections = resp.rejections.expect("the addressed trait's refusal stays");
    let named: Vec<_> = rejections.iter().map(|r| r.trait_name.as_deref()).collect();
    assert_eq!(named, [Some("Entry")]);
    assert_eq!(resp.guard_failed.as_deref(), Some("Entry.GO"));
}

#[test]
fn from_process_result_matches_single_outcome_of_from_process_results() {
    let result = empty_result("browsing", true);
    let single = EventResponse::from_process_result("NoteAppLayout", &result);
    assert_eq!(
        single.states.get("NoteAppLayout"),
        Some(&"browsing".to_string())
    );
    assert!(single.guard_failed.is_none());
}

#[test]
fn emitted_events_always_serialized_as_empty_array() {
    let resp = EventResponse::success("idle");
    let json = serde_json::to_value(&resp).unwrap();
    assert_eq!(json.get("emittedEvents"), Some(&serde_json::json!([])));
}

fn delete_contact() -> Effect {
    Effect::Persist {
        operation: orbital_core_base::effect_types::PersistOperation::Delete,
        entity_type: "Contact".to_string(),
        data: Value::Null,
        id: Some("c1".to_string()),
        emit: None,
        guard: None,
        before: false,
    }
}

#[test]
fn a_persist_delegated_to_the_host_reports_no_result_of_its_own() {
    let mut result = empty_result("idle", true);
    result.effect_results = vec![EffectResult::delegated(
        delete_contact(),
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
    )];
    let resp = EventResponse::from_process_results(&[("Persistor".to_string(), result)], "Persistor", "DO_DELETE");
    assert!(resp.effect_results.unwrap_or_default().is_empty());
}

#[test]
fn control_a_persist_that_failed_here_still_reports_failure() {
    let mut result = empty_result("idle", true);
    result.effect_results = vec![EffectResult::failed(delete_contact(), "Contact c1 not found")];
    let resp = EventResponse::from_process_results(&[("Persistor".to_string(), result)], "Persistor", "DO_DELETE");
    let results = resp.effect_results.expect("a failed persist is reported");
    assert_eq!(results.len(), 1);
    assert!(!results[0].success);
}

#[test]
fn client_effects_from_render_ui_and_emit_split_correctly() {
    let mut result = empty_result("open", true);
    result.effect_results = vec![
        EffectResult::executed(Effect::RenderUi {
            slot: "modal".to_string(),
            content: Value::object(ValueMap::from_iter([(
                "type".into(),
                Value::String(("form".to_string()).into()),
            )])),
        }),
        EffectResult::executed(Effect::Emit {
            event: "DRAFT_CREATED".to_string(),
            payload: Value::Null,
        }),
    ];
    result.emit_source = BusEventSource::from_trait("NotePersistor");
    let outcomes = [("NotePersistor".to_string(), result)];
    let resp = EventResponse::from_process_results(&outcomes, "NotePersistor", "CREATE_DRAFT");

    let effects = resp.client_effects();
    assert_eq!(effects.len(), 1);
    assert!(matches!(effects[0], ClientEffect::RenderUi { .. }));

    let by_trait = resp.client_effects_by_trait.expect("by-trait");
    assert_eq!(by_trait.len(), 1);
    assert_eq!(by_trait[0].trait_name, "NotePersistor");

    assert_eq!(resp.emitted_events.len(), 1);
    assert_eq!(resp.emitted_events[0].event, "DRAFT_CREATED");
    assert_eq!(
        resp.emitted_events[0]
            .source
            .as_ref()
            .and_then(|s| s.r#trait.clone()),
        Some("NotePersistor".to_string())
    );
}

#[test]
fn bus_event_source_round_trip_uses_trait_key() {
    let source = BusEventSource::from_trait("NotePersistor");
    let json = serde_json::to_value(&source).unwrap();
    assert_eq!(json, serde_json::json!({ "trait": "NotePersistor" }));
    let back: BusEventSource = from_json_value(&json).unwrap();
    assert_eq!(back, source);
}

#[test]
fn a_server_effect_result_code_round_trips_every_core_value() {
    for code in ["not-found", "no-row-key", "duplicate-id", "denied", "derived-failed", "undeclared-entity"] {
        let wire = serde_json::json!({ "effect": "persist", "success": false, "code": code });
        let parsed: ServerEffectResult = from_json_value(&wire).expect("parses");
        assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
    }
    let bad = serde_json::json!({ "effect": "persist", "success": false, "code": "forbidden" });
    assert!(from_json_value::<ServerEffectResult>(&bad).is_err());
}

#[test]
fn server_effect_kind_is_kebab_case() {
    let result = ServerEffectResult {
        effect: ServerEffectKind::CallService,
        action: None,
        entity_type: None,
        name: None,
        data: None,
        success: true,
        denied: None,
        error: None,
        code: None,
        target: None,
        routed: None,
        persist_before: false,
    };
    let json = serde_json::to_value(&result).unwrap();
    assert!(json.get("code").is_none(), "code omitted when unset");
    assert_eq!(json.get("effect"), Some(&serde_json::json!("call-service")));
    assert!(json.get("denied").is_none(), "denied omitted when not true");
}

#[test]
fn server_effect_kind_is_spelled_like_the_effect_head() {
    assert_eq!(
        serde_json::to_value(ServerEffectKind::Persist).unwrap(),
        serde_json::json!("persist")
    );
    assert!(from_json_value::<ServerEffectKind>(&(serde_json::json!("swap"))).is_err());
}

#[test]
fn event_request_round_trip_traits_and_entity_by_trait() {
    let json = serde_json::json!({
        "event": "CREATE_DRAFT",
        "targetTrait": "InlineButtonRender3",
        "traits": [{ "trait": "InlineButtonRender3", "from": "click" }],
        "entityByTrait": { "InlineButtonRender3": { "id": "1" } },
    });
    let req: EventRequest = from_json_value(&json).unwrap();
    assert_eq!(req.event, "CREATE_DRAFT");
    assert_eq!(req.target_trait.as_deref(), Some("InlineButtonRender3"));
    assert_eq!(req.traits.as_ref().map(|t| t.len()), Some(1));
    let back = serde_json::to_value(&req).unwrap();
    assert_eq!(back.get("event"), json.get("event"));
    assert_eq!(back.get("targetTrait"), json.get("targetTrait"));
}

#[test]
fn event_request_carries_the_viewer_locale() {
    let req: EventRequest =
        from_json_value(&(serde_json::json!({ "event": "INIT", "locale": "ar" }))).unwrap();
    assert_eq!(req.locale.as_deref(), Some("ar"));
    assert_eq!(
        serde_json::to_value(&req).unwrap().get("locale"),
        Some(&serde_json::json!("ar"))
    );
}

#[test]
fn control_an_event_request_without_a_locale_serializes_none() {
    let req: EventRequest =
        from_json_value(&(serde_json::json!({ "event": "INIT" }))).unwrap();
    assert_eq!(req.locale, None);
    assert_eq!(serde_json::to_value(&req).unwrap().get("locale"), None);
}

fn dispatch_options(options: serde_json::Value) -> impl Fn(&str) -> Option<serde_json::Value> {
    move |key| options.get(key).cloned()
}

#[test]
fn a_dispatch_option_record_parses_into_the_typed_request() {
    let options = serde_json::json!({
        "event": "SAVE", "entityId": "", "targetTrait": "Form", "locale": "ar", "mount": [],
        "traits": [{ "trait": "Form", "from": "idle" }],
    });
    let request = super::EventRequest::from_dispatch(serde_json::json!({ "n": "x" }), dispatch_options(options)).expect("parses");
    assert_eq!(request.event, "SAVE");
    assert_eq!(request.target_trait.as_deref(), Some("Form"));
    assert_eq!(request.locale.as_deref(), Some("ar"));
    assert_eq!(request.entity_id, None, "an empty text is absent");
    assert_eq!(request.mount, None, "an empty list is absent");
    assert_eq!(request.traits.expect("traits").len(), 1);
    assert!(request.payload.is_some());
}

#[test]
fn a_dispatch_option_record_naming_a_route_is_a_mount_of_its_seeds() {
    // As std-http-dispatch passes a route-only leg: an absent mount reads [] and an absent event "".
    for options in [
        serde_json::json!({ "event": "", "mount": [], "route": "/sl/time", "clientId": "c1" }),
        serde_json::json!({ "route": "/sl/time", "clientId": "c1" }),
    ] {
        let request = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(options)).expect("a route-only mount parses");
        assert_eq!(request.mount, Some(Vec::new()), "a route opens a mount of no traits");
        assert_eq!(request.event, "", "a mount of no traits runs no lifecycle event");
        assert_eq!(request.route.as_deref(), Some("/sl/time"));
    }
    let seeded = serde_json::json!({ "event": "INIT", "mount": [{ "trait": "T", "event": "INIT" }], "route": "/time" });
    let request = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(seeded)).expect("parses");
    assert_eq!(request.mount.map(|m| m.len()), Some(1), "control: a route with seeds keeps them");
    assert_eq!(request.event, "INIT");
}

#[test]
fn a_mount_of_no_seeds_with_no_event_is_a_request() {
    // The client kernel's session leg, as std-guest-session forwards it.
    let options = serde_json::json!({ "event": "", "mount": [], "route": "", "clientId": "c1" });
    let request = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(options)).expect("a mount of no seeds parses");
    assert_eq!(request.event, "");
    assert_eq!(request.mount, Some(Vec::new()), "it stays a mount of no traits");
    assert_eq!(request.route, None);
}

#[test]
fn a_reseed_of_only_client_seeds_with_no_event_is_a_request() {
    // A reseed whose seeds the browser all runs itself names none of them, and carries no traits or rows.
    let options = serde_json::json!({ "event": "", "entityId": "", "mount": [], "traits": [], "entityByTrait": {}, "clientId": "c1" });
    let request = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(options)).expect("an empty reseed parses");
    assert_eq!(request.event, "");
    assert_eq!(request.mount_batch(), Some(&[][..]));
}

#[test]
fn control_a_dispatch_with_no_event_and_no_lifecycle_field_is_still_refused() {
    let options = serde_json::json!({ "event": "", "route": "", "unmount": [], "clientId": "c1" });
    let refused = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(options)).unwrap_err();
    assert!(refused.starts_with("program/dispatch: not an event request: "), "{refused}");
}

#[test]
fn a_dispatch_option_record_carrying_seeds_and_no_event_is_a_mount_of_its_seeds() {
    // As std-guest-session forwards a page change: the leg's empty event and route are dropped, its seeds kept.
    let seeded = serde_json::json!({ "event": "", "route": "", "mount": [{ "trait": "T", "event": "INIT" }], "clientId": "c1" });
    let request = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(seeded)).expect("a seeded leg with no event parses");
    assert_eq!(request.mount.map(|m| m.len()), Some(1), "the seeds are the mount batch");
    assert_eq!(request.event, "", "a mount batch names no event");
    let unmount = serde_json::json!({ "event": "", "unmount": ["T"], "clientId": "c1" });
    assert!(super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(unmount)).is_ok(), "an unmount-only leg is a request");
    let frames = serde_json::json!({ "framesSince": 0, "clientId": "c1" });
    assert!(super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(frames)).is_ok(), "a frames ask with no event is a request");
}

#[test]
fn a_dispatch_option_record_naming_a_viewer_is_refused() {
    let options = serde_json::json!({ "event": "SAVE", "viewer": { "id": "u1" } });
    let refused = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(options)).unwrap_err();
    assert!(refused.contains("`viewer` is retired"), "{refused}");
    let null_viewer = serde_json::json!({ "event": "SAVE", "viewer": null });
    assert!(super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(null_viewer)).is_ok(), "control: a null viewer names nobody");
}

#[test]
fn a_dispatch_option_record_that_is_no_event_request_is_refused_with_the_reason() {
    let missing_event = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(serde_json::json!({}))).unwrap_err();
    assert!(missing_event.starts_with("program/dispatch: not an event request: "), "{missing_event}");
    assert!(super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(serde_json::json!({ "event": 3 }))).is_err());
    let bad_mount = serde_json::json!({ "event": "INIT", "mount": [{ "trait": "T", "event": "SAVE" }] });
    assert!(super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(bad_mount)).is_err());
}

fn record_by_serde(value: &orbital_core_base::value::Value) -> Option<super::DeliveryRecord> {
    serde_json::to_value(value).and_then(|v| from_json_value(&v)).ok()
}

fn value_of(json: serde_json::Value) -> orbital_core_base::value::Value {
    from_json_value(&json).unwrap()
}

#[test]
fn a_delivery_record_reads_back_what_its_value_wrote() {
    let source = super::BusEventSource { orbital: Some("Sessions".into()), r#trait: Some("GuestSession".into()), dispatched: Some(true), ..Default::default() };
    let record = super::DeliveryRecord { event: "GUEST_CLIENT".into(), payload: Some(value_of(serde_json::json!({ "guest": "g", "n": [1, 2] }))), source, ..Default::default() };
    assert_eq!(super::DeliveryRecord::from_value(&record.value()), Some(record));
}

#[test]
fn a_delivery_record_shares_its_payload_instead_of_copying_it() {
    let payload = value_of(serde_json::json!({ "program": { "orbitals": [{ "name": "A" }] } }));
    let record = super::super::delivery_record_value("E", &payload, &super::BusEventSource::default());
    let read = super::DeliveryRecord::from_value(&record).expect("a delivery record");
    let (orbital_core_base::value::Value::Object(a), Some(orbital_core_base::value::Value::Object(b))) = (&payload, &read.payload) else { panic!("records") };
    assert!(orbital_core_base::value::Shared::ptr_eq(a, b));
}

#[test]
fn edge_a_delivery_record_reads_as_its_serde_form_did() {
    for json in [
        serde_json::json!({ "event": "E", "payload": null, "source": { "trait": "T" } }),
        serde_json::json!({ "event": "E" }),
        serde_json::json!({ "event": "E", "payload": 3, "source": {}, "extra": true }),
        serde_json::json!({ "event": "E", "source": { "trait": "T", "pendingKey": "k", "dispatched": false } }),
        serde_json::json!({ "payload": {} }),
        serde_json::json!({ "event": 7 }),
        serde_json::json!({ "event": "E", "source": "T" }),
        serde_json::json!(null),
    ] {
        let value = value_of(json.clone());
        assert_eq!(super::DeliveryRecord::from_value(&value), record_by_serde(&value), "{json}");
    }
    assert_eq!(super::DeliveryRecord::from_value(&value_of(serde_json::json!(["E"]))), None, "a delivery record is an object; a list is not one");
}

#[test]
fn every_client_sendable_request_field_is_a_dispatch_key_or_declared_host_only() {
    let every_field = serde_json::json!({
        "event": "E", "eventId": "evt_id", "payload": {}, "entityId": "e", "targetTrait": "T", "clientId": "c", "locale": "en", "tick": "t",
        "sourceTrait": "S", "runTick": { "trait": "T", "tick": "t" }, "traits": [{ "trait": "T", "from": "idle" }], "entityByTrait": {},
        "behavior": "b", "delivery": { "event": "E" }, "dispatchLog": { "prevEvents": [], "prevStates": [] }, "mount": [], "unmount": ["T"],
        "route": "/r", "crumb": "c", "residence": "server", "framesSince": 1, "framesProtocol": 2, "heldPayload": 1, "askedUnder": 7, "clientRef": "b:1",
        "order": { "by": "k", "number": 2, "floor": 1 }, "sight": "hidden",
    });
    let request: super::EventRequest = from_json_value(&every_field).expect("every field parses");
    let super::EventRequest {
        event: _, event_id: _, payload: _, entity_id: _, target_trait: _, client_id: _, locale: _, tick: _, source_trait: _, run_tick: _,
        traits: _, entity_by_trait: _, behavior: _, delivery: _, dispatch_log: _, mount: _, unmount: _, route: _, crumb: _, residence: _,
        frames_since: _, frames_protocol: _, held_payload: _, asked_under: _, client_ref: _, order: _, sight: _,
    } = super::EventRequest::default();
    let wire = serde_json::to_value(&request).unwrap();
    let sent: Vec<&String> = wire.as_object().unwrap().keys().collect();
    assert_eq!(sent.len(), every_field.as_object().unwrap().len(), "a field the sample misses or the wire drops: {sent:?}");
    let known: Vec<&str> = super::DISPATCH_REQUEST_KEYS.iter().copied().chain([super::DISPATCH_TRAITS_KEY]).chain(super::HOST_ONLY_REQUEST_KEYS).collect();
    let unlisted: Vec<&&String> = sent.iter().filter(|key| !known.contains(&key.as_str())).collect();
    assert!(unlisted.is_empty(), "request fields neither forwarded by program/dispatch nor declared host-only: {unlisted:?}");
    assert!(
        super::HOST_ONLY_REQUEST_KEYS.iter().all(|key| !super::DISPATCH_REQUEST_KEYS.contains(key)),
        "control: a key is forwarded or host-only, not both"
    );
}

#[test]
fn a_dispatch_option_record_carries_the_frames_protocol_the_unmount_and_the_tick() {
    let options = serde_json::json!({ "event": "$UNMOUNT", "unmount": ["T"], "framesProtocol": 2, "tick": "beat", "clientId": "c1" });
    let request = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(options)).expect("parses");
    assert_eq!(request.frames_protocol, 2);
    assert_eq!(request.unmount, Some(vec!["T".to_string()]));
    assert_eq!(request.tick.as_deref(), Some("beat"));
    let bare = super::EventRequest::from_dispatch(serde_json::json!({}), dispatch_options(serde_json::json!({ "event": "SAVE" }))).expect("parses");
    assert_eq!((bare.frames_protocol, bare.unmount, bare.tick), (0, None, None), "control: an option the request does not name stays absent");
}

#[test]
fn a_response_stamps_the_hops_its_outcomes_ran_and_none_for_no_outcomes() {
    let kernel = crate::kernel::RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        std::sync::Arc::new(crate::entity_source::InMemoryEntityCache::new()),
        crate::support::config(),
    );
    let mut response = super::EventResponse::success("");
    response.transitions = Some(Vec::new());
    kernel.stamp_hops(&mut response, &[]);
    assert!(response.transitions.is_none(), "no step ran, no hop is listed");
}

fn delivery_of(payload: Option<serde_json::Value>) -> super::DeliveryRecord {
    super::DeliveryRecord { event: "SAVE".into(), payload: payload.map(value_of), ..Default::default() }
}

#[test]
fn a_delivery_leaves_its_payload_to_the_request_that_carries_it() {
    let payload = value_of(serde_json::json!({ "source": "x".repeat(64) }));
    let compact = delivery_of(Some(serde_json::json!({ "source": "x".repeat(64) }))).compacted(Some(&payload));
    assert!(compact.payload.is_none() && compact.payload_from_request, "the wire states the payload once");
    assert!(!serde_json::to_string(&compact).unwrap().contains("xxxx"), "the delivery's own JSON carries no copy");
    assert_eq!(compact.resolved(Some(&payload)).payload, Some(payload.clone()), "the host reads it back from the request");
}

#[test]
fn the_awaiting_sidecar_of_a_leg_is_not_part_of_the_delivery_payload() {
    let delivered = serde_json::json!({ "n": 1 });
    let on_the_wire = value_of(serde_json::json!({ "n": 1, "_awaitingInit": ["T"] }));
    let compact = delivery_of(Some(delivered.clone())).compacted(Some(&on_the_wire));
    assert!(compact.payload_from_request);
    assert_eq!(compact.resolved(Some(&on_the_wire)).payload, Some(value_of(delivered)), "resolved as the host dispatches the payload");
}

#[test]
fn a_delivery_whose_payload_differs_from_the_requests_keeps_its_own() {
    let mapped = value_of(serde_json::json!({ "n": 2 }));
    let record = delivery_of(Some(serde_json::json!({ "n": 1 }))).compacted(Some(&mapped));
    assert!(!record.payload_from_request && record.payload.is_some(), "control: a mapped payload is not the delivered one");
    let empty = value_of(serde_json::json!({}));
    let kept = delivery_of(Some(serde_json::json!({}))).compacted(Some(&empty));
    assert!(!kept.payload_from_request, "edge: an empty object reads back as no payload, so it stays");
    let none = delivery_of(None).compacted(None);
    assert!(!none.payload_from_request && none.resolved(None).payload.is_none());
}

fn long_shared_text() -> orbital_core_base::value::Shared<String> {
    orbital_core_base::value::Shared::new("w".repeat(orbital_core_base::held_values::HELD_TEXT_MIN))
}

fn entity_holding(text: &orbital_core_base::value::Shared<String>) -> Value {
    let mut fields = orbital_core_base::value::ValueMap::default();
    fields.insert("wgsl".into(), Value::String(orbital_core_base::value::Shared::clone(text)));
    Value::Object(orbital_core_base::value::Shared::new(fields))
}

fn held_json<T: serde::Serialize>(value: &T) -> String {
    let mut held = orbital_core_base::held_values::HeldValues::new();
    orbital_core_base::held_values::to_js_readable_json_held(value, &mut held).expect("held json")
}

// EXEC-DIST-16: a verifier's hop record crosses what the kernel shares once, like a render does.
#[test]
fn an_observed_hops_shared_text_crosses_once() {
    let shader = long_shared_text();
    let observed = HopObservation { payload: entity_holding(&shader), entity_before: entity_holding(&shader), entity_after: entity_holding(&shader) };
    let out = held_json(&observed);
    assert_eq!(out.matches(shader.as_str()).count(), 1, "{out}");
}

#[test]
fn a_server_results_shared_text_crosses_once() {
    let shader = long_shared_text();
    let mut result = denied_persist();
    result.data = Some(entity_holding(&shader));
    let out = held_json(&vec![result.clone(), result]);
    assert_eq!(out.matches(shader.as_str()).count(), 1, "{out}");
}

#[test]
fn control_the_plain_encoder_writes_an_observed_hops_text_in_full() {
    let shader = long_shared_text();
    let observed = HopObservation { payload: entity_holding(&shader), entity_before: entity_holding(&shader), entity_after: entity_holding(&shader) };
    let out = orbital_core_base::js_readable::to_js_readable_json(&observed).expect("plain");
    assert_eq!(out.matches(shader.as_str()).count(), 3);
}

#[test]
fn a_refusal_code_is_spelled_as_it_is_written_on_the_wire() {
    use TransitionRejectionCode::*;
    for code in [
        NoMatchingTransition, GuardRejected, NoDispatchableTraits, NotAnExternalInput, InboundOnlyEvent, EffectFailed, LocaleNotDeclared,
        ClientCircuitStateRefused, RepaintFailed, CascadeCapped, NotClientSendable, DownstreamGuardRejected,
    ] {
        assert_eq!(serde_json::to_value(code).unwrap(), code.as_str());
    }
}
