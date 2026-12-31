    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use std::sync::atomic::Ordering;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use crate::kernel::store_park::StoreCall;
    use crate::render_store::RenderWrite;
    use serde_json::json;

    /// Every store driver has run the mail it was sent.
    pub(super) fn settled(kernel: &RuntimeKernel) {
        let pool = kernel.owner_pool();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let at_work: Vec<ProcessId> = pool.driver_processes().into_iter().filter(|id| pool.procs.with(id, |proc| proc.queued || !proc.queue.is_empty()).unwrap_or(false)).collect();
            if at_work.is_empty() {
                return;
            }
            assert!(std::time::Instant::now() < until, "a store driver never ran its mail");
            if pool.threads() {
                std::thread::yield_now();
            } else {
                at_work.iter().for_each(|id| { pool.drain_turn(id, 8); });
            }
        }
    }

    fn served() -> Arc<RuntimeKernel> {
        served_with(json!({ "name": "frames", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Driver", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Driver" }] }] }] }))
    }

    /// `Desk` sends `WORK` to the keyed row `Line`, a program-wide row a row kernel runs.
    fn keyed_rows() -> Arc<RuntimeKernel> {
        served_with(json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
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
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    }

    fn served_with(program: serde_json::Value) -> Arc<RuntimeKernel> {
        served_on(false, program)
    }

    /// A served kernel whose owners' mailboxes run on the scheduler threads, or, `calling_thread`, on the calling thread.
    pub(super) fn served_on(calling_thread: bool, program: serde_json::Value) -> Arc<RuntimeKernel> {
        served_configured(calling_thread, program, crate::support::config())
    }

    /// [`served_on`] for a kernel made with `config`.
    pub(super) fn served_configured(calling_thread: bool, program: serde_json::Value, config: crate::config::KernelConfig) -> Arc<RuntimeKernel> {
        served_over(Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, calling_thread, program, config)
    }

    /// [`served_configured`] over a store the test holds.
    fn served_over(store: Arc<dyn EntitySource>, calling_thread: bool, program: serde_json::Value, config: crate::config::KernelConfig) -> Arc<RuntimeKernel> {
        let schema = from_json_value(&program).unwrap();
        let config = crate::config::KernelConfig { scheduler: crate::support::config_on(calling_thread).scheduler, ..config };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let sink = crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            native,
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        );
        let sink = Arc::new(sink);
        handles.completions.set_sink(sink.clone());
        std::mem::forget(sink);
        std::mem::forget(handles);
        kernel
    }

    #[test]
    fn a_detached_delivery_to_another_processs_store_frame_is_sent_to_the_frame() {
        let kernel = served();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        let turn = kernel.message_turn(owner).detached();
        kernel.open_store_call_for_test("store-9");
        assert!(matches!(turn.unit_owner("Driver", Some("store-9")).unwrap(), UnitOwner::Send(_, to) if to == ProcessId::store_call("store-9")));
    }

    #[test]
    fn control_a_detached_delivery_to_the_drivers_program_frame_is_sent_to_its_owner() {
        let kernel = served();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        let turn = kernel.message_turn(owner).detached();
        kernel.open_store_call_for_test("store-9");
        assert!(matches!(turn.unit_owner("Driver", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Send(..)));
    }

    // EXEC-CONC-13 (step 4c): a viewer's unit on a keyed row, stepped in its session kernel's outermost turn, is a call
    // to the row's kernel.
    #[test]
    fn a_viewers_unit_on_a_keyed_row_is_a_call_to_the_rows_kernel() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner);
        let _unit = stepping(&turn);
        assert!(matches!(turn.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Call(..)));
    }

    // A called unit runs detached: its own crossing to another owner is sent, never called, so a callee never waits
    // on a caller.
    #[test]
    fn a_called_units_own_crossing_is_sent_never_called() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner).detached();
        let _unit = stepping(&turn);
        assert!(matches!(turn.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Send(..)));
        let place = kernel.place_of_site("Line", "k1");
        let elsewhere = row_elsewhere(&kernel, place);
        let row_turn = kernel.message_turn(kernel.owner_of_site("Line", "k1")).detached();
        let _row_unit = stepping(&row_turn);
        assert!(matches!(row_turn.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Send(..)));
    }

    /// `turn` answering a host ask of a mailbox message of `kernel`'s pool: a raw start it makes holds that turn.
    fn answering_its_holders_ask<'k>(kernel: &RuntimeKernel, turn: crate::kernel::Turn<'k>) -> crate::kernel::Turn<'k> {
        turn.answering(&crate::kernel::Answering::of(crate::kernel::AskId::mint(), 1, Some(kernel.owner_pool().id()), false))
    }

    // Owner 2026-11-30 night, Q2 (step 4e, replacing `a_dispatch_nested_in_place_steps_the_row_here`): a raw start that
    // answers its holder's host ask and would have to call another owner fails, naming the edge.
    #[test]
    fn a_dispatch_nested_in_place_that_must_call_another_owner_is_refused_naming_the_edge() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = answering_its_holders_ask(&kernel, kernel.message_turn(owner));
        let _unit = stepping(&turn);
        let refused = match turn.unit_owner("Line", Some("k1")) {
            Err(KernelError::NestedCrossing(edge)) => {
                assert_eq!((edge.trait_name.as_str(), edge.row.as_deref()), ("Line", Some("k1")));
                edge.to_string()
            }
            Err(other) => panic!("refused with another error: {other}"),
            Ok(_) => panic!("a nested dispatch reached another owner's row"),
        };
        assert!(refused.contains("nested in place") && refused.contains("Line") && refused.contains("k1") && refused.contains("scheduler-"), "{refused}");
        assert!(matches!(turn.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)), Err(KernelError::NestedCrossing(edge)) if edge.to == "program"));
    }

    // A store call's frame is another process to a nested dispatch: it may not call it (owner 2026-12-01).
    #[test]
    fn a_nested_dispatch_may_not_reach_a_store_calls_frame() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = answering_its_holders_ask(&kernel, kernel.message_turn(owner));
        let _unit = stepping(&turn);
        kernel.open_store_call_for_test("store-own");
        assert!(matches!(turn.unit_owner("Desk", Some("store-own")), Err(KernelError::NestedCrossing(edge)) if edge.row.as_deref() == Some("store-own")));
    }

    // Step 4d: a viewer's unit on the program's own state (a `boot` singleton) is a call to the program's kernel.
    #[test]
    fn a_viewers_unit_on_a_program_singleton_is_a_call_to_the_programs_kernel() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner);
        let _unit = stepping(&turn);
        assert!(matches!(turn.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Call(_, ProcessId::Program)));
    }

    // A store call's messages step on a row kernel, never a session kernel or the program's, and one key always
    // steps on one kernel.
    #[test]
    fn a_store_call_steps_on_the_row_kernel_its_key_chose() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        for frame in (0..64).map(|n| format!("store-{n}")) {
            let on = pool.store_call_scheduler(&frame);
            assert!(on >= pool.sessions && on < pool.place_ids.len(), "frame {frame} steps on scheduler place {on}");
            assert_eq!(kernel.place_of_store_call(&frame), Some(on));
            assert_eq!(pool.store_call_scheduler(&frame), on);
        }
    }

    fn tick_message() -> OwnerMessage {
        OwnerMessage::Tick { trait_name: "Line".to_string(), tick: "t".to_string(), rows: Vec::new(), due: false, mail: TickMail::Rows, join: None, context: Arc::default() }
    }

    fn line(row: &str) -> ProcessId {
        ProcessId::row("Line", row)
    }

    /// Fill `id`'s mailbox to its bound with messages nothing runs; [`empty_mailbox`] gives it back.
    fn fill_mailbox(pool: &OwnerPool, id: &ProcessId) {
        pool.procs.with_or_new(id, |proc| {
            proc.queued = true;
            proc.queue.extend((0..MAILBOX_BOUND).map(|_| Queued { message: tick_message(), owed: None, put_ns: 0 }));
        });
    }

    fn empty_mailbox(pool: &OwnerPool, id: &ProcessId) {
        pool.procs.with(id, |proc| {
            proc.queue.clear();
            proc.queued = false;
        });
        pool.rest(id);
    }

    fn queue_len(pool: &OwnerPool, id: &ProcessId) -> usize {
        pool.procs.with(id, |proc| proc.queue.len()).unwrap_or(0)
    }

    fn idle_holding(pool: &OwnerPool, id: &ProcessId, messages: usize) -> bool {
        pool.procs.with(id, |proc| !proc.queued && proc.queue.len() == messages).unwrap_or(messages == 0)
    }

    fn shared_rows() -> Arc<RuntimeKernel> {
        let listener = |name: &str, entity: &str| json!({ "name": name, "linkedEntity": entity,
            "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "WORK" }] } });
        served_with(json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Doc", "shared": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
            "traits": [
                { "name": "Desk", "linkedEntity": "Doc",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                listener("A", "Doc"), listener("B", "Doc"), listener("C", "Note"), listener("D", "Note")],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "A" }, { "ref": "B" }, { "ref": "C" }, { "ref": "D" }] }] }] }))
    }

    fn bare_shared() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config())
    }

    #[test]
    fn a_host_entry_on_a_shared_kernel_is_a_program_mailbox_message() {
        let kernel = bare_shared();
        assert!(kernel.program_turn().here_program().is_some(), "a shared kernel is served from the start");
        assert!(kernel.program_turn().admit_entry().is_ok(), "a host entry holds no running unit");
    }

    // A dispatch posted from a turn that holds the process it is for is refused (nothing could answer it while its poster
    // waits); one for another process is a message.
    #[test]
    fn a_dispatch_posted_from_the_turn_that_holds_its_process_is_refused_and_one_for_another_is_sent() {
        let kernel = bare_shared();
        let turn = kernel.message_turn(ProcessId::Program);
        assert!(turn.waits_on_itself(&ProcessId::Program), "the program's own turn waits on itself");
        assert!(!turn.waits_on_itself(&ProcessId::viewer("viewer")), "another process answers it");
        assert!(!kernel.program_turn().waits_on_itself(&ProcessId::Program), "control: a turn no message made waits on nobody");
    }

    fn tick_at(trait_name: &str, row: &str) -> OwnerMessage {
        OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: "t".to_string(), rows: vec![(row.to_string(), row.to_string())], due: false, mail: TickMail::Rows, join: None, context: Arc::default() }
    }

    #[test]
    fn two_traits_on_one_shared_row_are_one_mailbox_in_arrival_order() {
        let kernel = shared_rows();
        let pool = kernel.owner_pool();
        let (first, second) = (tick_at("A", "r1"), tick_at("B", "r1"));
        let to = Some(pool.scheduler_of("A", "r1"));
        assert_eq!(to, Some(pool.scheduler_of("B", "r1")), "the one process is placed twice");
        let (id, other) = (pool.process_of(to, &first), pool.process_of(to, &second));
        assert_eq!(id, other);
        assert_eq!(id, ProcessId::row("Doc", "r1"), "the mailbox id is the record key");
        {
            pool.procs.with_or_new(&id, |proc| {
                proc.queued = true;
                proc.queue.push_back(Queued { message: first, owed: None, put_ns: 0 });
                proc.queue.push_back(Queued { message: second, owed: None, put_ns: 0 });
            });
        }
        let order: Vec<String> = pool.procs.with(&id, |proc| proc.messages().map(|message| match message {
            OwnerMessage::Tick { trait_name, .. } => trait_name.clone(),
            _ => String::new(),
        }).collect()).expect("the mailbox");
        assert_eq!(order, ["A", "B"]);
        empty_mailbox(pool, &id);
    }

    #[test]
    fn two_traits_on_a_plain_entity_row_are_one_mailbox() {
        let kernel = shared_rows();
        let pool = kernel.owner_pool();
        let to = Some(pool.scheduler_of("C", "r1"));
        assert_eq!(pool.process_of(to, &tick_at("C", "r1")), pool.process_of(to, &tick_at("D", "r1")));
        assert_ne!(pool.process_of(to, &tick_at("A", "r1")), pool.process_of(to, &tick_at("A", "r2")), "control: one trait's two rows are two processes");
    }

    // A full mailbox refuses the next message instead of growing; the messages it holds stay.
    #[test]
    fn a_full_process_mailbox_refuses_the_next_message() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = Some(pool.sessions);
        fill_mailbox(&pool, &line(""));
        pool.mail(pool.process_of(to, &tick_message()), tick_message());
        assert_eq!(queue_len(&pool, &line("")), MAILBOX_BOUND);
        empty_mailbox(&pool, &line(""));
    }

    // Control: below the bound a message is held, and one process's full mailbox never refuses another's.
    #[test]
    fn control_a_mailbox_below_its_bound_holds_the_message_and_a_full_one_refuses_only_its_own() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = Some(pool.sessions);
        fill_mailbox(&pool, &line(""));
        let other = OwnerMessage::Tick { trait_name: "Line".to_string(), tick: "t".to_string(), rows: vec![("other".to_string(), "other".to_string())], due: false, mail: TickMail::Rows, join: None, context: Arc::default() };
        let held = pool.mail(pool.process_of(to, &other), other);
        assert!(held, "another row's mailbox was refused");
        empty_mailbox(&pool, &line(""));
        empty_mailbox(&pool, &line("other"));
    }

    /// `turn` runs a step on its kernel until the guard drops.
    fn stepping<'t>(turn: &'t crate::kernel::Turn<'_>) -> impl Drop + 't {
        turn.enter_unit(Arc::new(super::super::viewer_dispatch::RunContext::default()))
    }

    fn row_turn<'k>(kernel: &'k RuntimeKernel, row: &str) -> crate::kernel::Turn<'k> {
        kernel.message_turn(line(row))
    }

    // A row is a process: the message of row `k1` reaches a sibling row of its own kernel by a message, never by stepping it.
    #[test]
    fn a_rows_message_reaches_a_sibling_row_by_a_message_and_keeps_its_own_row() {
        let kernel = keyed_rows();
        let place = kernel.place_of_site("Line", "k1");
        let sibling = sibling_of(&kernel, place, "k1");
        assert!(matches!(row_turn(&kernel, "k1").unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Here));
        {
            assert!(matches!(row_turn(&kernel, "k1").detached().unit_owner("Line", Some(&sibling)).unwrap(), UnitOwner::Send(..)));
        }
        let turn = row_turn(&kernel, "k1");
        let _unit = stepping(&turn);
        assert!(matches!(turn.unit_owner("Line", Some(&sibling)), Err(KernelError::NestedCrossing(edge)) if edge.row.as_deref() == Some(sibling.as_str())), "a caller running a step on the callee's kernel without parking waits on itself");
        assert!(matches!(turn.unit_owner_in("Line", Some(&sibling), true, None).unwrap(), UnitOwner::Call(..)), "a caller that parks gives its thread up");
    }

    // A row kernel's turn reaches another row kernel's row by a call, a store call's work reaches the program's state by a
    // call, a store seam's step reaches a keyed row by a call: none steps in place.
    #[test]
    fn what_once_stepped_in_place_calls() {
        let kernel = keyed_rows();
        let place = kernel.place_of_site("Line", "k1");
        let elsewhere = row_elsewhere(&kernel, place);
        {
            let turn = kernel.message_turn(kernel.owner_of_site("Line", "k1"));
            let _unit = stepping(&turn);
            assert!(matches!(turn.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Call(..)));
        }
        {
            let turn = kernel.message_turn(frame("store-1"));
            let detached = kernel.message_turn(frame("store-1")).detached();
            let _unit = stepping(&turn);
            let _detached_unit = stepping(&detached);
            assert!(matches!(turn.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Call(_, ProcessId::Program)));
            assert!(matches!(turn.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Call(..)));
            assert!(matches!(detached.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Call(_, ProcessId::Program)), "a frame's pass parks on its reply even when nobody waits on the frame");
        }
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner);
        let _unit = stepping(&turn);
        let _seam = turn.enter_store_seam();
        assert!(matches!(turn.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Call(..)));
    }

    // G-ORBITAL-CORE-422: a host asleep on the bell reads `owner_work_in_flight` when it rings, so whatever ends that work
    // rings after it has ended, with no turn left to ring for it.
    #[test]
    fn work_in_flight_that_ends_with_no_turn_left_rings_the_hosts_bell() {
        let kernel = served_on(true, serde_json::json!({ "name": "idle", "typeContractVersion": 1, "orbitals": [] }));
        let pool = Arc::clone(kernel.owner_pool());
        let bell = kernel.host_wake();
        let rings = |what: &str, end: &mut dyn FnMut()| {
            let before = bell.generation();
            end();
            assert_ne!(bell.generation(), before, "{what} ended and rang nothing");
        };
        let who = ProcessId::viewer("bo");
        pool.procs.with_or_new(&who, |proc| proc.asking += 1);
        let mut asking = Some(AskingHold { pool: Arc::clone(&pool), process: who });
        rings("an ask", &mut || drop(asking.take()));
        assert!(!kernel.owner_work_in_flight());
        let mut open = Some(pool.viewer_dispatches_reply_to());
        assert!(kernel.owner_work_in_flight());
        rings("a dispatch's open reply", &mut || drop(open.take()));
        assert!(!kernel.owner_work_in_flight());
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "rest".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() };
        let mut turn = Some(turn);
        rings("a park's wake", &mut || pool.park_until(ProcessId::Program, turn.take().unwrap(), None, None, |wake| wake()));
    }

    // P-058 L1: a turn of the program's mailbox parked on a store call holds that mailbox: its other messages wait; the rest
    // of the turn goes to the front of the mailbox past its bound once the call's reply lands, and runs; once it has given the
    // hold back, the others run again.
    #[test]
    fn a_parked_program_turn_holds_its_mailbox_and_its_rest_bypasses_a_full_mailbox() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-held".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
        let call = StoreCall::new(&ask.key, None);
        fill_mailbox(&pool, &ProcessId::Program);
        let hold = kernel.program_turn().hold_parked_owner(None);
        assert!(hold.as_ref().is_some_and(|hold| hold.process == ProcessId::Program));
        assert_eq!(kernel.owner_hold_count(), 1);
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "held".into(), viewer: false, completion: false, session_turn: hold, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() };
        pool.park(ProcessId::Program, turn, None, &call);
        let runnable = |pool: &OwnerPool| {
            pool.procs.with(&ProcessId::Program, |proc| pool.runnable_at(proc, None, None)).flatten()
        };
        assert_eq!(runnable(&pool), None, "a message of a held mailbox ran");
        call.give_up();
        let rest = {
            pool.procs
                .with(&ProcessId::Program, |proc| {
                    assert_eq!(proc.queue.len(), MAILBOX_BOUND + 1, "the parked turn's rest was refused by the bound");
                    assert!(matches!(proc.messages().next(), Some(OwnerMessage::Continue(turn, _)) if turn.resume.is_some()));
                    assert_eq!(pool.runnable_at(proc, None, None), Some(0), "the held mailbox's own rest did not run first");
                    proc.queue.pop_front()
                })
                .expect("the program's mailbox")
        };
        drop(rest);
        assert_eq!(kernel.owner_hold_count(), 0, "the rest's hold was not given back");
        assert_eq!(runnable(&pool), Some(0), "the mailbox's other messages stay postponed");
        empty_mailbox(&pool, &ProcessId::Program);
    }

    // P-058 L6: a row's parked turn holds that row's mailbox only: another row of the same kernel runs meanwhile, the held
    // row's messages wait; once the hold is given back they run.
    #[test]
    fn a_parked_row_turn_holds_only_its_own_row() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = kernel.place_of_site("Line", "k1");
        let other = sibling_of(&kernel, to, "k1");
        let hold = row_turn(&kernel, "k1").hold_parked_owner(None);
        assert!(hold.as_ref().is_some_and(|hold| hold.process == line("k1")));
        assert_eq!((kernel.owner_hold_count(), kernel.row_hold_count()), (0, 1));
        let deliver = |row: &str| OwnerMessage::Deliver(Box::new(SentUnit::resting_at("Line", row)));
        {
            for row in ["k1", other.as_str()] {
                pool.procs.with_or_new(&line(row), |proc| {
                    proc.queued = true;
                    proc.queue.push_back(Queued { message: deliver(row), owed: None, put_ns: 0 });
                });
            }
        }
        let runnable = |row: &str| {
            pool.procs.with(&line(row), |proc| pool.runnable_at(proc, None, None)).flatten()
        };
        assert_eq!(runnable("k1"), None, "the held row ran");
        assert_eq!(runnable(&other), Some(0), "a held row held its kernel");
        empty_mailbox(&pool, &line("k1"));
        empty_mailbox(&pool, &line(&other));
        drop(hold);
        assert_eq!(kernel.row_hold_count(), 0, "the row's hold was not given back");
    }

    /// What `reach` is told on a Program message posted for `posted_for`, while row `k1` waits on `waited`.
    fn reaching_an_asking_row<T>(waited: super::process_drive::AskId, posted_for: Option<super::process_drive::AskId>, reach: impl FnOnce(&crate::kernel::Turn<'_>) -> T) -> T {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        pool.procs.with_or_new(&line("k1"), |proc| {
            proc.asking = 1;
            proc.answering.push(waited);
        });
        let mut mailbox = MailboxTurn::new(pool.id(), None, MessageKind::Other, ProcessId::Program);
        Arc::get_mut(&mut mailbox).expect("unshared").for_ask = posted_for;
        let reached = reach(&kernel.mailbox_turn(mailbox));
        pool.procs.with(&line("k1"), |proc| {
            proc.asking = 0;
            proc.answering.clear();
        });
        reached
    }

    fn call_to_an_asking_row(waited: super::process_drive::AskId, posted_for: Option<super::process_drive::AskId>) -> Result<UnitOwner, KernelError> {
        reaching_an_asking_row(waited, posted_for, |turn| turn.unit_owner("Line", Some("k1")))
    }

    #[test]
    fn posted_work_that_calls_the_row_waiting_for_it_is_refused_as_a_self_wait() {
        let ask = super::process_drive::AskId::mint();
        let told = reaching_an_asking_row(ask.clone(), Some(ask), |turn| {
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            let pool = turn.kernel().owner_pool();
            held_mailbox(pool, &line("k1"));
            match turn.start_dispatch("Line", Some("k1"), "WORK", Value::Null, None, None) {
                Ok(crate::resumable::Progress::Await { continuation, .. }) => {
                    pool.refuse_all(pool.judge(&line("k1")));
                    match continuation.parked_on_owner_call().and_then(|slot| slot.take()) {
                        Some(Ok(Err(error))) => format!("{error:?}"),
                        _ => String::new(),
                    }
                }
                Ok(crate::resumable::Progress::Done(outcomes)) => format!("{outcomes:?}"),
                Err(error) => format!("{error:?}"),
            }
        });
        assert!(told.contains("SelfWait") && told.contains("EXEC-CONC-14"), "{told}");
    }

    #[test]
    fn control_a_call_to_a_row_that_waits_on_other_work_is_made() {
        let (waited, other) = (super::process_drive::AskId::mint(), super::process_drive::AskId::mint());
        assert!(matches!(call_to_an_asking_row(waited.clone(), Some(other)), Ok(UnitOwner::Call(..))));
        assert!(matches!(call_to_an_asking_row(waited, None), Ok(UnitOwner::Call(..))));
    }

    /// Whether a dispatch sent for an ask of a `sender`-tick firing is refused at row `k1`, which waits for `Driver.t`.
    fn dispatch_to_a_row_waiting_for_a_tick(sender: (String, String)) -> bool {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = super::process_drive::AskId::of_parked(ProcessId::Program);
        let origin = Origin::root().also(Work::Program).also(Work::Tick(sender.0, sender.1));
        let park = super::host_asks::HostPark { ask: ask.clone(), origin, wait: None, turn: None, holds: false, for_ask: None, owed: None, session: None, ended: false };
        pool.procs.with_or_new(&ProcessId::Program, |proc| proc.host_parks.push(park));
        held_mailbox(&pool, &line("k1"));
        pool.procs.with(&line("k1"), |proc| proc.asking = 1);
        let (waited_trait, waited_tick) = driver_tick();
        assert!(pool.wait_on(&line("k1"), 1, vec![Work::Tick(waited_trait, waited_tick)]).is_empty());
        let start = super::super::viewer_dispatch::DispatchStart::new(super::super::viewer_dispatch::DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() }, |_| {
            unreachable!("a held mailbox runs nothing")
        });
        let mut dispatch = super::super::viewer_dispatch::ViewerDispatch::new(None, None, start);
        dispatch.for_ask = Some(ask);
        let thread = super::super::viewer_dispatch::ViewerThread { context: Arc::default() };
        let waiting = pool.resend(&super::super::viewer_dispatch::Resend { to: line("k1"), viewer: "ana".to_string(), thread }, dispatch);
        pool.refuse_all(pool.judge(&line("k1")));
        let (told, heard) = std::sync::mpsc::channel();
        waiting.when_ready(move |result| {
            let _ = told.send(result.is_err());
        });
        let refused = heard.try_recv().unwrap_or(false);
        pool.procs.with(&line("k1"), |proc| {
            proc.asking = 0;
            proc.waits.clear();
        });
        empty_mailbox(&pool, &line("k1"));
        refused
    }

    #[test]
    fn a_dispatch_for_the_waited_firings_ask_is_refused_as_a_self_wait() {
        assert!(dispatch_to_a_row_waiting_for_a_tick(driver_tick()));
    }

    #[test]
    fn control_a_dispatch_for_another_firings_ask_waits_in_the_mailbox() {
        assert!(!dispatch_to_a_row_waiting_for_a_tick(("Other".to_string(), "t".to_string())));
    }

    #[test]
    fn a_pending_call_not_landed_reports_a_self_wait() {
        let kernel = served_here();
        let pending = PendingCall { slot: Arc::new(CalledSlot::default()), pool: Arc::downgrade(kernel.owner_pool()) };
        assert!(pending.landed().is_err(), "a reply was read that never landed");
    }

    // The canonical order: a call before any other message of its callee, the caller's resume right after the reply, other
    // messages in arrival order.
    #[test]
    fn the_calling_thread_scheduler_picks_a_call_before_other_mail() {
        struct Named(&'static str, u8, Arc<std::sync::Mutex<Vec<&'static str>>>);
        impl Runnable for Named {
            fn turn(&self) -> TurnEnd {
                self.2.lock().unwrap().push(self.0);
                TurnEnd::Empty
            }
            fn label(&self) -> String {
                self.0.to_string()
            }
            fn abandoned(&self) {}
            fn rank(&self) -> u8 {
                self.1
            }
        }
        let ran: Arc<std::sync::Mutex<Vec<&'static str>>> = Arc::default();
        let outer: super::super::scheduler::Ready = Arc::new(Named("first", 1, ran.clone()));
        let second: super::super::scheduler::Ready = Arc::new(Named("second", 1, ran.clone()));
        let call: super::super::scheduler::Ready = Arc::new(Named("call", 0, ran.clone()));
        let third: super::super::scheduler::Ready = Arc::new(Named("third", 1, ran.clone()));
        let queue = Arc::new(super::super::scheduler::driven::DrivenLane::default());
        queue.offer(outer);
        queue.settle();
        assert_eq!(*ran.lock().unwrap(), ["first"], "an offer runs when a thread waits and drains");
        struct Burst(Arc<super::super::scheduler::driven::DrivenLane>, Vec<super::super::scheduler::Ready>);
        impl Runnable for Burst {
            fn turn(&self) -> TurnEnd {
                for run in &self.1 {
                    self.0.offer(Arc::clone(run));
                }
                TurnEnd::Empty
            }
            fn label(&self) -> String {
                "burst".to_string()
            }
            fn abandoned(&self) {}
        }
        ran.lock().unwrap().clear();
        queue.offer(Arc::new(Burst(Arc::clone(&queue), vec![second, third, call])));
        queue.settle();
        assert_eq!(*ran.lock().unwrap(), ["call", "second", "third"]);
    }

    fn served_here() -> Arc<RuntimeKernel> {
        served_on(true, json!({ "name": "frames", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Driver", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Driver" }] }] }] }))
    }

    /// `Desk` sends `WORK` to the keyed row `Line` and hears its own refused deliveries as `REJECTED`: its state names the
    /// reason (`full` for `mailbox-full`, `invalid` for `key-invalid`).
    fn rejecting_rows() -> Arc<RuntimeKernel> {
        let rejected = |reason: &str, to: &str| json!({ "from": "idle", "to": to, "event": "REJECTED", "guard": ["=", "@payload.reason", reason] });
        served_with(json!({ "name": "rejecting", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Job",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "listens": [{ "event": "DELIVERY_REJECTED", "triggers": "REJECTED", "source": { "kind": "orbital", "orbital": "Work", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "full" }, { "name": "invalid" }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] },
                      rejected("mailbox-full", "full"),
                      rejected("key-invalid", "invalid")] } },
                { "name": "Line", "linkedEntity": "Job",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WORK" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    }

    fn desk_state(kernel: &RuntimeKernel) -> String {
        kernel.program_turn().get_state("Desk", None).map(|state| state.current_state).unwrap_or_default()
    }

    /// EXEC-QUEUE-9 / EXEC-CONC-11 (messages survey D3): a delivery a full row mailbox refuses reaches its emitter as
    /// `DELIVERY_REJECTED` `mailbox-full`, as a refused call reaches its caller.
    #[test]
    fn a_full_mailbox_refuses_a_sent_delivery_back_to_its_emitter() {
        let kernel = rejecting_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = kernel.place_of_site("Line", "k1");
        assert!(to.is_some(), "the keyed row is a row kernel's");
        fill_mailbox(&pool, &line("k1"));
        let sent = {
            kernel.detached_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap())
        };
        let refused = queue_len(&pool, &line("k1")) == MAILBOX_BOUND;
        empty_mailbox(&pool, &line("k1"));
        assert!(sent.is_ok(), "the emitting dispatch failed: {}", sent.err().map(|error| error.to_string()).unwrap_or_default());
        assert!(refused, "the full mailbox took the delivery");
        until("the emitter heard its delivery refused as mailbox-full", || desk_state(&kernel) == "full");
    }

    /// Control (EXEC-CONC-13): a call a full mailbox refuses is answered with the refusal: a viewer's unit on the keyed row,
    /// a call to the row's kernel, fails naming the full mailbox.
    #[test]
    fn control_a_full_mailbox_answers_a_refused_call_with_the_refusal() {
        let kernel = rejecting_rows();
        let pool = Arc::clone(kernel.owner_pool());
        fill_mailbox(&pool, &line("k1"));
        let called = {
            let turn = kernel.host_turn(Some("viewer"));
            turn.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap())
        };
        empty_mailbox(&pool, &line("k1"));
        let error = match called {
            Err(error) => error.to_string(),
            Ok(_) => panic!("the refused call was stepped"),
        };
        assert!(error.contains("mailbox is full"), "{error}");
    }

    fn envelope_to(trait_name: &str, id: &str) -> orbital_core_base::envelope::Envelope {
        let at = |instance: &str| orbital_core_base::envelope::InstanceRef { instance: instance.into(), orbital: "Work".into(), trait_name: Some(trait_name.into()) };
        orbital_core_base::envelope::Envelope { id: id.into(), from: at("api"), to: at("web"), event: "GO".into(), payload: Value::Null, causal_id: "c".into(), hop: 1, seq: 0, listen: None }
    }

    /// P-058 step 11 W13 (a routed unit is a kernel process): an envelope posted to a unit's kernel is a message of its
    /// program process, so the program's full mailbox refuses it and its verdict says `mailbox-full`, as a refused call
    /// is answered with the refusal.
    #[test]
    fn a_full_program_mailbox_refuses_a_posted_envelope_as_mailbox_full() {
        let kernel = rejecting_rows();
        let pool = Arc::clone(kernel.owner_pool());
        fill_mailbox(&pool, &ProcessId::Program);
        let verdict = kernel.post_envelope(envelope_to("Desk", "e1")).wait();
        empty_mailbox(&pool, &ProcessId::Program);
        assert_eq!(
            verdict,
            orbital_core_base::envelope::EnvelopeVerdict::Rejected(orbital_core_base::envelope::DeliverRefusal { kind: orbital_core_base::envelope::DeliverRefusalKind::MailboxFull, id: "e1".into() })
        );
    }

    /// Control: with room in the program's mailbox the posted envelope runs there and is accepted.
    #[test]
    fn control_a_posted_envelope_with_room_runs_on_the_program_process_and_is_accepted() {
        let kernel = rejecting_rows();
        let verdict = kernel.post_envelope(envelope_to("Desk", "e1")).wait();
        assert_eq!(verdict, orbital_core_base::envelope::EnvelopeVerdict::Accepted);
    }

    /// Control (EXEC-QUEUE-9): a refusal the sending kernel makes itself (a key that is no row) reaches the emitter as
    /// `DELIVERY_REJECTED`, so the emitter's listen is live.
    #[test]
    fn control_a_refusal_the_sender_makes_itself_reaches_the_emitter() {
        let kernel = rejecting_rows();
        kernel.detached_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "" })).unwrap()).unwrap();
        assert_eq!(desk_state(&kernel), "invalid");
    }

    // A full frame mailbox refuses a driver's pass by failing the ask's call, so its asker never waits on it.
    #[test]
    fn a_full_frame_mailbox_fails_a_refused_pass() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-full".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
        let call = {
            let _hold = running_store_call(&pool, "store-full");
            fill_store_call(&pool, MAILBOX_BOUND);
            let call = kernel.program_turn().ask_driver(ask, false, None).call;
            settled(&kernel);
            clear_store_call(&pool);
            call
        };
        settled(&kernel);
        assert!(call.ready(), "the refused pass's call was not ended");
        assert!(matches!(call.reply(), Some(Err(super::call::Down::Refused(why))) if why.contains("mailbox is full")));
        assert_eq!(kernel.store_call_mailbox_count(), 0);
    }

    fn frame(key: &str) -> ProcessId {
        ProcessId::store_call(key)
    }

    /// Mail a frame's completion to the held frame `store-full`, as a host's answer to its ask is.
    fn mail_to_store_call(pool: &Arc<OwnerPool>, message: OwnerMessage) -> bool {
        mail_to_store_call_of(pool, "store-full", message)
    }

    fn fill_store_call(pool: &OwnerPool, messages: usize) {
        pool.procs.with(&frame("store-full"), |proc| proc.queue.extend((0..messages).map(|_| Queued { message: refused_completion("k"), owed: None, put_ns: 0 }))).expect("the held frame");
    }

    fn clear_store_call(pool: &OwnerPool) {
        clear_store_call_of(pool, "store-full");
    }

    // M1 (P-058 B1): a store call is a process in the pool's one mailbox table, held, queued and counted as any process is.
    #[test]
    fn a_store_call_is_a_process_in_the_pools_one_mailbox_table() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let _hold = running_store_call(&pool, "store-9");
        assert!(mail_to_store_call_of(&pool, "store-9", refused_completion("k")));
        {
            pool.procs
                .with(&frame("store-9"), |proc| {
                    assert_eq!(proc.queue.len(), 1);
                    assert!(proc.queued, "a running frame's mailbox keeps what is sent to it until its run takes it");
                })
                .expect("the frame's mailbox is in the process table");
            assert_eq!(pool.place_of(&frame("store-9")), Some(pool.store_call_scheduler("store-9")));
        }
        assert_eq!(kernel.store_call_mailbox_count(), 1);
        clear_store_call_of(&pool, "store-9");
    }

    // A resume reaching a mailbox that is already queued ranks it first at the pick, ahead of an earlier mailbox of the same
    // rank, and the rank falls back once the resume is taken (EXEC-CONC-2): read from the mailbox's rank cell.
    #[test]
    fn a_resume_arriving_at_a_queued_mailbox_is_picked_before_an_earlier_mailbox_of_its_rank() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let (earlier, later) = (line("k1"), line("k2"));
        {
            for (id, row) in [(&earlier, "k1"), (&later, "k2")] {
                pool.procs.with_or_new(id, |proc| {
                    proc.queued = true;
                    proc.put(OwnerMessage::Deliver(Box::new(SentUnit::resting_at("Line", row))), Deposit::PastBound, None, 0);
                });
            }
        }
        let runs = [pool.proc_run(earlier.clone()), pool.proc_run(later.clone())];
        let ranks = || runs.iter().map(|run| run.rank()).collect::<Vec<u8>>();
        assert_eq!(ranks(), [1, 1]);
        let resume = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "rest".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: Some(Resume { landed_ns: 0 }), parked_ns: 0, asked: None, origin: Origin::root() };
        pool.procs.with(&later, |proc| proc.put(OwnerMessage::Continue(Box::new(resume), None), Deposit::PastBound, None, 0)).expect("the later mailbox");
        assert_eq!(ranks(), [1, 0]);
        assert_eq!(super::super::scheduler::pick::pick((0usize..).zip(ranks().into_iter().zip(0u64..))), Some(1), "the mailbox the resume reached runs before the earlier one");
        pool.procs.with(&later, |proc| proc.take(1)).expect("the later mailbox");
        assert_eq!(ranks(), [1, 1]);
        for id in [&earlier, &later] {
            pool.procs.with_or_new(id, |proc| {
                proc.queue.clear();
                proc.queued = false;
            });
        }
    }

    /// Post `then` to the program's process as the continuation of a dispatch that has already replied.
    fn continue_posted(kernel: &Arc<RuntimeKernel>, then: impl FnOnce() + Send + 'static) {
        let replied = super::super::viewer_dispatch::ViewerReply::answered(Ok(Default::default()));
        replied.then_posted(Arc::clone(kernel), None, Box::new(move |_| then()));
    }

    fn painting() -> Arc<RuntimeKernel> {
        served_on(true, json!({ "name": "paints", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Driver", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Driver" }] }] }] }))
    }

    /// What `owner` holds of renders inside the message of `process` that ran `write`, and after its mail has run.
    fn held_during_and_after(kernel: &Arc<RuntimeKernel>, process: ProcessId, owner: orbital_core_base::session_key::SessionKey, write: impl FnOnce(&crate::kernel::Turn<'_>) + Send + 'static) -> (usize, usize) {
        let (tx, rx) = std::sync::mpsc::channel();
        let read = owner.clone();
        kernel.post_process_run(process, Box::new(move |turn| {
            write(turn);
            tx.send(turn.kernel().renders.held_for(&read)).expect("the test still listens");
        }));
        kernel.settle_host_work();
        let during = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the message ran");
        (during, kernel.renders.held_for(&owner))
    }

    fn ana() -> orbital_core_base::session_key::SessionKey {
        orbital_core_base::session_key::SessionKey::viewer("ana").expect("a viewer id")
    }

    fn drawn() -> Value {
        from_json_value(&json!({ "type": "stack" })).unwrap()
    }

    fn host_side(turn: &crate::kernel::Turn<'_>, owner: &orbital_core_base::session_key::SessionKey) {
        let at = turn.kernel().renders.made_to_send().at;
        turn.send_render_write(owner, RenderWrite::Host { trait_name: "Page".into(), slot: "side".into(), content: Some(drawn()), at });
    }

    fn paint_main(made: crate::render_store::Made) -> RenderWrite {
        RenderWrite::Paint {
            trait_name: "Page".into(),
            entity_id: "r1".into(),
            renders: vec![("main".to_string(), drawn(), drawn(), None)],
            flushed: Box::default(),
            judged_for: None,
            made,
        }
    }

    fn record_main(turn: &crate::kernel::Turn<'_>) {
        let content = drawn();
        let mut resolved = [crate::kernel::EffectResult::executed(crate::kernel::Effect::RenderUi { slot: "main".to_string(), content: content.clone() })];
        turn.record_renders("Page", "r1", vec![("main".to_string(), content, None)], &mut resolved, &Default::default(), None);
    }

    fn row() -> ProcessId {
        ProcessId::row("Page", "r1")
    }

    fn program() -> orbital_core_base::session_key::SessionKey {
        orbital_core_base::session_key::SessionKey::Program
    }

    #[test]
    fn a_row_process_hands_a_host_paint_to_the_session_that_owns_it() {
        let held = held_during_and_after(&painting(), row(), ana(), |turn| host_side(turn, &ana()));
        assert_eq!(held, (0, 1));
    }

    #[test]
    fn control_a_session_process_makes_its_own_host_paint_at_once() {
        let held = held_during_and_after(&painting(), ProcessId::viewer("ana"), ana(), |turn| host_side(turn, &ana()));
        assert_eq!(held, (1, 1));
    }

    #[test]
    fn a_row_process_does_not_drop_the_programs_renders_itself() {
        let kernel = painting();
        kernel.renders.host_painted(&program(), "Page", "side", Some(&drawn()));
        let held = held_during_and_after(&kernel, row(), program(), |turn| turn.forget_renders(["Page"]));
        assert_eq!(held, (1, 0));
    }

    #[test]
    fn control_the_program_drops_its_own_renders_at_once() {
        let kernel = painting();
        kernel.renders.host_painted(&program(), "Page", "side", Some(&drawn()));
        let held = held_during_and_after(&kernel, ProcessId::Program, program(), |turn| turn.forget_renders(["Page"]));
        assert_eq!(held, (0, 0));
    }

    #[test]
    fn a_rows_step_hands_its_render_to_the_program_that_owns_it() {
        assert_eq!(held_during_and_after(&painting(), row(), program(), record_main), (0, 1));
    }

    #[test]
    fn control_the_programs_step_records_its_render_at_once() {
        assert_eq!(held_during_and_after(&painting(), ProcessId::Program, program(), record_main), (1, 1));
    }

    #[test]
    fn a_rows_render_keeps_no_memo_in_the_owners_record() {
        let held = held_during_and_after(&painting(), row(), program(), |turn| drop(turn.render_memo("Page", "r1", "main")));
        assert_eq!(held, (0, 0));
    }

    #[test]
    fn control_the_owners_render_keeps_its_memo() {
        let held = held_during_and_after(&painting(), ProcessId::Program, program(), |turn| drop(turn.render_memo("Page", "r1", "main")));
        assert_eq!(held, (1, 1));
    }

    #[test]
    fn a_caller_that_owns_the_renders_takes_in_its_callees_mail_before_it_goes_on() {
        let kernel = painting();
        kernel.renders.mail(&program(), paint_main(kernel.renders.made_to_send()), || false);
        assert_eq!(kernel.renders.held_for(&program()), 0, "control: mail is not yet a render");
        let held = held_during_and_after(&kernel, ProcessId::Program, program(), |turn| turn.take_in_render_mail());
        assert_eq!(held, (1, 1));
    }

    #[test]
    fn a_session_caller_takes_in_its_own_mail_and_no_other_sessions() {
        let kernel = painting();
        let bo = orbital_core_base::session_key::SessionKey::viewer("bo").expect("a viewer id");
        kernel.renders.mail(&ana(), paint_main(kernel.renders.made_to_send()), || false);
        kernel.renders.mail(&bo, paint_main(kernel.renders.made_to_send()), || false);
        let (during, _) = held_during_and_after(&kernel, ProcessId::viewer("ana"), ana(), |turn| turn.take_in_render_mail());
        assert_eq!((during, kernel.renders.held_for(&bo)), (1, 0));
    }

    #[test]
    fn a_paint_mailed_after_its_session_ended_leaves_no_record() {
        let kernel = painting();
        kernel.free_session("ana");
        kernel.settle_host_work();
        assert!(kernel.sessions.ended_sessions.read().contains_key("ana"), "control: ana's session ended");
        kernel.program_turn().mail_render(&ana(), paint_main(kernel.renders.made_to_send()));
        assert_eq!(kernel.records.read(&ana(), |record| record.render_mail.len()), None);
    }

    #[test]
    fn control_a_paint_mailed_to_a_live_session_waits_in_its_record() {
        let kernel = painting();
        kernel.program_turn().mail_render(&ana(), paint_main(kernel.renders.made_to_send()));
        assert_eq!(kernel.records.read(&ana(), |record| record.render_mail.len()), Some(1));
    }

    /// EXEC-CONC-10: a host ends a program once nothing is in flight. A turn a host start is about to park was not counted.
    #[test]
    fn a_process_whose_turn_is_starting_is_work_in_flight() {
        let kernel = painting();
        assert!(!kernel.owner_work_in_flight(), "control: at rest");
        let row = ProcessId::row("Page", "r1");
        let _ = kernel.owner_pool().procs.with_or_new(&row, |proc| proc.starting = 1);
        assert!(kernel.owner_work_in_flight());
        kernel.owner_pool().procs.with(&row, |proc| proc.starting = 0);
        assert!(!kernel.owner_work_in_flight(), "control: at rest again");
    }

    /// What the program holds after a paint of `main` arrives that was made before `drop_it`, or after it.
    fn held_after_drop(made_before: bool, drop_it: impl FnOnce(&RuntimeKernel)) -> usize {
        let kernel = painting();
        kernel.renders.host_painted(&program(), "Other", "side", Some(&drawn()));
        let early = kernel.renders.made_to_send();
        drop_it(&kernel);
        let made = if made_before { early } else { kernel.renders.made_to_send() };
        let before = kernel.renders.held_for(&program());
        kernel.renders.apply(&program(), paint_main(made));
        kernel.renders.held_for(&program()) - before
    }

    #[test]
    fn a_paint_made_before_its_trait_was_forgotten_is_dropped() {
        assert_eq!(held_after_drop(true, |kernel| kernel.renders.forget_traits(&program(), ["Page"])), 0);
    }

    #[test]
    fn control_a_paint_made_after_its_trait_was_forgotten_is_kept() {
        assert_eq!(held_after_drop(false, |kernel| kernel.renders.forget_traits(&program(), ["Page"])), 1);
    }

    #[test]
    fn a_paint_made_before_the_renders_were_cleared_is_dropped() {
        let kernel = painting();
        kernel.renders.host_painted(&program(), "Other", "side", Some(&drawn()));
        let early = kernel.renders.made_to_send();
        kernel.renders.clear(&program());
        kernel.renders.apply(&program(), paint_main(early));
        assert_eq!(kernel.renders.held_for(&program()), 0);
    }

    #[test]
    fn a_paint_older_than_the_host_paint_of_its_slot_is_dropped() {
        assert_eq!(held_after_drop(true, |kernel| kernel.renders.host_painted(&program(), "Page", "main", Some(&drawn()))), 0);
    }

    #[test]
    fn an_older_paint_of_a_slot_does_not_replace_a_newer_one() {
        let kernel = painting();
        let (older, newer) = (kernel.renders.made_to_send(), kernel.renders.made_to_send());
        let null = |made| RenderWrite::Paint { trait_name: "Page".into(), entity_id: "r1".into(), renders: vec![("main".to_string(), Value::Null, Value::Null, None)], flushed: Box::default(), judged_for: None, made };
        kernel.renders.apply(&program(), null(newer));
        kernel.renders.apply(&program(), paint_main(older));
        assert_eq!(kernel.renders.held_for(&program()), 0, "the slot the newer paint cleared came back");
    }

    /// The instances told of a row write after a paint arrives that was made before `write`.
    fn told_of_write(write: bool) -> usize {
        let kernel = painting();
        let made = kernel.renders.made_to_send();
        if write {
            kernel.renders.mark_rows_changed(&std::collections::BTreeSet::from(["Ask".to_string()]));
        }
        kernel.renders.apply(&program(), paint_main(made));
        kernel.renders.take_rows_written(&program(), |held| Some(held.to_string())).len()
    }

    #[test]
    fn a_row_write_between_a_paint_and_its_record_is_still_told() {
        assert_eq!(told_of_write(true), 1);
    }

    #[test]
    fn control_a_paint_with_no_write_since_is_told_nothing() {
        assert_eq!(told_of_write(false), 0);
    }

    /// What the program holds after a paint of `main` and then `drop_it`, sent with a number taken before the paint or
    /// after it.
    fn held_after_late_drop(sent_before: bool, drop_it: fn(u64) -> RenderWrite) -> usize {
        let kernel = painting();
        let early = kernel.renders.made_to_send().at;
        kernel.renders.apply(&program(), paint_main(kernel.renders.made_to_send()));
        let at = if sent_before { early } else { kernel.renders.made_to_send().at };
        kernel.renders.apply(&program(), drop_it(at));
        kernel.renders.held_for(&program())
    }

    fn forget_page(at: u64) -> RenderWrite {
        RenderWrite::Forget { traits: vec!["Page".into()], at }
    }

    fn clear_all(at: u64) -> RenderWrite {
        RenderWrite::Clear { at }
    }

    #[test]
    fn a_forget_sent_before_a_paint_leaves_it() {
        assert_eq!(held_after_late_drop(true, forget_page), 1);
    }

    #[test]
    fn control_a_forget_sent_after_a_paint_removes_it() {
        assert_eq!(held_after_late_drop(false, forget_page), 0);
    }

    #[test]
    fn a_clear_sent_before_a_paint_leaves_it() {
        assert_eq!(held_after_late_drop(true, clear_all), 1);
    }

    #[test]
    fn control_a_clear_sent_after_a_paint_removes_it() {
        assert_eq!(held_after_late_drop(false, clear_all), 0);
    }

    #[test]
    fn a_called_run_that_fails_answers_its_error() {
        let mut out = crate::kernel::dispatch_run::CalledOut::default();
        assert!(out.answer(Some(crate::kernel::KernelError::Internal("failed".into()))).is_err());
    }

    #[test]
    fn two_answer_continuations_of_one_process_run_in_arrival_order() {
        let kernel = served();
        let (tx, rx) = std::sync::mpsc::channel();
        let posted = Arc::clone(&kernel);
        kernel.post_host_run(None, false, Box::new(move |_| {
            for name in ["first", "second"] {
                let tx = tx.clone();
                continue_posted(&posted, move || tx.send(name).expect("the test still listens"));
            }
        }));
        kernel.settle_host_work();
        let ran: Vec<&str> = (0..2).map(|_| rx.recv_timeout(std::time::Duration::from_secs(5)).expect("a continuation ran")).collect();
        assert_eq!(ran, ["first", "second"]);
    }

    #[test]
    fn control_an_answer_continuation_runs_before_ordinary_mail() {
        let kernel = served();
        let (tx, rx) = std::sync::mpsc::channel();
        let posted = Arc::clone(&kernel);
        kernel.post_host_run(None, false, Box::new(move |_| {
            let mail = tx.clone();
            posted.post_host_run(None, false, Box::new(move |_| mail.send("mail").expect("the test still listens")));
            continue_posted(&posted, move || tx.send("answer").expect("the test still listens"));
        }));
        kernel.settle_host_work();
        let ran: Vec<&str> = (0..2).map(|_| rx.recv_timeout(std::time::Duration::from_secs(5)).expect("both ran")).collect();
        assert_eq!(ran, ["answer", "mail"]);
    }

    #[test]
    fn two_parked_turns_of_one_process_resume_in_the_order_they_were_resumed() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let id = line("k1");
        pool.procs.with_or_new(&id, |proc| proc.queued = true);
        for (what, how) in [("first", Deposit::Front), ("second", Deposit::Front), ("yielded", Deposit::Next)] {
            let turn = YieldedTurn { what: what.into(), ..parked_turn(kernel.program_turn().idle_continuation()) };
            pool.send_front(id.clone(), Box::new(turn), None, how, None);
        }
        let order = pool.procs.with(&id, |proc| {
            let order: Vec<String> = proc.messages().filter_map(|message| match message {
                OwnerMessage::Continue(turn, _) => Some(turn.what.clone()),
                _ => None,
            }).collect();
            while proc.take(0).is_some() {}
            proc.queued = false;
            order
        });
        assert_eq!(order.expect("the mailbox"), ["yielded", "first", "second"]);
    }

    /// Post each `(name, resume)` run to the program's process from a turn of it, and answer the order they ran in.
    fn ran_order(runs: [(&'static str, bool); 2]) -> Vec<&'static str> {
        let kernel = served();
        let (tx, rx) = std::sync::mpsc::channel();
        let posted = Arc::clone(&kernel);
        kernel.post_host_run(None, false, Box::new(move |_| {
            for (name, resume) in runs {
                let tx = tx.clone();
                posted.post_host_run(None, resume, Box::new(move |_| tx.send(name).expect("the test still listens")));
            }
        }));
        kernel.settle_host_work();
        (0..2).map(|_| rx.recv_timeout(std::time::Duration::from_secs(5)).expect("a run ran")).collect()
    }

    #[test]
    fn two_announced_mounts_of_one_process_settle_in_order() {
        assert_eq!(ran_order([("first", true), ("second", true)]), ["first", "second"]);
    }

    #[test]
    fn control_a_front_deposit_still_runs_before_ordinary_mail() {
        assert_eq!(ran_order([("mail", false), ("resume", true)]), ["resume", "mail"]);
    }

    fn served_frame(frame: &str) -> Work {
        Work::Frame(Arc::from(frame))
    }

    /// Whether the tick pass may wait for `Driver.t` when asked from the turn that runs the rest of a turn that is part
    /// of `part_of`, while the program waits on store call `f`.
    fn resumed_rest_may_await_the_tick(part_of: Option<Work>) -> bool {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        let to = kernel.place_of_site("Line", "k1");
        pool.procs.with_or_new(&row, |proc| proc.queued = true);
        pool.procs.with_or_new(&ProcessId::Program, |proc| proc.waits.push((u64::MAX, vec![served_frame("f")])));
        let mut parking = MailboxTurn::new(pool.id(), to, MessageKind::Other, row.clone());
        let tags = Arc::get_mut(&mut parking).expect("unshared");
        if let Some(work) = part_of {
            tags.origin = tags.origin.also(work);
        }
        kernel.park_turn(&kernel.mailbox_turn(parking), parked_turn(kernel.program_turn().idle_continuation()));
        let rest = pool.procs.with(&row, |proc| proc.take(0)).flatten().expect("the rest is queued");
        let resumed = pool.tagged_mailbox_turn(to, MessageKind::Other, row.clone(), &rest.message);
        let ask = super::super::process_drive::AskId::of_parked(row.clone());
        let entry = pool.note_asking(&kernel.mailbox_turn(resumed), &row, ask.clone(), None);
        let may = pool.await_tick(&ask, &driver_tick());
        drop((entry, rest));
        pool.procs.with(&ProcessId::Program, |proc| proc.waits.clear());
        pool.procs.with(&row, |proc| proc.queued = false);
        may
    }

    #[test]
    fn a_resumed_rest_keeps_the_store_call_and_firing_of_the_turn_that_parked() {
        assert!(!resumed_rest_may_await_the_tick(Some(served_frame("f"))), "the store call it serves was lost");
        let (trait_name, tick) = driver_tick();
        assert!(!resumed_rest_may_await_the_tick(Some(Work::Tick(trait_name, tick))), "the firing it is a chain of was lost");
    }

    #[test]
    fn control_a_resumed_rest_of_an_untagged_turn_carries_no_tag() {
        assert!(resumed_rest_may_await_the_tick(None));
    }

    /// Whether the turn that steps a unit called by a turn that serves `serves` is part of store call `f`.
    fn called_turn_serves(serves: Option<&'static str>) -> bool {
        let (done, got) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = keyed_rows();
            let pool = Arc::clone(kernel.owner_pool());
            let row = line("k1");
            let to = kernel.place_of_site("Line", "k1");
            pool.procs.with_or_new(&row, |proc| proc.queued = true);
            let from = Some(pool.session_scheduler("viewer"));
            let mut sending = MailboxTurn::new(pool.id(), from, MessageKind::Other, ProcessId::viewer("viewer"));
            if let Some(frame) = serves {
                let tags = Arc::get_mut(&mut sending).expect("unshared");
                tags.origin = tags.origin.also(served_frame(frame));
            }
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            let parked = kernel.mailbox_turn(sending).start_dispatch("Line", Some("k1"), "WORK", Value::Null, None, None);
            let call = pool.procs.with(&row, |proc| proc.take(0)).flatten().expect("the call is queued");
            let called = pool.tagged_mailbox_turn(to, MessageKind::Other, row.clone(), &call.message);
            drop((call, parked));
            pool.procs.with(&row, |proc| proc.queued = false);
            let _ = done.send(called.origin.part_of(&served_frame("f")));
        });
        got.recv_timeout(std::time::Duration::from_secs(5)).expect("the call is sent and its sender does not wait in place")
    }

    #[test]
    fn a_called_units_turn_keeps_the_store_call_of_the_turn_that_called() {
        assert!(called_turn_serves(Some("f")), "the store call it serves was lost");
    }

    #[test]
    fn control_a_called_units_turn_of_an_untagged_caller_carries_no_store_call() {
        assert!(!called_turn_serves(None));
    }

    /// `Asker`'s `GO`, run by the program on a turn tagged `serves`, dispatches `Desk.Target.HIT` to session `v`, which a
    /// held turn waiting on store call `f` occupies when `held`. Answers how many messages that session is left with.
    fn own_dispatch_left_queued(serves: &'static str, held: bool) -> usize {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = served_on(true, json!({ "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", "Desk.Target.HIT", {}, { "emit": { "success": "DONE", "failure": "REFUSED" } }]] },
                        { "from": "idle", "to": "idle", "event": "DONE" },
                        { "from": "idle", "to": "idle", "event": "REFUSED" }] } },
                    { "name": "Target", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "HIT", "input": true, "payloadSchema": [] }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "HIT" }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }] }] }] }));
            kernel.viewer_owner("v").expect("a served program has session kernels");
            let pool = Arc::clone(kernel.owner_pool());
            let session = ProcessId::viewer("v");
            if held {
                pool.procs.with_or_new(&session, |proc| {
                    proc.held += 1;
                    proc.waits.push((u64::MAX, vec![served_frame("f")]));
                });
            }
            let start = super::super::viewer_dispatch::event_start("Asker".to_string(), Some(crate::process_result::RUNTIME_SINGLETON.to_string()), "GO".to_string(), Value::Null, None, None, None);
            let mut go = super::super::viewer_dispatch::ViewerDispatch::new(Some("v".to_string()), None, start);
            go.origin = Origin::root().also(served_frame(serves));
            let reply = kernel.program_turn().post_dispatch(go, super::super::viewer_dispatch::PostTo::Program);
            reply.wait().expect("the asker is answered");
            let _ = done.send(pool.procs.with(&session, |proc| proc.queue.len()).unwrap_or(0));
        });
        result.recv_timeout(std::time::Duration::from_secs(10)).expect("the dispatch ends: a wait cycle was not refused")
    }

    // EXEC-CONC-14: a dispatch made while serving a store call carries it, so a cycle through it is refused.
    #[test]
    fn a_dispatch_made_while_serving_a_store_call_is_refused_where_that_call_is_waited_on() {
        assert_eq!(own_dispatch_left_queued("f", true), 0);
    }

    #[test]
    fn control_a_dispatch_serving_a_store_call_nobody_waits_on_is_delivered() {
        assert_eq!(own_dispatch_left_queued("f", false), 0);
    }

    fn parked_turn(continuation: crate::resumable::DispatchContinuation) -> YieldedTurn {
        YieldedTurn { continuation, held: None, what: "parked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() }
    }

    // EXEC-CONC-9a: a turn parked with no reply left to wait on is ready. Its rest is its process's next message, ahead of
    // the other mail, and nothing of it runs on the parking turn's stack.
    #[test]
    fn a_turn_parked_with_nothing_to_wait_on_resumes_through_its_mailbox_front() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        pool.procs.with_or_new(&row, |proc| {
            proc.queued = true;
            proc.put(tick_message(), Deposit::PastBound, None, 0);
        });
        let turn = row_turn(&kernel, "k1");
        let rest = parked_turn(kernel.program_turn().idle_continuation());
        let dispatch = rest.continuation.dispatch_id();
        kernel.park_turn(&turn, rest);
        pool.procs.with(&row, |proc| {
            assert_eq!(proc.queue.len(), 2, "the rest was not queued on its process");
            assert!(matches!(proc.messages().next(), Some(OwnerMessage::Continue(rest, _)) if rest.continuation.running && rest.continuation.dispatch_id() == dispatch), "the rest is not the front message");
            while proc.take(0).is_some() {}
            proc.queued = false;
        });
        assert_eq!(turn.rest(), (Some(dispatch), false));
        assert_eq!(kernel.parked_call_count(), 0);
    }

    // Control: a turn whose child waits on an open store call parks, and its mailbox gets nothing.
    #[test]
    fn a_turn_parked_on_an_open_child_stays_parked() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        pool.procs.with_or_new(&row, |proc| proc.queued = true);
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-child".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
        let call = StoreCall::new(&ask.key, None);
        let mut child = kernel.program_turn().idle_continuation();
        child.store = Some(Box::new(crate::resumable::StoreLeg { ask, call, seed: None, round: None }));
        let mut parent = kernel.program_turn().idle_continuation();
        parent.children.push_back(child);
        kernel.park_turn(&row_turn(&kernel, "k1"), parked_turn(parent));
        assert_eq!(kernel.parked_call_count(), 1, "the turn did not park");
        assert_eq!(pool.procs.with(&row, |proc| proc.queue.len()), Some(0), "a turn with an open child was queued");
        let parked = pool.procs.with(&row, |proc| std::mem::take(&mut proc.parked));
        drop(parked);
        pool.procs.with_or_new(&row, |proc| proc.queued = false);
    }

    /// `key`'s frame mailbox marked as running, so what is sent to it queues and no scheduler takes it until the mark drops.
    fn running_store_call(pool: &Arc<OwnerPool>, key: &str) -> impl Drop {
        struct Running(Arc<OwnerPool>, ProcessId);
        impl Drop for Running {
            fn drop(&mut self) {
                self.0.procs.with(&self.1, |proc| {
                    proc.queued = false;
                    while proc.take(0).is_some() {}
                });
                self.0.rest(&self.1);
            }
        }
        pool.procs.with_or_new(&frame(key), |proc| proc.queued = true);
        Running(Arc::clone(pool), frame(key))
    }

    fn mail_to_store_call_of(pool: &Arc<OwnerPool>, key: &str, message: OwnerMessage) -> bool {
        pool.mail(frame(key), message)
    }

    fn clear_store_call_of(pool: &OwnerPool, key: &str) {
        pool.procs.with(&frame(key), |proc| while proc.take(0).is_some() {});
    }

    fn refused_completion(key: &str) -> OwnerMessage {
        OwnerMessage::Completion(OwnerCompletion { site: crate::resumable::CallSite { orbital: None, trait_name: "Driver".into(), follow_on: true, entity_id: "store-full".into(), emit: Default::default() }, key: key.into(), kind: CompletionKind::Ended, receipt: None, receiver: frame(key), context: Arc::default() })
    }

    fn booked_completion(receiver: ProcessId, session: Option<&str>) -> OwnerMessage {
        let context = Arc::new(crate::kernel::viewer_dispatch::RunContext::at_boundary(session.map(Arc::from)));
        OwnerMessage::Completion(OwnerCompletion { site: crate::resumable::CallSite { orbital: None, trait_name: "Driver".into(), follow_on: true, entity_id: "row-1".into(), emit: Default::default() }, key: "k".into(), kind: CompletionKind::Ended, receipt: None, receiver, context })
    }

    /// `Line` is mounted on `boot` only (one program-wide instance), `Tab` on a page (one instance per session).
    fn placed() -> Arc<RuntimeKernel> {
        served_with(json!({ "name": "placed", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Line", "linkedEntity": "Job", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }] } },
                { "name": "Tab", "linkedEntity": "Job", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }] } }],
            "pages": [
                { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] },
                { "name": "Front", "path": "/", "traits": [{ "ref": "Tab" }] }] }] }))
    }

    fn receiver_of(trait_name: &str) -> ProcessId {
        let site = crate::resumable::CallSite { orbital: None, trait_name: trait_name.into(), follow_on: false, entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(), emit: Default::default() };
        let context = crate::kernel::viewer_dispatch::RunContext::at_boundary(Some(Arc::from("scratch-0")));
        placed().completion_receiver_for(Some(&site), None, &context)
    }

    /// The process that stepped `ana`'s posted `GO` to `trait_name`, and whether its transition ran.
    fn stepped_by(trait_name: &str) -> (ProcessId, bool) {
        use crate::kernel::viewer_dispatch::{event_start, PostTo, ViewerDispatch};
        let kernel = placed();
        let ran_in = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&ran_in);
        let start = event_start(trait_name.to_string(), None, "GO".to_string(), Value::Null, None, None, None).around(move |turn, run| {
            *seen.lock().unwrap() = turn.mailbox().map(|mailbox| mailbox.process.clone());
            run(turn)
        });
        let outcomes = kernel.host_turn(Some("ana")).post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().unwrap();
        let executed = outcomes.iter().any(|(name, result)| name == trait_name && result.executed);
        let process = ran_in.lock().unwrap().clone().expect("the dispatch was a mailbox message");
        (process, executed)
    }

    #[test]
    fn a_viewers_event_to_a_boot_page_trait_is_stepped_in_the_program_process() {
        assert_eq!(stepped_by("Line"), (ProcessId::Program, true));
    }

    #[test]
    fn control_a_viewers_event_to_a_route_page_trait_is_stepped_in_the_viewers_process() {
        assert_eq!(stepped_by("Tab"), (ProcessId::part("ana", "Tab"), true));
    }

    /// Where `ana`'s session trait `K` had `trait_name`'s `GO` stepped by `kernel/submit "self"`: whether the program
    /// process ran it, and the self steps the dispatch collected.
    fn self_stepped(trait_name: &str) -> (bool, Vec<String>) {
        use crate::kernel::viewer_dispatch::{event_start, PostTo, ViewerDispatch};
        let kernel = served_with(json!({ "name": "selves", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
            "traits": [
                { "name": "Line", "linkedEntity": "Job", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }] } },
                { "name": "Tab", "linkedEntity": "Job", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }] } },
                { "name": "K", "linkedEntity": "Job", "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "events": [{ "key": "KERNEL_DISPATCH", "name": "Kernel dispatch", "payloadSchema": [{ "name": "trait", "type": "string", "required": true }] }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "KERNEL_DISPATCH", "effects": [
                        ["kernel/submit", "self", [{ "commit": { "trait": "@payload.trait", "event": "GO", "payload": {} } }]]] }] } }],
            "pages": [
                { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] },
                { "name": "Front", "path": "/", "traits": [{ "ref": "Tab" }, { "ref": "K" }] }] }] }));
        let steps = crate::kernel::viewer_scope::SelfSteps::new(orbital_core_base::sync::Mutex::new(Some(Vec::new())));
        let collecting = crate::kernel::viewer_scope::SelfSteps::clone(&steps);
        let payload = from_json_value::<Value>(&json!({ "trait": trait_name })).unwrap();
        let start = event_start("K".to_string(), None, "KERNEL_DISPATCH".to_string(), payload, None, None, None).around(move |turn, run| {
            let _collecting = turn.enter_collecting(collecting);
            run(turn)
        });
        kernel.host_turn(Some("ana")).post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().unwrap();
        let in_program = kernel.step_costs().iter().any(|(owner, stepped, event, ..)| owner == "program" && stepped == trait_name && event == "GO");
        let collected = steps.lock().take().unwrap_or_default().into_iter().filter(|(_, result)| result.executed).map(|(name, _)| name).collect();
        (in_program, collected)
    }

    #[test]
    fn a_self_step_of_a_boot_page_trait_from_a_viewers_turn_is_stepped_in_the_program_process() {
        assert_eq!(self_stepped("Line"), (true, vec!["Line".to_string()]));
    }

    #[test]
    fn control_a_self_step_of_a_route_page_trait_is_stepped_in_the_viewers_process() {
        assert_eq!(self_stepped("Tab"), (false, vec!["Tab".to_string()]));
    }

    // A program turn working in a viewer's session (a keyed row's completion) mails that session's instance its step.
    #[test]
    fn a_program_turns_delivery_to_a_viewers_session_trait_is_sent_to_that_viewers_process() {
        let kernel = placed();
        let turn = kernel.message_turn(ProcessId::Program).detached();
        let owner = turn.unit_owner_in("Tab", None, false, Some("ana")).unwrap();
        assert!(matches!(owner, UnitOwner::Send(_, to) if to == ProcessId::part("ana", "Tab")));
    }

    #[test]
    fn control_a_program_turns_delivery_in_the_program_session_steps_in_the_program() {
        let kernel = placed();
        let turn = kernel.message_turn(ProcessId::Program).detached();
        assert!(matches!(turn.unit_owner_in("Tab", None, false, None).unwrap(), UnitOwner::Here));
    }

    #[test]
    fn a_program_wide_or_scheduled_instance_keeps_one_record_for_every_session() {
        assert_eq!(placed().record_session("Line", crate::process_result::RUNTIME_SINGLETON, Some("ana")), None);
        assert_eq!(keyed_rows().record_session("Line", "k1", Some("ana")), None);
    }

    #[test]
    fn control_a_session_placed_instance_keeps_its_record_in_its_session() {
        assert_eq!(placed().record_session("Tab", crate::process_result::RUNTIME_SINGLETON, Some("ana")), Some("ana"));
    }

    #[test]
    fn a_viewers_turn_reads_a_program_and_a_scheduled_rows_state_from_their_owner() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        assert_eq!(placed().host_turn(Some("ana")).row_process("Line", one), Some(ProcessId::Program));
        assert_eq!(keyed_rows().host_turn(Some("ana")).row_process("Line", "k1"), Some(line("k1")));
    }

    #[test]
    fn a_scheduled_rows_frames_composed_and_carried_row_are_read_from_the_rows_record() {
        let kernel = keyed_rows();
        let ana = kernel.host_turn(Some("ana"));
        ana.with_frames_mut("Line", "k1", |frames| frames.insert_at("Line", "k1", crate::shared_entity::SharedEntity::empty_object()));
        ana.set_carried_row("Line", ("Line".to_string(), "k1".to_string()), Some("r1".to_string()));
        ana.set_composed("Line", "k1", Some(Default::default()));
        let ben = kernel.host_turn(Some("ben"));
        assert!(ben.with_frames("Line", "k1", |frames| frames.get_at("Line", "k1").is_some()), "the row's frame is in ana's record");
        assert_eq!(ben.carried_row("Line", "Line", "k1").as_deref(), Some("r1"));
        assert!(ben.composed_of("Line", "k1").is_some(), "the row's composed payload is in ana's record");
    }

    #[test]
    fn a_scheduled_rows_postponed_delivery_is_kept_in_the_rows_record() {
        let kernel = keyed_rows();
        kernel.records.postpone(crate::kernel::process::ProcessRef::Row("Line", "k1"), ("Line".to_string(), "k1".to_string()), Box::new(super::SentUnit::resting_at("Line", "k1")));
        assert!(kernel.host_turn(Some("ana")).postponed_holds("Line", "k1"));
    }

    #[test]
    fn control_a_sessions_frame_is_not_read_by_another_session() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        let kernel = placed();
        kernel.host_turn(Some("ana")).with_frames_mut("Tab", one, |frames| frames.insert_at("Tab", one, crate::shared_entity::SharedEntity::empty_object()));
        assert!(!kernel.host_turn(Some("ben")).with_frames("Tab", one, |frames| frames.get_at("Tab", one).is_some()));
    }

    // Pillar 1: the process a viewer's turn is held in and entered by comes from the one owner lookup.
    #[test]
    fn a_viewers_process_for_its_session_instance_is_the_one_the_owner_lookup_names() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        let kernel = placed();
        assert_eq!(kernel.viewer_process(Some(("Tab", one)), "ana"), kernel.owner_of_instance("Tab", one, Some("ana")));
    }

    #[test]
    fn control_a_viewers_turn_on_a_program_wide_or_row_instance_stays_in_the_viewers_process() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        assert_eq!(placed().viewer_process(Some(("Line", one)), "ana"), ProcessId::viewer("ana"));
        assert_eq!(keyed_rows().viewer_process(Some(("Line", "k1")), "ana"), ProcessId::viewer("ana"));
        assert_eq!(placed().viewer_process(None, "ana"), ProcessId::viewer("ana"));
    }

    #[test]
    fn control_a_viewers_turn_reads_its_own_instances_state_from_its_session() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        assert_eq!(placed().host_turn(Some("ana")).row_process("Tab", one), Some(ProcessId::part("ana", "Tab")));
    }

    /// `owner_of_instance` of each `(trait, row, thread session, expected)` line.
    fn assert_instance_records(kernel: &RuntimeKernel, table: &[(&str, &str, Option<&str>, ProcessId)]) {
        for (trait_name, row, session, expected) in table {
            assert_eq!(kernel.owner_of_instance(trait_name, row, *session), *expected, "{trait_name} row {row} session {session:?}");
        }
    }

    /// Traits on a route page, an `http` page, both, and `boot` with each `stepOwner`; `per` ones listen to `Desk`.
    fn declared() -> Arc<RuntimeKernel> {
        let plain = |name: &str, owner: Option<&str>| {
            let mut declared = json!({ "name": name, "linkedEntity": "Job", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "WORK" }] } });
            if let Some(owner) = owner {
                declared["config"] = json!({ "stepOwner": { "type": "string", "default": owner } });
            }
            declared
        };
        let keyed = |name: &str, owner: Option<&str>| {
            let mut declared = plain(name, owner);
            declared["listens"] = json!([{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }]);
            declared
        };
        let desk = json!({ "name": "Desk", "linkedEntity": "Job",
            "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } });
        served_with(json!({ "name": "declared", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                desk,
                keyed("Routed", None),
                keyed("Both", None),
                plain("Poll", None),
                keyed("Hook", None),
                plain("Owned", Some("program")),
                keyed("OwnedKeyed", Some("program")),
                plain("Viewed", Some("viewer")),
                keyed("ViewedKeyed", Some("viewer")),
                plain("Rowed", Some("row"))],
            "pages": [
                { "name": "Front", "path": "/", "traits": [{ "ref": "Routed" }, { "ref": "Both" }] },
                { "name": "Api", "path": "", "protocol": "http", "traits": [{ "ref": "Poll" }, { "ref": "Hook" }, { "ref": "Both" }] },
                { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Owned" }, { "ref": "OwnedKeyed" }, { "ref": "Viewed" }, { "ref": "ViewedKeyed" }, { "ref": "Rowed" }] }] }] }))
    }

    #[test]
    fn instance_record_of_route_boot_and_per_boot_traits() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        assert_instance_records(&placed(), &[
            ("Tab", one, Some("ana"), ProcessId::part("ana", "Tab")),
            ("Tab", one, None, ProcessId::Program),
            ("Line", one, Some("ana"), ProcessId::Program),
            ("Line", one, None, ProcessId::Program),
        ]);
        assert_instance_records(&keyed_rows(), &[
            ("Line", "k1", Some("ana"), line("k1")),
            ("Line", "k1", None, line("k1")),
            ("Line", one, Some("ana"), ProcessId::Program),
        ]);
    }

    #[test]
    fn instance_record_of_route_per_and_endpoint_traits() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        assert_instance_records(&declared(), &[
            // EXEC-CONC-15 (owner 2026-12-31): every keyed trait on `Job` steps a row in its one process, which `Routed` names.
            // EXEC-DIST-9 (owner 2026-12-27): a route page's `per` row is one process per key, shared by sessions.
            ("Routed", "k1", Some("ana"), ProcessId::row("Routed", "k1")),
            ("Routed", "k1", None, ProcessId::row("Routed", "k1")),
            ("Routed", one, Some("ana"), ProcessId::Program),
            // A route page and an endpoint page: not endpoint only, so as the route one.
            ("Both", "k1", Some("ana"), ProcessId::row("Routed", "k1")),
            ("Poll", one, Some("ana"), ProcessId::part("ana", "Poll")),
            ("Poll", one, None, ProcessId::Program),
            ("Hook", "k1", Some("ana"), ProcessId::row("Routed", "k1")),
            ("Hook", "k1", None, ProcessId::row("Routed", "k1")),
        ]);
    }

    #[test]
    fn instance_record_of_stated_step_owners() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        assert_instance_records(&declared(), &[
            ("Owned", one, Some("ana"), ProcessId::Program),
            ("OwnedKeyed", "k1", Some("ana"), ProcessId::row("Routed", "k1")),
            ("OwnedKeyed", one, Some("ana"), ProcessId::Program),
            ("Viewed", one, Some("ana"), ProcessId::part("ana", "Viewed")),
            ("Viewed", one, None, ProcessId::Program),
            ("ViewedKeyed", "k1", Some("ana"), ProcessId::row("Routed", "k1")),
            ("ViewedKeyed", one, Some("ana"), ProcessId::part("ana", "Routed")),
            ("Rowed", one, Some("ana"), ProcessId::Program),
        ]);
    }

    #[test]
    fn instance_record_of_a_store_driver_trait_and_a_held_store_calls_row() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        assert_instance_records(&served_with(tick_store_program()), &[
            ("RowsDriver", one, Some("ana"), ProcessId::Program),
            ("RowsDriver", one, None, ProcessId::Program),
        ]);
        let kernel = served();
        kernel.open_store_call_for_test("store-9");
        assert_instance_records(&kernel, &[
            ("Driver", "store-9", Some("ana"), ProcessId::store_call("store-9")),
            ("Driver", "store-9", None, ProcessId::store_call("store-9")),
            ("Driver", one, Some("ana"), ProcessId::Program),
        ]);
    }

    #[test]
    fn a_visitors_ask_on_a_program_wide_instance_completes_in_the_process_that_owns_it() {
        assert_eq!(receiver_of("Line"), ProcessId::Program);
    }

    #[test]
    fn control_a_visitors_ask_on_a_session_placed_instance_completes_in_the_visitors_session() {
        assert_eq!(receiver_of("Tab"), ProcessId::part("scratch-0", "Tab"));
    }

    #[test]
    fn a_completion_goes_to_the_receiver_booked_at_its_ask_even_when_its_context_session_differs() {
        let kernel = served();
        let pool = kernel.owner_pool();
        let booked = ProcessId::viewer("ana");
        assert_eq!(pool.process_of(Some(0), &booked_completion(booked.clone(), Some("bo"))), booked);
    }

    #[test]
    fn control_a_completion_booked_for_the_program_goes_to_the_program_whatever_its_context_session() {
        let kernel = served();
        let pool = kernel.owner_pool();
        assert_eq!(pool.process_of(Some(0), &booked_completion(ProcessId::Program, Some("bo"))), ProcessId::Program);
        assert_eq!(pool.process_of(Some(0), &booked_completion(ProcessId::Program, None)), ProcessId::Program);
    }

    /// The call of `store-full`, whose frame mailbox is held, then `send` sent while the mailbox holds `fill` messages.
    fn call_after_a_send_to_a_frame_holding(fill: usize, send: impl FnOnce(&Arc<OwnerPool>)) -> (Arc<RuntimeKernel>, super::super::store_park::StoreCall) {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-full".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
        let call = {
            let _hold = running_store_call(&pool, "store-full");
            let call = kernel.program_turn().ask_driver(ask, false, None).call;
            settled(&kernel);
            fill_store_call(&pool, fill);
            send(&pool);
            settled(&kernel);
            clear_store_call(&pool);
            call
        };
        (kernel, call)
    }

    // EXEC-CALL-1: a frame completion a full mailbox refuses ends the call its key names, refused, so its asker does not
    // wait for an answer that will not run.
    #[test]
    fn a_full_frame_mailbox_ends_the_call_of_a_refused_completion() {
        let (_kernel, call) = call_after_a_send_to_a_frame_holding(MAILBOX_BOUND, |pool| {
            mail_to_store_call(pool, refused_completion("store-full"));
        });
        assert!(call.ready(), "the refused completion's call was not ended");
        assert!(matches!(call.reply(), Some(Err(super::call::Down::Refused(why))) if why.contains("mailbox is full")));
    }

    #[test]
    fn control_a_frame_completion_a_mailbox_has_room_for_leaves_its_call_open() {
        let (_kernel, call) = call_after_a_send_to_a_frame_holding(0, |pool| {
            mail_to_store_call(pool, refused_completion("store-full"));
        });
        assert!(!call.ready(), "a completion that was not refused ended its call");
    }

    // A call whose message is dropped unrun (its owner or its mailbox went) wakes its caller with a failure, and the
    // call counts return to zero.
    #[test]
    fn an_owner_call_dropped_unanswered_wakes_its_caller_with_a_failure() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(&kernel.owners);
        pool.calls.lock().open += 1;
        let (call, slot) = OwnerCall::new(CalledSlot::default(), &pool, &kernel.program_turn());
        drop(call);
        assert!(super::super::scheduler::host_wait::wait_for_reply(Some(&pool), &slot).expect("outside a turn").is_err(), "the caller was not woken with a failure");
        assert_eq!(kernel.owner_call_counts(), (0, 0));
    }

    fn driver_tick() -> (String, String) {
        ("Driver".to_string(), "t".to_string())
    }

    /// A firing of `Driver.t` with `chains` chains, one of them parked on a host ask as `run_taken` leaves it.
    fn parked_tick_turn(chains: usize) -> (Arc<RuntimeKernel>, HostParked) {
        let kernel = served_here();
        kernel.owners.due_ticks.book.lock().open.insert(driver_tick(), chains);
        let message = kernel.message_turn(ProcessId::Program);
        let parked = kernel.park_for_host(&message, parked_turn(kernel.program_turn().idle_continuation()), None, true);
        let firing = Firing { tick: driver_tick(), resumed: None, part: false, join: None };
        assert!(!matches!(kernel.owners.due_ticks.ended(Some(firing), message.rest().0), FiringStep::Done), "control: a parked chain keeps the firing open");
        drop(message);
        (kernel, parked)
    }

    fn open_chains(kernel: &RuntimeKernel) -> Option<usize> {
        kernel.owners.due_ticks.book.lock().open.get(&driver_tick()).copied()
    }

    #[test]
    fn a_dropped_parked_tick_turn_ends_its_firing_and_the_tick_fires_again() {
        let (kernel, parked) = parked_tick_turn(1);
        assert_eq!(kernel.send_due_tick("Driver", "t"), DueTickSent::Coalesced);
        drop(parked);
        kernel.settle_host_work();
        assert_eq!(open_chains(&kernel), None, "the dropped turn's firing stayed open");
        held_mailbox(kernel.owner_pool(), &ProcessId::Program);
        assert_eq!(kernel.send_due_tick("Driver", "t"), DueTickSent::Sent);
        empty_mailbox(kernel.owner_pool(), &ProcessId::Program);
    }

    #[test]
    fn control_a_parked_tick_turn_answered_normally_ends_its_firing_once() {
        let (kernel, parked) = parked_tick_turn(2);
        parked.answer(Vec::new());
        kernel.settle_host_work();
        assert_eq!(open_chains(&kernel), Some(1), "the other chain's count was taken too, or none was");
    }

    #[test]
    fn an_abandoned_flight_of_a_tick_pass_leaves_the_tick_able_to_fire() {
        let config = crate::config::KernelConfig { service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..crate::support::config() };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
        kernel.serve_here();
        kernel.answer_calls_by_host();
        let program = json!({ "name": "ticked", "typeContractVersion": 1, "orbitals": [{
            "name": "Clock",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Pulse", "linkedEntity": "Beat",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                "ticks": [{ "name": "beat", "interval": 1, "runsInBackground": true, "effects": [["call-service", "svc", "work", {}]] }] }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Pulse" }] }] }] });
        kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
        let fire = || {
            let token = kernel.host_token().expect("a host-answered kernel has a runner");
            let (sent, reply) = kernel.post_due_tick("Pulse", "beat", token, None);
            kernel.settle_host_work();
            (token, sent, reply)
        };
        let (token, sent, _abandoned) = fire();
        assert_eq!(sent, DueTickSent::Sent);
        assert!(!kernel.posted_requests(token).is_empty(), "control: the tick is parked on the host");
        kernel.drop_posted(token);
        kernel.settle_host_work();
        assert!(!kernel.due_ticks_open(), "the abandoned turn's firing stayed open");
        let (token, sent, _reply) = fire();
        assert_eq!(sent, DueTickSent::Sent);
        kernel.drop_posted(token);
        kernel.settle_host_work();
    }

    // P5-4: a caller parked on a call is woken once when the callee's owner ends without answering (its mailbox or its
    // kernel went), and finds the failure in the slot.
    #[test]
    fn a_parked_callers_wake_runs_once_when_its_owner_ends_unanswered() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(&kernel.owners);
        pool.calls.lock().open += 1;
        let (call, slot) = OwnerCall::new(CalledSlot::default(), &pool, &kernel.program_turn());
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&woken);
        slot.when_ready(Box::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 0, "woken before any reply");
        drop(call);
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(slot.ready());
        assert!(super::super::scheduler::host_wait::wait_for_reply(Some(&pool), &slot).expect("outside a turn").is_err_and(|error| error.to_string().contains("owner ended")));
        assert!(slot.ready(), "a taken reply reads as not landed");
        assert_eq!(kernel.owner_call_counts(), (0, 0));
    }

    // A wake registered after the reply landed runs at once; a second reply does not replace the first.
    #[test]
    fn a_wake_registered_after_the_reply_runs_at_once_and_the_first_reply_stands() {
        let slot = CalledSlot::default();
        slot.fill(Err(super::call::Down::Ended("first".to_string())));
        slot.fill(Err(super::call::Down::Ended("second".to_string())));
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&woken);
        slot.when_ready(Box::new(move || seen.store(true, std::sync::atomic::Ordering::SeqCst)));
        assert!(woken.load(std::sync::atomic::Ordering::SeqCst));
        assert!(super::super::scheduler::host_wait::wait_for_reply(None, &slot).expect("outside a turn").is_err_and(|error| error.to_string().contains("first")));
    }

    // A pending call counts its caller as waiting until it is waited out or dropped unapplied (a parked dispatch dropped).
    #[test]
    fn a_pending_call_dropped_unapplied_stops_counting_its_caller() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(&kernel.owners);
        pool.calls.lock().waiting += 1;
        let pending = PendingCall { slot: Arc::new(CalledSlot::default()), pool: Arc::downgrade(&pool) };
        assert_eq!(kernel.owner_call_counts(), (0, 1));
        drop(pending);
        assert_eq!(kernel.owner_call_counts(), (0, 0));
    }

    fn until(what: &str, ready: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "never reached: {what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    // S9e (owner 2026-12-02): an entry on a turn that runs a step on a kernel is refused unless the turn answers its
    // holder's host ask; the answer's scope ends with it.
    #[test]
    fn an_entry_on_a_stepping_turn_is_refused_unless_it_answers_its_holders_ask() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner.clone());
        assert!(turn.admit_entry().is_ok(), "control: an entry on a turn running no step was refused");
        let unit = stepping(&turn);
        assert!(turn.admit_entry().is_err(), "an entry on a stepping turn was admitted");
        assert!(!turn.nested_here());
        {
            let answering = answering_its_holders_ask(&kernel, kernel.message_turn(owner));
            let _answering_unit = stepping(&answering);
            assert!(answering.admit_entry().is_ok(), "an answering entry was refused");
            assert!(answering.nested_here());
        }
        assert!(!turn.nested_here(), "the answer's turn is the answer's alone");
        assert!(turn.admit_entry().is_err(), "the answer's end admitted an entry");
        drop(unit);
        assert!(turn.admit_entry().is_ok());
    }

    // S9 (owner 2026-12-02): a kernel is no unit of exclusion. A step in one turn leaves another turn's entry on the same
    // kernel admitted, on this thread and on another.
    #[test]
    fn a_step_in_one_turn_leaves_another_turns_entry_on_the_kernel_admitted() {
        let kernel = keyed_rows();
        let site = kernel.owner_of_site("Line", "k1");
        let stepper = kernel.message_turn(site.clone());
        let _unit = stepping(&stepper);
        assert!(stepper.admit_entry().is_err(), "control: the stepping turn's own entry was admitted");
        assert!(kernel.message_turn(site.clone()).admit_entry().is_ok(), "a step in one turn refused another turn's entry");
        let other = Arc::clone(&kernel);
        assert!(std::thread::spawn(move || {
            other.message_turn(site).admit_entry().is_ok()
        }).join().unwrap(), "a step on another thread refused an entry");
    }

    // P-058 slice 1, now by the process: a message for a process whose own message is parked stays in its mailbox, the
    // mailbox idle and no thread waiting; the process's release runs it, and a message for another process of the same
    // kernel runs meanwhile.
    #[test]
    fn a_message_for_a_held_process_waits_in_its_mailbox_and_runs_once_it_is_released() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = Some(pool.sessions);
        pool.procs.with_or_new(&line(""), Proc::hold_up);
        let held = SessionCallTurn { pool: Arc::clone(&pool), process: line(""), instance: None, holder: None };
        pool.mail(pool.process_of(to, &tick_message()), tick_message());
        until("the message is postponed", || idle_holding(&pool, &line(""), 1));
        drop(held);
        until("the message ran once its process was released", || idle_holding(&pool, &line(""), 0));
    }

    // G-ORBITAL-CORE-339: a session and the program follow the same hold rule. Held, each keeps a message no arm names in
    // its mailbox; released, each runs it.
    #[test]
    fn a_session_and_the_program_follow_the_same_hold_rule() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        for process in [ProcessId::Program, ProcessId::viewer("same-rule")] {
            let held = pool.hold(process.clone());
            assert!(pool.mail(process.clone(), tick_message()));
            until("the held process's message is postponed", || idle_holding(&pool, &process, 1));
            drop(held);
            until("the message ran once its process was released", || idle_holding(&pool, &process, 0));
        }
    }

    // G-ORBITAL-CORE-323: a message is no host start, so it takes no host hold of its own; a host run's message is a raw start.
    #[test]
    fn a_message_is_no_host_start_and_a_host_runs_message_is() {
        let kernel = served();
        let pool = kernel.owner_pool().id();
        let message = kernel.mailbox_turn(MailboxTurn::new(pool, None, MessageKind::Other, ProcessId::Program));
        assert!(message.hold_host_run("Driver", None).unwrap().is_none(), "a message took a host hold");
        let host_run = kernel.mailbox_turn(MailboxTurn::new(pool, None, MessageKind::HostRun, ProcessId::Program));
        let hold = host_run.hold_host_run("Driver", None).unwrap();
        assert!(hold.is_some(), "control: a host run's start took no hold");
    }

    // G-ORBITAL-CORE-339: one hold rule for every kind of process. A session whose own message is parked postpones a
    // message no arm names, as a row does; the control is the same message to a session nothing holds.
    #[test]
    fn a_message_for_a_held_session_waits_in_its_mailbox_as_a_held_rows_does() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let viewer = ProcessId::viewer("held-viewer");
        let free = ProcessId::viewer("free-viewer");
        pool.procs.with_or_new(&viewer, Proc::hold_up);
        let held = SessionCallTurn { pool: Arc::clone(&pool), process: viewer.clone(), instance: None, holder: None };
        assert!(pool.mail(viewer.clone(), tick_message()));
        assert!(pool.mail(free.clone(), tick_message()));
        until("control: the free session's message ran", || idle_holding(&pool, &free, 0));
        until("the held session's message is postponed", || idle_holding(&pool, &viewer, 1));
        drop(held);
        until("the message ran once its session was released", || idle_holding(&pool, &viewer, 0));
    }

    // G-ORBITAL-CORE-339: a dispatch of an ended session is ended by the message's viewer, whichever process it was mailed to.
    #[test]
    fn a_program_bound_dispatch_to_an_ended_session_is_ended_like_a_session_bound_one() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        for id in [ProcessId::Program, ProcessId::viewer("gone")] {
            let (reply, waiting) = pool.viewer_dispatches_reply_to();
            let start = super::super::viewer_dispatch::DispatchStart::new(super::super::viewer_dispatch::DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() }, |_| unreachable!("an ended session's dispatch never starts"));
            let dispatch = super::super::viewer_dispatch::ViewerDispatch::new(None, None, start);
            let thread = super::super::viewer_dispatch::ViewerThread { context: Arc::default() };
            let message = super::super::viewer_dispatch::ViewerMessage { dispatch, thread, viewer: "gone".to_string(), reply };
            pool.end_unrun(None, &id, OwnerMessage::Dispatch(Box::new(message)), Unrun::SessionEnded);
            assert!(matches!(waiting.wait(), Err(crate::resumable::DispatchError::Kernel(super::super::KernelError::SessionEnded { session })) if session == "gone"), "{id:?}");
        }
    }

    struct ReentersOnDrop {
        kernel: Arc<RuntimeKernel>,
        entered: std::sync::mpsc::Sender<usize>,
    }

    impl Drop for ReentersOnDrop {
        fn drop(&mut self) {
            let waiting = self.kernel.waiting_messages();
            let _ = self.entered.send(waiting);
        }
    }

    /// Mail `id`'s held mailbox a dispatch whose drop reads the process table; its waiter and what the drop reports.
    fn reentering_dispatch(kernel: &Arc<RuntimeKernel>, id: &ProcessId) -> (super::super::viewer_dispatch::ViewerReply, std::sync::mpsc::Receiver<usize>) {
        let pool = kernel.owner_pool();
        let (entered, dropped) = std::sync::mpsc::channel();
        let probe = ReentersOnDrop { kernel: Arc::clone(kernel), entered };
        let start = super::super::viewer_dispatch::DispatchStart::new(super::super::viewer_dispatch::DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() }, move |_| {
            let _probe = probe;
            unreachable!("a held mailbox runs nothing")
        });
        let (reply, waiting) = pool.viewer_dispatches_reply_to();
        let dispatch = super::super::viewer_dispatch::ViewerDispatch::new(None, None, start);
        let thread = super::super::viewer_dispatch::ViewerThread { context: Arc::default() };
        let message = super::super::viewer_dispatch::ViewerMessage { dispatch, thread, viewer: "ana".to_string(), reply };
        held_mailbox(pool, id);
        assert!(pool.mail(id.clone(), OwnerMessage::Dispatch(Box::new(message))));
        (waiting, dropped)
    }

    #[test]
    fn a_withdrawn_dispatchs_drop_can_reenter_the_process_table() {
        let kernel = keyed_rows();
        let (waiting, dropped) = reentering_dispatch(&kernel, &line("k1"));
        let pool = Arc::clone(kernel.owner_pool());
        std::thread::spawn(move || pool.withdraw(&waiting));
        assert_eq!(dropped.recv_timeout(std::time::Duration::from_secs(5)), Ok(0));
        empty_mailbox(kernel.owner_pool(), &line("k1"));
    }

    #[test]
    fn control_withdrawing_another_reply_leaves_the_dispatch_queued() {
        let kernel = keyed_rows();
        let (waiting, dropped) = reentering_dispatch(&kernel, &line("k1"));
        let pool = kernel.owner_pool();
        let (_reply, other) = pool.viewer_dispatches_reply_to();
        pool.withdraw(&other);
        assert_eq!((queue_len(pool, &line("k1")), dropped.try_recv()), (1, Err(std::sync::mpsc::TryRecvError::Empty)));
        pool.withdraw(&waiting);
        empty_mailbox(pool, &line("k1"));
    }

    /// Mail `id`'s held mailbox a delivery holding a lineage ticket; the lineage and what its settling reads off the table.
    fn ticketed_delivery(kernel: &Arc<RuntimeKernel>, id: &ProcessId) -> (Arc<super::super::mount_barrier::MountLineage>, std::sync::mpsc::Receiver<usize>) {
        let pool = kernel.owner_pool();
        let lineage = Arc::new(super::super::mount_barrier::MountLineage::default());
        let mut sent = SentUnit::resting_at("Line", "k1");
        sent.ticket = Some(lineage.ticket());
        let (settled, seen) = std::sync::mpsc::channel();
        let reading = Arc::clone(kernel);
        lineage.when_settled(Box::new(move || {
            let _ = settled.send(reading.waiting_messages());
        }));
        held_mailbox(pool, id);
        assert!(pool.mail(id.clone(), OwnerMessage::Deliver(Box::new(sent))));
        (lineage, seen)
    }

    #[test]
    fn a_taken_events_ticket_drop_can_reenter_the_process_table() {
        let kernel = keyed_rows();
        let (_lineage, settled) = ticketed_delivery(&kernel, &line("k1"));
        let pool = Arc::clone(kernel.owner_pool());
        let (taken, got) = std::sync::mpsc::channel();
        std::thread::spawn(move || taken.send(pool.take_event(&line("k1"), &[]).map(|(event, _)| event)));
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(5)), Ok(Some("WORK".to_string())));
        assert_eq!(settled.try_recv(), Ok(0));
        empty_mailbox(kernel.owner_pool(), &line("k1"));
    }

    #[test]
    fn control_an_excepted_event_stays_with_its_ticket() {
        let kernel = keyed_rows();
        let (lineage, _settled) = ticketed_delivery(&kernel, &line("k1"));
        let pool = kernel.owner_pool();
        assert_eq!(pool.take_event(&line("k1"), &["WORK".to_string()]), None);
        assert_eq!((queue_len(pool, &line("k1")), lineage.open_tickets()), (1, 1));
        assert!(pool.take_event(&line("k1"), &[]).is_some());
        empty_mailbox(pool, &line("k1"));
    }

    // G-ORBITAL-CORE-339: a store call's parked turn holds its own process, as every kind does, until it is given back.
    #[test]
    fn a_store_calls_parked_turn_holds_its_own_process_until_it_is_given_back() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let call = ProcessId::store_call("frame-x");
        let on = kernel.message_turn(call.clone());
        let held = on.hold_parked_owner(None).expect("a store call's parked turn holds");
        assert!(pool.procs.with(&call, |proc| proc.held == 1).unwrap_or(false));
        let mut borrowed = false;
        pool.procs.each(|id, _| borrowed |= matches!(id, ProcessId::Session(_)));
        assert!(!borrowed, "the store call borrowed no session's process");
        drop(held);
        assert!(!pool.procs.has(&call), "the store call is retired once nothing follows it");
    }

    fn row_elsewhere(kernel: &Arc<RuntimeKernel>, place: Option<usize>) -> String {
        (0..512).map(|i| format!("r{i}")).find(|row| kernel.place_of_site("Line", row) != place).expect("a row at another place")
    }

    fn sibling_of(kernel: &Arc<RuntimeKernel>, place: Option<usize>, own: &str) -> String {
        (0..512).map(|i| format!("r{i}")).find(|row| row != own && kernel.place_of_site("Line", row) == place).expect("a sibling row at the same place")
    }

    // P-058 L4: the rest a message leaves is its own turn's, never the thread's: a second message on the same thread reads none
    // of it.
    #[test]
    fn a_messages_rest_is_its_turns_not_its_threads() {
        let kernel = keyed_rows();
        let first = kernel.message_turn(ProcessId::Program);
        first.note_rest(7, false);
        let second = kernel.message_turn(ProcessId::Program);
        assert_eq!(second.rest(), (None, false), "another message on this thread reads none of it");
        assert_eq!(first.rest(), (Some(7), false), "control: the message that noted it reads it back");
        first.note_store_call_parked();
        assert_eq!(first.rest(), (Some(7), true), "control: a store call's park keeps the rest it noted");
    }

    // L1: a hold a drive hands to its runner's park rides the continuation, so a park its runner never made gives it back
    // with the continuation, on whichever thread drops it; a session kernel's turn with no session holds nothing.
    #[test]
    fn an_unclaimed_parked_hold_is_given_back() {
        let kernel = served();
        assert!(kernel.start_owners(), "a served program has owners");
        let mut continuation = kernel.program_turn().idle_continuation();
        continuation.held = kernel.program_turn().hold_parked_owner(None).map(Box::new);
        assert_eq!(kernel.owner_hold_count(), 1, "the program's turn is held");
        let elsewhere = std::thread::spawn(move || drop(continuation));
        elsewhere.join().expect("the other thread dropped the continuation");
        assert_eq!(kernel.owner_hold_count(), 0, "the hold went with the continuation, not the thread");
        let viewer = (0..64).map(|i| format!("v{i}")).find(|viewer| kernel.place_of_viewer(viewer) == Some(0)).expect("a viewer placed at session place 0");
        assert!(kernel.message_turn(ProcessId::viewer(&viewer)).hold_parked_owner(None).is_none());
    }

    /// A program whose session trait `Beat` reads the store-bound `Ticket` t1 on its `pulse` tick; the `Rows` driver
    /// answers only once its keyed `os/wait` completes.
    fn tick_store_program() -> serde_json::Value {
        json!({ "name": "tick-parks", "typeContractVersion": 1, "orbitals": [
            { "name": "Tickets",
              "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
                  "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                  "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
              "traits": [], "pages": [] },
            { "name": "Main",
              "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
              "traits": [{ "name": "Beat", "linkedEntity": "Item",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }], "transitions": [
                      { "from": "idle", "to": "asking", "event": "ASK" },
                      { "from": "asking", "to": "asking", "event": "SEEN", "effects": [["set", "@entity.n", 1]] },
                      { "from": "asking", "to": "asking", "event": "UNSEEN", "effects": [["set", "@entity.n", 2]] }] },
                  "ticks": [{ "name": "pulse", "interval": 100, "runsInBackground": true,
                      "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] }] }],
              "pages": [] },
            { "name": "Rows",
              "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }],
                      "transitions": [
                          { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED" } }]] },
                          { "from": "ready", "to": "ready", "event": "WAITED", "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]] }] } }],
              "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
        ] })
    }

    /// A served kernel whose host defers every keyed `os/*` ask and records it.
    struct Deferring {
        kernel: Arc<RuntimeKernel>,
        sink: Arc<crate::os_host::completion::KernelCompletionSink>,
        asked: Arc<orbital_core_base::sync::Mutex<Vec<(String, crate::resumable::CallSite)>>>,
        _handles: Arc<crate::os_host::OsHandles>,
    }

    fn deferring(program: serde_json::Value) -> Deferring {
        let schema = from_json_value(&program).unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let asked: Arc<orbital_core_base::sync::Mutex<Vec<(String, crate::resumable::CallSite)>>> = Arc::default();
        let recorded = Arc::clone(&asked);
        let sink = Arc::new(crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            crate::os_host::completion::answers(move |ask: &_, request: &crate::resumable::IoRequest| match request {
                crate::resumable::IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                    recorded.lock().push((key.clone(), site.clone()));
                    crate::resumable::IoAnswer::ServiceDeferred
                }
                other => native.answer(ask, other),
            }),
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        Deferring { kernel, sink, asked, _handles: handles }
    }

    /// Complete every ask the host deferred, as it is deferred, until `done`.
    fn complete_asks_until(served: &Deferring, what: &str, done: impl Fn() -> bool) {
        use crate::os_host::completion::OsCompletionSink;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut completed = 0;
        loop {
            let fresh: Vec<(String, crate::resumable::CallSite)> = served.asked.lock()[completed..].to_vec();
            for (key, site) in fresh {
                let sink = Arc::clone(&served.sink);
                std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()))).join().unwrap();
                completed += 1;
            }
            served.kernel.settle_host_work();
            if done() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "never reached: {what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn park_row(kernel: &RuntimeKernel, name: &str) -> usize {
        kernel.park_tables().into_iter().find(|(row, _)| *row == name).map_or(0, |(_, count)| count)
    }

    fn beat_n(kernel: &RuntimeKernel, session: &str) -> Option<f64> {
        let turn = kernel.host_turn(Some(session));
        turn.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").as_deref().and_then(Value::as_number)
    }

    /// `session`'s `Beat` asked, then its `pulse` sent to its session kernel as a tick message, parked on its store call.
    fn tick_parked(served: &Deferring, session: &str) -> usize {
        {
            let turn = served.kernel.host_turn(Some(session));
            turn.dispatch("Beat", None, "ASK", Value::Null).unwrap();
        }
        let parks = park_row(&served.kernel, "parksOnStoreCalls");
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        assert!(served.kernel.program_turn().send_tick_rows("Beat", "pulse", Some(Arc::from(session)), vec![(singleton.clone(), singleton)], false).is_empty(), "the session's kernel, not the program's, owns its tick");
        until("the tick parked on its store call", || served.kernel.parked_call_count() == 1 && !served.asked.lock().is_empty());
        assert_eq!(served.kernel.session_call_counts().0, 1, "the parked tick's session does not keep its turn");
        assert_eq!(park_row(&served.kernel, "parksOnStoreCalls"), parks + 1);
        parks
    }

    // P-058 L1: a tick message on a session kernel whose step reads a store parks: its thread goes back, its session
    // keeps its turn, and once the driver answers the tick's step ends as a tick waited out in place ends.
    #[test]
    fn a_tick_message_that_reads_a_store_parks_and_ends_once_the_driver_answers() {
        let served = deferring(tick_store_program());
        tick_parked(&served, "ana");
        complete_asks_until(&served, "the parked tick ended", || beat_n(&served.kernel, "ana") == Some(1.0) && !served.kernel.owner_work_in_flight());
        assert_eq!(served.kernel.parked_call_count(), 0);
        assert_eq!(served.kernel.session_call_counts(), (0, 0));
        assert_eq!(park_row(&served.kernel, "parkResumesNotReady"), 0, "a parked tick was resumed before its reply landed");
    }

    // L1, failure twin: the session ends while its tick is parked: the tick is dropped, its session's turn given back at
    // once, and once the driver answers the call's frame ends and nothing is left.
    #[test]
    fn a_session_ended_while_its_tick_is_parked_drops_the_tick_and_gives_its_turn_back() {
        let served = deferring(tick_store_program());
        tick_parked(&served, "bo");
        served.kernel.free_session("bo");
        until("the session's turn was given back", || served.kernel.session_call_counts().0 == 0);
        complete_asks_until(&served, "the abandoned tick's call ended", || served.kernel.parked_call_count() == 0 && served.kernel.store_call_mailbox_count() == 0 && !served.kernel.owner_work_in_flight());
        assert!(served.kernel.session_ended("bo"));
        assert_eq!(served.kernel.owner_hold_count(), 0);
    }

    fn store_call_continues(schedule: &super::super::schedule::Schedule) -> usize {
        schedule.passed().iter().filter(|point| point.contains(":store-call:") && point.contains(":continue:")).count()
    }

    // M2 (EXEC-DIST-9): one refusal path for every message kind. A store call's message of a session that ended is
    // dropped unrun, as any other message of an ended session is; it is never stepped.
    #[test]
    fn a_frame_message_of_an_ended_session_is_never_stepped() {
        let served = deferring(tick_store_program());
        let schedule = super::super::schedule::Schedule::new();
        schedule.run_free();
        served.kernel.follow_schedule(schedule.clone(), "program");
        tick_parked(&served, "bo");
        served.kernel.free_session("bo");
        complete_asks_until(&served, "the ended session's call ended", || served.kernel.parked_call_count() == 0 && served.kernel.store_call_mailbox_count() == 0 && !served.kernel.owner_work_in_flight());
        assert_eq!(store_call_continues(&schedule), 0, "a frame stepped a message of an ended session: {:?}", schedule.passed());
    }

    // Control: the same tick of a live session is stepped to its end.
    #[test]
    fn control_a_frame_message_of_a_live_session_is_stepped() {
        let served = deferring(tick_store_program());
        let schedule = super::super::schedule::Schedule::new();
        schedule.run_free();
        served.kernel.follow_schedule(schedule.clone(), "program");
        tick_parked(&served, "ana");
        complete_asks_until(&served, "the live session's tick ended", || beat_n(&served.kernel, "ana") == Some(1.0) && !served.kernel.owner_work_in_flight());
    }

    type Envelope = Arc<crate::kernel::viewer_dispatch::RunContext>;

    /// `id`'s mailbox as a scheduler running one of its messages holds it: what is sent to it queues and nothing runs it.
    fn held_mailbox(pool: &OwnerPool, id: &ProcessId) {
        pool.procs.with_or_new(id, |proc| proc.queued = true);
    }

    /// The contexts the messages queued in `id`'s mailbox were born with, in arrival order.
    fn queued_contexts(pool: &OwnerPool, id: &ProcessId) -> Vec<Envelope> {
        pool.procs
            .with(id, |proc| {
                proc.messages()
                    .filter_map(|message| match message {
                        OwnerMessage::Tick { context, .. } | OwnerMessage::DueTick { context, .. } | OwnerMessage::EndSession { context, .. } | OwnerMessage::HostRun { context, .. } => Some(Arc::clone(context)),
                        OwnerMessage::Completion(completion) => Some(Arc::clone(&completion.context)),
                        OwnerMessage::Pass(pass) => Some(Arc::clone(&pass.context)),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// What a context names to the turn that runs it: session, asker, stamp and locale.
    fn named_by(context: &Envelope) -> (Option<String>, Option<String>, Option<f64>, Option<String>) {
        (context.session().map(str::to_string), context.asker().map(|asker| asker.to_string()), context.now(), context.locale().cloned())
    }

    /// A program turn of `kernel` at the instant `now`.
    fn at(kernel: &RuntimeKernel, now: f64) -> crate::kernel::Turn<'_> {
        let turn = kernel.program_turn();
        *turn.scratch().dispatch_now.write() = Some(now);
        turn
    }

    // A tick sent to a session's scheduler is born with the session that armed its rows and the sender's stamp and locale.
    #[test]
    fn a_session_tick_message_carries_the_rows_session_and_the_senders_stamp_and_locale() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let ana = ProcessId::viewer("ana");
        held_mailbox(&pool, &ana);
        let rows = || vec![("k1".to_string(), "k1".to_string())];
        let (turn, other) = (at(&kernel, 5.0), at(&kernel, 6.0));
        let _locale = turn.enter_locale(Some("ar")).expect("a program declaring no locales accepts any");
        let _other_locale = other.enter_locale(Some("en")).expect("a program declaring no locales accepts any");
        assert!(turn.send_tick_rows("Line", "t", Some(Arc::from("ana")), rows(), false).is_empty());
        assert!(other.send_tick_rows("Line", "t", Some(Arc::from("ana")), rows(), false).is_empty());
        let sent: Vec<_> = queued_contexts(&pool, &ana).iter().map(named_by).collect();
        assert_eq!(sent, [(Some("ana".to_string()), None, Some(5.0), Some("ar".to_string())), (Some("ana".to_string()), None, Some(6.0), Some("en".to_string()))], "each tick carries its own sender's stamp and locale");
        empty_mailbox(&pool, &ana);
    }

    // Control: a program-wide row's tick carries no session, and the asker of the program-session step that sent it.
    #[test]
    fn control_a_program_wide_ticks_message_carries_the_senders_asker_and_no_session() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        held_mailbox(&pool, &row);
        let rows = || vec![("k1".to_string(), "k1".to_string())];
        let (turn, other) = (at(&kernel, 5.0), at(&kernel, 5.0));
        let _asker = turn.enter_asker(Some(Arc::from("bo")));
        let _other_asker = other.enter_asker(Some(Arc::from("cy")));
        assert!(turn.send_tick_rows("Line", "t", None, rows(), false).is_empty());
        assert!(other.send_tick_rows("Line", "t", None, rows(), false).is_empty());
        let sent: Vec<_> = queued_contexts(&pool, &row).iter().map(named_by).collect();
        assert_eq!(sent, [(None, Some("bo".to_string()), Some(5.0), None), (None, Some("cy".to_string()), Some(5.0), None)]);
        empty_mailbox(&pool, &row);
    }

    // A due tick is born where the timer crossed into the kernel: the program session, no asker, and no instant (its run
    // reads the clock inside its own turn).
    #[test]
    fn a_due_tick_message_is_born_in_the_program_session_with_no_instant_of_its_own() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        held_mailbox(&pool, &ProcessId::Program);
        assert_eq!(kernel.send_due_tick("Driver", "t"), DueTickSent::Sent);
        let sent = queued_contexts(&pool, &ProcessId::Program);
        assert_eq!(sent.len(), 1);
        let (session, asker, now, locale) = named_by(&sent[0]);
        assert_eq!((session, asker, locale), (None, None, None));
        assert_eq!(now, None, "a due tick carries no instant: its run reads the clock");
        empty_mailbox(&pool, &ProcessId::Program);
    }

    // A session's end is born with the session it ends and no instant; another session's end names its own.
    #[test]
    fn a_session_end_message_carries_the_session_it_ends_and_no_instant() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let (ana, bo) = (ProcessId::viewer("ana"), ProcessId::viewer("bo"));
        held_mailbox(&pool, &ana);
        held_mailbox(&pool, &bo);
        assert!(kernel.send_end_session("ana"));
        assert!(kernel.send_end_session("bo"));
        for (process, session) in [(&ana, "ana"), (&bo, "bo")] {
            let sent = queued_contexts(&pool, process);
            assert_eq!(sent.len(), 1, "{session}");
            let (named, asker, now, locale) = named_by(&sent[0]);
            assert_eq!((named.as_deref(), asker, locale), (Some(session), None, None));
            assert_eq!(now, None, "{session}: a boundary names no instant");
        }
        empty_mailbox(&pool, &ana);
        empty_mailbox(&pool, &bo);
    }

    // A host's raw run is born in the session it is posted for; the program's names none.
    #[test]
    fn a_host_run_message_carries_the_session_it_was_posted_for_and_no_instant() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let ana = ProcessId::viewer("ana");
        held_mailbox(&pool, &ana);
        held_mailbox(&pool, &ProcessId::Program);
        kernel.post_host_run(Some("ana"), false, Box::new(|_| {}));
        kernel.post_host_run(None, false, Box::new(|_| {}));
        for (process, session) in [(&ana, Some("ana")), (&ProcessId::Program, None)] {
            let sent = queued_contexts(&pool, process);
            assert_eq!(sent.len(), 1, "{session:?}");
            let (named, asker, now, locale) = named_by(&sent[0]);
            assert_eq!((named.as_deref(), asker, locale), (session, None, None));
            assert_eq!(now, None, "{session:?}: a boundary names no instant");
        }
        empty_mailbox(&pool, &ana);
        empty_mailbox(&pool, &ProcessId::Program);
    }

    // A host's answer is born where it crossed into the kernel: the session its key names, with no instant.
    #[test]
    fn a_completion_message_carries_the_session_its_key_names_and_no_instant() {
        use crate::os_host::completion::OsCompletionSink;
        let served = deferring(tick_store_program());
        let pool = Arc::clone(served.kernel.owner_pool());
        held_mailbox(&pool, &ProcessId::Program);
        held_mailbox(&pool, &ProcessId::part("ana", "Beat"));
        let site = crate::resumable::CallSite { orbital: None, trait_name: "Beat".into(), follow_on: false, entity_id: crate::process_result::RUNTIME_SINGLETON.into(), emit: Default::default() };
        for session in [Some("ana"), None] {
            let key = crate::resumable::host_call_key(session, "Beat", "", "k");
            let call = crate::resumable::IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: Some(key.clone()), caller: None, record: None, site: Some(site.clone()) };
            let _ = served.sink.begin_dispatch().answer(&|_: &crate::resumable::IoRequest| crate::resumable::IoAnswer::ServiceDeferred, &call);
            served.sink.complete(&site, &key, Ok(Value::Null));
        }
        let mut sent = queued_contexts(&pool, &ProcessId::part("ana", "Beat"));
        sent.extend(queued_contexts(&pool, &ProcessId::Program));
        assert_eq!(sent.len(), 2);
        for (context, session) in sent.iter().zip([Some("ana"), None]) {
            let (named, asker, now, locale) = named_by(context);
            assert_eq!((named.as_deref(), asker, locale), (session, None, None));
            assert_eq!(now, None, "{session:?}: a boundary names no instant");
        }
        empty_mailbox(&pool, &ProcessId::Program);
        empty_mailbox(&pool, &ProcessId::part("ana", "Beat"));
    }

    /// Row `k1` waits on a host ask that the thread answering it sends work for; `posted` puts that work's rest in the
    /// row's mailbox as the message `admitted` for an ask would.
    fn rest_beside_an_asking_turn(admitted: bool, park: bool) -> Option<usize> {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        let ask = super::process_drive::AskId::mint();
        pool.procs.with_or_new(&row, |proc| {
            proc.queued = true;
            proc.asking = 1;
            proc.answering.push(ask.clone());
        });
        let mut mailbox = MailboxTurn::new(pool.id(), pool.place_of(&row), MessageKind::Other, row.clone());
        Arc::get_mut(&mut mailbox).expect("unshared").for_ask = admitted.then_some(ask);
        let message = kernel.mailbox_turn(mailbox);
        let rest = parked_turn(kernel.program_turn().idle_continuation());
        if park {
            let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-child".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
            let call = StoreCall::new(&ask.key, None);
            let mut child = kernel.program_turn().idle_continuation();
            child.store = Some(Box::new(crate::resumable::StoreLeg { ask, call: call.clone(), seed: None, round: None }));
            let mut rest = rest;
            rest.continuation.children.push_back(child);
            kernel.park_turn(&message, rest);
            assert_eq!(kernel.parked_call_count(), 1, "the turn did not park");
            call.give_up();
        } else {
            kernel.continue_owner_turn(&message, rest);
        }
        let at = pool.procs.with(&row, |proc| {
            assert_eq!(proc.queue.len(), 1, "the rest is not in its mailbox");
            let at = pool.runnable_at(proc, None, None);
            while proc.take(0).is_some() {}
            proc.asking = 0;
            proc.queued = false;
            at
        });
        at.flatten()
    }

    #[test]
    fn a_dispatch_admitted_for_an_ask_that_then_parks_is_resumed_beside_the_asking_turn() {
        assert_eq!(rest_beside_an_asking_turn(true, true), Some(0));
    }

    #[test]
    fn a_dispatch_admitted_for_an_ask_that_yields_at_the_unit_bound_keeps_its_admission() {
        assert_eq!(rest_beside_an_asking_turn(true, false), Some(0));
    }

    #[test]
    fn control_the_rest_of_a_message_no_ask_waits_on_stays_behind_the_asking_turn() {
        assert_eq!(rest_beside_an_asking_turn(false, false), None);
        assert_eq!(rest_beside_an_asking_turn(false, true), None);
    }

    /// Says the completion waits, once running `meanwhile` while no process lock is held.
    struct Waits {
        waits: std::sync::atomic::AtomicBool,
        meanwhile: orbital_core_base::sync::Mutex<Option<Box<dyn FnOnce(&Waits) + Send>>>,
        ran: std::sync::atomic::AtomicBool,
    }

    impl OwnerRunner for Waits {
        fn scope(&self, _: crate::kernel::process_drive::AskScopeOf<'_>) -> Box<dyn crate::kernel::process_drive::AskScope> {
            unreachable!("no dispatch runs")
        }
        fn report(&self, _: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) {}
        fn run_completion(&self, _: &RuntimeKernel, _: &crate::kernel::Turn<'_>, _: OwnerCompletion, _: bool) {
            self.ran.store(true, Ordering::SeqCst);
        }
        fn completion_waits(&self, _: &str, _: &dyn Fn(&str) -> bool) -> bool {
            let waited = self.waits.load(Ordering::SeqCst);
            if let Some(meanwhile) = self.meanwhile.lock().take() {
                meanwhile(self);
            }
            waited
        }
    }

    /// Drain the program's mailbox holding one completion, releasing it between the host's answer and the decision when
    /// `released`; answers whether it ran.
    fn completion_drained(released: bool) -> bool {
        let (done, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = served();
            let pool = Arc::clone(kernel.owner_pool());
            let wake = Arc::clone(&pool);
            let runner = Arc::new(Waits {
                waits: true.into(),
                meanwhile: orbital_core_base::sync::Mutex::new(released.then(|| {
                    Box::new(move |runner: &Waits| {
                        runner.waits.store(false, Ordering::SeqCst);
                        wake.wake_process(&ProcessId::Program);
                    }) as Box<dyn FnOnce(&Waits) + Send>
                })),
                ran: false.into(),
            });
            let serving: Arc<dyn OwnerRunner> = Arc::clone(&runner) as _;
            kernel.serve_owners(Arc::downgrade(&serving));
            pool.procs.with_or_new(&ProcessId::Program, |proc| {
                proc.queued = true;
                proc.put(booked_completion(ProcessId::Program, None), Deposit::PastBound, None, 0);
            });
            // As a scheduler runs it: again while the turn says more can run.
            if matches!(pool.drain_turn(&ProcessId::Program, 1), TurnEnd::More) {
                pool.drain_turn(&ProcessId::Program, 1);
            }
            done.send(runner.ran.load(Ordering::SeqCst)).expect("the test listens");
        });
        answered.recv_timeout(std::time::Duration::from_secs(5)).expect("the drain ends")
    }

    #[test]
    fn a_wake_between_the_off_lock_read_and_the_idle_decision_is_not_lost() {
        assert!(completion_drained(true));
    }

    #[test]
    fn control_a_completion_that_still_waits_stays_in_its_mailbox() {
        assert!(!completion_drained(false));
    }

    /// Post a continuation for `session` once `ana` has been freed; answers how it landed.
    fn answer_for(session: &str) -> Result<(), bool> {
        let kernel = served_here();
        kernel.free_session("ana");
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "ana's end did not run");
        let (done, answered) = std::sync::mpsc::channel();
        let reply = super::super::viewer_dispatch::ViewerReply::answered(Ok(Default::default()));
        reply.then_posted(Arc::clone(&kernel), Some(session.to_string()), Box::new(move |landed| {
            done.send(match landed {
                Ok(_) => Ok(()),
                Err(down) => Err(matches!(down, super::super::call::Down::Ended(_))),
            })
            .expect("the test listens");
        }));
        kernel.settle_host_work();
        answered.recv_timeout(std::time::Duration::from_secs(5)).expect("the continuation is answered")
    }

    type Ran = Arc<std::sync::Mutex<Vec<&'static str>>>;

    fn replaying(recording: &[&str]) -> (Arc<RuntimeKernel>, Arc<super::super::schedule::Schedule>, Ran) {
        use super::super::schedule::{RecordedEntry, RecordedWhat, Schedule};
        let kernel = served_here();
        let schedule = Schedule::new();
        schedule.run_free();
        kernel.follow_schedule(schedule.clone(), "program");
        let entries: Vec<_> = recording.iter().map(|session| RecordedEntry::of(ProcessId::viewer(session).spelled(), RecordedWhat::HostRun)).collect();
        schedule.allow_recorded("program", &entries);
        (kernel, schedule, Ran::default())
    }

    fn host_run(kernel: &RuntimeKernel, ran: &Ran, session: &str, what: &'static str) {
        let ran = Arc::clone(ran);
        kernel.post_host_run(Some(session), false, Box::new(move |_| ran.lock().unwrap().push(what)));
    }

    #[test]
    fn a_replay_does_not_spend_an_entry_on_an_unrecorded_turn() {
        let (kernel, schedule, ran) = replaying(&["p", "p", "q"]);
        host_run(&kernel, &ran, "q", "q");
        host_run(&kernel, &ran, "p", "p1");
        let answered = Arc::clone(&ran);
        let reply = super::super::viewer_dispatch::ViewerReply::answered(Ok(Default::default()));
        reply.then_posted(Arc::clone(&kernel), Some("p".to_string()), Box::new(move |_| answered.lock().unwrap().push("p-answer")));
        kernel.settle_host_work();
        assert_eq!(*ran.lock().unwrap(), ["p-answer", "p1"], "q ran before p's second entry");
        host_run(&kernel, &ran, "p", "p2");
        kernel.settle_host_work();
        assert_eq!(*ran.lock().unwrap(), ["p-answer", "p1", "p2", "q"]);
        assert_eq!(schedule.recorded().len(), 3);
    }

    #[test]
    fn control_a_recorded_turn_still_pops_the_recording() {
        let (kernel, schedule, ran) = replaying(&["p", "q"]);
        host_run(&kernel, &ran, "q", "q");
        host_run(&kernel, &ran, "p", "p");
        kernel.settle_host_work();
        assert_eq!(*ran.lock().unwrap(), ["p", "q"]);
        assert_eq!(schedule.expected_front(), None);
    }

    #[test]
    fn an_answer_for_an_ended_session_is_ended_unrun() {
        assert_eq!(answer_for("ana"), Err(true));
    }

    #[test]
    fn control_an_answer_for_a_live_session_runs() {
        assert_eq!(answer_for("bo"), Ok(()));
    }

    /// `Desk` is program-wide: the completion of an ask session `ana` makes at it is mailed to the program's process.
    fn desk_served() -> (Deferring, crate::resumable::CallSite, String) {
        let served = deferring(json!({ "name": "desk", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Desk", "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }] }] }] }));
        let site = crate::resumable::CallSite { orbital: None, trait_name: "Desk".into(), follow_on: false, entity_id: crate::process_result::RUNTIME_SINGLETON.into(), emit: Default::default() };
        let key = crate::resumable::host_call_key(Some("ana"), "Desk", "", "k");
        (served, site, key)
    }

    fn desk_call(site: &crate::resumable::CallSite, key: &str) -> crate::resumable::IoRequest {
        crate::resumable::IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: Some(key.to_string()), caller: None, record: None, site: Some(site.clone()) }
    }

    // EXEC-CONC-1 (owner 2026-11-30, Q1): the completion of an ask session `ana` made waits in its receiver's mailbox
    // while `ana` holds a turn parked on a call, and the hold given back starts that mailbox.
    #[test]
    fn a_completion_waits_for_its_asking_sessions_hold_and_the_hold_given_back_starts_it() {
        use crate::os_host::completion::OsCompletionSink;
        let (served, site, key) = desk_served();
        let (kernel, pool, ana) = (&served.kernel, Arc::clone(served.kernel.owner_pool()), ProcessId::viewer("ana"));
        kernel.proc_command(&ProcCommand::Create { kind: "session".into(), key: "ana".into() }, &ProcessId::Program).expect("made");
        kernel.proc_command(&ProcCommand::Hold { id: ana.clone() }, &ProcessId::Program).expect("held");
        let _ = served.sink.begin_dispatch().answer(&|_: &crate::resumable::IoRequest| crate::resumable::IoAnswer::ServiceDeferred, &desk_call(&site, &key));
        served.sink.complete(&site, &key, Ok(Value::Null));
        until("the completion is postponed in the program's mailbox", || idle_holding(&pool, &ProcessId::Program, 1));
        kernel.proc_command(&ProcCommand::Release { id: ana }, &ProcessId::Program).expect("released");
        until("the completion ran once the hold was given back", || queue_len(&pool, &ProcessId::Program) == 0);
    }

    // EXEC-CONC-1: a completion that lands while the dispatch that deferred its key is still open waits in its receiver's
    // mailbox, and the end of that dispatch starts it.
    #[test]
    fn a_completion_waits_for_the_dispatch_that_deferred_its_key_and_that_dispatchs_end_starts_it() {
        use crate::os_host::completion::OsCompletionSink;
        let (served, site, key) = desk_served();
        let pool = Arc::clone(served.kernel.owner_pool());
        let open = served.sink.begin_dispatch();
        let _ = open.answer(&|_: &crate::resumable::IoRequest| crate::resumable::IoAnswer::ServiceDeferred, &desk_call(&site, &key));
        served.sink.complete(&site, &key, Ok(Value::Null));
        until("the completion is postponed in the program's mailbox", || idle_holding(&pool, &ProcessId::Program, 1));
        drop(open);
        until("the completion ran once its dispatch ended", || queue_len(&pool, &ProcessId::Program) == 0);
    }

    // A release names the mailboxes it wakes: each idle one that holds mail is started once however often it is named,
    // and a mailbox it does not name is not looked at.
    #[test]
    fn a_wake_of_named_mailboxes_starts_each_once_and_looks_at_no_other() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let (ana, bo, cy) = (ProcessId::viewer("ana"), ProcessId::viewer("bo"), ProcessId::viewer("cy"));
        for (id, session) in [(&ana, "ana"), (&bo, "bo"), (&cy, "cy")] {
            held_mailbox(&pool, id);
            kernel.post_host_run(Some(session), false, Box::new(|_| {}));
            pool.procs.with(id, |proc| proc.queued = false);
        }
        let seen = |id: &ProcessId| pool.procs.with(id, |proc| (proc.queued, proc.wakes));
        let before = seen(&cy);
        assert_eq!(pool.wake_each([&ana, &bo, &ana]), 2);
        assert_eq!(seen(&cy), before, "a mailbox the wake did not name was looked at");
        until("the two named mailboxes ran their mail", || queue_len(&pool, &ana) == 0 && queue_len(&pool, &bo) == 0);
        empty_mailbox(&pool, &cy);
    }

    /// `Line`, a keyed row of a route page with a timer, fed by `Desk`; its `$MOUNT .. per` line states the row a page
    /// has open. `Gauge` is a boot trait.
    fn watched_rows() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        for id in ["k1", "k2", "k9"] {
            store.create("Job", &from_json_value(&json!({ "id": id })).unwrap()).unwrap();
        }
        let kernel = served_over(store, true, json!({ "name": "watched", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Job",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
                { "name": "Line", "linkedEntity": "Job",
                  "emits": [{ "event": "BEATEN", "scope": "external", "payloadSchema": [] }],
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } },
                      { "event": "$MOUNT", "triggers": "OPEN", "key": "@payload.id",
                        "guard": ["and", ["array/includes", "@payload.traits", "@payload.listener"], ["!=", "@payload.id", "k9"]] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "one" }, { "name": "two" }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "OPEN" },
                      { "from": "one", "to": "one", "event": "OPEN" },
                      { "from": "two", "to": "two", "event": "OPEN" },
                      { "from": "idle", "to": "one", "event": "WORK" },
                      { "from": "one", "to": "two", "event": "WORK" },
                      { "from": "two", "to": "two", "event": "BEAT", "effects": [["emit", "BEATEN", {}]] }] },
                  "ticks": [{ "name": "beat", "interval": 3600000, "runsInBackground": true, "appliesTo": ["two"], "effects": [["emit", "BEATEN", {}]] }] },
                { "name": "Gauge", "linkedEntity": "Job",
                  "emits": [{ "event": "COUNTED", "scope": "external", "payloadSchema": [] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "NOTE", "effects": [["emit", "COUNTED", {}]] }] } },
                { "name": "Local", "linkedEntity": "Job", "dispatch": "client",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "WORK" }] } }],
            "pages": [{ "name": "Front", "path": "/line/:id", "traits": [{ "ref": "Desk" }, { "ref": "Line" }, { "ref": "Local" }] },
                { "name": "Away", "path": "/away", "traits": [{ "ref": "Desk" }] },
                { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Gauge" }] }] }] }), crate::support::config());
        kernel.collect_published_live();
        kernel
    }

    /// `session`'s page mount of `route`.
    fn visit(kernel: &RuntimeKernel, session: &str, route: &str) {
        kernel.mount_client(session, "Work", ["Line"]);
        let turn = kernel.host_turn(Some(session));
        let seeds = turn.route_mounts(route);
        turn.dispatch_route_mount(Some(route), &seeds, None, orbital_core_base::value::Value::Null).unwrap();
        kernel.settle_host_work();
    }

    fn press(kernel: &RuntimeKernel, session: &str, key: &str) {
        kernel.host_turn(Some(session)).dispatch("Desk", None, "GO", from_json_value(&json!({ "key": key })).unwrap()).unwrap();
    }

    /// `session`'s page shows row `key`, and two presses leave it in `two`, where its timer runs.
    fn open_row(kernel: &RuntimeKernel, session: &str, key: &str) {
        visit(kernel, session, &format!("/line/{key}"));
        press(kernel, session, key);
        press(kernel, session, key);
    }

    fn beat(kernel: &RuntimeKernel) -> Vec<crate::effects::LiveBroadcastItem> {
        kernel.settle_host_work();
        kernel.take_published_live();
        assert_eq!(kernel.send_due_tick("Line", "beat"), crate::kernel::owners::DueTickSent::Sent);
        kernel.settle_host_work();
        kernel.take_published_live()
    }

    fn sent(items: &[crate::effects::LiveBroadcastItem]) -> Vec<(bool, Option<String>)> {
        let mut sent: Vec<_> = items.iter().map(|item| (item.dispatch.is_some(), item.origin_client_id.clone())).collect();
        sent.sort();
        sent
    }

    #[test]
    fn a_keyed_trait_a_route_page_places_in_the_browser_is_no_row_process() {
        assert!(!watched_rows().a_scheduled_row("Local", "k1"));
    }

    #[test]
    fn control_a_keyed_server_trait_of_the_same_page_is_a_row_process() {
        assert!(watched_rows().a_scheduled_row("Line", "k1"));
    }

    #[test]
    fn a_row_timer_reaches_the_one_with_the_row_open_and_not_the_other() {
        let kernel = watched_rows();
        open_row(&kernel, "ana", "k1");
        kernel.mount_client("bo", "Work", ["Line"]);
        let items = beat(&kernel);
        assert_eq!(sent(&items), [(true, Some("ana".to_string()))], "{items:?}");
        let response = &items[0].dispatch.as_ref().expect("a dispatch").response;
        assert!(response.emitted_events.iter().any(|emitted| emitted.event == "BEATEN"), "{response:?}");
    }

    #[test]
    fn a_late_arrival_is_listed_by_its_own_mount() {
        let kernel = watched_rows();
        open_row(&kernel, "ana", "k1");
        visit(&kernel, "bo", "/line/k1");
        assert_eq!(sent(&beat(&kernel)), [(true, Some("ana".to_string())), (true, Some("bo".to_string()))]);
    }

    #[test]
    fn a_press_without_a_page_mount_opens_no_row() {
        let kernel = watched_rows();
        kernel.mount_client("ana", "Work", ["Line"]);
        press(&kernel, "ana", "k1");
        press(&kernel, "ana", "k1");
        assert!(sent(&beat(&kernel)).is_empty());
    }

    #[test]
    fn a_cascade_onto_another_row_does_not_move_the_open_one() {
        let kernel = watched_rows();
        open_row(&kernel, "ana", "k1");
        press(&kernel, "ana", "k2");
        assert_eq!(kernel.watchers_of("Line", "k1").len(), 1);
        assert!(kernel.watchers_of("Line", "k2").is_empty());
    }

    #[test]
    fn a_mount_its_when_refuses_opens_no_row() {
        let kernel = watched_rows();
        visit(&kernel, "ana", "/line/k9");
        assert!(kernel.watchers_of("Line", "k9").is_empty());
    }

    #[test]
    fn control_a_mount_its_when_lets_through_opens_the_row() {
        let kernel = watched_rows();
        visit(&kernel, "ana", "/line/k1");
        assert_eq!(kernel.watchers_of("Line", "k1").len(), 1);
    }

    #[test]
    fn each_viewer_is_painted_with_their_own_row_only() {
        let kernel = watched_rows();
        open_row(&kernel, "ana", "k1");
        open_row(&kernel, "bo", "k2");
        let items = beat(&kernel);
        assert_eq!(sent(&items), [(true, Some("ana".to_string())), (true, Some("bo".to_string()))], "{items:?}");
        for item in &items {
            let own = if item.origin_client_id.as_deref() == Some("ana") { "k1" } else { "k2" };
            let response = &item.dispatch.as_ref().expect("a dispatch").response;
            let keys: Vec<_> = response.emitted_events.iter().filter_map(|emitted| emitted.source.as_ref()?.instance_key.as_deref()).collect();
            assert_eq!(keys, [own], "{response:?}");
        }
    }

    #[test]
    fn a_boot_emit_reaches_everyone_once_beside_the_watchers_paint() {
        let kernel = watched_rows();
        open_row(&kernel, "ana", "k1");
        kernel.settle_host_work();
        kernel.take_published_live();
        let row = kernel.detached_turn().dispatch("Line", Some("k1"), "BEAT", from_json_value(&json!({})).unwrap()).unwrap();
        let boot = kernel.detached_turn().dispatch("Gauge", None, "NOTE", from_json_value(&json!({})).unwrap()).unwrap();
        kernel.settle_host_work();
        let payload = from_json_value(&json!({})).unwrap();
        let ran = crate::kernel::HostRan { orbital: None, trait_name: "Line", event: "BEAT", payload: &payload, entity_id: Some("k1") };
        // The row's process tells its watcher as the step commits; the composed answer carries the program-wide emit only.
        let mut items = kernel.take_published_live();
        let outcomes: Vec<_> = row.into_iter().chain(boot).collect();
        items.extend(kernel.completion_publish(&ran, &outcomes, None));
        assert_eq!(sent(&items), [(false, None), (true, Some("ana".to_string()))], "{items:?}");
        let dispatch = items.iter().find_map(|item| item.dispatch.as_ref()).expect("a dispatch");
        assert!(dispatch.response.emitted_events.iter().all(|emitted| emitted.event != "COUNTED"), "{dispatch:?}");
    }

    #[test]
    fn a_row_is_open_until_the_page_leaves_or_the_session_ends() {
        let kernel = watched_rows();
        visit(&kernel, "ana", "/line/k1");
        visit(&kernel, "ana", "/line/k2");
        assert!(kernel.watchers_of("Line", "k1").is_empty());
        assert_eq!(kernel.watchers_of("Line", "k2").len(), 1);
        visit(&kernel, "ana", "/away");
        assert!(kernel.watchers_of("Line", "k2").is_empty());
        visit(&kernel, "ana", "/line/k1");
        kernel.unmount_client("ana", "Work", ["Line"]);
        kernel.mount_client("ana", "Work", ["Line"]);
        assert!(kernel.watchers_of("Line", "k1").is_empty());
        visit(&kernel, "ana", "/line/k1");
        kernel.release_client("ana");
        kernel.mount_client("ana", "Work", ["Line"]);
        assert!(kernel.watchers_of("Line", "k1").is_empty());
    }

    #[test]
    fn the_mount_announcement_carries_the_route_params() {
        let kernel = watched_rows();
        let (_, payload) = kernel.program_turn().route_mount_announcement("/line/k1", None).unwrap().expect("a page");
        let orbital_core_base::value::Value::Object(fields) = payload else { panic!("an object") };
        assert_eq!(fields.get("id").and_then(|id| id.as_str()), Some("k1"));
        assert_eq!(fields.get("page").and_then(|page| page.as_str()), Some("Front"));
    }


    // EXEC-QUEUE-14: a released delivery is mailed to the process whose record holds the instance, whoever's turn released it.
    #[test]
    fn a_released_delivery_is_mailed_to_the_session_that_holds_the_instance() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        let kernel = placed();
        let pool = Arc::clone(kernel.owner_pool());
        let ana = ProcessId::viewer("ana");
        let _held = pool.hold(ana.clone());
        let _program = pool.hold(ProcessId::Program);
        kernel.records.postpone(crate::kernel::process::ProcessRef::Session("ana"), ("Tab".to_string(), one.to_string()), Box::new(super::SentUnit::resting_at("Tab", one)));
        assert!(kernel.host_turn(Some("ana")).release_postponed("Tab", one).is_empty());
        until("the released delivery waits in ana's mailbox", || idle_holding(&pool, &ana, 1));
        assert!(idle_holding(&pool, &ProcessId::Program, 0), "the program's process was mailed a session's delivery");
    }

    #[test]
    fn control_a_programs_released_delivery_is_mailed_to_the_program() {
        let one = crate::process_result::RUNTIME_SINGLETON;
        let kernel = placed();
        let pool = Arc::clone(kernel.owner_pool());
        let ana = ProcessId::viewer("ana");
        let _held = pool.hold(ana.clone());
        let _program = pool.hold(ProcessId::Program);
        kernel.records.postpone(crate::kernel::process::ProcessRef::Program, ("Line".to_string(), one.to_string()), Box::new(super::SentUnit::resting_at("Line", one)));
        assert!(kernel.host_turn(Some("ana")).release_postponed("Line", one).is_empty());
        until("the released delivery waits in the program's mailbox", || idle_holding(&pool, &ProcessId::Program, 1));
        assert!(idle_holding(&pool, &ana, 0));
    }

    /// How many of one released `Line` delivery replay in place: sent under `sent_under`, released by a run under `run_under`.
    fn replayed_in_place(sent_under: Arc<crate::kernel::mount_barrier::MountLineage>, run_under: Arc<crate::kernel::mount_barrier::MountLineage>) -> usize {
        let one = crate::process_result::RUNTIME_SINGLETON;
        let kernel = placed();
        let pool = Arc::clone(kernel.owner_pool());
        let _program = pool.hold(ProcessId::Program);
        let mut sent = super::SentUnit::resting_at("Line", one);
        sent.context = Arc::new(crate::kernel::viewer_dispatch::RunContext::default().in_lineage(Some(sent_under)));
        kernel.records.postpone(crate::kernel::process::ProcessRef::Program, ("Line".to_string(), one.to_string()), Box::new(sent));
        let turn = kernel.host_turn(None);
        let _chain = turn.in_lineage(Some(run_under));
        turn.release_postponed("Line", one).len()
    }

    // Red with only the visibility edit: the run's raw announcing lineage never equals the sender's request lineage.
    #[test]
    fn work_released_inside_a_mounts_announce_replays_in_place() {
        use crate::kernel::mount_barrier::MountLineage;
        let request = Arc::new(MountLineage::default());
        let announce = Arc::new(MountLineage::announcing(Some(request)));
        assert_eq!(replayed_in_place(Arc::clone(&announce), announce), 1);
        let bare = Arc::new(MountLineage::announcing(None));
        assert_eq!(replayed_in_place(Arc::clone(&bare), bare), 1, "an announce no request sent");
    }

    #[test]
    fn control_another_requests_released_work_is_mailed() {
        use crate::kernel::mount_barrier::MountLineage;
        assert_eq!(replayed_in_place(Arc::new(MountLineage::default()), Arc::new(MountLineage::default())), 0);
    }

