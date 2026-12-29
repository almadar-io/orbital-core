use super::*;
use super::request::{Opened, RequestCaller};
use crate::effects::response::LifecycleEvent;
use crate::effects::MountSeed;
use crate::entity_source::InMemoryEntityCache;
use orbital_core_base::json_value::from_json_value;

fn desk() -> Arc<RuntimeKernel> {
    desk_mounting(serde_json::json!([]))
}

/// The desk whose `INIT` runs `init`.
fn desk_mounting(init: serde_json::Value) -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Notes", "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "ADD", "name": "Add" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": init }, { "from": "idle", "to": "idle", "event": "ADD" }]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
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

/// Whether an outside input to the public `Bell` that carries a mount seed of `Vault`, whose page only a signed-in viewer
/// may open, ran and recorded the mount.
fn input_carrying_a_vault_seed(signed_in: bool) -> (bool, bool) {
    let on = |events: serde_json::Value, event: &str| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events,
        "transitions": [{ "from": "idle", "to": "idle", "event": event }] });
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Bell", "linkedEntity": "Note", "stateMachine": on(serde_json::json!([{ "key": "RING", "input": true }]), "RING") },
                { "name": "Vault", "linkedEntity": "Note", "stateMachine": on(serde_json::json!([{ "key": "INIT" }]), "INIT") }],
            "pages": [
                { "name": "Home", "path": "/", "access": "public", "traits": [{ "ref": "Bell" }] },
                { "name": "Vaults", "path": "/vault", "access": "authenticated", "traits": [{ "ref": "Vault" }] }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    if signed_in {
        kernel.host_turn(Some("tab-1")).bind_test_identity(from_json_value(&serde_json::json!({ "id": "ana" })).unwrap());
    }
    let request = EventRequest {
        event: "RING".to_string(),
        target_trait: Some("Bell".to_string()),
        client_id: Some("tab-1".to_string()),
        mount: Some(vec![MountSeed { r#trait: "Vault".to_string(), event: LifecycleEvent::Init }]),
        ..Default::default()
    };
    let opened = kernel.program_turn().open_request("Desk", &request, RequestCaller { wire: true, input: true, client: Some(true) });
    (matches!(opened, Ok(Opened::Run(_))), kernel.trait_mounted("Vault"))
}

#[test]
fn an_outside_input_cannot_mount_a_trait_its_viewer_may_not_open() {
    assert_eq!(input_carrying_a_vault_seed(false), (false, false));
}

#[test]
fn control_a_signed_in_viewers_input_mounts_the_trait_it_names() {
    assert_eq!(input_carrying_a_vault_seed(true), (true, true));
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

/// A loader: `GO` leaves `idle` for `loading`, `DONE` loads it, each writing where it went.
fn loader() -> Arc<RuntimeKernel> {
    let arm = |from: &str, to: &str, event: &str| serde_json::json!({ "from": from, "to": to, "event": event, "effects": [["set", "@entity.seen", to]] });
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
            "traits": [{ "name": "Notes", "linkedEntity": "Note", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "loading" }, { "name": "loaded" }],
                "events": [{ "key": "GO", "name": "Go" }, { "key": "DONE", "name": "Done" }],
                "transitions": [arm("idle", "loading", "GO"), arm("loading", "loaded", "DONE")]
            } }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    kernel
}

fn frames_said(response: &EventResponse) -> String {
    serde_json::to_string(&response.frames).unwrap()
}

#[test]
fn a_seal_made_after_a_later_step_states_what_the_record_holds_now() {
    let kernel = loader();
    let turn = kernel.host_turn(Some("tab-1"));
    turn.declare_frames_protocol(2);
    let go = turn.dispatch("Notes", None, "GO", Value::Null).unwrap();
    let done = turn.dispatch("Notes", None, "DONE", Value::Null).unwrap();
    let later = turn.response_for(&done, "Notes", "DONE");
    let earlier = turn.response_for(&go, "Notes", "GO");
    assert!(frames_said(&later).contains("loaded"), "{later:?}");
    assert!(!frames_said(&earlier).contains("loading"), "the older step's seal put its state or field back: {earlier:?}");
    assert_eq!(earlier.states.get("Notes").map(String::as_str), Some("loaded"), "{earlier:?}");
}

#[test]
fn control_seals_made_in_step_order_state_each_steps_own_state() {
    let kernel = loader();
    let turn = kernel.host_turn(Some("tab-1"));
    turn.declare_frames_protocol(2);
    let go = turn.dispatch("Notes", None, "GO", Value::Null).unwrap();
    let first = turn.response_for(&go, "Notes", "GO");
    let done = turn.dispatch("Notes", None, "DONE", Value::Null).unwrap();
    let second = turn.response_for(&done, "Notes", "DONE");
    assert!(frames_said(&first).contains("loading"), "{first:?}");
    assert_eq!(first.states.get("Notes").map(String::as_str), Some("loading"), "{first:?}");
    assert!(frames_said(&second).contains("loaded"), "{second:?}");
    assert_eq!(second.states.get("Notes").map(String::as_str), Some("loaded"), "{second:?}");
}

fn unnamed_add() -> EventRequest {
    EventRequest { event: "ADD".to_string(), target_trait: Some("Notes".to_string()), ..Default::default() }
}

#[test]
fn q1_an_unnamed_request_from_outside_runs_in_a_scratch_session() {
    let kernel = desk();
    let run = opened(&kernel, &unnamed_add());
    assert!(run.runs_in().is_some(), "an unnamed outside request ran in the program session");
    assert_eq!(run.session(), None);
}

#[test]
fn control_q1_a_program_steps_own_dispatch_runs_in_the_program_session() {
    let kernel = desk();
    let turn = kernel.program_turn();
    let _step = turn.enter_program_step(true);
    let Ok(Opened::Run(run)) = turn.open_request("Desk", &unnamed_add(), caller()) else { panic!("the request opens a run") };
    assert_eq!(run.runs_in(), None);
}

#[test]
fn a_viewer_steps_own_post_keeps_its_viewer() {
    let kernel = desk();
    let asked = kernel.program_turn();
    let _asker = asked.enter_asker(Some(Arc::from("alice")));
    for turn in [&asked, &kernel.host_turn(Some("s1"))] {
        let Ok(Opened::Run(run)) = turn.open_request("Desk", &unnamed_add(), caller()) else { panic!("the request opens a run") };
        assert_eq!(run.runs_in(), None, "a viewer step's post was moved to a visitor's session");
    }
}

#[test]
fn control_a_viewer_steps_own_post_gains_no_program_authority() {
    let kernel = desk();
    let turn = kernel.program_turn();
    let _asker = turn.enter_asker(Some(Arc::from("alice")));
    let Ok(Opened::Run(_run)) = turn.open_request("Desk", &unnamed_add(), caller()) else { panic!("the request opens a run") };
    assert!(!turn.program_step());
    assert_eq!(turn.asking_session().as_deref(), Some("alice"));
}

/// Whether a `boot` trait's `server` create lands when its event is posted as a step's own `program/dispatch` posts
/// it: in the asking step's context.
fn posted_claim_creates(session: Option<&str>, program_step: bool) -> bool {
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Jobs",
            "entity": { "name": "Invite", "persistence": "persistent", "collection": "invites",
                "access_waivers": { "create_server": "created after the server checks it" }, "read_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Claimer", "linkedEntity": "Invite",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "CLAIMED", "effects": [["persist", "create", "Invite", { "id": "i-posted" }]] }] }
            }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Claimer" }] }]
        }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    let asking = kernel.host_turn(session);
    let _step = asking.enter_program_step(program_step);
    let asker = crate::resumable::Asker::new(session.map(Arc::from)).in_context(asking.thread_context());
    let start = super::viewer_dispatch::event_start("Claimer".to_string(), None, "CLAIMED".to_string(), Value::Null, None, None, None);
    let dispatch = super::viewer_dispatch::ViewerDispatch::new(session.map(str::to_string), None, start);
    let reply = kernel.asked_turn(&asker).post_dispatch(dispatch, super::viewer_dispatch::PostTo::Viewer);
    reply.wait().expect("the posted dispatch is answered");
    cache.find("Invite", "i-posted").unwrap().is_some()
}

