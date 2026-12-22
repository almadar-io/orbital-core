//! Cross-trait listener fan-out (RS-G20): a user event dispatched to one trait must
//! reach every trait that *listens* for it. Reproduces the "New Item does nothing" bug:
//! a `CREATE` from a source trait (the button's owner) has to open a *different* trait's
//! modal via its `listens` entry — not just process the source trait in isolation.
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::client_effect::ClientEffect;
use {orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache}, orbital_core_runtime::kernel::RuntimeKernel};
use {orbital_core_runtime::effects::response::EventResponse, orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use std::sync::Arc;

fn two_trait_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Catalog",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
                    }
                },
                {
                    "name": "CreateModal",
                    "linkedEntity": "Item",
                    "listens": [{
                        "event": "CREATE",
                        "triggers": "CREATE",
                        "source": { "kind": "trait", "trait": "Catalog" }
                    }],
                    "stateMachine": {
                        "states": [
                            { "name": "closed", "isInitial": true },
                            { "name": "open" }
                        ],
                        "transitions": [
                            { "from": "closed", "to": "closed", "event": "INIT" },
                            { "from": "closed", "to": "open", "event": "CREATE",
                              "effects": [["render-ui", "modal", { "type": "form" }]] },
                            { "from": "open", "to": "closed", "event": "CLOSE",
                              "effects": [["render-ui", "modal", null]] }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

fn kernel_with(schema: OrbitalSchema) -> std::sync::Arc<RuntimeKernel> {
    crate::support::TestKernel::server().register(schema)
}

#[test]
fn create_from_source_opens_listening_modal() {
    let kernel = kernel_with(two_trait_schema());

    // The button is owned by `Catalog`, so its CREATE dispatches with source=Catalog.
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Catalog", None, "CREATE", Value::Object(Default::default()))
        .unwrap();

    // The modal trait fired via its listener even though CREATE was sent to Catalog.
    let modal = outcomes
        .iter()
        .find(|(t, _)| t == "CreateModal")
        .expect("CreateModal listener should fire for CREATE from Catalog");
    assert!(modal.1.executed, "modal CREATE transition should execute");
    assert_eq!(modal.1.new_state, "open");

    // The merged response carries the modal's render-ui.
    let resp = EventResponse::from_process_results(&outcomes, "Catalog", "CREATE");
    assert!(
        resp.client_effects().into_iter().any(|e| matches!(
            e,
            ClientEffect::RenderUi { slot, .. } if slot == "modal"
        )),
        "merged response must contain a render-ui into the modal slot, got {:?}",
        resp.client_effects()
    );
}

#[test]
fn create_from_wrong_source_does_not_open_modal() {
    // A source the listener does NOT subscribe to must not trigger the modal — proves
    // the fan-out is source-matched, not event-name broadcast (Inventory vs StockAdjustment
    // both emit CREATE; they must not cross-fire).
    let kernel = kernel_with(two_trait_schema());

    let outcomes = crate::support::door::run(&kernel.program_turn(), "CreateModal", None, "INIT", Value::Null) // unrelated dispatch
        .unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|(t, r)| t == "CreateModal" && r.new_state == "open"),
        "INIT must not open the modal"
    );

    // Dispatching CREATE from a trait the listener doesn't name as source → no modal.
    let kernel2 = kernel_with(two_trait_schema());
    let outcomes2 = crate::support::door::run(
            &kernel2.program_turn(),
            "CreateModal",
            None,
            "CREATE",
            Value::Object(Default::default()),
        )
        .unwrap();
    // CreateModal itself DOES have a CREATE transition, so dispatching CREATE *to it*
    // opens it directly — but no OTHER trait should be dragged in.
    assert_eq!(
        outcomes2.len(),
        1,
        "only the directly-targeted trait should fire"
    );
}

/// Wave-8 (`C-TRAITREF-WASM-UNRESOLVED`): the wasm mount inlines its schema so `@trait.<Peer>`
/// composition resolves. A primary trait composes `@trait.Peer` in its `main` render-ui; the
/// peer's own INIT emits a `main` render-ui. Dispatching INIT to the peer must produce that
/// `main` render-ui — the effect the client indexes under `trait_content[Peer]`, which is what
/// makes the `@trait.Peer` leaf in the primary's children resolve.
fn composed_peer_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Layout",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                            "effects": [["render-ui", "main",
                                { "type": "stack", "children": ["@trait.Peer"] }]] }]
                    }
                },
                {
                    "name": "Peer",
                    "stateMachine": {
                        "states": [{ "name": "ready", "isInitial": true }],
                        "transitions": [{ "from": "ready", "to": "ready", "event": "INIT",
                            "effects": [["render-ui", "main", { "type": "button" }]] }]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

#[test]
fn peer_init_emits_main_render_ui_for_trait_content() {
    let kernel = kernel_with(composed_peer_schema());

    let outcomes = crate::support::door::run(&kernel.program_turn(), "Peer", None, "INIT", Value::Null).unwrap();
    let resp = EventResponse::from_process_results(&outcomes, "Peer", "INIT");

    assert!(
        resp.client_effects().into_iter().any(|e| matches!(
            e,
            ClientEffect::RenderUi { slot, config: Some(content), .. }
                if slot == "main"
                && content.as_object().and_then(|o| o.get("type")).and_then(|v| v.as_str())
                    == Some("button")
        )),
        "peer INIT must emit its `main` render-ui (indexed under trait_content[Peer]), got {:?}",
        resp.client_effects()
    );
}

/// A `listens { Source.EVENT -> LocalEvent }` bare route (no `with {}` mapping) must
/// forward the source event's payload to the listener UNCHANGED — parity with
/// `applyListenPayloadMapping` (`@almadar/core`): "No mapping ... -> the payload passes
/// through unchanged." A `with {}` route remaps instead (§104 ledger).
fn listens_cascade_schema(with_mapping: bool) -> OrbitalSchema {
    let target_trait = serde_json::json!({
        "name": "Target",
        "linkedEntity": "Item",
        "listens": [{
            "event": "SAVE",
            "triggers": "DO_SAVE",
            "source": { "kind": "trait", "trait": "Source" },
            "payloadMapping": if with_mapping {
                serde_json::json!({ "id": "@payload.id" })
            } else {
                serde_json::Value::Null
            }
        }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "DO_SAVE",
                "effects": [["set", "@entity.id", "@payload.id"]] }]
        }
    });
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Source",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE" }]
                    }
                },
                target_trait
            ]
        }]
    })))
    .unwrap()
}

#[test]
fn bare_listen_route_forwards_source_payload_unchanged() {
    let kernel = kernel_with(listens_cascade_schema(false));
    let outcomes = crate::support::door::run(
            &kernel.program_turn(),
            "Source",
            Some("row-1"),
            "SAVE",
            from_json_value(&(serde_json::json!({"id": "abc123", "row": {"id": "abc123"}})))
                .unwrap(),
        )
        .unwrap();
    let target = outcomes.iter().find(|(t, _)| t == "Target").expect("Target should fire");
    assert_eq!(
        target.1.entity_data.get("id").and_then(|v| v.as_str()),
        Some("abc123"),
        "bare route must forward the source payload's `id` field unchanged"
    );
}

