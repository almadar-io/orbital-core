// What a host posts for a dispatch and a mount, and how it folds the answer (twins of `postServerLeg`, `postMountLeg`, `foldBase`/`changedSinceCarried` in `almadar-runtime/src/evaluation/client-role.ts`; ui `BrowserPlayground.wire`, `Chat.realtime-chat`, `Riya.boot-order`).

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::ValueMap;
use orbital_core_runtime::effects::{LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::EmbeddedKernel;
use serde_json::json;
use std::collections::HashSet;
use {
    orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value,
    orbital_core_runtime::effects::response::EventResponse,
};

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "shop",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Item", "persistence": "persistent", "collection": "items",
                "fields": [{ "name": "id", "type": "string" }, { "name": "note", "type": "string" }, { "name": "count", "type": "number" }] },
            "traits": [
                { "name": "Lister", "linkedEntity": "Item",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "open" }],
                    "transitions": [
                        { "from": "idle", "to": "open", "event": "INIT", "effects": [] },
                        { "from": "open", "to": "open", "event": "LOAD", "effects": [["fetch", "Item", {}]] }] } },
                { "name": "Loader", "linkedEntity": "Item",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }],
                    "transitions": [{ "from": "idle", "to": "ready", "event": "INIT", "effects": [["fetch", "Item", {}]] }] } },
                { "name": "Badge", "linkedEntity": "Scratch", "dispatch": "client",
                  "stateMachine": {
                    "states": [{ "name": "off", "isInitial": true }, { "name": "on" }],
                    "transitions": [{ "from": "off", "to": "on", "event": "INIT", "effects": [] }] } }
            ]
        }, {
            "name": "Scratchpad",
            "entity": { "name": "Scratch", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": []
        }]
    }))
    .unwrap()
}

fn kernel() -> EmbeddedKernel {
    EmbeddedKernel::new(schema(), "c1", crate::support::SCHEDULER).unwrap()
}

fn seed(t: &str) -> MountSeed {
    MountSeed {
        r#trait: t.to_string(),
        event: LifecycleEvent::Init,
    }
}

#[test]
fn a_mount_posts_one_leg_per_orbital_for_the_seeds_that_delegated() {
    let k = kernel();
    let mount = k
        .dispatch_mount(
            &[seed("Lister"), seed("Loader"), seed("Badge")],
            None,
            Value::Null,
        )
        .unwrap();
    assert!(mount.failed.is_none());
    assert_eq!(mount.seeds.len(), 3);
    assert_eq!(mount.legs.len(), 1);
    let leg = &mount.legs[0];
    assert_eq!(leg.orbital, "Shop");
    assert_eq!(
        leg.seeds
            .iter()
            .map(|s| s.trait_name.as_str())
            .collect::<Vec<_>>(),
        vec!["Lister", "Loader"]
    );
    assert_eq!(leg.leg.mount.as_ref().map(Vec::len), Some(2));
    assert_eq!(leg.leg.client_id.as_deref(), Some("c1"));
}

#[test]
fn a_stateful_host_is_also_posted_the_server_backed_seed_that_delegated_nothing() {
    let k = kernel();
    let mount = k
        .dispatch_mount(
            &[seed("Lister"), seed("Loader"), seed("Badge")],
            None,
            Value::Null,
        )
        .unwrap();
    assert_eq!(mount.stateful_legs.len(), 1);
    let names: Vec<&str> = mount.stateful_legs[0]
        .seeds
        .iter()
        .map(|s| s.trait_name.as_str())
        .collect();
    assert_eq!(names, vec!["Lister", "Loader"]);
    assert_eq!(
        mount.stateful_legs[0].leg.mount.as_ref().map(Vec::len),
        Some(2)
    );
}

#[test]
fn control_a_mount_of_client_only_seeds_posts_nothing() {
    let mount = kernel()
        .dispatch_mount(&[seed("Badge")], None, Value::Null)
        .unwrap();
    assert!(mount.legs.is_empty() && mount.stateful_legs.is_empty());
}

#[test]
fn a_failing_seed_stops_the_mount_and_is_named() {
    let mount = kernel()
        .dispatch_mount(&[seed("Badge"), seed("Missing")], None, Value::Null)
        .unwrap();
    let failed = mount.failed.expect("a failed seed");
    assert_eq!(failed.trait_name, "Missing");
    assert_eq!(failed.event, "INIT");
    assert!(mount.legs.is_empty());
}

fn reseed(k: &EmbeddedKernel, orbital: &str) -> serde_json::Value {
    let plan = orbital_core_runtime::client::bridge::plans::reseed(k, &json!({ "orbital": orbital, "locale": "ar" }).to_string(), orbital_core_runtime::client::bridge::HostTopology::default()).unwrap();
    serde_json::to_value(&plan).unwrap()
}

/// EXEC-DIST-19: the kernel keeps what it mounted, so a host refused with `SESSION_ENDED` names only where the leg went;
/// the plan mounts again the seeds that ran on that orbital, with the mount's route and the host's locale.
#[test]
fn a_reseed_mounts_again_the_seeds_the_kernel_mounted_on_the_refused_orbital() {
    let k = kernel();
    let mount = k.dispatch_route_mount_crumbed(Some("/shop"), Some("c-1"), &[seed("Loader"), seed("Badge")], None, row(json!({ "name": "project-friday" }))).unwrap();
    assert!(mount.failed.is_none());
    let plan = reseed(&k, "Shop");
    let legs = plan["legs"].as_array().unwrap();
    assert_eq!(legs.len(), 1, "{plan}");
    assert_eq!(legs[0]["orbital"], "Shop");
    assert_eq!(legs[0]["foldOnlyOnSuccess"], false);
    let mounted: Vec<&str> = legs[0]["leg"]["mount"].as_array().unwrap().iter().filter_map(|s| s["trait"].as_str()).collect();
    assert_eq!(mounted, ["Loader"], "Badge is the browser's own: its host never mounted it (EXEC-DIST-10)");
    assert_eq!((legs[0]["leg"]["route"].as_str(), legs[0]["leg"]["crumb"].as_str(), legs[0]["leg"]["locale"].as_str()), (Some("/shop"), Some("c-1"), Some("ar")));
    assert_eq!(legs[0]["leg"]["payload"], json!({ "name": "project-friday" }));
}

#[test]
fn a_seedless_mount_reseeds_with_an_empty_mount_of_its_route_and_crumb() {
    let k = kernel();
    k.dispatch_route_mount_crumbed(Some("/live/set-1"), Some("Set"), &[], None, Value::Null).unwrap();
    let plan = reseed(&k, "Shop");
    let legs = plan["legs"].as_array().unwrap();
    assert_eq!(legs.len(), 1, "{plan}");
    assert_eq!(legs[0]["leg"]["mount"], json!([]));
    assert_eq!((legs[0]["leg"]["route"].as_str(), legs[0]["leg"]["crumb"].as_str()), (Some("/live/set-1"), Some("Set")));
}

#[test]
fn control_a_kernel_that_mounted_nothing_reseeds_with_an_empty_mount_of_the_route_it_entered() {
    let k = kernel();
    k.enter(Some("/shop"), "page", Vec::new()).unwrap();
    let plan = reseed(&k, "Shop");
    let legs = plan["legs"].as_array().unwrap();
    assert_eq!(legs.len(), 1, "{plan}");
    assert_eq!(legs[0]["foldOnlyOnSuccess"], true);
    assert_eq!(legs[0]["leg"]["route"], "/shop");
}

#[test]
fn edge_a_failed_mount_is_not_kept_for_a_reseed() {
    let k = kernel();
    k.dispatch_mount(&[seed("Loader"), seed("Missing")], None, Value::Null).unwrap();
    assert!(k.reseed_record().mounted.is_empty());
}

fn row(v: serde_json::Value) -> Value {
    from_json_value(&v).unwrap()
}

fn answer(rows: ValueMap) -> EventResponse {
    EventResponse {
        success: true,
        frames: Some(orbital_core_runtime::effects::FrameDelta::absolute(
            rows.into_iter().map(|(frame, row)| (frame.to_string(), row.as_object().unwrap().clone())),
        )),
        ..Default::default()
    }
}

fn frame(k: &EmbeddedKernel, t: &str) -> serde_json::Value {
    serde_json::to_value(k.kernel().program_turn().snapshot_trait(t, None).entity).unwrap()
}

/// A frame the client holds outside any flight is what it acknowledged: a host's write to the host's frame replaces it
/// (EXEC-DIST-7a); only an open flight's prediction is laid over the host's value.
#[test]
fn a_host_write_replaces_a_value_no_flight_predicted() {
    let k = kernel();
    k.kernel().program_turn().restore_trait(
        "Loader",
        None,
        orbital_core_runtime::kernel::TraitSnapshot {
            state: String::new(),
            entity: row(json!({ "id": "singleton", "note": "typing" })),
        },
    );
    let echo = answer(ValueMap::from([("Loader".into(),
        row(json!({ "id": "singleton", "note": "old" })),
    )]));
    k.apply_server_response_since(&echo, &HashSet::new(), None)
        .unwrap();
    assert_eq!(frame(&k, "Loader")["note"], json!("old"));
}

#[test]
fn a_row_with_no_carried_counterpart_folds_whole() {
    let k = kernel();
    let echo = answer(ValueMap::from([("Loader".into(),
        row(json!({ "id": "singleton", "note": "fresh" })),
    )]));
    k.apply_server_response_since(&echo, &HashSet::new(), None)
        .unwrap();
    assert_eq!(frame(&k, "Loader")["note"], json!("fresh"));
}

#[test]
fn a_dispatch_traces_its_executed_hops() {
    let k = kernel();
    let wire = k.dispatch("Badge", None, "INIT", Value::Null).unwrap();
    let hops = wire.response.transitions.expect("a trace");
    assert_eq!(hops.len(), 1);
    assert_eq!(
        (
            hops[0].trait_name.as_str(),
            hops[0].from.as_str(),
            hops[0].to.as_str(),
            hops[0].event.as_deref().unwrap_or_default()
        ),
        ("Badge", "off", "on", "INIT")
    );
}

#[test]
fn control_a_rejected_dispatch_has_no_trace() {
    let k = kernel();
    let wire = k.dispatch("Badge", None, "LOAD", Value::Null).unwrap();
    assert!(wire.response.transitions.is_none());
}

#[test]
fn a_mount_leg_addresses_the_entity_the_mount_named_and_none_otherwise() {
    let k = kernel();
    let named = k
        .dispatch_mount(&[seed("Loader")], Some("row-7"), Value::Null)
        .unwrap();
    assert_eq!(named.legs[0].leg.entity_id.as_deref(), Some("row-7"));
    let anonymous = kernel()
        .dispatch_mount(&[seed("Loader")], None, Value::Null)
        .unwrap();
    assert_eq!(anonymous.legs[0].leg.entity_id, None);
}

