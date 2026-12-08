// The client fold's rules for answers that arrive out of order (EXEC-DIST-7a): a held delta keeps the ownership its own
// message judged, and an older flight's answer never undoes a newer flight's acknowledged write.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::ValueMap;
use orbital_core_runtime::effects::FrameDelta;
use orbital_core_runtime::kernel::client_fold::{fold, Confirmed, FoldFlight, Message, Owners, Paint, Predicted};
use serde_json::json;

fn delta(from: u64, to: u64, n: f64) -> FrameDelta {
    from_json_value(&json!({ "session": "tab", "epoch": { "boot": 1, "life": 0 }, "from": from, "to": to,
        "ops": [["set", { "Counter": { "n": n } }]] }))
    .unwrap()
}

fn fields(n: f64) -> ValueMap {
    from_json_value(&json!({ "n": n })).unwrap()
}

fn at_version_one() -> Confirmed {
    Confirmed { version: 1, epoch: Some(from_json_value(&json!({ "boot": 1, "life": 0 })).unwrap()), ..Confirmed::default() }
}

fn counter_merges(paint: &[(String, Paint)]) -> Vec<ValueMap> {
    paint.iter().filter(|(frame, _)| frame == "Counter").filter_map(|(_, p)| match p {
        Paint::Merge(fields) => Some(fields.clone()),
        _ => None,
    }).collect()
}

fn held_then_applied(held_by_its_message: bool) -> Vec<ValueMap> {
    let (yes, no) = (|_: &str, _: &str| true, |_: &str, _: &str| false);
    let state = |_: &str| false;
    let arriving = Owners { here: if held_by_its_message { &yes } else { &no }, program_here: &no, state_here: &state };
    let held = fold(at_version_one(), Vec::new(), Message::Delta(Some(&delta(2, 3, 3.0))), FoldFlight::None, &arriving);
    assert!(counter_merges(&held.paint).is_empty(), "the delta past the gap is held");
    let closing = Owners { here: &yes, program_here: &no, state_here: &state };
    let gap = delta(1, 2, 2.0);
    let applied = fold(held.confirmed, held.layers, Message::Delta(Some(&gap)), FoldFlight::None, &closing);
    assert_eq!(applied.confirmed.version, 3, "the held delta applied once the gap closed");
    counter_merges(&applied.paint)
}

#[test]
fn a_held_delta_applies_the_host_fields_its_own_message_gave_the_host() {
    assert_eq!(held_then_applied(false), vec![fields(3.0)], "the message that closed the gap keeps Counter here, the held one did not");
}

#[test]
fn control_a_held_delta_never_applies_a_field_its_own_message_kept_here() {
    assert_eq!(held_then_applied(true), Vec::<ValueMap>::new());
}

fn predicted(n: f64) -> Predicted {
    [("Counter".to_string(), (Some(fields(0.0)), fields(n)))].into_iter().collect()
}

fn visible_after_answers(order: [u64; 2]) -> Paint {
    let yes = |_: &str, _: &str| true;
    let state = |_: &str| true;
    let owners = Owners { here: &yes, program_here: &yes, state_here: &state };
    let (one, two) = (predicted(1.0), predicted(2.0));
    let first = fold(Confirmed::default(), Vec::new(), Message::Predicted(&one), FoldFlight::One(1), &owners);
    let mut folded = fold(first.confirmed, first.layers, Message::Predicted(&two), FoldFlight::One(2), &owners);
    for flight in order {
        folded = fold(folded.confirmed, folded.layers, Message::Delta(None), FoldFlight::One(flight), &owners);
    }
    assert!(folded.layers.is_empty(), "both flights closed");
    folded.paint.into_iter().rev().find(|(frame, _)| frame == "Counter").map(|(_, p)| p).expect("the last answer repaints Counter")
}

#[test]
fn an_older_flights_late_answer_does_not_undo_a_newer_flights_acknowledged_write() {
    assert_eq!(visible_after_answers([2, 1]), Paint::Replace(Some(fields(2.0))));
}

#[test]
fn control_answers_in_flight_order_leave_the_newest_write() {
    assert_eq!(visible_after_answers([1, 2]), Paint::Replace(Some(fields(2.0))));
}