#[test]
fn with_listen_route_remaps_payload() {
    let kernel = kernel_with(listens_cascade_schema(true));
    let outcomes = crate::support::door::run(
            &kernel.program_turn(),
            "Source",
            Some("row-1"),
            "SAVE",
            from_json_value(&(serde_json::json!({"id": "abc123", "row": {"id": "abc123"}})))
                .unwrap(),
        )
        .unwrap();
    let target = outcomes.iter().find(|(t, _)| t == "Target").expect("Target should fire");
    assert_eq!(
        target.1.entity_data.get("id").and_then(|v| v.as_str()),
        Some("abc123"),
        "a with-mapping route must still resolve the mapped field"
    );
}

// No kernel-wide lane (EXEC-CONC-1, S9, owner 2026-12-02): a dispatch holds only its own process, so a second dispatch or a
// completion arriving while it is parked runs beside it. `ADD` commits its write and then parks on its `Echo` listener's
// host ask, so an overlap lands between a transition and its listener cascade (between steps, where the per-step I/O
// gate is open).

/// The `gate` service the deferred completion's own dispatch calls: it answers at once.
struct Gate;

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self)
    }
}

impl orbital_core_runtime::effects::ServiceHandler for Gate {
    fn call(
        &self,
        _s: &str,
        _m: &str,
        _args: &Value,
        _k: Option<&str>,
        _c: Option<&orbital_core_runtime::effects::ServiceCaller>,
    ) -> Result<Value, String> {
        Ok(Value::Null)
    }

    fn cancel(&self, _key: &str) -> Result<(), String> {
        Ok(())
    }
}

fn held_kernel() -> (Arc<RuntimeKernel>, Arc<dyn EntitySource>) {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "lane",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Tally", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [{
                "name": "Counter", "linkedEntity": "Tally",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "ADD", "effects": [
                            ["set", "@entity.n", ["+", "@entity.n", 1]],
                            ["emit", "ADDED", { "n": "@entity.n" }],
                            ["emit", "STEP", { "who": "@payload.who" }]
                        ] },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [
                            ["call-service", "gate", "wait", { "who": "completion" }],
                            ["emit", "ADDED", { "n": "@entity.n" }]
                        ] },
                        { "from": "idle", "to": "idle", "event": "READ", "effects": [["emit", "ADDED", { "n": "@entity.n" }]] },
                        { "from": "idle", "to": "idle", "event": "ASK", "effects": [
                            ["call-service", "gate", "wait", {}],
                            ["set", "@entity.n", ["+", "@entity.n", 1]],
                            ["emit", "ADDED", { "n": "@entity.n" }]
                        ] },
                        { "from": "idle", "to": "idle", "event": "ASK_KEYED", "effects": [
                            ["call-service", "gate", "wait", {}, { "key": "k1", "emit": { "success": "DONE" } }],
                            ["set", "@entity.n", ["+", "@entity.n", 1]],
                            ["emit", "ADDED", { "n": "@entity.n" }]
                        ] },
                        { "from": "idle", "to": "idle", "event": "BUMP", "effects": [
                            ["set", "@entity.n", ["+", "@entity.n", 1]],
                            ["emit", "ADDED", { "n": "@entity.n" }]
                        ] }
                    ]
                }
            }, {
                "name": "Echo",
                "listens": [{ "event": "STEP", "triggers": "STEP", "source": { "kind": "trait", "trait": "Counter" } }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "STEP", "effects": [
                        ["call-service", "gate", "wait", { "who": "@payload.who" }]
                    ] }]
                }
            }]
        }]
    })))
    .unwrap();
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).unwrap();
    (kernel, store)
}

fn added(outcomes: &orbital_core_runtime::resumable::DispatchOutcomes) -> Vec<serde_json::Value> {
    outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter_map(|er| match &er.effect {
            orbital_core_base::effect_types::Effect::Emit { event, payload } if event == "ADDED" => {
                Some(serde_json::to_value(payload).unwrap()["n"].clone())
            }
            _ => None,
        })
        .collect()
}


/// `ADD` as `who`, parked where its `Echo` listener's step asks the host: `Counter`'s transition has committed, its
/// listener cascade has not.
fn parked_between_transition_and_listener(kernel: &RuntimeKernel, who: &str) -> (orbital_core_runtime::resumable::DispatchContinuation, Vec<orbital_core_runtime::resumable::PendingRequest>) {
    let payload: Value = from_json_value(&(serde_json::json!({ "who": who }))).unwrap();
    match kernel.program_turn().start_dispatch("Counter", None, "ADD", payload, None, None).unwrap() {
        orbital_core_runtime::resumable::Progress::Await { continuation, requests } => (continuation, requests),
        orbital_core_runtime::resumable::Progress::Done(_) => panic!("ADD did not park in its listener"),
    }
}

// EXEC-CONC-0/1 (owner 2026-12-02): a process runs one message at a time. A raw host start takes its process's hold until
// its dispatch ends, so a second raw start into that process is refused busy (the embedded server queues per process before
// it starts) and no update is lost: the dispatch begun after the first ended reads what the first wrote.
#[test]
fn a_second_raw_host_start_into_a_held_process_is_refused_busy_and_loses_no_update() {
    use orbital_core_runtime::kernel::KernelError;
    use orbital_core_runtime::resumable::{DispatchError, IoAnswer};
    let (kernel, store) = held_kernel();
    let _sink = completion_sink(&kernel, &store, &Gate::new());
    let first = parked_between_transition_and_listener(&kernel, "a");
    let overlapping = kernel.program_turn().start_dispatch("Counter", None, "ADD", from_json_value(&serde_json::json!({ "who": "b" })).unwrap(), None, None);
    assert!(matches!(overlapping.err(), Some(DispatchError::Kernel(KernelError::ProcessBusy { .. }))), "a second raw start into a held process was not refused busy");
    assert_eq!(finish(&kernel, &store, first, IoAnswer::Service(Ok(Value::Null))), vec![serde_json::json!(1)]);
    let second = parked_between_transition_and_listener(&kernel, "b");
    assert_eq!(finish(&kernel, &store, second, IoAnswer::Service(Ok(Value::Null))), vec![serde_json::json!(2)], "the dispatch begun after the first ended did not read what the first wrote");
}

// EXEC-CONC-0/1 (owner 2026-12-02): a completion for a process held by a host-started dispatch is a message of its mailbox
// and waits there: it runs only after that dispatch ended, so it reads what the dispatch wrote.
#[test]
fn a_completion_arriving_mid_dispatch_waits_in_the_mailbox_and_reads_what_the_dispatch_wrote() {
    use orbital_core_runtime::os_host::completion::OsCompletionSink;
    use orbital_core_runtime::resumable::IoAnswer;
    let gate = Gate::new();
    let (kernel, store) = held_kernel();
    let (sink, seen) = completion_sink(&kernel, &store, &gate);
    let first = parked_between_transition_and_listener(&kernel, "a");
    booked(&sink, "k1", &counter_site());
    let completion = std::thread::spawn({
        let sink = sink.clone();
        move || sink.complete(&counter_site(), "k1", Ok(Value::Null))
    });
    std::thread::sleep(std::time::Duration::from_millis(250));
    assert!(seen.lock().unwrap().is_empty(), "the completion ran while the dispatch held its process");
    assert_eq!(finish(&kernel, &store, first, IoAnswer::Service(Ok(Value::Null))), vec![serde_json::json!(1)]);
    assert_eq!(told(&seen, 1), vec![serde_json::json!(1)], "the completion did not read what the dispatch wrote");
    completion.join().unwrap();
}