fn awaiting_init(leg: &orbital_core_runtime::effects::response::EventRequest) -> Vec<String> {
    let payload = serde_json::to_value(leg.payload.clone()).unwrap();
    let mut names: Vec<String> = payload["_awaitingInit"]
        .as_array()
        .expect("the leg carries the client's mount")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn a_mount_leg_names_the_server_backed_traits_still_awaiting_their_init() {
    let k = kernel();
    k.mount(vec![
        "Lister".to_string(),
        "Loader".to_string(),
        "Badge".to_string(),
    ]).unwrap();
    let mount = k
        .dispatch_mount(&[seed("Loader")], None, Value::Null)
        .unwrap();
    assert_eq!(
        awaiting_init(&mount.legs[0].leg),
        vec!["Lister".to_string(), "Loader".to_string()],
        "a seeded server trait awaits the host's INIT; Badge is client-only: its INIT never posts"
    );
}

#[test]
fn control_a_mount_leg_awaits_exactly_the_server_seeds_it_posts() {
    let k = kernel();
    k.mount(vec![
        "Lister".to_string(),
        "Loader".to_string(),
        "Badge".to_string(),
    ]).unwrap();
    let mount = k
        .dispatch_mount(
            &[seed("Lister"), seed("Loader"), seed("Badge")],
            None,
            Value::Null,
        )
        .unwrap();
    assert_eq!(awaiting_init(&mount.legs[0].leg), vec!["Lister".to_string(), "Loader".to_string()]);
}

// A leg to a stateful host carries the shared frames its traits read (G-CROSS-260): the host holds every other piece of
// circuit state, but a client-side write into a `[shared]` frame is otherwise never seen by a host step reading that frame.
fn shared_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "Chat",
        "typeContractVersion": 1, "orbitals": [{
            "name": "ChatOrbital",
            "entity": { "name": "Message", "persistence": "persistent", "collection": "messages", "shared": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "activeChannel", "type": "string" }] },
            "traits": [
                { "name": "Room", "linkedEntity": "Message", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SELECT", "effects": [["set", "@entity.activeChannel", "@payload.channel"]] }] } },
                { "name": "Thread", "linkedEntity": "Message", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "guard": ["!=", "@entity.activeChannel", "never"], "effects": [] }] } }
            ]
        }, {
            "name": "NoteOrbital",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Editor", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "TOUCH", "effects": [["set", "@entity.touched", true]] }] } }]
        }]
    }))
    .unwrap()
}

#[test]
fn a_stateful_leg_keeps_the_shared_frame_rows_and_drops_the_rest() {
    let k = EmbeddedKernel::new(shared_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let leg: orbital_core_runtime::effects::response::EventRequest = from_json_value(&json!({
        "event": "INIT",
        "targetTrait": "Thread",
        "traits": [{ "trait": "Thread", "from": "idle" }, { "trait": "Editor", "from": "idle" }],
        "entityByTrait": { "Thread": { "activeChannel": "chan-5" }, "Editor": { "id": "n1" } }
    }))
    .unwrap();
    let shaped = serde_json::to_value(k.stateful_leg(leg)).unwrap();
    assert_eq!(
        shaped["entityByTrait"],
        json!({ "Thread": { "activeChannel": "chan-5" } })
    );
    assert!(shaped.get("traits").is_none());
    assert_eq!(shaped["targetTrait"], json!("Thread"));
}

// EXEC-DIST-11 (G-CROSS-412): the host folds only the fields the browser holds of a carried row, so the leg sends no more.
#[test]
fn a_stateful_leg_carries_of_a_shared_row_only_the_fields_the_browser_holds() {
    let k = EmbeddedKernel::new(shared_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let leg: orbital_core_runtime::effects::response::EventRequest = from_json_value(&json!({
        "event": "INIT",
        "targetTrait": "Thread",
        "entityByTrait": { "Thread": { "id": "m1", "activeChannel": "chan-5", "scratch": "a-large-unread-value" } }
    }))
    .unwrap();
    let shaped = serde_json::to_value(k.stateful_leg(leg)).unwrap();
    assert_eq!(shaped["entityByTrait"], json!({ "Thread": { "id": "m1", "activeChannel": "chan-5" } }));
}

#[test]
fn control_a_stateful_leg_without_a_row_the_browser_holds_a_field_of_carries_none() {
    let k = EmbeddedKernel::new(shared_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let leg: orbital_core_runtime::effects::response::EventRequest = from_json_value(&json!({
        "event": "INIT",
        "targetTrait": "Thread",
        "entityByTrait": { "Thread": { "scratch": "a-large-unread-value" } }
    }))
    .unwrap();
    let shaped = serde_json::to_value(k.stateful_leg(leg)).unwrap();
    assert!(shaped.get("entityByTrait").is_none(), "{shaped}");
}

#[test]
fn control_a_stateful_leg_with_no_shared_frame_carries_no_rows() {
    let k = EmbeddedKernel::new(shared_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let leg: orbital_core_runtime::effects::response::EventRequest =
        from_json_value(&json!({
            "event": "SAVE", "targetTrait": "Editor",
            "traits": [{ "trait": "Editor", "from": "idle" }],
            "entityByTrait": { "Editor": { "id": "n1" } }
        }))
        .unwrap();
    let shaped = serde_json::to_value(k.stateful_leg(leg)).unwrap();
    assert!(shaped.get("entityByTrait").is_none());
    assert!(shaped.get("traits").is_none());
}

#[test]
fn a_server_traits_dispatch_posts_one_leg_and_no_stateful_leg_for_the_browser_never_ran_it() {
    let k = EmbeddedKernel::new(shared_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let wire = k
        .dispatch(
            "Room",
            None,
            "SELECT",
            from_json_value(&json!({ "channel": "chan-5" })).unwrap(),
        )
        .unwrap();
    assert!(wire.stateful_leg.is_none());
    assert_eq!(wire.server_legs.len(), 1);
    let leg = serde_json::to_value(&wire.server_legs[0].leg).unwrap();
    assert_eq!((leg["event"].as_str(), leg["targetTrait"].as_str()), (Some("SELECT"), Some("Room")));
    assert!(leg.get("traits").is_none(), "no carried states: {leg}");
    assert_eq!(leg["payload"]["channel"], json!("chan-5"));
}

#[test]
fn control_a_server_traits_leg_over_a_non_shared_entity_carries_no_rows() {
    let k = EmbeddedKernel::new(shared_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let wire = k.dispatch("Editor", None, "TOUCH", Value::Null).unwrap();
    assert!(wire.stateful_leg.is_none());
    let leg = serde_json::to_value(&wire.server_legs[0].leg).unwrap();
    assert!(leg.get("entityByTrait").is_none(), "{leg}");
}

// A mount batch's stateful leg carries each seed's shared frame as it was before that seed ran (EXEC-DIST-2), so the
// host's echo of a field a client-only seed wrote later in the batch is not a write (G-VERIFY-054).
fn composer_schema() -> OrbitalSchema {
    composer_schema_with(json!([]))
}

fn composer_schema_with(thread_init: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "Chat",
        "typeContractVersion": 1, "orbitals": [{
            "name": "ChatOrbital",
            "entity": { "name": "Message", "persistence": "persistent", "collection": "messages", "shared": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "activeChannel", "type": "string", "default": "" }] },
            "traits": [
                { "name": "Thread", "linkedEntity": "Message", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": thread_init }] } },
                { "name": "Composer", "linkedEntity": "Message", "dispatch": "client", "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "INIT", "effects": [["set", "@entity.activeChannel", "general"]] }] } }
            ]
        }]
    }))
    .unwrap()
}

fn host_answer(active_channel: &str) -> EventResponse {
    answer(ValueMap::from([(
        "$shared::Message".into(),
        row(json!({ "activeChannel": active_channel })),
    )]))
}

fn mounted_composer() -> (EmbeddedKernel, Option<u64>) {
    mounted(composer_schema())
}

fn mounted(schema: OrbitalSchema) -> (EmbeddedKernel, Option<u64>) {
    let k = EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap();
    let mount = k
        .dispatch_mount(&[seed("Thread"), seed("Composer")], None, Value::Null)
        .unwrap();
    assert_eq!(frame(&k, "Composer")["activeChannel"], json!("general"));
    let group = &mount.stateful_legs[0];
    let carried = group.leg.entity_by_trait.clone();
    assert!(
        carried.as_ref().is_none_or(|rows| !rows.contains_key("Thread")),
        "a server trait's frame is the host's, so the mount leg carries none for Thread: {carried:?}"
    );
    (k, None)
}

#[test]
fn a_mounts_host_echo_of_the_shared_frame_keeps_a_client_only_seeds_write() {
    let (k, _) = mounted_composer();
    k.apply_server_response_since(&host_answer(""), &HashSet::new(), None)
        .unwrap();
    assert_eq!(frame(&k, "Composer")["activeChannel"], json!("general"));
}

/// Only `Composer` (`[client]`) sets `activeChannel`, so the field is the client's (EXEC-DIST-7a): no host write to it
/// folds, whatever its value.
#[test]
fn edge_a_host_write_to_a_shared_field_only_client_traits_set_does_not_fold() {
    let (k, _) = mounted_composer();
    k.apply_server_response_since(&host_answer("random"), &HashSet::new(), None)
        .unwrap();
    assert_eq!(frame(&k, "Composer")["activeChannel"], json!("general"));
}

#[test]
fn a_mount_seed_that_delegates_a_fetch_also_carries_its_shared_frame_to_a_stateful_host() {
    let (k, _) = mounted(composer_schema_with(
        json!([["fetch", "Message", { "emit": { "success": "LOADED" } }]]),
    ));
    k.apply_server_response_since(&host_answer(""), &HashSet::new(), None)
        .unwrap();
    assert_eq!(frame(&k, "Composer")["activeChannel"], json!("general"));
}

// A stateful host holds the circuit state, so a plain mount leg carries only the shared frame its seed ran from; the
// frames and states of a reconnect travel on `reseed_leg` (EXEC-DIST-9).
#[test]
fn a_remount_leg_carries_the_shared_frame_the_client_holds() {
    let (k, _) = mounted_composer();
    k.kernel().program_turn().restore_trait(
        "Thread",
        None,
        orbital_core_runtime::kernel::TraitSnapshot { state: "idle".into(), entity: row(json!({ "activeChannel": "random" })) },
    );
    let again = k.dispatch_mount(&[seed("Thread")], None, Value::Null).unwrap();
    let carried = again.stateful_legs[0].leg.entity_by_trait.clone().expect("the leg carries the client's frame");
    assert_eq!(serde_json::to_value(&carried["Thread"]).unwrap()["activeChannel"], json!("random"));
}

#[test]
fn control_a_first_mount_leg_of_a_server_seed_carries_no_frame_the_host_holds_it() {
    let k = EmbeddedKernel::new(composer_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let fresh = k.dispatch_mount(&[seed("Thread")], None, Value::Null).unwrap();
    let carried = fresh.stateful_legs[0].leg.entity_by_trait.clone();
    assert!(carried.as_ref().is_none_or(|rows| !rows.contains_key("Thread")), "{carried:?}");
}

#[test]
fn a_reseed_leg_carries_the_state_and_frame_the_client_holds_for_each_seed() {
    let (k, _) = mounted_composer();
    k.kernel().program_turn().restore_trait(
        "Thread",
        None,
        orbital_core_runtime::kernel::TraitSnapshot { state: "idle".into(), entity: row(json!({ "activeChannel": "random" })) },
    );
    let leg = k.reseed_leg(&[seed("Thread")], None);
    assert!(leg.mount.as_ref().is_some_and(|m| m.len() == 1));
    assert!(leg.traits.as_ref().is_some_and(|t| t.iter().any(|f| f.r#trait == "Thread" && f.from == "idle")));
    let carried = leg.entity_by_trait.expect("the client's frame");
    assert_eq!(serde_json::to_value(&carried["Thread"]).unwrap()["activeChannel"], json!("random"));
}

#[test]
fn control_a_reseed_leg_leaves_out_a_trait_the_client_holds_no_frame_for() {
    let k = EmbeddedKernel::new(composer_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let leg = k.reseed_leg(&[seed("Thread")], None);
    assert!(leg.entity_by_trait.as_ref().is_none_or(|rows| !rows.contains_key("Thread")), "{:?}", leg.entity_by_trait);
}
/// `Picker` (`[client]`) asks from its INIT; `Asker` (server) answers with a fetch. Mounted together, the ask is held for
/// Asker's INIT (EXEC-SEED-2), so it runs in Asker's seed dispatch, not Picker's.
fn held_ask_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "picker",
        "typeContractVersion": 1, "orbitals": [{
            "name": "People",
            "entity": { "name": "Person", "persistence": "persistent", "collection": "people",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Picker", "dispatch": "client",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }],
                    "transitions": [{ "from": "idle", "to": "asking", "event": "INIT", "effects": [["emit", "ASK", {}]] }] } },
                { "name": "Asker", "linkedEntity": "Person",
                  "listens": [{ "event": "ASK", "triggers": "ASKED", "source": { "kind": "trait", "trait": "Picker" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "ASKED", "effects": [["fetch", "Person", {}]] }] } },
                { "name": "Quiet", "dispatch": "client",
                  "stateMachine": {
                    "states": [{ "name": "off", "isInitial": true }, { "name": "on" }],
                    "transitions": [{ "from": "off", "to": "on", "event": "INIT" }] } }
            ]
        }]
    }))
    .unwrap()
}

fn mounted_seeds(stateful: bool) -> Vec<String> {
    let k = EmbeddedKernel::new(held_ask_schema(), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec![
        "Picker".to_string(),
        "Asker".to_string(),
        "Quiet".to_string(),
    ]).unwrap();
    let mount = k
        .dispatch_mount(
            &[seed("Picker"), seed("Asker"), seed("Quiet")],
            None,
            Value::Null,
        )
        .unwrap();
    let legs = if stateful {
        &mount.stateful_legs
    } else {
        &mount.legs
    };
    assert_eq!(legs.len(), 1, "one leg for the orbital");
    legs[0].seeds.iter().map(|s| s.trait_name.clone()).collect()
}

/// EXEC-SEED-2: the host runs no copy of a `[client]` trait, so a client-only seed is never replayed with the mount: only
/// the server seed is posted.
#[test]
fn a_mount_posts_the_server_seed_and_leaves_the_client_only_seed_to_the_browser() {
    assert_eq!(mounted_seeds(true), vec!["Asker"]);
}

#[test]
fn control_a_host_that_carries_the_circuit_state_is_posted_the_same_seeds() {
    assert_eq!(mounted_seeds(false), vec!["Asker"]);
}

#[test]
fn control_a_client_only_seed_that_reaches_no_server_trait_still_posts_nothing() {
    assert!(!mounted_seeds(true).contains(&"Quiet".to_string()));
}

/// `A` (`[client]`) emits X from INIT; `B` (`[client]`) hears X and emits Y; `C` hears Y. With `server_c` C fetches.
fn client_cascade_schema(server_c: bool) -> OrbitalSchema {
    let fetch: Vec<serde_json::Value> = if server_c { vec![json!(["fetch", "Person", {}])] } else { vec![] };
    from_json_value(&json!({
        "name": "cascade",
        "typeContractVersion": 1, "orbitals": [{
            "name": "People",
            "entity": { "name": "Person", "persistence": "persistent", "collection": "people",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "A", "dispatch": "client",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "X", {"v": 1}]] }] } },
                { "name": "B", "dispatch": "client",
                  "listens": [{ "event": "X", "triggers": "GOT_X", "source": { "kind": "trait", "trait": "A" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "GOT_X", "effects": [["emit", "Y", {"v": 2}]] }] } },
                { "name": "C", "linkedEntity": "Person",
                  "listens": [{ "event": "Y", "triggers": "GOT_Y", "source": { "kind": "trait", "trait": "B" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "GOT_Y", "effects": fetch }] } }
            ]
        }]
    }))
    .unwrap()
}

