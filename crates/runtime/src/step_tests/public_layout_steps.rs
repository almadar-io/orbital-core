// The public `Progress` and `ResolveProgress` continuations stay unboxed and resume by value (the layout itself is
// pinned in `tests/public_layout_contract.rs`).
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::row_set::RowSetRef;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::embed::EmbeddedServer;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::resumable::{BlockingHost, DispatchOutcomes, IoAnswer, IoReply, IoRequest, PendingRequest, Progress, ResolveProgress};
use orbital_core_runtime::row_query::{QueryCapabilities, RowPage};
use serde_json::{json, Value as Json};

fn v(j: &Json) -> Value {
    from_json_value(&j).expect("a value")
}

fn notes_schema() -> OrbitalSchema {
    let emit = json!({ "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } });
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{
                "name": "Notes", "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "SAVE",
                          "effects": [["persist", "create", "Note", { "id": "n1", "title": "t" }, emit]] }
                    ]
                }
            }]
        }]
    }))
    .unwrap()
}

fn tickets_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "rsr",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": {
                "name": "Ticket", "persistence": "persistent",
                "read_policy": true,
                "fields": [
                    { "name": "id", "type": "string" },
                    { "name": "status", "type": "string" },
                    { "name": "owner", "type": "string" }
                ]
            },
            "traits": [{
                "name": "Tickets", "linkedEntity": "Ticket",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "NOOP" }]
                }
            }]
        }]
    }))
    .unwrap()
}

fn answer(store: &InMemoryEntityCache, request: &IoRequest) -> IoAnswer {
    BlockingHost {
        source: store as &dyn EntitySource,
        service: None,
        substrate: None,
    }
    .answer(request)
}

fn replies(store: &InMemoryEntityCache, requests: &[PendingRequest]) -> Vec<IoReply> {
    requests
        .iter()
        .map(|p| IoReply {
            id: p.id,
            answer: answer(store, &p.request),
        })
        .collect()
}

#[test]
fn progress_awaits_with_an_unboxed_continuation_and_resumes_by_value() {
    let server = EmbeddedServer::new(notes_schema(), crate::support::SCHEDULER).unwrap();
    let store = InMemoryEntityCache::new();
    let mut progress: Progress<DispatchOutcomes> = server
        .kernel()
        .program_turn().start_dispatch("Notes", None, "SAVE", Value::Null, None, None)
        .unwrap();
    let mut awaits = 0;
    let outcomes = loop {
        match progress {
            Progress::Done(outcomes) => break outcomes,
            Progress::Await {
                continuation,
                requests,
            } => {
                awaits += 1;
                assert!(awaits < 8, "the dispatch does not settle");
                assert!(!requests.is_empty());
                progress = server
                    .kernel()
                    .resume(continuation, replies(&store, &requests))
                    .unwrap();
            }
        }
    };
    assert!(awaits >= 1, "a persist awaits the host store");
    assert!(outcomes.iter().any(|(name, r)| name == "Notes" && r.executed));
}

fn tickets_store() -> InMemoryEntityCache {
    let store = InMemoryEntityCache::new();
    for row in [
        json!({ "id": "t1", "status": "open", "owner": "u1" }),
        json!({ "id": "t2", "status": "open", "owner": "u1" }),
    ] {
        store
            .write("Ticket", row["id"].as_str().unwrap(), &v(&row))
            .unwrap();
    }
    store
}

fn tickets_ref() -> RowSetRef {
    from_json_value(&json!({
        "entityType": "Ticket", "ids": ["t1", "t2"], "total": 2,
        "query": { "filter": { "kind": "compare", "field": "status", "op": "==", "value": "open" } }
    }))
    .unwrap()
}

#[test]
fn resolve_progress_awaits_with_an_unboxed_continuation_and_resumes_by_value() {
    let server = EmbeddedServer::new(tickets_schema(), crate::support::SCHEDULER).unwrap();
    server
        .kernel()
        .set_query_capabilities("Ticket", QueryCapabilities::full());
    let store = tickets_store();
    let mut progress: ResolveProgress = server
        .kernel()
        .program_turn().start_resolve_rows(&tickets_ref(), None)
        .unwrap();
    let mut awaits = 0;
    let page: RowPage = loop {
        match progress {
            ResolveProgress::Done(page) => break page,
            ResolveProgress::Await {
                continuation,
                requests,
            } => {
                awaits += 1;
                assert!(awaits < 8, "the resolve does not settle");
                if requests.is_empty() {
                    let (landed, wait) = std::sync::mpsc::channel();
                    continuation.when_reply_ready(Box::new(move || { let _ = landed.send(()); }));
                    wait.recv().unwrap();
                }
                progress = server
                    .kernel()
                    .program_turn().resume_resolve_rows(continuation, replies(&store, &requests))
                    .unwrap();
            }
        }
    };
    assert!(awaits >= 1);
    assert_eq!(page.rows.len(), 2);
    assert_eq!(page.total, 2);
}