/// Book `key` as the host does when it answers a keyed call deferred: a completion exists only for a booked ask (G-ORBITAL-CORE-307).
fn booked(sink: &orbital_core_runtime::os_host::completion::KernelCompletionSink, key: &str, site: &orbital_core_runtime::resumable::CallSite) {
    use orbital_core_runtime::resumable::{IoAnswer, IoRequest};
    let scope = sink.begin_dispatch();
    let request = IoRequest::CallService { service: "gate".into(), method: "wait".into(), args: Value::Null, key: Some(key.to_string()), caller: None, site: Some(site.clone()) };
    assert!(matches!(scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &request), IoAnswer::ServiceDeferred));
}

type Seen = Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

fn counter_site() -> orbital_core_runtime::resumable::CallSite {
    orbital_core_runtime::resumable::CallSite {
        orbital: None,
        trait_name: "Counter".to_string(),
        follow_on: false,
        entity_id: orbital_core_runtime::process_result::RUNTIME_SINGLETON.to_string(),
        emit: orbital_core_runtime::resumable::CallRoutes { success: Some("DONE".to_string()), ..Default::default() },
    }
}

fn completion_sink(
    kernel: &Arc<RuntimeKernel>,
    store: &Arc<dyn EntitySource>,
    gate: &Arc<Gate>,
) -> (Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>, Seen) {
    use orbital_core_runtime::resumable::CallSite;
    let (store, gate_host) = (store.clone(), gate.clone());
    let seen: Seen = Arc::default();
    let sink = orbital_core_runtime::os_host::completion::KernelCompletionSink::new(
        kernel.clone(),
        crate::support::answers(move |_: &_, request: &orbital_core_runtime::resumable::IoRequest| {
            orbital_core_runtime::resumable::BlockingHost { source: store.as_ref(), service: Some(gate_host.clone()), substrate: None }
                .answer(request)
        }),
        Arc::new({
            let seen = seen.clone();
            move |_: &CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, result: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {
                seen.lock().unwrap().extend(added(&result.unwrap()));
            }
        }),
    );
    let sink = Arc::new(sink);
    orbital_core_runtime::os_host::completion::OsCompletionSink::attached(sink.clone());
    (sink, seen)
}

/// What the completion sink's turn has told so far, once it has told `count` dispatches: a host answer is a message to its
/// owner's mailbox, so it runs on a scheduler turn, never inside the call that sent it.
fn told(seen: &Seen, count: usize) -> Vec<serde_json::Value> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while seen.lock().unwrap().len() < count {
        assert!(std::time::Instant::now() < deadline, "the completion never ran");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    seen.lock().unwrap().clone()
}

/// Wait for `count` completions the sink holds for a `.lolo` kernel: its owner's mailbox parks them after `complete` returns.
fn parked_n(sink: &orbital_core_runtime::os_host::completion::KernelCompletionSink, count: usize) -> Vec<orbital_core_runtime::os_host::completion::ParkedCompletion> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut held = Vec::new();
    while held.len() < count {
        held.extend(take_offered(sink));
        assert!(std::time::Instant::now() < deadline, "the completion was never parked");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    held
}

/// Every held completion, offered and then taken as a `.lolo` kernel begins it, in arrival order.
fn take_offered(sink: &orbital_core_runtime::os_host::completion::KernelCompletionSink) -> Vec<orbital_core_runtime::os_host::completion::ParkedCompletion> {
    use orbital_core_runtime::os_host::completion::TakenRun;
    sink.offered_runs()
        .iter()
        .filter_map(|offered| offered.get("run").and_then(|run| run.as_str()))
        .filter_map(|run| match sink.take_held(run)? {
            TakenRun::Completion(parked) => Some(parked),
            TakenRun::Tick { .. } => None,
        })
        .collect()
}

/// Resume a parked dispatch to its end: its service ask answered `service`, its row asks by `store`.
fn finish(
    kernel: &RuntimeKernel,
    store: &Arc<dyn EntitySource>,
    parked: (orbital_core_runtime::resumable::DispatchContinuation, Vec<orbital_core_runtime::resumable::PendingRequest>),
    service: orbital_core_runtime::resumable::IoAnswer,
) -> Vec<serde_json::Value> {
    use orbital_core_runtime::resumable::{BlockingHost, IoReply, IoRequest, Progress};
    let (mut continuation, mut requests) = parked;
    loop {
        let replies = requests
            .iter()
            .map(|p| IoReply {
                id: p.id,
                answer: match &p.request {
                    IoRequest::CallService { .. } => service.clone(),
                    other => BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
                },
            })
            .collect();
        match kernel.resume(continuation, replies).unwrap() {
            Progress::Done(outcomes) => return added(&outcomes),
            Progress::Await { continuation: c, requests: r } => (continuation, requests) = (c, r),
        }
    }
}

fn parked(kernel: &RuntimeKernel, event: &str) -> (orbital_core_runtime::resumable::DispatchContinuation, Vec<orbital_core_runtime::resumable::PendingRequest>) {
    match kernel.program_turn().start_dispatch("Counter", None, event, Value::Null, None, None).unwrap() {
        orbital_core_runtime::resumable::Progress::Await { continuation, requests } => (continuation, requests),
        orbital_core_runtime::resumable::Progress::Done(_) => panic!("{event} did not park on its ask"),
    }
}

/// `ASK_KEYED`, its row asks answered by `store`, parked on its keyed call-service with its process free (EXEC-CONC-0).
fn parked_on_keyed_call(
    kernel: &RuntimeKernel,
    store: &Arc<dyn EntitySource>,
) -> (orbital_core_runtime::resumable::DispatchContinuation, Vec<orbital_core_runtime::resumable::PendingRequest>) {
    use orbital_core_runtime::resumable::{BlockingHost, IoReply, IoRequest, Progress};
    let (mut continuation, mut requests) = parked(kernel, "ASK_KEYED");
    while !requests.iter().any(|p| matches!(p.request, IoRequest::CallService { .. })) {
        let replies = requests
            .iter()
            .map(|p| IoReply {
                id: p.id,
                answer: BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(&p.request),
            })
            .collect();
        match kernel.resume(continuation, replies).unwrap() {
            Progress::Await { continuation: c, requests: r } => (continuation, requests) = (c, r),
            Progress::Done(_) => panic!("ASK_KEYED finished before its keyed ask"),
        }
    }
    (continuation, requests)
}

const NOT_YET: std::time::Duration = std::time::Duration::from_millis(250);

