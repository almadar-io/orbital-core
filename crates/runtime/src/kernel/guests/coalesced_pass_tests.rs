    use super::{GuestSession, KernelConfig, OrbitalSchema, RuntimeEnvironment, RuntimeKernel, Value, ValueMap};
    use crate::agent_ports::guest_failure;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::guest_hosting::{GuestDispatch, GuestHost, GuestLegDone, GuestMount, GuestStepLater, MountDone, SettleDone};
    use crate::kernel::owners::ProcCommand;
    use crate::kernel::process::ProcessId;
    use orbital_core_base::os::OsErrorKind;
    use orbital_core_base::session_key::SessionKey;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct PassHost {
        kernel: Arc<RuntimeKernel>,
        passes: Arc<AtomicUsize>,
    }

    fn unsupported() -> crate::effects::executor::SubstrateFailure {
        guest_failure(OsErrorKind::Unsupported, "a pass-counting host")
    }

    impl GuestHost for PassHost {
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.kernel)
        }
        fn environment_of(&self, _: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, _: OrbitalSchema) -> Result<(), String> {
            Ok(())
        }
        fn mount_later(&self, _: GuestMount<'_>, done: MountDone) {
            done(Ok(Default::default()))
        }
        fn dispatch_later(&self, ask: GuestDispatch<'_>) {
            (ask.done)(Ok(Default::default()))
        }
        fn request_later(&self, _: &Value, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn inbound_later(&self, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn step_later(&self, ask: GuestStepLater<'_>) {
            (ask.done)(Err("a pass-counting host".to_string()))
        }
        fn begin_leg_later(&self, _: &Value, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn settle_leg_later(&self, _: &str, done: SettleDone) {
            done(Err("a pass-counting host".to_string()))
        }
        fn tick_pass(&self) -> Result<crate::resumable::DispatchOutcomes, String> {
            self.passes.fetch_add(1, Ordering::SeqCst);
            Ok(Default::default())
        }
    }

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER))
    }

    /// An opener with "guest-1" opened by the session "ana", whose passes run in the guest's "ana" process.
    fn opened() -> (Arc<RuntimeKernel>, Arc<RuntimeKernel>, Arc<AtomicUsize>) {
        let (opener, guest) = (kernel(), kernel());
        guest.serve_here();
        let passes = Arc::new(AtomicUsize::new(0));
        let mut session = GuestSession::fresh(Arc::clone(&guest), Arc::new(InMemoryEntityCache::new()), None);
        session.opener_session = Some("ana".to_string());
        session.host = Some(Arc::new(PassHost { kernel: Arc::clone(&guest), passes: Arc::clone(&passes) }));
        opener.guests.write().insert("guest-1".to_string(), session);
        let ana = ProcessId::from(&SessionKey::viewer("ana").expect("a viewer"));
        guest.records.write_states_with(&ana, |_| {});
        (opener, guest, passes)
    }

    fn poll(opener: &Arc<RuntimeKernel>) {
        opener.guest_live_pass("guest-1").expect("the guest is polled");
    }

    fn ana() -> ProcessId {
        ProcessId::viewer("ana")
    }

    #[test]
    fn a_second_live_poll_while_a_pass_is_queued_posts_no_second_pass() {
        let (opener, guest, passes) = opened();
        guest.proc_command(&ProcCommand::Hold { id: ana() }, &ProcessId::Program).expect("held");
        poll(&opener);
        poll(&opener);
        assert_eq!(passes.load(Ordering::SeqCst), 0, "a held process ran a pass");
        guest.proc_command(&ProcCommand::Release { id: ana() }, &ProcessId::Program).expect("released");
        guest.settle_host_work();
        assert_eq!(passes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn control_a_poll_after_the_pass_ran_posts_one() {
        let (opener, guest, passes) = opened();
        poll(&opener);
        guest.settle_host_work();
        poll(&opener);
        guest.settle_host_work();
        assert_eq!(passes.load(Ordering::SeqCst), 2);
    }
