// G-ORBITAL-SHELL-RUST-052: the kernel releases a session's dispatch pushes in frame-seal order, whatever order they
// were published in; a response answered straight to the tab moves the order on without reordering a push. A host sends
// exactly the items the kernel hands back.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::effects::{EventResponse, FrameDelta, LiveBroadcastItem};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use std::sync::Arc;

const EPOCH: (u64, u32) = (1, 1);

fn kernel() -> Arc<RuntimeKernel> {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    RuntimeKernel::new(RuntimeEnvironment::Server, store, KernelConfig::default())
}

fn push(epoch: (u64, u32), from: u64, to: u64) -> LiveBroadcastItem {
    let response: EventResponse = serde_json::from_value(serde_json::json!({
        "success": true,
        "frames": { "session": "tab-1", "epoch": { "boot": epoch.0, "life": epoch.1 }, "from": from, "to": to, "ops": [] }
    }))
    .unwrap();
    LiveBroadcastItem::dispatched("Desk".to_string(), "Stage", "DONE", &Value::Null, "", response, "tab-1")
}

fn direct(from: u64, to: u64) -> FrameDelta {
    serde_json::from_value(serde_json::json!({
        "session": "tab-1", "epoch": { "boot": EPOCH.0, "life": EPOCH.1 }, "from": from, "to": to, "ops": []
    }))
    .unwrap()
}

fn spans(items: &[LiveBroadcastItem]) -> Vec<(u64, u64)> {
    items
        .iter()
        .map(|item| {
            let delta = item.dispatch.as_ref().unwrap().response.frames.as_ref().unwrap();
            (delta.from, delta.to)
        })
        .collect()
}

#[test]
fn pushes_of_a_session_leave_in_frame_version_order_and_a_tab_folds_them_with_no_resync() {
    let kernel = kernel();
    let mut sent: Vec<(u64, u64)> = vec![(0, 1)];
    assert!(kernel.live_direct_answered(&direct(0, 1)).is_empty());
    let out = kernel.live_release(push(EPOCH, 2, 3));
    assert!(out.is_empty(), "the push whose earlier version is not out yet waits");
    sent.extend(spans(&kernel.live_release(push(EPOCH, 1, 2))));
    assert_eq!(sent, vec![(0, 1), (1, 2), (2, 3)], "the late push released the one behind it, in order");
    assert!(kernel.live_release(push(EPOCH, 4, 5)).is_empty());
    sent.push((3, 4));
    sent.extend(spans(&kernel.live_direct_answered(&direct(3, 4))));
    assert_eq!(sent, vec![(0, 1), (1, 2), (2, 3), (3, 4), (4, 5)], "a direct answer advances the mark and frees the push behind it");
    let mut held = 0;
    let resyncs = sent
        .iter()
        .filter(|(from, to)| {
            let gap = *from != held;
            held = *to;
            gap
        })
        .count();
    assert_eq!(resyncs, 0, "folded in the order the kernel handed them the versions never skip");
}

#[test]
fn a_direct_response_ahead_of_an_unreleased_push_does_not_reorder_that_push() {
    let kernel = kernel();
    kernel.live_direct_answered(&direct(0, 1));
    assert!(kernel.live_release(push(EPOCH, 2, 3)).is_empty());
    assert!(kernel.live_direct_answered(&direct(3, 4)).is_empty(), "the direct (3, 4) does not carry the mark past the unpublished (1, 2)");
    assert_eq!(spans(&kernel.live_release(push(EPOCH, 1, 2))), vec![(1, 2), (2, 3)]);
}

#[test]
fn control_the_first_push_and_a_new_epoch_are_never_held() {
    let kernel = kernel();
    assert_eq!(spans(&kernel.live_release(push(EPOCH, 7, 8))), vec![(7, 8)], "nothing seen yet: nothing to wait for");
    assert_eq!(spans(&kernel.live_release(push((1, 2), 0, 1))), vec![(0, 1)], "a new epoch restarts the count");
}

#[test]
fn control_an_item_with_no_versioned_frames_is_released_at_once() {
    let kernel = kernel();
    let item = LiveBroadcastItem::call_message("ONE".to_string(), Value::Null, "Feed".to_string(), Some("tab-1".to_string()));
    assert_eq!(kernel.live_release(item.clone()), vec![item]);
}

#[test]
fn control_a_session_does_not_wait_on_another_sessions_versions() {
    let kernel = kernel();
    kernel.live_direct_answered(&direct(0, 1));
    let response: EventResponse = serde_json::from_value(serde_json::json!({
        "success": true,
        "frames": { "session": "tab-2", "epoch": { "boot": 1, "life": 1 }, "from": 5, "to": 6, "ops": [] }
    }))
    .unwrap();
    let other = LiveBroadcastItem::dispatched("Desk".to_string(), "Stage", "DONE", &Value::Null, "", response, "tab-2");
    assert_eq!(kernel.live_release(other).len(), 1);
}