// EXEC-CONC-1, EXEC-CONC-3 (amended 2026-12-05): a dispatch parked on an unkeyed host ask holds its own process, never the
// thread that would send to it: a dispatch another thread sends that process waits in its mailbox, neither refused nor a
// self-wait, and runs once the parked one has ended.
#[test]
fn a_dispatch_another_thread_sends_a_process_parked_on_an_unkeyed_ask_waits_behind_it_and_then_runs() {
    use orbital_core_runtime::resumable::IoAnswer;
    let (kernel, store) = held_kernel();
    let first = parked(&kernel, "ASK");
    let (tx, rx) = std::sync::mpsc::channel();
    let second = std::thread::spawn({
        let kernel = kernel.clone();
        move || tx.send(kernel.program_turn().dispatch("Counter", None, "BUMP", Value::Null).map(|o| added(&o)).map_err(|e| format!("{e:?}"))).unwrap()
    });
    assert!(rx.recv_timeout(NOT_YET).is_err(), "the second dispatch ran while its process was parked");
    assert_eq!(finish(&kernel, &store, first, IoAnswer::Service(Ok(Value::Null))), vec![serde_json::json!(1)]);
    assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the second dispatch never ran once the first ended"), Ok(vec![serde_json::json!(2)]));
    second.join().unwrap();
}

// A dispatch started while a blocking host answers a parked dispatch's ask on the thread that drives it (an unkeyed
// `program/dispatch`) is a dispatch of its own: the parked one holds nothing it needs.
#[test]
fn a_dispatch_started_while_answering_a_parked_dispatchs_ask_in_place_runs_as_a_dispatch_of_its_own() {
    use orbital_core_runtime::resumable::{drive_asked, BlockingHost, IoAnswer, IoRequest};
    let (kernel, store) = held_kernel();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn({
        let kernel = kernel.clone();
        move || {
            let nested = std::cell::RefCell::new(None);
            let progress = kernel.program_turn().start_dispatch("Counter", None, "ASK", Value::Null, None, None).unwrap();
            let outcomes = drive_asked(&kernel, progress, &|ask, request| match request {
                IoRequest::CallService { .. } => {
                    *nested.borrow_mut() = Some(kernel.program_turn().answering(ask).dispatch("Counter", None, "READ", Value::Null).map(|o| added(&o)));
                    IoAnswer::Service(Ok(Value::Null))
                }
                other => BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
            });
            tx.send((nested.into_inner(), outcomes.map(|o| added(&o)).map_err(|e| format!("{e:?}")))).unwrap();
        }
    });
    let (nested, outer) = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the in-place nested dispatch waited behind the parked dispatch it answers");
    assert_eq!(nested.map(|n| n.map_err(|e| format!("{e:?}"))), Some(Ok(vec![serde_json::json!(0)])), "the nested dispatch ran before the asker's write");
    assert_eq!(outer, Ok(vec![serde_json::json!(1)]), "the asking dispatch finished after its answer");
}

#[test]
fn control_a_call_on_the_thread_that_parked_a_dispatch_runs_as_its_own_dispatch() {
    use orbital_core_runtime::resumable::IoAnswer;
    let (kernel, store) = held_kernel();
    let first = parked(&kernel, "ASK");
    let held = first.0.host_answering().expect("the parked dispatch holds its process as a raw run");
    let second = kernel.program_turn().answering(&held).dispatch("Counter", None, "BUMP", Value::Null).map(|o| added(&o));
    assert_eq!(second.expect("the call on the parking thread was refused"), vec![serde_json::json!(1)]);
    assert_eq!(finish(&kernel, &store, first, IoAnswer::Service(Ok(Value::Null))), vec![serde_json::json!(2)]);
}

#[test]
fn control_an_abandoned_parked_dispatch_releases_its_process() {
    let (kernel, _) = held_kernel();
    drop(parked(&kernel, "ASK"));
    assert_eq!(added(&kernel.program_turn().dispatch("Counter", None, "BUMP", Value::Null).unwrap()), vec![serde_json::json!(1)]);
}

#[test]
fn a_keyed_asks_completion_runs_as_its_own_dispatch_after_the_asking_dispatch_commits() {
    use orbital_core_runtime::os_host::completion::OsCompletionSink;
    use orbital_core_runtime::resumable::IoAnswer;
    let gate = Gate::new();
    let (kernel, store) = held_kernel();
    let (sink, seen) = completion_sink(&kernel, &store, &gate);
    // A completion exists only once its key is deferred: the host registers the key before it answers (DispatchScope),
    // so it arrives with the keyed ask outstanding, never while the asker is still on an earlier row ask.
    let asking = parked_on_keyed_call(&kernel, &store);
    // The host completes the key it was handed: the kernel's host key for the program's "k1" (EXEC-QUEUE-10).
    let host_key = asking
        .1
        .iter()
        .find_map(|p| match &p.request {
            orbital_core_runtime::resumable::IoRequest::CallService { key: Some(key), .. } => {
                Some(key.clone())
            }
            _ => None,
        })
        .expect("the keyed call");
    assert_eq!(
        orbital_core_runtime::resumable::program_call_key(&host_key),
        "k1"
    );
    booked(&sink, &host_key, &counter_site());
    let completion = std::thread::spawn({
        let sink = sink.clone();
        move || sink.complete(&counter_site(), &host_key, Ok(Value::Null))
    });
    std::thread::sleep(NOT_YET);
    assert!(seen.lock().unwrap().is_empty(), "the completion ran while its asking dispatch was parked");
    let first = finish(&kernel, &store, asking, IoAnswer::ServiceDeferred);
    assert_eq!(first, vec![serde_json::json!(1)]);
    completion.join().unwrap();
    assert_eq!(told(&seen, 1), vec![serde_json::json!(1)]);
}

// A keyed `program/dispatch` (EXEC-CONC-0, R-a): the asking dispatch commits, the input runs as a dispatch of its own
// behind it, then the completion runs as a third dispatch to the asker. An unkeyed one answered in place while the asker is
// parked is a dispatch of its own: the asker holds only its process.

/// The host half of `program/dispatch`: dispatches the address on the same kernel, a dispatch of its own whether it is
/// answered in place or deferred.
struct Nested {
    kernel: Arc<RuntimeKernel>,
}

impl Nested {
    fn dispatch(kernel: &RuntimeKernel, args: &[Value], asker: &orbital_core_runtime::resumable::Asker) -> Result<Value, orbital_core_runtime::effects::SubstrateFailure> {
        let address = args[0].as_str().expect("a qualified address").to_string();
        let event = address.rsplit('.').next().expect("an event").to_string();
        kernel
            .asked_turn(asker).dispatch("Target", None, &event, args[1].clone())
            .map(|outcomes| {
                let response = orbital_core_runtime::effects::response::EventResponse::from_process_results(&outcomes, "Target", &event);
                from_json_value(&serde_json::to_value(&response).expect("a response serializes")).expect("a response is a value")
            })
            .map_err(|e| orbital_core_runtime::effects::SubstrateFailure { message: e.to_string(), errors: Vec::new() })
    }
}

impl orbital_core_runtime::effects::SubstrateHandler for Nested {
    fn run(&self, op: &str, args: &[Value]) -> Result<Value, orbital_core_runtime::effects::SubstrateFailure> {
        self.run_as(&orbital_core_runtime::resumable::Asker::default(), op, args)
    }

