//! One kernel's wake of its host, told by whichever scheduler runs that kernel's mailboxes. It only wakes: it may be
//! told on a scheduler thread, inside a turn.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type Told = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub(crate) struct HostHook {
    told: Mutex<Option<Told>>,
    /// Told on scheduler threads and not yet taken by a host call, so later turns tell nothing more.
    untaken: AtomicBool,
}

impl HostHook {
    fn told(&self) -> Option<Told> {
        self.told.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// A later wake of the kernel replaces the earlier one. A wake due before any was registered, or not yet taken, is
    /// told to this one.
    pub(crate) fn set(&self, told: Told) {
        let (replaced, due) = {
            let mut held = self.told.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (held.replace(Arc::clone(&told)), self.untaken.load(Ordering::Acquire))
        };
        drop(replaced);
        if due {
            told();
        }
    }

    pub(crate) fn is_set(&self) -> bool {
        self.told().is_some()
    }

    pub(crate) fn tell(&self) {
        if let Some(told) = self.told() {
            told();
        }
    }

    pub(crate) fn tell_until_taken(&self) {
        // Marked under the wake's lock, so a wake registered meanwhile sees it or is the one told here.
        let told = {
            let held = self.told.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.untaken.swap(true, Ordering::AcqRel) {
                return;
            }
            held.clone()
        };
        if let Some(told) = told {
            told();
        }
    }

    pub(crate) fn taken(&self) {
        self.untaken.store(false, Ordering::Release);
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use crate::config::KernelConfig;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::owners::OwnerRunner;
    use crate::kernel::RuntimeKernel;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    fn on_scheduler_threads() -> (Arc<RuntimeKernel>, mpsc::Receiver<()>) {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        let unserved: std::sync::Weak<dyn OwnerRunner> = std::sync::Weak::<crate::kernel::here_runner::HereRunner>::new();
        kernel.serve_owners(unserved);
        assert!(kernel.owner_pool().threads(), "control: scheduler threads run this pool");
        let (woke, heard) = mpsc::channel();
        kernel.on_landed(Arc::new(move || {
            let _ = woke.send(());
        }));
        (kernel, heard)
    }

    #[test]
    fn a_kernel_on_scheduler_threads_tells_its_host_once_until_the_host_calls() {
        let (kernel, heard) = on_scheduler_threads();
        kernel.owe_host();
        kernel.owe_host();
        assert_eq!(heard.try_iter().count(), 1, "told once while untaken");
        drop(kernel.host_drain());
        kernel.owe_host();
        assert_eq!(heard.try_iter().count(), 1, "a host call makes the next one heard");
    }

    #[test]
    fn a_wake_due_before_the_host_registers_is_told_when_it_does() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        let unserved: std::sync::Weak<dyn OwnerRunner> = std::sync::Weak::<crate::kernel::here_runner::HereRunner>::new();
        kernel.serve_owners(unserved);
        kernel.owe_host();
        let (woke, heard) = mpsc::channel();
        kernel.on_landed(Arc::new(move || {
            let _ = woke.send(());
        }));
        assert_eq!(heard.try_iter().count(), 1);
    }

    #[test]
    fn a_turn_on_a_scheduler_thread_wakes_the_host() {
        let (kernel, heard) = on_scheduler_threads();
        kernel.post_host_run(None, false, Box::new(|_| {}));
        assert_eq!(heard.recv_timeout(Duration::from_secs(5)), Ok(()));
    }

    #[test]
    fn a_guests_turns_on_scheduler_threads_wake_its_openers_host() {
        let (opener, heard) = on_scheduler_threads();
        let guest = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        guest.serve_as_guest_of(&opener, "guest").expect("a guest of scheduler threads");
        for turn in ["the first", "the one after the host's call"] {
            guest.post_host_run(None, false, Box::new(|_| {}));
            assert_eq!(heard.recv_timeout(Duration::from_secs(5)), Ok(()), "{turn}");
            drop(opener.host_drain());
        }
    }

    #[test]
    fn control_another_kernels_turns_do_not_wake_this_host() {
        let (_opener, heard) = on_scheduler_threads();
        let (other, other_heard) = on_scheduler_threads();
        other.post_host_run(None, false, Box::new(|_| {}));
        assert_eq!(other_heard.recv_timeout(Duration::from_secs(5)), Ok(()));
        assert_eq!(heard.try_iter().count(), 0);
    }
}