fn client_cascade_mount(server_c: bool, order: &[&str]) -> orbital_core_runtime::embed::wire::MountWire {
    let k = EmbeddedKernel::new(client_cascade_schema(server_c), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
    let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
    k.dispatch_mount(&seeds, None, Value::Null).unwrap()
}

/// EXEC-DIST-2: a server trait a mount seed's client-only cascade reaches, and no seed of the mount, is addressed by a leg
/// carrying the cascade's payload; a server trait the mount seeds posts its own lifecycle leg.
#[test]
fn a_mount_seeds_client_only_cascade_that_reaches_a_server_trait_posts_its_leg() {
    let orders: [&[&str]; 2] = [&["A"], &["A", "B"]];
    for order in orders {
        let mount = client_cascade_mount(true, order);
        let reaches_c = mount
            .seeds
            .iter()
            .flat_map(|s| s.server_legs.iter())
            .any(|r| r.leg.target_trait.as_deref() == Some("C") && r.leg.payload.as_ref().and_then(|p| p.get_path("v")).is_some());
        assert!(reaches_c, "{order:?}: no leg for C with its payload ({:?})", seed_leg_targets(&mount));
        assert!(mount.hops.iter().any(|h| h.leg.target_trait.as_deref() == Some("C")), "{order:?}: the leg to C leaves as a hop");
    }
}

#[test]
fn control_a_server_seed_of_a_client_cascade_mount_posts_its_own_lifecycle_leg_and_a_client_seed_posts_none_of_its_own() {
    for order in [&["A", "B", "C"][..], &["C", "B", "A"], &["A", "C"]] {
        let mount = client_cascade_mount(true, order);
        let seeded: Vec<String> = mount.legs.iter().flat_map(|l| l.seeds.iter().map(|s| s.trait_name.clone())).collect();
        assert!(seeded.contains(&"C".to_string()), "{order:?}: the host runs C's INIT ({seeded:?})");
        assert!(!seeded.contains(&"B".to_string()), "{order:?}: the browser keeps B ({seeded:?})");
    }
}

/// `schema` with each trait in `names` made `[client]`.
fn with_client_traits(schema: OrbitalSchema, names: &[&str]) -> OrbitalSchema {
    let mut schema = serde_json::to_value(schema).unwrap();
    for t in schema["orbitals"][0]["traits"].as_array_mut().unwrap() {
        if names.contains(&t["name"].as_str().unwrap_or_default()) {
            t["dispatch"] = json!("client");
        }
    }
    from_json_value(&schema).unwrap()
}

fn mount_of(schema: OrbitalSchema, order: &[&str]) -> orbital_core_runtime::embed::wire::MountWire {
    let k = EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap();
    k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
    let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
    k.dispatch_mount(&seeds, None, Value::Null).unwrap()
}

fn seed_leg_targets(mount: &orbital_core_runtime::embed::wire::MountWire) -> Vec<String> {
    mount.seeds.iter().flat_map(|s| s.server_legs.iter()).filter_map(|r| r.leg.target_trait.clone()).collect()
}

/// G-CROSS-862: `C` is server-run, so the host owns its state and decides the hop even when the browser's run of it
/// needed no server. A cascade that reaches no server-run trait still posts nothing.
#[test]
fn control_a_mount_seeds_client_only_cascade_that_reaches_a_pure_server_trait_posts_its_hop() {
    let orders: [&[&str]; 4] = [&["A", "B", "C"], &["C", "B", "A"], &["A"], &["A", "B"]];
    for order in orders {
        let mount = client_cascade_mount(false, order);
        assert!(seed_leg_targets(&mount).contains(&"C".to_string()), "{order:?}: {:?}", seed_leg_targets(&mount));
        let all_client = mount_of(with_client_traits(client_cascade_schema(false), &["C"]), order);
        assert!(all_client.legs.is_empty(), "{order:?}: {:?}", all_client.legs);
        assert!(all_client.seeds.iter().all(|s| s.server_legs.is_empty()));
    }
}

/// The launchpad ci-status shape: `Board` (`[client]`) INIT emits LOAD; `Status` (`[client]`) idle->loading emits
/// START (and SHOWN back to Board); `Retry` (server, no server effect) answers START with ATTEMPT; `Status`
/// loading->loading on ATTEMPT emits ASK to `Gh` (server), which fetches.
fn client_retry_schema(server: bool) -> OrbitalSchema {
    let fetch: Vec<serde_json::Value> = if server { vec![json!(["fetch", "Person", {}])] } else { vec![] };
    from_json_value(&json!({
        "name": "retrying",
        "typeContractVersion": 1, "orbitals": [{
            "name": "People",
            "entity": { "name": "Person", "persistence": "persistent", "collection": "people",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Board", "dispatch": "client",
                  "listens": [{ "event": "SHOWN", "triggers": "BOARD_SHOWN", "source": { "kind": "trait", "trait": "Status" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "LOAD", {}]] },
                        { "from": "idle", "to": "idle", "event": "BOARD_SHOWN" }] } },
                { "name": "Status", "dispatch": "client",
                  "listens": [
                    { "event": "LOAD", "triggers": "STATUS_LOAD", "source": { "kind": "trait", "trait": "Board" } },
                    { "event": "ATTEMPT", "triggers": "STATUS_ATTEMPT", "source": { "kind": "trait", "trait": "Retry" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "loading" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "loading", "event": "STATUS_LOAD", "effects": [["emit", "START", {}], ["emit", "SHOWN", {}]] },
                        { "from": "loading", "to": "loading", "event": "STATUS_ATTEMPT", "effects": [["emit", "ASK", {"q": "x"}]] }] } },
                { "name": "Retry",
                  "listens": [{ "event": "START", "triggers": "RETRY_START", "source": { "kind": "trait", "trait": "Status" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "RETRY_START", "effects": [["emit", "ATTEMPT", {}]] }] } },
                { "name": "Gh", "linkedEntity": "Person",
                  "listens": [{ "event": "ASK", "triggers": "GH_ASK", "source": { "kind": "trait", "trait": "Status" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "GH_ASK", "effects": fetch }] } }
            ]
        }]
    }))
    .unwrap()
}

fn client_retry_mount(server: bool, order: &[&str]) -> orbital_core_runtime::embed::wire::MountWire {
    let k = EmbeddedKernel::new(client_retry_schema(server), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
    let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
    k.dispatch_mount(&seeds, None, Value::Null).unwrap()
}

/// The server hop a `[client]` step delivers is posted at once; the trait only the host's answer reaches (`Gh`, asked by
/// `Status` when the host's `ATTEMPT` folds) is posted by that fold, and a seeded server trait posts its own lifecycle leg.
#[test]
fn a_mount_cascade_through_a_client_trait_and_a_server_retry_posts_the_server_hop() {
    let orders: [&[&str]; 4] = [&["Board"], &["Board", "Status", "Retry", "Gh"], &["Gh", "Retry", "Status", "Board"], &["Board", "Gh"]];
    for order in orders {
        let mount = client_retry_mount(true, order);
        let targets = seed_leg_targets(&mount);
        assert!(targets.contains(&"Retry".to_string()), "{order:?}: no leg to Retry ({targets:?})");
        assert!(mount.hops.iter().any(|h| h.leg.target_trait.as_deref() == Some("Retry")), "{order:?}: Retry's leg leaves as a hop");
        assert_eq!(targets.contains(&"Gh".to_string()), order.contains(&"Gh"), "{order:?}: Gh is posted by its own seed only ({targets:?})");
    }
}

fn host_answered_attempt() -> EventResponse {
    use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
    EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "ATTEMPT".to_string(),
            payload: None,
            source: Some(BusEventSource { orbital: Some("People".to_string()), r#trait: Some("Retry".to_string()), dispatched: Some(true), ..Default::default() }),
        }],
        ..Default::default()
    }
}

