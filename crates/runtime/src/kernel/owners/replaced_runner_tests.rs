    use super::*;

    struct DropProbe {
        kernel: std::sync::Weak<RuntimeKernel>,
        free: Arc<orbital_core_base::sync::Mutex<Option<bool>>>,
    }

    impl Runnable for DropProbe {
        fn turn(&self) -> TurnEnd {
            TurnEnd::Empty
        }

        fn label(&self) -> String {
            "probe".to_string()
        }

        fn abandoned(&self) {}
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            if let Some(kernel) = self.kernel.upgrade() {
                *self.free.lock() = Some(kernel.here_runner.get().is_some());
            }
        }
    }

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::support::config(),
        )
    }

    // G-ORBITAL-CORE-469: the replaced runner's queue drops with it, and its runnables' destructors run.
    #[test]
    fn serving_a_guest_drops_the_replaced_runner_outside_the_lock() {
        let (opener, guest) = (kernel(), kernel());
        let free = Arc::new(orbital_core_base::sync::Mutex::new(None));
        let own = guest.here_runner.get().expect("a new kernel has a runner");
        own.queue().expect("on its own queue").offer(Arc::new(DropProbe { kernel: Arc::downgrade(&guest), free: Arc::clone(&free) }));
        drop(own);
        let (served, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || served.send(guest.serve_as_guest_of(&opener, "guest").is_ok()));
        assert!(done.recv_timeout(std::time::Duration::from_secs(5)).expect("the replaced runner was dropped under the slot's lock"), "the opener shares its queue");
        assert_eq!(*free.lock(), Some(true));
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn a_guest_of_an_opener_with_no_shareable_queue_is_refused_not_queued() {
        // The opener is served by another kernel's sink, whose lane is not the opener's own queue.
        let (opener, guest, other) = (kernel(), kernel(), kernel());
        let native = Arc::new(crate::native_host::NativeHost::new(
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            Arc::new(crate::os_host::OsHandles::default()),
        ));
        let sink = Arc::new(
            crate::os_host::completion::KernelCompletionSink::new(
                Arc::clone(&other),
                native,
                Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
            ),
        );
        let served: Arc<dyn OwnerRunner> = sink.clone();
        opener.serve_owners(Arc::downgrade(&served));
        let own = guest.here_runner.get().expect("a new kernel has a runner");

        assert!(matches!(guest.serve_as_guest_of(&opener, "guest"), Err(KernelError::Internal(_))));

        assert!(guest.here_runner.get().is_some_and(|runner| Arc::ptr_eq(&runner, &own)));
        assert!(guest.owners.guest_name.read().is_none());
        assert_eq!(opener.owners.with_here_queue(|queue| queue.rows(guest.owners.id())), Some(Vec::new()));
    }
