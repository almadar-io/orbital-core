//! The one way a thread waits for a reply: it runs the one scheduler's runnable turns until the reply is ready (EXEC-CONC-9a).

use super::here::{Drained, HereQueue};
use super::never_blocks_a_scheduler;
use crate::kernel::owners::OwnerPool;
use crate::kernel::KernelError;

/// What a wait does when nothing runnable can make its reply ready.
pub(crate) enum OnIdle<'a> {
    /// On the calling-thread scheduler the wait is on itself and is refused, naming `what`; where scheduler threads (or no
    /// pool) run it, the thread may not be one and [`Served::Idle`] tells the caller to block.
    Refuse(&'a str),
    /// A host's thread blocks in the closure for what is left.
    Block(Box<dyn FnOnce() + 'a>),
    /// The caller decides: [`Served::Idle`].
    Return,
}

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Served {
    Ready,
    Idle,
}

/// The wait on itself `what` would be, refused.
pub(crate) fn self_wait(what: &str) -> KernelError {
    KernelError::SelfWait(format!("{what} can never be answered: nothing is runnable on the calling-thread scheduler, so its caller would wait on itself (EXEC-CONC-2)"))
}

fn settle(drained: Drained, ready: &dyn Fn() -> bool, on_idle: OnIdle<'_>) -> Result<Served, KernelError> {
    if drained == Drained::Ready {
        return Ok(Served::Ready);
    }
    match on_idle {
        OnIdle::Refuse(what) => Err(self_wait(what)),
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

/// Run `queue`'s turns until `ready`; no queue is nothing runnable.
pub(crate) fn serve_queue_until(queue: Option<&HereQueue>, ready: &dyn Fn() -> bool, on_idle: OnIdle<'_>) -> Result<Served, KernelError> {
    if ready() {
        return Ok(Served::Ready);
    }
    settle(queue.map_or(Drained::Idle, |queue| queue.drain_until(ready)), ready, on_idle)
}

/// Wait on `pool`'s scheduler until `ready`. The calling-thread scheduler runs what is runnable; scheduler threads (or no
/// pool) are not drained: `Refuse` there declares the wait never blocks a scheduler and ends `Idle`, `Block` blocks.
pub(crate) fn serve_until(pool: Option<&OwnerPool>, ready: &dyn Fn() -> bool, on_idle: OnIdle<'_>) -> Result<Served, KernelError> {
    if ready() {
        return Ok(Served::Ready);
    }
    match pool {
        Some(pool) if !pool.threads() => settle(pool.with_here_queue(|queue| queue.drain_until(ready)).unwrap_or(Drained::Idle), ready, on_idle),
        _ => match on_idle {
            OnIdle::Refuse(what) => {
                never_blocks_a_scheduler(what);
                Ok(Served::Idle)
            }
            OnIdle::Block(block) => {
                never_blocks_a_scheduler("a host's reply");
                block();
                Ok(Served::Ready)
            }
            OnIdle::Return => Ok(Served::Idle),
        },
    }
}
