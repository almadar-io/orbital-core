//! A dispatch that waits: progress, replies and the continuations that resume it.

use super::*;

/// A request the dispatch is waiting on.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingRequest {
    pub id: RequestId,
    pub request: IoRequest,
}

/// The host's answer to the request `id`.
#[derive(Debug, Clone, PartialEq)]
pub struct IoReply {
    pub id: RequestId,
    pub answer: IoAnswer,
}

/// Where a resumable dispatch stands.
#[expect(clippy::large_enum_variant, reason = "public unboxed layout is the API; pinned by tests/public_layout_contract.rs")]
pub enum Progress<T> {
    Done(T),
    Await {
        continuation: DispatchContinuation,
        requests: Vec<PendingRequest>,
    },
}

impl<T: std::fmt::Debug> std::fmt::Debug for Progress<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Progress::Done(done) => f.debug_tuple("Done").field(done).finish(),
            Progress::Await {
                continuation,
                requests,
            } => f
                .debug_struct("Await")
                .field("continuation", continuation)
                .field("requests", requests)
                .finish(),
        }
    }
}

/// Why a set of answers cannot resume a dispatch.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ResumeError {
    #[error("request {} was not answered", .0.raw())]
    Unanswered(RequestId),
    #[error("request {} is not one this dispatch is waiting on", .0.raw())]
    Unknown(RequestId),
    #[error("request {} was answered twice", .0.raw())]
    Duplicate(RequestId),
    #[error("the answer to request {} is not the kind that request calls for", .0.raw())]
    WrongKind(RequestId),
    #[error("the replayed step asked for {got:?} where the recorded step asked for {recorded:?}")]
    Diverged {
        recorded: Box<IoRequest>,
        got: Box<IoRequest>,
    },
}

