// The tick clock runs the ticks of the MOUNTED traits only (twin of `useClientTicks` over the page's `traitBindings`); one with no mount yet runs none (EXEC-TICK-6).

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::embed::EmbeddedKernel;
use orbital_core_runtime::{Calendar, TickClock};
use orbital_core_base::schema::types::OrbitalSchema;
use serde_json::json;

fn kernel() -> EmbeddedKernel {
    let tick = |trait_name: &str| {
        json!({
            "name": trait_name, "linkedEntity": "E", "dispatch": "client",
            "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
            "ticks": [{ "name": "beat", "interval": "frame", "effects": [["set", "@entity.n", 1]] }]
        })
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [tick("A"), tick("B")]
        }]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap()
}

fn fired(k: &EmbeddedKernel, now_ms: u64) -> Vec<String> {
    k.frame(now_ms)
        .unwrap()
        .map(|f| f.fired.into_values().flatten().map(|t| t.trait_name).collect())
        .unwrap_or_default()
}

#[test]
fn a_remount_scopes_the_clock_to_the_mounted_traits() {
    let k = kernel();
    k.remount(vec!["A".to_string()]).unwrap();
    assert_eq!(fired(&k, 0), ["A"]);
}

#[test]
fn mount_adds_to_the_mounted_traits_and_unmount_removes() {
    let k = kernel();
    k.remount(vec!["A".to_string()]).unwrap();
    k.mount(vec!["B".to_string()]).unwrap();
    assert_eq!(fired(&k, 0), ["A", "B"]);
    k.unmount(vec!["A".to_string()]).unwrap();
    assert_eq!(fired(&k, 16), ["B"]);
}

// G-CROSS-1294: a browser runs no page's ticks before a page is mounted (EXEC-TICK-6).
#[test]
fn a_kernel_with_no_mount_yet_ticks_nothing_and_asks_for_no_wake() {
    let k = kernel();
    assert_eq!(k.next_wake_in_ms(0), None);
    assert_eq!(fired(&k, 0), Vec::<String>::new());
    k.mount(vec!["B".to_string()]).unwrap();
    assert_eq!(k.next_wake_in_ms(16), Some(0), "control: a mounted trait's frame tick asks for a pass");
    assert_eq!(fired(&k, 16), ["B"]);
}

#[test]
fn edge_an_empty_mount_ticks_nothing() {
    let k = kernel();
    k.remount(Vec::new()).unwrap();
    assert_eq!(fired(&k, 0), Vec::<String>::new());
}

/// `First` and `Second` each go `idle` to `running` on `GO` and back on `STOP`, with `interval` ticks: `First`'s `beat` runs
/// in `running` only and emits `HALT`, which stops `Second`; `Second`'s `beat` runs in `states`.
fn gated(interval: serde_json::Value, states: serde_json::Value) -> EmbeddedKernel {
    let machine = |stops: &str| {
        json!({
            "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }],
            "events": [{ "key": "GO", "name": "GO" }, { "key": "STOP", "name": "STOP" }, { "key": "HALT", "name": "HALT" }],
            "transitions": [{ "from": "idle", "to": "running", "event": "GO" }, { "from": "running", "to": "idle", "event": stops }]
        })
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [
                { "name": "First", "linkedEntity": "E", "dispatch": "client", "stateMachine": machine("STOP"),
                  "emits": [{ "event": "HALT" }],
                  "ticks": [{ "name": "beat", "interval": interval.clone(), "appliesTo": ["running"], "effects": [["emit", "HALT", {}]] }] },
                { "name": "Second", "linkedEntity": "E", "dispatch": "client", "stateMachine": machine("HALT"),
                  "listens": [{ "event": "HALT", "source": { "kind": "trait", "trait": "First" }, "triggers": "HALT" }],
                  "ticks": [{ "name": "beat", "interval": interval, "appliesTo": states, "effects": [["set", "@entity.n", 1]] }] }
            ]
        }]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap()
}

fn go(k: &EmbeddedKernel, trait_name: &str) {
    k.dispatch(trait_name, None, "GO", orbital_core_base::value::Value::Null).unwrap();
}

