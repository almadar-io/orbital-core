// A `[client]` seed step that owes the host posts a seed leg that names the trait at the state the browser stepped it from,
// so the host replays the browser step (a browser-stored fetch in INIT runs) instead of holding the trait at `loading`.
// A server seed carries no trait state: the host owns it (EXEC-DIST-1, -2).

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::{config::KernelConfig, effects::executor::EffectDelegate, kernel::RuntimeKernel, ServerLegCollector, ClientDispatch};
use {orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};
use std::sync::Arc;

fn open(trait_extra: Json) -> ClientDispatch {
    let mut trait_def = json!({
        "name": "List", "linkedEntity": "Task",
        "stateMachine": {
            "states": [{ "name": "loading", "isInitial": true }, { "name": "browsing" }],
            "transitions": [{ "from": "loading", "to": "browsing", "event": "INIT", "effects": [["fetch", "Task", {}]] }]
        }
    });
    if let (Json::Object(base), Json::Object(extra)) = (&mut trait_def, trait_extra) {
        base.extend(extra);
    }
    let schema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Task", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [trait_def]
        }]
    }))
    .unwrap();
    let collector = Arc::new(ServerLegCollector::new());
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig { environment: RuntimeEnvironment::Client, delegate: Some(collector as Arc<dyn EffectDelegate>), ..KernelConfig::default() },
    );
    kernel.register_schema(schema).unwrap();
    kernel.program_turn().dispatch_with_server_leg("App", "List", None, "INIT", Value::Null, None).unwrap()
}

#[test]
fn a_client_seed_leg_names_its_trait_from_its_initial_state_and_event() {
    let d = open(json!({ "dispatch": "client" }));
    let leg = d.server_legs.iter().find(|l| l.target_trait.as_deref() == Some("List")).expect("the owing client seed posts a leg");
    let carried = leg.traits.as_ref().expect("the leg carries the seed trait");
    assert_eq!(carried.len(), 1, "{carried:?}");
    assert_eq!(carried[0].r#trait, "List");
    assert_eq!(carried[0].from, "loading");
    assert_eq!(carried[0].event.as_deref(), Some("INIT"));
}

#[test]
fn control_a_server_seed_leg_carries_no_trait_state() {
    let d = open(json!({}));
    let leg = d.server_legs.iter().find(|l| l.target_trait.as_deref() == Some("List")).expect("the server seed posts its event");
    assert!(leg.traits.is_none(), "{:?}", leg.traits);
}

mod local_kernel_mount {
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_runtime::effects::response::EventRequest;
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    use serde_json::{json, Value as Json};

    fn server(dispatch: Json) -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "books",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Books",
                "entity": { "name": "Invoice", "persistence": "persistent", "collection": "invoices", "browser": true,
                    "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice", "dispatch": dispatch,
                    "emits": [{ "event": "LOADED", "scope": "external" }],
                    "stateMachine": {
                        "states": [{ "name": "loading", "isInitial": true }, { "name": "browsing" }],
                        "transitions": [{ "from": "loading", "to": "browsing", "event": "INIT", "effects": [["fetch", "Invoice", {}], ["emit", "LOADED", {}]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "InvoiceList" }] }]
            }]
        }))
        .unwrap();
        EmbeddedServer::new(schema).unwrap()
    }

    fn mount_leg() -> EventRequest {
        serde_json::from_value(json!({
            "event": "INIT", "payload": { "_awaitingInit": [] },
            "traits": [{ "trait": "InvoiceList", "from": "loading", "event": "INIT" }],
            "mount": [{ "trait": "InvoiceList", "event": "INIT" }],
            "route": "/", "residence": "browser", "framesProtocol": 2
        }))
        .unwrap()
    }

    fn ran_init(dispatch: Json) -> bool {
        match server(dispatch).start("Books", mount_leg()).unwrap() {
            ServerProgress::Done(r) => r.transitioned,
            ServerProgress::Await { requests, .. } => requests.iter().any(|r| format!("{r:?}").contains("\"Invoice\"")),
            ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
        }
    }

    #[test]
    fn a_client_trait_mount_leg_runs_its_init_on_the_local_kernel() {
        assert!(ran_init(json!("client")), "the posted seed of a [client] trait must run its INIT on the kernel it was posted to");
    }

    #[test]
    fn control_a_server_trait_mount_leg_runs_its_init() {
        assert!(ran_init(Json::Null));
    }
}
