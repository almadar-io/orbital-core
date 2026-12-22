use super::*;
use super::request::{Opened, RequestCaller};
use crate::effects::response::LifecycleEvent;
use crate::effects::MountSeed;
use crate::entity_source::InMemoryEntityCache;
use orbital_core_base::json_value::from_json_value;

fn desk() -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Notes", "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "ADD", "name": "Add" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }, { "from": "idle", "to": "idle", "event": "ADD" }]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::default());
    kernel.register_schema(schema).unwrap();
    kernel
}

fn mount(client: &str, frames_protocol: u8) -> EventRequest {
    EventRequest {
        event: "INIT".to_string(),
        client_id: Some(client.to_string()),
        mount: Some(vec![MountSeed { r#trait: "Notes".to_string(), event: LifecycleEvent::Init }]),
        frames_protocol,
        ..Default::default()
    }
}

fn caller() -> RequestCaller {
    RequestCaller::default()
}

#[test]
fn a_mistyped_orbital_leaves_no_mount_and_a_real_one_records_it() {
    let kernel = desk();
    let Err(failure) = kernel.program_turn().open_request("Dsk", &mount("tab-1", 0), caller()) else { panic!("a mistyped orbital opens nothing") };
    assert_eq!((failure.code, failure.status), ("ORBITAL_NOT_FOUND", 404), "{failure:?}");
    assert!(!kernel.trait_mounted("Notes"), "the refused request recorded a mount");
    assert!(matches!(kernel.program_turn().open_request("Desk", &mount("tab-1", 0), caller()), Ok(Opened::Run(_))));
    assert!(kernel.trait_mounted("Notes"), "control: the real orbital records the mount");
}

#[test]
fn a_client_of_frame_protocol_2_is_answered_frames_that_name_their_epoch() {
    let kernel = desk();
    let _held = kernel.program_turn().open_request("Desk", &mount("tab-1", 2), caller()).ok();
    let ask = EventRequest { event: "SYNC".to_string(), client_id: Some("tab-1".to_string()), frames_since: Some(0), frames_protocol: 2, ..Default::default() };
    let Ok(Opened::Answered(answer)) = kernel.program_turn().open_request("Desk", &ask, caller()) else { panic!("a frames ask is answered before any dispatch") };
    assert!(answer.frames.as_ref().is_some_and(|frames| frames.epoch.is_some()), "{answer:?}");
    let _other = kernel.program_turn().open_request("Desk", &mount("tab-2", 0), caller()).ok();
    let plain = EventRequest { client_id: Some("tab-2".to_string()), frames_protocol: 0, ..ask };
    let Ok(Opened::Answered(plain)) = kernel.program_turn().open_request("Desk", &plain, caller()) else { panic!("a frames ask is answered before any dispatch") };
    assert!(plain.frames.as_ref().is_some_and(|frames| frames.epoch.is_none()), "control: protocol 1 names no epoch: {plain:?}");
}

#[test]
fn an_input_request_names_its_trait_and_a_plain_one_need_not() {
    let kernel = desk();
    let request = EventRequest { event: "ADD".to_string(), ..Default::default() };
    let Err(failure) = kernel.program_turn().open_request("Desk", &request, RequestCaller { input: true, ..caller() }) else { panic!("an input request with no trait is refused") };
    assert_eq!((failure.code, failure.status), ("NO_TRAIT", 400), "{failure:?}");
    assert!(matches!(kernel.program_turn().open_request("Desk", &request, caller()), Ok(Opened::Run(_))), "control: the same request, not an input, is discovered");
}

#[test]
fn a_finished_request_echoes_the_whole_orbitals_held_states() {
    let kernel = desk();
    let request = EventRequest { event: "ADD".to_string(), target_trait: Some("Notes".to_string()), ..Default::default() };
    let Ok(Opened::Run(run)) = kernel.program_turn().open_request("Desk", &request, caller()) else { panic!("a targeted request runs") };
    let answer = kernel.program_turn().finish_request(&run, &[]);
    assert_eq!(answer.states.get("Notes").map(String::as_str), Some("idle"), "{answer:?}");
    assert!(answer.transitions.is_none(), "no step ran, no hop is listed");
    let mut untouched = EventResponse::default();
    kernel.program_turn().echo_held_states(&mut untouched, "Nope", None);
    assert!(untouched.states.is_empty(), "control: a trait of no orbital echoes nothing");
}

fn add(client: &str) -> EventRequest {
    EventRequest { event: "ADD".to_string(), client_id: Some(client.to_string()), target_trait: Some("Notes".to_string()), ..Default::default() }
}

fn refused_not_client_sendable(opened: Result<Opened, super::request::RequestFailure>) -> bool {
    matches!(opened, Ok(Opened::Answered(answer)) if answer.rejections.as_ref().and_then(|r| r.first()).is_some_and(|r| r.code == TransitionRejectionCode::NotClientSendable))
}

/// G-CROSS-959 deny by default: a `wire` request whose door states no `client` option is a client's, so an event no
/// client can produce (Notes' ADD, rendered nowhere) is refused.
#[test]
fn a_wire_request_with_no_client_option_is_on_the_client_channel() {
    use crate::effects::response::RequestChannel;
    assert_eq!(RequestCaller { wire: true, ..caller() }.channel(), RequestChannel::Client);
    let kernel = desk();
    let _mounted = kernel.program_turn().open_request("Desk", &mount("tab-1", 0), caller()).ok();
    let opened = kernel.program_turn().open_request("Desk", &add("tab-1"), RequestCaller { wire: true, ..caller() });
    assert!(refused_not_client_sendable(opened), "an unstated client option on a wire request is the client channel");
}

#[test]
fn a_wire_request_that_states_client_false_is_the_programs() {
    use crate::effects::response::RequestChannel;
    assert_eq!(RequestCaller { wire: true, client: Some(false), ..caller() }.channel(), RequestChannel::Program);
    assert_eq!(caller().channel(), RequestChannel::Program, "no wire, no option: the program's own dispatch");
    assert_eq!(RequestCaller { client: Some(true), ..caller() }.channel(), RequestChannel::Client);
    assert_eq!(RequestCaller { input: true, wire: true, client: Some(false) }.channel(), RequestChannel::Input);
    assert_eq!(RequestCaller { input: true, wire: true, ..caller() }.channel(), RequestChannel::ClientInput, "an unstated door is a client's");
    let kernel = desk();
    let _mounted = kernel.program_turn().open_request("Desk", &mount("tab-1", 0), caller()).ok();
    let opened = kernel.program_turn().open_request("Desk", &add("tab-1"), RequestCaller { wire: true, client: Some(false), ..caller() });
    assert!(matches!(opened, Ok(Opened::Run(_))), "control: the program's own door runs its step");
}

fn mount_awaiting(sidecar: serde_json::Value) -> EventRequest {
    EventRequest { payload: Some(from_json_value(&serde_json::json!({ "_awaitingInit": sidecar })).unwrap()), ..mount("tab-1", 0) }
}

#[test]
fn a_request_whose_awaiting_sidecar_is_not_a_list_of_strings_is_refused_and_opens_nothing() {
    for sidecar in [serde_json::json!("Notes"), serde_json::json!(["Notes", 7])] {
        let kernel = desk();
        let Ok(Opened::Answered(answer)) = kernel.program_turn().open_request("Desk", &mount_awaiting(sidecar), caller()) else { panic!("a malformed sidecar is answered before any dispatch") };
        assert!(!answer.success && answer.error.as_deref().is_some_and(|e| e.contains("_awaitingInit")), "{answer:?}");
        assert!(!kernel.trait_mounted("Notes"), "the refused request recorded a mount");
    }
}

#[test]
fn control_a_request_whose_awaiting_sidecar_lists_trait_names_opens() {
    let kernel = desk();
    assert!(matches!(kernel.program_turn().open_request("Desk", &mount_awaiting(serde_json::json!(["Notes"])), caller()), Ok(Opened::Run(_))));
    assert!(kernel.trait_mounted("Notes"));
}

fn row(value: serde_json::Value) -> Arc<Value> {
    Arc::new(from_json_value(&value).unwrap())
}

fn tick_leg(kernel: &RuntimeKernel, listed: serde_json::Value) -> Result<super::request::LegRecord, super::request::RequestFailure> {
    let listed = Ok(vec![row(listed)]);
    kernel.leg_record(super::request::LegSource::Tick { trait_name: "Notes", tick: "pulse", listed })
}

#[test]
fn a_tick_leg_over_a_listed_row_with_no_id_is_refused() {
    for listed in [serde_json::json!({ "title": "a" }), serde_json::json!({ "id": "" }), serde_json::json!({ "id": 7 })] {
        let failure = tick_leg(&desk(), listed).expect_err("a row with no id is no row of the tick");
        assert!(failure.message.contains("no-row-key"), "{failure:?}");
    }
}

#[test]
fn control_a_tick_leg_names_its_rows_and_the_held_states() {
    let record = tick_leg(&desk(), serde_json::json!({ "id": "n1" })).expect("a tick leg");
    let run = orbital_core_base::json_value::value_to_json(&record.run);
    assert_eq!(run["rows"], serde_json::json!(["n1"]), "{run}");
    assert_eq!(orbital_core_base::json_value::value_to_json(&record.states)["Notes"], "idle");
}

fn opened(kernel: &Arc<RuntimeKernel>, request: &EventRequest) -> Box<super::request::RequestRun> {
    let Ok(Opened::Run(run)) = kernel.program_turn().open_request("Desk", request, caller()) else { panic!("the request opens a run") };
    run
}

#[test]
fn a_leg_continuing_a_delivered_dispatch_is_refused_by_name() {
    let kernel = desk();
    let _mounted = kernel.program_turn().open_request("Desk", &mount("tab-1", 0), caller()).ok();
    let request = EventRequest { dispatch_log: Some(crate::effects::response::DispatchLog::default()), ..add("tab-1") };
    let run = opened(&kernel, &request);
    let failure = kernel.leg_record(super::request::LegSource::Request(&run)).expect_err("no .lolo leg continues a log");
    assert_eq!((failure.code, failure.status), ("UNSUPPORTED", 400), "{failure:?}");
}

#[test]
fn control_a_targeted_leg_is_planned() {
    let kernel = desk();
    let _mounted = kernel.program_turn().open_request("Desk", &mount("tab-1", 0), caller()).ok();
    let run = opened(&kernel, &add("tab-1"));
    let record = kernel.leg_record(super::request::LegSource::Request(&run)).expect("a targeted leg");
    assert_eq!(orbital_core_base::json_value::value_to_json(&record.run)["kind"], "targeted");
}

#[test]
fn a_mount_plan_answers_no_seed_of_an_undeclared_trait() {
    let kernel = desk();
    let mut request = mount("tab-1", 0);
    request.mount.as_mut().unwrap().push(MountSeed { r#trait: "Ghost".to_string(), event: LifecycleEvent::Init });
    let run = opened(&kernel, &request);
    let super::request::RequestPlan::Mount { answered, .. } = &run.plan else { panic!("a mount plan") };
    assert!(answered.iter().all(|seed| seed.r#trait != "Ghost"), "{answered:?}");
}

#[test]
fn control_a_mount_plan_answers_its_declared_seed() {
    let kernel = desk();
    let run = opened(&kernel, &mount("tab-1", 0));
    let super::request::RequestPlan::Mount { answered, .. } = &run.plan else { panic!("a mount plan") };
    assert_eq!(answered.iter().map(|seed| seed.r#trait.as_str()).collect::<Vec<_>>(), ["Notes"]);
}