// EXEC-TICK-1: whether a tick is due reads the state its trait is in, one rule for the wake and for the pass.
#[test]
fn a_tick_of_a_state_its_trait_is_not_in_asks_for_no_wake_and_fires_nothing() {
    for interval in [json!("frame"), json!(16)] {
        let k = mounted(gated(interval.clone(), json!(["running"])), &["Second"]);
        assert_eq!(fired(&k, 0), Vec::<String>::new(), "{interval}");
        assert_eq!(k.next_wake_in_ms(0), None, "{interval}");
        assert_eq!(fired(&k, 160), Vec::<String>::new(), "{interval}");
        assert_eq!(k.next_wake_in_ms(160), None, "{interval}");
    }
}

#[test]
fn entering_a_state_a_tick_runs_in_names_its_wake_and_leaving_it_ends_that() {
    let k = mounted(gated(json!("frame"), json!(["running"])), &["Second"]);
    assert_eq!(k.next_wake_in_ms(0), None);
    go(&k, "Second");
    assert_eq!(k.next_wake_in_ms(8), Some(0));
    assert_eq!(fired(&k, 8), ["Second"]);
    k.dispatch("Second", None, "HALT", orbital_core_base::value::Value::Null).unwrap();
    assert_eq!(k.next_wake_in_ms(16), None);
    assert_eq!(fired(&k, 16), Vec::<String>::new());
}

// The instants of the span outside its states are dropped, and the next one of its grid is named.
#[test]
fn a_tick_back_in_its_state_fires_at_the_next_instant_of_its_grid_without_a_burst() {
    let k = mounted(gated(json!(100), json!(["running"])), &["Second"]);
    assert_eq!(fired(&k, 0), Vec::<String>::new());
    assert_eq!(k.next_wake_in_ms(0), None);
    go(&k, "Second");
    assert_eq!(k.next_wake_in_ms(1_030), Some(70));
    assert_eq!(fired(&k, 1_099), Vec::<String>::new());
    assert_eq!(fired(&k, 1_100), ["Second"]);
}

#[test]
fn control_a_tick_of_the_state_its_trait_is_in_asks_for_its_wake() {
    for states in [json!(["idle"]), json!([])] {
        let k = mounted(gated(json!(100), states.clone()), &["Second"]);
        assert_eq!(fired(&k, 0), Vec::<String>::new());
        assert_eq!(k.next_wake_in_ms(30), Some(70), "{states}");
        assert_eq!(fired(&k, 100), ["Second"], "{states}");
    }
}

// A due tick is judged again when it runs: one an earlier tick of the frame took out of its state changes nothing.
#[test]
fn a_tick_an_earlier_one_of_the_frame_took_out_of_its_state_writes_nothing() {
    let stopped = mounted(gated(json!("frame"), json!(["running"])), &["First", "Second"]);
    go(&stopped, "First");
    go(&stopped, "Second");
    assert_eq!(fired(&stopped, 16), ["First"], "First's HALT stopped Second before its tick ran");
    assert_eq!(stopped.get_state("Second", None), "idle");
    let alone = mounted(gated(json!("frame"), json!(["running"])), &["First", "Second"]);
    go(&alone, "Second");
    assert_eq!(fired(&alone, 16), ["Second"], "control: nothing stopped it");
}

/// `k` with `traits` as its page's mount.
fn mounted(k: EmbeddedKernel, traits: &[&str]) -> EmbeddedKernel {
    k.remount(traits.iter().map(|t| t.to_string()).collect()).unwrap();
    k
}

fn paged() -> EmbeddedKernel {
    let with = |name: &str, event: &str| {
        json!({
            "name": name, "linkedEntity": "E", "dispatch": "client",
            "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                "transitions": [{ "from": "on", "to": "on", "event": event, "effects": [] }] }
        })
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [with("A", "INIT"), with("B", "INIT"), with("C", "GO")],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "A" }, { "ref": "B" }, { "ref": "C" }] }]
        }]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap()
}

