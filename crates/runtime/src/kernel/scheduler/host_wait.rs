//! The waits a host's thread outside any turn makes, each by serving the scheduler's runnable turns (EXEC-CONC-9a).

use super::serve::{serve_queue_until, serve_until, OnIdle, Served};
use crate::kernel::owners::OwnerPool;
use crate::kernel::viewer_dispatch::ViewerReply;
use crate::kernel::{KernelError, RuntimeKernel};

/// On the calling-thread scheduler a send runs nothing: the sender that waits for its message to have run drains until
/// `ran` holds (EXEC-CONC-2).
pub(crate) fn drain_here_until(pool: &OwnerPool, ran: impl Fn() -> bool) {
    let _ = serve_until(Some(pool), &ran, OnIdle::Return);
}

/// A wait no turn can park for. A reply already in is taken. The calling-thread scheduler runs what is runnable until
/// `ready`, and a reply nothing runnable can land is a wait on itself, refused; a host's thread, which serves no
/// mailbox, blocks in `block` (EXEC-CONC-2). A scheduler thread never reaches it: every turn parks on a reply.
pub(crate) fn wait_in_place(pool: Option<&OwnerPool>, what: &str, ready: impl Fn() -> bool, block: impl FnOnce()) -> Result<(), KernelError> {
    if serve_until(pool, &ready, OnIdle::Refuse(what))? == Served::Idle {
        block();
    }
    Ok(())
}

/// [`wait_in_place`] for a reply a host's own thread may still land (a deferred ask's completion closing a lineage
/// ticket): the calling-thread scheduler runs what is runnable, then the host's thread blocks for the rest.
#[cfg(feature = "std")]
pub(crate) fn wait_on_host(pool: Option<&OwnerPool>, ready: impl Fn() -> bool, block: impl FnOnce()) {
    let _ = serve_until(pool, &ready, OnIdle::Block(Box::new(block)));
}

/// The result of a dispatch sent to `kernel`'s mailbox, drained for on this thread until it lands. Nothing runnable
/// while the reply is still out is a wait on itself, refused.
pub(in crate::kernel) fn await_entry(kernel: &RuntimeKernel, reply: ViewerReply) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
    let runner = kernel.here_runner.read().clone();
    let waited = serve_queue_until(runner.as_ref().map(|runner| runner.queue()), &|| reply.ready(), OnIdle::Refuse("the dispatch"));
    if let Err(refused) = waited {
        kernel.owner_pool().withdraw(&reply);
        return Err(refused.into());
    }
    reply.wait()
}

/// The result of a dispatch sent to the Program mailbox of a kernel a host serves: a pool run by the calling thread is
/// drained for on this thread until the reply lands, a pool of scheduler threads is waited on.
pub(in crate::kernel) fn await_served_entry(kernel: &RuntimeKernel, reply: ViewerReply) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
    let pool = kernel.owner_pool();
    if let Err(refused) = wait_in_place(Some(&**pool), "the dispatch", || reply.ready(), || {}) {
        pool.withdraw(&reply);
        return Err(refused.into());
    }
    reply.wait()
}
