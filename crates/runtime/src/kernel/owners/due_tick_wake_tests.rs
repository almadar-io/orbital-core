    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    // G-ORBITAL-CORE-366: a deadline row due while its tick's firing is open names no wake, or the kernel's clock re-arms
    // at 0 ms and spins until that firing ends; it names the wake again once the firing ends.
    #[test]
    fn a_due_row_of_a_tick_whose_firing_is_open_names_no_wake_until_that_firing_ends() {
        let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
        let now = Arc::clone(&clock);
        let kernel = RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::config::KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..crate::config::KernelConfig::default() },
        );
        let program = serde_json::json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
            "traits": [{ "name": "Timer", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }], "transitions": [
                    { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]]] }
                ] },
                "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.dueAt", null]] }] }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        kernel.host_turn(None).dispatch("Timer", None, "ARM", Value::Null).unwrap();
        clock.store(1_800_000_000_900, Ordering::SeqCst);
        assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: a due row names the wake");
        let tick = ("Timer".to_string(), "fire".to_string());
        kernel.owners.due_ticks.book.lock().open.insert(tick.clone(), 1);
        assert_eq!(kernel.next_deadline_ms(), None, "its firing is open: the row names no wake");
        assert!(matches!(kernel.owners.due_ticks.ended(Some(Firing { tick, resumed: None, part: false, join: None }), None), FiringStep::Done), "the firing's last chain ended");
        assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "once the firing ends the row names the wake again");
    }