    fn run_as(&self, asker: &orbital_core_runtime::resumable::Asker, op: &str, args: &[Value]) -> Result<Value, orbital_core_runtime::effects::SubstrateFailure> {
        assert_eq!(op, "program/dispatch");
        Self::dispatch(&self.kernel, args, asker)
    }
}

type Done = std::sync::Mutex<std::sync::mpsc::Sender<(String, Vec<String>)>>;

struct Asking {
    kernel: Arc<RuntimeKernel>,
    _nested: Arc<Nested>,
    sink: Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>,
    completions: std::sync::mpsc::Receiver<(String, Vec<String>)>,
}

fn asking_kernel(keyed: bool) -> Asking {
    use orbital_core_runtime::os_host::completion::KernelCompletionSink;
    let mut options = serde_json::json!({ "emit": { "success": "X_DONE", "failure": "X_FAILED" } });
    if keyed {
        options["key"] = serde_json::json!("k1");
    }
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "asking",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Tally", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 },
                { "name": "got", "type": "string" }, { "name": "answered", "type": "boolean", "default": false }] },
            "traits": [{
                "name": "Asker", "linkedEntity": "Tally",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", "Main.Target.HIT", {}, options]] },
                        { "from": "idle", "to": "done", "event": "X_DONE", "effects": [["set", "@entity.got", "@payload.key"], ["set", "@entity.answered", "@payload.value.ok"]] },
                        { "from": "idle", "to": "failed", "event": "X_FAILED", "effects": [["set", "@entity.got", "@payload.error"]] }
                    ]
                }
            }, {
                "name": "Target", "linkedEntity": "Tally",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "HIT", "name": "Hit", "input": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "HIT", "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }]
                }
            }]
        }]
    })))
    .unwrap();
    let config = orbital_core_runtime::config::KernelConfig {
        substrate_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::SubstrateHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).unwrap();
    let nested = Arc::new(Nested { kernel: kernel.clone() });
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(
        orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_substrate(Some(nested.clone() as Arc<dyn orbital_core_runtime::effects::SubstrateHandler>))
        .with_substrate_later(Some({
            let kernel = kernel.clone();
            Arc::new(move |_: &str, args: &[Value], asker: &orbital_core_runtime::resumable::Asker| {
                let (kernel, args, asker) = (kernel.clone(), args.to_vec(), asker.clone());
                Box::new(move || Nested::dispatch(&kernel, &args, &asker)) as orbital_core_runtime::native_host::SubstrateWork
            }) as Arc<orbital_core_runtime::native_host::SubstrateLater>
        })),
    );
    let (tx, completions) = std::sync::mpsc::channel();
    let done: Done = std::sync::Mutex::new(tx);
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        native,
        Arc::new(move |_: &orbital_core_runtime::resumable::CallSite, event: &str, _: &orbital_core_base::value::Value, _: Option<&str>, result: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {
            let ran = result.unwrap().iter().filter(|(_, r)| r.executed).map(|(t, _)| t.clone()).collect();
            done.lock().unwrap().send((event.to_string(), ran)).unwrap();
        }),
    ));
    handles.completions.set_sink(sink.clone());
    Asking { kernel, _nested: nested, sink, completions }
}

/// `GO` run to its end by the host, the host answering for `GO`'s turn: the traits and events it ran itself.
fn go(asking: &Asking) -> Vec<(String, String)> {
    use orbital_core_runtime::resumable::Progress;
    let Progress::Await { continuation, requests } = asking.kernel.program_turn().start_dispatch("Asker", None, "GO", Value::Null, None, None).unwrap() else {
        panic!("GO did not ask its host");
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn({
        let sink = asking.sink.clone();
        move || {
            let outcomes = sink.drive(Progress::Await { continuation, requests });
            let ran: Vec<(String, String)> = outcomes
                .unwrap()
                .iter()
                .filter(|(_, r)| r.executed)
                .map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default()))
                .collect();
            tx.send(ran).unwrap();
        }
    });
    rx.recv_timeout(std::time::Duration::from_secs(5)).expect("GO's dispatch hung")
}

fn tally(kernel: &RuntimeKernel) -> (String, serde_json::Value, serde_json::Value) {
    let snapshot = kernel.program_turn().snapshot_trait("Asker", None);
    let target = serde_json::to_value(&kernel.program_turn().snapshot_trait("Target", None).entity).unwrap();
    (snapshot.state, serde_json::to_value(&snapshot.entity).unwrap(), target["n"].clone())
}

#[test]
fn a_keyed_program_dispatch_runs_after_the_asking_dispatch_commits_and_its_completion_after_it() {
    let asking = asking_kernel(true);
    let ran = go(&asking);
    assert_eq!(ran, vec![("Asker".to_string(), "GO".to_string())], "GO committed alone: no nested input, no completion");
    let (event, completion_ran) = asking.completions.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
    assert_eq!(event, "X_DONE");
    assert_eq!(completion_ran, vec!["Asker".to_string()]);
    let (state, entity, hits) = tally(&asking.kernel);
    assert_eq!(state, "done");
    assert_eq!(entity["got"], "k1", "the completion echoes the ask's key");
    assert_eq!(entity["answered"], true, "the completion carries the input's own answer, so the input ran first");
    assert_eq!(hits, 1.0, "the input ran once");
}

/// A service that holds each call until the test lets it answer, and says when one is in flight.
struct HeldService {
    entered: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl orbital_core_runtime::effects::ServiceHandler for HeldService {
    fn call(&self, _: &str, _: &str, _: &Value, _: Option<&str>, _: Option<&orbital_core_runtime::effects::ServiceCaller>) -> Result<Value, String> {
        self.entered.lock().unwrap().send(()).unwrap();
        self.release.lock().unwrap().recv().unwrap();
        Ok(from_json_value(&serde_json::json!({ "ok": true })).unwrap())
    }

    fn cancel(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// `asking_kernel(true)`'s twin for `call-service` (G-ORBITAL-CORE-040): `GO` asks a keyed, routed service the host runs on a
/// worker; its `entered` fires when the service is in flight and `release` lets it answer.
fn asking_service_kernel() -> (Asking, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    use orbital_core_runtime::os_host::completion::KernelCompletionSink;
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "asking-service",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Tally", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 },
                { "name": "got", "type": "string" }, { "name": "answered", "type": "boolean", "default": false }] },
            "traits": [{
                "name": "Asker", "linkedEntity": "Tally",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["call-service", "svc", "m", {}, { "key": "k1", "emit": { "success": "X_DONE", "failure": "X_FAILED" } }]] },
                        { "from": "idle", "to": "done", "event": "X_DONE", "effects": [["set", "@entity.got", "@payload.key"], ["set", "@entity.answered", "@payload.value.ok"]] },
                        { "from": "idle", "to": "failed", "event": "X_FAILED", "effects": [["set", "@entity.got", "@payload.error"]] }
                    ]
                }
            }, {
                "name": "Target", "linkedEntity": "Tally",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] }
            }]
        }]
    })))
    .unwrap();
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).unwrap();
    let nested = Arc::new(Nested { kernel: kernel.clone() });
    let (entered, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release) = std::sync::mpsc::channel();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(
        orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_service(Some(Arc::new(HeldService { entered: std::sync::Mutex::new(entered), release: std::sync::Mutex::new(release) }) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>)),
    );
    let (tx, completions) = std::sync::mpsc::channel();
    let done: Done = std::sync::Mutex::new(tx);
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        native,
        Arc::new(move |_: &orbital_core_runtime::resumable::CallSite, event: &str, _: &orbital_core_base::value::Value, _: Option<&str>, result: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {
            let ran = result.unwrap().iter().filter(|(_, r)| r.executed).map(|(t, _)| t.clone()).collect();
            done.lock().unwrap().send((event.to_string(), ran)).unwrap();
        }),
    ));
    handles.completions.set_sink(sink.clone());
    (Asking { kernel, _nested: nested, sink, completions }, entered_rx, release_tx)
}

