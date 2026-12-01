//! A viewer's dispatch as a message to its session's owner (P-058 P5-3, owner 2026-11-30 night, R1): a dispatch a host
//! begins for a viewer off the scheduler threads is sent to the mailbox of the session kernel that viewer's dispatches
//! run on, and a scheduler thread runs it there, in the viewer's session and asker and in the host's own per-thread
//! state, re-entered around every turn; the thread that began it waits for its result. A dispatch begun on a scheduler
//! thread, on a kernel no host serves owners for, or nested in place runs where it is, as before.

use super::{AskerGuard, KernelError, RuntimeKernel, SessionGuard};
use crate::resumable::{DispatchError, DispatchOutcomes, Progress};
use std::sync::Arc;

pub use super::viewer_scope::ContextGuard;
pub(crate) use super::viewer_scope::RunContext;

/// Enters a host's per-thread state for one turn of a dispatch; what it returns is held for the turn and dropped after.
pub type ThreadEntry = Arc<dyn Fn() -> Box<dyn std::any::Any> + Send + Sync>;

/// What starts a dispatch: everything it reads is its own, so any thread may run it.
pub type DispatchStart = Box<dyn FnOnce() -> Result<Progress<DispatchOutcomes>, DispatchError> + Send>;

/// A dispatch a host begins for a viewer, as a message carries it.
pub struct ViewerDispatch {
    pub(crate) client_id: Option<String>,
    pub(crate) lineage: Option<Arc<super::mount_barrier::MountLineage>>,
    pub(crate) host: Option<ThreadEntry>,
    pub(crate) start: DispatchStart,
    /// The keyed row `(trait, row)` the dispatch is addressed to, when it names one.
    pub(crate) target: Option<(String, String)>,
}

impl ViewerDispatch {
    /// `start`, for the tab `client_id` in the route mount `lineage` (EXEC-SEED-7), with `host` re-entering the host's
    /// per-thread state around each of its turns.
    pub fn new(client_id: Option<String>, lineage: Option<Arc<super::mount_barrier::MountLineage>>, host: Option<ThreadEntry>, start: DispatchStart) -> Self {
        ViewerDispatch { client_id, lineage, host, start, target: None }
    }

    /// This dispatch addressed to `trait_name`'s keyed `row` (P-058 L8b): a host's thread sends it to that row's owner.
    pub fn addressed_to(mut self, trait_name: &str, row: &str) -> Self {
        self.target = Some((trait_name.to_string(), row.to_string()));
        self
    }

    /// The start, for a dispatch answered back to run where it is.
    pub fn into_start(self) -> DispatchStart {
        self.start
    }
}

/// Who a viewer's dispatch runs as on whichever thread runs its turn: the session and asker the thread that began it had
/// entered, its detachment, and the host's per-thread state.
#[derive(Clone)]
pub struct ViewerThread {
    pub(crate) session: Option<Arc<str>>,
    pub(crate) asker: Option<Arc<str>>,
    pub(crate) detached: bool,
    pub(crate) host: Option<ThreadEntry>,
    /// Who the thread that began it stepped as, when it began it inside a run or a completion (EXEC-FIELD-3).
    pub(crate) identity: Option<Arc<super::identity_session::RunIdentity>>,
}

/// The scopes one turn of a viewer's dispatch holds on its thread; each puts back what the thread had when it drops.
pub(crate) struct ViewerThreadGuard {
    _host: Option<Box<dyn std::any::Any>>,
    _detached: super::owners::DetachedScope,
    _asker: AskerGuard,
    _session: SessionGuard,
    _identity: Option<super::identity_session::RunIdentityGuard>,
}

impl RuntimeKernel {
    /// Run this thread as `thread` until the guard drops.
    pub(crate) fn enter_viewer_thread(&self, thread: &ViewerThread) -> ViewerThreadGuard {
        let session = match &thread.session {
            Some(session) => self.enter_session(session),
            None => self.enter_program_session(),
        };
        let asker = self.enter_asker(thread.asker.clone());
        let detached = super::owners::DetachedScope::set(thread.detached);
        let host = thread.host.as_ref().map(|enter| enter());
        let identity = thread.identity.clone().map(|identity| self.enter_run_identity(identity));
        ViewerThreadGuard { _host: host, _detached: detached, _asker: asker, _session: session, _identity: identity }
    }
}

type Reply = Result<DispatchOutcomes, DispatchError>;

/// A result and when it was sent, by the kernel's monotonic clock.
type Sent = (u64, Reply);

/// The legs of viewers' dispatches sent to their owners, as running totals (P-058 park cost).
#[derive(Default)]
pub(crate) struct ViewerTimes {
    /// From the message being sent to its first turn starting.
    pub(crate) queue: super::scheduler::Timing,
    /// Each turn of a viewer's dispatch, its first and its resumes.
    pub(crate) run: super::scheduler::Timing,
    /// From a park to the reply it waits on landing.
    pub(crate) parked: super::scheduler::Timing,
    /// From the result being sent to the waiting thread having it.
    reply: super::scheduler::Timing,
    /// From the message being sent to the waiting thread having the result.
    total: super::scheduler::Timing,
}