#[test]
fn the_fold_of_the_hosts_attempt_posts_the_server_trait_the_client_step_asks() {
    let k = EmbeddedKernel::new(client_retry_schema(true), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec!["Board".to_string()]).unwrap();
    k.dispatch_mount(&[seed("Board")], None, Value::Null).unwrap();
    let applied = k.apply_server_response(&host_answered_attempt(), &HashSet::new()).unwrap();
    let to_gh = applied
        .server_legs
        .iter()
        .any(|r| r.leg.target_trait.as_deref() == Some("Gh") && r.leg.payload.as_ref().and_then(|p| p.get_path("q")).is_some());
    assert!(to_gh, "{:?}", applied.server_legs.iter().map(|r| &r.leg.target_trait).collect::<Vec<_>>());
}

#[test]
fn control_an_answer_with_no_emit_posts_no_leg_to_gh() {
    let k = EmbeddedKernel::new(client_retry_schema(true), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec!["Board".to_string()]).unwrap();
    k.dispatch_mount(&[seed("Board")], None, Value::Null).unwrap();
    let applied = k.apply_server_response(&EventResponse { success: true, ..Default::default() }, &HashSet::new()).unwrap();
    assert!(applied.server_legs.is_empty());
}

/// G-CROSS-862: `Retry` and `Gh` are server-run, so the host owns their state and each hop a `[client]` step delivers
/// is posted. With both `[client]` the cascade reaches no server-run trait and still posts nothing.
#[test]
fn control_a_mount_cascade_through_a_client_trait_and_a_retry_with_a_pure_server_trait_posts_each_hop() {
    for order in [&["Board"][..], &["Board", "Status", "Retry", "Gh"]] {
        let mount = client_retry_mount(false, order);
        let targets = seed_leg_targets(&mount);
        assert!(targets.contains(&"Retry".to_string()), "{order:?}: {targets:?}");
        assert_eq!(targets.contains(&"Gh".to_string()), order.contains(&"Gh"), "{order:?}: {targets:?}");
        let all_client = mount_of(with_client_traits(client_retry_schema(false), &["Retry", "Gh"]), order);
        assert!(all_client.legs.is_empty(), "{order:?}: {:?}", all_client.legs);
    }
}

/// `client_retry_schema` with `Gh` a server relay to `Http` (the server trait that fetches), as `GithubClient` is of
/// `GithubHttp`: the ask reaches the fetching trait one emit later.
fn client_retry_two_hop_schema(server: bool) -> OrbitalSchema {
    let mut schema = serde_json::to_value(client_retry_schema(false)).unwrap();
    let fetch: Vec<serde_json::Value> = if server { vec![json!(["fetch", "Person", {}])] } else { vec![] };
    let traits = schema["orbitals"][0]["traits"].as_array_mut().unwrap();
    let gh = traits.iter_mut().find(|t| t["name"] == "Gh").unwrap();
    gh["stateMachine"]["transitions"][1]["effects"] = json!([["emit", "SEND", {"q": "x"}]]);
    traits.push(json!({ "name": "Http", "linkedEntity": "Person",
        "listens": [{ "event": "SEND", "triggers": "HTTP_SEND", "source": { "kind": "trait", "trait": "Gh" } }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT" },
                { "from": "idle", "to": "idle", "event": "HTTP_SEND", "effects": fetch }] } }));
    from_json_value(&schema).unwrap()
}

fn permutations<'a>(items: &[&'a str]) -> Vec<Vec<&'a str>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    (0..items.len())
        .flat_map(|i| {
            let mut rest = items.to_vec();
            let head = rest.remove(i);
            permutations(&rest).into_iter().map(move |mut tail| {
                tail.insert(0, head);
                tail
            })
        })
        .collect()
}

#[test]
fn a_mount_cascade_that_reaches_the_server_trait_through_a_server_relay_posts_the_leg() {
    let mut orders = permutations(&["Board", "Status", "Retry", "Gh", "Http"]);
    orders.push(vec!["Board"]);
    let mut silent = Vec::new();
    for order in &orders {
        let k = EmbeddedKernel::new(client_retry_two_hop_schema(true), "c1", crate::support::SCHEDULER).unwrap();
        k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
        let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
        let mount = k.dispatch_mount(&seeds, None, Value::Null).unwrap();
        let reaches_server = mount
            .seeds
            .iter()
            .flat_map(|s| s.server_legs.iter())
            .any(|r| matches!(r.leg.target_trait.as_deref(), Some("Retry" | "Gh" | "Http")));
        if !reaches_server || (mount.legs.is_empty() && mount.hops.is_empty()) || mount.legs.len() != mount.stateful_legs.len() {
            silent.push(format!("{} (legs {}, stateful {}, hops {})", order.join(","), mount.legs.len(), mount.stateful_legs.len(), mount.hops.len()));
        }
    }
    assert!(silent.is_empty(), "no leg to the server cascade for: {silent:?}");
}

#[test]
fn control_a_mount_cascade_through_a_server_relay_with_no_server_trait_posts_nothing() {
    for order in [&["Status", "Board", "Gh", "Http", "Retry"][..], &["Board"]] {
        let mount = mount_of(with_client_traits(client_retry_two_hop_schema(false), &["Retry", "Gh", "Http"]), order);
        assert!(mount.legs.is_empty(), "{order:?}: {:?}", mount.legs);
        assert!(mount.seeds.iter().all(|s| s.server_legs.is_empty()), "{order:?}");
    }
}

/// The launchpad finder shape: `Find` (`[client]`) INIT emits MATCH; `Match` (server, no server effect of its own)
/// hears it and emits SOURCES; `Sources` (server) answers SOURCES with an `os/getenv` ask (or, with `ask` off, a
/// pure set).
fn client_to_pure_server_hop_schema(ask: bool) -> OrbitalSchema {
    let sources: Vec<serde_json::Value> = if ask {
        vec![json!(["os/getenv", "HOME", { "key": "HOME", "emit": { "success": "SRC_ENV", "failure": "SRC_FAILED" } }])]
    } else {
        vec![json!(["set", "@entity.n", 1])]
    };
    from_json_value(&json!({
        "name": "finder",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Finder",
            "entity": { "name": "Run", "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [
                { "name": "Find", "dispatch": "client",
                  "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "INIT", "effects": [["emit", "MATCH", {"q": "ci"}]] }] } },
                { "name": "Match", "linkedEntity": "Run",
                  "listens": [{ "event": "MATCH", "triggers": "MATCH", "source": { "kind": "trait", "trait": "Find" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "sourcing" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "sourcing", "event": "MATCH", "effects": [["emit", "SOURCES", {}]] }] } },
                { "name": "Sources", "linkedEntity": "Run",
                  "listens": [{ "event": "SOURCES", "triggers": "SOURCES", "source": { "kind": "trait", "trait": "Match" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "envs" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "envs", "event": "SOURCES", "effects": sources },
                        { "from": "envs", "to": "envs", "event": "SRC_ENV" },
                        { "from": "envs", "to": "idle", "event": "SRC_FAILED" }] } }
            ]
        }]
    }))
    .unwrap()
}

/// EXEC-DIST-2: the hop a client-only INIT delivers to a server trait the mount does not seed is posted with its payload;
/// a seeded server trait posts its own lifecycle leg, and the host runs the rest of the cascade from there.
#[test]
fn a_client_init_that_reaches_a_server_hop_before_an_os_ask_posts_the_hop_as_the_leg() {
    let mount = mount_of(client_to_pure_server_hop_schema(true), &["Find"]);
    let to_match = mount
        .seeds
        .iter()
        .flat_map(|s| s.server_legs.iter())
        .any(|r| r.leg.target_trait.as_deref() == Some("Match") && r.leg.payload.as_ref().and_then(|p| p.get_path("q")).is_some());
    assert!(to_match, "{:?}", seed_leg_targets(&mount));
}

#[test]
fn control_a_client_init_whose_server_traits_are_all_seeded_posts_their_lifecycle_legs() {
    for order in permutations(&["Find", "Match", "Sources"]) {
        let k = EmbeddedKernel::new(client_to_pure_server_hop_schema(true), "c1", crate::support::SCHEDULER).unwrap();
        k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
        let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
        let mount = k.dispatch_mount(&seeds, None, Value::Null).unwrap();
        let posted: Vec<String> = mount.legs.iter().flat_map(|l| l.seeds.iter().map(|s| s.trait_name.clone())).collect();
        let want: Vec<String> = order.iter().filter(|t| **t != "Find").map(|t| t.to_string()).collect();
        assert!(want.iter().all(|t| posted.contains(t)), "{order:?}: {posted:?}");
    }
}

/// G-CROSS-862: `Match` is server-run, so the hop a `[client]` INIT delivers to it is the host's even when its chain does
/// only pure work. With `Match` and `Sources` `[client]` nothing reaches a server-run trait and nothing is posted.
#[test]
fn control_a_client_init_whose_server_hop_chain_does_pure_work_posts_the_hop() {
    for order in permutations(&["Find", "Match", "Sources"]) {
        let mount = mount_of(client_to_pure_server_hop_schema(false), &order);
        assert!(seed_leg_targets(&mount).contains(&"Match".to_string()), "{order:?}: {:?}", seed_leg_targets(&mount));
        let all_client = mount_of(with_client_traits(client_to_pure_server_hop_schema(false), &["Match", "Sources"]), &order);
        assert!(all_client.seeds.iter().all(|s| s.server_legs.is_empty()), "{order:?}: {:?}", all_client.legs);
    }
}


/// EXEC-CONC-8: the mount's answer folds in flight order under its group's oldest flight, as the web host posts it; a
/// seed the batch opened a flight for and posts in no group would hold that fold forever.
#[test]
fn a_mount_group_answer_folds_when_every_flight_the_batch_opened_is_in_a_group() {
    let mut stuck = Vec::new();
    for order in permutations(&["Find", "Match", "Sources"]) {
        let k = EmbeddedKernel::new(client_to_pure_server_hop_schema(true), "c1", crate::support::SCHEDULER).unwrap();
        k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
        let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
        let mount = k.dispatch_mount(&seeds, None, Value::Null).unwrap();
        let grouped: HashSet<String> = mount.stateful_legs.iter().flat_map(|l| l.seeds.iter().map(|s| s.trait_name.clone())).collect();
        let orphans: Vec<String> = mount
            .seeds
            .iter()
            .filter(|w| w.flight.is_some() && !grouped.contains(&w.seed.trait_name))
            .map(|w| format!("{} (flight {:?})", w.seed.trait_name, w.flight))
            .collect();
        if !orphans.is_empty() {
            stuck.push(format!("{}: {orphans:?}", order.join(",")));
        }
    }
    assert!(stuck.is_empty(), "flights no group ends: {stuck:#?}");
}

