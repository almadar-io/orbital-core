//! G-CROSS-850: a row list on a store bound to a driver reaches the driver as a `ROW_LIST` verb that carries the ask's `limit`,
//! and carries none when the ask has none.

use orbital_core_base::json_value::value_to_json;
use orbital_core_runtime::resumable::IoRequest;
use orbital_core_runtime::store_driver::{verb_for, ROW_LIST};
use serde_json::json;

fn list(limit: Option<usize>) -> IoRequest {
    IoRequest::ListRows { entity_type: "Ticket".into(), collection: "Ticket".into(), limit }
}

#[test]
fn a_driver_list_verb_carries_the_limit_of_its_ask() {
    let verb = verb_for(&list(Some(2)), "k", &|_| None, &|_| Vec::new()).unwrap();
    assert_eq!(verb.event, ROW_LIST);
    assert_eq!(value_to_json(&verb.payload), json!({ "key": "k", "entityType": "Ticket", "limit": 2 }));
}

#[test]
fn control_a_driver_list_verb_without_a_limit_carries_none() {
    let verb = verb_for(&list(None), "k", &|_| None, &|_| Vec::new()).unwrap();
    assert_eq!(value_to_json(&verb.payload), json!({ "key": "k", "entityType": "Ticket" }));
}
