//! The completion of a keyed `os/` call that outlives its dispatch (EXEC-QUEUE-10). The host answers the ask
//! `ServiceDeferred` at once and, when the operation ends, hands its outcome to an [`OsCompletionSink`].
//! [`KernelCompletionSink`] turns that outcome into the event of the call's declared route and dispatches it.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::kernel::RuntimeKernel;
use crate::kernel::mount_barrier::LineageTicket;
pub use crate::resumable::completion_event;
use crate::effects::executor::SubstrateFailure;
use crate::resumable::{
    drive_blocking, CallRoutes, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest, Progress,
};
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::secret::Secret;
use orbital_core_base::value::Value;
use orbital_core_base::sync::{Condvar, Mutex};
use std::collections::HashMap;
use std::sync::Arc;

/// Receives the outcome of a deferred keyed `os/` call, on the host's watcher thread.
pub trait OsCompletionSink: Send + Sync {
    fn complete(&self, site: &CallSite, key: &str, outcome: Result<Value, OsError>);

    /// A deferred substrate op's completion, its payload already shaped: `Ok` takes `emit.success`, `Err`
    /// `emit.failure`, each with `key` beside it. A sink that dispatches nothing ignores it.
    fn settle(&self, _site: &CallSite, _key: &str, _outcome: Result<Value, Value>) {}

    /// A keyed stream's source ended and the host closed its key, with no event: the ask is over. A sink that keeps no
    /// record of asks ignores it.
    fn ended(&self, _site: &CallSite, _key: &str) {}

    /// One event of a keyed stream: the completion of the call's `onMessage` route, the call staying open.
    /// The sink was installed on a host's completions: a sink that runs a kernel's dispatches may offer to run its
    /// owners' too (EXEC-CONC-10).
    fn attached(self: Arc<Self>) {}

    fn message(&self, site: &CallSite, key: &str, event: Value) {
        let routed = CallSite {
            emit: CallRoutes {
                success: site.emit.on_message.clone(),
                ..CallRoutes::default()
            },
            ..site.clone()
        };
        self.complete(&routed, key, Ok(event));
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompletionTestPhase { BeforeWork, BeforeClaim, Terminal }

/// The sink a program instance delivers to, and the keys whose completion is still wanted.
#[derive(Default)]
pub struct Completions {
    denials: orbital_core_base::os::OsDenials,
    sink: Mutex<Option<Arc<dyn OsCompletionSink>>>,
    #[cfg(test)]
    test_observer: Mutex<Option<Arc<dyn Fn(&str, u64, CompletionTestPhase) + Send + Sync>>>,
    live: Mutex<HashMap<String, u64>>,
    next: std::sync::atomic::AtomicU64,
    /// Claimed completions still being delivered: open until their dispatch (and any call it starts) has run.
    delivering: Mutex<HashMap<String, Vec<u64>>>,
}

impl Completions {
    #[cfg(test)]
    pub(super) fn set_test_observer(&self, observer: Arc<dyn Fn(&str, u64, CompletionTestPhase) + Send + Sync>) {
        *self.test_observer.lock() = Some(observer);
    }

    #[cfg(test)]
    fn observe_test_phase(&self, key: &str, lease: u64, phase: CompletionTestPhase) {
        let observer = self.test_observer.lock().clone();
        if let Some(observer) = observer { observer(key, lease, phase); }
    }

    pub fn set_sink(&self, sink: Arc<dyn OsCompletionSink>) {
        *self.sink.lock() = Some(Arc::clone(&sink));
        sink.attached();
    }

    pub fn sink(&self) -> Option<Arc<dyn OsCompletionSink>> {
        self.sink.lock().clone()
    }

    pub(super) fn begin_lease(&self, key: &str) -> Option<u64> {
        let mut live = self.live.lock();
        if live.contains_key(key) { return None; }
        let lease = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        live.insert(key.to_string(), lease);
        Some(lease)
    }

    #[cfg(test)]
    pub(super) fn begin(&self, key: &str) -> bool { self.begin_lease(key).is_some() }

    #[cfg(test)]
    pub(super) fn is_live(&self, key: &str) -> bool { self.live.lock().contains_key(key) }

    pub(crate) fn is_current(&self, key: &str, lease: u64) -> bool {
        self.live.lock().get(key).is_some_and(|current| *current == lease)
    }

    /// The source of stream `key` ended: close the key and tell the sink, unless `cancel-call` or a new ask took it first.
    pub(crate) fn end_stream(&self, key: &str, lease: u64, site: &CallSite) {
        if self.cancel_current(key, lease) {
            if let Some(sink) = self.sink() {
                sink.ended(site, key);
            }
        }
    }

    pub(crate) fn message(&self, key: &str, lease: u64, site: &CallSite, event: Value) -> bool {
        if !self.is_current(key, lease) { return false; }
        self.delivering.lock().entry(key.to_string()).or_default().push(lease);
        self.deliver_with(key, |sink| sink.message(site, key, event));
        true
    }

    /// Whether a claimed completion is still being delivered.
    pub fn delivering_any(&self) -> bool {
        !self.delivering.lock().is_empty()
    }

    /// The keys of every open call, sorted: completions still wanted (streams, pending deferred answers) and claimed
    /// completions whose delivery has not finished.
    pub fn live_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.live.lock().keys().cloned().collect();
        keys.extend(self.delivering.lock().keys().cloned());
        keys.sort();
        keys.dedup();
        keys
    }

    /// The lease the next call will hold: a call opened from now on holds this lease or a later one.
    pub fn lease_mark(&self) -> u64 {
        self.next.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether a call opened at or after `mark` ([`Self::lease_mark`]) is still open or being delivered.
    pub fn opened_since(&self, mark: u64) -> bool {
        self.live.lock().values().any(|lease| *lease >= mark)
            || self.delivering.lock().values().flatten().any(|lease| *lease >= mark)
    }

    /// The `denied` answers deferred work delivered.
    pub fn denials(&self) -> Vec<(String, u64)> {
        self.denials.entries()
    }

    /// Drop the pending completion of `key`: its outcome is never delivered. `false` when none is pending.
    pub fn cancel(&self, key: &str) -> bool {
        let cancelled = self.live.lock().remove(key).is_some();
        if cancelled {
            tracing::debug!(key, "completion:cancelled");
        }
        cancelled
    }

    pub(super) fn cancel_current(&self, key: &str, lease: u64) -> bool {
        let mut live = self.live.lock();
        if live.get(key) != Some(&lease) { return false; }
        live.remove(key);
        true
    }

    pub(super) fn clear(&self) {
        self.live.lock().clear();
        self.delivering.lock().clear();
    }

    /// Take the right to deliver `key`'s completion: `false` when it was cancelled first. Once claimed, a late
    /// `cancel` finds nothing pending, so the host can reap its child and still deliver the outcome.
    #[cfg(test)]
    pub(super) fn claim(&self, key: &str) -> bool {
        let lease = self.live.lock().get(key).copied();
        lease.is_some_and(|lease| self.claim_current(key, lease))
    }

    pub(super) fn claim_current(&self, key: &str, lease: u64) -> bool {
        let mut live = self.live.lock();
        if live.get(key) != Some(&lease) {
            tracing::debug!(key, lease, current = ?live.get(key), "completion:outcome-discarded");
            return false;
        }
        live.remove(key);
        let mut delivering = self.delivering.lock();
        let leases = delivering.entry(key.to_string()).or_default();
        if !leases.is_empty() {
            tracing::debug!(key, delivering = leases.len(), "completion:key-already-delivering");
        }
        leases.push(lease);
        true
    }

    /// Hand a claimed completion to the sink; the key stays open until the sink's dispatch has run.
    pub(super) fn deliver(&self, key: &str, site: &CallSite, outcome: Result<Value, OsError>) {
        if let Err(error) = &outcome {
            self.denials.note(error);
        }
        self.deliver_with(key, |sink| sink.complete(site, key, outcome));
    }

    fn deliver_with(&self, key: &str, hand: impl FnOnce(&dyn OsCompletionSink)) {
        if let Some(sink) = self.sink() {
            hand(sink.as_ref());
        }
        let mut delivering = self.delivering.lock();
        if let Some(leases) = delivering.get_mut(key) {
            if !leases.is_empty() {
                leases.remove(0);
            }
            if leases.is_empty() {
                delivering.remove(key);
            }
        }
    }

    /// Run `work` on a worker of the host's ([`super::workers::Workers`]) and deliver its outcome to the sink unless `key` is cancelled first. A blocking
    /// read cannot be claimed before it ends, so a cancelled call's bytes were already consumed and are dropped.
    pub(super) fn run_later(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        work: impl FnOnce() -> Result<Value, OsError> + Send + 'static,
    ) -> Result<(), RunLaterError> {
        Self::spawn_later(this, key, site, move |_| work(), |completions, key, site, outcome| {
            completions.deliver(key, site, outcome)
        })
    }

    /// Answer a keyed, `onMessage`-routed substrate op as a stream (EXEC-QUEUE-13): `next` is polled by the host's stream
    /// pump ([`super::stream_pump`]) and each item it yields is the call's `onMessage` event, until the source ends or
    /// `cancel-call` drops the key.
    pub fn open_substrate_stream(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        next: impl FnMut() -> StreamPoll + Send + 'static,
    ) -> IoAnswer {
        let Some(lease) = this.begin_lease(key) else {
            return IoAnswer::Substrate(Err(SubstrateFailure {
                message: format!("key {key} already has a stream open"),
                errors: Vec::new(),
            }));
        };
        super::stream_pump::open(this, key, lease, site, Box::new(next));
        IoAnswer::ServiceDeferred
    }

    /// Answer a keyed substrate op (R-a) by running `work` on a thread of its own and settling its completion through
    /// the sink, `op` and its `args` shaping the success payload as an in-place completion would.
    pub fn defer_substrate(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        op: &str,
        args: &[Value],
        work: impl FnOnce() -> Result<Value, SubstrateFailure> + Send + 'static,
    ) -> IoAnswer {
        let (op, args) = (op.to_string(), args.to_vec());
        let started = Self::spawn_later(
            this,
            key,
            site,
            move |_| {
                work()
                    .and_then(|value| crate::agent_ports::program_answer(&op, &args, value))
                    .map(|value| crate::agent_ports::completion_result(&op, value))
                    .map_err(|failure| crate::agent_ports::failure_payload(&failure))
            },
            |completions, key, site, outcome| {
                completions.deliver_with(key, |sink| sink.settle(site, key, outcome))
            },
        );
        match started {
            Ok(()) => IoAnswer::ServiceDeferred,
            Err(RunLaterError::KeyPending) => IoAnswer::Substrate(Err(SubstrateFailure {
                message: format!("key {key} already has a completion pending"),
                errors: Vec::new(),
            })),
            Err(RunLaterError::Spawn(error)) => IoAnswer::Substrate(Err(SubstrateFailure {
                message: error.to_string(),
                errors: Vec::new(),
            })),
        }
    }

    /// Answer a keyed guest start (R-a) by running `work`, the guest kernel's whole life, on a thread of its own and
    /// settling its completion through the sink: `{ result, text }`, or `{ error, kind }` for a failure.
    pub fn defer_guest(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        work: impl FnOnce() -> Result<Value, SubstrateFailure> + Send + 'static,
    ) -> IoAnswer {
        let started = Self::spawn_later(
            this,
            key,
            site,
            move |_| {
                work()
                    .map(|value| crate::agent_ports::completion_result("program/dispatch", value))
                    .map_err(|failure| crate::agent_ports::guest_failure_payload(&failure))
            },
            |completions, key, site, outcome| {
                completions.deliver_with(key, |sink| sink.settle(site, key, outcome))
            },
        );
        match started {
            Ok(()) => IoAnswer::ServiceDeferred,
            Err(RunLaterError::KeyPending) => IoAnswer::Substrate(Err(crate::agent_ports::guest_failure(
                OsErrorKind::Invalid,
                format!("key {key} already has a completion pending"),
            ))),
            Err(RunLaterError::Spawn(error)) => IoAnswer::Substrate(Err(crate::agent_ports::guest_failure(OsErrorKind::Io, error.to_string()))),
        }
    }

    pub(super) fn spawn_later<T: Send + 'static>(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        work: impl FnOnce(u64) -> T + Send + 'static,
        deliver: fn(&Completions, &str, &CallSite, T),
    ) -> Result<(), RunLaterError> {
        Self::spawn_later_on(this, key, site, |job| super::workers::Workers::shared().submit(job), work, deliver)
    }

    /// [`Self::spawn_later`] with the job handed to `schedule`, which runs it when it should (at once on a worker, or once
    /// a socket is readable).
    pub(super) fn spawn_later_on<T: Send + 'static>(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        schedule: impl FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<()>,
        work: impl FnOnce(u64) -> T + Send + 'static,
        deliver: fn(&Completions, &str, &CallSite, T),
    ) -> Result<(), RunLaterError> {
        let Some(lease) = this.begin_lease(key) else {
            return Err(RunLaterError::KeyPending);
        };
        let (completions, key, site) = (this.clone(), key.to_string(), site.clone());
        let lineage = crate::kernel::mount_barrier::thread_lineage();
        let started = schedule(Box::new({
            let (completions, key) = (completions.clone(), key.clone());
            move || {
                let _lineage = crate::kernel::mount_barrier::enter_lineage(lineage);
                #[cfg(test)]
                completions.observe_test_phase(&key, lease, CompletionTestPhase::BeforeWork);
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(lease))) {
                    Ok(outcome) => {
                        #[cfg(test)]
                        completions.observe_test_phase(&key, lease, CompletionTestPhase::BeforeClaim);
                        if completions.claim_current(&key, lease) {
                            deliver(&completions, &key, &site, outcome);
                        }
                    }
                    Err(panic) => {
                        let why = panic
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| panic.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "a panic".to_string());
                        tracing::error!(key = %key, %why, "a deferred ask crashed; its asker hears a crashed failure");
                        if completions.claim_current(&key, lease) {
                            completions.deliver(&key, &site, Err(OsError::new(OsErrorKind::Crashed, format!("the host's work for this ask crashed: {why}"))));
                        }
                    }
                }
                #[cfg(test)]
                completions.observe_test_phase(&key, lease, CompletionTestPhase::Terminal);
            }
        }));
        started.map_err(|e| {
            completions.cancel_current(&key, lease);
            RunLaterError::Spawn(e)
        })
    }

    /// Claim then deliver in one step, for tests that do not reap a child between them.
    #[cfg(test)]
    pub(super) fn finish(&self, key: &str, site: &CallSite, outcome: Result<Value, OsError>) {
        if self.claim(key) {
            self.deliver(key, site, outcome);
        }
    }
}