#[test]
fn a_route_mount_posts_its_route_on_the_leg_so_the_host_announces_mount() {
    let mount = kernel()
        .dispatch_route_mount(Some("/shop"), &[seed("Lister"), seed("Loader"), seed("Badge")], None, Value::Null)
        .unwrap();
    assert_eq!(mount.legs[0].leg.route.as_deref(), Some("/shop"));
    assert_eq!(mount.stateful_legs[0].leg.route.as_deref(), Some("/shop"));
}

#[test]
fn control_a_mount_that_opens_no_route_posts_none() {
    let mount = kernel()
        .dispatch_mount(&[seed("Lister"), seed("Loader")], None, Value::Null)
        .unwrap();
    assert!(mount.legs.iter().chain(&mount.stateful_legs).all(|l| l.leg.route.is_none()));
}

/// The launchpad deep-link shape: `Link` (`[client]`) INIT emits LINKED; `Home` (`[client]`) hears it and emits WANT;
/// `Data` (server) hears WANT (or, with `direct`, LINKED itself) and fetches. `page` places the three.
fn browser_chain_schema(page: serde_json::Value, direct: bool) -> OrbitalSchema {
    let data_source = if direct { "Link" } else { "Home" };
    let data_event = if direct { "LINKED" } else { "WANT" };
    from_json_value(&json!({
        "name": "linked",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Links",
            "entity": { "name": "Person", "persistence": "persistent", "collection": "people",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Link", "dispatch": "client",
                  "emits": [{ "event": "LINKED", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "LINKED", {}]] }] } },
                { "name": "Home", "dispatch": "client",
                  "emits": [{ "event": "WANT", "scope": "external" }],
                  "listens": [{ "event": "LINKED", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Link" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["emit", "WANT", {}]] }] } },
                { "name": "Data", "linkedEntity": "Person",
                  "listens": [{ "event": data_event, "triggers": "LOAD", "source": { "kind": "trait", "trait": data_source } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Person", {}]] }] } }
            ],
            "pages": [page]
        }]
    }))
    .unwrap()
}

fn browser_chain_mount(page: serde_json::Value, direct: bool, order: &[&str]) -> orbital_core_runtime::embed::wire::MountWire {
    let k = EmbeddedKernel::new(browser_chain_schema(page, direct), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
    let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
    k.dispatch_mount(&seeds, None, Value::Null).unwrap()
}

fn route_page() -> serde_json::Value {
    json!({ "name": "Linked", "path": "/:id", "traits": [{ "ref": "Link" }, { "ref": "Home" }, { "ref": "Data" }] })
}

/// EXEC-ENDPOINT-3a: the host leaves `Home`'s steps to the browser, so the server work the browser's own cascade reaches
/// (`Data`, which no seed of the mount runs) is posted as its own leg from the seed that started it.
#[test]
fn a_mount_posts_the_server_hop_a_browser_run_trait_delivered_as_its_own_leg() {
    let mut wrong = Vec::new();
    for order in permutations(&["Link", "Home"]) {
        let mount = browser_chain_mount(route_page(), false, &order);
        let posted: Vec<(Option<String>, String)> = mount.seeds.iter().flat_map(|w| w.server_legs.iter()).map(|r| (r.leg.target_trait.clone(), r.leg.event.clone())).collect();
        if posted != vec![(Some("Data".to_string()), "LOAD".to_string())] {
            wrong.push(format!("{}: legs {posted:?}", order.join(",")));
        }
    }
    assert!(wrong.is_empty(), "the hop is not posted: {wrong:#?}");
}

#[test]
fn control_a_mount_that_seeds_the_server_trait_posts_its_lifecycle_leg() {
    for order in permutations(&["Link", "Home", "Data"]) {
        let mount = browser_chain_mount(route_page(), false, &order);
        let seeded: Vec<String> = mount.legs.iter().flat_map(|l| l.seeds.iter().map(|s| s.trait_name.clone())).collect();
        assert!(seeded.contains(&"Data".to_string()), "{order:?}: {seeded:?}");
    }
}

/// P-071: the host never replays a browser step, so a seed's emit straight to `Data` is a hop too, posted once.
#[test]
fn control_a_hop_the_seed_emits_straight_to_is_posted_once_after_the_mount() {
    for order in permutations(&["Link", "Home", "Data"]) {
        let mount = browser_chain_mount(route_page(), true, &order);
        let hops: Vec<(Option<String>, String)> = mount.hops.iter().map(|h| (h.leg.target_trait.clone(), h.leg.event.clone())).collect();
        assert_eq!(hops, vec![(Some("Data".to_string()), "LOAD".to_string())], "{order:?}");
        assert!(!mount.legs.is_empty(), "{order:?}: Data's own INIT still posts");
    }
}

/// P-071: a browser that mounts `[client]` traits steps them wherever they are placed; the host runs none of them from
/// this mount, so their delivery to `Data` is a hop on a boot page as on a route page.
#[test]
fn control_a_client_trait_on_no_route_posts_its_hop_as_on_a_route() {
    let boot = json!({ "name": "Work", "path": "", "protocol": "boot", "traits": [{ "ref": "Link" }, { "ref": "Home" }, { "ref": "Data" }] });
    for order in permutations(&["Link", "Home", "Data"]) {
        let mount = browser_chain_mount(boot.clone(), false, &order);
        let hops: Vec<(Option<String>, String)> = mount.hops.iter().map(|h| (h.leg.target_trait.clone(), h.leg.event.clone())).collect();
        assert_eq!(hops, vec![(Some("Data".to_string()), "LOAD".to_string())], "{order:?}");
    }
}

// G-ORBITAL-CORE-146 + EXEC-SEED-7: the host leaves a route mount's `$MOUNT` to a `[client]` route trait to the browser
// (EXEC-ENDPOINT-3a), so the browser kernel delivers it itself, before the seeds; a server trait's stays the host's.

fn mount_announce_schema() -> OrbitalSchema {
    let listens_mount = |name: &str, mode: Option<&str>, effects: serde_json::Value| {
        let mut t = json!({
            "name": name, "linkedEntity": "Trail",
            "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
            "emits": [{ "event": "WANT", "scope": "external" }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT" },
                    { "from": "seen", "to": "seen", "event": "INIT" },
                    { "from": "idle", "to": "seen", "event": "SEEN", "guard": ["=", "@payload.page", "Doc"], "effects": effects }] } });
        if let Some(mode) = mode {
            t["dispatch"] = json!(mode);
        }
        t
    };
    from_json_value(&json!({
        "name": "trail",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Docs",
            "entity": { "name": "Person", "persistence": "persistent", "collection": "people",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                listens_mount("Nav", Some("client"), json!([])),
                listens_mount("Pusher", Some("client"), json!([["emit", "WANT", {}]])),
                listens_mount("Watch", None, json!([])),
                { "name": "Data", "linkedEntity": "Person",
                  "listens": [{ "event": "WANT", "triggers": "LOAD", "source": { "kind": "trait", "trait": "Pusher" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Person", {}]] },
                        { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Person", {}]] }] } }
            ],
            "pages": [{ "name": "Doc", "path": "/docs/:id", "traits": [{ "ref": "Nav" }, { "ref": "Pusher" }, { "ref": "Watch" }, { "ref": "Data" }] }]
        }, {
            "name": "Trails",
            "entity": { "name": "Trail", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": []
        }]
    }))
    .unwrap()
}

fn announce_mount(route: Option<&str>) -> orbital_core_runtime::embed::wire::MountWire {
    announce_mount_of(route, &["Nav", "Pusher", "Watch", "Data"])
}

fn announce_mount_of(route: Option<&str>, order: &[&str]) -> orbital_core_runtime::embed::wire::MountWire {
    let k = EmbeddedKernel::new(mount_announce_schema(), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
    let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
    k.dispatch_route_mount_crumbed(route, Some("Seven"), &seeds, None, Value::Null).unwrap()
}

#[test]
fn g_orbital_core_146_a_browser_kernel_delivers_mount_to_the_client_route_traits_it_runs() {
    let mount = announce_mount_of(Some("/docs/7"), &["Nav", "Pusher", "Watch"]);
    let announced = mount.announced.expect("the browser kernel announced the route");
    assert_eq!(announced.response.states.get("Nav").map(String::as_str), Some("seen"), "the [client] listener ran with the page payload");
    assert_eq!(announced.response.states.get("Pusher").map(String::as_str), Some("seen"));
    let targets: Vec<(Option<String>, String)> = announced.server_legs.iter().map(|r| (r.leg.target_trait.clone(), r.leg.event.clone())).collect();
    assert_eq!(targets, vec![(Some("Data".to_string()), "LOAD".to_string())], "the server work a [client] listener's emit reaches is posted");
    let nav = mount.seeds.iter().find(|w| w.seed.trait_name == "Nav").unwrap();
    assert_eq!(nav.response.states.get("Nav").map(String::as_str), Some("seen"), "the seed ran after the announce, from the state it left");
}

/// P-071: the announce's delivery to a mounted server trait still awaiting its INIT leaves at once, naming it awaiting so
/// the host holds it until that INIT runs there.
#[test]
fn control_a_server_trait_awaiting_its_init_is_posted_the_announces_emit_named_awaiting() {
    let announced = announce_mount(Some("/docs/7")).announced.expect("announced");
    let data: Vec<&orbital_core_runtime::effects::response::EventRequest> =
        announced.server_legs.iter().map(|r| &r.leg).filter(|l| l.target_trait.as_deref() == Some("Data")).collect();
    assert_eq!(data.len(), 1, "{:?}", announced.server_legs.iter().map(|r| &r.leg.target_trait).collect::<Vec<_>>());
    let awaiting = data[0].payload.as_ref().and_then(|p| p.get("_awaitingInit")).and_then(|a| a.as_list().map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect::<Vec<_>>()));
    assert!(awaiting.is_some_and(|a| a.contains(&"Data".to_string())), "{:?}", data[0].payload);
}

#[test]
fn control_a_server_trait_mount_stays_the_hosts_and_a_mount_naming_no_route_announces_nothing() {
    let mount = announce_mount(Some("/docs/7"));
    let announced = mount.announced.expect("announced");
    assert!(!announced.response.states.contains_key("Watch"), "the server listener is not delivered in the browser");
    let first = mount.legs.first().expect("Data's INIT posts the mount leg");
    assert_eq!(first.leg.route.as_deref(), Some("/docs/7"), "the posted leg names the route, so the host announces to Watch");
    assert_eq!(first.leg.crumb.as_deref(), Some("Seven"));
    assert!(announce_mount(None).announced.is_none(), "a mount naming no route delivers no $MOUNT");
}

// G-STD-268 + EXEC-SEED-7: a route whose page mounts only `[client]` traits still posts a route-only leg when a server
// trait listens for its `$MOUNT`, so the server announces the route; the leg opens no session.

fn client_only_route_schema(with_seeder: bool) -> OrbitalSchema {
    let mut traits = vec![
        json!({ "name": "Shell", "dispatch": "client",
          "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }),
        json!({ "name": "Data", "linkedEntity": "Person",
          "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Person", {}]] }] } }),
    ];
    if with_seeder {
        traits.push(json!({ "name": "Seeder", "linkedEntity": "Person",
          "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
          "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT" },
                { "from": "idle", "to": "seen", "event": "SEEN" },
                { "from": "seen", "to": "seen", "event": "SEEN" }] } }));
    }
    from_json_value(&json!({
        "name": "shell",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "Person", "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": traits,
            "pages": [{ "name": "Landing", "path": "/landing", "traits": [{ "ref": "Shell" }] },
                      { "name": "Mixed", "path": "/mixed", "traits": [{ "ref": "Shell" }, { "ref": "Data" }] }]
        }]
    }))
    .unwrap()
}

