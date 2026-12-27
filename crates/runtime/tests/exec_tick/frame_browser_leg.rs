// A frame keeps each fired tick's `runTick` leg for browser-stored data (`TickDispatch.browser_leg`), so the host that owns the store receives the write (ui `tick-browser-store`).

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::config::ProgramHalves;
use orbital_core_runtime::effects::response::{EventRequest, LegResidence};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use orbital_core_base::schema::types::OrbitalSchema;
use serde_json::{json, Value};

fn program(effects: Value) -> Value {
    json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Draft", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "saved", "type": "number" }] },
            "auxiliaryEntities": [
                { "name": "Notes", "persistence": "persistent", "collection": "notes", "browser": true, "create_policy": true,
                  "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] }
            ],
            "traits": [{
                "name": "Editor", "linkedEntity": "Draft", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "editing", "isInitial": true }], "transitions": [] },
                "ticks": [{ "name": "autosave", "interval": "frame", "effects": effects }]
            }]
        }]
    })
}

fn kernel(effects: Value) -> EmbeddedKernel {
    let schema: OrbitalSchema = from_json_value(&program(effects)).unwrap();
    let k = EmbeddedKernel::new(schema, "tab-1", crate::support::SCHEDULER).unwrap();
    k.remount(vec!["Editor".to_string()]).unwrap();
    k
}

fn frame_json(k: &EmbeddedKernel) -> Value {
    serde_json::to_value(k.frame(0).unwrap().expect("a tick fired")).unwrap()
}

#[test]
fn a_fired_tick_that_writes_browser_data_surfaces_its_leg_on_the_frame() {
    let frame = frame_json(&kernel(
        json!([["persist", "create", "Notes", { "text": "x" }]]),
    ));
    let legs = frame["browserLegs"].as_array().expect("browserLegs");
    assert_eq!(legs.len(), 1, "{frame}");
    assert_eq!(legs[0]["orbital"], "Main");
    assert_eq!(
        legs[0]["leg"]["runTick"],
        json!({ "trait": "Editor", "tick": "autosave" })
    );
    assert_eq!(legs[0]["leg"]["targetTrait"], "Editor");
    assert_eq!(legs[0]["leg"]["clientId"], "tab-1");
    assert_eq!(legs[0]["leg"]["residence"], "browser", "the leg names where its rows live, as every leg does");
}

fn note() -> Value {
    json!([["persist", "create", "Notes", { "text": "x" }]])
}

/// `Editor` on the page `/`, its tick changed by `gate`.
fn paged(effects: Value, gate: Value) -> OrbitalSchema {
    let mut program = program(effects);
    program["orbitals"][0]["pages"] = json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Editor" }] }]);
    let tick = &mut program["orbitals"][0]["traits"][0]["ticks"][0];
    for (key, value) in gate.as_object().expect("a gate is an object") {
        if key == "at" {
            tick.as_object_mut().unwrap().remove("interval");
        }
        tick[key] = value.clone();
    }
    from_json_value(&program).unwrap()
}

/// A split page's kernel with `/` entered, whether its host stated a store kernel, and what its mount posts there.
fn entered(effects: Value, stated: bool) -> (EmbeddedKernel, Vec<(String, EventRequest)>) {
    let browser = EmbeddedKernel::with_halves(paged(effects, json!({})), "tab-1", None, ProgramHalves::Split, crate::support::SCHEDULER).unwrap();
    if stated {
        browser.state_browser_store();
    }
    let entered = browser.enter(Some("/"), "home", vec!["Editor".to_string()]).unwrap();
    let mounted = browser.dispatch_route_mount(Some("/"), &entered.seeds, None, orbital_core_base::value::Value::Null).unwrap();
    let to_store = mounted.legs.iter().filter(|posted| posted.leg.residence == Some(LegResidence::Browser));
    let to_store = to_store.map(|posted| (posted.orbital.clone(), posted.leg.clone())).collect();
    (browser, to_store)
}

/// The writes `server` asks its host for when the leg `browser` fired for its tick is posted to it.
fn writes(server: &EmbeddedServer, browser: &EmbeddedKernel) -> usize {
    let mut legs = browser.frame(0).unwrap().expect("the tick fired").browser_legs;
    match server.start("Main", legs.pop().expect("its write leaves as a leg").leg).unwrap() {
        ServerProgress::Await { requests, .. } => requests.len(),
        ServerProgress::Done(response) => {
            assert!(response.success, "{response:?}");
            0
        }
        ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
    }
}