fn seeded(entered: &orbital_core_runtime::embed::wire::Entered) -> Vec<&str> {
    entered.seeds.iter().map(|s| s.r#trait.as_str()).collect()
}

fn released(left: &[orbital_core_runtime::embed::wire::Left]) -> Vec<&str> {
    left.iter().flat_map(|l| l.traits.iter().map(String::as_str)).collect()
}

fn two_orbitals() -> EmbeddedKernel {
    let with = |name: &str| {
        json!({
            "name": name, "linkedEntity": "E", "dispatch": "client",
            "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                "transitions": [{ "from": "on", "to": "on", "event": "INIT", "effects": [] }] }
        })
    };
    let entity = |name: &str| json!({ "name": name, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] });
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "Main", "entity": entity("E"), "traits": [with("A"), with("B")],
              "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "A" }, { "ref": "B" }] }] },
            { "name": "Side", "entity": entity("E"), "traits": [with("D")], "pages": [] }
        ]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap()
}

#[test]
fn leaving_a_page_releases_each_orbitals_traits_in_one_leg() {
    let k = two_orbitals();
    k.enter(Some("/"), "page", vec!["A".into(), "B".into(), "D".into()]).unwrap();
    let left = k.leave();
    let legs: Vec<(&str, Vec<&str>)> = left.iter().map(|l| (l.orbital.as_str(), l.traits.iter().map(String::as_str).collect())).collect();
    assert_eq!(legs, [("Main", vec!["A", "B"]), ("Side", vec!["D"])]);
    for l in &left {
        assert_eq!(l.leg.event, "$UNMOUNT");
        assert_eq!(l.leg.unmount.as_ref(), Some(&l.traits));
        assert_eq!(l.leg.target_trait, None);
        assert_eq!(l.leg.client_id.as_deref(), Some("c"));
    }
}

#[test]
fn entering_answers_the_seeds_of_the_traits_not_entered_yet() {
    let k = paged();
    let first = k.enter(Some("/"), "page", vec!["A".into(), "B".into()]).unwrap();
    assert_eq!(seeded(&first), ["A", "B"]);
    assert!(first.left.is_empty());
    let again = k.enter(Some("/"), "page", vec!["A".into(), "B".into()]).unwrap();
    assert!(again.seeds.is_empty(), "a trait entered once is not seeded again");
}

#[test]
fn entering_a_larger_set_seeds_only_the_new_traits_and_a_trait_with_no_lifecycle_arm_has_no_seed() {
    let k = paged();
    k.enter(Some("/"), "page", vec!["A".into()]).unwrap();
    let more = k.enter(Some("/"), "page", vec!["A".into(), "B".into(), "C".into()]).unwrap();
    assert_eq!(seeded(&more), ["B"]);
}

#[test]
fn entering_a_smaller_set_answers_the_unmount_legs_of_the_traits_that_left() {
    let k = paged();
    k.enter(Some("/"), "page", vec!["A".into(), "B".into()]).unwrap();
    let next = k.enter(Some("/"), "page", vec!["B".into()]).unwrap();
    assert_eq!(released(&next.left), ["A"]);
    assert_eq!(next.left[0].orbital, "Main");
    assert_eq!(next.left[0].leg.event, "$UNMOUNT");
    assert_eq!(next.left[0].leg.unmount.as_deref(), Some(&["A".to_string()][..]));
    assert_eq!(next.left[0].leg.target_trait, None);
    assert_eq!(next.left.len(), 1, "control: one trait leaving is one leg");
    assert_eq!(next.left[0].leg.client_id.as_deref(), Some("c"));
}

#[test]
fn a_remount_releases_the_entered_traits_it_does_not_hold_and_enters_the_rest_again() {
    let k = paged();
    k.enter(Some("/"), "page", vec!["A".into(), "B".into()]).unwrap();
    let left = k.remount(vec!["B".into()]).unwrap();
    assert_eq!(released(&left), ["A"]);
    let again = k.enter(Some("/"), "page", vec!["B".into()]).unwrap();
    assert_eq!(seeded(&again), ["B"], "a new mount seeds its traits afresh");
}

#[test]
fn unmount_and_leave_release_only_what_was_entered() {
    let k = paged();
    k.enter(Some("/"), "page", vec!["A".into(), "B".into()]).unwrap();
    assert!(k.unmount(vec!["C".into()]).unwrap().is_empty(), "control: a trait never entered has no leg");
    assert_eq!(released(&k.unmount(vec!["A".into()]).unwrap()), ["A"]);
    assert_eq!(released(&k.leave()), ["B"]);
    assert!(k.leave().is_empty());
}

#[test]
fn entering_an_unknown_trait_is_refused() {
    assert!(paged().enter(Some("/"), "page", vec!["Nope".into()]).is_err());
}

