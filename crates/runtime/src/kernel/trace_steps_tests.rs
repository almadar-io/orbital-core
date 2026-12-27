//! EXEC-DIST-14: a trace subscription that asks for `steps` sees each seed of a dispatch as the `program/step` request
//! that replays it; every other stream's items stay as they were.
use orbital_core_base::json_value::from_json_value;
use super::*;
use crate::entity_source::InMemoryEntityCache;

fn kernel() -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "Steps",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Page",
            "entity": { "name": "View", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
            "traits": [{
                "name": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }],
                    "transitions": [
                        { "from": "idle", "to": "saved", "event": "SAVE", "effects": [["set", "@entity.text", "@payload.text"]] },
                        { "from": "saved", "to": "saved", "event": "SAVE", "effects": [["set", "@entity.text", "@payload.text"]] }
                    ]
                }
            }]
        }]
    })))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

fn traced() -> (Arc<RuntimeKernel>, Arc<crate::dispatch_trace::TraceFeed>) {
    let kernel = kernel();
    let feed = Arc::new(crate::dispatch_trace::TraceFeed::default());
    kernel.set_dispatch_observer(Some(Arc::new(feed.observer())));
    feed.set_on(true);
    (kernel, feed)
}

fn save(kernel: &RuntimeKernel, text: &str) {
    kernel.program_turn().dispatch("Note", None, "SAVE", from_json_value(&serde_json::json!({ "text": text })).unwrap()).unwrap();
}

#[test]
fn off_an_unwanted_observer_is_never_asked_and_no_steps_are_held() {
    let kernel = kernel();
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counting = || {
        let asked = Arc::clone(&asked);
        Box::new(move || {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }) as Box<dyn Fn() -> bool + Send + Sync>
    };
    kernel.set_dispatch_observer(Some(Arc::new(crate::dispatch_trace::DispatchObserver {
        connect: Box::new(|_| {}),
        enabled: counting(),
        cost: counting(),
        steps: counting(),
        completed: Box::new(|_| panic!("nothing wants a record")),
    })));
    save(&kernel, "first");
    assert_eq!(kernel.settings.trace_switch.read(), (false, false));
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(kernel.trace_steps.lock().is_empty());
}

#[test]
fn a_definition_is_fingerprinted_once_and_only_for_a_trace() {
    let (kernel, feed) = traced();
    let held = |name: &str| kernel.program().facts.fingerprints.get(name).and_then(|slot| slot.get().cloned());
    let of = |name: &str| orbital_core_base::schema::trait_execution_fingerprint(&kernel.program().trait_definitions[name]).unwrap();
    let named = || feed.take()[0]["dispatch"]["outcomes"][0]["definitionFingerprint"].as_str().map(String::from);
    feed.set_on(false);
    save(&kernel, "first");
    assert_eq!(held("Note"), None, "nobody traces, so nothing is hashed");
    feed.set_on(true);
    save(&kernel, "second");
    assert_eq!(named(), Some(of("Note")));
    let slot = || kernel.program().facts.fingerprints["Note"].get().map(|kept| kept.as_ptr());
    let first = slot();
    assert!(first.is_some());
    save(&kernel, "third");
    assert_eq!((named(), slot()), (Some(of("Note")), first), "the next item reads what the first one hashed");

    let mut later = serde_json::to_value(&*kernel.program().trait_definitions["Note"]).unwrap();
    later["name"] = serde_json::json!("Later");
    let part: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "Part",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Second",
            "entity": { "name": "Other", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
            "traits": [later]
        }]
    }))
    .unwrap();
    kernel.register_schema(part).unwrap();
    kernel.program_turn().dispatch("Later", None, "SAVE", from_json_value(&serde_json::json!({ "text": "x" })).unwrap()).unwrap();
    assert_eq!(named(), Some(of("Later")), "a part registered later has its own");
}

#[test]
fn off_a_feed_turned_on_records_and_turned_off_clears_the_switch() {
    let (kernel, feed) = traced();
    feed.set_steps(true);
    assert_eq!(kernel.settings.trace_switch.read(), (true, false));
    save(&kernel, "first");
    assert_eq!(feed.take_views().len(), 1);
    assert_eq!(kernel.settings.trace_switch.read(), (true, false), "the dispatch released its steps");
    feed.set_on(false);
    assert_eq!(kernel.settings.trace_switch.read(), (false, false));
}

