//! A host's drive of a dispatch it posted for a host-answered kernel (EXEC-CONC-9a).

use super::host_wait;
use crate::kernel::call::CallSlot;
use crate::kernel::owners::OwnerPool;
use crate::kernel::viewer_dispatch::{Notice, ViewerReply};
use crate::kernel::{KernelError, RuntimeKernel};
use crate::resumable::{DispatchError, DispatchOutcomes};
use std::sync::Arc;

/// What a host did with an asked turn: answered it in place, or took it to answer later.
pub(crate) enum OnAsk {
    Answered,
    Handed,
}

/// How a drive ended: the reply landed, the host took the asks of the token named, or nothing runnable can do either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Driven {
    Replied,
    Handed(u64),
    Idle,
}

/// Refuses a host drive from inside a turn; a poster asks before it posts, so a refused call leaves nothing posted.
pub(crate) fn refuse_in_turn() -> Result<(), KernelError> {
    host_wait::outside_turn("a host drive")
}

/// The result of a posted dispatch: a reply that has not landed is refused inside a turn.
#[track_caller]
pub(crate) fn outcome(reply: ViewerReply) -> Result<DispatchOutcomes, DispatchError> {
    reply.wait()
}

/// Runs a post's work on the calling-thread scheduler until `ran` holds; refused inside a turn.
pub(crate) fn drain_posted(pool: &OwnerPool, ran: impl Fn() -> bool) -> Result<(), KernelError> {
    host_wait::drain_here_until(pool, ran)
}

/// [`drain_posted`] for a sender that owes its caller nothing from the drain: from inside a turn it does nothing.
pub(crate) fn drain_if_outside_turn(pool: &OwnerPool, ran: impl Fn() -> bool) {
    if !super::here::in_turn() {
        // A diverged recording still refuses the next drain.
        let _ = host_wait::drain_here_until(pool, ran);
    }
}

/// Serve the scheduler until the dispatch posted under `token` lands `reply` or `on_ask` takes an ask; refused inside a turn.
pub(crate) fn drive(kernel: &RuntimeKernel, token: u64, reply: &ViewerReply, on_ask: &mut dyn FnMut(u64) -> OnAsk) -> Result<Driven, KernelError> {
    refuse_in_turn()?;
    let pool = kernel.owner_pool();
    // A host of a kernel on scheduler threads is told only what has already landed.
    if pool.threads() {
        return Ok(if reply.ready() { Driven::Replied } else { Driven::Idle });
    }
    loop {
        let slot = Arc::new(CallSlot::<Notice>::new("a posted dispatch".to_string(), None));
        let fill = Arc::clone(&slot);
        kernel.notify_posted(token, reply.landing(), Box::new(move |notice| fill.fill(Ok(notice))))?;
        match host_wait::wait_in_place_woken(pool, "the dispatch", || slot.ready(), |wake| slot.when_ready(wake), || slot.wait_landed()) {
            Ok(()) => {}
            Err(KernelError::SelfWait(_)) => return Ok(Driven::Idle),
            Err(failed) => return Err(failed),
        }
        match slot.take() {
            Some(Ok(Notice::Replied)) => return Ok(Driven::Replied),
            Some(Ok(Notice::Asking(asked))) => {
                if let OnAsk::Handed = on_ask(asked) {
                    return Ok(Driven::Handed(asked));
                }
            }
            Some(Err(_)) | None => return Ok(Driven::Idle),
        }
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use super::super::{Runnable, TurnEnd};
    use super::*;
    use crate::config::KernelConfig;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::call::Down;
    use crate::resumable::DispatchError;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    type Seen = Result<Driven, String>;

    fn host_answered() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::default());
        kernel.answer_calls_by_host();
        kernel
    }

    fn drive_landed(kernel: &RuntimeKernel) -> Seen {
        let reply = ViewerReply::answered(Err(DispatchError::Down(Down::NoReply)));
        drive(kernel, 1, &reply, &mut |_| OnAsk::Handed).map_err(|refused| refused.to_string())
    }

    struct Drives {
        kernel: Arc<RuntimeKernel>,
        seen: Arc<Mutex<Option<Seen>>>,
    }

    impl Runnable for Drives {
        fn turn(&self) -> TurnEnd {
            let seen = drive_landed(&self.kernel);
            *self.seen.lock().unwrap() = Some(seen);
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "drives".to_string()
        }
        fn abandoned(&self) {}
    }

    fn bounded(run: impl FnOnce() -> Seen + Send + 'static) -> Seen {
        let (told, heard) = mpsc::channel();
        std::thread::spawn(move || told.send(run()));
        heard.recv_timeout(Duration::from_secs(5)).expect("the drive did not end")
    }

    #[test]
    fn a_host_drive_entered_inside_a_turn_is_refused() {
        let seen = bounded(|| {
            let kernel = host_answered();
            let seen = Arc::new(Mutex::new(None));
            let turn = Arc::new(Drives { kernel: Arc::clone(&kernel), seen: Arc::clone(&seen) });
            kernel.owner_pool().with_here_queue(|queue| {
                queue.offer(turn);
                queue.drain_until(|| seen.lock().unwrap().is_some())
            });
            let taken = seen.lock().unwrap().take();
            taken.expect("the turn did not run")
        });
        assert_eq!(seen, Err("a host drive was entered from inside a turn".to_string()));
    }

    #[test]
    fn a_drive_from_a_turn_on_another_programs_queue_is_refused() {
        let seen = bounded(|| {
            let (running, driven) = (host_answered(), host_answered());
            let seen = Arc::new(Mutex::new(None));
            let turn = Arc::new(Drives { kernel: driven, seen: Arc::clone(&seen) });
            running.owner_pool().with_here_queue(|queue| {
                queue.offer(turn);
                queue.drain_until(|| seen.lock().unwrap().is_some())
            });
            let taken = seen.lock().unwrap().take();
            taken.expect("the turn did not run")
        });
        assert_eq!(seen, Err("a host drive was entered from inside a turn".to_string()));
    }

    #[test]
    fn control_a_host_drive_outside_a_turn_sees_the_landed_reply() {
        assert_eq!(bounded(|| drive_landed(&host_answered())), Ok(Driven::Replied));
    }
}
