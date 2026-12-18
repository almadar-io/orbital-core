// A step of the cascade cycle check allocates nothing once its frame has been seen.

use orbital_core_base::alloc_meter;
use orbital_core_base::shared_entity::SharedFields;
use orbital_core_base::value::{Shared, Value};
use orbital_core_eval::util::visit_key::{payload_digest, DispatchVisits, VisitFrame};
use std::sync::Arc;

#[test]
fn a_repeat_visit_of_a_seen_frame_allocates_nothing() {
    let held: SharedFields = [("a", Value::Int(1)), ("b", Value::string("x"))]
        .into_iter()
        .map(|(k, v)| (Shared::from(k.to_string()), Arc::new(v)))
        .collect();
    let payload = payload_digest(&Value::Int(7));
    let mut visits = DispatchVisits::default();
    let first = visits.visit_digested("T", "E", "s", payload, &VisitFrame::Fields(&held));
    visits.record(first);
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    let again = visits.visit_digested("T", "E", "s", payload, &VisitFrame::Fields(&held));
    let seen = visits.seen(&again);
    let fresh = visits.record(again);
    let allocs = alloc_meter::thread_counts().since(before).allocs;
    alloc_meter::set_metering(false);
    assert!(seen && !fresh);
    assert_eq!(allocs, 0, "a repeat step allocated {allocs} times");
}
