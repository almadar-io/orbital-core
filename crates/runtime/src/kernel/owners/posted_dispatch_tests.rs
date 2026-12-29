    use super::*;
    use orbital_core_base::effect_types::RuntimeEnvironment;

    // Control: a host's thread running nothing in place is no opener's turn.
    #[test]
    fn control_a_thread_running_nothing_in_place_is_no_openers_turn() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::support::config());
        let turn = kernel.program_turn();
        assert_eq!((turn.guest_opener_turn(false), turn.guest_opener_turn(true)), (Some(false), Some(false)));
    }

    /// `Page` seeds on `/desk`; `Seeder` hears the route's `$MOUNT`.
    fn mounting_desk() -> Arc<RuntimeKernel> {
        mounting_desk_on(false)
    }

    fn mounting_desk_on(calling_thread: bool) -> Arc<RuntimeKernel> {
        super::store_call_tests::served_on(calling_thread, serde_json::json!({ "name": "desk", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "string", "default": "" }] },
            "traits": [
                { "name": "Page", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } },
                { "name": "Seeder", "linkedEntity": "Note", "listens": [{ "event": "$MOUNT", "triggers": "SEED_PAGE" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "SEED_PAGE", "name": "Seed page", "payloadSchema": [{ "name": "route", "type": "string", "required": true }] }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SEED_PAGE", "effects": [["set", "@entity.got", "@payload.route"]] }] } }],
            "pages": [{ "name": "DeskPage", "path": "/desk", "traits": [{ "ref": "Page" }] }] }] }))
    }

    fn desk_mount(route: Option<&str>) -> super::super::viewer_dispatch::RouteMount {
        let seed = crate::effects::MountSeed { r#trait: "Page".to_string(), event: crate::effects::LifecycleEvent::Init };
        super::super::viewer_dispatch::RouteMount { owed: Default::default(), route: route.map(str::to_string), crumb: None, seeds: vec![seed], entity_id: None, payload: Value::Null, locale: None, viewer: None }
    }

    // P-058 step 11 W9: a route mount is posted once and is the kernel's to sequence: its `$MOUNT` deliveries are sent to
    // the program's mailbox, the seeds follow as the next message once their lineage settles, and the one reply carries
    // the deliveries' outcomes then the seeds'.
    #[test]
    fn a_posted_route_mount_is_sent_and_its_one_reply_answers_the_mount_deliveries_then_the_seeds() {
        let kernel = mounting_desk();
        let reply = kernel.post_route_mount(&kernel.program_turn(), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Program);
        assert!(reply.resend.is_some(), "the mount was sent to an owner, not run on the host's thread");
        let outcomes = reply.wait().expect("the mount runs");
        let traits: Vec<&str> = outcomes.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!((traits.first(), traits.last()), (Some(&"Seeder"), Some(&"Page")), "{traits:?}");
    }

    fn fronted_plans(kernel: &RuntimeKernel) -> usize {
        kernel.memo_fronts.iter().filter_map(std::sync::OnceLock::get).map(|front| front.held_plans()).sum()
    }

    // A step on a scheduler thread reads the program's plans through its slot's own front, and a published program leaves
    // none of the replaced one's plans in any front.
    #[test]
    fn a_step_on_a_scheduler_thread_plans_through_its_slots_front_until_the_program_is_replaced() {
        let kernel = mounting_desk();
        kernel.post_route_mount(&kernel.program_turn(), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Program).wait().expect("the mount runs");
        assert!(fronted_plans(&kernel) > 0, "the step read the shared table itself");
        assert!(kernel.program_memo.held_plans() > 0, "a front's plan is the program's");
        kernel.publish_program(Default::default());
        assert_eq!((fronted_plans(&kernel), kernel.program_memo.held_plans()), (0, 0));
    }

    // Control: a host's own thread holds no slot, so it reads the program's memo and makes no front.
    #[test]
    fn control_a_step_on_the_calling_thread_makes_no_front() {
        let kernel = mounting_desk_on(true);
        kernel.post_route_mount(&kernel.program_turn(), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Program).wait().expect("the mount runs");
        assert_eq!(kernel.memo_fronts.iter().filter_map(std::sync::OnceLock::get).count(), 0);
        assert!(kernel.program_memo.held_plans() > 0);
    }

    // Twin on the calling-thread scheduler: the same mount answers the deliveries then the seeds.
    #[test]
    fn a_posted_route_mount_on_the_calling_thread_answers_the_mount_deliveries_then_the_seeds() {
        let kernel = mounting_desk_on(true);
        let outcomes = kernel.post_route_mount(&kernel.program_turn(), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Program).wait().expect("the mount runs");
        let traits: Vec<&str> = outcomes.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!((traits.first(), traits.last()), (Some(&"Seeder"), Some(&"Page")), "{traits:?}");
    }

    // Control: a mount whose route announces nothing is one dispatch, still sent, with only the seeds' outcomes.
    #[test]
    fn control_a_route_less_posted_mount_answers_only_its_seeds() {
        let kernel = mounting_desk();
        let reply = kernel.post_route_mount(&kernel.program_turn(), desk_mount(None), None, None, super::super::viewer_dispatch::PostTo::Program);
        assert!(reply.resend.is_some());
        let outcomes = reply.wait().expect("the mount runs");
        assert!(outcomes.iter().all(|(name, _)| name == "Page"), "{outcomes:?}");
    }

    // EXEC-CONC-15: a dispatch that ends looks at no mailbox that waits on nothing of it. On the calling-thread scheduler,
    // where every start the mount causes has run before the wait returns.
    #[test]
    fn a_dispatch_that_ends_looks_at_no_bystanders_mailbox() {
        let kernel = mounting_desk_on(true);
        let bystander = ProcessId::viewer("bystander");
        kernel.proc_command(&ProcCommand::Create { kind: "session".into(), key: "bystander".into() }, &ProcessId::Program).expect("made");
        let wakes = || kernel.owners.procs.with(&bystander, |proc| proc.wakes).expect("a made process keeps its mailbox");
        let before = wakes();
        kernel.post_route_mount(&kernel.program_turn(), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Program).wait().expect("the mount runs");
        kernel.settle_host_work();
        assert_eq!(wakes(), before, "the mount woke a mailbox that waits on nothing of it");
    }

    /// One mount of `session`, sent to its own mailbox and run to its end: on the calling-thread scheduler every turn
    /// the mount causes has ended before the wait returns.
    fn mounted_as(kernel: &Arc<RuntimeKernel>, session: &str) {
        let reply = kernel.post_route_mount(&kernel.host_turn(Some(session)), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Viewer);
        assert!(reply.resend.is_some(), "the mount was sent to an owner, not run on the host's thread");
        reply.wait().expect("the mount runs");
        kernel.settle_host_work();
    }

    fn walked(kernel: &RuntimeKernel, id: &ProcessId) -> bool {
        let mut seen = false;
        kernel.owners.procs.each(|at, _| seen |= at == id);
        seen
    }

    // EXEC-CONC-1: a session's process lives from the request that sets the session up to the session's end, and so does
    // its mailbox. Between its messages it stays in the table, holding nothing and absent to every reader.
    #[test]
    fn a_set_up_sessions_mailbox_stays_in_the_table_between_its_messages_and_leaves_with_the_session() {
        let kernel = mounting_desk_on(true);
        let ana = ProcessId::viewer("ana");
        let request = kernel.program_turn().admit_request(Some("ana"), true, false).expect("the mount sets the session up");
        mounted_as(&kernel, "ana");
        assert!(kernel.owners.procs.placed(&ana), "the session's mailbox left the table once its message ended");
        assert!(!kernel.owners.procs.has(&ana) && !walked(&kernel, &ana), "a kept mailbox holding nothing is read as a process with work");
        assert_eq!(kernel.owners.procs.with(&ana, |_| ()), None);
        mounted_as(&kernel, "ana");
        assert!(kernel.owners.procs.placed(&ana) && !kernel.owners.procs.has(&ana));
        drop(request);
        kernel.session_lives.free("ana");
        assert!(!kernel.owners.procs.placed(&ana), "an ended session left its mailbox in the table");
    }

    // A session's process begins with its life record on every door: a live stream opened before any request sets the
    // session up begins it too, so work owed to that session is counted from then (a boot trait working for a tab whose
    // stream then drops, G-CROSS-1045).
    #[test]
    fn a_session_begun_by_its_live_stream_has_its_mailbox_from_then_to_its_end() {
        let kernel = mounting_desk_on(true);
        let ana = ProcessId::viewer("ana");
        let stream = kernel.open_session_stream("ana");
        assert!(kernel.owners.procs.placed(&ana), "a stream-begun session has no mailbox: work owed to it would not be counted");
        let owed = kernel.owners.procs.owed("ana");
        assert!(owed.is_some() && kernel.session_owes("ana"), "work owed to a stream-begun session is not counted");
        drop(owed);
        assert!(!kernel.session_owes("ana"));
        mounted_as(&kernel, "ana");
        assert!(kernel.owners.procs.placed(&ana) && !kernel.owners.procs.has(&ana));
        // Its one stream drops with nothing owed to it: the session ends now (EXEC-DIST-9), and its mailbox with it.
        drop(stream);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "a dropped session with nothing owed did not end");
        assert!(!kernel.owners.procs.placed(&ana), "an ended session left its mailbox in the table");
    }

    // EXEC-DIST-9: the work that ends last ends a dropped session itself. A hold let go through the pool's one door looks
    // at the session it held: no later request and no pass is needed.
    #[test]
    fn the_last_hold_let_go_ends_a_dropped_session_with_no_pass() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let owed = kernel.owners.procs.owed("ana");
        assert!(owed.is_some());
        drop(stream);
        kernel.settle_host_work();
        assert!(!kernel.session_ended("ana"), "a session that is owed work ended when its stream dropped");
        kernel.owners.let_go(owed);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "the last hold let go did not end the dropped session");
    }

    // Control: a hold let go while the session's stream is open ends nothing.
    #[test]
    fn control_a_hold_let_go_under_an_open_stream_ends_nothing() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let owed = kernel.owners.procs.owed("ana");
        kernel.owners.let_go(owed);
        kernel.settle_host_work();
        assert!(!kernel.session_ended("ana"));
        drop(stream);
    }

    // An ended session still owed work keeps its mailbox, holding the count alone; the last hold let go takes it out.
    #[test]
    fn the_last_hold_of_an_ended_session_takes_its_mailbox_out() {
        let kernel = mounting_desk_on(true);
        let first = kernel.open_session_stream("ana");
        let owed = kernel.owners.procs.owed("ana");
        kernel.session_lives.free("ana");
        drop(first);
        kernel.settle_host_work();
        let ana = ProcessId::viewer("ana");
        assert!(kernel.owners.procs.placed(&ana) && !kernel.owners.procs.has(&ana));
        kernel.owners.let_go(owed);
        kernel.settle_host_work();
        assert!(!kernel.owners.procs.placed(&ana), "an ended session left its mailbox in the table");
    }

    // A hold taken before a session's end is still counted once a mount revives the session: its mailbox kept the count,
    // so the revived session does not end under work begun in its earlier life (EXEC-DIST-9).
    #[test]
    fn a_hold_from_before_an_end_keeps_the_revived_session_until_it_is_let_go() {
        let kernel = mounting_desk_on(true);
        let first = kernel.open_session_stream("ana");
        let owed = kernel.owners.procs.owed("ana");
        assert!(owed.is_some());
        kernel.session_lives.free("ana");
        drop(first);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana") && !kernel.owners.procs.has(&ProcessId::viewer("ana")));
        let request = kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount revives the session");
        assert!(kernel.session_owes("ana"), "the revived session forgot work begun before its end");
        let stream = kernel.open_session_stream("ana");
        drop(request);
        drop(stream);
        kernel.settle_host_work();
        assert!(!kernel.session_ended("ana"), "a revived session ended under work begun before its end");
        kernel.owners.let_go(owed);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "the last hold let go did not end the revived, dropped session");
    }

    // Control: with no hold left from before the end, the revived session is owed nothing and ends when its stream drops.
    #[test]
    fn control_a_revived_session_with_no_hold_left_ends_when_its_stream_drops() {
        let kernel = mounting_desk_on(true);
        let first = kernel.open_session_stream("ana");
        let owed = kernel.owners.procs.owed("ana");
        kernel.owners.let_go(owed);
        kernel.session_lives.free("ana");
        drop(first);
        kernel.settle_host_work();
        let request = kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount revives the session");
        assert!(!kernel.session_owes("ana"));
        let stream = kernel.open_session_stream("ana");
        drop(request);
        drop(stream);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "a revived session owed nothing did not end when its stream dropped");
    }

    // A dropped session whose own mailbox holds mail is owed that mail: it ends where its work comes to rest, with no pass.
    #[test]
    fn a_dropped_session_with_mail_of_its_own_ends_where_its_work_comes_to_rest() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let reply = kernel.post_route_mount(&kernel.host_turn(Some("ana")), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Viewer);
        assert!(kernel.session_owes("ana"), "mail in a session's own mailbox is not read as work owed to it");
        drop(stream);
        assert!(!kernel.session_ended("ana"), "a session ended under mail of its own");
        reply.wait().expect("the mount runs");
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "the session did not end where its work came to rest");
    }

    // A program turn that works for a session and waits on its host keeps that session: the ask holds the session the
    // asking step runs as, whichever process asks, and the ask's end looks at it.
    #[test]
    fn a_host_ask_of_a_program_turn_working_for_a_session_keeps_that_session() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let ask = super::super::process_drive::AskId::of_parked(ProcessId::Program);
        let asking = kernel.owners.note_asking(&kernel.program_turn(), &ProcessId::Program, ask, Some("ana"));
        drop(stream);
        kernel.settle_host_work();
        assert!(!kernel.session_ended("ana"), "a session ended while a program turn working for it waited on its host");
        drop(asking);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "the end of the ask did not end the dropped session");
    }

    // Control: the same ask naming no session keeps none.
    #[test]
    fn control_a_host_ask_of_the_programs_own_work_keeps_no_session() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let ask = super::super::process_drive::AskId::of_parked(ProcessId::Program);
        let asking = kernel.owners.note_asking(&kernel.program_turn(), &ProcessId::Program, ask, None);
        drop(stream);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "the program's own ask kept a session it does not work for");
        drop(asking);
    }

    // EXEC-DIST-9: a page opening is open from its send to its end, and only it holds back the page's later events: other
    // work of the session's own process holds back no trait's.
    #[test]
    fn a_page_opening_marks_its_sessions_process_from_its_send_to_its_end() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let opens = || kernel.owners.procs.keeps_order(&ProcessId::viewer("ana"));
        assert!(!opens());
        let reply = kernel.post_route_mount(&kernel.host_turn(Some("ana")), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Viewer);
        assert!(opens(), "a page opening waiting in its session's mailbox is not read as open");
        reply.wait().expect("the mount runs");
        kernel.settle_host_work();
        assert!(!opens(), "a page opening that ended is still read as open");
        drop(stream);
    }

    // The opening is over when its seeds are, not when it is announced: a run between the two still finds it open.
    #[test]
    fn a_page_opening_stays_open_between_its_announcement_and_its_seeds() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let reply = kernel.post_route_mount(&kernel.host_turn(Some("ana")), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Viewer);
        let (tell, told) = std::sync::mpsc::channel();
        let pool = Arc::clone(&kernel.owners);
        kernel.post_process_run(ProcessId::viewer("ana"), Box::new(move |_| tell.send(pool.procs.keeps_order(&ProcessId::viewer("ana"))).unwrap()));
        reply.wait().expect("the mount runs");
        kernel.settle_host_work();
        assert_eq!(told.recv(), Ok(true), "the opening was read as over before its seeds ran");
        assert!(!kernel.owners.procs.keeps_order(&ProcessId::viewer("ana")));
        drop(stream);
    }

    #[test]
    fn control_other_work_of_the_session_opens_no_page() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let ana = ProcessId::viewer("ana");
        kernel.post_process_run(ana.clone(), Box::new(|_| {}));
        assert_eq!(kernel.owners.procs.with(&ana, |proc| (proc.busy(), proc.keeps_order())), Some((true, false)));
        kernel.settle_host_work();
        drop(stream);
    }

    // EXEC-DIST-9: an end takes what its session's record holds before anything else may take the record away.
    #[test]
    fn a_hold_let_go_while_its_sessions_end_still_runs_leaves_the_record_to_the_end() {
        let kernel = mounting_desk_on(true);
        let first = kernel.open_session_stream("ana");
        let owed = kernel.owners.procs.owed("ana");
        kernel.session_lives.free("ana");
        drop(first);
        kernel.settle_host_work();
        let ana = orbital_core_base::session_key::SessionKey::viewer("ana").unwrap();
        let holds = || kernel.records.holds(super::super::process::ProcessRef::of(&ana));
        kernel.records.write(&ana, |_| {});
        // The end's own mark, not yet the one it leaves when it has taken the record.
        kernel.session_lives.forget_end("ana");
        let late = kernel.owners.procs.owed_by("ana", &ProcessId::part("ana", "Desk"));
        kernel.owners.let_go(owed);
        kernel.owners.let_go(late);
        assert!(holds(), "a record was taken away under the end that harvests it");
    }

    #[test]
    fn control_a_hold_let_go_after_its_sessions_end_takes_the_late_record_away() {
        let kernel = mounting_desk_on(true);
        let first = kernel.open_session_stream("ana");
        let owed = kernel.owners.procs.owed("ana");
        kernel.session_lives.free("ana");
        drop(first);
        kernel.settle_host_work();
        let ana = orbital_core_base::session_key::SessionKey::viewer("ana").unwrap();
        kernel.records.write(&ana, |_| {});
        kernel.owners.let_go(owed);
        assert!(!kernel.records.holds(super::super::process::ProcessRef::of(&ana)), "work that outlived the end left a record nobody ends");
    }

    // EXEC-DIST-9: an asked end does not wait for a turn parked on an ask that leaves its process free: it abandons it.
    #[test]
    fn a_hold_of_a_turn_parked_beside_its_process_keeps_no_asked_end_waiting() {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let (ana, desk) = (ProcessId::viewer("ana"), ProcessId::part("ana", "Desk"));
        let works = || kernel.owners.procs.traits_at_work(&ana);
        let mut owed = kernel.owners.procs.owed_by("ana", &desk);
        assert!(works(), "control: work of the session's trait is counted");
        let (sent, heard) = std::sync::mpsc::channel();
        kernel.begin_drop(&ana, Box::new(move |answer| sent.send(answer.is_err()).unwrap()));
        kernel.settle_host_work();
        assert_eq!(heard.try_recv(), Ok(true), "a session was dropped under its own trait's work");
        kernel.owners.owed_parks(&mut owed);
        assert!(!works() && kernel.session_owes("ana"), "the parked turn holds the end, or no longer keeps the session");
        kernel.owners.owed_runs(&mut owed, &desk);
        assert!(works(), "the rest of the turn is not waited for");
        kernel.owners.let_go(owed);
        assert!(!works());
        drop(stream);
    }

    /// Whether `Page` stepped a delivery that reached its process after its session's end was asked for and while other
    /// work of the session still ran: a message of its own (`posted`), or part of a dispatch already running.
    fn stepped_behind_an_asked_end(posted: bool) -> bool {
        let kernel = mounting_desk_on(true);
        let stream = kernel.open_session_stream("ana");
        let (ana, page) = (ProcessId::viewer("ana"), ProcessId::part("ana", "Page"));
        let open = kernel.owners.procs.owed_by("ana", &ProcessId::part("ana", "Seeder"));
        drop(stream);
        kernel.end_session_then("ana", Box::new(|_| {}));
        let context = crate::kernel::viewer_dispatch::RunContext::at_boundary(Some(Arc::from("ana")));
        let sent = SentUnit { posted, ..SentUnit::posted_to("Page", None, "INIT", Value::Null, Value::Null, Arc::new(context)) };
        kernel.owners.mail(page.clone(), OwnerMessage::Deliver(Box::new(sent)));
        kernel.settle_host_work();
        assert!(!kernel.session_is_over("ana"), "the end ran under work that began before it");
        let stepped = kernel.records.read_or_empty(page.borrowed(), |record| record.states.instances().any(|state| state.trait_name == "Page"));
        kernel.owners.let_go(open);
        kernel.settle_host_work();
        assert!(kernel.session_is_over("ana"), "the asked end never ran");
        assert!(!kernel.owners.procs.traits_at_work(&ana));
        stepped
    }

    // EXEC-DIST-9: a trait that keeps posting to itself holds up no asked end: only what a running dispatch does goes on.
    #[test]
    fn a_post_behind_an_asked_end_is_dropped() {
        assert!(!stepped_behind_an_asked_end(true));
    }

    #[test]
    fn control_a_delivery_of_a_dispatch_already_running_still_steps_behind_an_asked_end() {
        assert!(stepped_behind_an_asked_end(false));
    }

    // Control: a session no request set up has no process that outlives its message.
    #[test]
    fn control_the_mailbox_of_a_session_never_set_up_is_forgotten_once_it_holds_nothing() {
        let kernel = mounting_desk_on(true);
        mounted_as(&kernel, "stray");
        assert!(!kernel.owners.procs.placed(&ProcessId::viewer("stray")));
    }

    // A mount revives an ended session (EXEC-DIST-19): its process begins again, and its mailbox is kept again.
    #[test]
    fn a_revived_sessions_mailbox_is_kept_again() {
        let kernel = mounting_desk_on(true);
        let ana = ProcessId::viewer("ana");
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("set up"));
        kernel.session_lives.free("ana");
        assert!(!kernel.owners.procs.placed(&ana));
        let request = kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount revives the session");
        mounted_as(&kernel, "ana");
        assert!(kernel.owners.procs.placed(&ana) && !kernel.owners.procs.has(&ana));
        drop(request);
    }

    // A kept mailbox at rest holds what a mailbox made anew holds: nothing a past message left is read by the next one, and
    // a reader that looked before the rest sees its facts are stale.
    #[test]
    fn a_kept_mailbox_at_rest_holds_what_a_new_one_holds() {
        let procs = super::mailbox::Procs::default();
        let ana = ProcessId::viewer("ana");
        procs.keep(&ana, false);
        let wakes = procs.with_or_new(&ana, |proc| {
            proc.waits.push((7, Vec::new()));
            proc.wakes
        });
        let _rested = procs.retire(&ana);
        assert!(procs.placed(&ana) && !procs.has(&ana));
        let (waits, later) = procs.with_or_new(&ana, |proc| (proc.waits.len(), proc.wakes));
        assert_eq!(waits, 0);
        assert!(later > wakes);
    }

    // Control: a mailbox that still holds something is neither emptied nor forgotten.
    #[test]
    fn control_a_kept_mailbox_that_holds_a_parked_turn_is_left_as_it_is() {
        let procs = super::mailbox::Procs::default();
        let ana = ProcessId::viewer("ana");
        procs.keep(&ana, false);
        procs.with_or_new(&ana, |proc| {
            proc.hold_up();
            proc.waits.push((7, Vec::new()));
        });
        let _rested = procs.retire(&ana);
        assert_eq!(procs.with(&ana, |proc| proc.waits.len()), Some(1));
        procs.release(&ana);
        assert!(procs.placed(&ana), "an ended session's mailbox left the table while a turn of it was parked");
        let released = procs.with(&ana, |proc| proc.hold_down()).expect("still there");
        assert!(released.is_empty());
        let _rested = procs.retire(&ana);
        assert!(!procs.placed(&ana));
    }

    /// A host that reports session work as the test sets it, and counts what the kernel asks and tells it.
    #[derive(Default)]
    struct WatchedHost {
        busy: std::sync::atomic::AtomicBool,
        /// One call per quiet check that found the session's mailbox owed nothing.
        checks: std::sync::atomic::AtomicUsize,
        freed: std::sync::atomic::AtomicUsize,
        /// Armed: the next check sees a stream open and drop again while it looks.
        reconnect: orbital_core_base::sync::Mutex<Option<std::sync::Weak<RuntimeKernel>>>,
    }

    impl crate::kernel::SessionPending for WatchedHost {
        fn pending(&self, session: &str) -> bool {
            use std::sync::atomic::Ordering::SeqCst;
            // A check that asks for itself again would never let `settle_host_work` return.
            let spun = self.checks.fetch_add(1, SeqCst) > 50;
            let armed = self.reconnect.lock().take();
            if let Some(kernel) = armed.and_then(|kernel| kernel.upgrade()) {
                drop(kernel.open_session_stream(session));
            }
            !spun && self.busy.load(SeqCst)
        }

        fn session_freed(&self, _: &str) {
            self.freed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// `ana` mounted with one stream open, on a calling-thread kernel watched by its host.
    fn watched_ana() -> (Arc<RuntimeKernel>, Arc<WatchedHost>, crate::kernel::SessionStream) {
        let kernel = mounting_desk_on(true);
        let host = Arc::new(WatchedHost::default());
        kernel.set_session_pending(host.clone());
        let stream = kernel.open_session_stream("ana");
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("the mount sets the session up"));
        mounted_as(&kernel, "ana");
        host.checks.store(0, std::sync::atomic::Ordering::SeqCst);
        (kernel, host, stream)
    }

    // EXEC-DIST-9: a dropped session its host still works for is checked once and then left alone until the host says the
    // work ended. Its own check coming to rest asks for no other.
    #[test]
    fn a_dropped_session_with_host_work_is_checked_once_and_ends_when_the_host_frees_it() {
        use std::sync::atomic::Ordering::SeqCst;
        let (kernel, host, stream) = watched_ana();
        host.busy.store(true, SeqCst);
        drop(stream);
        kernel.settle_host_work();
        assert_eq!(host.checks.load(SeqCst), 1, "one check for one dropped stream");
        kernel.settle_host_work();
        assert_eq!(host.checks.load(SeqCst), 1, "an idle session was checked again");
        assert!(!kernel.owners.procs.quiet_asked("ana") && !kernel.session_ended("ana"));
        kernel.free_quiet_sessions();
        assert_eq!(host.checks.load(SeqCst), 2, "one check for one host call");
        assert!(!kernel.session_ended("ana"), "a session ended under work its host reports");
        host.busy.store(false, SeqCst);
        kernel.free_quiet_sessions();
        assert!(kernel.session_ended("ana"), "the session did not end once its host's work had");
        assert_eq!(host.freed.load(SeqCst), 1);
    }

    // A stream that opens and drops while the check looks makes that check's reading stale: it ends nothing, the drop
    // asks for another, and the session ends once.
    #[test]
    fn a_stream_dropped_during_a_quiet_check_ends_the_session_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let (kernel, host, stream) = watched_ana();
        *host.reconnect.lock() = Some(Arc::downgrade(&kernel));
        drop(stream);
        kernel.settle_host_work();
        assert_eq!(host.checks.load(SeqCst), 2, "the drop during the check asked for one more");
        assert!(kernel.session_ended("ana"));
        assert_eq!(host.freed.load(SeqCst), 1, "the session's end ran more than once");
        assert!(kernel.queued_session_ends("ana").is_empty() && !kernel.session_lives.end_asked("ana"));
    }

    // Control: a stream that reconnects before the check runs keeps the session.
    #[test]
    fn control_a_reconnect_before_the_quiet_check_keeps_the_session() {
        let (kernel, host, stream) = watched_ana();
        drop(stream);
        assert!(kernel.owners.procs.quiet_asked("ana"), "the drop sent no quiet check");
        let again = kernel.open_session_stream("ana");
        kernel.settle_host_work();
        assert!(!kernel.session_ended("ana") && !kernel.session_lives.end_asked("ana"));
        assert_eq!(host.freed.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(again);
    }