/// One poll of a substrate stream's source.
pub enum StreamPoll {
    /// The next item, delivered on the call's `onMessage` route.
    Item(Value),
    /// Nothing yet; the stream polls again shortly.
    Idle,
    /// Nothing until the source's producer calls [`super::stream_pump::wake_streams`].
    Waiting,
    /// The source is gone; the stream closes without an event.
    Ended,
    /// The source cannot go on: the call's `failure` route carries why, and the stream closes.
    Failed(String),
}


/// Why [`Completions::run_later`] did not start.
pub(super) enum RunLaterError {
    KeyPending,
    Spawn(std::io::Error),
}

/// How a [`KernelCompletionSink`] answers the host asks of the completion's own dispatch.
pub type CompletionAnswerer = dyn Fn(&IoRequest) -> IoAnswer + Send + Sync;

/// Told how each completion dispatch ended: the call site, the event and payload dispatched, the client whose request
/// deferred the key (EXEC-QUEUE-10: where the completion's result goes), and its outcomes or error.
pub type CompletionDone =
    dyn Fn(&CallSite, &str, &Value, Option<&str>, Result<DispatchOutcomes, DispatchError>) + Send + Sync;

/// A native host's work in flight per session: a keyed completion or stream of its own still live (EXEC-DIST-9).
pub struct OsSessionPending {
    completions: Arc<Completions>,
    sink: Arc<KernelCompletionSink>,
}

impl OsSessionPending {
    pub fn new(completions: Arc<Completions>, sink: Arc<KernelCompletionSink>) -> Self {
        Self { completions, sink }
    }
}

impl crate::kernel::SessionPending for OsSessionPending {
    fn pending(&self, session: &str) -> bool {
        self.sink.session_pending(session, &self.completions.live_keys())
    }

    fn work_in_flight(&self) -> bool {
        self.completions.delivering_any() || self.sink.finite_pending(&self.completions.live_keys())
    }
}

/// Dispatches a completion into a kernel as the event of the call's route: `emit.success` with the result
/// merged with `key`, `emit.failure` with `{ error, kind, key }`. A call that declared no route for the
/// outcome dispatches nothing. A completion can end before the dispatch that started the call has committed, so
/// the sink remembers which dispatch deferred which key: a host runs every dispatch that may defer a call
/// inside a [`DispatchScope`] ([`Self::begin_dispatch`], or [`Self::drive`]), and a completion for key K waits
/// for the dispatch that deferred K to end; the kernel's dispatch lane then orders it FIFO behind every other
/// dispatch (EXEC-CONC-1).
pub struct KernelCompletionSink {
    /// Weak: the kernel holds this sink (through its completions and session-pending check), so a strong edge back
    /// would keep an ended kernel, and everything it holds, alive for the life of the process.
    kernel: std::sync::Weak<RuntimeKernel>,
    answer: Arc<CompletionAnswerer>,
    done: Arc<CompletionDone>,
    owners: Arc<Mutex<HashMap<String, Arc<Ended>>>>,
    requesters: Requesters,
    /// The requesters of the completions whose dispatch is running: taken from `requesters` in the same lock, so the
    /// session that asked is never quiet between its ask's answer and the asks that answer's dispatch makes (EXEC-DIST-9).
    running: Arc<Mutex<Vec<Arc<Requester>>>>,
    /// Completions held for a `.lolo` kernel to run (`program/open { kernel: "lolo" }`) instead of this sink; `None`
    /// while the sink runs them itself.
    parked: Mutex<Option<Vec<ParkedCompletion>>>,
}

/// One running completion's requester, counted in [`KernelCompletionSink::session_pending`] until it drops.
struct Running {
    running: Arc<Mutex<Vec<Arc<Requester>>>>,
    requester: Arc<Requester>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut running = self.running.lock();
        if let Some(at) = running.iter().position(|held| Arc::ptr_eq(held, &self.requester)) {
            running.swap_remove(at);
        }
    }
}

/// A completion's route event held for a `.lolo` kernel to run: what [`KernelCompletionSink`] would have dispatched,
/// and who asked for it.
#[derive(Debug, Clone)]
pub struct ParkedCompletion {
    pub site: CallSite,
    pub key: String,
    pub event: String,
    pub payload: Value,
    pub failed: bool,
    pub requester: Arc<Requester>,
    /// The asking lineage's ticket, open until the held completion has run (EXEC-SEED-7).
    pub ticket: Option<Arc<LineageTicket>>,
}

/// The session and asker a held completion's runner steps it in.
pub struct ParkedScope {
    _asker: Option<crate::kernel::AskerGuard>,
    _session: Option<crate::kernel::SessionGuard>,
}

/// Who asked for a deferred key: the client and session of the dispatch that deferred it.
#[derive(Debug, Clone, Default)]
pub struct Requester {
    pub client_id: Option<String>,
    /// The frame session of the dispatch that deferred it (EXEC-DIST-9); `None` is the program session.
    pub session: Option<Arc<str>>,
    /// The route mount whose `$MOUNT` work the dispatch is part of (EXEC-SEED-7): its deferred asks hold tickets.
    pub lineage: Option<Arc<crate::kernel::mount_barrier::MountLineage>>,
    /// The client session that asked for the program-session step which made the ask (EXEC-FIELD-3): its completion
    /// reads that viewer as `@user`. `None` outside such a step.
    pub asker: Option<Arc<str>>,
}

/// Each deferred key's requester, whether the key is a stream (kept until a new ask reuses the key), and the lineage
/// ticket a finite key holds until its completion has run.
type Requesters = Arc<Mutex<HashMap<String, (Arc<Requester>, bool, Option<LineageTicket>)>>>;

/// Whether a dispatch has ended, and the keys it deferred.
#[derive(Default)]
struct Ended {
    over: Mutex<bool>,
    ended: Condvar,
    keys: Mutex<Vec<String>>,
}

/// One dispatch in flight: its asks go through [`Self::answer`]; dropping it ends the dispatch for every completion
/// waiting on a key it deferred.
pub struct DispatchScope {
    ended: Arc<Ended>,
    owners: Arc<Mutex<HashMap<String, Arc<Ended>>>>,
    requester: Arc<Requester>,
    requesters: Requesters,
}

impl DispatchScope {
    /// Answer `request` with `inner`. A keyed ask that may defer, or that opens a stream, is registered to this
    /// dispatch before it is answered (the watcher may deliver before the answer returns) and released again if the
    /// host neither deferred it nor opened the stream.
    pub fn answer(&self, inner: &dyn Fn(&IoRequest) -> IoAnswer, request: &IoRequest) -> IoAnswer {
        let (key, stream) = match request {
            IoRequest::Os { op, key: Some(key), .. } if op.defers_completion() || op.is_stream() => (key, op.is_stream()),
            // A keyed substrate ask routed `onMessage` is a stream (EXEC-QUEUE-13): every item runs in the asking session.
            IoRequest::Substrate { key: Some(key), site: Some(site), .. } => (key, site.emit.on_message.is_some()),
            IoRequest::Guest { key: Some(key), site: Some(_), .. } => (key, false),
            IoRequest::GuestOpen { key: Some(key), site: Some(_), .. } => (key, false),
            _ => return inner(request),
        };
        // A store leg's work is awaited by the very dispatch that asked it: its completions wait for this ask to be
        // registered and for the asking step's pass to commit (its TLS state then holds what the ask used), not for that
        // dispatch to end.
        let store_leg = crate::kernel::mount_barrier::thread_lineage().filter(|lineage| lineage.store_ask().is_some());
        let leg_asking = store_leg.as_ref().map(|_| Arc::new(Ended::default()));
        match &leg_asking {
            Some(asking) => {
                self.owners.lock().insert(key.clone(), asking.clone());
            }
            None => {
                self.owners.lock().insert(key.clone(), self.ended.clone());
                self.ended.keys.lock().push(key.clone());
            }
        }
        let answered = inner(request);
        let open = match &answered {
            IoAnswer::ServiceDeferred => true,
            IoAnswer::Os(Ok(_)) => stream,
            _ => false,
        };
        if open {
            let requester = self.requester_of_ask(key, store_leg);
            let ticket = if stream { None } else { requester.lineage.as_ref().map(|lineage| lineage.ticket()) };
            if self.requesters.lock().insert(key.clone(), (requester, stream, ticket)).is_some() {
                tracing::debug!(key = %key, "completion:key-rebooked-while-open");
            }
        } else if leg_asking.is_some() {
            self.owners.lock().remove(key);
        } else {
            self.release(key);
        }
        if let Some(asking) = leg_asking {
            crate::kernel::mount_barrier::hold_until_pass_commits(Box::new(move || {
                *asking.over.lock() = true;
                asking.ended.notify_all();
            }));
        }
        answered
    }

