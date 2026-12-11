// G-CROSS-941: `locale/set` binds one of the program's declared locales to the session, `@locale` reads it ahead of the
// request's locale, the server owns the binding and the client mirrors it from the frame that carries it.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

fn schema() -> OrbitalSchema {
    program("server")
}

fn client_schema() -> OrbitalSchema {
    program("client")
}

fn program(shown: &str) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "locales": ["en", "sl"],
        "messages": { "en": { "App:hello": "Hello" }, "sl": { "App:hello": "Zdravo" } },
        "typeContractVersion": 1, "orbitals": [
            { "name": "Main",
              "entity": { "name": "Pick", "persistence": "runtime",
                  "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
              "traits": [
                { "name": "Picker", "linkedEntity": "Pick", "dispatch": shown,
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "SET", "effects": [
                                ["locale/set", "@payload.code", { "emit": { "success": "SET_OK", "failure": "SET_FAIL" } }]] },
                            { "from": "idle", "to": "idle", "event": "RESTORE", "effects": [
                                ["locale/set", "@payload.code", { "emit": { "success": "SET_OK", "failure": "SET_FAIL" }, "ifUnbound": true }]] },
                            { "from": "idle", "to": "idle", "event": "READ", "effects": [["set", "@entity.seen", "@locale"]] }
                        ] } },
                { "name": "Shower", "linkedEntity": "Pick", "dispatch": shown,
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                                ["render-ui", "main", { "type": "typography", "content": ["str/concat", ["i18n/t", "App:hello"], " ", ["time/format-locale", "2026-12-03", "date"]] }]] }
                        ] } },
                { "name": "Greeter", "linkedEntity": "Pick", "dispatch": shown,
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.seen", ["i18n/t", "App:hello"]]] }
                        ] } },
                { "name": "Greeter2", "linkedEntity": "Pick", "dispatch": shown,
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.seen", ["i18n/t", "App:hello"]]] }
                        ] } },
                { "name": "Header", "linkedEntity": "Row", "dispatch": shown,
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                                ["render-ui", "main", { "type": "typography", "content": ["i18n/t", "App:hello"] }]] }
                        ] } },
                { "name": "Sink", "linkedEntity": "Pick",
                    "listens": [
                        { "event": "SET_OK", "triggers": "GOT_OK", "source": { "kind": "trait", "trait": "Picker" } },
                        { "event": "SET_FAIL", "triggers": "GOT_FAIL", "source": { "kind": "trait", "trait": "Picker" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GOT_OK", "effects": [["set", "@entity.seen", "@payload.locale"]] },
                            { "from": "idle", "to": "idle", "event": "GOT_FAIL", "effects": [["set", "@entity.seen", "@payload.kind"]] }
                        ] } }],
              "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shower" }, { "ref": "Header" }] }] },
            { "name": "Rows",
              "entity": { "name": "Row", "persistence": "persistent", "collection": "rows",
                  "fields": [{ "name": "id", "type": "string" }] },
              "traits": [] }
        ]
    }))
    .unwrap()
}

fn request(event: &str, client: &str, payload: serde_json::Value, locale: Option<&str>) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some("Picker".to_string()),
        client_id: Some(client.to_string()),
        payload: Some(from_json_value(&payload).unwrap()),
        locale: locale.map(str::to_string),
        ..Default::default()
    }
}

fn finish(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    match server.start("Main", request).unwrap() {
        ServerProgress::Done(response) => response,
        _ => panic!("a locale binding asks the host nothing"),
    }
}

fn frames(response: &EventResponse) -> serde_json::Value {
    let mut frames = BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()
}

struct Rig {
    server: EmbeddedServer,
}

impl Rig {
    fn new() -> Rig {
        let server = EmbeddedServer::new(schema()).unwrap();
        // A session is set up by a mount before any other request (G-CROSS-706).
        for client in ["tab-a", "tab-b"] {
            let mount = EventRequest { event: "$MOUNT".to_string(), client_id: Some(client.to_string()), mount: Some(Vec::new()), ..Default::default() };
            let _ = server.start("Main", mount).unwrap();
        }
        Rig { server }
    }
    fn respond(&self, event: &str, client: &str, payload: serde_json::Value) -> EventResponse {
        finish(&self.server, request(event, client, payload, Some("en")))
    }
    fn outcome(&self, code: &str, client: &str) -> serde_json::Value {
        frames(&self.respond("SET", client, json!({ "code": code })))["Sink"]["seen"].clone()
    }
    fn locale(&self, client: &str) -> serde_json::Value {
        frames(&self.respond("READ", client, json!({})))["Picker"]["seen"].clone()
    }
}

