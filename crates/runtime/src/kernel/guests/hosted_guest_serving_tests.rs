    use super::{in_guest, in_owner, serve_hosted_by_opener, KernelConfig, RuntimeEnvironment, RuntimeKernel};
    use crate::entity_source::InMemoryEntityCache;
    use std::sync::mpsc::{channel, Receiver};
    use std::sync::Arc;
    use std::time::Duration;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER))
    }

    /// A turn of the opener posts work to the guest; the host's one drain of the opener's scheduler follows.
    fn drained_opener(joined: bool) -> Receiver<()> {
        let (opener, guest) = (kernel(), kernel());
        if joined {
            serve_hosted_by_opener(&guest, &opener, "guest-1").expect("the opener shares its queue");
        }
        let (ran, heard) = channel();
        let (drained, over) = channel();
        let held = Arc::clone(&guest);
        std::thread::spawn(move || {
            in_owner(&opener, None, move |_| in_guest(&held, move |_| ran.send(()).expect("the test listens")));
            opener.settle_host_work();
            drained.send(guest)
        });
        let _guest = over.recv_timeout(Duration::from_secs(5)).expect("the drain did not end");
        heard
    }

    // EXEC-CONC-3: posting into a guest runs none of its turns on the posting thread.
    #[test]
    fn a_guests_posted_turn_runs_on_its_draining_host_callers_thread() {
        let (opener, guest) = (kernel(), kernel());
        serve_hosted_by_opener(&guest, &opener, "guest-1").expect("the opener shares its queue");
        let (ran, heard) = channel();
        let held = Arc::clone(&guest);
        let (posted, over) = channel();
        std::thread::spawn(move || {
            in_owner(&held, None, move |_| ran.send(std::thread::current().id()).expect("the test listens"));
            posted.send(())
        });
        over.recv_timeout(Duration::from_secs(5)).expect("the post did not return");
        assert!(heard.try_recv().is_err(), "the posting thread ran the guest's turn");
        opener.settle_host_work();
        assert_eq!(heard.recv_timeout(Duration::from_secs(5)), Ok(std::thread::current().id()));
    }

    #[test]
    fn a_host_drain_awaiting_a_hosted_guests_landing_runs_that_guests_turns() {
        assert!(drained_opener(true).try_recv().is_ok(), "the opener's drain never ran the guest's turn");
    }

    #[test]
    fn control_a_guest_on_a_queue_of_its_own_is_not_run_by_its_openers_drain() {
        assert!(drained_opener(false).try_recv().is_err());
    }

    /// Opens a guest over its own rows from an opener whose boot `PATH` is `path`, dispatches into it once, and answers
    /// the guest's anchors.
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    fn anchors_of_a_dispatched_guest(path: &std::path::Path) -> orbital_core_base::os_grants::OsAnchors {
        use orbital_core_base::json_value::from_json_value;
        use orbital_core_base::os_grants::{EnvSnapshot, OsAnchors};
        let guest = serde_json::json!({ "name": "G", "typeContractVersion": 1, "orbitals": [{
            "name": "G",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "PING" }] } }],
            "pages": [{ "name": "P", "path": "/p", "traits": [{ "ref": "T" }] }]
        }] });
        let emit = serde_json::json!({ "success": "ANSWERED", "failure": "REFUSED" });
        let opener = serde_json::json!({ "name": "Playground", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", { "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                { "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", "G.T.PING", {}, { "guest": "@entity.guest", "emit": emit }]] },
                { "from": "idle", "to": "idle", "event": "ANSWERED" },
                { "from": "idle", "to": "idle", "event": "REFUSED" }
            ] } }]
        }] });
        let path = path.to_str().expect("a UTF-8 directory").to_string();
        let (answered, answer) = channel();
        std::thread::spawn(move || {
            let kernel = kernel();
            kernel.set_os_anchors(OsAnchors { env: EnvSnapshot::from_pairs([("PATH".to_string(), path)]), ..OsAnchors::default() });
            kernel.register_schema(from_json_value(&opener).expect("opener")).expect("registered");
            let payload = from_json_value(&serde_json::json!({ "program": guest })).expect("payload");
            crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", payload).expect("opens");
            crate::support::door::run(&kernel.program_turn(), "Opener", None, "ASK", orbital_core_base::value::Value::Null).expect("dispatches");
            let guest = kernel.guests.read().values().next().map(|session| Arc::clone(&session.kernel)).expect("a guest opened");
            let _ = answered.send(guest.os_anchors());
        });
        answer.recv_timeout(Duration::from_secs(5)).expect("the guest was not dispatched")
    }

    #[cfg(all(unix, not(target_arch = "wasm32")))]
    #[test]
    fn a_guests_command_lookup_at_dispatch_is_the_one_fixed_at_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("a directory");
        let probe = dir.path().join("orbital-probe-command");
        std::fs::write(&probe, "#!/bin/sh\n").expect("written");
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).expect("executable");
        let anchors = anchors_of_a_dispatched_guest(dir.path());
        assert_eq!(anchors.resolve_tool("orbital-probe-command"), Ok(probe));
    }

    #[cfg(all(unix, not(target_arch = "wasm32")))]
    #[test]
    fn control_a_guest_reads_no_path_and_finds_no_command_its_openers_path_lacks() {
        let dir = tempfile::tempdir().expect("a directory");
        let anchors = anchors_of_a_dispatched_guest(dir.path());
        assert_eq!(anchors.env.get("PATH"), None);
        assert!(anchors.resolve_tool("sh").is_err());
    }

    /// A guest kernel viewing a page whose session trait `Clock` beats only once `RUN` set `running`.
    fn guest_viewing_a_clock() -> Arc<RuntimeKernel> {
        let guest = clock_guest();
        super::view_page(&guest, &["Clock".to_string()], &Default::default());
        guest
    }

    /// [`guest_viewing_a_clock`] with no page viewed yet.
    fn clock_guest() -> Arc<RuntimeKernel> {
        let guest = kernel();
        guest.serve_here();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "name": "g", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Count", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }, { "name": "running", "type": "boolean", "default": false }] },
            "traits": [{ "name": "Clock", "linkedEntity": "Count",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "RUN", "name": "Run" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [["set", "@entity.running", true]] }] },
                "ticks": [{ "name": "beat", "interval": 20, "guard": ["==", "@entity.running", true], "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }] }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Clock" }] }]
        }] }))
        .expect("schema");
        guest.register_schema(schema).expect("registered");
        guest
    }

    fn run_clock(guest: &RuntimeKernel, session: Option<&str>) {
        guest.host_turn(session).dispatch("Clock", None, "RUN", orbital_core_base::value::Value::Null).expect("RUN steps");
    }

    fn beats(guest: &RuntimeKernel, session: Option<&str>) -> Option<orbital_core_base::value::Value> {
        guest.host_turn(session).snapshot_trait("Clock", None).entity.get("n").cloned()
    }

    #[test]
    fn a_viewed_guest_pages_tick_steps_the_program_sessions_instance_an_input_started() {
        let guest = guest_viewing_a_clock();
        run_clock(&guest, None);
        guest.program_turn().dispatch_armed_tick("Clock", "beat").expect("the tick runs");
        assert_eq!(beats(&guest, None), Some(orbital_core_base::value::Value::Number(1.0)));
    }

    // The guest clock's path (`GuestHost::due`): the program session holds the viewed page's instance.
    #[test]
    fn a_sent_tick_steps_the_viewed_guest_pages_program_session_instance() {
        let guest = guest_viewing_a_clock();
        run_clock(&guest, None);
        assert_eq!(guest.send_due_tick("Clock", "beat"), crate::kernel::owners::DueTickSent::Sent);
        guest.settle_host_work();
        assert_eq!(beats(&guest, None), Some(orbital_core_base::value::Value::Number(1.0)));
    }

    // Nothing drains between the sends but the send itself: the calling thread is the only one there is.
    #[test]
    fn a_sent_session_beat_on_the_calling_thread_runs_before_the_send_returns_each_time() {
        let guest = clock_guest();
        guest.mount_client("ana", "Main", ["Clock"]);
        run_clock(&guest, Some("ana"));
        for beat in [1.0, 2.0] {
            assert_eq!(guest.send_due_tick("Clock", "beat"), crate::kernel::owners::DueTickSent::Sent);
            assert_eq!(beats(&guest, Some("ana")), Some(orbital_core_base::value::Value::Number(beat)));
        }
    }

    #[test]
    fn control_a_second_session_of_the_guest_ticks_its_own_instance() {
        let guest = guest_viewing_a_clock();
        guest.mount_client("ana", "Main", ["Clock"]);
        run_clock(&guest, Some("ana"));
        guest.program_turn().dispatch_armed_tick("Clock", "beat").expect("the tick runs");
        guest.settle_host_work();
        assert_eq!(beats(&guest, Some("ana")), Some(orbital_core_base::value::Value::Number(1.0)));
        assert_ne!(beats(&guest, None), Some(orbital_core_base::value::Value::Number(1.0)), "the program session's clock was never started");
    }
