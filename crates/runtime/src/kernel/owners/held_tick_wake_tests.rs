    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn armed() -> Arc<RuntimeKernel> {
        let clock = Arc::new(AtomicU64::new(1_800_000_000_900));
        let kernel = RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::config::KernelConfig { clock: Some(Arc::new(move || clock.load(Ordering::SeqCst) as f64)), ..crate::config::KernelConfig::default() },
        );
        let program = serde_json::json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
            "traits": [{ "name": "Timer", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }], "transitions": [
                    { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", -400, "ms"]]] }
                ] },
                "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.dueAt", null]] }] }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        kernel.host_turn(None).dispatch("Timer", None, "ARM", Value::Null).unwrap();
        assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: a due row names the wake");
        kernel
    }

    // G-ORBITAL-SHELL-RUST-088: a tick handed to another kernel to run is handed once until its firing ends, and names no
    // wake meanwhile.
    #[test]
    fn a_tick_handed_out_is_handed_once_until_it_is_handed_back() {
        let kernel = armed();
        assert!(kernel.hand_tick_out("Timer", "fire"));
        assert!(!kernel.hand_tick_out("Timer", "fire"), "a tick whose handed firing is open was handed again");
        assert_eq!(kernel.next_deadline_ms(), None, "a handed tick's due row named a wake");
        kernel.tick_handed_back("Timer", "fire");
        assert!(kernel.hand_tick_out("Timer", "fire"), "control: once handed back the tick is handed again");
    }

    // G-ORBITAL-CORE-366: a tick given up after crashing past the limit never fires again, so its due row names no wake;
    // otherwise the kernel's clock re-arms at 0 ms forever.
    #[test]
    fn a_due_row_of_a_given_up_tick_names_no_wake() {
        let kernel = armed();
        kernel.owners.due_ticks.book.lock().given_up.insert(Restarted::Tick("Timer".into(), "fire".into()));
        assert_eq!(kernel.next_deadline_ms(), None);
    }

    // G-ORBITAL-CORE-366: a tick a full mailbox refused names no wake until the mailbox takes a message off.
    #[test]
    fn a_due_row_of_a_tick_a_full_mailbox_refused_names_no_wake_until_the_mailbox_has_room() {
        let kernel = armed();
        kernel.owners.due_ticks.book.lock().held_back.insert(("Timer".to_string(), "fire".to_string()));
        kernel.owners.due_ticks.any_held_back.store(true, Ordering::Release);
        assert_eq!(kernel.next_deadline_ms(), None, "held back: no wake");
        assert!(kernel.owners.due_ticks.release_held_back(), "a message off the mailbox releases it");
        assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "released: the row names the wake again");
    }

    fn fire() -> (String, String) {
        ("Timer".to_string(), "fire".to_string())
    }

    fn chains(kernel: &RuntimeKernel) -> Option<usize> {
        kernel.owners.due_ticks.book.lock().open.get(&fire()).copied()
    }

    // EXEC-CONC-2: a tick is not sent again while its last firing is queued or running.
    #[test]
    fn a_coalesced_due_tick_does_not_reset_the_open_firings_count() {
        let kernel = armed();
        kernel.owners.due_ticks.book.lock().open.insert(fire(), 3);
        assert_eq!(kernel.send_due_tick("Timer", "fire"), DueTickSent::Coalesced);
        assert_eq!(chains(&kernel), Some(3));
    }

    #[test]
    fn control_a_coalesced_due_tick_leaves_a_one_chain_firing_at_one() {
        let kernel = armed();
        assert!(kernel.hand_tick_out("Timer", "fire"));
        assert_eq!(kernel.send_due_tick("Timer", "fire"), DueTickSent::Coalesced);
        assert_eq!(chains(&kernel), Some(1));
    }

    #[test]
    fn a_crash_noted_on_a_message_turn_is_taken_once_from_any_thread() {
        let turn = MailboxTurn::new(1, None, MessageKind::Other, ProcessId::Program);
        turn.note_crash(7);
        let from_elsewhere = { let turn = Arc::clone(&turn); std::thread::spawn(move || turn.take_crash()).join().unwrap() };
        assert_eq!((from_elsewhere, turn.take_crash()), (Some(7), None));
    }

    #[test]
    fn control_a_message_turn_that_never_crashed_has_no_crash_to_take() {
        let turn = MailboxTurn::new(1, None, MessageKind::Other, ProcessId::Program);
        assert_eq!(turn.take_crash(), None);
    }

    #[test]
    fn a_dispatch_for_an_ask_is_admitted_only_by_the_process_answering_that_ask() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default());
        let pool = kernel.owner_pool();
        let ask = super::process_drive::AskId::mint();
        let other = super::process_drive::AskId::mint();
        pool.procs.with_or_new(&ProcessId::Program, |proc| proc.answering.push(ask.clone()));
        let held = pool.procs.with_or_new(&ProcessId::Program, |proc| (proc.answering.contains(&ask), proc.answering.contains(&other)));
        assert_eq!(held, (true, false));
    }

    #[test]
    fn a_held_process_admits_only_the_answer_continuation_of_the_ask_it_waits_on() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default());
        let held = kernel.program_turn().hold_parked_owner(None);
        let ask = super::process_drive::AskId::mint();
        kernel.owner_pool().procs.with_or_new(&ProcessId::Program, |proc| proc.answering.push(ask.clone()));
        let post = |for_ask| {
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let into = Arc::clone(&ran);
            let mut reply = super::super::viewer_dispatch::ViewerReply::answered(Ok(Default::default()));
            reply.for_ask = Some(for_ask);
            reply.then_posted(Arc::clone(&kernel), None, Box::new(move |landed| into.store(landed.is_ok(), Ordering::SeqCst)));
            kernel.settle_host_work();
            ran
        };
        let other = post(super::process_drive::AskId::mint());
        let answering = post(ask);
        assert!(answering.load(Ordering::SeqCst), "the ask's own continuation waited on the turn that asked");
        assert!(!other.load(Ordering::SeqCst), "control: another ask's continuation waits");
        drop(held);
    }

    #[test]
    fn a_row_dispatch_posted_while_answering_a_programs_ask_has_its_continuation_admitted() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default());
        let program = serde_json::json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Job",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
                { "name": "Line", "linkedEntity": "Job",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WORK" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).expect("the program reads")).expect("the program registers");
        kernel.serve_here();
        let held = kernel.program_turn().hold_parked_owner(None);
        let ask = super::process_drive::Answering::outside();
        kernel.owner_pool().procs.with_or_new(&ProcessId::Program, |proc| proc.answering.push(ask.ask()));
        let post = |turn: crate::kernel::Turn<'_>| {
            let start = super::super::viewer_dispatch::DispatchStart::new(super::super::viewer_dispatch::DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() }, |turn| turn.start_dispatch("Line", Some("r1"), "WORK", Value::Null, None, None));
            let dispatch = super::super::viewer_dispatch::ViewerDispatch::new(None, None, start).addressed_to("Line", "r1");
            let reply = turn.send_program_dispatch(dispatch).unwrap_or_else(|_| panic!("the row's dispatch is posted"));
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let into = Arc::clone(&ran);
            reply.then_posted(Arc::clone(&kernel), None, Box::new(move |landed| into.store(landed.is_ok(), Ordering::SeqCst)));
            kernel.settle_host_work();
            ran
        };
        let unrelated = post(kernel.program_turn());
        let answering = post(kernel.program_turn().answering(&ask));
        assert!(answering.load(Ordering::SeqCst), "the answering row leg's continuation waited on the ask that waits for it");
        assert!(!unrelated.load(Ordering::SeqCst), "control: an unrelated continuation waits");
        drop(held);
    }