#[test]
fn another_mount_key_is_a_new_mount_that_enters_every_trait_afresh_and_releases_the_old_pages_traits() {
    let k = paged();
    k.enter(Some("/"), "home", vec!["A".into(), "B".into()]).unwrap();
    let next = k.enter(Some("/"), "other", vec!["B".into()]).unwrap();
    assert_eq!(seeded(&next), ["B"], "B enters again under the new key");
    assert_eq!(released(&next.left), ["A"]);
    let same = k.enter(Some("/"), "other", vec!["B".into()]).unwrap();
    assert!(same.seeds.is_empty() && same.left.is_empty(), "control: the same key is the same mount");
}

#[test]
fn a_page_with_no_route_enters_its_traits_and_seeds_none() {
    let k = paged();
    let entered = k.enter(None, "page", vec!["A".into()]).unwrap();
    assert!(entered.seeds.is_empty());
    assert!(k.enter(None, "page", vec!["A".into()]).unwrap().left.is_empty());
    assert_eq!(released(&k.leave()), ["A"], "the trait entered, so it leaves");
}

#[test]
fn a_same_key_enter_right_after_leave_resumes_the_mount_without_seeding_it_again() {
    let k = paged();
    let first = k.enter(Some("/"), "page", vec!["A".into(), "B".into()]).unwrap();
    assert_eq!(seeded(&first), ["A", "B"]);
    k.leave();
    let resumed = k.enter(Some("/"), "page", vec!["A".into(), "B".into()]).unwrap();
    assert!(resumed.seeds.is_empty(), "one mount runs each lifecycle event once, whatever strict mode does to its effects");
    assert!(resumed.left.is_empty());
    assert_eq!(released(&k.leave()), ["A", "B"], "the resumed traits are entered again, so they leave again");
}

#[test]
fn a_resumed_mount_seeds_only_a_trait_it_had_not_entered() {
    let k = paged();
    k.enter(Some("/"), "page", vec!["A".into()]).unwrap();
    k.leave();
    let resumed = k.enter(Some("/"), "page", vec!["A".into(), "B".into()]).unwrap();
    assert_eq!(seeded(&resumed), ["B"]);
}

#[test]
fn control_another_key_after_leave_is_a_new_mount_and_so_is_the_old_key_after_another_page() {
    let k = paged();
    k.enter(Some("/"), "home", vec!["A".into(), "B".into()]).unwrap();
    k.leave();
    let other = k.enter(Some("/"), "away", vec!["A".into(), "B".into()]).unwrap();
    assert_eq!(seeded(&other), ["A", "B"]);
    k.leave();
    let back = k.enter(Some("/"), "home", vec!["A".into(), "B".into()]).unwrap();
    assert_eq!(seeded(&back), ["A", "B"], "revisiting a page seeds it again");
}

// EXEC-TICK-3: a `[background]` tick runs where its trait's rows live: the server's for a trait the server runs, so the
// browser clock never fires it there, and the browser's for a `[client]` trait, which has no other host. Every other
// tick of a mounted trait fires in the browser, a server-awaited trait's included (G-CROSS-979).
fn placed() -> EmbeddedKernel {
    let tick = |trait_name: &str, dispatch: Option<&str>, background: bool| {
        let mut def = json!({
            "name": trait_name, "linkedEntity": "E",
            "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
            "ticks": [{ "name": "beat", "interval": "frame", "runsInBackground": background, "effects": [["set", "@entity.n", 1]] }]
        });
        if let Some(dispatch) = dispatch {
            def["dispatch"] = json!(dispatch);
        }
        def
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [tick("Awaited", None, false), tick("Server", Some("server"), false), tick("Background", Some("client"), true), tick("Browser", Some("client"), false), tick("ServerBackground", Some("server"), true), tick("AwaitedBackground", None, true)]
        }]
    }))
    .unwrap();
    mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["Awaited", "Server", "Background", "Browser", "ServerBackground", "AwaitedBackground"])
}

#[test]
fn the_browser_clock_never_fires_a_background_tick_of_a_trait_the_server_runs() {
    let fired = fired(&placed(), 0);
    assert!(!fired.iter().any(|t| t == "ServerBackground" || t == "AwaitedBackground"), "{fired:?}");
}