    /// Who asked for `key`: the dispatch's client, in the session of the step that made the ask, which the kernel wrote
    /// into the key ([`crate::resumable::host_call_key`]); a key the kernel did not scope keeps the dispatch's session.
    fn requester_of_ask(&self, key: &str, store_leg: Option<Arc<crate::kernel::mount_barrier::MountLineage>>) -> Arc<Requester> {
        let session = match crate::resumable::call_key_session(key) {
            Some(stepped) => stepped.map(Arc::<str>::from),
            None => self.requester.session.clone(),
        };
        // A store driver's work steps with no viewer (EXEC-STORE-4), and so do its completions.
        let asker = match (&store_leg, &session) {
            (None, None) => self.requester.session.clone().or_else(|| self.requester.asker.clone()),
            _ => None,
        };
        tracing::debug!(key, session = ?session, asker = ?asker, store_leg = store_leg.is_some(), dispatch_session = ?self.requester.session, dispatch_asker = ?self.requester.asker, "completion:requester");
        let lineage = store_leg.or_else(|| self.requester.lineage.clone());
        // The session is the tab's client id (EXEC-DIST-9): a dispatch no tab sent answers the viewer its step asked for.
        let client_id = self.requester.client_id.clone().or_else(|| session.as_deref().map(str::to_string));
        let same = client_id == self.requester.client_id && session == self.requester.session && asker == self.requester.asker && lineage.as_ref().map(Arc::as_ptr) == self.requester.lineage.as_ref().map(Arc::as_ptr);
        if same {
            return self.requester.clone();
        }
        Arc::new(Requester { client_id, session, lineage, asker })
    }

    fn release(&self, key: &str) {
        let mut owners = self.owners.lock();
        if owners.get(key).is_some_and(|owner| Arc::ptr_eq(owner, &self.ended)) {
            owners.remove(key);
        }
    }
}

impl Drop for DispatchScope {
    fn drop(&mut self) {
        crate::kernel::mount_barrier::release_held();
        let keys = std::mem::take(&mut *self.ended.keys.lock());
        for key in &keys {
            self.release(key);
        }
        *self.ended.over.lock() = true;
        self.ended.ended.notify_all();
    }
}

impl KernelCompletionSink {
    pub fn new(
        kernel: Arc<RuntimeKernel>,
        answer: Arc<CompletionAnswerer>,
        done: Arc<CompletionDone>,
    ) -> Self {
        Self {
            kernel: Arc::downgrade(&kernel),
            answer,
            done,
            owners: Arc::default(),
            requesters: Arc::default(),
            running: Arc::default(),
            parked: Mutex::new(None),
        }
    }

    /// Hold every completion from now on for a `.lolo` kernel to run ([`Self::take_parked`]) instead of running it.
    pub fn park_completions(&self) {
        let mut parked = self.parked.lock();
        if parked.is_none() {
            *parked = Some(Vec::new());
        }
    }

    /// The completions held since the last take, in arrival order.
    pub fn take_parked(&self) -> Vec<ParkedCompletion> {
        self.parked.lock().as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// How many held completions `lineage`'s work asked for.
    pub fn parked_in(&self, lineage: &Arc<crate::kernel::mount_barrier::MountLineage>) -> usize {
        self.parked.lock().as_ref().map_or(0, |parked| parked.iter().filter(|p| in_lineage(p, lineage)).count())
    }

    /// The held completions `lineage`'s work asked for, in arrival order; the rest stay held.
    pub fn take_parked_in(&self, lineage: &Arc<crate::kernel::mount_barrier::MountLineage>) -> Vec<ParkedCompletion> {
        let mut held = self.parked.lock();
        let Some(parked) = held.as_mut() else { return Vec::new() };
        let (taken, kept): (Vec<_>, Vec<_>) = std::mem::take(parked).into_iter().partition(|p| in_lineage(p, lineage));
        *parked = kept;
        taken
    }

    /// The session and asker a held completion runs in (EXEC-QUEUE-10, EXEC-FIELD-3), held while its runner steps it.
    pub fn enter_parked(&self, parked: &ParkedCompletion) -> Option<ParkedScope> {
        let kernel = self.kernel.upgrade()?;
        let session = parked.requester.session.as_ref().map(|session| kernel.enter_session(session));
        let asker = parked.requester.asker.is_some().then(|| kernel.enter_asker(parked.requester.asker.clone()));
        Some(ParkedScope { _asker: asker, _session: session })
    }

    /// A held completion's run, made by its runner: told as a completion this sink dispatched is told.
    pub fn finish_parked(&self, parked: &ParkedCompletion, result: Result<DispatchOutcomes, DispatchError>) {
        (self.done)(&parked.site, &parked.event, &parked.payload, parked.requester.client_id.as_deref(), result);
    }

    /// Start tracking one dispatch with no client. Hold the scope until the dispatch has committed.
    pub fn begin_dispatch(&self) -> DispatchScope {
        self.begin_dispatch_for(None)
    }

    /// Start tracking one dispatch serving `client_id`; the session this thread entered is its requester's.
    pub fn begin_dispatch_for(&self, client_id: Option<&str>) -> DispatchScope {
        let kernel = self.kernel.upgrade();
        self.scope(Arc::new(Requester {
            client_id: client_id.map(str::to_string),
            session: kernel.as_ref().and_then(|kernel| kernel.thread_session()),
            lineage: crate::kernel::mount_barrier::thread_lineage(),
            asker: None,
        }))
    }

    fn scope(&self, requester: Arc<Requester>) -> DispatchScope {
        DispatchScope {
            ended: Arc::default(),
            owners: self.owners.clone(),
            requester,
            requesters: self.requesters.clone(),
        }
    }

    /// Whether a deferred key of `session` is still wanted: a pending ask, an open stream or subscription. `live` is
    /// the keys of every open call ([`Completions::live_keys`]).
    /// Whether a finite ask (not a stream) of any requester is still open among `live`, or a completion is parked for
    /// a runner.
    pub fn finite_pending(&self, live: &[String]) -> bool {
        self.parked.lock().as_ref().is_some_and(|parked| !parked.is_empty())
            || self.requesters.lock().iter().any(|(key, (_, stream, _))| !*stream && live.contains(key))
    }

    pub fn session_pending(&self, session: &str, live: &[String]) -> bool {
        let asked = self
            .requesters
            .lock()
            .iter()
            .any(|(key, (requester, _, _))| holds_session(requester, session) && live.contains(key));
        if asked {
            return true;
        }
        let running = self.running.lock().iter().any(|requester| holds_session(requester, session));
        running || self.parked.lock().as_ref().is_some_and(|parked| parked.iter().any(|held| holds_session(&held.requester, session)))
    }

    /// The requester of `key`: taken for a finite ask, with its lineage ticket, kept for a stream's later items. It counts
    /// as running until the returned hold drops.
    fn requester_of(&self, key: &str) -> (Arc<Requester>, Option<LineageTicket>, Running) {
        let mut requesters = self.requesters.lock();
        let (requester, ticket) = match requesters.get(key) {
            Some((requester, true, _)) => (requester.clone(), None),
            Some(_) => requesters.remove(key).map(|(requester, _, ticket)| (requester, ticket)).unwrap_or_default(),
            None => {
                tracing::debug!(key, "completion:no-requester");
                (Arc::default(), None)
            }
        };
        self.running.lock().push(requester.clone());
        let running = Running { running: self.running.clone(), requester: requester.clone() };
        (requester, ticket, running)
    }

    /// Run `progress` to its end, answering its asks with the sink's answerer, as one tracked dispatch.
    pub fn drive(
        &self,
        progress: Progress<DispatchOutcomes>,
    ) -> Result<DispatchOutcomes, DispatchError> {
        let kernel = self.kernel.upgrade().ok_or_else(|| {
            DispatchError::Kernel(crate::kernel::KernelError::Internal("the kernel this sink served has ended".to_string()))
        })?;
        let scope = self.begin_dispatch();
        let answer = |request: &IoRequest| scope.answer(&*self.answer, request);
        drive_blocking(&kernel, progress, &answer)
    }

    /// Wait for the dispatch that deferred `key` to end, when one is still running.
    fn wait_for_owner(&self, kernel: &RuntimeKernel, key: &str) {
        kernel.wait_for_parked_key(key);
        let owner = self.owners.lock().get(key).cloned();
        if let Some(owner) = owner {
            let mut over = owner.over.lock();
            while !*over {
                owner.ended.wait(&mut over);
            }
        }
        let store_leg = self.requesters.lock().get(key).and_then(|(requester, _, _)| {
            requester.lineage.clone().filter(|lineage| lineage.store_ask().is_some())
        });
        if let Some(lineage) = store_leg {
            self.owners.lock().remove(key);
            // In its ask's lineage: a nested asker waiting on this reply lent its lane to that work.
            let _leg = crate::kernel::mount_barrier::enter_lineage(Some(lineage));
            kernel.wait_for_lane_turn();
        }
    }
}

impl crate::kernel::owners::OwnerRunner for KernelCompletionSink {
    /// A message an owner was sent runs as the program session's own work: its keyed asks are booked as a completion's
    /// are, and what it did is reported as a completion's is.
    fn run_owned(&self, kernel: &RuntimeKernel, first: (&str, &str, &str), progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>) {
        let scope = self.scope(Arc::new(Requester::default()));
        let answer = |request: &IoRequest| scope.answer(&*self.answer, request);
        let result = crate::resumable::drive_concurrent(kernel, progress, &answer);
        let (trait_name, row, event) = first;
        let site = CallSite {
            orbital: None,
            trait_name: trait_name.to_string(),
            follow_on: true,
            entity_id: if row.is_empty() { crate::process_result::RUNTIME_SINGLETON.to_string() } else { row.to_string() },
            emit: crate::resumable::CallRoutes::default(),
        };
        (self.done)(&site, event, &Value::Null, None, result);
    }
}

impl KernelCompletionSink {
    /// The kernel that owns `site`'s row (EXEC-CONC-10): a scheduler for a program-wide row, else the program's.
    fn owner_kernel(&self, site: &CallSite, key: &str) -> Option<Arc<RuntimeKernel>> {
        let kernel = self.kernel.upgrade()?;
        let owner = kernel.owner_of_site(&site.trait_name, &site.entity_id);
        if !Arc::ptr_eq(&owner, &kernel) {
            return Some(owner);
        }
        // An ask a viewer's dispatch made completes on that viewer's scheduler, as the rest of its work runs there.
        let viewer = self.requesters.lock().get(key).and_then(|(requester, _, _)| requester.session.clone().or_else(|| requester.asker.clone()));
        Some(viewer.and_then(|viewer| kernel.viewer_owner(&viewer)).unwrap_or(kernel))
    }
}

impl OsCompletionSink for KernelCompletionSink {
    fn attached(self: Arc<Self>) {
        if let Some(kernel) = self.kernel.upgrade() {
            let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = self;
            kernel.serve_owners(Arc::downgrade(&runner));
        }
    }