fn landing_mount(route: &str, order: &[&str], with_seeder: bool) -> orbital_core_runtime::embed::wire::MountWire {
    let k = EmbeddedKernel::new(client_only_route_schema(with_seeder), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
    let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
    k.dispatch_route_mount_crumbed(Some(route), None, &seeds, None, Value::Null).unwrap()
}

#[test]
fn g_std_268_a_route_mounting_only_client_traits_posts_a_route_only_leg_the_server_announces() {
    let mount = landing_mount("/landing", &["Shell"], true);
    assert_eq!(mount.legs.len(), 1, "one route-only leg");
    assert_eq!(mount.stateful_legs.len(), 1);
    for posted in [&mount.legs[0], &mount.stateful_legs[0]] {
        assert_eq!(posted.leg.mount.as_ref().map(Vec::len), Some(0), "a mount of no traits");
        assert_eq!(posted.leg.route.as_deref(), Some("/landing"));
        assert_eq!(posted.orbital, "Home");
    }
    let server = orbital_core_runtime::embed::EmbeddedServer::new(client_only_route_schema(true), crate::support::SCHEDULER).unwrap();
    let progress = server.start("Home", mount.legs[0].leg.clone()).unwrap();
    let response = match progress {
        orbital_core_runtime::embed::ServerProgress::Done(response) => response,
        orbital_core_runtime::embed::ServerProgress::Await { requests, .. } => panic!("the announcement asked the host: {requests:?}"),
        orbital_core_runtime::embed::ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
    };
    assert!(response.success, "{:?}", response.error);
    assert_eq!(response.states.get("Seeder").map(String::as_str), Some("seen"), "the server trait heard $MOUNT");
}

// G-CROSS-937: the HTTP door reads the same leg as std-http-dispatch hands it (empty texts and lists absent).
#[test]
fn g_cross_937_a_route_only_leg_read_through_the_http_dispatch_options_is_announced() {
    let mount = landing_mount("/landing", &["Shell"], true);
    let wire = serde_json::to_value(&mount.legs[0].leg).unwrap();
    let read = |key: &str| match key {
        "event" | "route" | "crumb" | "clientId" | "locale" | "targetTrait" | "entityId" => Some(wire.get(key).cloned().unwrap_or(json!(""))),
        "mount" | "traits" => Some(wire.get(key).cloned().unwrap_or(json!([]))),
        _ => wire.get(key).cloned(),
    };
    let request = orbital_core_runtime::effects::response::EventRequest::from_dispatch(json!({}), read).expect("the route-only leg is an event request");
    let server = orbital_core_runtime::embed::EmbeddedServer::new(client_only_route_schema(true), crate::support::SCHEDULER).unwrap();
    let response = match server.start("Home", request).unwrap() {
        orbital_core_runtime::embed::ServerProgress::Done(response) => response,
        other => panic!("the announcement did not finish: {}", matches!(other, orbital_core_runtime::embed::ServerProgress::Queued { .. })),
    };
    assert!(response.success, "{:?}", response.error);
    assert_eq!(response.states.get("Seeder").map(String::as_str), Some("seen"), "the server trait heard $MOUNT");
    let heard = response.transitions.iter().flatten().filter(|hop| hop.trait_name == "Seeder").count();
    assert_eq!(heard, 1, "the route's $MOUNT is delivered once (EXEC-SEED-7): {:?}", response.transitions);
}

#[test]
fn control_a_route_with_a_server_trait_posts_exactly_one_ordinary_leg() {
    let mount = landing_mount("/mixed", &["Shell", "Data"], true);
    assert_eq!(mount.legs.len(), 1);
    assert_eq!(mount.stateful_legs.len(), 1);
    let names: Vec<&str> = mount.stateful_legs[0].seeds.iter().map(|s| s.trait_name.as_str()).collect();
    assert_eq!(names, vec!["Data"], "the leg is the server trait's mount, not a route-only leg");
    assert_eq!(mount.legs[0].leg.route.as_deref(), Some("/mixed"));
}

#[test]
fn control_a_route_only_leg_opens_no_session() {
    let mount = landing_mount("/landing", &["Shell"], true);
    let server = orbital_core_runtime::embed::EmbeddedServer::new(client_only_route_schema(true), crate::support::SCHEDULER).unwrap();
    let before = server.kernel().frame_sessions();
    server.start("Home", mount.legs[0].leg.clone()).unwrap();
    assert_eq!(server.kernel().frame_sessions(), before, "the route-only leg admitted no session");
}

#[test]
fn control_a_client_only_route_nobody_listens_to_posts_nothing() {
    let mount = landing_mount("/landing", &["Shell"], false);
    assert!(mount.legs.is_empty() && mount.stateful_legs.is_empty());
}

fn board_schema(watcher_listens: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "board",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Watcher", "dispatch": "client", "listens": watcher_listens,
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "SAVED" }] } },
                { "name": "Feed", "linkedEntity": "Note", "emits": [{ "event": "SAVED", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Note", {}]] }] } }
            ],
            "pages": [{ "name": "Wall", "path": "/wall", "traits": [{ "ref": "Watcher" }] }]
        }]
    }))
    .unwrap()
}

fn wall_mount(watcher_listens: serde_json::Value) -> orbital_core_runtime::embed::wire::MountWire {
    let k = EmbeddedKernel::new(board_schema(watcher_listens), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec!["Watcher".to_string()]).unwrap();
    k.dispatch_route_mount(Some("/wall"), &[seed("Watcher")], None, Value::Null).unwrap()
}

#[test]
fn a_split_page_with_no_server_trait_still_records_its_mount_and_hears_a_server_emit() {
    let listens = json!([{ "event": "SAVED", "triggers": "SAVED", "source": { "kind": "trait", "trait": "Feed" } }]);
    let mount = wall_mount(listens.clone());
    assert_eq!(mount.legs.len(), 1, "one route-only leg");
    assert_eq!(mount.stateful_legs.len(), 1);
    assert_eq!(mount.legs[0].leg.mount.as_ref().map(Vec::len), Some(0));
    assert_eq!(mount.legs[0].leg.route.as_deref(), Some("/wall"));

    let server = orbital_core_runtime::embed::EmbeddedServer::new(board_schema(listens), crate::support::SCHEDULER).unwrap();
    server.start("Board", mount.legs[0].leg.clone()).unwrap();
    let item = json!({ "event": "SAVED", "payload": {}, "source": { "orbital": "Board", "trait": "Feed" } }).to_string();
    assert!(server.live_item_for_client(&item, Some("c1")).unwrap().is_some(), "the client mounted a listener of Feed");
}

#[test]
fn control_a_page_whose_browser_traits_listen_to_nothing_posts_no_extra_leg() {
    let mount = wall_mount(json!([]));
    assert!(mount.legs.is_empty() && mount.stateful_legs.is_empty());
}

fn focus_schema(display_effects: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "plan",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Plan",
            "entity": { "name": "View", "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "focus", "type": "string" }] },
            "traits": [
                { "name": "Display", "linkedEntity": "View", "dispatch": "client",
                  "listens": [{ "event": "LOADED", "triggers": "ARRIVED", "source": { "kind": "trait", "trait": "Data" } }],
                  "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "INIT", "effects": display_effects },
                        { "from": "loading", "to": "ready", "event": "ARRIVED", "effects": [] }] } },
                { "name": "Data", "linkedEntity": "View",
                  "emits": [{ "event": "LOADED", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["persist", "create", "View", { "focus": "x" }], ["emit", "LOADED", {}]] }] } }
            ]
        }]
    }))
    .unwrap()
}

fn focus_mount(display_effects: serde_json::Value) -> orbital_core_runtime::embed::wire::MountWire {
    let k = EmbeddedKernel::new(focus_schema(display_effects), "c1", crate::support::SCHEDULER).unwrap();
    k.dispatch_mount(
        &[seed("Display"), seed("Data")],
        None,
        from_json_value(&json!({ "person": "Ana" })).unwrap(),
    )
    .unwrap()
}

fn carried_focus(rows: &Option<ValueMap>) -> Option<String> {
    rows.as_ref()
        .and_then(|rows| rows.get("Display"))
        .and_then(|row| row.get_path("focus")).as_deref()
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// EXEC-DIST-10: the host runs no copy of a `[client]` seed, so the mount leg posts only the server seed and carries no
/// row of Display, whatever its INIT wrote.
#[test]
fn a_mount_leg_posts_only_the_server_seed_and_carries_no_row_of_a_browser_run_seed() {
    let mount = focus_mount(json!([["set", "@entity.focus", "@payload.person"]]));
    assert!(mount.failed.is_none(), "{:?}", mount.failed);
    assert_eq!(mount.legs.len(), 1, "{:?}", mount.legs);
    assert_eq!(carried_focus(&mount.legs[0].leg.entity_by_trait), None);
    let stateful: Vec<&str> = mount.stateful_legs[0].seeds.iter().map(|s| s.trait_name.as_str()).collect();
    assert_eq!(stateful, vec!["Data"]);
}

#[test]
fn control_a_browser_run_seed_that_wrote_nothing_carries_no_row() {
    let mount = focus_mount(json!([]));
    assert_eq!(mount.legs.len(), 1);
    assert_eq!(carried_focus(&mount.legs[0].leg.entity_by_trait), None);
}

fn host_kernel() -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let k = orbital_core_runtime::kernel::RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        std::sync::Arc::new(InMemoryEntityCache::new()) as std::sync::Arc<dyn EntitySource>,
        {
            let mut c = crate::support::config();
            c.environment = orbital_core_base::effect_types::RuntimeEnvironment::Server;
            c
        },
    );
    k.register_schema(focus_schema(json!([["set", "@entity.focus", "@payload.person"]]))).unwrap();
    k
}

fn rows(trait_name: &str, focus: &str) -> ValueMap {
    ValueMap::from_iter([(trait_name.into(), from_json_value::<Value>(&json!({ "focus": focus })).unwrap())])
}

fn host_focus(k: &orbital_core_runtime::kernel::RuntimeKernel, trait_name: &str) -> Option<String> {
    k.program_turn().snapshot_trait(trait_name, None).entity.get_path("focus").as_deref().and_then(Value::as_str).map(str::to_string)
}

/// EXEC-DIST-10: a mount names the seeds the host runs; a browser-run trait the host's cascade reaches is no seed, so its
/// carried row is folded too, or the cascade runs it over defaults.
#[test]
fn a_host_mount_folds_the_row_of_a_browser_run_trait_that_is_no_seed() {
    let k = host_kernel();
    k.program_turn().prepare_mount(&Default::default(), &[seed("Data")], None, Some(&rows("Display", "Ana")), None);
    assert_eq!(host_focus(&k, "Display").as_deref(), Some("Ana"));
}

