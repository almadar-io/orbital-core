// EXEC-QUEUE-9 (owner 2026-11-12, G-ORB-325): an envelope carries the emit its listener heard, and the receiving kernel
// judges that listener's `when` guard against it before it dispatches, as it would a local listen.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::envelope::{DeliverRefusal, DeliverRefusalKind, Envelope, EnvelopeListen, EnvelopeVerdict, InstanceRef};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::{json, Value as Json};

fn kernel() -> std::sync::Arc<RuntimeKernel> {
    kernel_mapping(Json::Null)
}

fn kernel_mapping(with: Json) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Sender", "linkedEntity": "Note", "emits": [{ "event": "PING" }], "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", { "n": 1 }]] }]
                } },
                { "name": "Receiver", "linkedEntity": "Note",
                  "listens": [{ "event": "PING", "triggers": "RECEIVE", "guard": ["=", "@payload.n", 1], "payloadMapping": with, "source": { "kind": "trait", "trait": "Sender" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                    "transitions": [{ "from": "idle", "to": "heard", "event": "RECEIVE" }]
                  } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn envelope(id: &str, heard: Option<Json>) -> Envelope {
    Envelope {
        id: id.into(),
        from: InstanceRef { instance: "api".into(), orbital: "Main".into(), trait_name: Some("Sender".into()) },
        to: InstanceRef { instance: "web".into(), orbital: "Main".into(), trait_name: Some("Receiver".into()) },
        event: "RECEIVE".into(),
        payload: from_json_value(&json!({})).unwrap(),
        causal_id: "c".into(),
        hop: 1,
        seq: 0,
        listen: heard.map(|payload| EnvelopeListen { event: "PING".into(), payload: from_json_value(&payload).unwrap() }),
    }
}

#[test]
fn a_listener_whose_guard_fails_on_the_heard_emit_takes_the_envelope_and_runs_nothing() {
    let kernel = kernel();
    assert_eq!(kernel.program_turn().post_envelope(envelope("e1", Some(json!({ "n": 2 })))).wait(), EnvelopeVerdict::Accepted);
    assert_ne!(kernel.program_turn().snapshot_trait("Receiver", None).state, "heard", "the receiver never ran");
}

/// The envelope a sender whose `with` failed sends: what was heard, and no payload.
fn unmapped(heard: Json) -> Envelope {
    let mut sent = envelope("e1", Some(heard));
    sent.payload = from_json_value(&Json::Null).unwrap();
    sent
}

#[test]
fn an_envelope_whose_listener_cannot_map_what_was_heard_is_rejected_by_name() {
    let kernel = kernel_mapping(json!({ "n": ["+", 1, "x"] }));
    assert_eq!(
        kernel.program_turn().post_envelope(unmapped(json!({ "n": 1 }))).wait(),
        EnvelopeVerdict::Rejected(DeliverRefusal { kind: DeliverRefusalKind::MappingFailed, id: "e1".into() })
    );
    assert_ne!(kernel.program_turn().snapshot_trait("Receiver", None).state, "heard");
}

#[test]
fn control_an_envelope_its_guard_refuses_is_taken_whatever_its_mapping() {
    let kernel = kernel_mapping(json!({ "n": ["+", 1, "x"] }));
    assert_eq!(kernel.program_turn().post_envelope(unmapped(json!({ "n": 2 }))).wait(), EnvelopeVerdict::Accepted);
}

#[test]
fn control_a_listener_whose_guard_passes_runs_its_trigger() {
    let kernel = kernel();
    assert_eq!(kernel.program_turn().post_envelope(envelope("e1", Some(json!({ "n": 1 })))).wait(), EnvelopeVerdict::Accepted);
    assert_eq!(kernel.program_turn().snapshot_trait("Receiver", None).state, "heard");
}

/// P-058 step 11 W13 (a routed unit is a kernel process): an envelope posted to a unit's kernel on the calling-thread
/// scheduler is a message of its program process, run before the post returns, and its verdict lands on the reply; the
/// same id posted again is the receiver's duplicate.
#[test]
fn a_posted_envelope_runs_as_a_message_of_the_units_program_process_on_the_calling_thread() {
    let kernel = std::sync::Arc::new(kernel());
    kernel.serve_here();
    let (seen, heard) = (std::sync::Arc::new(std::sync::Mutex::new(Vec::new())), std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
    let into = std::sync::Arc::clone(&seen);
    kernel.post_envelope(envelope("e1", Some(json!({ "n": 1 })))).when_ready(move |verdict| into.lock().unwrap().push(verdict));
    assert_eq!(*seen.lock().unwrap(), [EnvelopeVerdict::Accepted], "the verdict landed before the post returned");
    assert_eq!(kernel.program_turn().snapshot_trait("Receiver", None).state, "heard");
    let into = std::sync::Arc::clone(&heard);
    kernel.post_envelope(envelope("e1", Some(json!({ "n": 1 })))).when_ready(move |verdict| into.lock().unwrap().push(verdict));
    assert_eq!(*heard.lock().unwrap(), [EnvelopeVerdict::Duplicate]);
}

/// Control: on a kernel no host serves, a posted envelope is judged and run where it is, with the same verdict.
#[test]
fn control_a_posted_envelope_on_a_kernel_no_host_serves_runs_where_it_is() {
    let kernel = kernel();
    assert_eq!(kernel.post_envelope(envelope("e1", Some(json!({ "n": 1 })))).wait(), EnvelopeVerdict::Accepted);
    assert_eq!(kernel.program_turn().snapshot_trait("Receiver", None).state, "heard");
}