#[test]
fn a_keyed_service_call_runs_after_the_asking_dispatch_commits_and_its_completion_after_it() {
    let (asking, entered, release) = asking_service_kernel();
    let ran = go(&asking);
    assert_eq!(ran, vec![("Asker".to_string(), "GO".to_string())], "GO committed alone, before its service answered");
    entered.recv_timeout(std::time::Duration::from_secs(5)).expect("the service call was in flight on a worker when GO ended");
    assert!(asking.completions.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "the completion ran before the service answered");
    release.send(()).unwrap();
    let (event, completion_ran) = asking.completions.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
    assert_eq!(event, "X_DONE");
    assert_eq!(completion_ran, vec!["Asker".to_string()]);
    let (state, entity, _) = tally(&asking.kernel);
    assert_eq!(state, "done");
    assert_eq!(entity["got"], "k1", "the completion echoes the ask's key");
    assert_eq!(entity["answered"], true, "the completion carries the service's own answer");
}

// EXEC-CONC-3 (amended 2026-12-05): the unkeyed ask's host answers it from the thread that holds the asker, and the input it
// dispatches to the asker's own process is admitted beside the parked asker, as a call: it runs, the answer comes back, and
// GO ends on its success route, never hangs.
#[test]
fn an_unkeyed_program_dispatch_answered_for_its_parked_asker_runs_beside_it() {
    let asking = asking_kernel(false);
    let ran = go(&asking);
    assert!(!ran.is_empty(), "GO did not end: {ran:?}");
    let (state, entity, hits) = tally(&asking.kernel);
    assert_eq!(state, "done", "the input's answer reaches the asker's success route: {entity}");
    assert_eq!(hits, serde_json::json!(1), "the input ran once: {entity}");
}

// A keyed substrate stream (EXEC-QUEUE-13): each item the host's source yields arrives as the call's `onMessage` event, in
// order, until `cancel-call` drops the key; an unkeyed subscribe is answered in place, and this host refuses it.

struct Streams;

impl orbital_core_runtime::effects::SubstrateHandler for Streams {
    fn run(&self, op: &str, _: &[Value]) -> Result<Value, orbital_core_runtime::effects::SubstrateFailure> {
        Err(orbital_core_runtime::effects::SubstrateFailure {
            message: format!("{op} streams to its onMessage route: give it a key"),
            errors: Vec::new(),
        })
    }
}

struct Live {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>,
    feed: std::sync::mpsc::Sender<Value>,
    delivered: std::sync::mpsc::Receiver<(String, serde_json::Value)>,
}

fn live_kernel() -> Live {
    use orbital_core_runtime::os_host::completion::StreamPoll;
    live_kernel_over(
        |receiver| {
            Box::new(move || match receiver.try_recv() {
                Ok(item) => StreamPoll::Item(item),
                Err(std::sync::mpsc::TryRecvError::Empty) => StreamPoll::Waiting,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => StreamPoll::Ended,
            })
        },
        std::time::Duration::ZERO,
    )
}

fn live_kernel_over(
    source: impl FnOnce(std::sync::mpsc::Receiver<Value>) -> orbital_core_runtime::native_host::SubstrateSource + Send + 'static,
    reading: std::time::Duration,
) -> Live {
    use orbital_core_runtime::os_host::completion::KernelCompletionSink;
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "live",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Feed", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }, { "name": "error", "type": "string" }] },
            "traits": [{
                "name": "Watch", "linkedEntity": "Feed",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/live", {}, { "key": "live", "emit": { "onMessage": "ITEM", "failure": "LIVE_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "OPEN_UNKEYED", "effects": [["program/live", {}, { "emit": { "onMessage": "ITEM", "failure": "LIVE_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "STOP", "effects": [["cancel-call", "live"]] },
                        { "from": "idle", "to": "idle", "event": "ITEM", "effects": [["set", "@entity.count", ["+", "@entity.count", 1]]] },
                        { "from": "idle", "to": "idle", "event": "LIVE_FAILED", "effects": [["set", "@entity.error", "@payload.error"]] }
                    ]
                }
            }]
        }]
    })))
    .unwrap();
    let config = orbital_core_runtime::config::KernelConfig {
        substrate_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::SubstrateHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).unwrap();
    let (feed, receiver) = std::sync::mpsc::channel::<Value>();
    let source = std::sync::Mutex::new(Some((source, receiver)));
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(
        orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_substrate(Some(Arc::new(Streams) as Arc<dyn orbital_core_runtime::effects::SubstrateHandler>))
        .with_substrate_streams(Some(Arc::new(move |op: &str, _: &[Value]| {
            let (make, receiver) = source.lock().unwrap().take().filter(|_| op == "program/live")?;
            Some(make(receiver))
        }) as Arc<orbital_core_runtime::native_host::SubstrateStreams>)),
    );
    let (tx, delivered) = std::sync::mpsc::channel();
    let done = std::sync::Mutex::new(tx);
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        native,
        Arc::new(move |_: &orbital_core_runtime::resumable::CallSite, event: &str, _: &orbital_core_base::value::Value, _: Option<&str>, result: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {
            let payload = result.unwrap().first().map(|(_, r)| serde_json::to_value(&*r.payload).unwrap()).unwrap_or_default();
            std::thread::sleep(reading);
            let _ = done.lock().unwrap().send((event.to_string(), payload));
        }),
    ));
    handles.completions.set_sink(sink.clone());
    Live { kernel, sink, feed, delivered }
}

fn send_live(live: &Live, event: &str) {
    let started = live.kernel.program_turn().start_dispatch("Watch", None, event, Value::Null, None, None).unwrap();
    live.sink.drive(started).unwrap();
}

fn live_item(n: f64) -> Value {
    Value::Object([("n".into(), Value::Number(n))].into_iter().collect())
}

fn watch(kernel: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Watch", None).entity).unwrap()
}