#[test]
fn a_client_traits_background_tick_fires_in_the_browser_its_only_host() {
    let fired = fired(&placed(), 0);
    assert!(fired.iter().any(|t| t == "Background"), "{fired:?}");
}

#[test]
fn control_the_browser_clock_fires_every_other_mounted_tick_whatever_the_dispatch_mode() {
    assert_eq!(fired(&placed(), 0), ["Awaited", "Server", "Background", "Browser"]);
}

// A deadline tick (EXEC-TICK-9) of a `[client]` trait is armed and stepped in the browser, so its `[background]` tick
// fires there; the same tick on a trait the server runs stays the host's.
fn deadline(dispatch: &str) -> EmbeddedKernel {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }, { "name": "n", "type": "number", "default": 0 }
            ] },
            "traits": [{
                "name": "Delay", "linkedEntity": "E", "dispatch": dispatch,
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }],
                    "transitions": [{ "from": "idle", "to": "waiting", "event": "START", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 0, "ms"]]] }]
                },
                "ticks": [{ "name": "due", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["waiting"],
                            "effects": [["set", "@entity.n", 1], ["set", "@entity.dueAt", null]] }]
            }]
        }]
    }))
    .unwrap();
    let k = mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["Delay"]);
    k.dispatch("Delay", None, "START", orbital_core_base::value::Value::Null).unwrap();
    k
}

#[test]
fn a_client_traits_background_deadline_fires_in_the_browser() {
    assert_eq!(fired(&deadline("client"), 0), ["Delay"]);
}

#[test]
fn control_a_server_traits_background_deadline_never_fires_in_the_browser() {
    assert!(fired(&deadline("server"), 0).is_empty());
}

// EXEC-TICK-9 on a browser: a page whose only tick is a deadline tick (std-delay) still has a tick its host must drive.
fn deadline_only() -> EmbeddedKernel {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }, { "name": "n", "type": "number", "default": 0 }
            ] },
            "traits": [{
                "name": "W", "linkedEntity": "E", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                    "transitions": [{ "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 0, "ms"]]] }]
                },
                "ticks": [{ "name": "due", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.n", 1]] }]
            }]
        }]
    }))
    .unwrap();
    mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["W"])
}

#[test]
fn a_client_whose_only_tick_is_a_deadline_tick_has_a_tick_for_its_host_to_drive() {
    assert_eq!(deadline_only().tick_count(), 1);
}

#[test]
fn control_a_client_with_no_tick_has_none_to_drive() {
    assert_eq!(paged().tick_count(), 0);
}

#[test]
fn an_armed_deadline_fires_on_the_clients_next_frame() {
    let k = deadline_only();
    assert_eq!(fired(&k, 0), Vec::<String>::new(), "control: nothing armed, nothing fires");
    k.dispatch("W", None, "ARM", orbital_core_base::value::Value::Null).unwrap();
    assert_eq!(fired(&k, 16), ["W"]);
}

/// `W`'s mount-scoped deadline (no `[background]`), armed `after_ms` from now.
fn page_deadline(after_ms: u64) -> EmbeddedKernel {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
            "traits": [{
                "name": "W", "linkedEntity": "E", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                    "transitions": [{ "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", after_ms, "ms"]]] }]
                },
                "ticks": [{ "name": "due", "at": "@entity.dueAt", "appliesTo": ["armed"], "effects": [["set", "@entity.dueAt", null]] }]
            }]
        }]
    }))
    .unwrap();
    let k = mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["W"]);
    k.dispatch("W", None, "ARM", orbital_core_base::value::Value::Null).unwrap();
    k
}

// The wake and the pass read one rule: a deadline the page holds names the instant it fires, and one it left names none.
#[test]
fn a_mounted_traits_deadline_wakes_the_browser_that_fires_it() {
    let k = page_deadline(60_000);
    let wait = k.next_wake_in_ms(0).expect("the armed deadline names its instant");
    assert!((50_000..=60_000).contains(&wait), "{wait}");
    let due = page_deadline(0);
    assert_eq!(due.next_wake_in_ms(0), Some(0));
    assert_eq!(fired(&due, 0), ["W"], "control: the pass it woke for fires it");
}

