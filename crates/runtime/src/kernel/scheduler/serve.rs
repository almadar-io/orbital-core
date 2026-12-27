//! The one way a thread waits for a reply: it runs the one scheduler's runnable turns until the reply is ready (EXEC-CONC-9a).

use super::driven::Drained;
use super::never_blocks_a_scheduler;
use crate::kernel::owners::OwnerPool;
use crate::kernel::KernelError;

/// What a wait does when nothing runnable can make its reply ready.
pub(super) enum OnIdle<'a> {
    /// On the calling-thread scheduler the wait is on itself and is refused, naming `what`; where scheduler threads (or no
    /// pool) run it, the thread may not be one and [`Served::Idle`] tells the caller to block.
    Refuse(&'a str),
    /// As [`Self::Refuse`], but the thread that answers asks may block in it: a drive's wait, which an ask hands back to
    /// that thread ([`super::host_drive::drive`]), or a wait no ask is needed to end (the owners' judgements of a
    /// registration).
    Hears(&'a str),
    /// A host's thread: it serves a calling-thread queue until ready ([`super::driven::DrivenLane::serve_host_until`]), and blocks in the
    /// closure where it drains no queue.
    Block(Box<dyn FnOnce() + 'a>),
    /// The caller decides: [`Served::Idle`].
    Return,
}

impl<'a> OnIdle<'a> {
    fn what(&self) -> &'a str {
        match self {
            OnIdle::Refuse(what) | OnIdle::Hears(what) => what,
            OnIdle::Block(_) | OnIdle::Return => "a host's wait",
        }
    }

    /// Whether the thread sleeps on a reply that nothing wakes it from but the reply.
    fn sleeps_deaf(&self) -> bool {
        matches!(self, OnIdle::Refuse(_) | OnIdle::Block(_))
    }
}

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Served {
    Ready,
    Idle,
}

/// The wait on itself `what` would be, refused.
pub(crate) fn self_wait(what: &str) -> KernelError {
    KernelError::SelfWait(format!("{what} can never be answered: nothing is runnable on the calling-thread scheduler, so its caller would wait on itself (EXEC-CONC-2)"))
}

/// The wait of a thread that answers the kernel's asks, refused.
fn waits_on_its_answerer(what: &str) -> KernelError {
    KernelError::SelfWait(format!("{what} cannot be waited for: this host's thread answers the kernel's asks, so what it waits for may need that same thread (EXEC-CONC-2)"))
}

fn settle(drained: Drained, ready: &dyn Fn() -> bool, on_idle: OnIdle<'_>) -> Result<Served, KernelError> {
    if drained == Drained::Ready {
        return Ok(Served::Ready);
    }
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    if let Drained::Diverged { expected, queued } = &drained {
        return Err(KernelError::Internal(format!("the followed recording names {expected} next, which never became runnable while {} waited", queued.join(", "))));
    }
    match on_idle {
        OnIdle::Refuse(_) | OnIdle::Hears(_) => Err(self_wait(on_idle.what())),
        OnIdle::Block(block) => {
            if !ready() {
                never_blocks_a_scheduler("a host's reply");
                block();
            }
            Ok(Served::Ready)
        }
        OnIdle::Return => Ok(Served::Idle),
    }
}

/// Wait on `pool`'s scheduler until `ready`. The calling-thread scheduler runs what is runnable; scheduler threads (or no
/// pool) are not drained: `Refuse` there declares the wait never blocks a scheduler and ends `Idle`, `Block` blocks.
/// Where the host answers the asks of a pool scheduler threads run, neither may sleep: the reply may need an ask only
/// that host's thread answers. `Hears` states a wait that may.
pub(super) fn serve_until(pool: Option<&OwnerPool>, ready: &dyn Fn() -> bool, on_idle: OnIdle<'_>) -> Result<Served, KernelError> {
    super::host_wait::outside_turn(on_idle.what())?;
    if ready() {
        return Ok(Served::Ready);
    }
    match pool {
        Some(pool) if !pool.threads() => {
            let drained = pool.with_here_queue(|queue| match on_idle {
                #[cfg(not(target_arch = "wasm32"))]
                OnIdle::Block(_) => queue.serve_host_until(ready),
                _ => queue.drain_until(ready),
            });
            settle(drained.unwrap_or(Drained::Idle), ready, on_idle)
        }
        _ => {
            if on_idle.sleeps_deaf() && pool.is_some_and(OwnerPool::host_answers_asks) {
                return Err(waits_on_its_answerer(on_idle.what()));
            }
            match on_idle {
                OnIdle::Refuse(_) | OnIdle::Hears(_) => {
                    never_blocks_a_scheduler(on_idle.what());
                    Ok(Served::Idle)
                }
                OnIdle::Block(block) => {
                    never_blocks_a_scheduler("a host's reply");
                    block();
                    Ok(Served::Ready)
                }
                OnIdle::Return => Ok(Served::Idle),
            }
        }
    }
}