    fn complete(&self, site: &CallSite, key: &str, outcome: Result<Value, OsError>) {

        // The deferring dispatch parks a TLS operation only after the host deferred its raw ask, and a read whose bytes
        // were already waiting completes at once: the park is read once that dispatch has ended.
        if let Some(kernel) = self.kernel.upgrade() {
            self.wait_for_owner(&kernel, key);
        }
        let outcome = self.finish_tls(key, outcome);
        let Some(kernel) = self.owner_kernel(site, key) else { return };
        match kernel.completion_route(site, key, outcome) {
            Some((event, payload, failed)) => self.dispatch_completion(site, key, event, payload, failed),
            None => self.end_unrouted(&kernel, site, key),
        }
    }

    fn settle(&self, site: &CallSite, key: &str, outcome: Result<Value, Value>) {
        let failed = outcome.is_err();
        match crate::resumable::substrate_completion_event(site, key, outcome) {
            Some((event, payload)) => self.dispatch_completion(site, key, event, payload, failed),
            None => {
                if let Some(kernel) = self.owner_kernel(site, key) {
                    self.wait_for_owner(&kernel, key);
                    self.end_unrouted(&kernel, site, key);
                }
            }
        }
    }

    fn ended(&self, site: &CallSite, key: &str) {
        let Some(kernel) = self.owner_kernel(site, key) else { return };
        self.wait_for_owner(&kernel, key);
        self.end_unrouted(&kernel, site, key);
    }
}

impl KernelCompletionSink {
    /// A keyed call that ended with no route event to carry it (a stream's end, an outcome its call declared no route
    /// for): its ask ends all the same, so the row it held can go (EXEC-QUEUE-10, EXEC-STORE-4).
    fn end_unrouted(&self, kernel: &RuntimeKernel, site: &CallSite, key: &str) {
        let requester = self.requesters.lock().remove(key).map(|(requester, _, _)| requester).unwrap_or_default();
        let requester = program_wide_requester(kernel, site, requester);
        let _session = requester.session.as_ref().map(|session| kernel.enter_session(session));
        if let Err(error) = kernel.end_keyed_ask(&site.trait_name, &site.entity_id, key) {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, key, error = %error, "a keyed call that ended with no route could not settle its row");
        }
    }
}

/// Whether an open ask of `requester` keeps `session` alive: one made in that session, or one a program-session step made
/// for that session's viewer (EXEC-FIELD-3), whose completion reads that session's identity as `@user`.
fn in_lineage(parked: &ParkedCompletion, lineage: &Arc<crate::kernel::mount_barrier::MountLineage>) -> bool {
    parked.requester.lineage.as_ref().is_some_and(|own| Arc::ptr_eq(own, lineage))
}

fn holds_session(requester: &Requester, session: &str) -> bool {
    requester.session.as_deref() == Some(session) || requester.asker.as_deref() == Some(session)
}

/// A completion routed to a trait mounted only on a `boot` endpoint runs in the program session, its one instance's
/// session, whatever session asked; the asking client still receives its result (EXEC-DIST-9).
fn program_wide_requester(kernel: &RuntimeKernel, site: &CallSite, requester: Arc<Requester>) -> Arc<Requester> {
    if requester.session.is_none() || !kernel.program_wide(&site.trait_name) {
        return requester;
    }
    Arc::new(Requester { client_id: requester.client_id.clone(), session: None, lineage: requester.lineage.clone(), asker: requester.asker.clone().or_else(|| requester.session.clone()) })
}

impl KernelCompletionSink {
    /// A deferred raw ask the kernel parked a TLS operation on (EXEC-HTTP-7) ends in the kernel: it decrypts or
    /// encrypts the host's raw outcome and answers the next raw ask through the sink's answerer until the program's
    /// outcome is known. Any other key's outcome is returned as it stands.
    #[cfg(feature = "wire-drivers")]
    fn finish_tls(&self, key: &str, outcome: Result<Value, OsError>) -> Result<Value, OsError> {
        use crate::kernel::TlsCompletion;
        let Some(kernel) = self.kernel.upgrade() else { return outcome };
        let mut raw = outcome;
        let mut parked = false;
        loop {
            match kernel.tls_complete(key, raw.clone()) {
                None if !parked => return raw,
                None => return Err(OsError::new(orbital_core_base::os::OsErrorKind::Tls, "the TLS operation vanished")),
                Some(TlsCompletion::Done(done)) => return done,
                Some(TlsCompletion::Ask { op, args }) => {
                    parked = true;
                    raw = match (self.answer)(&IoRequest::Os { op, args, key: None, site: None, principal: None, orbital: None }) {
                        IoAnswer::Os(answer) => answer.map(Secret::into_inner),
                        other => Err(OsError::new(orbital_core_base::os::OsErrorKind::Io, format!("unexpected host answer {other:?}"))),
                    };
                }
            }
        }
    }

    #[cfg(not(feature = "wire-drivers"))]
    fn finish_tls(&self, _key: &str, outcome: Result<Value, OsError>) -> Result<Value, OsError> {
        outcome
    }