#[test]
fn locale_set_binds_a_declared_locale_ahead_of_the_requests() {
    let rig = Rig::new();
    assert_eq!(rig.locale("tab-a"), json!("en"), "control: an unbound session reads the request's locale");
    assert_eq!(rig.outcome("sl", "tab-a"), json!("sl"));
    assert_eq!(rig.locale("tab-a"), json!("sl"), "the bound locale wins over the request's `en`");
}

#[test]
fn locale_set_refuses_an_undeclared_locale_and_binds_nothing() {
    let rig = Rig::new();
    assert_eq!(rig.outcome("de", "tab-a"), json!("undeclared-locale"));
    assert_eq!(rig.locale("tab-a"), json!("en"));
}

#[test]
fn two_sessions_hold_their_own_locale() {
    let rig = Rig::new();
    rig.outcome("sl", "tab-a");
    assert_eq!(rig.locale("tab-b"), json!("en"), "another session is untouched");
}

#[test]
fn the_frame_delta_carries_a_changed_locale_and_the_client_mirrors_it() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(schema(), "tab-a").unwrap();
    assert_eq!(client.kernel().program_turn().session_locale(), None);
    let set = rig.respond("SET", "tab-a", json!({ "code": "sl" }));
    let carried = set.frames.as_ref().and_then(|d| d.locale.clone()).expect("the delta that bound the locale carries it");
    assert_eq!(carried.code.as_deref(), Some("sl"));
    let read = rig.respond("READ", "tab-a", json!({}));
    assert!(read.frames.as_ref().is_some_and(|d| d.locale.is_none()), "an unchanged locale is not resent");
    client.apply_server_response(&set, &HashSet::new()).unwrap();
    assert_eq!(client.kernel().program_turn().session_locale().as_deref(), Some("sl"));
    assert_eq!(client.kernel().program_turn().effective_locale().as_deref(), Some("sl"), "the client renders in the bound locale");
}

#[test]
fn a_restore_binds_only_a_session_that_has_no_locale_yet() {
    let rig = Rig::new();
    rig.respond("RESTORE", "tab-a", json!({ "code": "sl" }));
    assert_eq!(rig.locale("tab-a"), json!("sl"), "an unbound session takes the restored locale");
    rig.respond("SET", "tab-b", json!({ "code": "sl" }));
    rig.respond("RESTORE", "tab-b", json!({ "code": "en" }));
    assert_eq!(rig.locale("tab-b"), json!("sl"), "a restore never undoes a session's own pick");
}

#[test]
fn a_client_dispatch_after_the_mirror_reads_the_bound_locale() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(client_schema(), "tab-a").unwrap();
    let before = client.dispatch("Picker", None, "READ", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&before).unwrap().contains(r#""seen":"en""#), "control: an unbound client reads the first declared locale");
    client.apply_server_response(&rig.respond("SET", "tab-a", json!({ "code": "sl" })), &HashSet::new()).unwrap();
    let after = client.dispatch("Picker", None, "READ", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&after).unwrap().contains(r#""seen":"sl""#), "a client-side step paints in the mirrored locale");
}

#[test]
fn a_locale_bound_after_a_trait_painted_repaints_it_in_that_locale() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(client_schema(), "tab-a").unwrap();
    let painted = client.dispatch("Shower", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&painted).unwrap().contains("Hello"), "control: painted before any binding, in the first declared locale");
    let read = client.apply_server_response(&rig.respond("READ", "tab-a", json!({})), &HashSet::new()).unwrap();
    assert!(!serde_json::to_string(&read).unwrap().contains("Zdravo"), "control: an answer that binds nothing repaints nothing in another locale");
    let bound = client.apply_server_response(&rig.respond("SET", "tab-a", json!({ "code": "sl" })), &HashSet::new()).unwrap();
    assert!(serde_json::to_string(&bound).unwrap().contains("Zdravo 3. 12. 2026"), "the answer that binds `sl` repaints the open trait in it, text and dates alike");
}

#[test]
fn a_kept_locale_seeded_before_the_first_paint_paints_it_and_the_server_frame_replaces_it() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(client_schema(), "tab-a").unwrap();
    assert!(!client.seed_cached_locale("de"), "control: an undeclared kept locale is refused");
    assert!(client.seed_cached_locale("sl"));
    let painted = client.dispatch("Shower", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&painted).unwrap().contains("Zdravo 3. 12. 2026"), "the first paint is in the kept locale");
    client.apply_server_response(&rig.respond("SET", "tab-a", json!({ "code": "en" })), &HashSet::new()).unwrap();
    assert_eq!(client.kernel().program_turn().session_locale().as_deref(), Some("en"), "the server's bound locale replaces the kept one");
    assert!(!client.seed_cached_locale("sl"), "control: once a server frame set the locale, a kept one is not taken");
}