#[test]
fn r3_a_program_steps_own_dispatch_is_a_program_step() {
    assert!(posted_claim_creates(None, true));
}

#[test]
fn control_r3_a_viewers_dispatch_into_the_same_trait_is_not() {
    assert!(!posted_claim_creates(Some("s1"), false));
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
fn two_requests_are_two_operations() {
    let kernel = desk();
    let _reader = kernel.hop_feed().subscribe(core::num::NonZeroUsize::new(4).unwrap(), Box::new(|| {}));
    let (first, second) = (opened(&kernel, &unnamed_add()).op(), opened(&kernel, &unnamed_add()).op());
    assert!(first.is_some() && first != second, "{first:?} {second:?}");
}

#[test]
fn the_turn_that_runs_an_opened_request_steps_and_posts_in_its_operation() {
    let kernel = desk();
    let _reader = kernel.hop_feed().subscribe(core::num::NonZeroUsize::new(4).unwrap(), Box::new(|| {}));
    let run = opened(&kernel, &unnamed_add());
    let op = run.op().expect("a request opened while hops are read begins an operation");
    let turn = kernel.host_turn(run.runs_in());
    let _op = turn.enter_op(op);
    assert_eq!(turn.thread_op(), Some(op));
    assert_eq!(turn.thread_context().viewer_entry(false).op(), Some(op));
}

#[test]
fn a_request_opened_while_nobody_reads_hops_begins_no_operation() {
    let kernel = desk();
    assert_eq!(opened(&kernel, &unnamed_add()).op(), None);
}

/// An answerer installed for a turn's run is keyed by its scratch, so entering an operation must keep it.
#[test]
fn enter_op_keeps_the_turns_scratch_and_its_installed_answerer() {
    let kernel = desk();
    let turn = kernel.program_turn();
    let scratch = turn.scratch();
    let _now = kernel.answer_kernel_now_in(Arc::clone(&scratch));
    let _op = turn.enter_op(kernel.mint_op());
    assert!(Arc::ptr_eq(&scratch, &turn.scratch()));
}

#[test]
fn a_request_opened_inside_an_operation_keeps_it() {
    let kernel = desk();
    let op = kernel.mint_op();
    let turn = kernel.program_turn();
    let _op = turn.enter_op(op);
    let Ok(Opened::Run(run)) = turn.open_request("Desk", &unnamed_add(), caller()) else { panic!("the request opens a run") };
    assert_eq!(run.op(), Some(op));
}

#[test]
fn only_an_outside_callers_request_records_the_traits_it_addressed() {
    let kernel = desk_mounting(serde_json::json!([["render-ui", "main", { "type": "button", "label": "Add", "action": "ADD" }]]));
    let _mounted = kernel.program_turn().open_request("Desk", &mount("tab-1", 0), caller()).ok();
    let posted = |client| {
        let Ok(Opened::Run(run)) = kernel.program_turn().open_request("Desk", &add("tab-1"), RequestCaller { client, ..caller() }) else { panic!("the request opens a run") };
        run.posted_to().map(|traits| traits.to_vec())
    };
    assert_eq!(posted(Some(true)), add("tab-1").target_trait.map(|name| vec![name]));
    assert_eq!(posted(None), None, "control: the program's own door records nothing");
}

/// What the program's own door records when it posts `event` to a trait that takes `MARK` as an inbound hook.
fn hooked_posted_to(event: &str) -> Option<Vec<String>> {
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "inbound": ["mark"], "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Hook", "linkedEntity": "Note", "emits": [{ "event": "MARKED" }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "MARK", "name": "MARK", "inbound": { "name": "mark", "answers": "MARKED" } }, { "key": "ADD", "name": "Add" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "MARK" }, { "from": "idle", "to": "idle", "event": "ADD" }]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    let request = EventRequest { event: event.to_string(), target_trait: Some("Hook".to_string()), ..Default::default() };
    opened(&kernel, &request).posted_to().map(|traits| traits.to_vec())
}