    /// EXEC-QUEUE-10: the completion runs in the session that asked, so `@user` is that session's identity, and a key
    /// it defers again keeps that requester. The route itself runs through [`RuntimeKernel::dispatch_route`].
    fn dispatch_completion(&self, site: &CallSite, key: &str, event: String, payload: Value, failed: bool) {
        // A completion that outlives its kernel has nothing to dispatch into.
        let Some(kernel) = self.owner_kernel(site, key) else { return };
        self.wait_for_owner(&kernel, key);
        let (requester, ticket, _running) = self.requester_of(key);
        let requester = program_wide_requester(&kernel, site, requester);
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %site.trait_name, key, session = ?requester.session, asker = ?requester.asker, "completion requester");
        // A store leg's work is awaited in place by the dispatch that asked it, so it is never held for a runner.
        let store_leg_work = requester.lineage.as_ref().is_some_and(|lineage| lineage.store_ask().is_some());
        let ticket = {
            let mut held = self.parked.lock();
            match (store_leg_work, held.as_mut()) {
                (false, Some(parked)) => {
                    tracing::debug!(key, trait_name = %site.trait_name, event = %event, "completion:parked");
                    let lineage = requester.lineage.clone();
                    parked.push(ParkedCompletion { site: site.clone(), key: key.to_string(), event, payload, failed, requester, ticket: ticket.map(Arc::new) });
                    drop(held);
                    if let Some(lineage) = lineage {
                        lineage.notify();
                    }
                    return;
                }
                _ => ticket,
            }
        };
        let _ticket = ticket;
        // A completion no viewer and no awaiting dispatch asked for is detached: its cascade is nobody's answer.
        let _detached = (requester.session.is_none() && requester.asker.is_none() && requester.lineage.is_none())
            .then(crate::kernel::owners::DetachedScope::enter);
        let _lineage = crate::kernel::mount_barrier::enter_lineage(requester.lineage.clone());
        let _session = requester.session.as_ref().map(|session| kernel.enter_session(session));
        // A completion stepping in the program session for a viewer's ask reads that viewer as who asked (EXEC-FIELD-3).
        let _asker = requester.asker.is_some().then(|| kernel.enter_asker(requester.asker.clone()));
        let scope = self.scope(requester.clone());
        let answer = |request: &IoRequest| scope.answer(&*self.answer, request);
        let delivered = kernel.dispatch_route(site, key, event, payload, failed, &answer);
        (self.done)(site, &delivered.event, &delivered.payload, requester.client_id.as_deref(), delivered.result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn served_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>) {
        use crate::entity_source::{EntitySource, InMemoryEntityCache};
        let schema = from_json_value(&serde_json::json!({ "name": "legs", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "RowsHttp", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsHttp" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = Arc::new(RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store.clone(), Default::default()));
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
            Arc::new(|_: Option<&CallSite>, _: Value| {}),
        ));
        let sink = Arc::new(KernelCompletionSink::new(
            kernel.clone(),
            Arc::new(move |request: &IoRequest| native.answer(request)),
            Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        std::mem::forget(handles);
        (sink, kernel)
    }

    fn rows_site() -> CallSite {
        CallSite {
            orbital: None,
            trait_name: "RowsHttp".to_string(),
            follow_on: false,
            entity_id: "store-9".to_string(),
            emit: CallRoutes::default(),
        }
    }

    fn recv_ask(key: &str) -> IoRequest {
        IoRequest::Os { op: orbital_core_base::os::OsOp::Recv, args: vec![Value::Number(3.0), Value::Number(16.0)], key: Some(key.to_string()), site: None, principal: None, orbital: None }
    }

    fn asked(sink: &KernelCompletionSink, key: &str) -> bool {
        sink.owners.lock().get(key).is_none_or(|owner| *owner.over.lock())
    }

    #[test]
    fn a_store_legs_ask_counts_as_asked_only_once_the_asking_pass_commits() {
        let (sink, _kernel) = served_sink();
        let lineage = crate::kernel::mount_barrier::MountLineage::for_store_ask("store-9");
        let _leg = crate::kernel::mount_barrier::enter_lineage(Some(lineage));
        let scope = sink.scope(Arc::new(Requester::default()));
        let answer = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask("k"));
        assert!(matches!(answer, IoAnswer::ServiceDeferred));
        assert!(!asked(&sink, "k"));
        crate::kernel::mount_barrier::release_held();
        assert!(asked(&sink, "k"));
    }

    #[test]
    fn control_an_ask_outside_a_store_leg_is_released_with_its_dispatch_not_its_pass() {
        let (sink, _kernel) = served_sink();
        let scope = sink.scope(Arc::new(Requester::default()));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask("k"));
        crate::kernel::mount_barrier::release_held();
        assert!(!asked(&sink, "k"));
        drop(scope);
        assert!(asked(&sink, "k"));
    }

    #[test]
    fn control_a_completion_with_no_store_leg_runs_on_its_sites_owner() {
        let (sink, kernel) = served_sink();
        sink.requesters.lock().insert("k".to_string(), (Arc::new(Requester::default()), false, None));
        let ran_on = sink.owner_kernel(&rows_site(), "k").unwrap();
        assert!(Arc::ptr_eq(&ran_on, &kernel));
    }

    #[test]
    fn an_open_deferred_call_is_work_in_flight() {
        let (sink, _kernel) = served_sink();
        sink.requesters.lock().insert("k".to_string(), (Arc::new(Requester::default()), false, None));
        assert!(sink.finite_pending(&["k".to_string()]));
        assert!(!sink.finite_pending(&[]), "control: a key no longer live is not in flight");
    }

    #[test]
    fn control_an_open_stream_is_not_work_in_flight() {
        let (sink, _kernel) = served_sink();
        sink.requesters.lock().insert("s".to_string(), (Arc::new(Requester::default()), true, None));
        assert!(!sink.finite_pending(&["s".to_string()]));
    }
    use orbital_core_base::json_value::from_json_value;
    use crate::resumable::CallRoutes;
    use orbital_core_base::value::ValueMap;
    use orbital_core_base::os::OsErrorKind;

    fn site(success: Option<&str>, failure: Option<&str>) -> CallSite {
        CallSite {
            orbital: None,
            trait_name: "Sup".to_string(),
            follow_on: false,
            entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(),
            emit: CallRoutes {
                success: success.map(str::to_string),
                failure: failure.map(str::to_string),
                ..CallRoutes::default()
            },
        }
    }

    fn exited(code: f64) -> Value {
        Value::object(ValueMap::from_iter([("code".into(), Value::Number(code))]))
    }

    fn scope_of(session: Option<&str>, asker: Option<&str>) -> DispatchScope {
        DispatchScope {
            ended: Arc::default(),
            owners: Arc::default(),
            requester: Arc::new(Requester { client_id: Some("c".to_string()), session: session.map(Arc::from), lineage: None, asker: asker.map(Arc::from) }),
            requesters: Default::default(),
        }
    }

    // EXEC-FIELD-3: a completion stepping in the program session for a viewer's ask reads that viewer; an ask it makes
    // in turn (the next read of a stream) keeps that viewer as who asked, so @user never falls to the anonymous viewer.
    #[test]
    fn an_ask_a_program_session_completion_makes_for_a_viewer_keeps_that_viewer_as_who_asked() {
        let key = crate::resumable::host_call_key(None, "T", "row", "k");
        let next = scope_of(None, Some("viewer-1")).requester_of_ask(&key, None);
        assert_eq!(next.session, None);
        assert_eq!(next.asker.as_deref(), Some("viewer-1"));
    }

    #[test]
    fn control_a_program_session_ask_no_viewer_asked_for_has_no_asker() {
        let key = crate::resumable::host_call_key(None, "T", "row", "k");
        assert_eq!(scope_of(None, None).requester_of_ask(&key, None).asker, None);
    }

    #[test]
    fn control_a_program_session_ask_made_in_a_viewer_dispatch_reads_that_viewer() {
        let key = crate::resumable::host_call_key(None, "T", "row", "k");
        assert_eq!(scope_of(Some("viewer-2"), None).requester_of_ask(&key, None).asker.as_deref(), Some("viewer-2"));
    }

    #[test]
    fn control_a_viewer_session_ask_runs_in_that_session_with_no_asker() {
        let key = crate::resumable::host_call_key(Some("viewer-3"), "T", "row", "k");
        let next = scope_of(Some("viewer-3"), None).requester_of_ask(&key, None);
        assert_eq!(next.session.as_deref(), Some("viewer-3"));
        assert_eq!(next.asker, None);
    }

    // G-CROSS-922: a store driver steps with no viewer (EXEC-STORE-4). Were its completions to step for the viewer whose
    // request asked, a stale @user would be re-read through the very read the driver is answering, and wait on itself.
    #[test]
    fn a_store_legs_ask_made_in_a_viewer_dispatch_has_no_asker() {
        let key = crate::resumable::host_call_key(None, "RowsHttp", "store-9", "send");
        let leg = crate::kernel::mount_barrier::MountLineage::for_store_ask("store-9");
        let next = scope_of(Some("viewer-4"), None).requester_of_ask(&key, Some(leg));
        assert_eq!(next.session, None);
        assert_eq!(next.asker, None);
        assert!(next.lineage.as_ref().is_some_and(|lineage| lineage.store_ask() == Some("store-9")));
    }

    #[test]
    fn edge_a_store_legs_ask_made_by_a_completion_stepping_for_a_viewer_has_no_asker() {
        let key = crate::resumable::host_call_key(None, "RowsHttp", "store-9", "read");
        let leg = crate::kernel::mount_barrier::MountLineage::for_store_ask("store-9");
        let mut scope = scope_of(None, Some("viewer-5"));
        scope.requester = Arc::new(Requester { lineage: Some(leg.clone()), ..(*scope.requester).clone() });
        assert_eq!(scope.requester_of_ask(&key, Some(leg)).asker, None);
    }

    // EXEC-DIST-9: a dispatch no tab sent (a frame read off a shared socket) whose step asked for a viewer names that
    // viewer's tab, so the completion reaches the tab that is waiting on it.
    #[test]
    fn an_ask_scoped_to_a_viewer_in_a_dispatch_no_tab_sent_is_answered_to_that_viewers_tab() {
        let key = crate::resumable::host_call_key(Some("tab-1"), "T", "", "k");
        let mut scope = scope_of(None, None);
        scope.requester = Arc::new(Requester { client_id: None, ..(*scope.requester).clone() });
        let next = scope.requester_of_ask(&key, None);
        assert_eq!(next.client_id.as_deref(), Some("tab-1"));
        assert_eq!(next.session.as_deref(), Some("tab-1"));
    }

    #[test]
    fn control_an_unscoped_ask_in_a_dispatch_no_tab_sent_is_answered_to_no_tab() {
        let key = crate::resumable::host_call_key(None, "T", "", "k");
        let mut scope = scope_of(None, None);
        scope.requester = Arc::new(Requester { client_id: None, ..(*scope.requester).clone() });
        assert_eq!(scope.requester_of_ask(&key, None).client_id, None);
    }

    #[test]
    fn control_a_tabs_own_dispatch_keeps_its_tab() {
        let key = crate::resumable::host_call_key(Some("tab-1"), "T", "", "k");
        assert_eq!(scope_of(Some("tab-1"), None).requester_of_ask(&key, None).client_id.as_deref(), Some("c"));
    }

    fn requester(session: Option<&str>, asker: Option<&str>) -> Requester {
        Requester { client_id: None, session: session.map(Arc::from), lineage: None, asker: asker.map(Arc::from) }
    }

    // A session whose viewer a program-session ask is still running for is not quiet: freeing it would drop the identity
    // the ask's completion reads as @user, and the lesson or path it writes would belong to the anonymous viewer.
    #[test]
    fn an_ask_made_for_a_viewer_in_the_program_session_holds_that_viewers_session() {
        assert!(holds_session(&requester(None, Some("viewer-1")), "viewer-1"));
    }

    #[test]
    fn control_an_ask_made_in_a_session_holds_it_and_an_unrelated_one_does_not() {
        assert!(holds_session(&requester(Some("viewer-1"), None), "viewer-1"));
        assert!(!holds_session(&requester(Some("viewer-2"), None), "viewer-1"));
        assert!(!holds_session(&requester(None, Some("viewer-2")), "viewer-1"));
        assert!(!holds_session(&requester(None, None), "viewer-1"));
    }

    #[test]
    fn a_result_fires_the_success_route_with_the_result_and_the_key() {
        let (event, payload) =
            completion_event(&site(Some("OK"), Some("BAD")), "k1", Ok(exited(3.0)))
                .expect("routed");
        assert_eq!(event, "OK");
        assert_eq!(payload.get_path("code"), Some(&Value::Number(3.0)));
        assert_eq!(
            payload.get_path("key"),
            Some(&Value::string("k1"))
        );
    }

    #[test]
    fn a_failure_fires_the_failure_route_with_error_kind_and_key() {
        let error = OsError::new(OsErrorKind::Closed, "os/wait: pid 9 was already reaped");
        let (event, payload) =
            completion_event(&site(Some("OK"), Some("BAD")), "k1", Err(error)).expect("routed");
        assert_eq!(event, "BAD");
        assert_eq!(
            payload.get_path("kind"),
            Some(&Value::string("closed"))
        );
        assert_eq!(
            payload.get_path("key"),
            Some(&Value::string("k1"))
        );
        assert!(payload.get_path("error").is_some());
    }

    #[test]
    fn a_denied_deferred_answer_is_recorded_and_any_other_failure_is_not() {
        let completions = Completions::default();
        let sited = site(Some("OK"), Some("BAD"));
        completions.deliver("a", &sited, Err(OsError::new(OsErrorKind::Denied, "os/read: /x is not granted for Read")));
        completions.deliver("b", &sited, Err(OsError::new(OsErrorKind::Denied, "os/read: /x is not granted for Read")));
        completions.deliver("c", &sited, Err(OsError::new(OsErrorKind::Io, "os/read: disk")));
        completions.deliver("d", &sited, Ok(exited(0.0)));
        assert_eq!(completions.denials(), vec![("os/read: /x is not granted for Read".to_string(), 2)]);
    }

    #[test]
    fn an_outcome_with_no_declared_route_fires_nothing() {
        assert!(completion_event(&site(None, Some("BAD")), "k", Ok(exited(0.0))).is_none());
        let error = OsError::new(OsErrorKind::Io, "x");
        assert!(completion_event(&site(Some("OK"), None), "k", Err(error)).is_none());
    }

    #[test]
    fn cancel_call_of_a_deferred_key_reaches_the_pending_completion_and_an_unknown_key_does_not() {
        use crate::secret_source::SecretSource;
        use crate::os_host::{OsGrants, OsHandles, OsHost};
        use crate::resumable::{os_completion_cancelled, PortHost};
        struct NoSecrets;
        impl SecretSource for NoSecrets {
            fn secret(&self, _: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
        }
        let grants = OsGrants::default();
        let handles = OsHandles::default();
        let on_event = |_: Option<&CallSite>, _: Value| {};
        let os = OsHost {
            grants: &grants,
            handles: &handles,
            on_event: &on_event,
            secrets: None,
        };
        let host = PortHost {
            secrets: &NoSecrets,
            on_event: &on_event,
            os: Some(&os),
        };
        assert!(handles.completions.begin("w1"));
        assert!(os_completion_cancelled(&host, "w1"));
        assert!(!handles.completions.is_live("w1"));
        assert!(!os_completion_cancelled(&host, "w1"));
        assert!(!os_completion_cancelled(&host, "never-started"));
    }

    #[test]
    fn a_completion_is_dispatched_to_the_frame_the_call_was_made_on_and_not_to_the_singleton() {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        use orbital_core_base::schema::types::OrbitalSchema;
        let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Host", "linkedEntity": "Job",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
                        "transitions": [{ "from": "idle", "to": "done", "event": "OK" }]
                    } }]
            }]
        })))
        .expect("schema");
        let kernel = Arc::new(RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::default(),
        ));
        kernel.register_schema(schema).expect("register");
        let answer: Arc<CompletionAnswerer> = Arc::new(|request| match request {
            IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
            _ => IoAnswer::Service(Err("no host".to_string())),
        });
        let done: Arc<CompletionDone> =
            Arc::new(|_, _, _, _, result| assert!(result.is_ok(), "{result:?}"));
        let sink = KernelCompletionSink::new(kernel.clone(), answer, done);
        let mut at_row = site(Some("OK"), None);
        at_row.trait_name = "Host".to_string();
        at_row.entity_id = "row-7".to_string();
        sink.complete(&at_row, "k", Ok(exited(0.0)));
        assert_eq!(kernel.snapshot_trait("Host", Some("row-7")).state, "done");
        assert_ne!(
            kernel.snapshot_trait("Host", None).state,
            "done",
            "control: the singleton frame is untouched"
        );
        let mut at_singleton = site(Some("OK"), None);
        at_singleton.trait_name = "Host".to_string();
        sink.complete(&at_singleton, "k2", Ok(exited(0.0)));
        assert_eq!(
            kernel.snapshot_trait("Host", None).state,
            "done",
            "control: an id-less call addresses the singleton"
        );
    }

    /// The kernel is returned so the test holds it: the sink only borrows it weakly.
    fn lone_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<String>) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let kernel = Arc::new(RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::default(),
        ));
        let answer: Arc<CompletionAnswerer> = Arc::new(|_| IoAnswer::Service(Err("no host".to_string())));
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, _, _| {
            let _ = told.lock().send(event.to_string());
        });
        (Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran)
    }

    #[test]
    fn a_key_re_armed_after_cancel_is_freed_by_its_own_completion_and_not_by_the_cancelled_one() {
        let completions = Completions::default();
        let first = completions.begin_lease("shared").expect("first lease");
        assert!(completions.begin_lease("shared").is_none());
        assert!(completions.cancel("shared"));
        let second = completions.begin_lease("shared").expect("re-armed lease");
        assert!(!completions.claim_current("shared", first));
        assert!(completions.is_live("shared"));
        assert!(completions.claim_current("shared", second));
        assert!(!completions.is_live("shared"));
        assert!(completions.begin_lease("shared").is_some());
    }

    /// A sink over a kernel whose `Sup` trait declares `DONE { need : string! }` and `BAD`, reporting each completion's final event.
    fn contract_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<(String, bool)>) {
        let (sink, kernel, ran) = lone_sink();
        drop(ran);
        let schema: orbital_core_base::schema::types::OrbitalSchema = from_json_value(&(serde_json::json!({
            "name": "Contract", "typeContractVersion": 1, "orbitals": [{
                "name": "C",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Sup", "linkedEntity": "Cell",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [
                            { "key": "DONE", "name": "Done", "payloadSchema": [{ "name": "need", "type": "string", "required": true }, { "name": "key", "type": "string" }] },
                            { "key": "BAD", "name": "Bad" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "DONE" },
                            { "from": "idle", "to": "idle", "event": "BAD" }]
                    } }]
            }]
        })))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let answer: Arc<CompletionAnswerer> = Arc::new(|request| match request {
            IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
            _ => IoAnswer::Service(Err("no host".to_string())),
        });
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, _, result| {
            let _ = told.lock().send((event.to_string(), result.is_ok()));
        });
        (Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran)
    }

    #[test]
    fn a_success_payload_that_breaks_its_routes_contract_fires_the_failure_route_and_is_not_dropped() {
        let (sink, _kernel, ran) = contract_sink();
        sink.complete(&site(Some("DONE"), Some("BAD")), "k", Ok(Value::object(ValueMap::default())));
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the ask ended"), ("BAD".to_string(), true));
    }

    #[test]
    fn control_a_success_payload_that_keeps_its_routes_contract_fires_the_success_route() {
        let (sink, _kernel, ran) = contract_sink();
        let payload = Value::object(ValueMap::from_iter([("need".into(), Value::string("x".to_string()))]));
        sink.complete(&site(Some("DONE"), Some("BAD")), "k", Ok(payload));
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the ask ended"), ("DONE".to_string(), true));
    }

    #[test]
    fn edge_a_refused_success_with_no_failure_route_is_reported_refused_not_retried() {
        let (sink, _kernel, ran) = contract_sink();
        sink.complete(&site(Some("DONE"), None), "k", Ok(Value::object(ValueMap::default())));
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).expect("reported"), ("DONE".to_string(), false));
    }

    #[test]
    fn a_completion_after_its_kernel_ended_dispatches_nothing() {
        let (sink, kernel, ran) = lone_sink();
        drop(kernel);
        sink.complete(&site(Some("DONE"), None), "k", Ok(exited(0.0)));
        assert!(ran.try_recv().is_err(), "an ended kernel has nothing to dispatch into");
    }

        type Asked = std::sync::mpsc::Receiver<(String, Option<String>, Option<Value>)>;

    /// A sink whose completion dispatches report the event, the client they were delivered for and the `@user` their session reads.
    fn requester_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, Asked) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let kernel = Arc::new(RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::default(),
        ));
        let answer: Arc<CompletionAnswerer> = Arc::new(|_| IoAnswer::Service(Err("no host".to_string())));
        let (told, asked) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let seen = Arc::downgrade(&kernel);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, client_id, _| {
            let viewer = seen.upgrade().map(|k| k.session_viewer().expect("the session's viewer"));
            let _ = told.lock().send((event.to_string(), client_id.map(str::to_string), viewer));
        });
        (Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, asked)
    }

    fn anonymous() -> Value {
        Value::object(ValueMap::from_iter([
            ("id".into(), Value::String("anonymous".into())),
            ("role".into(), Value::String("anonymous".into())),
            ("roster".into(), Value::Bool(false)),
        ]))
    }

    /// As the kernel binds it: stamped with the program's `roster` fact (G-CROSS-919), false with no `[identity]` entity.
    fn viewer(id: &str) -> Value {
        Value::object(ValueMap::from_iter([
            ("id".into(), Value::String(id.to_string().into())),
            ("roster".into(), Value::Bool(false)),
        ]))
    }

    #[test]
    fn a_completion_runs_in_the_session_and_for_the_client_whose_dispatch_deferred_its_key() {
        let (sink, kernel, asked) = requester_sink();
        let asking = {
            let _session = kernel.enter_session("tab-1");
            kernel.bind_test_identity(viewer("ada"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
            scope
        };
        drop(asking);
        complete_on_a_thread(&sink, "k1", "DONE").join().expect("k1");
        let (event, client, ran_as) = asked.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(event, "DONE");
        assert_eq!(client.as_deref(), Some("tab-1"));
        assert_eq!(ran_as, Some(viewer("ada")), "the deferring session's identity");
        complete_on_a_thread(&sink, "k1", "AGAIN").join().expect("k1 again");
        let (_, client, ran_as) = asked.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!((client, ran_as), (None, Some(anonymous())), "control: a finite key's requester is used once");
    }

    fn boot_only_program() -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&(serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Jobs",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Bg", "linkedEntity": "Job",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [] }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Bg" }] }]
            }]
        })))
        .expect("a program")
    }

    // EXEC-FIELD-3: a completion routed to a program-wide trait steps in the program session, asked by the session that deferred it.
    #[test]
    fn a_completion_routed_to_a_program_wide_trait_reads_the_session_that_asked_as_user() {
        let (sink, kernel, asked) = requester_sink();
        kernel.register_schema(boot_only_program()).expect("registered");
        {
            let _session = kernel.enter_session("tab-1");
            kernel.bind_test_identity(viewer("ada"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        }
        let mut at = site(Some("DONE"), None);
        at.trait_name = "Bg".to_string();
        let completing = sink.clone();
        std::thread::spawn(move || completing.complete(&at, "k1", Ok(exited(0.0)))).join().expect("k1");
        let (event, client, ran_as) = asked.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!((event.as_str(), client.as_deref()), ("DONE", Some("tab-1")));
        assert_eq!(ran_as, Some(viewer("ada")), "the asking session's identity, not the program session's");
    }

    /// `Bg` (on a boot page, or on a route page when `on_boot` is false) creates an `Invite` row, which only a program step may
    /// create (`@create server`), when its key completes as `DONE`.
    fn server_row_program(on_boot: bool) -> orbital_core_base::schema::types::OrbitalSchema {
        let page = if on_boot { serde_json::json!({ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Bg" }] }) } else { serde_json::json!({ "name": "Home", "path": "/", "traits": [{ "ref": "Bg" }] }) };
        from_json_value(&(serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Jobs",
                "entity": { "name": "Invite", "persistence": "runtime",
                    "access_waivers": { "create_server": "written only by the program's own steps" },
                    "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
                "traits": [{ "name": "Bg", "linkedEntity": "Invite",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [["persist", "create", "Invite", { "id": "i1", "name": "Ada" }]] }] } }],
                "pages": [page]
            }]
        })))
        .expect("a program")
    }

    /// A key a signed-in viewer's dispatch deferred completes on `Bg`; answers the failures of the completion's run.
    fn completion_failures(on_boot: bool) -> Vec<String> {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        use crate::entity_source::{EntitySource, InMemoryEntityCache};
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), KernelConfig::default()));
        kernel.register_schema(server_row_program(on_boot)).expect("registered");
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles,
            Arc::new(|_: Option<&CallSite>, _: Value| {}),
        ));
        let answer: Arc<CompletionAnswerer> = Arc::new(move |request: &IoRequest| native.answer(request));
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, _, _, _, result| {
            let failures: Vec<String> = match result {
                Ok(outcomes) => outcomes.iter().flat_map(|(_, r)| r.effect_results.iter().filter(|run| matches!(run.outcome, crate::effects::EffectOutcome::Failed)).map(|run| run.error.clone().unwrap_or_default())).collect(),
                Err(error) => vec![error.to_string()],
            };
            let _ = told.lock().send(failures);
        });
        let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
        {
            let _session = kernel.enter_session("tab-1");
            kernel.bind_test_identity(viewer("ada"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        }
        let mut at = site(Some("DONE"), None);
        at.trait_name = "Bg".to_string();
        let completing = sink.clone();
        std::thread::spawn(move || completing.complete(&at, "k1", Ok(exited(0.0)))).join().expect("k1");
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched")
    }

    // EXEC-FIELD-3: a completion routed to a program-wide trait is the program's own step, like the delivery that asked for it.
    #[test]
    fn a_completion_routed_to_a_boot_trait_is_a_program_step_whoever_asked() {
        assert_eq!(completion_failures(true), Vec::<String>::new());
    }

    #[test]
    fn control_a_completion_routed_to_a_page_trait_stays_the_viewers_step() {
        let failures = completion_failures(false);
        assert!(failures.iter().any(|f| f.contains("denied") || f.contains("Denied")), "a viewer step may not create a server row: {failures:?}");
    }

    /// A page trait `Panel` (routed, one instance per session) sends `GO` to the program-wide `Bg`, which parks on a keyed
    /// gate ask; when the key completes `Bg` emits `UPLOADED`, and `Panel` copies its own `kind` into `seen`, so the
    /// completion's outcome shows which session's `Panel` stepped.
    fn boot_emits_to_a_page_trait() -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&(serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "string", "default": "" }, { "name": "seen", "type": "string", "default": "" }] },
                "traits": [{ "name": "Panel", "linkedEntity": "View",
                    "listens": [{ "event": "UPLOADED", "triggers": "GOT", "source": { "kind": "orbital", "orbital": "Jobs", "trait": "Bg" } }],
                    "emits": [{ "event": "FWD", "scope": "external" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "SET", "effects": [["set", "@entity.kind", "@payload.kind"]] },
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "FWD", {}]] },
                        { "from": "idle", "to": "idle", "event": "GOT", "effects": [["set", "@entity.seen", "@entity.kind"]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Panel" }] }]
            }, {
                "name": "Jobs",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Bg", "linkedEntity": "Job",
                    "listens": [{ "event": "FWD", "triggers": "WORK", "source": { "kind": "orbital", "orbital": "Main", "trait": "Panel" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "WORK", "effects": [["os/wait", 7, { "key": "up-1", "emit": { "success": "DONE" } }]] },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "UPLOADED", {}]] }] },
                    "emits": [{ "event": "UPLOADED", "scope": "external" }] }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Bg" }] }]
            }]
        })))
        .expect("a program")
    }

    /// A kernel serving that program whose sink reports, per completion, the `seen` each `Panel` step wrote.
    fn panel_seen_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<Vec<Value>>) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let config = KernelConfig {
            service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..KernelConfig::default()
        };
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
        kernel.register_schema(boot_emits_to_a_page_trait()).expect("registered");
        let answer: Arc<CompletionAnswerer> = Arc::new(move |request: &IoRequest| match request {
            IoRequest::Os { key: Some(_), .. } => IoAnswer::ServiceDeferred,
            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
        });
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, _, _, _, result| {
            let seen = result
                .map(|outcomes| {
                    outcomes
                        .iter()
                        .filter(|(name, result)| name == "Panel" && result.executed)
                        .filter_map(|(_, result)| result.entity_data.get("seen").cloned())
                        .collect()
                })
                .unwrap_or_default();
            let _ = told.lock().send(seen);
        });
        (Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran)
    }

    /// `kind` set on the viewer's `Panel`, then `GO` sent from `client` (its asks deferred), parking `Bg` on its keyed ask;
    /// the deferred key.
    fn upload_asked_by(sink: &KernelCompletionSink, kernel: &RuntimeKernel, client: Option<&str>) -> String {
        let _session = kernel.enter_session("tab-1");
        kernel.bind_test_identity(viewer("ada"));
        let kind = Value::object(ValueMap::from_iter([("kind".into(), Value::string("image".to_string()))]));
        kernel.dispatch("Panel", None, "SET", kind).expect("the viewer set its kind");
        let keys = Mutex::new(Vec::new());
        let scope = sink.begin_dispatch_for(client);
        let answer = |request: &IoRequest| {
            if let IoRequest::Os { key: Some(key), .. } = request {
                keys.lock().push(key.clone());
            }
            scope.answer(&*sink.answer, request)
        };
        let started = kernel.start_dispatch("Panel", None, "GO", Value::Null, None, None).expect("GO started");
        crate::resumable::drive_blocking(kernel, started, &answer).expect("GO ran to its end");
        let key = keys.lock().first().cloned().expect("Bg deferred its keyed ask");
        key
    }

    fn complete_bg(sink: &Arc<KernelCompletionSink>, key: String) {
        let mut at = site(Some("DONE"), None);
        at.trait_name = "Bg".to_string();
        let completing = sink.clone();
        std::thread::spawn(move || completing.complete(&at, &key, Ok(exited(0.0)))).join().expect("completed");
    }

    // EXEC-DIST-9 (owner ruling 2026-11-25, G-ORBITAL-CORE-240): a program-wide trait's completion that a viewer asked for
    // steps that viewer's instance of a per-session trait it reaches, not the program session's.
    #[test]
    fn a_program_wide_completion_steps_the_askers_instance_of_a_page_trait() {
        let (sink, kernel, ran) = panel_seen_sink();
        let key = upload_asked_by(&sink, &kernel, Some("tab-1"));
        complete_bg(&sink, key);
        let seen = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(seen, vec![Value::string("image".to_string())], "the asker's Panel stepped, reading its own kind");
    }

    #[test]
    fn control_the_program_sessions_page_trait_keeps_its_own_state() {
        let (sink, kernel, ran) = panel_seen_sink();
        let key = upload_asked_by(&sink, &kernel, Some("tab-1"));
        complete_bg(&sink, key);
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        let program_panel = kernel.snapshot_trait("Panel", None);
        let entity = serde_json::to_value(&program_panel.entity).expect("an entity");
        assert_ne!(entity["seen"], serde_json::json!("image"), "the program session's Panel was not the one stepped: {entity}");
    }

    /// A sink whose completions report the event, the client they were delivered for and the session they ran in.
    fn session_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<(String, Option<String>, Option<String>)>) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), KernelConfig::default()));
        let answer: Arc<CompletionAnswerer> = Arc::new(|_| IoAnswer::Service(Err("no host".to_string())));
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let seen = Arc::downgrade(&kernel);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, client_id, _| {
            let session = seen.upgrade().and_then(|k| k.thread_session()).map(|s| s.to_string());
            let _ = told.lock().send((event.to_string(), client_id.map(str::to_string), session));
        });
        (Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran)
    }

    fn substrate_ask(key: String, trait_name: &str) -> IoRequest {
        let mut at = site(Some("DONE"), None);
        at.trait_name = trait_name.to_string();
        IoRequest::Substrate { op: "program/dispatch".to_string(), args: Vec::new(), key: Some(key), site: Some(at) }
    }

    fn settle_on_a_thread(sink: &Arc<KernelCompletionSink>, key: String, trait_name: &str) {
        let sink = sink.clone();
        let mut at = site(Some("DONE"), None);
        at.trait_name = trait_name.to_string();
        std::thread::spawn(move || sink.settle(&at, &key, Ok(Value::object(ValueMap::default())))).join().expect("settled");
    }

    // EXEC-DIST-9 (owner ruling 2026-11-13, G-CROSS-607): an ask completes in the session of the step that made it, and its
    // result is still delivered for the client whose dispatch it was part of.
    #[test]
    fn a_keyed_ask_a_program_session_step_made_inside_a_clients_dispatch_completes_in_the_program_session() {
        let (sink, kernel, ran) = session_sink();
        let key = crate::resumable::host_call_key(None, "Http", "", "send-1");
        {
            let _session = kernel.enter_session("tab-1");
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &substrate_ask(key.clone(), "Http")), IoAnswer::ServiceDeferred));
        }
        settle_on_a_thread(&sink, key, "Http");
        let (event, client, session) = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(event, "DONE");
        assert_eq!(session, None, "the step that asked ran in the program session");
        assert_eq!(client.as_deref(), Some("tab-1"), "the result is still delivered for the client");
    }

    #[test]
    fn control_a_keyed_ask_a_clients_own_step_made_completes_in_that_clients_session() {
        let (sink, kernel, ran) = session_sink();
        let key = crate::resumable::host_call_key(Some("tab-1"), "Panel", "", "load-1");
        {
            let _session = kernel.enter_session("tab-1");
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &substrate_ask(key.clone(), "Panel")), IoAnswer::ServiceDeferred));
        }
        settle_on_a_thread(&sink, key, "Panel");
        let (_, client, session) = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!((client.as_deref(), session.as_deref()), (Some("tab-1"), Some("tab-1")));
    }

    #[test]
    fn edge_a_key_the_kernel_did_not_scope_keeps_the_dispatchs_session() {
        let (sink, kernel, ran) = session_sink();
        {
            let _session = kernel.enter_session("tab-1");
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &substrate_ask("host-made".to_string(), "Panel")), IoAnswer::ServiceDeferred));
        }
        settle_on_a_thread(&sink, "host-made".to_string(), "Panel");
        let (_, _, session) = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(session.as_deref(), Some("tab-1"));
    }

    #[test]
    fn control_a_completion_deferred_with_no_client_or_session_runs_as_the_anonymous_viewer() {
        let (sink, _kernel, asked) = requester_sink();
        let scope = sink.begin_dispatch();
        assert!(matches!(scope.answer(&deferred, &defers("k2")), IoAnswer::ServiceDeferred));
        drop(scope);
        complete_on_a_thread(&sink, "k2", "DONE").join().expect("k2");
        assert_eq!(asked.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched"), ("DONE".to_string(), None, Some(anonymous())));
    }

    #[test]
    fn a_stream_keeps_its_requester_for_every_item() {
        let (sink, kernel, asked) = requester_sink();
        {
            let _session = kernel.enter_session("tab-1");
            kernel.bind_test_identity(viewer("ada"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&|_| IoAnswer::Os(Ok(Value::Null.into())), &listens("s1")), IoAnswer::Os(Ok(_))));
        }
        for _ in 0..2 {
            complete_on_a_thread(&sink, "s1", "MSG").join().expect("s1");
            let (_, client, ran_as) = asked.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
            assert_eq!((client.as_deref(), ran_as), (Some("tab-1"), Some(viewer("ada"))));
        }
    }

    fn defers(key: &str) -> IoRequest {
        IoRequest::Os {
            op: orbital_core_base::os::OsOp::Wait,
            args: Vec::new(),
            key: Some(key.to_string()),
            site: Some(site(Some("OK"), None)), principal: None, orbital: None
        }
    }

    fn complete_on_a_thread(sink: &Arc<KernelCompletionSink>, key: &'static str, event: &str) -> std::thread::JoinHandle<()> {
        let sink = sink.clone();
        let mut at = site(Some(event), None);
        at.trait_name = "Nowhere".to_string();
        std::thread::spawn(move || sink.complete(&at, key, Ok(exited(0.0))))
    }

    fn deferred(_: &IoRequest) -> IoAnswer {
        IoAnswer::ServiceDeferred
    }

    #[test]
    fn a_completion_waits_for_the_dispatch_that_deferred_its_key_and_for_no_other() {
        let (sink, _kernel, ran) = lone_sink();
        let (a, b) = (sink.begin_dispatch(), sink.begin_dispatch());
        assert!(matches!(a.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        assert!(matches!(b.answer(&deferred, &defers("k2")), IoAnswer::ServiceDeferred));
        let (w1, w2) = (complete_on_a_thread(&sink, "k1", "DONE1"), complete_on_a_thread(&sink, "k2", "DONE2"));
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "both wait while both dispatches run");
        drop(b);
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("DONE2"), "k2 runs once B commits, with A still open");
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "k1 still waits for A");
        drop(a);
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("DONE1"), "then k1 applies");
        w1.join().expect("k1");
        w2.join().expect("k2");
    }

    #[test]
    fn control_a_completion_of_a_key_no_dispatch_deferred_runs_at_once_beside_an_open_dispatch() {
        let (sink, _kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        assert!(matches!(open.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        complete_on_a_thread(&sink, "stranger", "STRANGER").join().expect("stranger");
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("STRANGER"));
        drop(open);
    }

    fn listens(key: &str) -> IoRequest {
        IoRequest::Os {
            op: orbital_core_base::os::OsOp::TcpListen,
            args: Vec::new(),
            key: Some(key.to_string()),
            site: Some(site(Some("OK"), None)), principal: None, orbital: None
        }
    }

    #[test]
    fn a_stream_event_waits_for_the_dispatch_that_opened_the_stream_and_a_refused_open_is_not_waited_for() {
        let (sink, _kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        let opened = open.answer(&|_| IoAnswer::Os(Ok(Value::Null.into())), &listens("s1"));
        assert!(matches!(opened, IoAnswer::Os(Ok(_))));
        let refused = open.answer(&|_| IoAnswer::Os(Err(OsError::new(OsErrorKind::Denied, "no"))), &listens("s2"));
        assert!(matches!(refused, IoAnswer::Os(Err(_))));
        let w1 = complete_on_a_thread(&sink, "s1", "MSG");
        complete_on_a_thread(&sink, "s2", "REFUSED").join().expect("s2");
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("REFUSED"), "control: a refused open owns nothing");
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "the event waits while the opening dispatch runs");
        drop(open);
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("MSG"));
        w1.join().expect("s1");
    }

    #[test]
    fn work_that_panics_answers_its_asker_once_with_a_crashed_failure() {
        struct Heard(Mutex<Vec<Result<Value, OsError>>>, std::sync::mpsc::Sender<()>);
        impl OsCompletionSink for Heard {
            fn complete(&self, _site: &CallSite, _key: &str, outcome: Result<Value, OsError>) {
                self.0.lock().push(outcome);
                let _ = self.1.send(());
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let heard = Arc::new(Heard(Mutex::new(Vec::new()), tx));
        let completions = Arc::new(Completions::default());
        completions.set_sink(heard.clone());
        let ok = Completions::run_later(&completions, "k", &site(Some("OK"), Some("BAD")), || -> Result<Value, OsError> { panic!("boom") });
        assert!(ok.is_ok());
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the asker hears an answer");
        let got = heard.0.lock().clone();
        assert_eq!(got.len(), 1);
        let failure = got[0].clone().unwrap_err();
        assert_eq!(failure.kind, OsErrorKind::Crashed);
        assert!(failure.message.contains("boom"), "{failure:?}");
        assert!(!completions.is_live("k"), "the key is free again");
    }

    #[test]
    fn a_stream_message_fires_the_message_route_and_never_success() {
        let mut routed = site(Some("OK"), Some("BAD"));
        routed.emit.on_message = Some("MSG".to_string());
        struct Fired(Mutex<Vec<Option<(String, Value)>>>);
        impl OsCompletionSink for Fired {
            fn complete(&self, site: &CallSite, key: &str, outcome: Result<Value, OsError>) {
                self.0.lock().push(completion_event(site, key, outcome));
            }
        }
        let fired = Fired(Mutex::new(Vec::new()));
        fired.message(&routed, "s", exited(1.0));
        fired.message(&site(Some("OK"), Some("BAD")), "s", exited(1.0));
        let got = fired.0.into_inner();
        let (event, payload) = got[0].clone().expect("routed");
        assert_eq!(event, "MSG");
        assert_eq!(payload.get_path("key"), Some(&Value::string("s")));
        assert!(got[1].is_none(), "control: a stream with no onMessage route fires nothing");
    }

    fn complete_routed_on_a_thread(
        sink: &Arc<KernelCompletionSink>,
        key: &'static str,
    ) -> std::thread::JoinHandle<()> {
        let sink = sink.clone();
        let mut at = site(Some("RAW"), Some("TLS"));
        at.trait_name = "Nowhere".to_string();
        std::thread::spawn(move || sink.complete(&at, key, Ok(exited(0.0))))
    }

    /// A deferred raw read can complete before `tls_traffic` parks its TLS operation (the bytes were already waiting):
    /// the completion must read the park its dispatch registers, or the program is handed raw ciphertext.
    #[cfg(feature = "wire-drivers")]
    #[test]
    fn a_completion_reads_the_tls_park_its_dispatch_registers_after_the_host_deferred() {
        let (sink, kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        assert!(matches!(
            open.answer(&deferred, &defers("r1")),
            IoAnswer::ServiceDeferred
        ));
        let worker = complete_routed_on_a_thread(&sink, "r1");
        std::thread::sleep(std::time::Duration::from_millis(100));
        kernel.tls_park_for_test("r1");
        drop(open);
        assert_eq!(
            ran.recv_timeout(std::time::Duration::from_secs(5))
                .as_deref(),
            Ok("TLS"),
            "the parked TLS operation answers, never the raw read"
        );
        worker.join().expect("r1");
    }

    #[cfg(feature = "wire-drivers")]
    #[test]
    fn control_a_completion_with_no_tls_park_answers_its_raw_outcome() {
        let (sink, _kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        assert!(matches!(
            open.answer(&deferred, &defers("r2")),
            IoAnswer::ServiceDeferred
        ));
        let worker = complete_routed_on_a_thread(&sink, "r2");
        drop(open);
        assert_eq!(
            ran.recv_timeout(std::time::Duration::from_secs(5))
                .as_deref(),
            Ok("RAW")
        );
        worker.join().expect("r2");
    }

    #[test]
    fn control_a_key_the_host_did_not_defer_is_not_waited_for() {
        let (sink, _kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        let answered = open.answer(&|_| IoAnswer::Service(Err("no".to_string())), &defers("k1"));
        assert!(!matches!(answered, IoAnswer::ServiceDeferred));
        complete_on_a_thread(&sink, "k1", "NOW").join().expect("k1");
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("NOW"));
        drop(open);
    }

    struct Ends(Mutex<Vec<String>>);
    impl OsCompletionSink for Ends {
        fn complete(&self, _: &CallSite, _: &str, _: Result<Value, OsError>) {}
        fn ended(&self, _: &CallSite, key: &str) {
            self.0.lock().push(key.to_string());
        }
    }

    fn open_stream(completions: &Arc<Completions>, key: &str, polls: Vec<StreamPoll>) {
        let mut polls = polls.into_iter();
        let answer = Completions::open_substrate_stream(completions, key, &site(None, None), move || {
            polls.next().unwrap_or(StreamPoll::Idle)
        });
        assert!(matches!(answer, IoAnswer::ServiceDeferred));
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() {
            assert!(std::time::Instant::now() < limit, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_stream_whose_source_ends_tells_the_sink_its_key_ended() {
        let completions = Arc::new(Completions::default());
        let ends = Arc::new(Ends(Mutex::new(Vec::new())));
        completions.set_sink(ends.clone());
        open_stream(&completions, "s1", vec![StreamPoll::Item(exited(1.0)), StreamPoll::Ended]);
        wait_until("the end", || !ends.0.lock().is_empty());
        assert_eq!(*ends.0.lock(), vec!["s1".to_string()]);
        assert!(completions.live_keys().is_empty());
    }

    #[test]
    fn control_a_stream_cancelled_by_cancel_call_does_not_report_an_end() {
        let completions = Arc::new(Completions::default());
        let ends = Arc::new(Ends(Mutex::new(Vec::new())));
        completions.set_sink(ends.clone());
        open_stream(&completions, "s2", vec![]);
        assert!(completions.cancel("s2"));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(ends.0.lock().is_empty(), "cancel-call ends the ask in the kernel, not through the host");
    }

    #[test]
    fn a_cancelled_worker_cannot_message_cancel_or_claim_a_reopened_key() {
        struct Count(Mutex<Vec<Value>>);
        impl OsCompletionSink for Count {
            fn complete(&self, _: &CallSite, _: &str, outcome: Result<Value, OsError>) {
                self.0.lock().push(outcome.expect("success"));
            }
        }
        let completions = Completions::default();
        let sink = Arc::new(Count(Mutex::new(vec![])));
        completions.set_sink(sink.clone());
        let site = site(Some("OK"), Some("BAD"));
        let old = completions.begin_lease("reused").expect("first call");
        assert!(completions.cancel("reused"));
        let current = completions.begin_lease("reused").expect("second call");
        assert_ne!(old, current);
        assert!(!completions.is_current("reused", old));
        assert!(!completions.message("reused", old, &site, exited(1.0)));
        assert!(!completions.cancel_current("reused", old));
        assert!(!completions.claim_current("reused", old));
        assert!(completions.message("reused", current, &site, exited(2.0)));
        assert!(completions.claim_current("reused", current));
        completions.deliver("reused", &site, Ok(exited(3.0)));
        assert_eq!(*sink.0.lock(), vec![exited(2.0), exited(3.0)]);
    }

    #[test]
    fn a_claimed_completion_cannot_be_cancelled_and_a_cancelled_one_cannot_be_claimed() {
        let completions = Completions::default();
        assert!(completions.begin("late") && completions.claim("late"));
        assert!(
            !completions.cancel("late"),
            "a cancel after the claim finds nothing pending"
        );
        assert!(!completions.claim("late"), "a claim is taken once");
        assert!(completions.begin("early") && completions.cancel("early"));
        assert!(
            !completions.claim("early"),
            "a cancel before the claim leaves the child unreaped: nothing to claim"
        );
    }

    #[test]
    fn a_cancelled_key_delivers_nothing_and_a_live_key_delivers_once() {
        struct Count(Mutex<usize>);
        impl OsCompletionSink for Count {
            fn complete(&self, _: &CallSite, _: &str, _: Result<Value, OsError>) {
                *self.0.lock() += 1;
            }
        }
        let completions = Completions::default();
        let count = Arc::new(Count(Mutex::new(0)));
        completions.set_sink(count.clone());
        let site = site(Some("OK"), None);
        assert!(completions.begin("a") && !completions.begin("a"));
        assert!(completions.cancel("a") && !completions.cancel("a"));
        completions.finish("a", &site, Ok(exited(0.0)));
        assert_eq!(*count.0.lock(), 0);
        assert!(completions.begin("b"));
        completions.finish("b", &site, Ok(exited(0.0)));
        completions.finish("b", &site, Ok(exited(0.0)));
        assert_eq!(*count.0.lock(), 1);
    }

    #[test]
    fn a_completion_being_delivered_keeps_its_key_open_until_its_follow_up_call_opens() {
        // A one-shot `a` whose completion starts the one-shot `b`: no instant between them may show no open key.
        struct Chain {
            completions: std::sync::Weak<Completions>,
            seen_while_delivering: Mutex<Vec<Vec<String>>>,
            delivered: Mutex<Vec<String>>,
            done: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }
        impl OsCompletionSink for Chain {
            fn complete(&self, site: &CallSite, key: &str, _: Result<Value, OsError>) {
                let completions = self.completions.upgrade().expect("completions");
                self.seen_while_delivering.lock().push(completions.live_keys());
                self.delivered.lock().push(key.to_string());
                if key == "a" {
                    Completions::run_later(&completions, "b", site, || Ok(exited(0.0))).is_ok().then_some(()).expect("b starts");
                } else if let Some(done) = self.done.lock().take() {
                    let _ = done.send(());
                }
            }
        }
        let completions = Arc::new(Completions::default());
        let (done, finished) = std::sync::mpsc::channel();
        let chain = Arc::new(Chain {
            completions: Arc::downgrade(&completions),
            seen_while_delivering: Mutex::new(Vec::new()),
            delivered: Mutex::new(Vec::new()),
            done: Mutex::new(Some(done)),
        });
        completions.set_sink(chain.clone());
        Completions::run_later(&completions, "a", &site(Some("OK"), None), || Ok(exited(0.0))).is_ok().then_some(()).expect("a starts");
        finished.recv_timeout(std::time::Duration::from_secs(5)).expect("b's completion is delivered");
        assert_eq!(*chain.delivered.lock(), vec!["a".to_string(), "b".to_string()]);
        for seen in chain.seen_while_delivering.lock().iter() {
            assert!(!seen.is_empty(), "a completion in delivery is still an open call: {seen:?}");
        }
    }

    #[test]
    fn a_stream_message_being_delivered_keeps_its_key_open_after_its_dispatch_closes_the_stream() {
        // G-ORBITAL-CORE-157: an HTTP client closes its connection inside the read's dispatch, then answers.
        struct Closer {
            completions: std::sync::Weak<Completions>,
            seen_after_close: Mutex<Vec<Vec<String>>>,
        }
        impl OsCompletionSink for Closer {
            fn complete(&self, _: &CallSite, key: &str, _: Result<Value, OsError>) {
                let completions = self.completions.upgrade().expect("completions");
                completions.cancel(key);
                self.seen_after_close.lock().push(completions.live_keys());
            }
        }
        let completions = Arc::new(Completions::default());
        let closer = Arc::new(Closer { completions: Arc::downgrade(&completions), seen_after_close: Mutex::new(Vec::new()) });
        completions.set_sink(closer.clone());
        let lease = completions.begin_lease("read").expect("read opens");
        assert!(completions.message("read", lease, &site(Some("OK"), None), Value::Null));
        assert_eq!(*closer.seen_after_close.lock(), vec![vec!["read".to_string()]], "the message's dispatch is still an open call");
        assert!(completions.live_keys().is_empty(), "once its dispatch has run, the closed stream is no open call");
        assert!(!completions.message("read", lease, &site(Some("OK"), None), Value::Null), "a closed stream takes no message");
    }

    #[test]
    fn opened_since_counts_only_calls_opened_at_or_after_the_mark_until_their_delivery_has_run() {
        struct Probe {
            completions: std::sync::Weak<Completions>,
            mark: u64,
            seen: Mutex<Vec<bool>>,
        }
        impl OsCompletionSink for Probe {
            fn complete(&self, _: &CallSite, _: &str, _: Result<Value, OsError>) {
                let completions = self.completions.upgrade().expect("completions");
                self.seen.lock().push(completions.opened_since(self.mark));
            }
        }
        let completions = Arc::new(Completions::default());
        assert!(completions.begin("before"));
        let mark = completions.lease_mark();
        let probe = Arc::new(Probe { completions: Arc::downgrade(&completions), mark, seen: Mutex::new(Vec::new()) });
        completions.set_sink(probe.clone());
        assert!(!completions.opened_since(mark), "a call open before the mark is not counted");
        let lease = completions.begin_lease("after").expect("after opens");
        assert!(completions.opened_since(mark), "a call opened after the mark is counted");
        assert!(completions.claim_current("after", lease));
        completions.deliver("after", &site(Some("OK"), None), Ok(exited(0.0)));
        assert_eq!(*probe.seen.lock(), vec![true], "its delivery still counts while its dispatch runs");
        assert!(!completions.opened_since(mark), "once delivered it is no longer open");
        assert!(completions.is_live("before"), "the earlier call is untouched");
    }
}
