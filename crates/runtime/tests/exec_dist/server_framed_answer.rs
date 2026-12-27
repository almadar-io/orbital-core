// EXEC-DIST-16b: a browser-bound answer carries each SExpr-typed emit payload value as a framed blob, and decodes to the
// plain answer exactly.

use orbital_core_base::blobs::{blob_json, unframe, BLOB_MARKER};
use orbital_core_base::json_value::{from_json_value, js_json_string};
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use serde_json::{json, Value as Json};

fn server() -> EmbeddedServer {
    EmbeddedServer::new(from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Opener", "linkedEntity": "Item",
                "emits": [
                    { "event": "CLIENT", "payloadSchema": [
                        { "name": "guest", "type": "string", "required": true },
                        { "name": "program", "type": "SExpr", "required": true },
                        { "name": "header", "type": "object", "properties": [{ "name": "name", "type": "string" }] }] },
                    { "event": "NOTE", "payloadSchema": [{ "name": "text", "type": "string" }] }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [
                        ["emit", "CLIENT", { "guest": "g", "program": { "name": "guest", "orbitals": [{ "name": "نص" }] }, "header": { "name": "guest" } }],
                        ["emit", "NOTE", { "text": "hi" }]] }]
                }
            }]
        }]
    }))
    .unwrap(), crate::support::SCHEDULER)
    .unwrap()
}

fn go(server: &EmbeddedServer) -> EventResponse {
    let request = EventRequest {
        event: "GO".to_string(),
        target_trait: Some("Opener".to_string()),
        ..Default::default()
    };
    match server.start("Main", request).unwrap() {
        ServerProgress::Done(response) => response,
        _ => panic!("GO asks nothing"),
    }
}

/// The framed body's head with every blob put back in place of its marker.
fn decoded(body: &[u8]) -> (Json, usize) {
    let (head, blobs) = unframe(body).unwrap();
    let mut head: Json = orbital_core_base::json_value::program_from_json(head).unwrap();
    fn put_back(value: &mut Json, blobs: &[&[u8]]) {
        match value {
            Json::Object(fields) if fields.len() == 1 && fields.contains_key(BLOB_MARKER) => {
                let index = fields[BLOB_MARKER].as_u64().unwrap() as usize;
                *value = blob_json(blobs[index]).unwrap();
            }
            Json::Object(fields) => fields.values_mut().for_each(|v| put_back(v, blobs)),
            Json::Array(items) => items.iter_mut().for_each(|v| put_back(v, blobs)),
            _ => {}
        }
    }
    put_back(&mut head, &blobs);
    (head, blobs.len())
}

