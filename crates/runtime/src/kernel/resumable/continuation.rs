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
    #[error("the replayed step never asked for {0:?}, answered with its fetch group")]
    Unclaimed(Box<IoRequest>),
}

/// A failure of a resumable dispatch.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error(transparent)]
    Kernel(#[from] KernelError),
    #[error(transparent)]
    Resume(#[from] ResumeError),
    /// A named end of a call (EXEC-CALL-1), passed on as it is.
    #[error("{0}")]
    Down(crate::kernel::call::Down),
}

impl From<crate::kernel::call::Down> for DispatchError {
    fn from(down: crate::kernel::call::Down) -> Self {
        DispatchError::Down(down)
    }
}

impl DispatchError {
    /// The class of failure a failure route's `kind` names for this error.
    pub fn failure_kind(&self) -> orbital_core_base::failure::FailureKind {
        use orbital_core_base::failure::FailureKind;
        match self {
            DispatchError::Kernel(error) => error.failure(),
            DispatchError::Resume(_) => FailureKind::Invalid,
            DispatchError::Down(down) => down.failure(),
        }
    }

    /// The `(code, status)` a host answers this error with.
    pub fn refusal(&self) -> orbital_core_base::failure::Refusal {
        use orbital_core_base::failure::Refusal;
        match self {
            DispatchError::Kernel(error) => error.refusal(),
            DispatchError::Resume(ResumeError::Diverged { .. }) => Refusal::EVENT_PROCESSING_ERROR,
            DispatchError::Resume(_) => Refusal::RESUME_REFUSED,
            DispatchError::Down(down) => down.refusal(),
        }
    }

    /// The error as a kernel error: a named end is told as the text it renders.
    pub fn into_kernel(self) -> KernelError {
        match self {
            DispatchError::Kernel(error) => error,
            DispatchError::Resume(error) => KernelError::Internal(error.to_string()),
            DispatchError::Down(down) => down.into(),
        }
    }
}

/// A dispatch stopped at its I/O: the whole of what [`RuntimeKernel::resume`] needs to go on.
pub struct DispatchContinuation {
    pub(crate) run: DispatchRun,
    pub(crate) journal: Vec<Exchange>,
    pub(crate) pending: Vec<PendingRequest>,
    pub(crate) next_id: u64,
    /// The rows the host has answered for this dispatch, kept across its steps (see [`ReadCache`]).
    pub(crate) reads: Reads,
    /// The store ask this dispatch is parked on and the driver orbital's dispatch answering it (EXEC-STORE-4).
    pub(crate) store: Option<Box<StoreLeg>>,
    /// The asker-turn work this dispatch is running for one of its asks, or was posted to run.
    pub(crate) own: Option<Box<crate::kernel::dispatch_run::OwnLeg>>,
    /// The boot seeds still to write before this dispatch's first step; `None` until taken (the seed barrier).
    pub(crate) seeds: Option<std::collections::VecDeque<(String, StoreAsk)>>,
    /// Whether this dispatch yielded at a unit boundary: its rest is its process's own next message, ahead of the
    /// process's other mail, whatever the process holds.
    pub(crate) running: bool,
    /// Whether this dispatch is parked on host asks: it holds only its own process, whose other messages wait for it.
    pub(crate) asks_open: bool,
    /// The process hold the parked dispatch keeps on an owner pool's mailbox (selective receive); given back when it resumes.
    pub(crate) held: Option<Box<crate::kernel::owners::SessionCallTurn>>,
    /// The hold a host-driven run keeps on its process from its start to its end, or to its being dropped (EXEC-CONC-1).
    pub(crate) host_hold: Option<Box<crate::kernel::owners::SessionCallTurn>>,
    /// The keyed calls this dispatch is parked on: their completions wait for it to end.
    pub(crate) keyed: Option<Box<crate::kernel::keyed_parks::KeyedHold>>,
    /// Program deliveries to distinct keyed rows, each its own run, driven whenever one is ready (EXEC-CONC-1a).
    pub(crate) children: std::collections::VecDeque<DispatchContinuation>,
    /// The socket call this dispatch is parked on: the connection actor's raw asks are this dispatch's (EXEC-HTTP-7).
    #[cfg(feature = "wire-drivers")]
    pub(crate) socket: Option<Box<crate::kernel::SocketLeg>>,
}

impl DispatchContinuation {
    /// The answer a host that holds this dispatch as a raw run sends under: what its own dispatches name to be admitted by
    /// the process the run holds.
    pub fn host_answering(&self) -> Option<crate::kernel::Answering> {
        self.host_hold.as_ref().and_then(|hold| hold.answering_of(self.dispatch_id()))
    }
}

impl DispatchContinuation {
    pub fn dispatch_id(&self) -> u64 { self.run.dispatch_id() }

    fn own_running(&self) -> Option<&DispatchContinuation> {
        match self.own.as_deref().map(|leg| &leg.at) {
            Some(crate::kernel::dispatch_run::OwnAt::Running(run, _)) => Some(run),
            _ => None,
        }
    }

    /// The store call this dispatch is parked on with no host ask open: its driver's run has ended and the reply is
    /// owed by that driver's deferred work, or by the read it follows.
    pub(crate) fn parked_on_call(&self) -> Option<&crate::kernel::store_park::StoreCall> {
        if let Some(run) = self.own_running() {
            return run.parked_on_call();
        }
        if self.store.is_none() {
            return self.children.front().and_then(Self::parked_on_call);
        }
        self.store.as_ref()?.parked_on_call()
    }

    /// The reply slot of the call to another owner this dispatch's unit sent and is parked on (P5-4).
    pub(crate) fn parked_on_owner_call(&self) -> Option<&Arc<crate::kernel::owners::CalledSlot>> {
        if let Some(run) = self.own_running() {
            return run.parked_on_owner_call();
        }
        self.run.parked_owner_call().or_else(|| self.store.as_ref()?.parked_on_owner_call())
    }

    /// Every store call this dispatch's legs and children have open, each with whether its driver runs here, nested in
    /// this dispatch, rather than on its frame's mailbox.
    pub(crate) fn open_store_calls(&self) -> Vec<(crate::kernel::store_park::StoreCall, bool)> {
        let mut calls = Vec::new();
        self.collect_store_calls(&mut calls);
        calls
    }

    fn collect_store_calls(&self, calls: &mut Vec<(crate::kernel::store_park::StoreCall, bool)>) {
        for leg in self.store.as_deref().into_iter().chain(self.store.iter().flat_map(|leg| leg.round.iter().flatten())) {
            calls.push((leg.call.clone(), leg.driver.is_some()));
            if let Some(driver) = &leg.driver {
                driver.collect_store_calls(calls);
            }
        }
        if let Some(run) = self.own_running() {
            run.collect_store_calls(calls);
        }
        for child in &self.children {
            child.collect_store_calls(calls);
        }
    }

    /// Whether driving this dispatch now goes on: it is not parked on a store call, or the call's reply has come.
    pub(crate) fn reply_ready(&self) -> bool {
        self.parked_on_call().is_none_or(crate::kernel::store_park::StoreCall::ready)
    }

    /// Whether this dispatch is parked on host asks and so holds its own process (EXEC-CONC-0): the process's other
    /// messages wait until it resumes; every other process goes on.
    pub fn holds_process(&self) -> bool {
        self.asks_open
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
    /// A boot ensure of a driver's declared indexes and fields (its registered key): no step asked it, so its answer is checked,
    /// never journaled.
    pub(crate) seed: Option<String>,
    /// Set on a leg of a round of several asks (EXEC-QUEUE-8a): the round's later legs, their drivers already sent,
    /// journaled in order after this one.
    pub(crate) round: Option<std::collections::VecDeque<StoreLeg>>,
}

impl StoreLeg {
    /// The store call the leg waits on: its own once its driver's run has ended, else the one that run is parked on.
    fn parked_on_call(&self) -> Option<&crate::kernel::store_park::StoreCall> {
        match &self.driver {
            None => Some(&self.call),
            Some(driver) => driver.parked_on_call(),
        }
    }

    fn parked_on_owner_call(&self) -> Option<&Arc<crate::kernel::owners::CalledSlot>> {
        self.driver.as_ref()?.parked_on_owner_call()
    }
}

impl crate::kernel::owners::ChildWait {
    pub(crate) fn ready(&self) -> bool {
        match self {
            Self::Store(call) => call.ready(),
            Self::Owner(slot) => slot.ready(),
        }
    }

    pub(crate) fn when_ready(&self, wake: Box<dyn FnOnce() + Send>) {
        match self {
            Self::Store(call) => call.when_ready(wake),
            Self::Owner(slot) => slot.when_ready(wake),
        }
    }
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
    if let Some(leg) = c.own.as_mut() {
        use crate::kernel::dispatch_run::OwnAt;
        match &mut leg.at {
            OwnAt::Running(run, _) => accept_into(run, replies, check)?,
            OwnAt::Waiting(_, answer) => {
                *answer = accept_replies(&c.pending, replies, check)?.into_iter().next().and_then(|exchange| match exchange.answer {
                    IoAnswer::Substrate(out) => Some(out),
                    _ => None,
                });
            }
            OwnAt::Start(_) => {}
        }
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
        let mut answered = accept_replies(&c.pending, replies, check)?;
        if answered.len() > 1 {
            for exchange in answered.iter_mut().filter(|e| !matches!(e.request, IoRequest::CallService { key: Some(_), .. })) {
                exchange.ahead = true;
            }
        }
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
    /// What is read instead of the row-set reference.
    pub(crate) instead: Option<Box<ReadInstead>>,
}

/// A read made as a resolve is, that names no row-set reference.
pub(crate) enum ReadInstead {
    /// Every row of one entity, read as `viewer`.
    Service(ServiceRead),
    /// Rows about to leave the kernel, judged for their receiver.
    Judge(Box<dyn Judgement>),
}

/// Rows about to leave the kernel, judged as a step: a membership its `@read` asks for parks it (EXEC-CONC-9a,
/// EXEC-STORE-4). It is always ended once; one dropped before its reads were answered ends refused.
pub(crate) trait Judgement: Send {
    fn pass(&mut self, kernel: &crate::kernel::RuntimeKernel, step: &orbital_core_eval::evaluator::context::BindingContext) -> Result<(), crate::kernel::KernelError>;
    fn end(&mut self, judged: Result<(), crate::kernel::KernelError>);
}

/// The entity a service read lists and the viewer whose `@read` narrows it.
pub(crate) struct ServiceRead {
    pub(crate) entity: String,
    pub(crate) viewer: Option<serde_json::Value>,
}

impl ResolveContinuation {
    /// Whether this is a judgement, which the kernel itself waits for.
    pub(crate) fn judges(&self) -> bool {
        matches!(self.instead.as_deref(), Some(ReadInstead::Judge(_)))
    }

    /// Whether the reply this resolve is parked on has landed (`true` when it is parked on none).
    pub fn reply_ready(&self) -> bool {
        self.awaited_call().is_none_or(|call| call.ready())
    }

    /// Run `wake` once the reply this resolve is parked on has landed, at once when it has or none is awaited: the kernel's wake for a resolve that awaited no host request.
    pub fn when_reply_ready(&self, wake: Box<dyn FnOnce() + Send>) {
        match self.awaited_call() {
            Some(call) => call.when_ready(wake),
            None => wake(),
        }
    }

    /// The call whose reply this resolve waits on; `None` when it awaits none.
    pub(crate) fn awaited_call(&self) -> Option<crate::kernel::owners::ChildWait> {
        use crate::kernel::owners::ChildWait;
        let leg = self.store.as_ref()?;
        leg.parked_on_call()
            .map(|call| ChildWait::Store(call.clone()))
            .or_else(|| leg.parked_on_owner_call().map(|slot| ChildWait::Owner(Arc::clone(slot))))
    }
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


#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::owners::ChildWait;
    use crate::kernel::RuntimeKernel;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Session trait `Page` emits to the program-wide `Counter`, so a viewer's `ASK` calls another owner.
    fn served() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "legs", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Page", "linkedEntity": "Item",
                  "emits": [{ "event": "BUMP", "scope": "external", "payloadSchema": [] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "BUMP", {}]] }] } },
                { "name": "Counter", "linkedEntity": "Item",
                  "listens": [{ "event": "BUMP", "triggers": "BUMP", "source": { "kind": "orbital", "orbital": "Main", "trait": "Page" } }],
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [
                      { "from": "ready", "to": "ready", "event": "BUMP" }] } }
            ],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Counter" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default());
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let sink = crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            native,
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        );
        let sink = Arc::new(sink.on_calling_thread());
        handles.completions.set_sink(sink.clone());
        std::mem::forget(sink);
        std::mem::forget(handles);
        kernel
    }

    fn resolve_on(store: Option<Box<StoreLeg>>) -> ResolveContinuation {
        ResolveContinuation {
            reference: from_json_value(&json!({ "entityType": "Item", "ids": ["i1"], "total": 1, "query": {} })).unwrap(),
            session: None,
            journal: Vec::new(),
            pending: Vec::new(),
            next_id: 0,
            store,
            seeds: None,
            instead: None,
        }
    }

    #[test]
    fn a_resolve_parked_on_a_driver_legs_owner_call_reports_that_call() {
        let kernel = served();
        let (told, parked) = mpsc::channel();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = Arc::clone(&ran);
        kernel.post_host_run(Some("ana"), false, Box::new(move |turn| {
            let _ = told.send(turn.start_dispatch("Page", None, "ASK", Value::Null, None, None));
            done.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        crate::kernel::scheduler::host_wait::drain_here_until(kernel.owner_pool(), || ran.load(std::sync::atomic::Ordering::SeqCst)).unwrap();
        let driver = match parked.recv_timeout(Duration::from_secs(5)).expect("the dispatch was never started") {
            Ok(Progress::Await { continuation, requests }) if requests.is_empty() => continuation,
            other => panic!("not parked on its call: {:?}", other.map(|progress| matches!(progress, Progress::Done(_)))),
        };
        let slot = Arc::clone(driver.parked_on_owner_call().expect("parked on an owner call"));
        assert!(!slot.ready(), "the callee ran before the caller looked");
        let ask = StoreAsk {
            driver: "Rows".into(),
            key: "k1".into(),
            request: IoRequest::ReadRow { entity_type: "Item".into(), id: "i1".into(), collection: "Item".into() },
            ensure: None,
        };
        let call = kernel.store_calls.own(&ask);
        let resolve = resolve_on(Some(Box::new(StoreLeg { ask, driver: Some(driver), call, seed: None, round: None })));
        assert!(matches!(resolve.awaited_call(), Some(ChildWait::Owner(awaited)) if Arc::ptr_eq(&awaited, &slot)));
        assert!(!resolve.reply_ready(), "a host would resume it in a loop");
    }

    #[test]
    fn control_a_resolve_with_no_parked_call_reports_none() {
        let resolve = resolve_on(None);
        assert!(resolve.awaited_call().is_none());
        assert!(resolve.reply_ready());
    }
}