#[test]
fn control_a_host_mount_folds_no_rider_row_for_a_seed_it_runs_itself() {
    let k = host_kernel();
    k.program_turn().prepare_mount(&Default::default(), &[seed("Display")], None, Some(&rows("Display", "Ana")), None);
    assert_ne!(host_focus(&k, "Display").as_deref(), Some("Ana"));
}

#[test]
fn edge_a_host_mount_folds_the_row_of_a_server_trait_the_browser_ran_and_did_not_post() {
    let k = host_kernel();
    k.program_turn().prepare_mount(&Default::default(), &[seed("Display")], None, Some(&rows("Data", "Ana")), None);
    assert_eq!(host_focus(&k, "Data").as_deref(), Some("Ana"));
}

/// The search page shape (Project Friday `/search/:q`): `Route`, `Search` and `Responder` are server-aware (no
/// `dispatch`). `Route` INIT emits Q (no server work of its own); `Search` INIT fetches, and on Q emits ASK;
/// `Responder` answers ASK with a fetch. With `route_q` off, Route's INIT emits nothing.
fn route_query_schema(route_q: bool) -> OrbitalSchema {
    let emits: Vec<serde_json::Value> = if route_q { vec![json!(["emit", "Q", { "q": "aria" }])] } else { vec![] };
    from_json_value(&json!({
        "name": "search",
        "typeContractVersion": 1, "orbitals": [{
            "name": "People",
            "entity": { "name": "Person", "persistence": "persistent", "collection": "people",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Route",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": emits }] } },
                { "name": "Search", "linkedEntity": "Person",
                  "listens": [{ "event": "Q", "triggers": "GOT_Q", "source": { "kind": "trait", "trait": "Route" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Person", {}]] },
                        { "from": "idle", "to": "idle", "event": "GOT_Q", "effects": [["emit", "ASK", { "queryText": "@payload.q" }]] }] } },
                { "name": "Responder", "linkedEntity": "Person",
                  "listens": [{ "event": "ASK", "triggers": "ASKED", "source": { "kind": "trait", "trait": "Search" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "answering" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "answering", "event": "ASKED", "effects": [["fetch", "Person", {}]] }] } }
            ]
        }]
    }))
    .unwrap()
}

/// What the host is handed for a mount of `order`: the seeds of every posted leg, and whether a posted leg targets
/// Responder carrying ASK's payload.
fn route_query_posted(route_q: bool, order: &[&str], stateful: bool) -> (Vec<String>, bool) {
    let k = EmbeddedKernel::new(route_query_schema(route_q), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(order.iter().map(|t| t.to_string()).collect()).unwrap();
    let seeds: Vec<MountSeed> = order.iter().map(|t| seed(t)).collect();
    let mount = k.dispatch_mount(&seeds, None, Value::Null).unwrap();
    let legs = if stateful { &mount.stateful_legs } else { &mount.legs };
    let seeded: Vec<String> = legs.iter().flat_map(|l| l.seeds.iter().map(|s| s.trait_name.clone())).collect();
    let responder_leg = legs.iter().any(|l| {
        l.leg.target_trait.as_deref() == Some("Responder") && l.leg.payload.as_ref().and_then(|p| p.get_path("queryText")).is_some()
    });
    (seeded, responder_leg)
}

/// EXEC-DIST-2: every server-aware seed is posted for the host to run, so the host asks Responder itself.
#[test]
fn a_mount_posts_every_server_seed_so_the_host_asks_the_responder() {
    for stateful in [true, false] {
        for order in [&["Route", "Search", "Responder"][..], &["Search", "Responder", "Route"][..], &["Route", "Responder", "Search"][..]] {
            let (seeded, _) = route_query_posted(true, order, stateful);
            let mut sorted = seeded.clone();
            sorted.sort();
            assert_eq!(sorted, vec!["Responder".to_string(), "Route".to_string(), "Search".to_string()], "stateful={stateful} {order:?}: {seeded:?}");
        }
    }
}

/// A `[client]` `Route` whose INIT emits Q reaches the server `Search` as a leg with the payload; one that emits nothing posts none.
#[test]
fn a_client_route_seed_whose_emit_reaches_a_server_listener_posts_the_leg() {
    let mount = mount_of(with_client_traits(route_query_schema(true), &["Route"]), &["Route"]);
    let to_search = mount
        .seeds
        .iter()
        .flat_map(|s| s.server_legs.iter())
        .any(|r| r.leg.target_trait.as_deref() == Some("Search") && r.leg.payload.as_ref().and_then(|p| p.get_path("q")).is_some());
    assert!(to_search, "{:?}", seed_leg_targets(&mount));
}

#[test]
fn control_a_client_route_seed_that_emits_nothing_posts_nothing() {
    let mount = mount_of(with_client_traits(route_query_schema(false), &["Route"]), &["Route"]);
    assert!(mount.legs.is_empty() && mount.seeds.iter().all(|s| s.server_legs.is_empty()), "{:?}", mount.legs);
}

// G-ORB-668 (EXEC-SEED-7, EXEC-DIST-15): the browser kernel's route mount hands each seed the route's params, so an INIT
// declaring them as a required payload passes with a payload that names none.
fn route_param_init_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "forms",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "Person", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "ItemForm", "linkedEntity": "Person", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init", "payloadSchema": [{ "name": "id", "type": "string", "required": true }] }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }],
            "pages": [{ "name": "Form", "path": "/forms/:id", "traits": [{ "ref": "ItemForm" }] }]
        }]
    }))
    .unwrap()
}

#[test]
fn g_orb_668_a_browser_kernel_route_mount_runs_init_with_the_routes_params() {
    let k = EmbeddedKernel::new(route_param_init_schema(), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec!["ItemForm".to_string()]).unwrap();
    let mount = k.dispatch_route_mount_crumbed(Some("/forms/7"), None, &[seed("ItemForm")], None, Value::Null).unwrap();
    assert!(mount.failed.is_none(), "{:?}", mount.failed);
    assert_eq!(mount.seeds.len(), 1);
}

// EXEC-DIST-11 (G-CROSS-412): a reseed or mount leg to a host that holds the state carries what that host folds.
fn restore_thread_with_scratch(k: &EmbeddedKernel) {
    k.kernel().program_turn().restore_trait(
        "Thread",
        None,
        orbital_core_runtime::kernel::TraitSnapshot {
            state: "idle".into(),
            entity: row(json!({ "activeChannel": "random", "scratch": "a-large-unread-value" })),
        },
    );
}