#[test]
fn off_a_consumer_gone_mid_dispatch_leaves_no_steps_held() {
    let kernel = kernel();
    let switch: Arc<std::sync::OnceLock<Arc<crate::dispatch_trace::TraceSwitch>>> = Arc::default();
    let connected = Arc::clone(&switch);
    let leaving = Arc::clone(&switch);
    kernel.set_dispatch_observer(Some(Arc::new(crate::dispatch_trace::DispatchObserver {
        connect: Box::new(move |switch| {
            switch.want(true);
            assert!(connected.set(switch).is_ok());
        }),
        enabled: Box::new(|| true),
        cost: Box::new(|| false),
        steps: Box::new(move || {
            leaving.get().expect("connected").want(false);
            true
        }),
        completed: Box::new(|_| panic!("the consumer left")),
    })));
    save(&kernel, "first");
    assert_eq!(kernel.settings.trace_switch.read(), (false, false));
    assert!(kernel.trace_steps.lock().is_empty());
}

#[test]
fn steps_a_stream_asking_for_steps_sees_each_seed_as_the_request_that_replays_it() {
    let (kernel, feed) = traced();
    feed.set_steps(true);
    save(&kernel, "first");
    save(&kernel, "second");
    let items = feed.take_views();
    assert_eq!(items.len(), 2);
    let first = items[0].steps.as_ref().expect("steps on: the dispatch carries its steps");
    assert_eq!(first.as_array().map(Vec::len), Some(1), "{first}");
    let request = &first[0]["request"];
    assert_eq!(request["orbital"], "Page");
    assert_eq!(request["trait"], "Note");
    assert_eq!(request["from"], "idle", "the state the seed stepped from");
    assert_eq!(request["event"], "SAVE");
    assert_eq!(request["payload"], serde_json::json!({ "text": "first" }));
    assert!(request["now"].as_f64().is_some_and(|now| now > 0.0), "the dispatch's stamp: {request}");
    assert!(first[0].get("entityId").is_none(), "a singleton seed names no row");
    let replayed: crate::program_machine::PlayRequest = serde_json::from_value(request.clone()).expect("a step is a program/step request");
    assert_eq!(replayed.play, crate::program_machine::Play::Event { event: "SAVE".into() });
    let second = items[1].steps.as_ref().expect("second dispatch stepped");
    assert_eq!(second[0]["request"]["from"], "saved", "each step names the state it started from");
}

#[test]
fn steps_control_without_steps_no_item_carries_them() {
    let (kernel, feed) = traced();
    save(&kernel, "first");
    let items = feed.take_views();
    assert_eq!(items.len(), 1);
    assert!(items[0].steps.is_none(), "steps off: nothing recorded");
    assert!(items[0].plain["dispatch"].get("steps").is_none());
}

#[test]
fn steps_control_the_plain_view_is_unchanged_when_steps_are_on() {
    let (plain_kernel, plain_feed) = traced();
    save(&plain_kernel, "same");
    let (stepped_kernel, stepped_feed) = traced();
    stepped_feed.set_steps(true);
    save(&stepped_kernel, "same");
    let plain = plain_feed.take_views().remove(0).plain;
    let stepped = stepped_feed.take_views().remove(0).plain;
    assert_eq!(plain, stepped, "a stream that did not ask for steps reads the same item");
}

#[test]
fn steps_control_a_feed_that_is_off_records_no_steps() {
    let kernel = kernel();
    let feed = Arc::new(crate::dispatch_trace::TraceFeed::default());
    kernel.set_dispatch_observer(Some(Arc::new(feed.observer())));
    feed.set_steps(true);
    save(&kernel, "first");
    assert!(feed.take_views().is_empty(), "a steps flag on a feed nobody reads records nothing");
}

#[test]
fn steps_a_singleton_seed_named_by_the_kernels_row_key_names_no_row() {
    let (kernel, feed) = traced();
    feed.set_steps(true);
    let payload = from_json_value(&serde_json::json!({ "text": "first" })).unwrap();
    kernel.program_turn().dispatch("Note", Some(crate::process_result::RUNTIME_SINGLETON), "SAVE", payload).unwrap();
    let items = feed.take_views();
    let steps = items[0].steps.as_ref().expect("steps on");
    assert!(steps[0].get("entityId").is_none(), "the browser names its singleton by the kernel's row key: {steps}");
}

#[test]
fn steps_control_a_keyed_seed_names_its_row() {
    let (kernel, feed) = traced();
    feed.set_steps(true);
    let payload = from_json_value(&serde_json::json!({ "text": "first" })).unwrap();
    kernel.program_turn().dispatch("Note", Some("n1"), "SAVE", payload).unwrap();
    let items = feed.take_views();
    let steps = items[0].steps.as_ref().expect("steps on");
    assert_eq!(steps[0]["entityId"], "n1");
}
