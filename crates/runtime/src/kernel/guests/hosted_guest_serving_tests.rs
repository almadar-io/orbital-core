    use super::{in_guest, in_owner, serve_hosted_by_opener, KernelConfig, RuntimeEnvironment, RuntimeKernel};
    use crate::entity_source::InMemoryEntityCache;
    use std::sync::mpsc::{channel, Receiver};
    use std::sync::Arc;
    use std::time::Duration;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::default())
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