#[test]
fn a_keyed_stream_delivers_each_item_to_its_message_route_in_order_until_cancelled() {
    let live = live_kernel();
    send_live(&live, "OPEN");
    live.feed.send(live_item(1.0)).unwrap();
    orbital_core_runtime::os_host::stream_pump::wake_streams();
    live.feed.send(live_item(2.0)).unwrap();
    orbital_core_runtime::os_host::stream_pump::wake_streams();
    let wait = std::time::Duration::from_secs(5);
    let first = live.delivered.recv_timeout(wait).expect("the first item arrived");
    let second = live.delivered.recv_timeout(wait).expect("the second item arrived");
    assert_eq!((first.0.as_str(), first.1["value"]["n"].clone(), first.1["key"].clone()), ("ITEM", serde_json::json!(1.0), serde_json::json!("live")));
    assert_eq!((second.0.as_str(), second.1["value"]["n"].clone()), ("ITEM", serde_json::json!(2.0)), "in the order the source yielded them");
    send_live(&live, "STOP");
    // A cancelled stream may already have dropped its source; either way nothing more is delivered.
    let _ = live.feed.send(live_item(3.0));
    orbital_core_runtime::os_host::stream_pump::wake_streams();
    assert!(live.delivered.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "cancel-call stopped the stream");
    assert_eq!(watch(&live.kernel)["count"].as_f64(), Some(2.0));
}

// EXEC-CONC-16, G-ORBITAL-CORE-312: a source that always has an item is asked for the next only once its reader has run the last, so a
// slow reader holds at most one item it has not taken and the owner's mailbox never fills.
#[test]
fn a_stream_whose_source_always_has_an_item_makes_the_next_only_once_its_reader_ran_the_last() {
    use orbital_core_runtime::os_host::completion::StreamPoll;
    let made = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = made.clone();
    let live = live_kernel_over(
        move |_| {
            Box::new(move || {
                let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                StreamPoll::Item(live_item(n as f64))
            })
        },
        std::time::Duration::from_millis(40),
    );
    send_live(&live, "OPEN");
    let wait = std::time::Duration::from_secs(5);
    for read in 1..=4usize {
        let (event, payload) = live.delivered.recv_timeout(wait).expect("the next item arrived");
        assert_eq!((event.as_str(), payload["value"]["n"].clone()), ("ITEM", serde_json::json!(read as f64)), "in order");
        let ahead = made.load(std::sync::atomic::Ordering::SeqCst) - read;
        assert!(ahead <= 1, "the source made {ahead} items past the {read} its reader ran");
    }
    send_live(&live, "STOP");
}

#[test]
fn control_an_unkeyed_subscribe_is_answered_in_place_and_refused() {
    let live = live_kernel();
    send_live(&live, "OPEN_UNKEYED");
    live.feed.send(live_item(1.0)).unwrap();
    orbital_core_runtime::os_host::stream_pump::wake_streams();
    assert!(live.delivered.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "no stream was opened");
    let entity = watch(&live.kernel);
    assert!(entity["error"].as_str().unwrap_or_default().contains("give it a key"), "{entity}");
    assert_eq!(entity["count"].as_f64().unwrap_or(0.0), 0.0, "no item arrived");
}

fn two_listener_schema() -> OrbitalSchema {
    let target = |name: &str, mapping: serde_json::Value| {
        serde_json::json!({
            "name": name,
            "linkedEntity": "Item",
            "listens": [{ "event": "SAVE", "triggers": "DO_SAVE", "source": { "kind": "trait", "trait": "Source" }, "payloadMapping": mapping }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "DO_SAVE", "effects": [["set", "@entity.id", "@payload.id"]] }]
            }
        })
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Source", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE" }] } },
                target("TargetA", serde_json::Value::Null),
                target("TargetB", serde_json::Value::Null),
                target("Mapped", serde_json::json!({ "id": "@payload.id" }))
            ]
        }]
    })))
    .unwrap()
}

#[test]
fn listeners_of_one_delivery_keep_one_shared_payload_in_their_outcomes() {
    let kernel = kernel_with(two_listener_schema());
    let payload: Value = from_json_value(&(serde_json::json!({ "id": "abc123", "rows": [1, 2, 3] }))).unwrap();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Source", Some("row-1"), "SAVE", payload).unwrap();
    let of = |name: &str| &outcomes.iter().find(|(t, _)| t == name).unwrap_or_else(|| panic!("{name} should fire")).1;
    assert!(Arc::ptr_eq(&of("TargetA").payload, &of("TargetB").payload), "bare listeners share the delivered payload, never a copy each");
    assert!(!Arc::ptr_eq(&of("TargetA").payload, &of("Mapped").payload), "control: a mapped listener holds its own payload");
    assert_eq!(serde_json::to_value(&*of("Mapped").payload).unwrap()["id"], "abc123");
}

// G-ORB-516: an unkeyed substrate read made by one trait is answered while another trait's keyed `behavior/dependencies`
// read is still in flight, and the keyed read settles after it.

struct Gated {
    entered: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl orbital_core_runtime::effects::SubstrateHandler for Gated {
    fn run(&self, op: &str, _: &[Value]) -> Result<Value, orbital_core_runtime::effects::SubstrateFailure> {
        if op == "behavior/dependencies" {
            self.entered.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
        }
        Ok(Value::string(op))
    }
}

struct Reading {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>,
    entered: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    completions: std::sync::mpsc::Receiver<String>,
}

fn reading_kernel() -> Reading {
    use orbital_core_runtime::os_host::completion::KernelCompletionSink;
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "reading",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Tally", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "deps", "type": "string" }, { "name": "source", "type": "string" }] },
            "traits": [{
                "name": "Constellation", "linkedEntity": "Tally",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "KINDS_READY", "effects": [["behavior/dependencies", "p", { "key": "deps", "emit": { "success": "DEPS_DONE", "failure": "DEPS_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "DEPS_DONE", "effects": [["set", "@entity.deps", "@payload.value"]] },
                        { "from": "idle", "to": "idle", "event": "DEPS_FAILED", "effects": [["set", "@entity.deps", "@payload.error"]] }
                    ]
                }
            }, {
                "name": "Loader", "linkedEntity": "Tally",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["behavior/source", "p", { "emit": { "success": "SRC_DONE", "failure": "SRC_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "SRC_DONE", "effects": [["set", "@entity.source", "@payload.value"]] },
                        { "from": "idle", "to": "idle", "event": "SRC_FAILED", "effects": [["set", "@entity.source", "@payload.error"]] }
                    ]
                }
            }]
        }]
    })))
    .unwrap();
    let config = orbital_core_runtime::config::KernelConfig {
        substrate_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::SubstrateHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).unwrap();
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(
        orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_substrate(Some(Arc::new(Gated { entered: std::sync::Mutex::new(entered_tx), release: std::sync::Mutex::new(release_rx) }) as Arc<dyn orbital_core_runtime::effects::SubstrateHandler>)),
    );
    let (tx, completions) = std::sync::mpsc::channel();
    let done = std::sync::Mutex::new(tx);
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        native,
        Arc::new(move |_: &orbital_core_runtime::resumable::CallSite, event: &str, _: &orbital_core_base::value::Value, _: Option<&str>, result: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {
            result.unwrap();
            done.lock().unwrap().send(event.to_string()).unwrap();
        }),
    ));
    handles.completions.set_sink(sink.clone());
    Reading { kernel, sink, entered, release, completions }
}

fn send_to(reading: &Reading, trait_name: &str, event: &str) {
    let started = reading.kernel.program_turn().start_dispatch(trait_name, None, event, Value::Null, None, None).unwrap();
    reading.sink.drive(started).unwrap();
}