fn mounts(server: &EmbeddedServer, orbital: &str, mount: EventRequest) {
    match server.start(orbital, mount).unwrap() {
        ServerProgress::Done(response) => assert!(response.success, "{response:?}"),
        _ => panic!("a mount of no traits runs nothing"),
    }
}

/// [`writes`] of a kernel created as `halves` over the program whose tick has `gate`, once the page's own mount opened the
/// session there: a leg before one is refused (EXEC-DIST-19).
fn written(halves: ProgramHalves, gate: Value) -> usize {
    let (browser, to_store) = entered(note(), true);
    assert_eq!(to_store.len(), 1, "the page mounts once in the store");
    let server = EmbeddedServer::with_halves(paged(note(), gate), halves, orbital_core_runtime::config::HostScheduler::CallingThread, None).unwrap();
    for (orbital, mount) in to_store {
        mounts(&server, &orbital, mount);
    }
    writes(&server, &browser)
}

// EXEC-TICK-3: the kernel that keeps the browser's rows runs the leg of a tick the browser fired; a serving one does not.
#[test]
fn the_store_kernel_writes_the_row_a_browser_ticks_leg_carries_and_a_serving_kernel_writes_none() {
    assert_eq!(written(ProgramHalves::Store, json!({})), 1, "the store is asked to write the note");
    assert_eq!(written(ProgramHalves::Split, json!({})), 0, "control: a serving kernel runs no tick a browser fires, whoever posts it");
}

/// What holds a tick back in a kernel that seeded its instance just now: a wait, a guard on the row, an instant.
fn gates() -> [Value; 3] {
    [
        json!({ "afterEntryMs": 5_000, "appliesTo": ["editing"] }),
        json!({ "guard": ["=", "@entity.saved", 1] }),
        json!({ "at": "2999-01-01T00:00:00Z" }),
    ]
}

// EXEC-TICK-3: the kernel that fired the tick judged it; the store runs its write and judges it by nothing it seeded.
#[test]
fn the_store_kernel_does_not_judge_again_a_tick_the_browser_fired() {
    for gate in gates() {
        assert_eq!(written(ProgramHalves::Store, gate.clone()), 1, "{gate}");
    }
}

// Control: a serving kernel judges every tick posted to it, and runs the one nothing holds back.
#[test]
fn control_a_serving_kernel_judges_a_posted_tick() {
    let written = |gate: Value| {
        let (browser, _) = entered(note(), true);
        let server = EmbeddedServer::with_halves(paged(note(), gate), ProgramHalves::Whole, orbital_core_runtime::config::HostScheduler::CallingThread, None).unwrap();
        mounts(&server, "Main", EventRequest { route: Some("/".to_string()), mount: Some(Vec::new()), client_id: Some("tab-1".to_string()), ..Default::default() });
        writes(&server, &browser)
    };
    assert_eq!(written(json!({})), 1, "nothing holds it back");
    for gate in gates() {
        assert_eq!(written(gate.clone()), 0, "{gate}");
    }
}

// Control: a page that writes no browser-stored row, or whose host stated no store kernel, mounts nothing there.
#[test]
fn control_a_page_with_no_browser_row_or_no_store_kernel_mounts_nothing_in_one() {
    assert!(entered(json!([["set", "@entity.saved", 1]]), true).1.is_empty(), "no browser row");
    assert!(entered(note(), false).1.is_empty(), "no store kernel");
}

/// A frame of a browser whose `Keyed`, addressed by key, ticks in `busy`; `go` moves the instance its events step there.
fn keyed_frame_fires(go: bool) -> bool {
    let schema = json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Slot", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
        "traits": [{
            "name": "Keyed", "linkedEntity": "Slot", "dispatch": "client",
            "listens": [{ "event": "SEND", "triggers": "SEND", "source": { "kind": "orbital", "orbital": "Main", "trait": "Keyed" }, "key": "@payload.key" }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
                "transitions": [{ "from": "idle", "to": "busy", "event": "GO" }, { "from": "idle", "to": "idle", "event": "SEND" }] },
            "ticks": [{ "name": "beat", "interval": "frame", "appliesTo": ["busy"], "effects": [["set", "@entity.n", 1]] }]
        }]
    }] });
    let browser = EmbeddedKernel::new(from_json_value(&schema).unwrap(), "tab-1", crate::support::SCHEDULER).unwrap();
    browser.remount(vec!["Keyed".to_string()]).unwrap();
    if go {
        browser.dispatch("Keyed", None, "GO", orbital_core_base::value::Value::Null).unwrap();
    }
    browser.frame(0).unwrap().is_some()
}