impl ViewerTimes {
    pub(crate) fn tables(&self) -> Vec<(&'static str, usize)> {
        let mut rows = Vec::with_capacity(15);
        rows.extend(self.queue.rows(["viewerQueueUs", "viewerQueueCount", "viewerQueueMaxUs"]));
        rows.extend(self.run.rows(["viewerRunUs", "viewerRunCount", "viewerRunMaxUs"]));
        rows.extend(self.parked.rows(["viewerParkedUs", "viewerParkedCount", "viewerParkedMaxUs"]));
        rows.extend(self.reply.rows(["viewerReplyUs", "viewerReplyCount", "viewerReplyMaxUs"]));
        rows.extend(self.total.rows(["viewerTotalUs", "viewerTotalCount", "viewerTotalMaxUs"]));
        rows
    }
}

/// Where a viewer's dispatch's result goes: answered once; dropped unanswered (its mailbox, its kernel or its turn went),
/// it answers that.
pub struct ViewerReplyTo {
    tx: Option<std::sync::mpsc::SyncSender<Sent>>,
    pub(crate) active: Option<ActiveViewer>,
    _open: OpenDispatch,
    /// When the dispatch was sent to its owner.
    pub(crate) sent_ns: u64,
}

impl ViewerReplyTo {
    pub(crate) fn send(mut self, result: Reply) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send((super::lane::clock_ns(), result));
        }
    }
}

impl Drop for ViewerReplyTo {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let why = if std::thread::panicking() {
                "crashed: a turn of the viewer's dispatch panicked; the message was dropped"
            } else {
                "the viewer's dispatch was dropped before it ended: its owner's mailbox, its session or its kernel ended"
            };
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, why, "a viewer's dispatch ended unrun");
            let _ = tx.send((super::lane::clock_ns(), Err(DispatchError::Kernel(KernelError::Internal(why.to_string())))));
        }
    }
}

/// The caller's end of a viewer's dispatch sent to its owner.
pub struct ViewerReply {
    rx: std::sync::mpsc::Receiver<Sent>,
    sent_ns: u64,
    times: Arc<ViewerTimes>,
}

impl ViewerReply {
    /// Wait for the dispatch's result.
    pub fn wait(self) -> Reply {
        // Only a guest's opener's turn waits here on a scheduler thread (P-058): its slot goes to a spare meanwhile.
        let received = {
            let _blocked = super::scheduler::Blocking::enter(super::scheduler::BlockKind::Call);
            self.rx.recv()
        };
        match received {
            Ok((replied_ns, result)) => {
                self.times.reply.since(replied_ns);
                self.times.total.since(self.sent_ns);
                result
            }
            Err(_) => Err(DispatchError::Kernel(KernelError::Internal("the viewer's dispatch ended with no reply".to_string()))),
        }
    }
}

/// A viewer's dispatch sent and not yet answered.
struct OpenDispatch(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for OpenDispatch {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// A viewer one of whose dispatches has started and not ended: its other dispatches wait in the mailbox until it ends.
pub struct ActiveViewer {
    active: Arc<orbital_core_base::sync::Mutex<std::collections::HashMap<String, usize>>>,
    viewer: String,
    program: std::sync::Weak<RuntimeKernel>,
}

impl Drop for ActiveViewer {
    fn drop(&mut self) {
        {
            let mut active = self.active.lock();
            if let Some(count) = active.get_mut(&self.viewer) {
                *count -= 1;
                if *count == 0 {
                    active.remove(&self.viewer);
                }
            }
        }
        if let Some(program) = self.program.upgrade() {
            program.wake_postponed();
        }
    }
}

/// An owner pool's book of viewers' dispatches: those sent and not answered, and the viewers with one running.
#[derive(Default)]
pub(crate) struct ViewerBook {
    open: Arc<std::sync::atomic::AtomicUsize>,
    active: Arc<orbital_core_base::sync::Mutex<std::collections::HashMap<String, usize>>>,
    pub(crate) times: Arc<ViewerTimes>,
}

impl ViewerBook {
    pub(crate) fn reply_to(&self) -> (ViewerReplyTo, ViewerReply) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.open.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let sent_ns = super::lane::clock_ns();
        (ViewerReplyTo { tx: Some(tx), active: None, _open: OpenDispatch(Arc::clone(&self.open)), sent_ns }, ViewerReply { rx, sent_ns, times: Arc::clone(&self.times) })
    }

    pub(crate) fn activate(&self, viewer: &str, program: std::sync::Weak<RuntimeKernel>) -> ActiveViewer {
        *self.active.lock().entry(viewer.to_string()).or_insert(0) += 1;
        ActiveViewer { active: Arc::clone(&self.active), viewer: viewer.to_string(), program }
    }

    pub(crate) fn active(&self, viewer: &str) -> bool {
        self.active.lock().contains_key(viewer)
    }

    pub(crate) fn open(&self) -> usize {
        self.open.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn active_count(&self) -> usize {
        self.active.lock().len()
    }
}

/// A viewer's dispatch in its session kernel's mailbox.
pub(crate) struct ViewerMessage {
    pub(crate) dispatch: ViewerDispatch,
    pub(crate) thread: ViewerThread,
    /// The session, else the asker, whose dispatches run on the mailbox's kernel.
    pub(crate) viewer: String,
    pub(crate) reply: ViewerReplyTo,
}