#[test]
fn an_inbound_hook_event_records_its_trait_as_an_outside_callers() {
    assert_eq!(hooked_posted_to("MARK"), Some(vec!["Hook".to_string()]));
}

#[test]
fn control_another_event_of_a_hook_trait_stays_the_programs() {
    assert_eq!(hooked_posted_to("ADD"), None);
}

/// `Hook` takes `MARK` as an inbound hook; `Writer` of the same program handles `MARK` and does not.
fn hooked_program() -> (OrbitalSchema, Arc<RuntimeKernel>) {
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "inbound": ["mark"], "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Writer", "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "MARK", "name": "MARK" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "MARK" }]
                }
            }, {
                "name": "Hook", "linkedEntity": "Note", "emits": [{ "event": "MARKED" }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "MARK", "name": "MARK", "inbound": { "name": "mark", "answers": "MARKED" } }, { "key": "ADD", "name": "Add" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "MARK" }, { "from": "idle", "to": "idle", "event": "ADD" }]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema.clone()).unwrap();
    (schema, kernel)
}

#[test]
fn the_published_hook_table_answers_as_the_declarations_do() {
    let (schema, kernel) = hooked_program();
    for (named, taken) in [(Some("Hook"), Some("Hook")), (Some("Writer"), None), (None, Some("Hook"))] {
        let answered = kernel.inbound_only_trait("Desk", named, "MARK");
        assert_eq!(answered.as_deref(), taken, "{named:?}");
        assert_eq!(answered, orbital_core_base::inbound::inbound_only_trait(&schema, "Desk", named, "MARK"), "{named:?}");
    }
    assert_eq!(kernel.inbound_only_trait("Desk", Some("Hook"), "ADD"), None);
    assert_eq!(kernel.inbound_only_trait("Other", Some("Hook"), "MARK"), None);
}

/// What a request the program makes inside an outside request addressed to `Outer` records when it posts `event` to `Hook`.
fn posted_within_an_outside_request(event: &str) -> Option<Vec<String>> {
    let (_, kernel) = hooked_program();
    let request = EventRequest { event: event.to_string(), target_trait: Some("Hook".to_string()), ..Default::default() };
    let turn = kernel.program_turn().posted_to(Some(["Outer".to_string()].into()));
    let Ok(Opened::Run(run)) = turn.open_request("Desk", &request, caller()) else { panic!("the request opens a run") };
    run.posted_to().map(|traits| traits.to_vec())
}

#[test]
fn an_inbound_mark_keeps_the_outer_requests_mark() {
    assert_eq!(posted_within_an_outside_request("MARK"), Some(vec!["Hook".to_string(), "Outer".to_string()]));
}

#[test]
fn control_an_unmarked_inner_request_records_nothing_over_the_outer() {
    assert_eq!(posted_within_an_outside_request("ADD"), None);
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