// A retired frame's work (and so its drop) stays on the frame's process. First two: red without the edits.
    fn retired_frame() -> Arc<RuntimeKernel> {
        let kernel = served();
        kernel.open_store_call_for_test("store-9");
        kernel.records.close_frame("store-9");
        assert!(kernel.is_retired_store_ask("store-9"), "control: the frame is retired");
        kernel
    }

    #[test]
    fn a_delivery_to_a_retired_store_frame_is_sent_to_the_frame() {
        let kernel = retired_frame();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        let turn = kernel.message_turn(owner).detached();
        assert!(matches!(turn.unit_owner("Driver", Some("store-9")).unwrap(), UnitOwner::Send(_, to) if to == ProcessId::store_call("store-9")));
    }

    #[test]
    fn a_retired_frames_completion_is_received_by_the_frame() {
        let site = crate::resumable::CallSite { orbital: None, trait_name: "Driver".into(), follow_on: false, entity_id: "store-9".to_string(), emit: Default::default() };
        let context = crate::kernel::viewer_dispatch::RunContext::at_boundary(None);
        assert_eq!(retired_frame().completion_receiver_for(Some(&site), None, &context), ProcessId::store_call("store-9"));
    }

    #[test]
    fn control_a_completion_for_a_row_with_no_frame_record_is_not_the_frames() {
        let site = crate::resumable::CallSite { orbital: None, trait_name: "Driver".into(), follow_on: false, entity_id: "other".to_string(), emit: Default::default() };
        let context = crate::kernel::viewer_dispatch::RunContext::at_boundary(None);
        assert_ne!(retired_frame().completion_receiver_for(Some(&site), None, &context), ProcessId::store_call("other"));
    }

    /// Two traits on one entity, `First` before `Second`, and `Alone` on another: each hears `Desk.WORK` and `Desk.DONE` per key.
    fn two_on_one_entity() -> serde_json::Value {
        let keyed = |name: &str, entity: &str| {
            let listen = |event: &str| json!({ "event": event, "triggers": event, "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Front", "trait": "Desk" } });
            json!({ "name": name, "linkedEntity": entity, "listens": [listen("WORK"), listen("DONE")],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "got" }], "transitions": [
                    { "from": "idle", "to": "got", "event": "WORK", "effects": [] },
                    { "from": "got", "to": "idle", "event": "DONE", "effects": [] }] } })
        };
        let entity = |name: &str| json!({ "name": name, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "val", "type": "number", "default": 0 }] });
        let said = |event: &str| json!({ "event": event, "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] });
        json!({ "name": "pair", "typeContractVersion": 1, "orbitals": [
            { "name": "Front", "entity": entity("Order"),
              "traits": [{ "name": "Desk", "linkedEntity": "Order", "emits": [said("WORK"), said("DONE")],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "SAY_WORK", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } }],
              "pages": [{ "name": "FrontBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }] }] },
            { "name": "Work", "entity": entity("Piece"), "traits": [keyed("First", "Piece"), keyed("Second", "Piece")],
              "pages": [{ "name": "WorkBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "First" }, { "ref": "Second" }] }] },
            { "name": "Other", "entity": entity("Lone"), "traits": [keyed("Alone", "Lone")],
              "pages": [{ "name": "OtherBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Alone" }] }] },
            { "name": "Guard", "entity": entity("Post"),
              "traits": [{ "name": "Watch", "linkedEntity": "Post", "listens": [{ "event": "$PROC_DOWN", "triggers": "DOWN", "key": "@payload.id" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }], "transitions": [
                      { "from": "idle", "to": "heard", "event": "DOWN", "guard": ["=", "@payload.id", "Second#k1"], "effects": [] }] } }],
              "pages": [{ "name": "GuardBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Watch" }] }] }] })
    }

    /// Post `event` to `trait_name`'s row as a program does, by the address `<trait>#<row>`.
    fn post_to_row(kernel: &Arc<RuntimeKernel>, trait_name: &str, row: &str, event: &str) {
        let _ = kernel.proc_command(&ProcCommand::Create { kind: "row".into(), key: format!("{trait_name}#{row}") }, &ProcessId::Program);
        let post = json!({ "post": { "id": format!("{trait_name}#{row}"), "trait": trait_name, "message": { "event": event, "payload": { "key": row } } } });
        let (command, _) = ProcCommand::read(&from_json_value(&post).unwrap()).unwrap();
        kernel.proc_command(&command, &ProcessId::Program).unwrap_or_else(|refused| panic!("{trait_name}#{row} refused {event}: {refused:?}"));
    }

    /// `Desk` tells both traits on `Piece` at once, with nobody waiting for either: each delivery is mailed to its owner.
    fn desk_says_work(kernel: &Arc<RuntimeKernel>, row: &str) {
        kernel.detached_turn().dispatch("Desk", None, "SAY_WORK", from_json_value(&json!({ "key": row })).unwrap()).expect("Desk speaks");
    }

    fn state_of(kernel: &Arc<RuntimeKernel>, trait_name: &str, row: &str) -> Option<String> {
        kernel.program_turn().get_state(trait_name, Some(row)).map(|state| state.current_state)
    }

    #[test]
    fn a_keyed_row_two_traits_share_has_one_owner() {
        let kernel = served_with(two_on_one_entity());
        let first = kernel.owner_of_instance("First", "k1", None);
        assert_eq!(kernel.owner_of_instance("Second", "k1", None), first, "two processes own one row of Piece");
        assert_eq!(first, ProcessId::row("First", "k1"), "the first of its traits names it");
        assert_eq!(kernel.owner_of_instance("Second", "k1", Some("ana")), first);
    }

    #[test]
    fn control_rows_of_two_keys_or_two_entities_have_owners_of_their_own() {
        let kernel = served_with(two_on_one_entity());
        assert_ne!(kernel.owner_of_instance("First", "k1", None), kernel.owner_of_instance("Second", "k2", None));
        assert_eq!(kernel.owner_of_instance("Alone", "k1", None), ProcessId::row("Alone", "k1"));
    }

    #[test]
    fn two_traits_reaching_an_unmade_row_at_once_both_step_it() {
        let kernel = served_with(two_on_one_entity());
        let keys: Vec<String> = (0..50).map(|n| format!("k{n}")).collect();
        for key in &keys {
            desk_says_work(&kernel, key);
        }
        let lost = || -> Vec<String> {
            let missed = |name: &&str, key: &str| state_of(&kernel, name, key).as_deref() != Some("got");
            keys.iter().flat_map(|key| ["First", "Second"].iter().filter(|name| missed(name, key)).map(|name| format!("{name}#{key}")).collect::<Vec<_>>()).collect()
        };
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !lost().is_empty() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(lost(), Vec::<String>::new(), "deliveries lost of 100");
    }

    #[test]
    fn a_shared_rows_process_ends_with_the_last_trait_on_it() {
        let kernel = served_with(two_on_one_entity());
        let owner = kernel.owner_of_instance("First", "k1", None);
        desk_says_work(&kernel, "k1");
        for name in ["First", "Second"] {
            until("the row to be worked on", || state_of(&kernel, name, "k1").as_deref() == Some("got"));
        }
        kernel.proc_command(&ProcCommand::Monitor { id: owner.clone() }, &ProcessId::row("Alone", "w")).expect("monitored");
        let monitors = || kernel.owners.procs.with(&owner, |proc| proc.monitors.len()).unwrap_or(0);
        post_to_row(&kernel, "First", "k1", "DONE");
        until("First to go", || state_of(&kernel, "First", "k1").is_none());
        assert_eq!(state_of(&kernel, "Second", "k1").as_deref(), Some("got"));
        assert_eq!(monitors(), 1, "told that a process ended whose row Second still works on");
        post_to_row(&kernel, "Second", "k1", "DONE");
        until("Second to go", || state_of(&kernel, "Second", "k1").is_none());
        until("the monitor to be told", || monitors() == 0);
    }

    #[test]
    fn a_monitor_hears_the_address_it_named() {
        let kernel = served_with(two_on_one_entity());
        desk_says_work(&kernel, "k1");
        for name in ["First", "Second"] {
            until("the row to be worked on", || state_of(&kernel, name, "k1").as_deref() == Some("got"));
        }
        kernel.proc_command(&ProcCommand::Create { kind: "row".into(), key: "Watch#w1".into() }, &ProcessId::Program).expect("made");
        kernel.proc_command(&ProcCommand::Monitor { id: ProcessId::row("Second", "k1") }, &ProcessId::row("Watch", "w1")).expect("monitored");
        for name in ["First", "Second"] {
            post_to_row(&kernel, name, "k1", "DONE");
            until("the trait to go", || state_of(&kernel, name, "k1").is_none());
        }
        until("Watch to hear Second#k1", || state_of(&kernel, "Watch", "w1").as_deref() == Some("heard"));
    }