#[test]
fn an_sexpr_typed_emit_payload_value_rides_as_a_blob() {
    let server = server();
    let response = go(&server);
    let body = server.kernel().framed_answer(response.clone()).unwrap().1;
    let (head, blobs) = unframe(&body).unwrap();
    let head: Json = orbital_core_base::json_value::program_from_json(head).unwrap();
    let client = head["emittedEvents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "CLIENT")
        .unwrap();
    assert_eq!(client["payload"]["program"], json!({ (BLOB_MARKER): 0 }));
    assert_eq!(blobs.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Json>(blobs[0]).unwrap(),
        json!({ "name": "guest", "orbitals": [{ "name": "نص" }] })
    );
    assert_eq!(
        client["payload"]["header"],
        json!({ "name": "guest" }),
        "control: an object-typed field stays inline"
    );
    assert_eq!(client["payload"]["guest"], "g");
}

#[test]
fn a_part_the_program_holds_twice_rides_once_and_decodes_to_the_plain_answer() {
    use orbital_core_base::value::{Value, ValueMap};
    let server = server();
    let mut response = go(&server);
    let mut style = ValueMap::default();
    style.insert("fill".to_owned().into(), Value::String("#0d0f1e".to_owned().into()));
    let style = Value::object(style);
    let program = response
        .emitted_events
        .iter_mut()
        .find(|e| e.event == "CLIENT")
        .and_then(|e| e.payload.as_mut())
        .and_then(Value::as_object_mut)
        .unwrap();
    program.insert("program".to_owned().into(), Value::array(vec![style.clone(), Value::array(vec![style])]));
    let plain: Json = serde_json::from_str(&js_json_string(&response)).unwrap();
    let body = server.kernel().framed_answer(response.clone()).unwrap().1;
    let (_, blobs) = unframe(&body).unwrap();
    assert_eq!(String::from_utf8_lossy(blobs[0]).matches("#0d0f1e").count(), 1, "the part is written once");
    let (decoded, _) = decoded(&body);
    assert_eq!(decoded, plain);
}

#[test]
fn a_framed_answer_decodes_to_the_plain_answer() {
    let server = server();
    let response = go(&server);
    let plain: Json = serde_json::from_str(&js_json_string(&response)).unwrap();
    let (decoded, blobs) = decoded(&server.kernel().framed_answer(response.clone()).unwrap().1);
    assert_eq!(blobs, 1);
    assert_eq!(decoded, plain);
}

#[test]
fn control_an_answer_with_no_sexpr_typed_value_is_framed_with_no_blobs() {
    let server = server();
    let mut response = go(&server);
    response.emitted_events.retain(|e| e.event == "NOTE");
    let plain: Json = serde_json::from_str(&js_json_string(&response)).unwrap();
    let (decoded, blobs) = decoded(&server.kernel().framed_answer(response.clone()).unwrap().1);
    assert_eq!(blobs, 0);
    assert_eq!(decoded, plain);
}

/// G-ORBITAL-CORE-375: a record the answer holds in many places (a guest program a session row and its emits both
/// carry) is written once in the head, so the body stays the size of what the answer holds, and decodes to the plain
/// answer.
#[test]
fn a_record_the_head_holds_many_times_is_written_once_and_decodes_to_the_plain_answer() {
    use orbital_core_base::value::{Value, ValueMap};
    let server = server();
    let mut response = go(&server);
    let mut program = ValueMap::default();
    program.insert("orbitals".to_owned().into(), Value::array((0..2000).map(|n| Value::String(format!("orbital {n}").into())).collect::<Vec<_>>()));
    let program = Value::object(program);
    let header = response
        .emitted_events
        .iter_mut()
        .find(|e| e.event == "CLIENT")
        .and_then(|e| e.payload.as_mut())
        .and_then(Value::as_object_mut)
        .unwrap();
    header.insert("header".to_owned().into(), Value::array(vec![program.clone(); 400]));
    let plain_text = js_json_string(&response);
    let plain: Json = serde_json::from_str(&plain_text).unwrap();
    let body = server.kernel().framed_answer(response.clone()).unwrap().1;
    assert!(body.len() * 50 < plain_text.len(), "the head writes the record once: {} bytes against {} plain", body.len(), plain_text.len());
    assert_eq!(decoded(&body).0, plain);
}

#[test]
fn control_a_head_that_repeats_nothing_has_no_definition() {
    let server = server();
    let told = *go(&server).client_view.expect("an answer carries what its caller is told");
    let body = server.kernel().framed_answer(told).unwrap().1;
    let (head, _) = unframe(&body).unwrap();
    assert!(!String::from_utf8_lossy(head).contains("$def"), "{}", String::from_utf8_lossy(head));
}

#[test]
fn the_returned_head_is_the_head_the_body_carries_and_the_answer_is_byte_identical_each_time() {
    let server = server();
    let response = go(&server);
    let (head, body) = server.kernel().framed_answer(response.clone()).unwrap();
    let (written, _) = unframe(&body).unwrap();
    assert_eq!(written, orbital_core_base::json_value::js_json_bytes_with_repeats(&head).as_slice());
    assert_eq!(server.kernel().framed_answer(response).unwrap().1, body);
}

#[test]
fn control_a_different_answer_frames_different_bytes() {
    let server = server();
    let response = go(&server);
    let mut other = response.clone();
    other.emitted_events.retain(|e| e.event == "NOTE");
    assert_ne!(server.kernel().framed_answer(other).unwrap().1, server.kernel().framed_answer(response).unwrap().1);
}

#[test]
fn the_kernel_shapes_an_answer_as_asked() {
    use orbital_core_base::value::Value;
    let server = server();
    let response = go(&server);
    let Value::Object(framed) = server.kernel().shaped_answer(response.clone(), None, true).unwrap() else { panic!("a record") };
    assert!(framed.contains_key("framed") && !framed.contains_key("emittedEvents"), "framed: {framed:?}");
    let Value::Object(streamed) = server.kernel().shaped_answer(response.clone(), Some(Vec::new()), false).unwrap() else { panic!("a record") };
    assert!(streamed.contains_key("items") && streamed.contains_key("success"), "streamed: {streamed:?}");
    let Value::Object(plain) = server.kernel().shaped_answer(response, None, false).unwrap() else { panic!("a record") };
    assert!(!plain.contains_key("items") && !plain.contains_key("framed"), "control: {plain:?}");
}

#[test]
fn the_kernel_reads_what_a_host_is_asked() {
    use orbital_core_base::value::{Value, ValueMap};
    use orbital_core_runtime::kernel::request::{live_ask_options, RequestAsk, RowSetAsk};
    assert!(live_ask_options(&[Value::from("c1")]).is_err(), "options that are no record are refused");
    assert!(live_ask_options(&[]).unwrap().is_empty(), "control: none stated");

    let options = |framed: Value| ValueMap::from_iter([("orbital".into(), Value::from("Main")), ("event".into(), Value::from("GO")), ("framed".into(), framed)]);
    assert!(RequestAsk::read(&Value::Null, &options(Value::from("yes"))).is_err());
    let asked = RequestAsk::read(&Value::Null, &options(Value::Bool(true))).expect("control: a boolean flag");
    assert!(asked.framed && asked.orbital == "Main");

    let extra = Value::object(ValueMap::from_iter([("limit".into(), Value::from("1"))]));
    assert!(RowSetAsk::read(&[Value::Null, extra]).is_err(), "only clientId is an option");
    let named = Value::object(ValueMap::from_iter([("clientId".into(), Value::from("tab"))]));
    let args = [Value::Null, named];
    let ask = RowSetAsk::read(&args).expect("control: a client id");
    assert_eq!(ask.client.as_deref(), Some("tab"));
    assert!(ask.reference().is_err(), "a null is no reference");
}