fn tally_of(reading: &Reading, trait_name: &str) -> serde_json::Value {
    serde_json::to_value(&reading.kernel.program_turn().snapshot_trait(trait_name, None).entity).unwrap()
}

#[test]
fn an_unkeyed_substrate_read_completes_while_a_keyed_dependencies_read_is_in_flight() {
    let reading = reading_kernel();
    send_to(&reading, "Constellation", "KINDS_READY");
    let wait = std::time::Duration::from_secs(5);
    reading.entered.recv_timeout(wait).expect("the keyed read is in flight");
    let (tx, answered) = std::sync::mpsc::channel();
    std::thread::spawn({
        let (kernel, sink) = (reading.kernel.clone(), reading.sink.clone());
        move || {
            let started = kernel.program_turn().start_dispatch("Loader", None, "LOAD", Value::Null, None, None).unwrap();
            sink.drive(started).unwrap();
            tx.send(()).unwrap();
        }
    });
    answered.recv_timeout(wait).expect("LOAD hung behind the keyed read");
    assert_eq!(tally_of(&reading, "Loader")["source"], "behavior/source", "the unkeyed read was answered");
    assert_eq!(tally_of(&reading, "Constellation")["deps"], serde_json::Value::Null, "the keyed read has not settled yet");
    reading.release.send(()).unwrap();
    assert_eq!(reading.completions.recv_timeout(wait).expect("the keyed read settles"), "DEPS_DONE");
    assert_eq!(tally_of(&reading, "Constellation")["deps"], "behavior/dependencies");
}

// A keyed `call-service` the host answers with an error at once takes its failure route in the same dispatch.
#[test]
fn a_keyed_call_the_host_refuses_at_once_takes_its_failure_route() {
    use orbital_core_runtime::resumable::{drive_blocking, BlockingHost, IoAnswer, IoRequest};
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "calls", "typeContractVersion": 1, "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
            "traits": [{ "name": "Panel", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }], "transitions": [
                    { "from": "loading", "to": "loading", "event": "GO", "effects": [["call-service", "registry", "handles", {}, { "key": "k1", "emit": { "success": "LOADED", "failure": "FAILED" } }]] },
                    { "from": "loading", "to": "ready", "event": "LOADED", "effects": [["set", "@entity.seen", "loaded"]] },
                    { "from": "loading", "to": "ready", "event": "FAILED", "effects": [["set", "@entity.seen", "failed"]] }] } }]
        }]
    })))
    .unwrap();
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).unwrap();
    let progress = kernel.program_turn().start_dispatch("Panel", None, "GO", Value::Null, None, None).unwrap();
    drive_blocking(&kernel, progress, &|request| match request {
        IoRequest::CallService { .. } => IoAnswer::Service(Err("Integration not configured: registry.handles".to_string())),
        other => BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
    })
    .unwrap();
    assert_eq!(kernel.program_turn().snapshot_trait("Panel", None).state, "ready");
}

// The same on a kernel built with no service answerer (the served host's): the call still fails on its route.
#[test]
fn a_keyed_call_on_a_kernel_with_no_service_answerer_takes_its_failure_route() {
    use orbital_core_runtime::resumable::{drive_blocking, BlockingHost, IoAnswer, IoRequest};
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "calls", "typeContractVersion": 1, "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
            "traits": [{ "name": "Panel", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }], "transitions": [
                    { "from": "loading", "to": "loading", "event": "GO", "effects": [["call-service", "registry", "handles", {}, { "key": "k1", "emit": { "success": "LOADED", "failure": "FAILED" } }]] },
                    { "from": "loading", "to": "ready", "event": "LOADED", "effects": [["set", "@entity.seen", "loaded"]] },
                    { "from": "loading", "to": "ready", "event": "FAILED", "effects": [["set", "@entity.seen", "failed"]] }] } }]
        }]
    })))
    .unwrap();
    let config = orbital_core_runtime::config::KernelConfig::default();
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).unwrap();
    let progress = kernel.program_turn().start_dispatch("Panel", None, "GO", Value::Null, None, None).unwrap();
    drive_blocking(&kernel, progress, &|request| match request {
        IoRequest::CallService { .. } => IoAnswer::Service(Err("Integration not configured: registry.handles".to_string())),
        other => BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
    })
    .unwrap();
    assert_eq!(kernel.program_turn().snapshot_trait("Panel", None).state, "ready");
}

fn bump_site() -> orbital_core_runtime::resumable::CallSite {
    orbital_core_runtime::resumable::CallSite {
        emit: orbital_core_runtime::resumable::CallRoutes { success: Some("BUMP".to_string()), ..Default::default() },
        ..counter_site()
    }
}

fn tally_n(kernel: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Counter", None).entity).unwrap()["n"].clone()
}

#[test]
fn a_sink_parking_completions_holds_each_for_a_lolo_kernel_and_runs_nothing() {
    use orbital_core_runtime::os_host::completion::OsCompletionSink;
    let gate = Gate::new();
    let (kernel, store) = held_kernel();
    let (sink, seen) = completion_sink(&kernel, &store, &gate);
    sink.park_completions();
    booked(&sink, "k9", &bump_site());
    sink.complete(&bump_site(), "k9", Ok(Value::Null));
    let parked = parked_n(&sink, 1);
    assert!(seen.lock().unwrap().is_empty(), "a parked completion is told as done");
    assert_eq!(tally_n(&kernel), serde_json::Value::Null, "a parked completion ran natively: the trait was touched");
    assert_eq!(parked.len(), 1);
    assert_eq!((parked[0].event.as_str(), parked[0].key.as_str(), parked[0].site.trait_name.as_str()), ("BUMP", "k9", "Counter"));
    assert!(take_offered(&sink).is_empty(), "a parked completion is handed over once");
}

#[test]
fn control_a_sink_not_parking_runs_the_completion_natively() {
    use orbital_core_runtime::os_host::completion::OsCompletionSink;
    let gate = Gate::new();
    let (kernel, store) = held_kernel();
    let (sink, seen) = completion_sink(&kernel, &store, &gate);
    booked(&sink, "k9", &bump_site());
    sink.complete(&bump_site(), "k9", Ok(Value::Null));
    assert_eq!(told(&seen, 1), vec![serde_json::json!(1)]);
    assert!(take_offered(&sink).is_empty());
}

#[test]
fn a_parked_completion_finished_by_its_runner_is_told_as_a_dispatched_one() {
    use orbital_core_runtime::os_host::completion::OsCompletionSink;
    let gate = Gate::new();
    let (kernel, store) = held_kernel();
    let (sink, seen) = completion_sink(&kernel, &store, &gate);
    sink.park_completions();
    booked(&sink, "k9", &bump_site());
    sink.complete(&bump_site(), "k9", Ok(Value::Null));
    let parked = parked_n(&sink, 1).remove(0);
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Counter", None, &parked.event, parked.payload.clone()).unwrap();
    sink.finish_parked(&parked, Ok(outcomes));
    assert_eq!(told(&seen, 1), vec![serde_json::json!(1)]);
}