#[test]
fn a_deadline_that_cannot_fire_in_the_browser_names_no_wake() {
    let left = page_deadline(0);
    left.unmount(vec!["W".to_string()]).unwrap();
    assert_eq!(left.next_wake_in_ms(0), None, "the page that held it is gone");
    assert_eq!(deadline("server").next_wake_in_ms(0), None, "the server's background deadline is not the browser's");
}

// A client delay armed by a server trait's emit (std-db-board's DBB_WAIT → DbbDelay.START): the fold arms its deadline.
fn server_armed() -> EmbeddedKernel {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }, { "name": "n", "type": "number", "default": 0 }
            ] },
            "traits": [
                { "name": "S", "linkedEntity": "E", "dispatch": "server",
                  "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [{ "from": "on", "to": "on", "event": "INIT" }] } },
                { "name": "W", "linkedEntity": "E", "dispatch": "client",
                  "listens": [{ "event": "WAIT", "triggers": "ARM", "source": { "kind": "trait", "trait": "S" } }],
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                      "transitions": [{ "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 0, "ms"]]] }]
                  },
                  "ticks": [{ "name": "due", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.n", 1]] }] }
            ]
        }]
    }))
    .unwrap();
    mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["W"])
}

fn wait_from_server() -> orbital_core_runtime::effects::response::EventResponse {
    from_json_value(&json!({
        "success": true, "transitioned": true, "states": {},
        "emittedEvents": [{ "event": "WAIT", "source": { "orbital": "Main", "trait": "S" } }]
    }))
    .unwrap()
}

#[test]
fn a_deadline_armed_by_a_folded_server_emit_fires_on_the_next_frame() {
    let k = server_armed();
    k.apply_server_response(&wait_from_server(), &Default::default()).unwrap();
    assert_eq!(k.get_state("W", None), "armed", "control: the fold stepped the listener");
    assert_eq!(fired(&k, 16), ["W"]);
}

#[test]
fn a_deadline_armed_by_a_pushed_emit_fires_on_the_next_frame() {
    let k = server_armed();
    let emitted: orbital_core_base::bus_event::EmittedEvent =
        from_json_value(&json!({ "event": "WAIT", "source": { "orbital": "Main", "trait": "S" } })).unwrap();
    k.apply_peer_emit(emitted).unwrap();
    assert_eq!(k.get_state("W", None), "armed", "control: the push stepped the listener");
    assert_eq!(fired(&k, 16), ["W"]);
}

// `clock/submit` arm (EXEC-TICK-9, EXEC-METAL-9): an armed event is a row of the same deadline table, so the client's frame delivers it when due.
fn clock_armed() -> EmbeddedKernel {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "osGrants": { "clock": [{ "target": "deadline", "kinds": ["arm"] }] },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [{
                "name": "W", "linkedEntity": "E", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "ARM", "effects": [["clock/submit", "@payload.cmds", { "emit": { "success": "ARMED", "failure": "REFUSED" } }]] },
                        { "from": "idle", "to": "idle", "event": "ARMED" },
                        { "from": "idle", "to": "idle", "event": "REFUSED" },
                        { "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }
                    ]
                }
            }]
        }]
    }))
    .unwrap();
    mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["W"])
}

fn arm_work(k: &EmbeddedKernel, at: f64) {
    let cmds = json!([{ "arm": { "key": "nudge", "at": at, "trait": "W", "event": "WORK" } }]);
    k.dispatch("W", None, "ARM", from_json_value(&json!({ "cmds": cmds })).unwrap()).unwrap();
}

fn epoch_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as f64
}

#[test]
fn a_clock_armed_event_fires_on_the_clients_next_frame() {
    let k = clock_armed();
    arm_work(&k, epoch_ms() - 1000.0);
    assert_eq!(fired(&k, 16), ["W"]);
    assert_eq!(fired(&k, 32), Vec::<String>::new(), "an armed event fires once");
}

#[test]
fn control_a_clock_armed_event_not_yet_due_does_not_fire_on_the_clients_frame() {
    let k = clock_armed();
    arm_work(&k, epoch_ms() + 3_600_000.0);
    assert_eq!(fired(&k, 16), Vec::<String>::new());
}