#[test]
fn a_stateful_reseed_leg_carries_only_the_fields_the_browser_holds() {
    let (k, _) = mounted_composer();
    restore_thread_with_scratch(&k);
    let leg = k.reseed_leg_for(&[seed("Thread")], None, true);
    let carried = serde_json::to_value(leg.entity_by_trait.expect("the held frame")).unwrap();
    assert_eq!(carried["Thread"]["activeChannel"], json!("random"));
    assert!(carried["Thread"].get("scratch").is_none(), "{carried}");
    assert!(leg.traits.as_ref().is_some_and(|t| t.iter().any(|f| f.r#trait == "Thread")));
}

/// EXEC-DIST-9, EXEC-DIST-10: the host holds no copy of a `[client]` trait, so a reconnect names and carries only what the
/// host runs. A client part may hold a whole program in its row (169 MB as JSON on the review page): its host refused
/// every reconnect with 413 and the page never came back.
#[test]
fn a_reconnect_mounts_and_carries_nothing_of_a_browser_run_trait() {
    let k = EmbeddedKernel::new(focus_schema(json!([["set", "@entity.focus", "@payload.person"]])), "c1", crate::support::SCHEDULER).unwrap();
    k.dispatch_mount(&[seed("Display"), seed("Data")], None, from_json_value(&json!({ "person": "Ana" })).unwrap()).unwrap();
    for stateful in [true, false] {
        let leg = k.reseed_leg_for(&[seed("Display"), seed("Data")], None, stateful);
        let mounted: Vec<&str> = leg.mount.iter().flatten().map(|s| s.r#trait.as_str()).collect();
        assert_eq!(mounted, ["Data"], "stateful={stateful}");
        assert!(leg.traits.iter().flatten().all(|t| t.r#trait == "Data"), "stateful={stateful}: {:?}", leg.traits);
        assert_eq!(carried_focus(&leg.entity_by_trait), None, "stateful={stateful}");
    }
    let only = k.reseed_leg_for(&[seed("Display")], None, true);
    assert!(only.mount.as_ref().is_some_and(Vec::is_empty), "edge: it still opens the session, running nothing: {:?}", only.mount);
}

fn reconnect_leg_for(k: &EmbeddedKernel, topology: orbital_core_runtime::client::bridge::HostTopology) -> serde_json::Value {
    let held = orbital_core_runtime::client::bridge::SessionHeld { orbital: "ChatOrbital".into(), entity_id: None, locale: None };
    let plan = orbital_core_runtime::client::bridge::plan_reseed(k, &held, topology, orbital_core_runtime::effects::response::LegResidence::Server);
    let leg = plan.legs.into_iter().find(|reseed| reseed.leg.mount.as_ref().is_some_and(|seeds| seeds.iter().any(|s| s.r#trait == "Thread"))).expect("a reseed leg that mounts Thread");
    serde_json::to_value(leg.leg.entity_by_trait.expect("the held frame")).unwrap()
}

#[test]
fn the_reconnect_plan_for_a_stateful_host_carries_only_the_fields_the_browser_holds() {
    use orbital_core_runtime::client::bridge::HostTopology;
    let (k, _) = mounted_composer();
    restore_thread_with_scratch(&k);
    let carried = reconnect_leg_for(&k, HostTopology::HoldsCircuitState);
    assert_eq!(carried["Thread"]["activeChannel"], json!("random"));
    assert!(carried["Thread"].get("scratch").is_none(), "{carried}");
}

#[test]
fn control_the_reconnect_plan_for_a_stateless_host_carries_every_field_the_client_holds() {
    use orbital_core_runtime::client::bridge::HostTopology;
    let (k, _) = mounted_composer();
    restore_thread_with_scratch(&k);
    let carried = reconnect_leg_for(&k, HostTopology::CarriesCircuitState);
    assert_eq!(carried["Thread"]["scratch"], json!("a-large-unread-value"));
}

#[test]
fn control_a_stateless_reseed_leg_carries_every_field_the_client_holds() {
    let (k, _) = mounted_composer();
    restore_thread_with_scratch(&k);
    let leg = k.reseed_leg(&[seed("Thread")], None);
    let carried = serde_json::to_value(leg.entity_by_trait.expect("the held frame")).unwrap();
    assert_eq!(carried["Thread"]["scratch"], json!("a-large-unread-value"));
}

#[test]
fn a_stateful_mount_leg_carries_only_the_fields_the_browser_holds_and_a_stateless_one_every_field() {
    let (k, _) = mounted_composer();
    restore_thread_with_scratch(&k);
    let again = k.dispatch_mount(&[seed("Thread")], None, Value::Null).unwrap();
    let stateful = serde_json::to_value(again.stateful_legs[0].leg.entity_by_trait.clone().expect("the frame")).unwrap();
    assert_eq!(stateful["Thread"]["activeChannel"], json!("random"));
    assert!(stateful["Thread"].get("scratch").is_none(), "{stateful}");
    if let Some(rows) = again.legs.first().and_then(|g| g.leg.entity_by_trait.clone()) {
        let stateless = serde_json::to_value(rows).unwrap();
        assert_eq!(stateless["Thread"]["scratch"], json!("a-large-unread-value"), "{stateless}");
    }
}

// EXEC-DIST-11 (G-CROSS-1233): a stateful host folds only the fields the browser holds, so no leg to it carries another field.
fn hybrid_client_only_server_leg(k: &EmbeddedKernel, topology: orbital_core_runtime::client::bridge::HostTopology) -> serde_json::Value {
    use orbital_core_runtime::client::bridge::DispatchLegs;
    use orbital_core_runtime::embed::wire::RoutedLeg;
    let routed = RoutedLeg {
        orbital: "Shop".to_string(),
        leg: from_json_value(&json!({
            "event": "LOAD",
            "targetTrait": "Lister",
            "entityByTrait": { "Lister": { "id": "i1", "cachedProgram": "a-very-large-value-the-browser-never-reads" } }
        }))
        .unwrap(),
    };
    let wire = DispatchLegs {
        server_legs: vec![routed],
        mode: orbital_core_base::dispatch_mode::DispatchMode::HybridClientOnly,
        already_delivered: Vec::new(),
        awaiting: Vec::new(),
        flight: None,
        stateful_leg: None,
    };
    let planned = topology.plan_dispatch(wire).legs.remove(0);
    serde_json::to_value(k.posted_leg(std::sync::Arc::unwrap_or_clone(planned.leg), planned.keeps_state, topology)).unwrap()
}

// G-ORBITAL-CORE-434: the plans for both topologies hold one request, not a copy each.
#[test]
fn both_topologies_plans_share_one_leg_request() {
    use orbital_core_runtime::client::bridge::{ByTopology, DispatchLegs};
    use orbital_core_runtime::embed::wire::RoutedLeg;
    let by = ByTopology::of_legs(DispatchLegs {
        server_legs: vec![RoutedLeg {
            orbital: "Shop".to_string(),
            leg: from_json_value(&json!({ "event": "LOAD", "targetTrait": "Lister" })).unwrap(),
        }],
        mode: orbital_core_base::dispatch_mode::DispatchMode::PersistedAwaited,
        already_delivered: Vec::new(),
        awaiting: Vec::new(),
        flight: None,
        stateful_leg: None,
    });
    assert!(std::sync::Arc::ptr_eq(&by.carries.legs[0].leg, &by.holds.legs[0].leg));
    assert!(by.carries.legs[0].keeps_state && !by.holds.legs[0].keeps_state, "control: the two plans still differ");
    let mut sealed = by.holds.legs[0].leg.clone();
    std::sync::Arc::make_mut(&mut sealed).route = Some("/shop".to_string());
    assert!(!std::sync::Arc::ptr_eq(&sealed, &by.holds.legs[0].leg), "control: a modified leg is its own copy");
    assert_eq!(by.holds.legs[0].leg.route, None);
}

#[test]
fn g_cross_1233_a_leg_to_a_stateful_host_never_carries_a_field_the_browser_does_not_hold() {
    use orbital_core_runtime::client::bridge::HostTopology;
    let k = kernel();
    let posted = hybrid_client_only_server_leg(&k, HostTopology::HoldsCircuitState);
    assert!(!posted.to_string().contains("cachedProgram"), "{posted}");
    assert_eq!(posted["targetTrait"], json!("Lister"));
}

#[test]
fn control_a_leg_to_a_stateless_host_carries_the_whole_row() {
    use orbital_core_runtime::client::bridge::HostTopology;
    let k = kernel();
    let posted = hybrid_client_only_server_leg(&k, HostTopology::CarriesCircuitState);
    assert_eq!(posted["entityByTrait"]["Lister"]["cachedProgram"], json!("a-very-large-value-the-browser-never-reads"));
}

#[test]
fn exec_dist_11_posted_and_stateful_leg_narrow_one_way() {
    use orbital_core_runtime::client::bridge::HostTopology;
    let (k, _) = mounted_composer();
    let leg: orbital_core_runtime::effects::response::EventRequest = from_json_value(&json!({
        "event": "LOAD",
        "targetTrait": "Thread",
        "entityByTrait": { "Thread": { "activeChannel": "random", "scratch": "a-large-unread-value" } }
    }))
    .unwrap();
    let posted = serde_json::to_value(k.posted_leg(leg.clone(), true, HostTopology::HoldsCircuitState)).unwrap();
    let stateful = serde_json::to_value(k.stateful_leg(leg)).unwrap();
    assert_eq!(posted["entityByTrait"], stateful["entityByTrait"]);
    assert_eq!(stateful["entityByTrait"], json!({ "Thread": { "activeChannel": "random" } }));
}

#[test]
fn exec_dist_7_every_leg_carries_frames_protocol() {
    let (k, _) = mounted_composer();
    let mount = k.dispatch_mount(&[seed("Thread"), seed("Composer")], None, Value::Null).unwrap();
    for group in mount.legs.iter().chain(&mount.stateful_legs) {
        assert_eq!(group.leg.frames_protocol, 2, "{:?}", group.leg);
        assert!(serde_json::to_value(&group.leg).unwrap()["payload"].get("_awaitingInit").is_some(), "{:?}", group.leg);
    }
    let cascade = client_cascade_mount(true, &["A"]);
    assert!(!cascade.hops.is_empty(), "the cascade to C owes a hop");
    for hop in &cascade.hops {
        assert_eq!(hop.leg.frames_protocol, 2, "{:?}", hop.leg);
        assert!(serde_json::to_value(&hop.leg).unwrap()["payload"].get("_awaitingInit").is_some(), "{:?}", hop.leg);
    }
    assert_eq!(k.reseed_leg(&[seed("Thread")], None).frames_protocol, 2);
    assert_eq!(k.frames_since_leg(0).frames_protocol, 2);
}

// EXEC-DIST-11: a row the browser table does not narrow (here one that is not an object) is kept whole by every leg.
#[test]
fn exec_dist_11_a_row_the_table_does_not_narrow_is_kept_whole_in_every_leg() {
    use orbital_core_runtime::client::bridge::HostTopology;
    let (k, _) = mounted_composer();
    let leg: orbital_core_runtime::effects::response::EventRequest = from_json_value(&json!({
        "event": "LOAD",
        "targetTrait": "Thread",
        "entityByTrait": { "Thread": "untouched" }
    }))
    .unwrap();
    let whole = json!({ "Thread": "untouched" });
    let posted = serde_json::to_value(k.posted_leg(leg.clone(), true, HostTopology::HoldsCircuitState)).unwrap();
    assert_eq!(posted["entityByTrait"], whole, "posted");
    let stateful = serde_json::to_value(k.stateful_leg(leg)).unwrap();
    assert_eq!(stateful["entityByTrait"], whole, "stateful");
    k.kernel().program_turn().restore_trait(
        "Thread",
        None,
        orbital_core_runtime::kernel::TraitSnapshot { state: "idle".into(), entity: Value::string("untouched") },
    );
    let reseed = serde_json::to_value(k.reseed_leg_for(&[seed("Thread")], None, true)).unwrap();
    assert_eq!(reseed["entityByTrait"], whole, "reseed");
}

/// A page's kernel, its server running the other half; `Shelf` reads rows the browser keeps when it mounts, `Desk` is the
/// server's. `stated`: the host opened a store kernel.
fn shelved(stated: bool) -> (EmbeddedKernel, orbital_core_runtime::embed::wire::MountWire) {
    let program = from_json_value(&json!({
        "name": "Shelves", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Draft", "persistence": "persistent", "collection": "drafts", "browser": true, "fields": [{ "name": "id", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
            "traits": [
                { "name": "Shelf", "linkedEntity": "Draft", "dispatch": "client", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Draft", {}]] }] } },
                { "name": "Desk", "linkedEntity": "Note", "dispatch": "server", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shelf" }, { "ref": "Desk" }] }]
        }]
    }))
    .unwrap();
    let page = EmbeddedKernel::with_halves(program, "tab", None, orbital_core_runtime::config::ProgramHalves::Split, crate::support::SCHEDULER).unwrap();
    if stated {
        page.state_browser_store();
    }
    let entered = page.enter(Some("/"), "home", vec!["Shelf".to_string(), "Desk".to_string()]).unwrap();
    let mounted = page.dispatch_route_mount(Some("/"), &entered.seeds, None, Value::Null).unwrap();
    (page, mounted)
}

fn at_store(leg: &orbital_core_runtime::effects::response::EventRequest) -> bool {
    leg.residence == Some(orbital_core_runtime::effects::response::LegResidence::Browser)
}

// EXEC-DIST-6: a mount is posted by orbital and residence, and each kernel is asked to release what it mounted.
#[test]
fn exec_dist_6_a_page_mounts_and_releases_each_trait_in_the_kernel_that_runs_it() {
    let (page, mounted) = shelved(true);
    for legs in [&mounted.legs, &mounted.stateful_legs] {
        let posted: Vec<_> = legs.iter().map(|group| (at_store(&group.leg), group.seeds.iter().map(|seed| seed.trait_name.as_str()).collect::<Vec<_>>(), group.leg.route.as_deref())).collect();
        assert_eq!(posted, [(true, vec!["Shelf"], None), (false, vec!["Desk"], Some("/"))], "the route is the server's");
    }
    let mut left: Vec<_> = page.leave().into_iter().map(|left| (at_store(&left.leg), left.traits)).collect();
    left.sort();
    assert_eq!(left, [(false, vec!["Desk".to_string()]), (true, vec!["Shelf".to_string()])]);
}

#[test]
fn control_with_no_store_kernel_a_page_mounts_and_releases_in_one() {
    let (page, mounted) = shelved(false);
    assert_eq!(mounted.legs.len(), 1);
    let left = page.leave();
    assert_eq!(left.iter().map(|left| (at_store(&left.leg), left.traits.len())).collect::<Vec<_>>(), [(false, 2)]);
}

// EXEC-DIST-19: the store's session is set up again by a mount of nothing; the server's by what the page mounted.
#[test]
fn exec_dist_19_the_store_is_asked_for_its_session_alone() {
    use orbital_core_runtime::client::bridge::{plan_reseed, HostTopology, SessionHeld};
    use orbital_core_runtime::effects::response::LegResidence;
    let (page, _) = shelved(true);
    let held = SessionHeld { orbital: "Shop".into(), entity_id: None, locale: None };
    let plan = |at| plan_reseed(&page, &held, HostTopology::HoldsCircuitState, at).legs;
    let store = plan(LegResidence::Browser);
    assert_eq!(store.iter().map(|reseed| (at_store(&reseed.leg), reseed.leg.mount.clone(), reseed.leg.route.clone())).collect::<Vec<_>>(), [(true, Some(Vec::new()), None)]);
    let server = plan(LegResidence::Server);
    assert!(server.iter().all(|reseed| !at_store(&reseed.leg) && reseed.leg.route.as_deref() == Some("/")), "control: {server:?}");
}
