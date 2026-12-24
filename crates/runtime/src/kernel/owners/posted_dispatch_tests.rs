    use super::*;
    use orbital_core_base::effect_types::RuntimeEnvironment;

    // Control: a host's thread running nothing in place is no opener's turn.
    #[test]
    fn control_a_thread_running_nothing_in_place_is_no_openers_turn() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default());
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