fn bound_twin() -> EmbeddedKernel {
    let body = json!({
        "name": "Beat", "linkedEntity": "E", "dispatch": "client",
        "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
        "ticks": [{ "name": "beat", "interval": "frame", "effects": [["set", "@entity.n", 1]] }]
    });
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [{ "body": body, "binding": { "name": "A" } }, { "body": body, "binding": { "name": "B" } }]
        }]
    }))
    .unwrap();
    mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["A", "B"])
}

#[test]
fn a_shared_trait_use_ticks_as_its_flat_twin_does() {
    let flat = fired(&mounted(kernel(), &["A", "B"]), 0);
    assert_eq!(flat, ["A", "B"], "control: the flat twin ticks");
    assert_eq!(fired(&bound_twin(), 0), flat);
}

#[test]
fn a_shared_trait_use_mounts_under_its_bound_name() {
    let k = bound_twin();
    k.remount(vec!["B".to_string()]).unwrap();
    assert_eq!(fired(&k, 0), ["B"]);
}

fn away_clock() -> TickClock {
    let tick = |name: &str, visible: bool| json!({ "name": name, "interval": 100, "whileVisible": visible, "effects": [["set", "@entity.n", 1]] });
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [{
                "name": "A", "linkedEntity": "E", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
                "ticks": [tick("seen", true), tick("beat", false)]
            }]
        }]
    }))
    .unwrap();
    TickClock::from_schema(&schema)
}

fn due_at(clock: &mut TickClock, now_ms: u64) -> Vec<String> {
    clock.due(now_ms, || Calendar::at(0)).into_iter().map(|due| due.tick.to_string()).collect()
}

#[test]
fn an_away_client_skips_only_its_visible_ticks() {
    let mut clock = away_clock();
    due_at(&mut clock, 0);
    clock.set_away(true);
    assert!(clock.away());
    assert_eq!(due_at(&mut clock, 100), ["beat"]);
}

#[test]
fn control_a_present_client_fires_visible_ticks() {
    let mut clock = away_clock();
    due_at(&mut clock, 0);
    assert_eq!(due_at(&mut clock, 100), ["seen", "beat"]);
}

#[test]
fn returning_from_away_fires_no_backlog() {
    let mut clock = away_clock();
    due_at(&mut clock, 0);
    clock.set_away(true);
    clock.set_away(false);
    assert_eq!(due_at(&mut clock, 10_000), ["beat"], "the beats of the away span are dropped");
    assert!(!due_at(&mut clock, 10_099).contains(&"seen".to_string()));
    assert!(due_at(&mut clock, 10_100).contains(&"seen".to_string()));
}

fn waking_clock(plain: bool) -> TickClock {
    let tick = |name: &str, visible: bool| json!({ "name": name, "interval": 100, "whileVisible": visible, "effects": [["set", "@entity.n", 1]] });
    let ticks = if plain { vec![tick("seen", true), tick("beat", false)] } else { vec![tick("seen", true)] };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [{
                "name": "A", "linkedEntity": "E", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
                "ticks": ticks
            }]
        }]
    }))
    .unwrap();
    TickClock::from_schema(&schema)
}

#[test]
fn no_wake_is_named_for_a_visible_tick_while_away() {
    let mut clock = waking_clock(false);
    due_at(&mut clock, 0);
    clock.set_away(true);
    assert_eq!(clock.next_due_in_ms(50), None);
    clock.set_away(false);
    clock.set_on_screen("A", false);
    assert_eq!(clock.next_due_in_ms(50), None, "off screen is skipped as away is");
}

#[test]
fn control_a_wake_is_named_for_a_present_visible_tick_and_for_a_plain_tick_while_away() {
    let mut present = waking_clock(false);
    due_at(&mut present, 0);
    assert_eq!(present.next_due_in_ms(50), Some(50));
    let mut away = waking_clock(true);
    due_at(&mut away, 0);
    away.set_away(true);
    assert_eq!(away.next_due_in_ms(50), Some(50));
}

#[test]
fn coming_back_names_the_next_visible_tick_without_a_burst() {
    let mut clock = waking_clock(false);
    due_at(&mut clock, 0);
    due_at(&mut clock, 60);
    clock.set_away(true);
    clock.set_away(false);
    assert_eq!(clock.next_due_in_ms(10_030), Some(70), "the next instant of the grid it left");
    assert!(due_at(&mut clock, 10_099).is_empty());
    assert_eq!(due_at(&mut clock, 10_100), ["seen"]);
}