#[test]
fn a_locale_the_client_binds_itself_repaints_the_open_trait_and_the_server_frame_does_not_undo_it() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(client_schema(), "tab-a").unwrap();
    let painted = client.dispatch("Shower", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&painted).unwrap().contains("Hello"), "control: painted before any binding");
    let picked = client.dispatch("Picker", None, "SET", from_json_value(&json!({ "code": "sl" })).unwrap()).unwrap();
    assert_eq!(client.kernel().program_turn().session_locale().as_deref(), Some("sl"), "the client's own step binds `sl`");
    assert!(serde_json::to_string(&picked).unwrap().contains("Zdravo 3. 12. 2026"), "the step that binds `sl` on the client repaints the open trait in it");
    client.apply_server_response(&rig.respond("SET", "tab-a", json!({ "code": "sl" })), &HashSet::new()).unwrap();
    assert_eq!(client.kernel().program_turn().session_locale().as_deref(), Some("sl"), "the server's frame binding the same locale keeps it");
}

#[test]
fn a_locale_the_client_binds_repaints_a_trait_the_client_painted_on_a_persistent_entity() {
    let client = EmbeddedKernel::new(client_schema(), "tab-a").unwrap();
    let painted = client.dispatch("Header", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&painted).unwrap().contains("Hello"), "control: painted before any binding");
    let picked = client.dispatch("Picker", None, "SET", from_json_value(&json!({ "code": "sl" })).unwrap()).unwrap();
    assert!(serde_json::to_string(&picked).unwrap().contains("Zdravo"), "a header on a persistent entity that the client painted repaints in the bound locale");
}

fn seeded(entered: &orbital_core_runtime::embed::wire::Entered) -> Vec<String> {
    let mut names: Vec<String> = entered.seeds.iter().map(|s| s.r#trait.clone()).collect();
    names.sort();
    names
}

/// EXEC-SEED-9: a page entered under another bound locale is a new mount.
#[test]
fn a_page_entered_again_after_the_session_locale_changed_is_a_new_mount() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(schema(), "tab-a").unwrap();
    let page = || vec!["Shower".to_string(), "Header".to_string()];
    assert_eq!(seeded(&client.enter(Some("/"), "home", page()).unwrap()), ["Header", "Shower"]);
    assert!(client.enter(Some("/"), "home", page()).unwrap().seeds.is_empty(), "control: the same page entered again under the same locale is the same mount");
    client.apply_server_response(&rig.respond("SET", "tab-a", json!({ "code": "sl" })), &HashSet::new()).unwrap();
    assert_eq!(seeded(&client.enter(Some("/"), "home", page()).unwrap()), ["Header", "Shower"], "entered again under the newly bound locale, every trait runs from the top");
    assert!(client.enter(Some("/"), "home", page()).unwrap().seeds.is_empty(), "and then it is the same mount again");
}

/// P-058 W12: the client port tells its host to keep the session's locale when it first names one and whenever it
/// changes; an unchanged locale asks nothing (the web's `localeKeeper`, now the kernel's).
#[test]
fn a_ported_client_asks_its_host_to_keep_the_locale_only_when_it_changes() {
    use orbital_core_runtime::client::{ClientIn, ClientOut, ClientPort, LegAnswer};
    let port = ClientPort::new(schema(), "tab-a").unwrap();
    let kept = |port: &ClientPort| -> Vec<Option<String>> {
        port.run(0);
        std::iter::from_fn(|| port.take())
            .filter_map(|out| if let ClientOut::KeepLocale { locale } = out { Some(locale) } else { None })
            .collect()
    };
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    assert!(kept(&port).is_empty(), "a session naming no locale keeps nothing");
    port.post(ClientIn::Kept { identity: None, locale: Some("sl".into()), trails: None, unread: None });
    assert_eq!(kept(&port), vec![Some("sl".to_string())]);
    assert!(kept(&port).is_empty(), "control: an unchanged locale asks nothing");
}

