//! Link cost: registering N bound uses of one body allocates linearly in N.

use orbital_core_base::alloc_meter::{self, CountingAlloc};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::embed::EmbeddedKernel;
use serde_json::json;
use std::alloc::System;

#[global_allocator]
static A: CountingAlloc<System> = CountingAlloc::with_totals(System);

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn body() -> serde_json::Value {
    json!({
        "name": "Body",
        "linkedEntity": "Counter",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
            "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD", "effects": [] }]
        },
        "listens": [{ "event": "PING", "triggers": "HEARD" }]
    })
}

fn schema(uses: usize, bound: bool) -> OrbitalSchema {
    let traits: Vec<_> = (0..uses)
        .map(|i| {
            let mut def = body();
            if bound {
                json!({ "body": def, "binding": { "name": format!("Use{i}") } })
            } else {
                def["name"] = format!("Use{i}").into();
                def
            }
        })
        .collect();
    let refs: Vec<_> = (0..uses).map(|i| json!({ "ref": format!("Use{i}") })).collect();
    from_json_value(&json!({
        "name": "link-bench", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Host",
            "entity": { "name": "Counter", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": traits,
            "pages": [{ "name": "HostPage", "path": "/host", "traits": refs }]
        }]
    }))
    .unwrap()
}

fn register_allocs(uses: usize, bound: bool) -> usize {
    let schema = schema(uses, bound);
    alloc_meter::set_metering(true);
    let before = alloc_meter::totals().allocs;
    let kernel = EmbeddedKernel::new(schema, "bench", orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
    let allocs = alloc_meter::totals().allocs - before;
    drop(kernel);
    allocs
}

#[test]
fn registering_bound_uses_allocates_linearly() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (b10, b20) = (register_allocs(10, true), register_allocs(20, true));
    let (f10, f20) = (register_allocs(10, false), register_allocs(20, false));
    eprintln!("link allocs bound: n=10 {b10}, n=20 {b20}; flat: n=10 {f10}, n=20 {f20}");
    assert!(b20 <= 2 * b10 + b10 / 4, "bound uses grow superlinearly: {b10} -> {b20}");
}