#[test]
fn an_off_screen_span_with_no_pass_fires_nothing_on_return() {
    let mut clock = waking_clock(false);
    due_at(&mut clock, 0);
    clock.set_on_screen("A", false);
    clock.set_on_screen("A", true);
    assert!(due_at(&mut clock, 10_000).is_empty());
    assert_eq!(due_at(&mut clock, 10_100), ["seen"]);
}

#[test]
fn an_armed_event_is_not_a_visible_tick_and_fires_while_the_viewer_is_away() {
    let k = clock_armed();
    k.set_away(true);
    arm_work(&k, epoch_ms() - 1000.0);
    assert!(k.next_wake_in_ms(16).is_some());
    assert_eq!(fired(&k, 16), ["W"]);
}

/// `Delay`'s deadline armed one second in the past; its tick runs `effects`.
fn overdue(effects: serde_json::Value) -> EmbeddedKernel {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }, { "name": "n", "type": "number", "default": 0 }
            ] },
            "traits": [{
                "name": "Delay", "linkedEntity": "E", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }],
                    "transitions": [{ "from": "idle", "to": "waiting", "event": "START", "effects": [["set", "@entity.dueAt", ["time/add", "@now", -1000, "ms"]]] }]
                },
                "ticks": [{ "name": "due", "at": "@entity.dueAt", "appliesTo": ["waiting"], "effects": effects }]
            }]
        }]
    }))
    .unwrap();
    let k = mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["Delay"]);
    k.dispatch("Delay", None, "START", orbital_core_base::value::Value::Null).unwrap();
    k
}

// EXEC-TICK-9: once per instant.
#[test]
fn a_browser_deadline_tick_fires_once_per_instant() {
    let k = overdue(json!([["set", "@entity.n", 1]]));
    assert_eq!(fired(&k, 0), ["Delay"]);
    assert_eq!(fired(&k, 16), Vec::<String>::new());
}

#[test]
fn control_a_browser_deadline_tick_that_moves_its_instant_fires_again() {
    let k = overdue(json!([["set", "@entity.dueAt", ["time/add", "@entity.dueAt", 1, "ms"]]]));
    assert_eq!(fired(&k, 0), ["Delay"]);
    assert_eq!(fired(&k, 16), ["Delay"]);
}

/// One frame in which `T`'s tick counts and then emits BEAT `{ n }`, declared a number: its errors, the state `L` hears
/// it into, the ticks it fired and whether it carries the count.
fn beat_frame(n: serde_json::Value) -> (Vec<String>, String, usize, bool) {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number" }] },
            "traits": [
                { "name": "T", "linkedEntity": "E", "dispatch": "client",
                  "emits": [{ "event": "BEAT", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                  "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
                  "ticks": [{ "name": "beat", "interval": "frame", "effects": [["set", "@entity.count", 1], ["emit", "BEAT", { "n": n }]] }] },
                { "name": "L", "linkedEntity": "E", "dispatch": "client",
                  "listens": [{ "event": "BEAT", "triggers": "HEARD", "source": { "kind": "trait", "trait": "T" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                      "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD" }] } }
            ]
        }]
    }))
    .unwrap();
    let k = mounted(EmbeddedKernel::new(schema, "c", crate::support::SCHEDULER).unwrap(), &["T", "L"]);
    let frame = k.frame(0).unwrap().expect("a fired tick answers a frame");
    let fired = frame.fired.values().map(Vec::len).sum();
    let counted = serde_json::to_string(&frame.response.frames).unwrap().contains("\"count\":1");
    (frame.errors, k.get_state("L", None), fired, counted)
}

#[test]
fn a_browser_ticks_bad_emit_payload_is_refused_as_on_the_server() {
    let (errors, heard, fired, counted) = beat_frame(json!("x"));
    assert!(!errors.is_empty(), "the refusal is reported");
    assert_eq!((fired, counted), (1, true), "the tick fired and what it wrote is on the frame");
    assert_eq!(heard, "idle", "a refused emit reaches no listener");
}

#[test]
fn control_a_browser_ticks_good_emit_payload_reaches_its_listener() {
    let (errors, heard, fired, counted) = beat_frame(json!(1));
    assert_eq!((fired, counted), (1, true));
    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(heard, "heard");
}