// EXEC-TICK-1: a browser's frame steps one instance of a keyed trait, and that instance's state says whether it is due.
#[test]
fn a_browsers_frame_ticks_the_instance_of_a_keyed_trait_it_steps() {
    assert!(keyed_frame_fires(true));
    assert!(!keyed_frame_fires(false), "control: out of its state it is not due");
}

/// The server legs of the frame that fires what `Waker` armed for `target`, whose `WORK` runs `work`, and the state
/// `target` then stands in here. `Host` has no `dispatch: client`, so the server steps it.
fn armed_frame(target: &str, work: Value) -> (Vec<String>, String) {
    let machine = |transitions: Value| json!({ "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }], "transitions": transitions });
    let work_arm = json!({ "from": "idle", "to": "done", "event": "WORK", "effects": work });
    let arm = json!({ "from": "idle", "to": "idle", "event": "ARM", "effects": [["clock/submit",
        [{ "arm": { "key": "nudge", "at": 1, "trait": target, "event": "WORK" } }], { "emit": { "success": "ARMED", "failure": "REFUSED" } }]] });
    let answered = [json!({ "from": "idle", "to": "idle", "event": "ARMED" }), json!({ "from": "idle", "to": "idle", "event": "REFUSED" })];
    let schema = json!({ "name": "App", "typeContractVersion": 1,
        "osGrants": { "clock": [{ "target": "deadline", "kinds": ["arm"] }] },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Draft", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "saved", "type": "number" }] },
            "auxiliaryEntities": [{ "name": "Log", "persistence": "persistent", "collection": "log", "create_policy": true,
                "fields": [{ "name": "id", "type": "string" }] }],
            "traits": [
                { "name": "Waker", "linkedEntity": "Draft", "dispatch": "client", "stateMachine": machine(json!([arm, answered[0], answered[1], work_arm])) },
                { "name": "Host", "linkedEntity": "Draft", "stateMachine": machine(json!([work_arm])) }
            ]
        }]
    });
    let browser = EmbeddedKernel::new(from_json_value(&schema).unwrap(), "tab-1", crate::support::SCHEDULER).unwrap();
    browser.remount(vec!["Waker".to_string(), "Host".to_string()]).unwrap();
    browser.dispatch("Waker", None, "ARM", orbital_core_base::value::Value::Null).unwrap();
    let frame = frame_json(&browser);
    let legs = frame["dispatches"].as_array().expect("dispatches").iter()
        .flat_map(|dispatch| dispatch["serverLegs"].as_array().expect("serverLegs"))
        .map(|routed| routed["leg"]["event"].as_str().expect("event").to_string())
        .collect();
    (legs, browser.get_state(target, None))
}

fn logs() -> Value {
    json!([["persist", "create", "Log", {}]])
}

// EXEC-TICK-3: a due armed event is the browser's own dispatch of it, so its server work leaves as a leg.
#[test]
fn an_armed_events_server_work_leaves_the_browsers_frame_as_a_leg() {
    assert_eq!(armed_frame("Waker", logs()), (vec!["WORK".to_string()], "done".to_string()));
}

#[test]
fn an_armed_event_of_a_trait_the_server_runs_is_posted_and_not_stepped_in_the_browser() {
    assert_eq!(armed_frame("Host", logs()), (vec!["WORK".to_string()], "idle".to_string()));
}

#[test]
fn control_an_armed_event_with_no_server_work_posts_no_leg() {
    assert_eq!(armed_frame("Waker", json!([["set", "@entity.saved", 1]])), (Vec::new(), "done".to_string()));
}

#[test]
fn control_a_tick_with_only_frame_writes_has_no_leg() {
    let frame = frame_json(&kernel(json!([["set", "@entity.saved", 1]])));
    assert_eq!(frame["browserLegs"], json!([]));
}