/// A failure of a resumable dispatch.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error(transparent)]
    Kernel(#[from] KernelError),
    #[error(transparent)]
    Resume(#[from] ResumeError),
}

/// A dispatch stopped at its I/O: the whole of what [`RuntimeKernel::resume`] needs to go on.
pub struct DispatchContinuation {
    pub(crate) run: DispatchRun,
    pub(crate) journal: Vec<Exchange>,
    pub(crate) pending: Vec<PendingRequest>,
    pub(crate) next_id: u64,
    /// The rows the host has answered for this dispatch, kept across its steps (see [`ReadCache`]).
    pub(crate) reads: Arc<ReadCache>,
    /// The store ask this dispatch is parked on and the driver orbital's dispatch answering it (EXEC-STORE-4).
    pub(crate) store: Option<Box<StoreLeg>>,
    /// The boot seeds still to write before this dispatch's first step; `None` until taken (the seed barrier).
    pub(crate) seeds: Option<std::collections::VecDeque<(String, StoreAsk)>>,
    /// The kernel's dispatch lane, held while this dispatch is parked (EXEC-CONC-1).
    pub(crate) lane: Option<crate::kernel::lane::LaneHold>,
    /// The keyed calls this dispatch is parked on without the lane: their completions wait for it to end.
    pub(crate) keyed: Option<Box<crate::kernel::lane::KeyedHold>>,
    /// Program deliveries to distinct keyed rows, each its own run, driven whenever one is ready (EXEC-CONC-1a).
    pub(crate) children: std::collections::VecDeque<DispatchContinuation>,
    /// The owner kernel that runs this dispatch when it is not the kernel a host resumes it on (EXEC-CONC-10): a
    /// session's dispatch started on the program's kernel runs on that session's scheduler.
    pub(crate) owner: Option<Arc<crate::kernel::RuntimeKernel>>,
    /// The socket call this dispatch is parked on: the connection actor's raw asks are this dispatch's (EXEC-HTTP-7).
    #[cfg(feature = "wire-drivers")]
    pub(crate) socket: Option<Box<crate::kernel::SocketLeg>>,
}

impl DispatchContinuation {
    pub fn dispatch_id(&self) -> u64 { self.run.dispatch_id() }

    /// The store call this dispatch is parked on with no host ask open: its driver's run has ended and the reply is
    /// owed by that driver's deferred work, or by the read it follows.
    pub(crate) fn parked_on_call(&self) -> Option<&crate::kernel::store_park::StoreCall> {
        if self.store.is_none() {
            return self.children.front().and_then(Self::parked_on_call);
        }
        let leg = self.store.as_ref()?;
        match &leg.driver {
            None => Some(&leg.call),
            Some(driver) => driver.parked_on_call(),
        }
    }

    /// The reply slot of the call to another owner this dispatch's unit sent and is parked on (P5-4).
    pub(crate) fn parked_on_owner_call(&self) -> Option<&Arc<crate::kernel::owners::CalledSlot>> {
        self.run.parked_owner_call()
    }

    /// Every store call this dispatch's legs and children have open, each with whether its driver runs here, nested in
    /// this dispatch, rather than on its frame's mailbox.
    pub(crate) fn open_store_calls(&self) -> Vec<(crate::kernel::store_park::StoreCall, bool)> {
        let mut calls = Vec::new();
        self.collect_store_calls(&mut calls);
        calls
    }

    fn collect_store_calls(&self, calls: &mut Vec<(crate::kernel::store_park::StoreCall, bool)>) {
        if let Some(leg) = &self.store {
            calls.push((leg.call.clone(), leg.driver.is_some()));
            if let Some(driver) = &leg.driver {
                driver.collect_store_calls(calls);
            }
        }
        for child in &self.children {
            child.collect_store_calls(calls);
        }
    }

    /// Whether driving this dispatch now goes on: it is not parked on a store call, or the call's reply has come.
    pub(crate) fn reply_ready(&self) -> bool {
        self.parked_on_call().is_none_or(crate::kernel::store_park::StoreCall::ready)
    }

    /// Mark this thread as answering the parked dispatch's ask in place: a turnless dispatch it starts re-enters the lane.
    pub(crate) fn answering_lane(&self) -> Option<crate::kernel::lane::AnsweringScope> {
        self.lane.as_ref().and_then(|hold| hold.answering())
    }

    /// The lane turn this parked dispatch holds (EXEC-CONC-0): the token a call made on its behalf carries.
    pub fn turn(&self) -> Option<crate::kernel::LaneTurn> {
        self.lane.as_ref().map(|hold| hold.turn())
    }
}

/// A parked row ask and the driver dispatch that answers it; the driver's own host asks are this dispatch's.
pub(crate) struct StoreLeg {
    pub(crate) ask: StoreAsk,
    /// The driver's dispatch run here; `None` once it has ended and the ask is parked on its call, for a follower, and
    /// for a driver whose pass runs on its frame's worker.
    pub(crate) driver: Option<DispatchContinuation>,
    /// The call the driver's reply answers (EXEC-STORE-4); a follower's is the read it shares (EXEC-STORE-7).
    pub(crate) call: crate::kernel::store_park::StoreCall,
    /// A boot seed of declared `instances` (its registered key): no step asked it, so its answer is checked,
    /// never journaled.
    pub(crate) seed: Option<String>,
    /// The ask's frame mailbox, held while `driver` runs here instead of on the frame's worker.
    pub(crate) frame: Option<crate::kernel::owners::FrameHold>,
}

/// Accept `replies` into `c`, or into the driver dispatch it is parked on.
pub(crate) fn accept_into(
    c: &mut DispatchContinuation,
    replies: Vec<IoReply>,
    check: &dyn Fn(&IoRequest, IoAnswer) -> IoAnswer,
) -> Result<(), ResumeError> {
    #[cfg(feature = "wire-drivers")]
    if let Some(leg) = c.socket.as_mut() {
        let answered = accept_replies(&c.pending, replies, check)?;
        leg.take_answer(answered.into_iter().next().map(|exchange| exchange.answer));
        c.pending.clear();
        return Ok(());
    }
    if let Some(leg) = c.store.as_mut() {
        if let Some(driver) = leg.driver.as_mut() {
            accept_into(driver, replies, check)?;
        }
    } else if let Some(child) = c.children.front_mut() {
        accept_into(child, replies, check)?;
    } else {
        let answered = accept_replies(&c.pending, replies, check)?;
        c.journal.extend(answered);
    }
    c.pending.clear();
    Ok(())
}

impl std::fmt::Debug for DispatchContinuation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchContinuation")
            .field("pending", &self.pending)
            .field("answered", &self.journal.len())
            .field("store", &self.store.as_ref().map(|leg| &leg.ask))
            .finish()
    }
}

/// A row-set reference resolving through a host-answered store: the whole of what
/// [`RuntimeKernel::resume_resolve_rows`] needs to go on.
pub struct ResolveContinuation {
    pub(crate) reference: RowSetRef,
    /// The session the resolve reads as: its bound identity is the viewer whose `@read` applies.
    pub(crate) session: Option<Arc<str>>,
    pub(crate) journal: Vec<Exchange>,
    pub(crate) pending: Vec<PendingRequest>,
    pub(crate) next_id: u64,
    /// The store ask this resolve is parked on and its driver's dispatch (EXEC-STORE-4).
    pub(crate) store: Option<Box<StoreLeg>>,
    /// The boot seeds still to write before the resolve reads; `None` until taken (the seed barrier).
    pub(crate) seeds: Option<std::collections::VecDeque<(String, StoreAsk)>>,
}

impl std::fmt::Debug for ResolveContinuation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveContinuation")
            .field("entity_type", &self.reference.entity_type)
            .field("pending", &self.pending)
            .field("answered", &self.journal.len())
            .finish()
    }
}

/// Where a resolve stands: the resolved page, or the requests the host answers next.
#[derive(Debug)]
#[expect(clippy::large_enum_variant, reason = "public unboxed layout is the API; pinned by tests/public_layout_contract.rs")]
pub enum ResolveProgress {
    Done(RowPage),
    Await {
        continuation: ResolveContinuation,
        requests: Vec<PendingRequest>,
    },
}