/// G-CROSS-1060 (c): a kept store the host could not read reaches the kernel raw; the kernel starts with nothing kept
/// from it and answers the input failed, naming the host's reason, so an unreadable store never reads as an empty one.
#[test]
fn an_unreadable_kept_store_is_the_kernels_failure_to_report_not_an_empty_store() {
    use orbital_core_runtime::client::{ClientIn, ClientOut, ClientPort, LegAnswer};
    let port = ClientPort::new(schema(), "tab-a").unwrap();
    let outs = |port: &ClientPort| -> Vec<ClientOut> {
        port.run(0);
        std::iter::from_fn(|| port.take()).collect()
    };
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    outs(&port);
    port.post(ClientIn::Kept { identity: None, locale: None, trails: None, unread: Some("idb: quota".into()) });
    let failed: Vec<String> = outs(&port)
        .into_iter()
        .filter_map(|out| if let ClientOut::Failed { message, .. } = out { Some(message) } else { None })
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].contains("idb: quota"), "{}", failed[0]);
    port.post(ClientIn::Kept { identity: None, locale: Some("sl".into()), trails: None, unread: None });
    assert!(
        outs(&port).iter().all(|out| !matches!(out, ClientOut::Failed { .. })),
        "control: a store that was read answers done"
    );
}

/// P-058 W19b-5: a port enters its open page again itself when the session's locale changes (EXEC-SEED-9), so no host
/// watches the locale to re-enter; control: an unchanged locale enters nothing.
#[test]
fn a_ported_page_enters_again_when_the_session_locale_changes() {
    use orbital_core_runtime::client::{ClientIn, ClientOut, ClientPort, LegAnswer};
    let port = ClientPort::new(schema(), "tab-a").unwrap();
    let mounted = |port: &ClientPort| -> Vec<String> {
        port.run(0);
        std::iter::from_fn(|| port.take())
            .filter_map(|out| if let ClientOut::Mounted { seeds, .. } = out { Some(seeds) } else { None })
            .flatten()
            .map(|seed| seed.trait_name)
            .collect()
    };
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Navigate { path: "/".into(), params: None, crumb: None, replace: None });
    let mut first = mounted(&port);
    first.sort();
    assert_eq!(first, ["Header", "Shower"]);
    port.post(ClientIn::Kept { identity: None, locale: Some("sl".into()), trails: None, unread: None });
    let mut again = mounted(&port);
    again.sort();
    assert_eq!(again, ["Header", "Shower"], "the page runs from the top under the new locale");
    port.post(ClientIn::Kept { identity: None, locale: Some("sl".into()), trails: None, unread: None });
    assert!(mounted(&port).is_empty(), "control: the same locale enters nothing");
}

fn greeter_mount(client: &str, locale: Option<&str>) -> EventRequest {
    EventRequest {
        event: "INIT".to_string(),
        mount: Some(vec![MountSeed { r#trait: "Greeter".to_string(), event: LifecycleEvent::Init }]),
        client_id: Some(client.to_string()),
        locale: locale.map(str::to_string),
        ..Default::default()
    }
}

/// G-CROSS-992 (EXEC-SEED-1): the locale a mount request entered with is the locale its server traits paint in.
#[test]
fn a_mount_request_with_a_locale_runs_its_server_trait_in_that_locale() {
    let rig = Rig::new();
    let mounted = finish(&rig.server, greeter_mount("tab-a", Some("sl")));
    assert!(mounted.success, "{:?}", mounted.error);
    assert_eq!(frames(&mounted)["Greeter"]["seen"], json!("Zdravo"));
}

#[test]
fn control_a_mount_request_naming_no_locale_runs_its_server_trait_in_the_first_declared_locale() {
    let rig = Rig::new();
    let mounted = finish(&rig.server, greeter_mount("tab-a", None));
    assert!(mounted.success, "{:?}", mounted.error);
    assert_eq!(frames(&mounted)["Greeter"]["seen"], json!("Hello"));
}

#[test]
fn control_a_client_kernel_in_a_locale_paints_the_same_trait_in_that_locale() {
    let client = EmbeddedKernel::new(client_schema(), "tab-a").unwrap();
    client.kernel().set_viewer_locale(Some("sl".to_string())).unwrap();
    let painted = client.dispatch("Greeter", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&painted).unwrap().contains(r#""seen":"Zdravo""#));
}

/// G-CROSS-992: two server traits mounted together (one run each) and a routed mount read the request's locale too, with no
/// `locale/set` bound.
#[test]
fn a_routed_mount_of_two_server_traits_runs_each_in_the_requests_locale() {
    let rig = Rig::new();
    let seeds = ["Greeter", "Greeter2"].map(|name| MountSeed { r#trait: name.to_string(), event: LifecycleEvent::Init }).to_vec();
    let request = EventRequest { event: "INIT".to_string(), mount: Some(seeds), route: Some("/".to_string()), client_id: Some("tab-a".to_string()), locale: Some("sl".to_string()), ..Default::default() };
    let mounted = finish(&rig.server, request);
    assert!(mounted.success, "{:?}", mounted.error);
    let painted = frames(&mounted);
    assert_eq!((painted["Greeter"]["seen"].clone(), painted["Greeter2"]["seen"].clone()), (json!("Zdravo"), json!("Zdravo")));
}
