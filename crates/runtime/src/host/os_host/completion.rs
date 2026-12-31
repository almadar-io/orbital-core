//! The completion of a keyed `os/` call that outlives its dispatch (EXEC-QUEUE-10). The host answers the ask
//! `ServiceDeferred` at once and, when the operation ends, hands its outcome to an [`OsCompletionSink`].
//! [`KernelCompletionSink`] turns that outcome into the event of the call's declared route and dispatches it.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::kernel::RuntimeKernel;
use crate::kernel::call::Down;
use crate::kernel::handle_slot::HandleSlot;
use crate::kernel::keyed_parks::KeyLeases;
use crate::kernel::mount_barrier::{HeldCompletion, LineageTicket};
pub use crate::resumable::completion_event;
use crate::effects::executor::SubstrateFailure;
use crate::resumable::{
    LaterDone, CallRoutes, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest, Progress,
};
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::secret::Secret;
use orbital_core_base::value::Value;
use orbital_core_base::sync::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// A stream item's credit (G-ORBITAL-CORE-312): dropped once its reader has run the item, or the item was dropped
/// unrun, and only then does its stream make the next one.
pub struct Taken(Option<Box<dyn FnOnce() + Send>>);

impl Taken {
    pub fn new(on_taken: impl FnOnce() + Send + 'static) -> Self {
        Taken(Some(Box::new(on_taken)))
    }

    /// The credit of a producer that does not wait for its reader yet: socket reads and process output (P-058 W6).
    pub fn unawaited() -> Self {
        Taken(None)
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        if let Some(on_taken) = self.0.take() {
            on_taken();
        }
    }
}

/// Receives the outcome of a deferred keyed `os/` call, on the host's watcher thread.
pub trait OsCompletionSink: Send + Sync {
    /// One event of a keyed stream with its credit: a sink that runs a kernel holds `taken` until the reader has run
    /// the event; any other sink has handed it on once [`Self::message`] returns.
    fn message_taken(&self, site: &CallSite, key: &str, event: Value, taken: Taken) {
        self.message(site, key, event);
        drop(taken);
    }

    fn complete(&self, site: &CallSite, key: &str, outcome: Result<Value, OsError>);

    /// A deferred substrate op's completion, its payload already shaped: `Ok` takes `emit.success`, `Err`
    /// `emit.failure`, each with `key` beside it. A sink that dispatches nothing ignores it.
    fn settle(&self, _site: &CallSite, _key: &str, _outcome: Result<Value, Value>) {}

    /// A keyed stream's source ended and the host closed its key, with no event: the ask is over. A sink that keeps no
    /// record of asks ignores it.
    fn ended(&self, _site: &CallSite, _key: &str) {}

    /// The host dropped `key`'s open call (`cancel-call`, or its session ended): nothing more of it is delivered. A sink
    /// that keeps no record of asks ignores it.
    fn cancelled(&self, _key: &str) {}

    /// The host keys of the asks whose parked dispatch the kernel dropped since the last call: their work is cancelled.
    fn dropped_asks(&self) -> Vec<String> {
        Vec::new()
    }

    /// The host settled a dropped ask's key: no answer to it can arrive, so the kernel's refusal of it goes.
    fn dropped_ask_settled(&self, _key: &str) {}

    /// The host opened a stream source for the substrate ask under `key`: its items answer a subscription.
    fn subscribed(&self, _key: &str) {}

    /// The sink was installed on a host's completions: a sink that runs a kernel's dispatches may offer to run its
    /// owners' too (EXEC-CONC-12).
    fn attached(self: Arc<Self>) {}

    /// The bell of the kernel this sink runs ([`crate::kernel::HostWake`]); a sink that runs no kernel has none.
    fn host_wake(&self) -> Option<Arc<crate::kernel::HostWake>> {
        None
    }

    /// One event of a keyed stream: the completion of the call's `onMessage` route, the call staying open.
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
    sink: HandleSlot<dyn OsCompletionSink>,
    #[cfg(test)]
    test_observer: HandleSlot<dyn Fn(&str, u64, CompletionTestPhase) + Send + Sync>,
    leases: KeyLeases,
    /// Claimed completions still being delivered: open until their dispatch (and any call it starts) has run.
    delivering: Mutex<HashMap<String, usize>>,
    /// Stream items being handed to the sink: a `cancel` meanwhile tells the sink once the last is handed.
    handing: Mutex<HashMap<String, Handing>>,
    /// The bell of the kernel the sink runs, rung when a key closes.
    wake: HandleSlot<crate::kernel::HostWake>,
}

#[derive(Default)]
struct Handing {
    count: usize,
    cancelled: bool,
}

impl Completions {
    #[cfg(test)]
    pub(super) fn set_test_observer(&self, observer: Arc<dyn Fn(&str, u64, CompletionTestPhase) + Send + Sync>) {
        self.test_observer.set(Some(observer));
    }

    #[cfg(test)]
    fn observe_test_phase(&self, key: &str, lease: u64, phase: CompletionTestPhase) {
        let observer = self.test_observer.get();
        if let Some(observer) = observer { observer(key, lease, phase); }
    }

    pub fn set_sink(&self, sink: Arc<dyn OsCompletionSink>) {
        self.sink.set(Some(Arc::clone(&sink)));
        self.wake.set(sink.host_wake());
        sink.attached();
    }

    pub fn sink(&self) -> Option<Arc<dyn OsCompletionSink>> {
        self.sink.get()
    }

    pub(super) fn begin_lease(&self, key: &str) -> Option<u64> {
        self.cancel_dropped_asks();
        self.leases.begin(key)
    }

    #[cfg(test)]
    pub(super) fn begin(&self, key: &str) -> bool { self.begin_lease(key).is_some() }

    #[cfg(test)]
    pub(super) fn is_live(&self, key: &str) -> bool { self.leases.live.lock().contains_key(key) }

    pub(crate) fn is_current(&self, key: &str, lease: u64) -> bool {
        self.leases.live.lock().get(key).is_some_and(|current| *current == lease)
    }

    /// The source of stream `key` ended: close the key and tell the sink, unless `cancel-call` or a new ask took it first.
    /// The end is claimed and delivered as a finite outcome is, so the key stays owed until the sink has it.
    pub(crate) fn end_stream(&self, key: &str, lease: u64, site: &CallSite) {
        if self.claim_current(key, lease) {
            self.deliver_with(key, |sink| sink.ended(site, key));
        }
    }

    pub(crate) fn message(&self, key: &str, lease: u64, site: &CallSite, event: Value, taken: Taken) -> bool {
        {
            let live = self.leases.live.lock();
            if live.get(key) != Some(&lease) { return false; }
            self.handing.lock().entry(key.to_string()).or_default().count += 1;
        }
        if let Some(sink) = self.sink() { sink.message_taken(site, key, event, taken); }
        let cancelled = {
            let mut handing = self.handing.lock();
            let left = handing.get_mut(key).map(|entry| {
                entry.count = entry.count.saturating_sub(1);
                entry.count
            });
            left == Some(0) && handing.remove(key).is_some_and(|entry| entry.cancelled)
        };
        if cancelled {
            if let Some(sink) = self.sink() { sink.cancelled(key); }
        }
        true
    }

    /// Whether `key` has a claimed completion or a stream item still being handed to the sink.
    fn in_hand(&self, key: &str) -> bool {
        let delivering = self.delivering.lock().contains_key(key);
        delivering || self.handing.lock().contains_key(key)
    }

    /// Whether a claimed completion is still being delivered.
    pub fn delivering_any(&self) -> bool {
        !self.delivering.lock().is_empty()
    }

    /// The keys of every open call, sorted: completions still wanted (streams, pending deferred answers), claimed
    /// completions whose delivery has not finished, and stream items still being handed, open until their dispatch has
    /// run even when it closed the stream (G-ORBITAL-CORE-157).
    pub fn live_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.leases.live.lock().keys().cloned().collect();
        keys.extend(self.delivering.lock().keys().cloned());
        keys.extend(self.handing.lock().keys().cloned());
        keys.sort();
        keys.dedup();
        keys
    }

    pub(crate) fn live_count(&self) -> usize {
        self.leases.live.lock().len()
    }

    pub(crate) fn delivering_count(&self) -> usize {
        self.delivering.lock().len()
    }

    /// The `denied` answers deferred work delivered.
    pub fn denials(&self) -> Vec<(String, u64)> {
        self.denials.entries()
    }

    /// Drop the pending completion of `key`: its outcome is never delivered. `false` when none is pending.
    pub fn cancel(&self, key: &str) -> bool {
        let (cancelled, handing) = {
            let mut live = self.leases.live.lock();
            let cancelled = live.remove(key).is_some();
            let handing = cancelled
                && match self.handing.lock().get_mut(key) {
                    Some(entry) => {
                        entry.cancelled = true;
                        true
                    }
                    None => false,
                };
            (cancelled, handing)
        };
        if cancelled {
            tracing::debug!(key, "completion:cancelled");
            if !handing {
                if let Some(sink) = self.sink() { sink.cancelled(key); }
            }
            self.ring();
        }
        cancelled
    }

    /// Cancel the work of every ask whose parked dispatch the kernel dropped. A key that held a live lease is cancelled:
    /// nothing of it can arrive, so the kernel's refusal of it goes at once. A key in hand is being delivered: the refusal
    /// stays until that answer reaches the kernel's route, which lets it go. A key neither live nor in hand has no answer
    /// coming, so its refusal goes too.
    pub(super) fn cancel_dropped_asks(&self) {
        let Some(sink) = self.sink() else { return };
        for key in sink.dropped_asks() {
            if self.cancel(&key) || !self.in_hand(&key) {
                sink.dropped_ask_settled(&key);
            }
        }
    }

    pub(super) fn cancel_current(&self, key: &str, lease: u64) -> bool {
        {
            let mut live = self.leases.live.lock();
            if live.get(key) != Some(&lease) { return false; }
            live.remove(key);
        }
        self.ring();
        true
    }

    pub(super) fn clear(&self) {
        self.leases.live.lock().clear();
        self.delivering.lock().clear();
        self.handing.lock().clear();
        self.ring();
    }

    /// Take the right to deliver `key`'s completion: `false` when it was cancelled first. Once claimed, a late
    /// `cancel` finds nothing pending, so the host can reap its child and still deliver the outcome.
    #[cfg(test)]
    pub(super) fn claim(&self, key: &str) -> bool {
        let lease = self.leases.live.lock().get(key).copied();
        lease.is_some_and(|lease| self.claim_current(key, lease))
    }

    pub(super) fn claim_current(&self, key: &str, lease: u64) -> bool {
        let mut live = self.leases.live.lock();
        if live.get(key) != Some(&lease) {
            tracing::debug!(key, lease, current = ?live.get(key), "completion:outcome-discarded");
            return false;
        }
        live.remove(key);
        let mut delivering = self.delivering.lock();
        let count = delivering.entry(key.to_string()).or_default();
        if *count > 0 {
            tracing::debug!(key, delivering = *count, "completion:key-already-delivering");
        }
        *count += 1;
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
        self.cancel_dropped_asks();
        if let Some(sink) = self.sink() {
            hand(sink.as_ref());
        }
        {
            let mut delivering = self.delivering.lock();
            if let Some(count) = delivering.get_mut(key) {
                *count -= 1;
                if *count == 0 {
                    delivering.remove(key);
                }
            }
        }
        self.ring();
    }

    /// Tell the host's sleeping thread an open call may have closed ([`crate::kernel::HostWake`]).
    fn ring(&self) {
        if let Some(wake) = self.wake.get() {
            wake.ring();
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
        if let Some(sink) = this.sink() {
            sink.subscribed(key);
        }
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
        // Substrate work waits on dispatches (`program/dispatch`), so it runs on the waiting lane (G-ORBITAL-CORE-381).
        let started = Self::spawn_later_on(
            this,
            key,
            site,
            |job| super::workers::Workers::waiting().submit(job),
            move |_| {
                work()
                    .and_then(|value| crate::agent_ports::program_answer(&op, &args, value))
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

    /// Answer a keyed `call-service` (R-a) by running `work` on a thread of its own and settling its completion through
    /// the sink: the service's answer, or `{ error }` for its refusal.
    pub fn defer_service(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        work: impl FnOnce() -> Result<Value, String> + Send + 'static,
    ) -> IoAnswer {
        let started = Self::spawn_later_on(
            this,
            key,
            site,
            |job| super::workers::Workers::waiting().submit(job),
            move |_| work().map_err(|message| Value::object(orbital_core_base::value::ValueMap::from_iter([("error".into(), Value::string(message))]))),
            |completions, key, site, outcome| {
                completions.deliver_with(key, |sink| sink.settle(site, key, outcome))
            },
        );
        match started {
            Ok(()) => IoAnswer::ServiceDeferred,
            Err(RunLaterError::KeyPending) => IoAnswer::Service(Err(format!("key {key} already has a completion pending"))),
            Err(RunLaterError::Spawn(error)) => IoAnswer::Service(Err(error.to_string())),
        }
    }

    /// Answer a keyed guest start (R-a) by running `work`, the guest kernel's whole life, on a thread of its own and
    /// settling its completion through the sink: the answer, or `{ error, kind }` for a failure.
    pub fn defer_guest(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        work: impl FnOnce() -> Result<Value, SubstrateFailure> + Send + 'static,
    ) -> IoAnswer {
        let started = Self::spawn_later_on(
            this,
            key,
            site,
            |job| super::workers::Workers::waiting().submit(job),
            move |_| {
                work()
                    .map_err(|failure| crate::agent_ports::failure_payload(&failure))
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

    /// A keyed guest events request (EXEC-QUEUE-13) answered without holding a thread while its dispatch runs: `start`
    /// begins it on an I/O worker, posts its dispatch and returns; the `done` it is handed settles the completion when the
    /// dispatch lands (EXEC-CONC-3, G-ORBITAL-CORE-366).
    pub fn defer_guest_later(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        start: impl FnOnce(crate::kernel::guest_hosting::GuestLegDone) + Send + 'static,
    ) -> IoAnswer {
        let Some(lease) = this.begin_lease(key) else {
            return IoAnswer::Substrate(Err(crate::agent_ports::guest_failure(OsErrorKind::Invalid, format!("key {key} already has a completion pending"))));
        };
        let (completions, key, site) = (this.clone(), key.to_string(), site.clone());
        let job = {
            let (completions, key, site) = (completions.clone(), key.clone(), site.clone());
            move || {
                let done: crate::kernel::guest_hosting::GuestLegDone = {
                    let (completions, key, site) = (completions.clone(), key.clone(), site.clone());
                    Box::new(move |outcome| {
                        let outcome = outcome.map_err(|failure| crate::agent_ports::failure_payload(&failure));
                        if completions.claim_current(&key, lease) {
                            if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| completions.deliver_with(&key, |sink| sink.settle(&site, &key, outcome)))) {
                                let why = panic_text(panic.as_ref());
                                tracing::error!(key = %key, %why, "a deferred guest request's delivery crashed; its asker hears a crashed failure");
                                completions.deliver_crashed(&key, &site, &why);
                            }
                        }
                    })
                };
                if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| start(done))) {
                    let why = panic_text(panic.as_ref());
                    tracing::error!(key = %key, %why, "a deferred guest request crashed; its asker hears a crashed failure");
                    if completions.claim_current(&key, lease) {
                        completions.deliver_crashed(&key, &site, &why);
                    }
                }
            }
        };
        match super::workers::Workers::shared().submit(job) {
            Ok(()) => IoAnswer::ServiceDeferred,
            Err(error) => {
                completions.cancel_current(&key, lease);
                IoAnswer::Substrate(Err(crate::agent_ports::guest_failure(OsErrorKind::Io, error.to_string())))
            }
        }
    }

    pub(super) fn spawn_later<T: Send + 'static>(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        work: impl FnOnce(u64) -> T + Send + 'static,
        deliver: fn(&Completions, &str, &CallSite, T),
    ) -> Result<(), RunLaterError> {
        let owner = Arc::as_ptr(this) as usize;
        Self::spawn_later_on(this, key, site, move |job| super::workers::Workers::shared().submit_for(owner, job), work, deliver)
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
        Self::spawn_later_keeping(this, key, site, schedule, work, deliver, |_| {})
    }

    /// [`Self::spawn_later_on`] with `keep` receiving the outcome of work whose key was cancelled before it could be
    /// claimed, so a read's consumed bytes stay with their stream instead of vanishing (EXEC-QUEUE-10).
    pub(super) fn spawn_later_keeping<T: Send + 'static>(
        this: &Arc<Self>,
        key: &str,
        site: &CallSite,
        schedule: impl FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<()>,
        work: impl FnOnce(u64) -> T + Send + 'static,
        deliver: fn(&Completions, &str, &CallSite, T),
        keep: impl FnOnce(T) + Send + 'static,
    ) -> Result<(), RunLaterError> {
        let Some(lease) = this.begin_lease(key) else {
            return Err(RunLaterError::KeyPending);
        };
        let (completions, key, site) = (this.clone(), key.to_string(), site.clone());
        let started = schedule(Box::new({
            let (completions, key) = (completions.clone(), key.clone());
            move || {
                #[cfg(test)]
                completions.observe_test_phase(&key, lease, CompletionTestPhase::BeforeWork);
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(lease))) {
                    Ok(outcome) => {
                        #[cfg(test)]
                        completions.observe_test_phase(&key, lease, CompletionTestPhase::BeforeClaim);
                        if completions.claim_current(&key, lease) {
                            if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| deliver(&completions, &key, &site, outcome))) {
                                let why = panic_text(panic.as_ref());
                                tracing::error!(key = %key, %why, "a deferred ask's delivery crashed; its asker hears a crashed failure");
                                completions.deliver_crashed(&key, &site, &why);
                            }
                        } else {
                            keep(outcome);
                        }
                    }
                    Err(panic) => {
                        let why = panic_text(panic.as_ref());
                        tracing::error!(key = %key, %why, "a deferred ask crashed; its asker hears a crashed failure");
                        if completions.claim_current(&key, lease) {
                            completions.deliver_crashed(&key, &site, &why);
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

    fn deliver_crashed(&self, key: &str, site: &CallSite, why: &str) {
        self.deliver(key, site, Err(OsError::new(OsErrorKind::Crashed, format!("the host's work for this ask crashed: {why}"))));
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
    /// Nothing until the source's producer calls [`super::stream_pump::wake_streams`].
    Waiting,
    /// The source is gone; the stream closes without an event.
    Ended,
    /// The source cannot go on: the call's `failure` route carries why, and the stream closes.
    Failed(String),
}


/// Why [`Completions::run_later`] did not start.
#[derive(Debug)]
pub(super) enum RunLaterError {
    KeyPending,
    Spawn(std::io::Error),
}

/// How a [`KernelCompletionSink`] answers the host asks of the completion's own dispatch.
pub trait CompletionAnswerer: Send + Sync {
    fn answer(&self, ask: &crate::kernel::Answering, request: &IoRequest) -> IoAnswer;
    /// Start an ask that is later work without waiting on its I/O; `done` takes its answer.
    fn start_later(&self, kernel: &RuntimeKernel, ask: &crate::kernel::Answering, request: &IoRequest, done: LaterDone);
}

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
    fn close_socket(&self, sock: i64) -> Option<Result<(), OsError>> {
        let request = IoRequest::Os { op: orbital_core_base::os::OsOp::Close, args: vec![Value::Number(sock as f64)], key: None, site: None, principal: None, orbital: None };
        Some(match answered_in_place(&|request| self.sink.answer.answer(&crate::kernel::Answering::outside(), request), &request) {
            IoAnswer::Os(answer) => answer.map(|_| ()),
            other => Err(OsError::new(orbital_core_base::os::OsErrorKind::Io, format!("os/close: unexpected host answer {other:?}"))),
        })
    }

    fn close_gpu_device(&self, device: i64) -> Option<Result<(), OsError>> {
        let request = IoRequest::Os { op: orbital_core_base::os::OsOp::GpuDeviceClose, args: vec![Value::Int(device)], key: None, site: None, principal: None, orbital: None };
        Some(match answered_in_place(&|request| self.sink.answer.answer(&crate::kernel::Answering::outside(), request), &request) {
            IoAnswer::Os(answer) => answer.map(|_| ()),
            other => Err(OsError::new(orbital_core_base::os::OsErrorKind::Io, format!("gpu/device-close: unexpected host answer {other:?}"))),
        })
    }

    fn calls_closed(&self) {
        self.completions.cancel_dropped_asks();
    }

    fn pending(&self, session: &str) -> bool {
        let mut live = self.completions.live_keys();
        if let Some(kernel) = self.sink.kernel.upgrade() {
            live.extend(kernel.reply_gate_keys());
        }
        self.sink.session_pending(session, &live)
    }

    /// An ended session's open calls are cancelled and its booked requesters dropped (EXEC-DIST-9); one still in hand is
    /// left to its delivery, which drops it for the ended session.
    fn session_freed(&self, session: &str) {
        self.sink.release_parked_of(session);
        for key in self.sink.keys_of_session(session) {
            if !self.completions.cancel(&key) && !self.completions.in_hand(&key) {
                self.sink.cancelled(&key);
            }
        }
    }

    fn tables(&self) -> Vec<(&'static str, usize)> {
        let live = self.completions.live_count();
        let delivering = self.completions.delivering_count();
        let requesters = self.sink.requester_count();
        let stream_requesters = self.sink.stream_requester_count();
        let lineage_requesters = self.sink.lineage_requester_count();
        let parked = self.sink.parked_count();
        let parked_bytes = self.sink.parked_bytes();
        let (keyed_asks, keyed_oldest) = self.sink.open_keyed_asks();
        vec![
            ("completionsLive", live),
            ("completionsDelivering", delivering),
            ("completionRequesters", requesters),
            ("completionStreamRequesters", stream_requesters),
            ("completionLineageRequesters", lineage_requesters),
            ("completionParked", parked),
            ("completionParkedBytes", parked_bytes),
            ("keyedAsksOpen", keyed_asks),
            ("keyedAsksOldestMs", keyed_oldest),
        ]
    }

    fn work_in_flight(&self) -> bool {
        self.completions.delivering_any()
            || self.sink.finite_pending(&self.completions.live_keys())
            || self.sink.kernel.upgrade().is_some_and(|kernel| !kernel.reply_gate_keys().is_empty())
    }
}

/// Dispatches a completion into a kernel as the event of the call's route: `emit.success` with the result
/// merged with `key`, `emit.failure` with `{ error, kind, key }`. A call that declared no route for the
/// outcome dispatches nothing. A completion can end before the dispatch that started the call has committed, so
/// the sink remembers which dispatch deferred which key: a host runs every dispatch that may defer a call
/// inside a [`DispatchScope`] ([`Self::begin_dispatch`], or [`Self::drive`]), and a completion for key K waits
/// for the dispatch that deferred K to end; the process's mailbox then orders it FIFO behind every other
/// message of that process (EXEC-CONC-1).
pub struct KernelCompletionSink {
    /// Weak: the kernel holds this sink (through its completions and session-pending check), so a strong edge back
    /// would keep an ended kernel, and everything it holds, alive for the life of the process.
    kernel: std::sync::Weak<RuntimeKernel>,
    answer: Arc<dyn CompletionAnswerer>,
    done: Arc<CompletionDone>,
    requesters: Requesters,
    opened: Opened,
    /// The requesters of the completions whose dispatch is running: taken from `requesters` in the same lock, so the
    /// session that asked is never quiet between its ask's answer and the asks that answer's dispatch makes (EXEC-DIST-9).
    running: Arc<Mutex<Vec<Arc<Requester>>>>,
    /// Runs held for a `.lolo` kernel (`program/open { kernel: "lolo" }`), from held until begun or released; `None`
    /// while the sink runs completions itself.
    parked: Mutex<Option<Vec<HeldRun>>>,
    runs: std::sync::atomic::AtomicU64,
    /// This sink, once a host installed it: what a completion handed to an owner's mailbox runs on.
    me: std::sync::OnceLock<std::sync::Weak<KernelCompletionSink>>,
    in_flight: Mutex<HashMap<String, InFlight>>,
    /// The lane the kernel was made to be driven on (EXEC-CONC-2); `None` when it was made for scheduler threads.
    here: Option<Arc<crate::kernel::scheduler::driven::DrivenLane>>,
    live: Option<Box<LivePublisher>>,
}

/// How a host sends the live items the kernel hands it.
type LivePublisher = dyn Fn(Vec<crate::effects::LiveBroadcastItem>) + Send + Sync;

/// A key's runs handed to an owner's mailbox and not yet run, and the requester a cancel withdrew meanwhile: dropped once
/// the last of them has run, so each still runs as its asker.
#[derive(Default)]
struct InFlight {
    mailed: usize,
    withdrawn: Option<Arc<Requester>>,
}

/// One mailed run of a key, counted landed when dropped, run or not.
struct Landed {
    sink: std::sync::Weak<KernelCompletionSink>,
    key: String,
    /// The asking lineage's ticket while the run is mailed (a stream's item holds none of its own, EXEC-INBOUND-1).
    _ticket: Option<LineageTicket>,
    /// A stream item's credit, given back once the run is done.
    _taken: Option<Taken>,
}

impl Drop for Landed {
    fn drop(&mut self) {
        if let Some(sink) = self.sink.upgrade() {
            sink.landed(&self.key);
        }
    }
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

/// One run the sink holds, under the handle it is offered by.
struct HeldRun {
    run: String,
    what: HeldWork,
}

enum HeldWork {
    Tick { trait_name: String, tick: String, op: Option<crate::kernel::OpId> },
    /// `offered`: a `.lolo` kernel was told of it, so it no longer counts as held on its lineage.
    Completion { parked: Box<ParkedCompletion>, offered: bool },
}

/// A held run taken to be begun.
pub enum TakenRun {
    Tick { trait_name: String, tick: String, op: Option<crate::kernel::OpId> },
    Completion(Box<ParkedCompletion>),
}

fn waiting_completion(held: &HeldRun) -> Option<&ParkedCompletion> {
    match &held.what {
        HeldWork::Completion { parked, offered: false } => Some(parked),
        _ => None,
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
    /// Counts this completion on its lineage while the sink holds it. Declared before `ticket`: a whole drop uncounts
    /// it before the ticket closes, or the lineage would read another open ticket as held.
    held: Option<Arc<HeldCompletion>>,
    /// The asking lineage's ticket, open until the held completion has run (EXEC-SEED-7).
    pub ticket: Option<Arc<LineageTicket>>,
}


/// Who asked for a deferred key: the client and session of the dispatch that deferred it.
#[derive(Debug, Clone, Default)]
pub struct Requester {
    pub client_id: Option<String>,
    /// The route mount whose `$MOUNT` work the dispatch is part of (EXEC-SEED-7): its deferred asks hold tickets.
    pub lineage: Option<Arc<crate::kernel::mount_barrier::MountLineage>>,
    /// The store ask whose driver frame made the ask (EXEC-STORE-4): its completion is that driver's work, a message
    /// to the frame, and answers the ask's call; it reads no viewer.
    pub store_call: Option<String>,
    /// The context of the run that made the ask (EXEC-FIELD-3): the frame session of the dispatch that deferred it
    /// (EXEC-DIST-9, `None` is the program session), the client session that asked for the program-session step which
    /// made the ask (its completion reads that viewer as `@user`), who it steps as, whether it was a program-session
    /// step or on the seam, whether it was detached, and the locale and theme it fixed. Its completion resumes in it.
    pub(crate) context: Arc<crate::kernel::viewer_dispatch::RunContext>,
    /// The process whose mailbox takes this booking's completion, decided once when the ask is booked; `None` for a
    /// requester no booking made.
    pub(crate) receiver: Option<crate::kernel::process::ProcessId>,
    /// An open-ended subscription (an `os/` stream, a substrate stream the host opened): nobody waits on its items.
    pub(crate) subscription: bool,
    /// The ask is a trace subscription: receiving one of its items is never itself traced.
    pub(crate) trace_stream: bool,
    /// The ask is a `program/live`: it watches a program and produces no answer, so it never keeps its session.
    pub(crate) watches: bool,
    /// The ask's answers run in the program session, so no session's end refuses them.
    pub(crate) program_runs: bool,
}

impl Requester {
    /// The requester of a dispatch `session`'s client made, for a host crate's tests.
    #[cfg(test)]
    pub fn for_client(session: &str) -> Self {
        let context = crate::kernel::viewer_dispatch::RunContext::detached().in_session(Some(Arc::from(session)));
        Requester { client_id: Some(session.to_string()), context: Arc::new(context), ..Requester::default() }
    }

    /// The requester of work no viewer and no awaiting dispatch asked for.
    fn detached() -> Self {
        Requester { context: Arc::new(crate::kernel::viewer_dispatch::RunContext::detached()), ..Requester::default() }
    }

    /// The frame session of the dispatch that deferred the ask; `None` is the program session.
    pub fn session(&self) -> Option<&str> {
        self.context.session()
    }

    fn session_held(&self) -> Option<Arc<str>> {
        self.context.session_held().cloned()
    }

    /// The client session that asked for the program-session step which made the ask; `None` outside such a step.
    pub fn asker(&self) -> Option<&str> {
        self.context.asker().map(|asker| &**asker)
    }

    fn asker_held(&self) -> Option<Arc<str>> {
        self.context.asker().cloned()
    }
}

/// Each deferred key's requester, whether the key is a stream (kept until a new ask reuses the key), and the lineage
/// ticket a finite key holds until its completion has run.
/// The event a settled ask fires on its declared route, and whether it is the failure one.
struct Routed {
    event: String,
    payload: Value,
    failed: bool,
}

type Requesters = Arc<Mutex<HashMap<String, (Arc<Requester>, bool, Option<LineageTicket>)>>>;

/// When each finite key was booked open, by the kernel's dispatch clock, and whether it was logged as open past
/// [`crate::kernel::store_park::OPEN_CALL_REPORT_MS`]; a key no longer booked is dropped when the ages are read.
type Opened = Arc<Mutex<HashMap<String, (f64, bool)>>>;

/// The keys one dispatch deferred, each held open in the kernel's one table of asking dispatches until the dispatch ends.
#[derive(Default)]
struct Ended {
    holds: Mutex<Vec<crate::kernel::keyed_parks::KeyedHold>>,
}

/// One dispatch in flight: its asks go through [`Self::answer`]; dropping it ends the dispatch for every completion
/// waiting on a key it deferred.
pub struct DispatchScope {
    kernel: std::sync::Weak<RuntimeKernel>,
    ended: Arc<Ended>,
    requester: Arc<Requester>,
    requesters: Requesters,
    opened: Opened,
    /// Whether dropping this scope ends its dispatch: false for a scope a called unit borrows from its caller's.
    ends: bool,
    /// What a run this scope's turns start carries, so a unit it calls another owner for is answered in this scope.
    handle: crate::kernel::owners::HostHandle,
}

/// A key's booking went or was replaced. A completion of the key postponed in `receiver`'s mailbox waits on what the
/// booking names (`completion_waits`), so that mailbox looks again.
fn booking_changed(kernel: &RuntimeKernel, receiver: Option<&crate::kernel::process::ProcessId>) {
    if let Some(receiver) = receiver {
        kernel.owner_pool().wake_process(receiver);
    }
}

/// `inner`'s answer to `request`, given where it is asked: on a scheduler thread only an ask that needs no I/O is
/// answered (EXEC-CONC-3), so nothing here waits.
fn answered_in_place(inner: &dyn Fn(&IoRequest) -> IoAnswer, request: &IoRequest) -> IoAnswer {
    inner(request)
}

/// What a dispatch's scope hands the kernel to carry: its requester and its end gate, under which a unit the dispatch
/// calls another owner for answers its asks (EXEC-CONC-12, step 4c).
struct CallerHandle {
    requester: Arc<Requester>,
    ended: Arc<Ended>,
}

impl crate::kernel::owners::CallerScope for CallerHandle {
    fn client(&self) -> Option<Arc<str>> {
        self.requester.client_id.as_deref().map(Arc::from)
    }
}

/// A substrate ask as its host answers it: its asker serving `requester`'s tab in `requester`'s route mount (P-058 step 11
/// W9), so work the host begins for it runs for them.
fn serving(request: &IoRequest, requester: &Requester) -> Option<IoRequest> {
    let IoRequest::Substrate { op, args, key, site, asker } = request else {
        return None;
    };
    let asker = asker.clone().serving(requester.client_id.as_deref(), requester.lineage.clone());
    Some(IoRequest::Substrate { op: op.clone(), args: args.clone(), key: key.clone(), site: site.clone(), asker })
}

impl DispatchScope {
    /// The turn `kernel` steps this scope's dispatch on, in `session`: a run it starts carries this scope, so a unit that
    /// run calls another owner for is answered in it and its keyed asks are booked here.
    pub fn turn<'k>(&self, kernel: &'k RuntimeKernel, session: Option<&str>) -> crate::kernel::Turn<'k> {
        kernel.scoped_turn(session, Arc::clone(&self.handle))
    }

    /// Answer `request` with `inner`. A keyed ask that may defer, or that opens a stream, is registered to this
    /// dispatch before it is answered (the watcher may deliver before the answer returns) and released again if the
    /// host neither deferred it nor opened the stream.
    pub fn answer(&self, inner: &dyn Fn(&IoRequest) -> IoAnswer, request: &IoRequest) -> IoAnswer {
        if let IoRequest::CancelCall { key } = request {
            if let Some(kernel) = self.kernel.upgrade().filter(|kernel| kernel.drop_reply_gate(key)) {
                let dropped = self.requesters.lock().remove(key);
                booking_changed(&kernel, dropped.as_ref().and_then(|(requester, _, _)| requester.receiver.as_ref()));
            }
        }
        // An Os ask is booked by its key alone: the booking ages and reports it even before a site routes its answer.
        let booked = match request {
            IoRequest::Os { op, key: Some(key), .. } if op.defers_completion() || op.is_stream() => Some((key, op.is_stream())),
            IoRequest::Os { .. } => None,
            IoRequest::CallService { key: Some(key), site: Some(site), .. } => Some((key, site.emit.on_message.is_some())),
            _ => request.completes_later().map(|(key, _, stream)| (key, stream)),
        };
        let Some((key, stream)) = booked else {
            return answered_in_place(inner, serving(request, &self.requester).as_ref().unwrap_or(request));
        };
        let held = crate::kernel::reply_wait::reply_ask(request);
        let kernel = self.kernel.upgrade();
        if held.is_some() && kernel.as_ref().is_some_and(|kernel| kernel.reply_gate(key).is_some()) {
            return IoAnswer::Substrate(Err(SubstrateFailure { message: format!("key {key} already has a completion pending"), errors: Vec::new() }));
        }
        // A store driver's work is awaited by the call of the dispatch that asked it, never by this dispatch's end: its
        // completions run in the frame's mailbox, behind the pass that asked (EXEC-STORE-4).
        let frame = self.store_call(request);
        // Booked before the host answers, so work the host starts for the ask is begun in the asker's lineage.
        let requester = self.requester_of_ask(key, frame.clone());
        let receiver = kernel.as_ref().map(|kernel| kernel.completion_receiver_for(site_of(request), frame.as_deref(), &requester.context));
        let mut hold = match (&frame, &kernel, &receiver) {
            (None, Some(kernel), Some(receiver)) => Some(kernel.hold_keys(vec![(receiver.clone(), key.clone())])),
            _ => None,
        };
        // A row's owner steps under no dispatch scope of the delivery: its ask's chain is the one its run carries.
        let lineage = requester.lineage.clone().or_else(|| requester.context.lineage().cloned());
        let context = Arc::new(requester.context.in_lineage(lineage.clone()));
        let subscription = matches!(request, IoRequest::Os { op, .. } if op.is_stream());
        let trace_stream = matches!(request, IoRequest::Substrate { op, args, .. } if orbital_core_base::runs_on::is_trace_subscription(op, args));
        let watches = matches!(request, IoRequest::Substrate { op, .. } if op == "program/live");
        // The one lookup the completion moves by (`program_wide_requester`), so booking and delivery agree.
        let program_runs = kernel.as_ref().zip(site_of(request)).is_some_and(|(kernel, site)| context.session().is_none() || kernel.program_wide_context(site, &context).is_some());
        let requester = Arc::new(Requester { receiver, context, lineage, subscription, trace_stream, watches, program_runs, ..(*requester).clone() });
        let ticket = if stream { None } else { requester.lineage.as_ref().map(|lineage| lineage.ticket()) };
        let request = held.as_ref().map_or(request, |(_, _, alone)| alone);
        let served = serving(request, &requester);
        let previous = self.requesters.lock().insert(key.clone(), (requester, stream, ticket));
        let rebooked = previous.is_some();
        let earlier = previous.as_ref().and_then(|(requester, _, _)| requester.receiver.clone());
        if let Some(kernel) = &kernel {
            booking_changed(kernel, earlier.as_ref());
        }
        if let (Some((wanted, offering, _)), Some(kernel)) = (&held, &kernel) {
            kernel.hold_reply(offering.as_deref().unwrap_or(kernel), key, wanted.clone());
        }
        let answered = answered_in_place(inner, served.as_ref().unwrap_or(request));
        let open = match &answered {
            IoAnswer::ServiceDeferred => true,
            IoAnswer::Os(Ok(_)) => stream,
            _ => false,
        };
        if !open {
            if let (Some(_), Some(kernel)) = (&held, &kernel) {
                kernel.drop_reply_gate(key);
            }
            {
                let mut requesters = self.requesters.lock();
                match previous {
                    Some(previous) => requesters.insert(key.clone(), previous),
                    None => requesters.remove(key),
                };
            }
            if let Some(kernel) = &kernel {
                booking_changed(kernel, earlier.as_ref());
            }
        }
        if open {
            if let Some(hold) = hold.take() {
                self.ended.holds.lock().push(hold);
            }
            if rebooked {
                tracing::debug!(key = %key, "completion:key-rebooked-while-open");
            }
            if let (false, Some(kernel)) = (stream, self.kernel.upgrade()) {
                self.opened.lock().insert(key.clone(), (kernel.clock_now(), false));
            }
            if let (Some(frame), false, false, Some(kernel)) = (&frame, stream, rebooked, self.kernel.upgrade()) {
                if let Some(call) = kernel.owner_pool().frame_call(frame) {
                    call.book(key);
                }
            }
        }
        answered
    }

    /// Who asked for `key`: the dispatch's client, in the session of the step that made the ask, which the kernel wrote
    /// into the key ([`crate::resumable::host_call_key`]); a key the kernel did not scope keeps the dispatch's session.
    ///
    /// A store driver's ask is its own process's work, for no viewer and no awaiting dispatch: it resumes as the driver's
    /// run that made it, on the store seam (EXEC-STORE-4, EXEC-FIELD-3).
    fn requester_of_ask(&self, key: &str, store_call: Option<String>) -> Arc<Requester> {
        if store_call.is_some() {
            let Some(kernel) = self.kernel.upgrade() else { return Arc::new(Requester { store_call, ..Requester::detached() }) };
            let context = Arc::new(kernel.program_turn().ask_context(key).as_driver_work());
            return Arc::new(Requester { store_call, context, ..Requester::default() });
        }
        let session = match crate::resumable::call_key_session(key) {
            Some(stepped) => stepped.map(Arc::<str>::from),
            None => self.requester.session_held(),
        };
        let viewer = || self.requester.asker_held().or_else(|| self.requester.session_held());
        let Some(kernel) = self.kernel.upgrade() else {
            let asker = if session.is_none() { viewer() } else { None };
            let client_id = self.requester.client_id.clone().or_else(|| session.as_deref().map(str::to_string));
            if client_id == self.requester.client_id && session == self.requester.session_held() && asker == self.requester.asker_held() && self.requester.store_call.is_none() {
                return self.requester.clone();
            }
            let context = Arc::new(self.requester.context.resumed_as(session, asker, false, false, self.requester.context.is_detached()));
            return Arc::new(Requester { client_id, lineage: self.requester.lineage.clone(), context, ..Requester::default() });
        };
        let asked = match session.as_deref() { Some(stepped) => kernel.host_turn(Some(stepped)), None => kernel.program_turn() }.ask_context(key);
        let asker = if session.is_none() { asked.viewer().or_else(viewer) } else { None };
        let detached = session.is_none() && asker.is_none() && self.requester.lineage.is_none();
        let context = asked.stepping_as(session.clone(), asker.clone(), detached);
        // The session is the tab's client id (EXEC-DIST-9): a dispatch no tab sent answers the viewer its step asked for.
        let client_id = self.requester.client_id.clone().or_else(|| session.as_deref().map(str::to_string));
        let same = client_id == self.requester.client_id && session == self.requester.session_held() && asker.is_none() && self.requester.store_call.is_none() && Arc::ptr_eq(&self.requester.context, &context);
        if same {
            return self.requester.clone();
        }
        Arc::new(Requester { client_id, lineage: self.requester.lineage.clone(), context, ..Requester::default() })
    }

    /// The store call the asking call site steps in, when the ask is a store driver's work (EXEC-STORE-4).
    fn store_call(&self, request: &IoRequest) -> Option<String> {
        let site = site_of(request)?;
        let kernel = self.kernel.upgrade()?;
        kernel.is_store_call_row(&site.entity_id).then(|| site.entity_id.clone())
    }
}

/// The call site a substrate, guest or `os` ask carries.
fn site_of(request: &IoRequest) -> Option<&CallSite> {
    match request {
        IoRequest::CallService { site, .. } | IoRequest::Os { site, .. } | IoRequest::Substrate { site, .. } | IoRequest::Guest { site, .. } | IoRequest::GuestWork { site, .. } => site.as_ref(),
        _ => None,
    }
}

/// A dispatch's scope as the kernel holds it across its turns (P5-1b): the keyed asks it books stay postponed until the
/// whole cascade ends, and its asks are answered with the sink's answerer.
struct SinkScope {
    scope: DispatchScope,
    answer: Arc<dyn CompletionAnswerer>,
}

impl crate::kernel::process_drive::AskScope for SinkScope {
    fn handle(&self) -> Option<crate::kernel::owners::HostHandle> {
        Some(Arc::clone(&self.scope.handle))
    }

    fn answer(&self, _kernel: &RuntimeKernel, ask: &crate::kernel::Answering, request: &IoRequest) -> IoAnswer {
        self.scope.answer(&|request| self.answer.answer(ask, request), request)
    }

    fn start_later(&self, kernel: &RuntimeKernel, ask: &crate::kernel::Answering, request: &IoRequest, done: LaterDone) {
        self.answer.start_later(kernel, ask, request, done);
    }
}

fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_string())
}

impl Drop for DispatchScope {
    fn drop(&mut self) {
        if !self.ends {
            return;
        }
        drop(std::mem::take(&mut *self.ended.holds.lock()));
    }
}

impl KernelCompletionSink {
    pub fn new(
        kernel: Arc<RuntimeKernel>,
        answer: Arc<dyn CompletionAnswerer>,
        done: Arc<CompletionDone>,
    ) -> Self {
        kernel.serve_runtime_rows();
        let here = kernel.here_lane();
        // Work the host reported pending ended: a session it kept from being quiet may be now (EXEC-DIST-9).
        let freeing = Arc::downgrade(&kernel);
        let done: Arc<CompletionDone> = Arc::new(move |site, event, payload, client_id, result| {
            done(site, event, payload, client_id, result);
            if let Some(kernel) = freeing.upgrade() {
                kernel.free_quiet_sessions();
            }
        });
        Self {
            kernel: Arc::downgrade(&kernel),
            answer,
            done,
            requesters: Arc::default(),
            opened: Arc::default(),
            running: Arc::default(),
            parked: Mutex::new(None),
            runs: Default::default(),
            me: std::sync::OnceLock::new(),
            in_flight: Mutex::new(HashMap::new()),
            here,
            live: None,
        }
    }

    /// Send the kernel's live items with `publish`.
    pub fn publishing_live(mut self, publish: impl Fn(Vec<crate::effects::LiveBroadcastItem>) + Send + Sync + 'static) -> Self {
        self.live = Some(Box::new(publish));
        self
    }

    /// Hold every completion from now on for a `.lolo` kernel to run ([`Self::offered_runs`]) instead of running it.
    /// Ticks an earlier `.lolo` kernel never began are handed back.
    pub fn park_completions(&self) {
        let dropped: Vec<(String, String)> = {
            let mut parked = self.parked.lock();
            let held = parked.get_or_insert_with(Vec::new);
            let (ticks, kept): (Vec<_>, Vec<_>) = std::mem::take(held).into_iter().partition(|held| matches!(held.what, HeldWork::Tick { .. }));
            *held = kept;
            ticks.into_iter().filter_map(|held| match held.what {
                HeldWork::Tick { trait_name, tick, .. } => Some((trait_name, tick)),
                HeldWork::Completion { .. } => None,
            }).collect()
        };
        if let Some(kernel) = self.kernel.upgrade() {
            for (trait_name, tick) in dropped {
                kernel.tick_handed_back(&trait_name, &tick);
            }
        }
    }

    fn next_run(&self) -> String {
        format!("run-{}", self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
    }

    /// Hold the due `tick` of `trait_name` for the `.lolo` kernel, once until its firing is handed back.
    pub fn hold_due_tick(&self, trait_name: &str, tick: &str) {
        let Some(kernel) = self.kernel.upgrade() else { return };
        if !kernel.hand_tick_out(trait_name, tick) {
            return;
        }
        let held = match self.parked.lock().as_mut() {
            Some(held) => {
                held.push(HeldRun { run: self.next_run(), what: HeldWork::Tick { trait_name: trait_name.to_string(), tick: tick.to_string(), op: kernel.root_op() } });
                true
            }
            None => false,
        };
        if !held {
            kernel.tick_handed_back(trait_name, tick);
        }
    }

    /// Every held run not yet begun, in the order it was held (EXEC-CONC-2), as `program/live` carries it. A run is
    /// offered on every call until [`Self::take_held`] takes it.
    pub fn offered_runs(&self) -> Vec<Value> {
        let mut counted = Vec::new();
        let runs = {
            let mut parked = self.parked.lock();
            let Some(held) = parked.as_mut() else { return Vec::new() };
            held.iter_mut()
                .map(|HeldRun { run, what }| match what {
                    HeldWork::Tick { trait_name, tick, .. } => Value::record([
                        ("run", Value::from(run.clone())),
                        ("kind", Value::from("tick")),
                        ("trait", Value::from(trait_name.clone())),
                        ("tick", Value::from(tick.clone())),
                    ]),
                    HeldWork::Completion { parked, offered } => {
                        *offered = true;
                        counted.extend(parked.held.take());
                        Value::record([
                            ("run", Value::from(run.clone())),
                            ("trait", Value::from(parked.site.trait_name.clone())),
                            ("event", Value::from(parked.event.clone())),
                            ("payload", parked.payload.clone()),
                            ("entityId", Value::from(parked.site.entity_id.clone())),
                            ("failure", Value::from(parked.site.emit.failure.clone().filter(|failure| !parked.failed && *failure != parked.event))),
                            ("key", Value::from(crate::resumable::program_call_key(&parked.key))),
                            ("clientId", Value::from(parked.requester.client_id.clone())),
                        ])
                    }
                })
                .collect()
        };
        drop(counted);
        runs
    }

    /// The held run `run`, no longer held: `None` once it was begun or released.
    pub fn take_held(&self, run: &str) -> Option<TakenRun> {
        let taken = {
            let mut parked = self.parked.lock();
            let held = parked.as_mut()?;
            let at = held.iter().position(|held| held.run == run)?;
            held.remove(at)
        };
        Some(match taken.what {
            HeldWork::Tick { trait_name, tick, op } => TakenRun::Tick { trait_name, tick, op },
            HeldWork::Completion { mut parked, .. } => {
                parked.held = None;
                TakenRun::Completion(parked)
            }
        })
    }

    pub(crate) fn requester_count(&self) -> usize {
        self.requesters.lock().len()
    }

    pub(crate) fn stream_requester_count(&self) -> usize {
        self.requesters.lock().values().filter(|(_, stream, _)| *stream).count()
    }

    pub(crate) fn lineage_requester_count(&self) -> usize {
        self.requesters.lock().values().filter(|(requester, _, _)| requester.lineage.is_some()).count()
    }

    /// The finite keyed asks booked open and the age in whole milliseconds of the oldest, 0 when none; each open past
    /// [`crate::kernel::store_park::OPEN_CALL_REPORT_MS`] is logged once. The asks stay open.
    pub(crate) fn open_keyed_asks(&self) -> (usize, usize) {
        let requesters = self.requesters.lock();
        let now = requesters.values().any(|(_, stream, _)| !*stream).then(|| self.kernel.upgrade().map(|kernel| kernel.clock_now())).flatten();
        let mut opened = self.opened.lock();
        opened.retain(|key, _| requesters.get(key).is_some_and(|(_, stream, _)| !*stream));
        let (mut open, mut oldest) = (0, 0.0_f64);
        for (key, (requester, stream, _)) in requesters.iter() {
            if *stream {
                continue;
            }
            open += 1;
            let (Some(now), Some((at, reported))) = (now, opened.get_mut(key)) else { continue };
            let age = (now - *at).max(0.0);
            oldest = oldest.max(age);
            if age >= crate::kernel::store_park::OPEN_CALL_REPORT_MS && !*reported {
                *reported = true;
                tracing::warn!(key = %key, store_call = ?requester.store_call, session = ?requester.session(), asker = ?requester.asker(), client = ?requester.client_id, age_ms = age as u64, "completion: keyed ask open past the report age, still waiting for the host");
            }
        }
        (open, oldest as usize)
    }

    pub(crate) fn parked_count(&self) -> usize {
        self.parked.lock().as_ref().map_or(0, |held| held.iter().filter_map(waiting_completion).count())
    }

    pub(crate) fn parked_bytes(&self) -> usize {
        let mut held = orbital_core_base::held::HeldBytes::default();
        if let Some(parked) = self.parked.lock().as_ref() {
            for completion in parked.iter().filter_map(waiting_completion) {
                held.raw((completion.key.capacity() + completion.event.capacity()) as u64);
                held.value(&completion.payload);
            }
        }
        usize::try_from(held.bytes()).unwrap_or(usize::MAX)
    }

    /// The held completions `lineage`'s work asked for, each with its run handle, in arrival order; the rest stay held.
    pub fn take_parked_in(&self, lineage: &Arc<crate::kernel::mount_barrier::MountLineage>) -> Vec<(String, ParkedCompletion)> {
        self.take_completions_held(|parked| in_lineage(parked, lineage))
    }

    /// Remove the completions not yet offered that `wanted` names.
    fn take_completions_held(&self, wanted: impl Fn(&ParkedCompletion) -> bool) -> Vec<(String, ParkedCompletion)> {
        let taken = {
            let mut held = self.parked.lock();
            let Some(parked) = held.as_mut() else { return Vec::new() };
            let (taken, kept): (Vec<_>, Vec<_>) = std::mem::take(parked).into_iter().partition(|held| waiting_completion(held).is_some_and(&wanted));
            *parked = kept;
            taken
        };
        taken
            .into_iter()
            .filter_map(|held| match held.what {
                HeldWork::Completion { mut parked, .. } => {
                    parked.held = None;
                    Some((held.run, *parked))
                }
                HeldWork::Tick { .. } => None,
            })
            .collect()
    }

    /// Drop the held completions of an ended session, and with each its lineage ticket (EXEC-DIST-9).
    fn release_parked_of(&self, session: &str) {
        let released = {
            let mut held = self.parked.lock();
            let Some(parked) = held.as_mut() else { return };
            let (released, kept): (Vec<_>, Vec<_>) = std::mem::take(parked).into_iter().partition(|held| matches!(&held.what, HeldWork::Completion { parked, .. } if parked.requester.session() == Some(session)));
            *parked = kept;
            released
        };
        drop(released);
    }

    /// A held completion's run, made by its runner: told as a completion this sink dispatched is told.
    pub fn finish_parked(&self, parked: &ParkedCompletion, result: Result<DispatchOutcomes, DispatchError>) {
        (self.done)(&parked.site, &parked.event, &parked.payload, parked.requester.client_id.as_deref(), result);
    }

    /// Start tracking one dispatch with no client. Hold the scope until the dispatch has committed.
    pub fn begin_dispatch(&self) -> DispatchScope {
        self.begin_dispatch_for(None)
    }

    /// Start tracking one dispatch serving `client_id`, in no route mount's lineage, in the program session; a dispatch
    /// in a session names it with [`Self::begin_dispatch_as`].
    pub fn begin_dispatch_for(&self, client_id: Option<&str>) -> DispatchScope {
        self.begin_dispatch_in(client_id, None)
    }

    /// [`Self::begin_dispatch_for`] for a dispatch that is a route mount's work (EXEC-SEED-7): the keyed asks it defers
    /// hold `lineage`'s tickets until their completions have run.
    pub fn begin_dispatch_in(&self, client_id: Option<&str>, lineage: Option<Arc<crate::kernel::mount_barrier::MountLineage>>) -> DispatchScope {
        self.begin_dispatch_as(client_id, lineage, None)
    }

    /// [`Self::begin_dispatch_in`] for a dispatch that steps in `session`, named by its message, never read off a thread.
    pub fn begin_dispatch_as(&self, client_id: Option<&str>, lineage: Option<Arc<crate::kernel::mount_barrier::MountLineage>>, session: Option<Arc<str>>) -> DispatchScope {
        self.scope(Arc::new(Requester {
            client_id: client_id.map(str::to_string),
            lineage: lineage.clone(),
            store_call: None,
            context: Arc::new(match self.kernel.upgrade() {
                Some(_) => crate::kernel::viewer_dispatch::RunContext::at_boundary(session),
                None => crate::kernel::viewer_dispatch::RunContext::unit(session, None, None, false, false),
            }.in_lineage(lineage.clone())),
            ..Requester::default()
        }))
    }

    fn scope(&self, requester: Arc<Requester>) -> DispatchScope {
        let ended: Arc<Ended> = Arc::default();
        let handle: crate::kernel::owners::HostHandle = Arc::new(CallerHandle { requester: Arc::clone(&requester), ended: Arc::clone(&ended) });
        DispatchScope {
            kernel: self.kernel.clone(),
            ended,
            requester,
            requesters: self.requesters.clone(),
            opened: self.opened.clone(),
            ends: true,
            handle,
        }
    }

    /// The caller's scope, for a unit it called another owner for: its asks are booked as the caller's, and its keyed
    /// asks' completions wait for the caller's dispatch to end; dropping it ends nothing.
    fn borrowed(&self, caller: &CallerHandle) -> DispatchScope {
        DispatchScope {
            kernel: self.kernel.clone(),
            ended: Arc::clone(&caller.ended),
            requester: Arc::clone(&caller.requester),
            requesters: self.requesters.clone(),
            opened: self.opened.clone(),
            ends: false,
            handle: Arc::new(CallerHandle { requester: Arc::clone(&caller.requester), ended: Arc::clone(&caller.ended) }),
        }
    }

    /// Whether a finite ask (not a stream) of any requester is still open among `live`, or a completion is parked for
    /// a runner.
    pub fn finite_pending(&self, live: &[String]) -> bool {
        self.parked.lock().as_ref().is_some_and(|parked| parked.iter().any(|held| waiting_completion(held).is_some()))
            || self.requesters.lock().iter().any(|(key, (_, stream, _))| !*stream && live.contains(key))
    }

    /// A completion counts from the moment it is mailed until its run ends, so a session is not retired between the two.
    /// An open `program/live` is not work: it watches until its session ends, so counting it would keep that session (and
    /// the guests it opened, which it may itself be watching) for ever. An item of it being run counts.
    pub fn session_pending(&self, session: &str, live: &[String]) -> bool {
        let mailed: Vec<String> = self.in_flight.lock().keys().cloned().collect();
        let asked = self
            .requesters
            .lock()
            .iter()
            .any(|(key, (requester, _, _))| holds_session(requester, session) && ((!requester.watches && sessions_own(requester) && live.contains(key)) || mailed.contains(key)));
        if asked {
            return true;
        }
        let running = self.running.lock().iter().any(|requester| holds_session(requester, session));
        running || self.parked.lock().as_ref().is_some_and(|parked| parked.iter().filter_map(waiting_completion).any(|held| holds_session(&held.requester, session)))
    }

    /// The keys booked to run in `session`.
    pub(crate) fn keys_of_session(&self, session: &str) -> Vec<String> {
        self.requesters
            .lock()
            .iter()
            .filter(|(_, (requester, _, _))| requester.session() == Some(session) && sessions_own(requester))
            .map(|(key, _)| key.clone())
            .collect()
    }

    fn mailing(&self, key: &str, me: &std::sync::Weak<KernelCompletionSink>, ticket: Option<LineageTicket>, taken: Option<Taken>) -> Landed {
        self.in_flight.lock().entry(key.to_string()).or_default().mailed += 1;
        Landed { sink: me.clone(), key: key.to_string(), _ticket: ticket, _taken: taken }
    }

    /// Whether `key`'s booked ask still holds its own ticket.
    fn books_ticket(&self, key: &str) -> bool {
        self.requesters.lock().get(key).is_some_and(|(_, _, ticket)| ticket.is_some())
    }

    /// A ticket of the lineage `key`'s ask was made in, held while one run of its answer is handed over and run.
    fn handed_ticket(&self, key: &str) -> Option<LineageTicket> {
        let lineage = self.requesters.lock().get(key).and_then(|(requester, _, _)| requester.lineage.clone());
        lineage.map(|lineage| lineage.ticket())
    }

    fn landed(&self, key: &str) {
        let withdrawn = {
            let mut in_flight = self.in_flight.lock();
            let left = in_flight.get_mut(key).map(|mailed| {
                mailed.mailed = mailed.mailed.saturating_sub(1);
                mailed.mailed
            });
            if left == Some(0) { in_flight.remove(key).and_then(|mailed| mailed.withdrawn) } else { None }
        };
        if let Some(booked) = withdrawn {
            self.withdraw(key, &booked);
        }
    }

    /// Drop `key`'s requester when it is still `booked` (a new ask may have booked the key since).
    fn withdraw(&self, key: &str, booked: &Arc<Requester>) {
        let mut requesters = self.requesters.lock();
        if requesters.get(key).is_some_and(|(requester, _, _)| Arc::ptr_eq(requester, booked)) {
            requesters.remove(key);
        }
    }

    /// The requester of `key` running in `context`, the one its completion was mailed with: taken for a finite ask, with its
    /// lineage ticket, kept for a stream's later items unless `terminal`: a stream's failure is its last answer. It counts as
    /// running until the returned hold drops.
    fn requester_of(&self, key: &str, context: &Arc<crate::kernel::viewer_dispatch::RunContext>, terminal: bool) -> (Arc<Requester>, Option<LineageTicket>, Running) {
        let mut requesters = self.requesters.lock();
        let mailed = |requester: Arc<Requester>| {
            if Arc::ptr_eq(&requester.context, context) {
                requester
            } else {
                Arc::new(Requester { context: Arc::clone(context), ..(*requester).clone() })
            }
        };
        let (requester, ticket) = match requesters.get(key) {
            Some((requester, true, _)) if !terminal => (mailed(requester.clone()), None),
            Some(_) => requesters.remove(key).map(|(requester, _, ticket)| (mailed(requester), ticket)).unwrap_or_default(),
            None => {
                tracing::debug!(key, "completion:no-requester");
                (Arc::new(Requester::detached()), None)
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
        let answer = |ask: &crate::kernel::Answering, request: &IoRequest| scope.answer(&|request| self.answer.answer(ask, request), request);
        crate::resumable::drive_asked(&kernel, progress, &answer)
    }
}

impl crate::kernel::owners::OwnerRunner for KernelCompletionSink {
    fn lane(&self) -> Option<&crate::kernel::scheduler::driven::DrivenLane> {
        self.here.as_deref()
    }

    /// A message's cascade or a store driver's pass is the program's own work: its keyed asks are booked as a completion's
    /// are. A called unit's asks are the caller's when its host opened a scope for the caller's dispatch; with none (a bare
    /// kernel dispatch), they are the program's own work too. Another runner's caller is answered in the scope its handle
    /// makes. A viewer's dispatch is scoped to its tab and route mount.
    fn scope(&self, of: crate::kernel::process_drive::AskScopeOf<'_>) -> Box<dyn crate::kernel::process_drive::AskScope> {
        use crate::kernel::process_drive::AskScopeOf;
        let scope = match of {
            AskScopeOf::Program => self.scope(Arc::new(Requester::default())),
            AskScopeOf::Caller(Some(handle)) => match (&**handle as &dyn std::any::Any).downcast_ref::<CallerHandle>() {
                Some(caller) => self.borrowed(caller),
                None => match handle.ask_scope() {
                    Some(scope) => return scope,
                    None => self.scope(Arc::new(Requester::default())),
                },
            },
            AskScopeOf::Caller(None) => self.scope(Arc::new(Requester::default())),
            AskScopeOf::Viewer { client_id, lineage, session } => self.begin_dispatch_as(client_id, lineage, session),
        };
        Box::new(SinkScope { scope, answer: Arc::clone(&self.answer) })
    }

    fn report(&self, site: &CallSite, event: &str, payload: &Value, client_id: Option<&str>, result: Result<DispatchOutcomes, DispatchError>) {
        (self.done)(site, event, payload, client_id, result);
    }

    fn run_completion(&self, _kernel: &RuntimeKernel, message: &crate::kernel::Turn<'_>, completion: crate::kernel::owners::OwnerCompletion, _postponed: bool) {
        let crate::kernel::owners::OwnerCompletion { site, key, kind, receipt, context, receiver: _ } = completion;
        let _receipt = receipt;
        self.run_kind(message, &site, &key, kind, &context);
    }

    /// A dispatch of the session that asked waits on a call (owner 2026-11-30, Q1); a dispatch that deferred `key` and is
    /// still open is read from its receiver's record by the mailbox itself.
    fn completion_waits(&self, key: &str, session_waits: &dyn Fn(&str) -> bool) -> bool {
        let session = self.requesters.lock().get(key).and_then(|(requester, _, _)| requester.session_held());
        session.is_some_and(|session| session_waits(&session))
    }

    fn hold_due_tick_for_driver(&self, trait_name: &str, tick: &str) -> bool {
        if self.parked.lock().is_none() {
            return false;
        }
        self.hold_due_tick(trait_name, tick);
        crate::os_host::stream_pump::wake_streams();
        true
    }

    fn publish_live(&self, items: Vec<crate::effects::LiveBroadcastItem>) {
        if let Some(publish) = &self.live {
            publish(items);
        }
    }
}

impl KernelCompletionSink {
    /// The program's kernel for a completion run: it runs as its owner's mailbox message (`run_taken` made that process its
    /// turn's), so it acts as no one else.
    fn owner_turn(&self) -> Option<Arc<RuntimeKernel>> {
        self.kernel.upgrade()
    }

    /// The receiver booked at the ask (EXEC-CONC-2). A completion whose ask was never booked has no receiver: it is
    /// refused, never given one worked out when it lands.
    fn owner_kernel(&self, key: &str) -> Option<crate::kernel::process::ProcessId> {
        self.requesters.lock().get(key).and_then(|(requester, _, _)| requester.receiver.clone())
    }
}

impl OsCompletionSink for KernelCompletionSink {
    fn host_wake(&self) -> Option<Arc<crate::kernel::HostWake>> {
        self.kernel.upgrade().map(|kernel| kernel.host_wake())
    }

    fn subscribed(&self, key: &str) {
        if let Some((requester, _, _)) = self.requesters.lock().get_mut(key) {
            Arc::make_mut(requester).subscription = true;
        }
    }

    fn attached(self: Arc<Self>) {
        let _ = self.me.set(Arc::downgrade(&self));
        if let Some(kernel) = self.kernel.upgrade() {
            let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = self;
            kernel.serve_owners(Arc::downgrade(&runner));
        }
    }

    fn complete(&self, site: &CallSite, key: &str, outcome: Result<Value, OsError>) {
        // A dispatch whose host work crashed waits for no reply.
        if let (true, Some(kernel)) = (outcome.is_err(), self.kernel.upgrade()) {
            kernel.drop_reply_gate(key);
        }
        self.to_owner(site, key, crate::kernel::owners::CompletionKind::Complete(outcome), None);
    }

    fn message_taken(&self, site: &CallSite, key: &str, event: Value, taken: Taken) {
        let routed = CallSite { emit: CallRoutes { success: site.emit.on_message.clone(), ..CallRoutes::default() }, ..site.clone() };
        self.to_owner(&routed, key, crate::kernel::owners::CompletionKind::Complete(Ok(event)), Some(taken));
    }

    fn settle(&self, site: &CallSite, key: &str, outcome: Result<Value, Value>) {
        let outcome = match self.kernel.upgrade().and_then(|kernel| kernel.reply_gate(key)) {
            Some(gate) => {
                let (me, at, call) = (self.me.get().cloned(), site.clone(), key.to_string());
                let resume = Box::new(move |outcome: Result<Value, Value>| {
                    if let Some(sink) = me.and_then(|me| me.upgrade()) {
                        sink.to_owner(&at, &call, crate::kernel::owners::CompletionKind::Settle(outcome), None);
                    }
                });
                match gate.answered(outcome, resume) {
                    Some(outcome) => outcome,
                    None => return,
                }
            }
            None => outcome,
        };
        self.to_owner(site, key, crate::kernel::owners::CompletionKind::Settle(outcome), None);
    }

    fn ended(&self, site: &CallSite, key: &str) {
        self.to_owner(site, key, crate::kernel::owners::CompletionKind::Ended, None);
    }

    fn dropped_asks(&self) -> Vec<String> {
        self.kernel.upgrade().map(|kernel| kernel.take_dropped_ask_keys()).unwrap_or_default()
    }

    fn dropped_ask_settled(&self, key: &str) {
        if let Some(kernel) = self.kernel.upgrade() {
            kernel.release_closed_ask(key);
        }
    }

    fn cancelled(&self, key: &str) {
        if let Some(kernel) = self.kernel.upgrade() {
            kernel.drop_reply_gate(key);
        }
        let Some(booked) = self.requesters.lock().get(key).map(|(requester, _, _)| Arc::clone(requester)) else { return };
        if let Some(mailed) = self.in_flight.lock().get_mut(key) {
            mailed.withdrawn = Some(booked);
            return;
        }
        self.withdraw(key, &booked);
    }
}

impl KernelCompletionSink {
    /// Run `run` as the owner of `site`'s row (EXEC-CONC-12): handed to that owner's mailbox, so a host's answer never
    /// steps a row while its owner has a message in hand, answers to one owner run in the order they arrived, and a
    /// completion waits there while the dispatch that asked is open. A store driver's work goes to its frame's mailbox
    /// (EXEC-STORE-4); a mount's work keeps its lineage ticket until it has run there (EXEC-SEED-7). One held for a
    /// `.lolo` kernel is parked by the run its owner's mailbox gives it ([`Self::dispatch_completion`]). A completion no owner takes is dropped and its waiter hears the
    /// `Down` ([`Self::drop_completion`]).
    fn to_owner(&self, site: &CallSite, key: &str, kind: crate::kernel::owners::CompletionKind, taken: Option<Taken>) {
        let ticket = self.handed_ticket(key);
        let Some(me) = self.me.get().cloned() else {
            drop(ticket);
            return self.drop_completion(key, Down::Ended(format!("the completion of `{key}` was dropped: no host attached its sink, so no owner takes it")));
        };
        let Some(kernel) = self.kernel.upgrade() else {
            return self.drop_completion(key, Down::Ended(format!("the completion of `{key}` was dropped: its kernel ended")));
        };
        let requester = self.requesters.lock().get(key).map(|(requester, _, _)| Arc::clone(requester));
        // An answer that arrives before its ask is booked is still the frame's when its site steps in one. A frame's
        // answer always goes to its mailbox, behind the pass that asked; it is never held for a `.lolo` kernel.
        let frame = match &requester {
            Some(requester) => requester.store_call.clone(),
            None => kernel.is_store_call_row(&site.entity_id).then(|| site.entity_id.clone()),
        };
        let receiver = match frame {
            Some(frame) => crate::kernel::process::ProcessId::store_call(&frame),
            None => match self.owner_kernel(key) {
                Some(owner) => owner,
                None => return self.drop_completion(key, Down::Refused(format!("the completion of `{key}` was refused: its ask was never booked, so it has no receiver (EXEC-CONC-2)"))),
            },
        };
        let context = match &requester {
            // A subscription's item is a root; a streaming call's answers are its asker's work.
            Some(requester) => match requester.subscription.then(|| kernel.root_op()).flatten() {
                // `in_lineage(None)` is the context's own copy, host scope included.
                Some(op) => Arc::new(requester.context.in_lineage(None).with_op(Some(if requester.trace_stream { op.untraced() } else { op }))),
                None => Arc::clone(&requester.context),
            },
            None => Arc::new(crate::kernel::viewer_dispatch::RunContext::at_boundary(crate::resumable::call_key_session(key).flatten().map(Arc::from)).with_op(kernel.root_op())),
        };
        let completion = crate::kernel::owners::OwnerCompletion {
            site: site.clone(),
            key: key.to_string(),
            kind,
            receipt: Some({
                let tickets = usize::from(ticket.is_some()) + usize::from(self.books_ticket(key));
                crate::kernel::owners::Receipt::new(self.mailing(key, &me, ticket, taken)).holding(tickets)
            }),
            context,
            receiver: receiver.clone(),
        };
        kernel.mail_completion(receiver, completion);
    }

    /// A completion nothing can take: counted, logged, and its waiter (the store call that booked it) hears `down`; the
    /// requester it was booked under is released with it.
    fn drop_completion(&self, key: &str, down: Down) {
        tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, key, down = %down, "completion:dropped");
        let booked = self.requesters.lock().remove(key);
        let Some(kernel) = self.kernel.upgrade() else { return };
        kernel.keyed_parks.completion_dropped();
        kernel.release_ask(key);
        if let Some(frame) = booked.and_then(|(requester, _, _)| requester.store_call.clone()) {
            kernel.fail_store_call(&frame, down);
        }
    }

    /// Run a host's answer, taken from its owner's mailbox once the dispatch that asked had ended.
    fn run_kind(&self, message: &crate::kernel::Turn<'_>, site: &CallSite, key: &str, kind: crate::kernel::owners::CompletionKind, context: &Arc<crate::kernel::viewer_dispatch::RunContext>) {
        match kind {
            crate::kernel::owners::CompletionKind::Complete(outcome) => self.complete_now(message, site, key, outcome, context),
            crate::kernel::owners::CompletionKind::Settle(outcome) => self.settle_now(message, site, key, outcome, context),
            crate::kernel::owners::CompletionKind::Ended => self.ended_now(message, site, key),
        }
    }

    fn complete_now(&self, message: &crate::kernel::Turn<'_>, site: &CallSite, key: &str, outcome: Result<Value, OsError>, context: &Arc<crate::kernel::viewer_dispatch::RunContext>) {
        let outcome = self.finish_tls(key, outcome);
        let failed_outcome = outcome.is_err();
        let Some(kernel) = self.owner_turn() else { return };
        match kernel.completion_route(site, key, outcome) {
            Some((event, payload, failed)) => self.dispatch_completion(message, site, key, Routed { event, payload, failed }, context),
            None => {
                if failed_outcome {
                    self.release_stream_requester(key);
                }
                self.end_unrouted(message, site, key)
            }
        }
    }

    fn settle_now(&self, message: &crate::kernel::Turn<'_>, site: &CallSite, key: &str, outcome: Result<Value, Value>, context: &Arc<crate::kernel::viewer_dispatch::RunContext>) {
        let failed = outcome.is_err();
        match crate::resumable::substrate_completion_event(site, key, outcome) {
            Some((event, payload)) => self.dispatch_completion(message, site, key, Routed { event, payload, failed }, context),
            None => {
                if failed {
                    self.release_stream_requester(key);
                }
                self.end_unrouted(message, site, key)
            }
        }
    }

    /// A call's last outcome took no declared route (a send with only a failure route that succeeded): no event comes,
    /// so the ask is over. It is answered, and its keyed record ends as an ended stream's does, so the row it held is
    /// checked for quiet (EXEC-STEP-1b) and a retired store frame lets its driver go (EXEC-STORE-4). A stream still
    /// open keeps its ask: its later items are still to come.
    fn end_unrouted(&self, message: &crate::kernel::Turn<'_>, site: &CallSite, key: &str) {
        let requester = {
            let requesters = self.requesters.lock();
            match requesters.get(key) {
                Some((_, true, _)) => None,
                Some((requester, false, _)) => Some(Arc::clone(requester)),
                None => Some(Arc::new(Requester::default())),
            }
        };
        self.answer_unrouted(key);
        let Some(requester) = requester else { return };
        self.requesters.lock().remove(key);
        let Some(kernel) = self.owner_turn() else { return };
        let requester = program_wide_requester(&kernel, site, requester);
        if requester.session().is_some_and(|session| kernel.session_ended(session)) {
            return;
        }
        if let Err(error) = message.carrying(kernel.host_turn(requester.session())).end_keyed_ask(&site.trait_name, &site.entity_id, key) {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, key, error = %error, "a keyed call whose outcome took no route could not settle its row");
        }
    }

    /// A stream that failed with no failure route has no later item: its requester goes with it, as with `ended`.
    fn release_stream_requester(&self, key: &str) {
        let mut requesters = self.requesters.lock();
        if requesters.get(key).is_some_and(|(_, stream, _)| *stream) {
            requesters.remove(key);
        }
    }

    /// A store driver's ask whose outcome takes no declared route is still answered: its call never waits on it.
    fn answer_unrouted(&self, key: &str) {
        let Some(kernel) = self.kernel.upgrade() else { return };
        let frame = {
            let mut requesters = self.requesters.lock();
            let booked = requesters.get(key).is_some_and(|(requester, stream, _)| !*stream && requester.store_call.is_some());
            if booked { requesters.remove(key).and_then(|(requester, _, _)| requester.store_call.clone()) } else { None }
        };
        if let Some(frame) = frame {
            drop(kernel.owner_pool().frame_call(&frame).map(|call| call.booked(key)));
        }
    }

    fn ended_now(&self, message: &crate::kernel::Turn<'_>, site: &CallSite, key: &str) {
        let Some(kernel) = self.owner_turn() else { return };
        let requester = self.requesters.lock().remove(key).map(|(requester, _, _)| requester).unwrap_or_default();
        let _work = requester.store_call.as_ref().and_then(|frame| kernel.owner_pool().frame_call(frame)).map(|call| call.booked(key));
        let requester = program_wide_requester(&kernel, site, requester);
        if requester.session().is_some_and(|session| kernel.session_ended(session)) {
            return;
        }
        if let Err(error) = message.carrying(kernel.host_turn(requester.session())).end_keyed_ask(&site.trait_name, &site.entity_id, key) {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, key, error = %error, "a keyed call that ended with no route could not settle its row");
        }
    }
}

/// Whether an open ask of `requester` keeps `session` alive: one made in that session, or one a program-session step made
/// for that session's viewer (EXEC-FIELD-3), whose completion reads that session's identity as `@user`.
fn in_lineage(parked: &ParkedCompletion, lineage: &Arc<crate::kernel::mount_barrier::MountLineage>) -> bool {
    parked.requester.lineage.as_ref().is_some_and(|own| Arc::ptr_eq(own, lineage))
}

/// Whether the session `requester` was made in waits for its ask and ends it: not a subscription whose items run in the
/// program session, a program-wide trait's or a scheduled row's (EXEC-DIST-9).
fn sessions_own(requester: &Requester) -> bool {
    !(requester.subscription && requester.program_runs)
}

fn holds_session(requester: &Requester, session: &str) -> bool {
    requester.session() == Some(session) || requester.asker() == Some(session)
}

/// A completion of an ask a program-session step made, routed to a trait mounted only on a `boot` endpoint, runs in the
/// program session, its one instance's session, whatever session it worked for; the asking client still receives its
/// result. A viewer's own step's ask completes in that viewer's session (EXEC-DIST-9, G-ORBITAL-CORE-236).
fn program_wide_requester(kernel: &RuntimeKernel, site: &CallSite, requester: Arc<Requester>) -> Arc<Requester> {
    let Some(context) = kernel.program_wide_context(site, &requester.context) else { return requester };
    Arc::new(Requester { context, ..(*requester).clone() })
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
                    raw = match answered_in_place(&|request| self.answer.answer(&crate::kernel::Answering::outside(), request), &IoRequest::Os { op, args, key: None, site: None, principal: None, orbital: None }) {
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
    fn dispatch_completion(&self, message: &crate::kernel::Turn<'_>, site: &CallSite, key: &str, routed: Routed, context: &Arc<crate::kernel::viewer_dispatch::RunContext>) {
        let Routed { event, payload, failed } = routed;
        // A completion that outlives its kernel has nothing to dispatch into.
        let Some(kernel) = self.owner_turn() else { return };
        let (requester, ticket, _running) = self.requester_of(key, context, failed);
        // Answered once this completion has run, whatever it did: the last of a parked call's work ends the call.
        let _work = requester.store_call.as_ref().and_then(|frame| kernel.owner_pool().frame_call(frame)).map(|call| call.booked(key));
        let requester = program_wide_requester(&kernel, site, requester);
        // A session that ended owns nothing to step: its completion is dropped, as a message to an ended owner is.
        if requester.session().is_some_and(|session| kernel.session_ended(session)) {
            tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %site.trait_name, key, session = ?requester.session(), "completion:session-ended");
            kernel.release_refused(site, key, &event);
            return;
        }
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %site.trait_name, key, session = ?requester.session(), asker = ?requester.asker(), "completion requester");
        // A store driver's work is awaited by the call of the dispatch that asked it, so it is never held for a runner.
        let store_leg_work = requester.store_call.is_some();
        let ticket = {
            let mut held = self.parked.lock();
            match (store_leg_work, held.as_mut()) {
                (false, Some(parked)) => {
                    tracing::debug!(key, trait_name = %site.trait_name, event = %event, "completion:parked");
                    let lineage = requester.lineage.clone();
                    let session = requester.session_held();
                    let counted = lineage.as_ref().map(|lineage| Arc::new(lineage.hold_completion()));
                    let completion = ParkedCompletion { site: site.clone(), key: key.to_string(), event, payload, failed, requester, ticket: ticket.map(Arc::new), held: counted };
                    parked.push(HeldRun { run: self.next_run(), what: HeldWork::Completion { parked: Box::new(completion), offered: false } });
                    drop(held);
                    // A session that ended since the check above had its release run before this was held.
                    if let Some(session) = session.filter(|session| kernel.session_ended(session)) {
                        self.release_parked_of(&session);
                    }
                    super::stream_pump::wake_streams();
                    if let Some(lineage) = lineage {
                        lineage.notify();
                    }
                    return;
                }
                _ => ticket,
            }
        };
        let _ticket = ticket;
        // It resumes in the context of the run that made the ask (EXEC-FIELD-3): its session, asker, who it steps as,
        // whether it was a program step, on the seam, or detached, whoever the session is signed in as now.
        let turn = message.carrying(kernel.requester_turn(&requester));
        let _context = turn.enter_context(&requester.context);
        let scope = self.scope(requester.clone());
        // A completion is its owner's mailbox message (P-058 L3): the route is driven on that owner's turns and parks on the
        // calls it waits on.
        if let Some(refused) = kernel.refused_route(site, key, &event) {
            (self.done)(site, &event, &payload, requester.client_id.as_deref(), Err(refused));
            return;
        }
        let Some(runner) = self.me.get().and_then(std::sync::Weak::upgrade) else { return };
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = runner;
        let route = match turn.begin_route(site, event.clone(), payload.clone(), failed) {
            Ok(route) => route,
            Err(refused) => {
                kernel.release_refused(site, key, &event);
                (self.done)(site, &event, &payload, requester.client_id.as_deref(), Err(refused));
                return;
            }
        };
        let end = crate::kernel::process_drive::RouteReply {
            site: site.clone(),
            key: key.to_string(),
            route,
            context: Arc::clone(&requester.context),
            client_id: requester.client_id.clone(),
            frame: requester.store_call.clone(),
            _ticket,
            _work,
        };
        let scope = Box::new(SinkScope { scope, answer: Arc::clone(&self.answer) });
        kernel.drive_route(message, &runner, scope, end);
    }
}

#[cfg(test)]
pub(crate) struct Answers<F>(F);

#[cfg(test)]
impl<F: Fn(&crate::kernel::Answering, &IoRequest) -> IoAnswer + Send + Sync> CompletionAnswerer for Answers<F> {
    fn answer(&self, ask: &crate::kernel::Answering, request: &IoRequest) -> IoAnswer {
        (self.0)(ask, request)
    }

    fn start_later(&self, _: &RuntimeKernel, ask: &crate::kernel::Answering, request: &IoRequest, done: crate::resumable::LaterDone) {
        request.start_later_work(ask, done, |request, done| done((self.0)(ask, request)));
    }
}

#[cfg(test)]
pub(crate) fn answers<F: Fn(&crate::kernel::Answering, &IoRequest) -> IoAnswer + Send + Sync + 'static>(answer: F) -> Arc<dyn CompletionAnswerer> {
    Arc::new(Answers(answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoScope;

    impl crate::kernel::owners::CallerScope for NoScope {}

    fn served_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>) {
        use crate::entity_source::{EntitySource, InMemoryEntityCache};
        let schema = from_json_value(&serde_json::json!({ "name": "legs", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "RowsHttp", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } },
                { "name": "RowsPage", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsHttp" }] },
                { "name": "Front", "path": "/", "traits": [{ "ref": "RowsPage" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let sink = Arc::new(KernelCompletionSink::new(
            kernel.clone(),
            native,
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

    fn page_site() -> CallSite {
        CallSite { trait_name: "RowsPage".to_string(), ..rows_site() }
    }

    fn receiver_booked_for(sink: &KernelCompletionSink, asking: Requester, site: CallSite) -> Option<crate::kernel::process::ProcessId> {
        let scope = sink.scope(Arc::new(asking));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask_at("k", Some(site)));
        sink.requesters.lock().get("k").and_then(|(requester, _, _)| requester.receiver.clone())
    }

    #[test]
    fn a_program_session_step_for_a_viewer_keeps_its_session_trait_completion_in_the_program() {
        let (sink, _kernel) = served_sink();
        assert_eq!(receiver_booked_for(&sink, requester(None, Some("tab-a")), page_site()), Some(crate::kernel::process::ProcessId::Program));
    }

    #[test]
    fn control_a_viewers_session_trait_completion_goes_to_that_viewer() {
        let (sink, _kernel) = served_sink();
        assert_eq!(receiver_booked_for(&sink, requester(Some("tab-a"), None), page_site()), Some(crate::kernel::process::ProcessId::part("tab-a", "RowsPage")));
    }

    fn recv_ask(key: &str) -> IoRequest {
        recv_ask_at(key, None)
    }

    fn recv_ask_at(key: &str, site: Option<CallSite>) -> IoRequest {
        IoRequest::Os { op: orbital_core_base::os::OsOp::Recv, args: vec![Value::Number(3.0), Value::Number(16.0)], key: Some(key.to_string()), site, principal: None, orbital: None }
    }

    fn asked(sink: &KernelCompletionSink, key: &str) -> bool {
        !sink.kernel.upgrade().is_some_and(|kernel| kernel.keyed_open_anywhere(key))
    }

    fn program_dispatch_ask(key: Option<&str>) -> IoRequest {
        let site = key.map(|_| CallSite { emit: CallRoutes { success: Some("DONE".to_string()), ..CallRoutes::default() }, ..rows_site() });
        IoRequest::Substrate { op: "program/dispatch".to_string(), args: Vec::new(), key: key.map(str::to_string), site, asker: crate::resumable::Asker::default() }
    }

    fn asker_the_host_saw(scope: &DispatchScope, request: &IoRequest) -> crate::resumable::Asker {
        let seen = std::sync::Mutex::new(None);
        scope.answer(&|request| {
            if let IoRequest::Substrate { asker, .. } = request {
                *seen.lock().unwrap() = Some(asker.clone());
            }
            IoAnswer::ServiceDeferred
        }, request);
        seen.into_inner().unwrap().expect("the host was asked")
    }

    // P-058 step 11 W9: the host answering a substrate ask is told, on the ask, the tab and route mount of the dispatch
    // that asked, so work it begins for the ask runs for them without reading its own thread.
    #[test]
    fn a_substrate_ask_carries_the_asking_dispatchs_tab_and_mount_to_its_host() {
        let (sink, _kernel) = served_sink();
        let lineage = Arc::new(crate::kernel::mount_barrier::MountLineage::default());
        let scope = sink.begin_dispatch_in(Some("tab-a"), Some(lineage.clone()));
        for request in [program_dispatch_ask(None), program_dispatch_ask(Some("k-1"))] {
            let asker = asker_the_host_saw(&scope, &request);
            assert_eq!(asker.client(), Some("tab-a"), "{request:?}");
            assert!(asker.lineage().is_some_and(|seen| Arc::ptr_eq(seen, &lineage)), "{request:?}");
        }
    }

    // Control: an ask from a dispatch serving no tab outside any route mount carries neither.
    #[test]
    fn control_a_substrate_ask_from_a_dispatch_with_no_tab_carries_none() {
        let (sink, _kernel) = served_sink();
        let scope = sink.begin_dispatch_in(None, None);
        let asker = asker_the_host_saw(&scope, &program_dispatch_ask(None));
        assert_eq!((asker.client(), asker.lineage().is_some()), (None, false));
    }

    // EXEC-STORE-4: a store call's ask books no gate on the dispatch that asked it: its completion waits in the frame's
    // mailbox behind the pass that asked, never on a dispatch's end.
    #[test]
    fn a_store_calls_ask_books_no_gate_on_the_asking_dispatch() {
        let (sink, kernel) = served_sink();
        kernel.open_store_call_for_test("store-9");
        let scope = sink.scope(Arc::new(Requester::default()));
        let answer = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask_at("k", Some(rows_site())));
        assert!(matches!(answer, IoAnswer::ServiceDeferred));
        assert!(!kernel.keyed_open_anywhere("k"));
        assert!(asked(&sink, "k"));
    }

    #[test]
    fn control_an_ask_outside_a_store_leg_is_released_with_its_dispatch() {
        let (sink, _kernel) = served_sink();
        let scope = sink.scope(Arc::new(Requester::default()));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask("k"));
        assert!(!asked(&sink, "k"));
        drop(scope);
        assert!(asked(&sink, "k"));
    }

    // EXEC-STORE-4: a store driver's deferred ask belongs to the driver's frame: it reads no viewer, holds no lineage
    // ticket, and its completion runs on the row kernel the frame's key chose, never the asking session's kernel.
    #[test]
    fn a_store_calls_ask_is_booked_as_the_drivers_work_not_the_asking_viewers() {
        let (sink, kernel) = served_sink();
        kernel.open_store_call_for_test("store-9");
        let viewer = Requester { client_id: Some("tab".to_string()), ..requester(Some("tab-a"), None) };
        let scope = sink.scope(Arc::new(viewer));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask_at("k", Some(rows_site())));
        let booked = sink.requesters.lock().get("k").map(|(requester, _, ticket)| (Arc::clone(requester), ticket.is_some())).expect("the ask is booked");
        assert_eq!(booked.0.store_call.as_deref(), Some("store-9"));
        assert_eq!((booked.0.session(), booked.0.asker(), booked.0.client_id.as_deref(), booked.1), (None, None, None, false));
        let ran_on = sink.owner_kernel("k").unwrap();
        assert_eq!(ran_on, crate::kernel::process::ProcessId::store_call("store-9"), "a store call's completion runs as its frame");
        let viewers = kernel.viewer_owner("tab-a").expect("a served program has session kernels");
        assert_ne!(ran_on, viewers, "a store call's completion runs as the asking session");
    }

    #[test]
    fn control_the_same_ask_outside_a_store_call_keeps_the_asking_viewer() {
        let (sink, _kernel) = served_sink();
        let viewer = Requester { client_id: Some("tab".to_string()), ..requester(Some("tab-a"), None) };
        let scope = sink.scope(Arc::new(viewer));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask_at("k", Some(rows_site())));
        let booked = sink.requesters.lock().get("k").map(|(requester, _, _)| Arc::clone(requester)).expect("the ask is booked");
        assert_eq!(booked.store_call, None);
        assert_eq!(booked.client_id.as_deref(), Some("tab"));
    }

    #[test]
    fn a_program_wide_stream_is_not_the_asking_sessions_work() {
        // `RowsHttp` is boot-only, one program-wide instance; `RowsPage` is the session's own.
        for (site, owns) in [(rows_site(), false), (page_site(), true)] {
            let (sink, _kernel) = served_sink();
            let scope = sink.scope(Arc::new(requester(Some("tab-a"), None)));
            let listen = IoRequest::Os { op: orbital_core_base::os::OsOp::TcpListen, args: Vec::new(), key: Some("k".to_string()), site: Some(site), principal: None, orbital: None };
            let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &listen);
            assert_eq!(sink.session_pending("tab-a", &["k".to_string()]), owns);
            assert_eq!(!sink.keys_of_session("tab-a").is_empty(), owns);
        }
    }

    #[test]
    fn a_booking_that_named_no_receiver_gives_its_completion_none() {
        let (sink, _kernel) = served_sink();
        sink.requesters.lock().insert("k".to_string(), (Arc::new(Requester::default()), false, None));
        assert_eq!(sink.owner_kernel("k"), None);
    }

    // The ask is booked before the host sees it, so an answer the host mails resolves its owner from the booked requester:
    // a viewer's ask on its session's instance completes on that viewer's process. `RowsHttp` is boot-only, one
    // program-wide instance, so its completion is the program's whoever asked.
    #[test]
    fn a_completion_mailed_while_its_ask_is_being_answered_resolves_to_the_instances_owner() {
        let (sink, _kernel) = served_sink();
        let viewer = Requester { client_id: Some("tab".to_string()), ..requester(Some("tab-a"), None) };
        let scope = sink.scope(Arc::new(viewer));
        let seen = std::cell::RefCell::new(None);
        let _ = scope.answer(
            &|_: &IoRequest| {
                *seen.borrow_mut() = Some(sink.owner_kernel("k"));
                IoAnswer::ServiceDeferred
            },
            &recv_ask_at("k", Some(page_site())),
        );
        let during = seen.into_inner().expect("the host answered").expect("an owner resolved");
        assert_eq!(Some(during), Some(crate::kernel::process::ProcessId::part("tab-a", "RowsPage")));
        assert_eq!(receiver_booked_for(&sink, requester(Some("tab-a"), None), rows_site()), Some(crate::kernel::process::ProcessId::Program));
    }

    // G-ORBITAL-CORE-307: a completion whose ask was never booked is refused and counted, never delivered to a receiver
    // worked out when it lands.
    #[test]
    fn a_completion_for_a_key_nobody_booked_is_refused_and_counted() {
        let (sink, kernel) = served_sink();
        assert_eq!(sink.owner_kernel("unbooked"), None);
        let before = kernel.keyed_parks.completions_dropped();
        sink.complete(&rows_site(), "unbooked", Ok(Value::Null));
        assert_eq!(kernel.keyed_parks.completions_dropped(), before + 1, "the unbooked completion is dropped, not delivered");
    }

    #[test]
    fn control_a_booked_completion_is_not_counted_as_dropped() {
        let (sink, kernel) = served_sink();
        let scope = sink.scope(Arc::new(Requester { client_id: Some("tab".to_string()), ..requester(Some("tab-a"), None) }));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask_at("k", Some(rows_site())));
        assert!(sink.owner_kernel("k").is_some(), "a booked ask names its receiver");
        let before = kernel.keyed_parks.completions_dropped();
        sink.complete(&rows_site(), "k", Ok(Value::Null));
        assert_eq!(kernel.keyed_parks.completions_dropped(), before);
    }

    #[test]
    fn a_completion_goes_to_the_receiver_its_booking_named_not_to_one_worked_out_when_it_lands() {
        use crate::kernel::process::ProcessId;
        let (sink, _kernel) = served_sink();
        let booked = Requester { receiver: Some(ProcessId::viewer("tab-z")), ..Requester::default() };
        sink.requesters.lock().insert("k".to_string(), (Arc::new(booked), false, None));
        assert_eq!(sink.owner_kernel("k"), Some(ProcessId::viewer("tab-z")));
    }

    #[test]
    fn a_booking_stores_the_receiver_its_site_and_viewer_name_and_a_rebooking_replaces_it() {
        let (sink, _kernel) = served_sink();
        let viewer = Requester { client_id: Some("tab".to_string()), ..requester(Some("tab-a"), None) };
        let scope = sink.scope(Arc::new(viewer));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask_at("k", Some(page_site())));
        let first = sink.requesters.lock().get("k").map(|(requester, _, _)| requester.receiver.clone()).expect("the ask is booked");
        assert_eq!(first, Some(crate::kernel::process::ProcessId::part("tab-a", "RowsPage")));
        let program = sink.scope(Arc::new(Requester::default()));
        let _ = program.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask_at("k", Some(page_site())));
        let second = sink.requesters.lock().get("k").map(|(requester, _, _)| requester.receiver.clone()).expect("the ask is booked");
        assert_eq!(second, Some(crate::kernel::process::ProcessId::Program), "the key's one entry names the latest booking's receiver");
    }

    #[test]
    fn a_booked_requesters_completion_runs_in_the_context_it_was_mailed_with() {
        use crate::kernel::viewer_dispatch::RunContext;
        let (sink, _kernel) = served_sink();
        let booked = Requester { client_id: Some("tab".to_string()), ..requester(Some("tab-a"), None) };
        sink.requesters.lock().insert("k".to_string(), (Arc::new(booked), false, None));
        let mailed = Arc::new(RunContext::unit(Some(Arc::from("tab-b")), Some(Arc::from("ana")), None, false, false).stamped(7.0, Some("ar".to_string())));
        let (requester, _, _) = sink.requester_of("k", &mailed, false);
        assert!(Arc::ptr_eq(&requester.context, &mailed));
        assert_eq!((requester.session(), requester.asker(), requester.context.locale().cloned(), requester.context.now()), (Some("tab-b"), Some("ana"), Some("ar".to_string()), Some(7.0)));
        assert_eq!(requester.client_id.as_deref(), Some("tab"), "who the answer is for is the booking's");
    }

    #[test]
    fn control_a_completion_mailed_with_its_bookings_own_context_runs_as_booked() {
        let (sink, _kernel) = served_sink();
        let booked = Arc::new(requester(Some("tab-a"), None));
        sink.requesters.lock().insert("k".to_string(), (Arc::clone(&booked), false, None));
        let (requester, _, _) = sink.requester_of("k", &booked.context, false);
        assert!(Arc::ptr_eq(&requester, &booked));
    }

    #[test]
    fn control_a_completion_with_no_booked_requester_runs_detached_whatever_it_was_mailed_with() {
        use crate::kernel::viewer_dispatch::RunContext;
        let (sink, _kernel) = served_sink();
        let mailed = Arc::new(RunContext::at_boundary(Some(Arc::from("tab-b"))).stamped(3.0, None));
        let (requester, ticket, _) = sink.requester_of("unbooked", &mailed, false);
        assert!(!Arc::ptr_eq(&requester.context, &mailed));
        assert!(requester.store_call.is_none() && ticket.is_none());
    }

    fn opened_ago(sink: &KernelCompletionSink, key: &str, ms: f64) {
        sink.opened.lock().get_mut(key).expect("the ask's open time is booked").0 -= ms;
    }

    #[test]
    fn a_deferred_keyed_ask_is_open_with_its_age_until_its_booking_ends() {
        let (sink, _kernel) = served_sink();
        let scope = sink.scope(Arc::new(Requester::default()));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask("k"));
        drop(scope);
        assert_eq!(sink.open_keyed_asks().0, 1);
        opened_ago(&sink, "k", 500.0);
        let (open, oldest) = sink.open_keyed_asks();
        assert_eq!(open, 1);
        assert!((500..crate::kernel::store_park::OPEN_CALL_REPORT_MS as usize).contains(&oldest), "{oldest}");
        sink.cancelled("k");
        assert_eq!(sink.open_keyed_asks(), (0, 0));
        assert!(sink.opened.lock().is_empty(), "an ended booking's open time is dropped");
    }

    #[test]
    fn a_keyed_ask_open_past_the_report_age_is_reported_once_and_stays_booked() {
        let (sink, _kernel) = served_sink();
        let scope = sink.scope(Arc::new(Requester::default()));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::ServiceDeferred, &recv_ask("k"));
        opened_ago(&sink, "k", crate::kernel::store_park::OPEN_CALL_REPORT_MS);
        assert!(sink.open_keyed_asks().1 >= crate::kernel::store_park::OPEN_CALL_REPORT_MS as usize);
        assert_eq!(sink.opened.lock().get("k").map(|(_, reported)| *reported), Some(true));
        assert!(sink.requesters.lock().contains_key("k"), "a report ends nothing");
    }

    #[test]
    fn control_a_stream_or_an_answered_ask_is_no_open_keyed_ask() {
        let (sink, _kernel) = served_sink();
        assert_eq!(sink.open_keyed_asks(), (0, 0));
        sink.requesters.lock().insert("s".to_string(), (Arc::new(Requester::default()), true, None));
        let scope = sink.scope(Arc::new(Requester::default()));
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::Os(Ok(Value::Null.into())), &recv_ask("k"));
        assert_eq!(sink.open_keyed_asks(), (0, 0));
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
            kernel: std::sync::Weak::new(),
            ended: Arc::default(),
            requester: Arc::new(Requester { client_id: Some("c".to_string()), ..requester(session, asker) }),
            requesters: Default::default(),
            opened: Default::default(),
            ends: true,
            handle: Arc::new(NoScope),
        }
    }

    // EXEC-FIELD-3: a completion stepping in the program session for a viewer's ask reads that viewer; an ask it makes
    // in turn (the next read of a stream) keeps that viewer as who asked, so @user never falls to the anonymous viewer.
    #[test]
    fn an_ask_a_program_session_completion_makes_for_a_viewer_keeps_that_viewer_as_who_asked() {
        let key = crate::resumable::host_call_key(None, "T", "row", "k");
        let next = scope_of(None, Some("viewer-1")).requester_of_ask(&key, None);
        assert_eq!(next.session(), None);
        assert_eq!(next.asker(), Some("viewer-1"));
    }

    #[test]
    fn control_a_program_session_ask_no_viewer_asked_for_has_no_asker() {
        let key = crate::resumable::host_call_key(None, "T", "row", "k");
        assert_eq!(scope_of(None, None).requester_of_ask(&key, None).asker(), None);
    }

    #[test]
    fn control_a_program_session_ask_made_in_a_viewer_dispatch_reads_that_viewer() {
        let key = crate::resumable::host_call_key(None, "T", "row", "k");
        assert_eq!(scope_of(Some("viewer-2"), None).requester_of_ask(&key, None).asker(), Some("viewer-2"));
    }

    #[test]
    fn control_a_viewer_session_ask_runs_in_that_session_with_no_asker() {
        let key = crate::resumable::host_call_key(Some("viewer-3"), "T", "row", "k");
        let next = scope_of(Some("viewer-3"), None).requester_of_ask(&key, None);
        assert_eq!(next.session(), Some("viewer-3"));
        assert_eq!(next.asker(), None);
    }

    // G-CROSS-922: a store driver steps with no viewer (EXEC-STORE-4). Were its completions to step for the viewer whose
    // request asked, a stale @user would be re-read through the very read the driver is answering, and wait on itself.
    #[test]
    fn a_store_legs_ask_made_in_a_viewer_dispatch_has_no_asker() {
        let key = crate::resumable::host_call_key(None, "RowsHttp", "store-9", "send");
        let next = scope_of(Some("viewer-4"), None).requester_of_ask(&key, Some("store-9".to_string()));
        assert_eq!(next.session(), None);
        assert_eq!(next.asker(), None);
        assert_eq!(next.store_call.as_deref(), Some("store-9"));
    }

    #[test]
    fn edge_a_store_legs_ask_made_by_a_completion_stepping_for_a_viewer_has_no_asker() {
        let key = crate::resumable::host_call_key(None, "RowsHttp", "store-9", "read");
        let mut scope = scope_of(None, Some("viewer-5"));
        scope.requester = Arc::new(Requester { store_call: Some("store-9".to_string()), ..(*scope.requester).clone() });
        assert_eq!(scope.requester_of_ask(&key, Some("store-9".to_string())).asker(), None);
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
        assert_eq!(next.session(), Some("tab-1"));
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
        Requester { context: Arc::new(crate::kernel::viewer_dispatch::RunContext::unit(session.map(Arc::from), asker.map(Arc::from), None, false, false)), ..Requester::default() }
    }

    #[test]
    fn a_program_wide_requester_keeps_its_askers_operation() {
        let (_sink, kernel) = served_sink();
        let op = kernel.mint_op();
        let context = crate::kernel::viewer_dispatch::RunContext::unit(Some(Arc::from("tab-a")), None, None, false, false).with_op(Some(op));
        let asked = Arc::new(Requester { context: Arc::new(context), ..requester(None, None) });
        let completing = program_wide_requester(&kernel, &rows_site(), asked);
        assert_eq!((completing.session(), completing.context.op()), (None, Some(op)));
    }

    fn held_for(session: &str) -> ParkedCompletion {
        ParkedCompletion { site: rows_site(), key: format!("k-{session}"), event: "DONE".to_string(), payload: Value::Null, failed: false, requester: Arc::new(Requester::for_client(session)), ticket: None, held: None }
    }

    fn held_after_ana_ends() -> Vec<String> {
        let (sink, kernel) = served_sink();
        sink.park_completions();
        sink.parked.lock().as_mut().expect("parking").extend(["ana", "ben"].map(|session| HeldRun { run: sink.next_run(), what: HeldWork::Completion { parked: Box::new(held_for(session)), offered: false } }));
        kernel.set_session_pending(Arc::new(OsSessionPending::new(crate::os_host::OsHandles::default().completions.clone(), sink.clone())));
        kernel.free_session("ana");
        // The end runs in the session's owner turn (EXEC-CONC-11): a second end queued behind it answers once it has run.
        kernel.post_end_session("ana", None).expect("served").wait_for(std::time::Duration::from_secs(5)).expect("ana's end ran");
        take_offered(&sink).into_iter().map(|held| held.key).collect()
    }

    /// Every held completion, offered and then taken as a `.lolo` kernel begins it, in arrival order.
    fn take_offered(sink: &KernelCompletionSink) -> Vec<ParkedCompletion> {
        sink.offered_runs()
            .iter()
            .filter_map(|offered| offered.get("run").and_then(|run| run.as_str()))
            .filter_map(|run| match sink.take_held(run)? {
                TakenRun::Completion(parked) => Some(*parked),
                TakenRun::Tick { .. } => None,
            })
            .collect()
    }

    fn offered_order(held: Vec<HeldWork>) -> (Vec<String>, Vec<String>) {
        let (sink, _kernel) = served_sink();
        sink.park_completions();
        let held: Vec<HeldRun> = held.into_iter().map(|what| HeldRun { run: sink.next_run(), what }).collect();
        let arrived = held.iter().map(|held| held.run.clone()).collect();
        sink.parked.lock().as_mut().expect("parking").extend(held);
        let offered = sink.offered_runs().iter().filter_map(|run| run.get("run").and_then(|run| run.as_str()).map(str::to_string)).collect();
        (offered, arrived)
    }

    fn held_tick() -> HeldWork {
        HeldWork::Tick { trait_name: "Pulse".to_string(), tick: "beat".to_string(), op: None }
    }

    #[test]
    fn held_runs_are_offered_in_arrival_order() {
        let completion = |session| HeldWork::Completion { parked: Box::new(held_for(session)), offered: false };
        let (offered, arrived) = offered_order(vec![completion("ana"), held_tick(), completion("ben")]);
        assert_eq!(offered, arrived);
    }

    #[test]
    fn control_held_ticks_alone_are_offered_in_arrival_order() {
        let (offered, arrived) = offered_order(vec![held_tick(), held_tick()]);
        assert_eq!(offered, arrived);
    }

    fn settled_after_a_held_completion_drops(other_still_running: bool) -> bool {
        let lineage = Arc::new(crate::kernel::mount_barrier::MountLineage::default());
        let running = other_still_running.then(|| lineage.ticket());
        let parked = ParkedCompletion { ticket: Some(Arc::new(lineage.ticket())), held: Some(Arc::new(lineage.hold_completion())), ..held_for("ana") };
        let (fired, heard) = std::sync::mpsc::channel();
        lineage.when(crate::kernel::mount_barrier::Until::OpenAtMostHeld, Box::new(move || {
            let _ = fired.send(());
        }));
        drop(parked);
        let settled = heard.try_recv().is_ok();
        drop(running);
        settled
    }

    #[test]
    fn a_dropped_held_completion_never_counts_a_running_ticket_as_held() {
        assert!(!settled_after_a_held_completion_drops(true));
    }

    #[test]
    fn control_a_dropped_held_completion_with_nothing_else_running_settles() {
        assert!(settled_after_a_held_completion_drops(false));
    }

    #[test]
    fn a_session_end_releases_its_held_runs() {
        assert!(!held_after_ana_ends().contains(&"k-ana".to_string()));
    }

    #[test]
    fn control_another_sessions_held_runs_stay() {
        assert!(held_after_ana_ends().contains(&"k-ben".to_string()));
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

    struct MarkedAsks;

    impl crate::kernel::process_drive::AskScope for MarkedAsks {
        fn answer(&self, _: &RuntimeKernel, _: &crate::kernel::Answering, _: &IoRequest) -> IoAnswer {
            IoAnswer::Substrate(Ok(Value::Bool(false)))
        }

        fn start_later(&self, kernel: &RuntimeKernel, ask: &crate::kernel::Answering, request: &IoRequest, done: crate::resumable::LaterDone) {
            done(self.answer(kernel, ask, request));
        }
    }

    struct ForeignCaller(bool);

    impl crate::kernel::owners::CallerScope for ForeignCaller {
        fn ask_scope(&self) -> Option<Box<dyn crate::kernel::process_drive::AskScope>> {
            self.0.then(|| Box::new(MarkedAsks) as Box<dyn crate::kernel::process_drive::AskScope>)
        }
    }

    fn foreign_answer(scoped: bool) -> IoAnswer {
        use crate::kernel::owners::OwnerRunner;
        let (sink, kernel) = served_sink();
        let handle: crate::kernel::owners::HostHandle = Arc::new(ForeignCaller(scoped));
        let ask = crate::kernel::Answering::outside();
        let request = IoRequest::Substrate { op: "audio/clock".to_string(), args: Vec::new(), key: None, site: None, asker: Default::default() };
        OwnerRunner::scope(sink.as_ref(), crate::kernel::process_drive::AskScopeOf::Caller(Some(&handle))).answer(&kernel, &ask, &request)
    }

    #[test]
    fn a_foreign_callers_unit_is_answered_in_that_callers_scope() {
        assert!(matches!(foreign_answer(true), IoAnswer::Substrate(Ok(Value::Bool(false)))));
    }

    #[test]
    fn control_a_foreign_caller_with_no_scope_is_answered_by_the_sink() {
        assert!(!matches!(foreign_answer(false), IoAnswer::Substrate(Ok(Value::Bool(false)))));
    }

    #[test]
    fn a_result_fires_the_success_route_with_the_result_and_the_key() {
        let (event, payload) =
            completion_event(&site(Some("OK"), Some("BAD")), "k1", Ok(exited(3.0)))
                .expect("routed");
        assert_eq!(event, "OK");
        assert_eq!(payload.get_path("value.code").as_deref(), Some(&Value::Number(3.0)));
        assert_eq!(
            payload.get_path("key").as_deref(),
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
            payload.get_path("kind").as_deref(),
            Some(&Value::string("closed"))
        );
        assert_eq!(
            payload.get_path("key").as_deref(),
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
        let os = OsHost {
            grants: &grants,
            handles: &handles,
            secrets: None,
        };
        let host = PortHost {
            secrets: &NoSecrets,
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
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::new(crate::support::THREADS),
        );
        kernel.register_schema(schema).expect("register");
        let answer: Arc<dyn CompletionAnswerer> = answers(|_: &_, request| match request {
            IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
            _ => IoAnswer::Service(Err("no host".to_string())),
        });
        let (finished, ran) = std::sync::mpsc::channel();
        let finished = Mutex::new(finished);
        let done: Arc<CompletionDone> =
            Arc::new(move |_, _, _, _, result| {
                assert!(result.is_ok(), "{result:?}");
                let _ = finished.lock().send(());
            });
        let sink = attach(KernelCompletionSink::new(kernel.clone(), answer, done));
        let mut at_row = site(Some("OK"), None);
        at_row.trait_name = "Host".to_string();
        at_row.entity_id = "row-7".to_string();
        book(&sink, "k", &at_row, None);
        sink.complete(&at_row, "k", Ok(exited(0.0)));
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
        assert_eq!(kernel.program_turn().snapshot_trait("Host", Some("row-7")).state, "done");
        assert_ne!(
            kernel.program_turn().snapshot_trait("Host", None).state,
            "done",
            "control: the singleton frame is untouched"
        );
        let mut at_singleton = site(Some("OK"), None);
        at_singleton.trait_name = "Host".to_string();
        book(&sink, "k2", &at_singleton, None);
        sink.complete(&at_singleton, "k2", Ok(exited(0.0)));
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the singleton completion ran");
        assert_eq!(
            kernel.program_turn().snapshot_trait("Host", None).state,
            "done",
            "control: an id-less call addresses the singleton"
        );
    }

    /// The thread that ran a completion of a kernel made for the calling thread or for scheduler threads.
    fn completion_ran_on(calling_thread: bool) -> std::thread::ThreadId {
        let kernel = RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::support::config_on(calling_thread),
        );
        let answer: Arc<dyn CompletionAnswerer> = answers(|_: &_, _: &IoRequest| IoAnswer::Service(Err("no host".to_string())));
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, _, _, _, _| {
            let _ = told.lock().send(std::thread::current().id());
        });
        let sink = attach(KernelCompletionSink::new(kernel.clone(), answer, done));
        book(&sink, "k", &site(Some("KEPT"), None), None);
        sink.complete(&site(Some("KEPT"), None), "k", Ok(exited(0.0)));
        // The run reads its row first, answered from a worker: a host drives its lane until the completion has run.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            kernel.settle_host_work();
            match ran.recv_timeout(std::time::Duration::from_millis(5)) {
                Ok(thread) => return thread,
                Err(error) => assert!(std::time::Instant::now() < until, "the completion ran: {error}"),
            }
        }
    }

    // EXEC-CONC-2: the kernel's construction states the scheduler; its sink drains that and chooses none.
    #[test]
    fn a_sinks_completion_runs_on_the_calling_thread_its_kernel_was_made_for() {
        assert_eq!(completion_ran_on(true), std::thread::current().id());
    }

    #[test]
    fn control_a_sinks_completion_runs_on_a_scheduler_thread_for_a_kernel_made_for_them() {
        assert_ne!(completion_ran_on(false), std::thread::current().id());
    }

    /// A sink serving owners, as every host attaches it: its completions are mailbox messages.
    fn attach(sink: KernelCompletionSink) -> Arc<KernelCompletionSink> {
        let sink = Arc::new(sink);
        sink.clone().attached();
        sink
    }

    /// The kernel is returned so the test holds it: the sink only borrows it weakly.
    fn lone_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<String>) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::new(crate::support::THREADS),
        );
        let answer: Arc<dyn CompletionAnswerer> = answers(|_: &_, request: &IoRequest| match request {
            IoRequest::Clock => IoAnswer::Clock(Ok(0)),
            _ => IoAnswer::Service(Err("no host".to_string())),
        });
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, _, _| {
            let _ = told.lock().send(event.to_string());
        });
        (attach(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran)
    }

    #[test]
    fn a_finished_completion_frees_the_sessions_whose_expiry_passed() {
        let (sink, kernel, ran) = lone_sink();
        kernel.set_unconnected_session_expiry(Some(std::time::Duration::from_millis(20)));
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount sets the session up"));
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(!kernel.session_ended("ana"), "control: nothing frees it until work ends");
        let at = site(Some("OK"), None);
        book(&sink, "k", &at, None);
        sink.complete(&at, "k", Ok(exited(0.0)));
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(kernel.session_ended("ana"));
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
        let (_, kernel, ran) = lone_sink();
        drop(ran);
        let schema: orbital_core_base::schema::types::OrbitalSchema = from_json_value(&(serde_json::json!({
            "name": "Contract", "typeContractVersion": 1, "orbitals": [{
                "name": "C",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Sup", "linkedEntity": "Cell",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [
                            { "key": "DONE", "name": "Done", "payloadSchema": [{ "name": "value", "type": "object", "required": true, "properties": [{ "name": "need", "type": "string", "required": true }] }, { "name": "key", "type": "string" }] },
                            { "key": "BAD", "name": "Bad" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "DONE" },
                            { "from": "idle", "to": "idle", "event": "BAD" }]
                    } }]
            }]
        })))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let answer: Arc<dyn CompletionAnswerer> = answers(|_: &_, request| match request {
            IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
            _ => IoAnswer::Service(Err("no host".to_string())),
        });
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, _, result| {
            let _ = told.lock().send((event.to_string(), result.is_ok()));
        });
        (attach(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran)
    }

    #[test]
    fn a_success_payload_that_breaks_its_routes_contract_fires_the_failure_route_and_is_not_dropped() {
        let (sink, _kernel, ran) = contract_sink();
        book(&sink, "k", &site(Some("DONE"), Some("BAD")), None);
        sink.complete(&site(Some("DONE"), Some("BAD")), "k", Ok(Value::object(ValueMap::default())));
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the ask ended"), ("BAD".to_string(), true));
    }

    #[test]
    fn control_a_success_payload_that_keeps_its_routes_contract_fires_the_success_route() {
        let (sink, _kernel, ran) = contract_sink();
        let payload = Value::object(ValueMap::from_iter([("need".into(), Value::string("x".to_string()))]));
        book(&sink, "k", &site(Some("DONE"), Some("BAD")), None);
        sink.complete(&site(Some("DONE"), Some("BAD")), "k", Ok(payload));
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the ask ended"), ("DONE".to_string(), true));
    }

    #[test]
    fn edge_a_refused_success_with_no_failure_route_is_reported_refused_not_retried() {
        let (sink, _kernel, ran) = contract_sink();
        book(&sink, "k", &site(Some("DONE"), None), None);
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
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::new(crate::support::THREADS),
        );
        let answer: Arc<dyn CompletionAnswerer> = answers(|_: &_, _| IoAnswer::Service(Err("no host".to_string())));
        let (told, asked) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let seen = Arc::downgrade(&kernel);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, client_id, _| {
            let viewer = seen.upgrade().map(|k| match client_id { Some(client) => k.host_turn(Some(client)), None => k.program_turn() }.session_viewer().expect("the session's viewer"));
            let _ = told.lock().send((event.to_string(), client_id.map(str::to_string), viewer));
        });
        (attach(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, asked)
    }

    /// The anonymous viewer as a step reads it: stamped with the kernel's `roster` fact (these programs keep none).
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

    /// [`viewer`] as a step reads it once bound: stamped with the kernel's `roster` fact (these programs keep none).
    fn viewer_read(id: &str) -> Value {
        Value::object(ValueMap::from_iter([("id".into(), Value::String(id.to_string().into())), ("roster".into(), Value::Bool(false))]))
    }

    #[test]
    fn a_completion_runs_in_the_session_and_for_the_client_whose_dispatch_deferred_its_key() {
        let (sink, kernel, asked) = requester_sink();
        let asking = {
            let turn = kernel.host_turn(Some("tab-1"));
            turn.bind_test_identity(viewer("ada"));
            let scope = sink.begin_dispatch_as(Some("tab-1"), None, Some(Arc::from("tab-1")));
            assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
            scope
        };
        drop(asking);
        complete_on_a_thread(&sink, "k1", "DONE").join().expect("k1");
        let (event, client, ran_as) = asked.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(event, "DONE");
        assert_eq!(client.as_deref(), Some("tab-1"));
        assert_eq!(ran_as, Some(viewer_read("ada")), "the deferring session's identity");
        let before = kernel.keyed_parks.completions_dropped();
        complete_on_a_thread(&sink, "k1", "AGAIN").join().expect("k1 again");
        assert!(asked.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "control: a finite key's booking is used once, so a second completion runs nothing");
        assert_eq!(kernel.keyed_parks.completions_dropped(), before + 1);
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
            let turn = kernel.host_turn(Some("tab-1"));
            turn.bind_test_identity(viewer("ada"));
            let scope = sink.begin_dispatch_as(Some("tab-1"), None, Some(Arc::from("tab-1")));
            assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        }
        let mut at = site(Some("DONE"), None);
        at.trait_name = "Bg".to_string();
        let completing = sink.clone();
        std::thread::spawn(move || completing.complete(&at, "k1", Ok(exited(0.0)))).join().expect("k1");
        let (event, client, ran_as) = asked.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!((event.as_str(), client.as_deref()), ("DONE", Some("tab-1")));
        assert_eq!(ran_as, Some(viewer_read("ada")), "the asking session's identity, not the program session's");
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
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), KernelConfig::new(crate::support::THREADS));
        kernel.register_schema(server_row_program(on_boot)).expect("registered");
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles,
        ));
        let answer: Arc<dyn CompletionAnswerer> = answers(move |ask: &_, request: &IoRequest| native.answer(ask, request));
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, _, _, _, result| {
            let failures: Vec<String> = match result {
                Ok(outcomes) => outcomes.iter().flat_map(|(_, r)| r.effect_results.iter().filter(|run| matches!(run.outcome, crate::effects::EffectOutcome::Failed)).map(|run| run.error.clone().unwrap_or_default())).collect(),
                Err(error) => vec![error.to_string()],
            };
            let _ = told.lock().send(failures);
        });
        let sink = attach(KernelCompletionSink::new(kernel.clone(), answer, done));
        {
            let turn = kernel.host_turn(Some("tab-1"));
            turn.bind_test_identity(viewer("ada"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        }
        let mut at = site(Some("DONE"), None);
        at.trait_name = "Bg".to_string();
        let completing = sink.clone();
        std::thread::spawn(move || completing.complete(&at, "k1", Ok(exited(0.0)))).join().expect("k1");
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched")
    }

    // EXEC-FIELD-3: a completion is the program's only when the step that asked was; the trait it lands on grants nothing.
    #[test]
    fn a_viewers_completion_routed_to_a_boot_trait_is_not_a_program_step() {
        let failures = completion_failures(true);
        assert!(failures.iter().any(|f| f.contains("denied") || f.contains("Denied")), "a viewer's ask may not create a server row: {failures:?}");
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
    /// The keys the sink's answerer deferred, where a program-wide trait's keyed ask is actually answered.
    #[derive(Clone, Default)]
    struct DeferredKeys(Arc<Mutex<Vec<String>>>);

    impl DeferredKeys {
        fn first(&self) -> String {
            wait_until("Bg's deferred keyed ask", || !self.0.lock().is_empty());
            self.0.lock()[0].clone()
        }
    }

    fn panel_seen_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<Vec<Value>>, DeferredKeys) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let config = KernelConfig {
            service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..KernelConfig::new(crate::support::THREADS)
        };
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(boot_emits_to_a_page_trait()).expect("registered");
        let deferred = DeferredKeys::default();
        let recorded = deferred.clone();
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), .. } => {
                recorded.0.lock().push(key.clone());
                IoAnswer::ServiceDeferred
            }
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
        (attach(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran, deferred)
    }

    /// `kind` set on the viewer's `Panel`, then `GO` sent from `client` (its asks deferred), parking `Bg` on its keyed ask;
    /// the deferred key.
    fn upload_asked_by(kernel: &RuntimeKernel, deferred: &DeferredKeys) -> String {
        upload_asked_on(kernel, deferred, None)
    }

    /// [`upload_asked_by`] with the viewer's `Panel` running in `row` (a page opened on a route's entity).
    fn upload_asked_on(kernel: &RuntimeKernel, deferred: &DeferredKeys, row: Option<&str>) -> String {
        use crate::kernel::viewer_dispatch::{PostTo, ViewerDispatch};
        let turn = kernel.host_turn(Some("tab-1"));
        turn.bind_test_identity(viewer("ada"));
        let kind = Value::object(ValueMap::from_iter([("kind".into(), Value::string("image".to_string()))]));
        turn.dispatch("Panel", row, "SET", kind).expect("the viewer set its kind");
        let row = row.map(str::to_string);
        let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: "Panel".to_string(), event: "GO".to_string() };
        let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn: &crate::kernel::Turn<'_>| turn.start_dispatch("Panel", row.as_deref(), "GO", Value::Null, None, None));
        turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().expect("GO ran to its end");
        deferred.first()
    }

    /// The viewer's `Panel` runs in each of `rows` (`(row, kind)`), and the ask is made from the one named `from`.
    fn upload_asked_in_rows(kernel: &RuntimeKernel, deferred: &DeferredKeys, rows: &[(&str, &str)], from: &str) -> String {
        use crate::kernel::viewer_dispatch::{PostTo, ViewerDispatch};
        let turn = kernel.host_turn(Some("tab-1"));
        turn.bind_test_identity(viewer("ada"));
        for (row, kind) in rows {
            let kind = Value::object(ValueMap::from_iter([("kind".into(), Value::string(kind.to_string()))]));
            turn.dispatch("Panel", Some(*row), "SET", kind).expect("the viewer set its kind");
        }
        let from = from.to_string();
        let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: "Panel".to_string(), event: "GO".to_string() };
        let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn: &crate::kernel::Turn<'_>| turn.start_dispatch("Panel", Some(from.as_str()), "GO", Value::Null, None, None));
        turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().expect("GO ran to its end");
        deferred.first()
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
        let (sink, kernel, ran, deferred) = panel_seen_sink();
        let key = upload_asked_by(&kernel, &deferred);
        complete_bg(&sink, key);
        let seen = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(seen, vec![Value::string("image".to_string())], "the asker's Panel stepped, reading its own kind");
    }

    // G-CROSS-848: a page trait the viewer runs in a row (a page opened on a route's entity) is the instance the completion
    // steps, not a fresh singleton one.
    #[test]
    fn a_program_wide_completion_steps_the_askers_row_keyed_instance_of_a_page_trait() {
        let (sink, kernel, ran, deferred) = panel_seen_sink();
        let key = upload_asked_on(&kernel, &deferred, Some("n1"));
        complete_bg(&sink, key);
        let seen = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(seen, vec![Value::string("image".to_string())], "the asker's row instance of Panel stepped, reading its own kind");
    }

    // With two rows of the page trait held, the row the ask was made from is the one the completion steps.
    #[test]
    fn a_program_wide_completion_steps_the_row_the_ask_was_made_from_when_the_viewer_holds_two() {
        for (from, want) in [("n1", "image"), ("n2", "video")] {
            let (sink, kernel, ran, deferred) = panel_seen_sink();
            let key = upload_asked_in_rows(&kernel, &deferred, &[("n1", "image"), ("n2", "video")], from);
            complete_bg(&sink, key);
            let seen = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
            assert_eq!(seen, vec![Value::string(want.to_string())], "the completion stepped the row {from} asked from");
        }
    }

    #[test]
    fn control_a_row_ask_leaves_the_program_sessions_page_trait_unstepped() {
        let (sink, kernel, ran, deferred) = panel_seen_sink();
        let key = upload_asked_in_rows(&kernel, &deferred, &[("n1", "image")], "n1");
        complete_bg(&sink, key);
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        let program_panel = kernel.program_turn().snapshot_trait("Panel", None);
        let entity = serde_json::to_value(&program_panel.entity).expect("an entity");
        assert_ne!(entity["seen"], serde_json::json!("image"), "the program session's Panel was not the one stepped: {entity}");
    }

    #[test]
    fn control_the_program_sessions_page_trait_keeps_its_own_state() {
        let (sink, kernel, ran, deferred) = panel_seen_sink();
        let key = upload_asked_by(&kernel, &deferred);
        complete_bg(&sink, key);
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        let program_panel = kernel.program_turn().snapshot_trait("Panel", None);
        let entity = serde_json::to_value(&program_panel.entity).expect("an entity");
        assert_ne!(entity["seen"], serde_json::json!("image"), "the program session's Panel was not the one stepped: {entity}");
    }

    /// A page trait `Panel` sends `GO` to the program-wide `Bg`, which makes a `Job` row and stamps its `stamp`, a field
    /// only a program-session step may change (`@update server`). With `after_ask` the stamp is written by the
    /// completion of a keyed ask `Bg` made first; without it, in the step that made the row.
    fn stamping_program(after_ask: bool) -> orbital_core_base::schema::types::OrbitalSchema {
        let stamp = serde_json::json!(["persist", "update", "Job", "j1", { "stamp": "b" }]);
        let made = serde_json::json!(["persist", "create", "Job", { "id": "j1", "stamp": "a" }]);
        let work = if after_ask {
            serde_json::json!([made, ["os/wait", 7, { "key": "up-1", "emit": { "success": "DONE" } }]])
        } else {
            serde_json::json!([made, stamp])
        };
        from_json_value(&(serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Panel", "linkedEntity": "View",
                    "emits": [{ "event": "FWD", "scope": "external" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "FWD", {}]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Panel" }] }]
            }, {
                "name": "Jobs",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "stamp", "type": "string", "default": "", "update": { "server": "stamped by the writer" } }] },
                "traits": [{ "name": "Bg", "linkedEntity": "Job",
                    "config": { "stepOwner": { "type": "string", "default": "program" } },
                    "listens": [{ "event": "FWD", "triggers": "WORK", "source": { "kind": "orbital", "orbital": "Main", "trait": "Panel" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "WORK", "effects": work },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [stamp] }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Bg" }] }]
            }]
        })))
        .expect("a program")
    }

    /// What `Bg`'s effects answered in `outcomes`: each effect's error, in step order.
    fn bg_refusals(outcomes: &DispatchOutcomes) -> Vec<String> {
        outcomes
            .iter()
            .filter(|(name, _)| name == "Bg")
            .flat_map(|(_, result)| result.effect_results.iter())
            .filter_map(|er| er.error.clone())
            .collect()
    }

    /// A kernel serving `schema` whose keyed asks defer, and what `Bg` was refused in each completion it ran.
    fn stamping_sink(schema: orbital_core_base::schema::types::OrbitalSchema) -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<Vec<String>>, DeferredKeys) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let config = KernelConfig {
            service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..KernelConfig::new(crate::support::THREADS)
        };
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(schema).expect("registered");
        let deferred = DeferredKeys::default();
        let recorded = deferred.clone();
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), .. } => {
                recorded.0.lock().push(key.clone());
                IoAnswer::ServiceDeferred
            }
            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
        });
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, _, _, _, result| {
            let _ = told.lock().send(result.map(|outcomes| bg_refusals(&outcomes)).unwrap_or_else(|error| vec![error.to_string()]));
        });
        (attach(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran, deferred)
    }

    /// `GO` sent by the viewer of `tab-1`: what `Bg` was refused in that dispatch, and the keys it deferred.
    fn go_as_a_viewer(kernel: &RuntimeKernel) -> Vec<String> {
        use crate::kernel::viewer_dispatch::{PostTo, ViewerDispatch};
        let turn = kernel.host_turn(Some("tab-1"));
        turn.bind_test_identity(viewer("ada"));
        let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: "Panel".to_string(), event: "GO".to_string() };
        let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, |turn: &crate::kernel::Turn<'_>| turn.start_dispatch("Panel", None, "GO", Value::Null, None, None));
        let outcomes = turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().expect("GO ran to its end");
        bg_refusals(&outcomes)
    }

    // G-CROSS-892: a `stepOwner: program` trait's step is the program's before and after its keyed ask.
    #[test]
    fn a_program_wide_traits_completion_may_write_a_server_only_field() {
        let (sink, kernel, ran, deferred) = stamping_sink(stamping_program(true));
        let refused = go_as_a_viewer(&kernel);
        assert_eq!(refused, Vec::<String>::new(), "the step that made the row");
        complete_bg(&sink, deferred.first());
        let refused = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(refused, Vec::<String>::new(), "the completion's write of the server-only field was refused");
    }

    #[test]
    fn control_a_program_wide_traits_first_step_writes_a_server_only_field() {
        let (_sink, kernel, _ran, deferred) = stamping_sink(stamping_program(false));
        let refused = go_as_a_viewer(&kernel);
        assert_eq!(refused, Vec::<String>::new());
        assert!(deferred.0.lock().is_empty());
    }

    /// The event a completion was delivered for, and its client.
    type Ran = (String, Option<String>);

    /// A sink whose completions report the event and the client they were delivered for; [`ran_in`] names the session
    /// they step in.
    fn session_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<Ran>) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), KernelConfig::new(crate::support::THREADS));
        let answer: Arc<dyn CompletionAnswerer> = answers(|_: &_, _| IoAnswer::Service(Err("no host".to_string())));
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, client_id, _| {
            let _ = told.lock().send((event.to_string(), client_id.map(str::to_string)));
        });
        (attach(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, ran)
    }

    /// The session the completion of `key` steps in: `dispatch_completion` enters its requester's context on a turn of
    /// its own, so the requester the ask booked is the session the run reads (the done callback is given no turn).
    fn ran_in(sink: &Arc<KernelCompletionSink>, kernel: &RuntimeKernel, key: &str, trait_name: &str) -> Option<String> {
        let requester = sink.requesters.lock().get(key).map(|(requester, _, _)| Arc::clone(requester)).expect("the ask booked a requester");
        let mut at = site(Some("DONE"), None);
        at.trait_name = trait_name.to_string();
        program_wide_requester(kernel, &at, requester).session().map(str::to_string)
    }

    fn substrate_ask(key: String, trait_name: &str) -> IoRequest {
        let mut at = site(Some("DONE"), None);
        at.trait_name = trait_name.to_string();
        IoRequest::Substrate { op: "program/dispatch".to_string(), args: Vec::new(), key: Some(key), site: Some(at), asker: Default::default() }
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
            let _turn = kernel.host_turn(Some("tab-1"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &substrate_ask(key.clone(), "Http")), IoAnswer::ServiceDeferred));
        }
        let session = ran_in(&sink, &kernel, &key, "Http");
        settle_on_a_thread(&sink, key, "Http");
        let (event, client) = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(event, "DONE");
        assert_eq!(session, None, "the step that asked ran in the program session");
        assert_eq!(client.as_deref(), Some("tab-1"), "the result is still delivered for the client");
    }

    // EXEC-DIST-9: a boot trait is one program-wide process, so a viewer's own step's ask on it completes on that instance,
    // working for the viewer.
    #[test]
    fn a_viewers_own_deferred_ask_on_a_boot_trait_completes_on_the_program_wide_instance_as_the_viewer() {
        let (sink, kernel, ran) = session_sink();
        kernel.register_schema(boot_only_program()).expect("registered");
        let key = crate::resumable::host_call_key(Some("tab-1"), "Bg", "", "load-1");
        {
            let _turn = kernel.host_turn(Some("tab-1"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &substrate_ask(key.clone(), "Bg")), IoAnswer::ServiceDeferred));
        }
        let booked = sink.requesters.lock().get(&key).map(|(requester, _, _)| Arc::clone(requester)).expect("the ask booked a requester");
        let mut at = site(Some("DONE"), None);
        at.trait_name = "Bg".to_string();
        let completing = program_wide_requester(&kernel, &at, booked);
        settle_on_a_thread(&sink, key, "Bg");
        let (_, client) = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!((client.as_deref(), completing.session(), completing.asker()), (Some("tab-1"), None, Some("tab-1")));
    }

    #[test]
    fn control_a_program_session_steps_ask_for_a_viewer_on_a_boot_trait_completes_in_the_program_session() {
        let (sink, kernel, ran) = session_sink();
        kernel.register_schema(boot_only_program()).expect("registered");
        let key = crate::resumable::host_call_key(Some("tab-1"), "Bg", "", "load-1");
        {
            let turn = kernel.host_turn(Some("tab-1"));
            // The kernel holds a parked step's ask context; the completion resumes in it.
            let parked = [crate::resumable::PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: substrate_ask(key.clone(), "Bg") }];
            let _held = turn.hold_ask_context(&turn.thread_context(), true, false, &parked);
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &substrate_ask(key.clone(), "Bg")), IoAnswer::ServiceDeferred));
        }
        let session = ran_in(&sink, &kernel, &key, "Bg");
        settle_on_a_thread(&sink, key, "Bg");
        let (_, client) = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!((client.as_deref(), session), (Some("tab-1"), None));
    }

    #[test]
    fn control_a_keyed_ask_a_clients_own_step_made_completes_in_that_clients_session() {
        let (sink, kernel, ran) = session_sink();
        let key = crate::resumable::host_call_key(Some("tab-1"), "Panel", "", "load-1");
        {
            let _turn = kernel.host_turn(Some("tab-1"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &substrate_ask(key.clone(), "Panel")), IoAnswer::ServiceDeferred));
        }
        let session = ran_in(&sink, &kernel, &key, "Panel");
        settle_on_a_thread(&sink, key, "Panel");
        let (_, client) = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!((client.as_deref(), session.as_deref()), (Some("tab-1"), Some("tab-1")));
    }

    #[test]
    fn edge_a_key_the_kernel_did_not_scope_keeps_the_dispatchs_session() {
        let (sink, kernel, ran) = session_sink();
        {
            let _turn = kernel.host_turn(Some("tab-1"));
            let scope = sink.begin_dispatch_as(Some("tab-1"), None, Some(Arc::from("tab-1")));
            assert!(matches!(scope.answer(&deferred, &substrate_ask("host-made".to_string(), "Panel")), IoAnswer::ServiceDeferred));
        }
        let session = ran_in(&sink, &kernel, "host-made", "Panel");
        settle_on_a_thread(&sink, "host-made".to_string(), "Panel");
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
        assert_eq!(session.as_deref(), Some("tab-1"));
    }

    /// A keyed ask made in a scratch session, the completion settled while `keep` holds the guard or after it dropped.
    fn settle_scratch_ask(keep: bool) -> (Option<Ran>, Option<String>, String) {
        let (sink, kernel, ran) = session_sink();
        let guard = kernel.enter_scratch_session();
        let scratch = guard.scratch_id().expect("a scratch session is entered").to_string();
        let key = crate::resumable::host_call_key(Some(&scratch), "Panel", "", "load-1");
        {
            let scope = sink.begin_dispatch_for(None);
            assert!(matches!(scope.answer(&deferred, &substrate_ask(key.clone(), "Panel")), IoAnswer::ServiceDeferred));
        }
        let session = ran_in(&sink, &kernel, &key, "Panel");
        let held = keep.then_some(guard);
        settle_on_a_thread(&sink, key, "Panel");
        let dispatched = ran.recv_timeout(std::time::Duration::from_millis(500)).ok();
        drop(held);
        (dispatched, session, scratch)
    }

    // EXEC-DIST-9: a scratch session ends when its guard drops; a completion that arrives after is dropped.
    #[test]
    fn a_completion_after_its_scratch_sessions_guard_dropped_dispatches_nothing() {
        let (dispatched, _, scratch) = settle_scratch_ask(false);
        assert_eq!(dispatched, None, "the completion stepped into the dropped scratch session {scratch}");
    }

    #[test]
    fn control_a_completion_while_its_scratch_session_is_held_runs_in_it() {
        let (dispatched, session, scratch) = settle_scratch_ask(true);
        dispatched.expect("dispatched");
        assert_eq!(session.as_deref(), Some(scratch.as_str()));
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
            let turn = kernel.host_turn(Some("tab-1"));
            turn.bind_test_identity(viewer("ada"));
            let scope = sink.begin_dispatch_as(Some("tab-1"), None, Some(Arc::from("tab-1")));
            assert!(matches!(scope.answer(&|_| IoAnswer::Os(Ok(Value::Null.into())), &listens("s1")), IoAnswer::Os(Ok(_))));
        }
        for _ in 0..2 {
            complete_on_a_thread(&sink, "s1", "MSG").join().expect("s1");
            let (_, client, ran_as) = asked.recv_timeout(std::time::Duration::from_secs(5)).expect("dispatched");
            assert_eq!((client.as_deref(), ran_as), (Some("tab-1"), Some(viewer_read("ada"))));
        }
    }

    /// Rebooks `key` under an asker that runs a known operation, and names it.
    fn asked_under_an_op(sink: &KernelCompletionSink, key: &str) -> crate::kernel::OpId {
        let op = sink.kernel.upgrade().expect("the sink's kernel is alive").mint_op();
        let mut requesters = sink.requesters.lock();
        let (requester, _, _) = requesters.get_mut(key).expect("booked");
        let context = Arc::new(crate::kernel::viewer_dispatch::RunContext::at_boundary(None).with_op(Some(op)));
        *requester = Arc::new(Requester { context, ..(**requester).clone() });
        op
    }

    fn parked_ops(sink: &KernelCompletionSink, count: usize) -> Vec<Option<crate::kernel::OpId>> {
        wait_parked(sink, count);
        sink.parked.lock().iter().flatten().filter_map(waiting_completion).map(|parked| parked.requester.context.op()).collect()
    }

    #[test]
    fn each_item_of_a_stream_is_an_operation_of_its_own() {
        let (sink, kernel, _asked) = requester_sink();
        let _reader = kernel.hop_feed().subscribe(std::num::NonZeroUsize::MIN, Box::new(|| {}));
        sink.park_completions();
        let scope = sink.begin_dispatch();
        assert!(matches!(scope.answer(&|_| IoAnswer::Os(Ok(Value::Null.into())), &listens("s1")), IoAnswer::Os(Ok(_))));
        let opening = asked_under_an_op(&sink, "s1");
        drop(scope);
        for _ in 0..2 {
            complete_on_a_thread(&sink, "s1", "MSG").join().expect("s1");
        }
        let ops = parked_ops(&sink, 2);
        assert!(ops.iter().all(|op| op.is_some_and(|op| op != opening)), "no item runs under the opening ask's operation: {ops:?}");
        assert_ne!(ops[0], ops[1]);
    }

    // A `program/live` trace stream over the kernel's own hops, heard by a trait that steps on every batch: were the
    // delivery traced, each batch would make the next one for ever. The click's own steps are still traced.
    // EXEC-TRACE-7.
    #[test]
    fn receiving_a_hop_batch_writes_no_hop_and_the_programs_other_steps_still_do() {
        use crate::entity_source::{EntitySource, InMemoryEntityCache};
        use crate::os_host::{stream_pump, OsHandles};
        let schema = from_json_value(&serde_json::json!({ "name": "hops", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "osGrants": { "proc": [{ "target": "introspect", "kinds": ["read"] }] },
            "entity": { "name": "Feed", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }] },
            "traits": [{ "name": "Watch", "linkedEntity": "Feed", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/live", { "kind": "trace", "traits": ["Watch"] }, { "key": "live", "emit": { "onMessage": "ITEM", "failure": "LIVE_FAILED" } }]] },
                    { "from": "idle", "to": "idle", "event": "ITEM", "effects": [["set", "@entity.count", ["+", "@entity.count", 1]]] },
                    { "from": "idle", "to": "idle", "event": "CLICK", "effects": [["set", "@entity.count", ["+", "@entity.count", 1]]] },
                    { "from": "idle", "to": "idle", "event": "STOP", "effects": [["cancel-call", "live"]] },
                    { "from": "idle", "to": "idle", "event": "LIVE_FAILED", "effects": [] }
                ] } }]
        }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let config = crate::config::KernelConfig {
            substrate_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::SubstrateHandler>),
            ..crate::support::threads_config()
        };
        let kernel = RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store, config);
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(OsHandles::default());
        let completions = handles.completions.clone();
        let hops = Arc::downgrade(&kernel);
        let answer = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Substrate { key: Some(key), site: Some(site), .. } => {
                let kernel = hops.upgrade().expect("the kernel is alive");
                let subscription = kernel.hop_feed().subscribe(std::num::NonZeroUsize::new(256).unwrap(), Box::new(stream_pump::wake_streams));
                Completions::open_substrate_stream(&completions, key, site, move || match subscription.take_all() {
                    Some(batch) => StreamPoll::Item(from_json_value(&serde_json::to_value(&batch).expect("a batch serializes")).expect("JSON values")),
                    None => StreamPoll::Waiting,
                })
            }
            IoRequest::CancelCall { key } => {
                completions.cancel(key);
                IoAnswer::Cancelled(Ok(()))
            }
            _ => IoAnswer::Service(Err("no host".to_string())),
        });
        let (told, delivered) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, _, payload, _, _| {
            let _ = told.lock().send(serde_json::to_value(payload).expect("a payload serializes"));
        });
        let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
        handles.completions.set_sink(sink.clone());
        let send = |event: &str| {
            let started = kernel.program_turn().start_dispatch("Watch", None, event, Value::Null, None, None).unwrap();
            sink.drive(started).unwrap();
        };
        let drain = || {
            let mut hops = Vec::new();
            for _ in 0..8 {
                match delivered.recv_timeout(std::time::Duration::from_millis(500)) {
                    Ok(payload) => hops.extend(payload["value"]["hops"].as_array().cloned().unwrap_or_default()),
                    Err(_) => return hops,
                }
            }
            panic!("the batches never stopped: {hops:?}");
        };
        send("OPEN");
        let mut seen = drain();
        send("CLICK");
        seen.extend(drain());
        assert!(seen.iter().any(|hop| hop["trait"] == "Watch" && hop["event"] == "CLICK"), "the click is traced: {seen:?}");
        assert!(seen.iter().all(|hop| hop["event"] != "ITEM"), "no delivery step is traced: {seen:?}");
        let ops: std::collections::HashSet<String> = seen.iter().filter(|hop| !hop["op"].is_null()).map(|hop| hop["op"].to_string()).collect();
        assert!(ops.len() <= 2, "only the opening and the click made hops: {seen:?}");
        send("STOP");
    }

    #[test]
    fn control_a_streaming_calls_answers_run_under_its_askers_operation() {
        let (sink, _kernel, _asked) = requester_sink();
        sink.park_completions();
        let scope = sink.begin_dispatch();
        let mut streaming = site(Some("OK"), None);
        streaming.emit.on_message = Some("MSG".to_string());
        let call = IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: Some("c1".to_string()), caller: None, record: None, site: Some(streaming.clone()) };
        assert!(matches!(scope.answer(&deferred, &call), IoAnswer::ServiceDeferred));
        let asking = asked_under_an_op(&sink, "c1");
        drop(scope);
        sink.message(&streaming, "c1", Value::Null);
        sink.settle(&streaming, "c1", Ok(Value::Null));
        assert_eq!(parked_ops(&sink, 2), vec![Some(asking), Some(asking)]);
    }

    #[test]
    fn control_a_finite_completion_runs_under_its_askers_operation() {
        let (sink, _kernel, _asked) = requester_sink();
        sink.park_completions();
        let scope = sink.begin_dispatch();
        assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        let asking = asked_under_an_op(&sink, "k1");
        drop(scope);
        complete_on_a_thread(&sink, "k1", "DONE").join().expect("k1");
        assert_eq!(parked_ops(&sink, 1), vec![Some(asking)]);
    }

    #[test]
    fn a_streams_failure_is_its_last_answer_and_frees_its_requester() {
        let (sink, _kernel) = served_sink();
        let context = Arc::new(crate::kernel::viewer_dispatch::RunContext::at_boundary(None));
        sink.requesters.lock().insert("s".to_string(), (Arc::new(Requester::default()), true, None));
        drop(sink.requester_of("s", &context, false));
        assert_eq!(sink.stream_requester_count(), 1, "control: an item keeps the stream's requester");
        drop(sink.requester_of("s", &context, true));
        assert_eq!(sink.stream_requester_count(), 0, "the failure is the stream's last answer");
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

    /// Books `key` as an ask made at `site` does: its completion goes to the receiver the kernel names for that site.
    fn book(sink: &KernelCompletionSink, key: &str, site: &CallSite, viewer: Option<&str>) {
        let kernel = sink.kernel.upgrade().expect("the sink's kernel is alive");
        let booked = Requester { receiver: Some(kernel.completion_receiver_for(Some(site), None, &crate::kernel::viewer_dispatch::RunContext::at_boundary(viewer.map(Arc::from)))), ..Requester::default() };
        sink.requesters.lock().insert(key.to_string(), (Arc::new(booked), false, None));
    }

    /// A completion held for a `.lolo` kernel is parked by its owner's mailbox run, so it lands after `complete` returns.
    fn wait_parked(sink: &KernelCompletionSink, count: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sink.parked_count() < count {
            assert!(std::time::Instant::now() < deadline, "the completion was never parked");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn keyed_call(key: Option<&str>) -> IoRequest {
        IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: key.map(str::to_string), caller: None, record: None, site: Some(site(Some("OK"), None)) }
    }

    #[test]
    fn a_keyed_call_answered_deferred_is_booked_so_its_completion_has_a_receiver() {
        let (sink, _kernel, _ran) = lone_sink();
        let scope = sink.begin_dispatch();
        assert!(matches!(scope.answer(&deferred, &keyed_call(Some("c1"))), IoAnswer::ServiceDeferred));
        assert!(sink.requesters.lock().contains_key("c1"), "the deferred keyed call is booked (G-ORBITAL-CORE-307)");
        let _ = scope.answer(&|_: &IoRequest| IoAnswer::Service(Ok(Value::Null)), &keyed_call(Some("c2")));
        assert!(!sink.requesters.lock().contains_key("c2"), "control: a keyed call answered in place is not left booked");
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
    fn control_a_completion_of_a_key_no_ask_booked_is_refused_beside_an_open_dispatch() {
        let (sink, kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        assert!(matches!(open.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        let before = kernel.keyed_parks.completions_dropped();
        complete_on_a_thread(&sink, "stranger", "STRANGER").join().expect("stranger");
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "a key no ask booked runs nothing");
        assert_eq!(kernel.keyed_parks.completions_dropped(), before + 1);
        drop(open);
    }

    #[test]
    fn a_completion_held_for_a_lolo_kernel_never_blocks_the_thread_that_delivers_it() {
        let (sink, _kernel, _ran) = lone_sink();
        sink.park_completions();
        let open = sink.begin_dispatch();
        assert!(matches!(open.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        complete_on_a_thread(&sink, "k1", "DONE").join().expect("the delivering thread returned with the asking dispatch open");
        drop(open);
    }

    #[test]
    fn a_dropped_scope_releases_its_keys_and_wakes_the_postponed_completion() {
        let (sink, kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        assert!(matches!(open.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        assert_eq!(kernel.keyed_open_count(), 1);
        complete_on_a_thread(&sink, "k1", "DONE").join().expect("k1");
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "k1 waits while its dispatch is open");
        drop(open);
        assert_eq!(kernel.keyed_open_count(), 0);
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("DONE"));
    }

    #[test]
    fn control_a_borrowed_scope_holds_its_keys_with_the_callers_dispatch() {
        let (sink, kernel, _ran) = lone_sink();
        let open = sink.begin_dispatch();
        let caller = CallerHandle { requester: Arc::clone(&open.requester), ended: Arc::clone(&open.ended) };
        let borrowed = sink.borrowed(&caller);
        assert!(matches!(borrowed.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        drop(borrowed);
        assert!(kernel.keyed_open_anywhere("k1"), "the caller's dispatch still holds the key");
        drop(open);
        assert!(!kernel.keyed_open_anywhere("k1"));
    }

    #[test]
    fn a_completion_for_a_key_waits_while_the_process_that_deferred_it_is_still_open_and_another_process_key_does_not() {
        use crate::kernel::process::ProcessId;
        let (sink, kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        assert!(matches!(open.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        assert!(kernel.keyed_open(&ProcessId::Program, "k1"), "the key is open in the record of the process that takes its completion");
        assert!(!kernel.keyed_open(&ProcessId::viewer("ana"), "k1"), "no other process's record holds it");
        complete_on_a_thread(&sink, "k1", "DONE").join().expect("k1");
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "k1 waits while its process's dispatch is open");
        drop(open);
        assert!(!kernel.keyed_open(&ProcessId::Program, "k1"));
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("DONE"));
    }

    #[test]
    fn a_completion_for_a_key_held_open_in_another_processs_record_waits_for_that_hold() {
        use crate::kernel::process::ProcessId;
        let (sink, kernel, ran) = lone_sink();
        book(&sink, "k1", &site(None, None), Some("ana"));
        let hold = kernel.hold_keys(vec![(ProcessId::part("ana", "Sup"), "k1".to_string())]);
        complete_on_a_thread(&sink, "k1", "DONE").join().expect("k1");
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "the completion waits while any record holds its key");
        drop(hold);
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("DONE"));
        assert!(!kernel.keyed_open(&ProcessId::part("ana", "Sup"), "k1"));
    }

    #[test]
    fn a_session_turn_that_defers_a_key_for_a_row_site_postpones_that_rows_completion_and_not_its_own_sessions() {
        use crate::kernel::process::ProcessId;
        let (_sink, kernel, _ran) = lone_sink();
        let row = ProcessId::row("Line", "r1");
        let ana = ProcessId::viewer("ana");
        let hold = kernel.hold_keys(vec![(row.clone(), "k1".to_string())]);
        assert!(kernel.keyed_open(&row, "k1"), "the row's own record holds the key");
        assert!(!kernel.keyed_open(&ana, "k1"), "the asking session's record does not");
        assert!(!kernel.keyed_open(&ProcessId::Program, "k1"));
        drop(hold);
        assert!(!kernel.keyed_open(&row, "k1"), "released with the dispatch");
        assert_eq!(kernel.keyed_open_count(), 0);
    }

    #[test]
    fn control_a_viewers_program_wide_ask_is_received_by_that_viewers_session() {
        use crate::kernel::process::ProcessId;
        let (_sink, kernel, _ran) = lone_sink();
        let site = site(None, None);
        assert_eq!(kernel.completion_receiver_for(Some(&site), None, &crate::kernel::viewer_dispatch::RunContext::at_boundary(Some(Arc::from("ana")))), ProcessId::part("ana", "Sup"));
        assert_eq!(kernel.completion_receiver_for(Some(&site), None, &crate::kernel::viewer_dispatch::RunContext::at_boundary(None)), ProcessId::Program);
    }

    #[test]
    fn a_completion_no_owner_takes_is_dropped_and_counted_and_a_served_one_is_not() {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let answer: Arc<dyn CompletionAnswerer> = answers(|_: &_, _: &IoRequest| IoAnswer::Service(Err("no host".to_string())));
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, _, _| {
            let _ = told.lock().send(event.to_string());
        });
        let unserved = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
        unserved.complete(&site(Some("LOST"), None), "k", Ok(exited(0.0)));
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "a sink serving no owners runs nothing in place");
        assert_eq!(kernel.keyed_parks.completions_dropped(), 1);

        let (served, served_kernel, heard) = lone_sink();
        book(&served, "k", &site(Some("KEPT"), None), None);
        served.complete(&site(Some("KEPT"), None), "k", Ok(exited(0.0)));
        assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("KEPT"));
        assert_eq!(served_kernel.keyed_parks.completions_dropped(), 0, "control: a served completion is not dropped");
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
        let (sink, kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        let opened = open.answer(&|_| IoAnswer::Os(Ok(Value::Null.into())), &listens("s1"));
        assert!(matches!(opened, IoAnswer::Os(Ok(_))));
        let refused = open.answer(&|_| IoAnswer::Os(Err(OsError::new(OsErrorKind::Denied, "no"))), &listens("s2"));
        assert!(matches!(refused, IoAnswer::Os(Err(_))));
        let before = kernel.keyed_parks.completions_dropped();
        let w1 = complete_on_a_thread(&sink, "s1", "MSG");
        complete_on_a_thread(&sink, "s2", "REFUSED").join().expect("s2");
        assert_eq!(kernel.keyed_parks.completions_dropped(), before + 1, "control: a refused open booked nothing, so its completion is refused");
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
    fn a_delivery_that_panics_answers_its_asker_once_with_a_crashed_failure() {
        struct Heard(Mutex<Vec<Result<Value, OsError>>>, std::sync::mpsc::Sender<()>, std::sync::atomic::AtomicBool);
        impl OsCompletionSink for Heard {
            fn complete(&self, _site: &CallSite, _key: &str, outcome: Result<Value, OsError>) {
                if self.2.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    panic!("sink boom");
                }
                self.0.lock().push(outcome);
                let _ = self.1.send(());
            }
        }
        let run = |panics: bool| {
            let (tx, rx) = std::sync::mpsc::channel();
            let heard = Arc::new(Heard(Mutex::new(Vec::new()), tx, std::sync::atomic::AtomicBool::new(panics)));
            let completions = Arc::new(Completions::default());
            completions.set_sink(heard.clone());
            Completions::run_later(&completions, "k", &site(Some("OK"), Some("BAD")), || -> Result<Value, OsError> { Ok(Value::Null) }).unwrap();
            rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the asker hears an answer");
            let got = heard.0.lock().clone();
            (got, completions)
        };
        let (got, _) = run(false);
        assert!(got.len() == 1 && got[0].is_ok(), "control: a delivery that holds answers its outcome: {got:?}");
        let (got, completions) = run(true);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].clone().unwrap_err().kind, OsErrorKind::Crashed);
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
        assert_eq!(payload.get_path("key").as_deref(), Some(&Value::string("s")));
        assert!(got[1].is_none(), "control: a stream with no onMessage route fires nothing");
    }

    /// A sink over a kernel whose `Sup` trait takes `RAW` and `TLS`, so a route that ran is told from one that was refused.
    #[cfg(feature = "wire-drivers")]
    fn routed_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<String>) {
        let (sink, kernel, ran) = lone_sink();
        let schema: orbital_core_base::schema::types::OrbitalSchema = from_json_value(&(serde_json::json!({
            "name": "Routed", "typeContractVersion": 1, "orbitals": [{
                "name": "R",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Sup", "linkedEntity": "Cell",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "RAW", "name": "Raw" }, { "key": "TLS", "name": "Tls" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "RAW" },
                            { "from": "idle", "to": "idle", "event": "TLS" }]
                    } }]
            }]
        })))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        (sink, kernel, ran)
    }

    fn complete_routed_on_a_thread(
        sink: &Arc<KernelCompletionSink>,
        key: &'static str,
    ) -> std::thread::JoinHandle<()> {
        let sink = sink.clone();
        let at = site(Some("RAW"), Some("TLS"));
        std::thread::spawn(move || sink.complete(&at, key, Ok(exited(0.0))))
    }

    /// A deferred raw read can complete before `tls_traffic` parks its TLS operation (the bytes were already waiting):
    /// the completion must read the park its dispatch registers, or the program is handed raw ciphertext.
    #[cfg(feature = "wire-drivers")]
    #[test]
    fn a_completion_reads_the_tls_park_its_dispatch_registers_after_the_host_deferred() {
        let (sink, kernel, ran) = routed_sink();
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
        let (sink, _kernel, ran) = routed_sink();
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

    /// A completion held for a `.lolo` kernel reads the TLS park only after its asking dispatch has ended.
    #[cfg(feature = "wire-drivers")]
    #[test]
    fn a_held_completion_reads_the_tls_park_only_once_its_asking_dispatch_has_ended() {
        let (sink, kernel, _ran) = routed_sink();
        sink.park_completions();
        let open = sink.begin_dispatch();
        assert!(matches!(open.answer(&deferred, &defers("h1")), IoAnswer::ServiceDeferred));
        let worker = complete_routed_on_a_thread(&sink, "h1");
        worker.join().expect("h1");
        assert!(take_offered(&sink).is_empty(), "nothing is read or held while the asking dispatch is open");
        kernel.tls_park_for_test("h1");
        drop(open);
        wait_parked(&sink, 1);
        let held = take_offered(&sink);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].event, "TLS", "the park registered before the dispatch ended answers, never the raw read");
    }

    #[cfg(feature = "wire-drivers")]
    #[test]
    fn control_a_held_completion_of_an_ended_dispatch_is_held_at_once() {
        let (sink, _kernel, _ran) = routed_sink();
        sink.park_completions();
        let open = sink.begin_dispatch();
        assert!(matches!(open.answer(&deferred, &defers("h2")), IoAnswer::ServiceDeferred));
        drop(open);
        complete_routed_on_a_thread(&sink, "h2").join().expect("h2");
        wait_parked(&sink, 1);
        let held = take_offered(&sink);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].event, "RAW");
    }

    #[test]
    fn a_runtime_entitys_row_read_inside_a_completion_never_reaches_the_hosts_answerer() {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let kernel = {
            let kernel = RuntimeKernel::new(
                RuntimeEnvironment::Server,
                Arc::new(crate::entity_source::InMemoryEntityCache::new()),
                KernelConfig::new(crate::support::THREADS),
            );
            let schema: orbital_core_base::schema::types::OrbitalSchema = from_json_value(&(serde_json::json!({
                "name": "Routed", "typeContractVersion": 1, "orbitals": [{
                    "name": "R",
                    "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [{ "name": "Sup", "linkedEntity": "Cell",
                        "stateMachine": {
                            "states": [{ "name": "idle", "isInitial": true }],
                            "events": [{ "key": "RAW", "name": "Raw" }],
                            "transitions": [{ "from": "idle", "to": "idle", "event": "RAW" }]
                        } }]
                }]
            })))
            .unwrap();
            kernel.register_schema(schema).unwrap();
            kernel
        };
        let reads = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = reads.clone();
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request| match request {
            IoRequest::Clock => IoAnswer::Clock(Ok(0)),
            IoRequest::ReadRow { entity_type, .. } => {
                seen.lock().push(entity_type.clone());
                IoAnswer::Row(Err("no row".to_string()))
            }
            _ => IoAnswer::Service(Err("no host".to_string())),
        });
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, event, _, _, _| {
            let _ = told.lock().send(event.to_string());
        });
        let sink = attach(KernelCompletionSink::new(kernel.clone(), answer, done));
        book(&sink, "k", &site(Some("RAW"), None), None);
        sink.complete(&site(Some("RAW"), None), "k", Ok(exited(0.0)));
        assert_eq!(ran.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("RAW"));
        assert!(reads.lock().is_empty(), "the host was asked for rows of {:?}", reads.lock());
    }

    #[test]
    fn control_a_key_the_host_did_not_defer_books_nothing_and_its_completion_is_refused() {
        let (sink, kernel, ran) = lone_sink();
        let open = sink.begin_dispatch();
        let answered = open.answer(&|_| IoAnswer::Service(Err("no".to_string())), &defers("k1"));
        assert!(!matches!(answered, IoAnswer::ServiceDeferred));
        let before = kernel.keyed_parks.completions_dropped();
        complete_on_a_thread(&sink, "k1", "NOW").join().expect("k1");
        assert!(ran.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "nothing was booked, so nothing runs");
        assert_eq!(kernel.keyed_parks.completions_dropped(), before + 1);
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
            polls.next().unwrap_or(StreamPoll::Waiting)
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

    struct EndSeen {
        completions: std::sync::OnceLock<std::sync::Weak<Completions>>,
        counted: Mutex<Vec<bool>>,
    }
    impl OsCompletionSink for EndSeen {
        fn complete(&self, _: &CallSite, _: &str, _: Result<Value, OsError>) {}
        fn ended(&self, _: &CallSite, key: &str) {
            let completions = self.completions.get().and_then(std::sync::Weak::upgrade).expect("the completions");
            self.counted.lock().push(completions.delivering_any() || completions.live_keys().iter().any(|live| live == key));
        }
    }

    #[test]
    fn a_stream_end_is_counted_as_work_until_the_sink_has_heard_it() {
        let completions = Arc::new(Completions::default());
        let seen = Arc::new(EndSeen { completions: std::sync::OnceLock::new(), counted: Mutex::new(Vec::new()) });
        let _ = seen.completions.set(Arc::downgrade(&completions));
        completions.set_sink(seen.clone());
        open_stream(&completions, "s3", vec![StreamPoll::Item(exited(1.0)), StreamPoll::Ended]);
        wait_until("the end", || !seen.counted.lock().is_empty());
        assert_eq!(*seen.counted.lock(), vec![true], "a run that looks while the end is handed over must see work owed");
    }

    #[test]
    fn control_a_stream_end_once_heard_is_no_work_owed() {
        let completions = Arc::new(Completions::default());
        let seen = Arc::new(EndSeen { completions: std::sync::OnceLock::new(), counted: Mutex::new(Vec::new()) });
        let _ = seen.completions.set(Arc::downgrade(&completions));
        completions.set_sink(seen.clone());
        open_stream(&completions, "s4", vec![StreamPoll::Ended]);
        wait_until("the end", || !seen.counted.lock().is_empty());
        wait_until("the hand-over to finish", || !completions.delivering_any());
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
        assert!(!completions.message("reused", old, &site, exited(1.0), Taken::unawaited()));
        assert!(!completions.cancel_current("reused", old));
        assert!(!completions.claim_current("reused", old));
        assert!(completions.message("reused", current, &site, exited(2.0), Taken::unawaited()));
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

    type Refusals = std::sync::mpsc::Receiver<Vec<String>>;

    /// A program with an `[identity]` entity whose page trait `Bg` persists a `Note` (`@create` names the program) when its keyed ask
    /// completes; the kernel's store answers its row asks; what `Bg` was refused in each completion it ran.
    fn writing_completion_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, Arc<crate::entity_source::InMemoryEntityCache>, Refusals) {
        use crate::config::KernelConfig;
        use crate::entity_source::{EntitySource, InMemoryEntityCache};
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let cache = Arc::new(InMemoryEntityCache::new());
        let config = KernelConfig {
            service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..KernelConfig::new(crate::support::THREADS)
        };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, config);
        kernel
            .register_schema(from_json_value(&serde_json::json!({
                "name": "App", "typeContractVersion": 1,
                "orbitals": [{
                    "name": "People",
                    "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": []
                }, {
                    "name": "Jobs",
                    "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                        "create_policy": ["=", "@user.program", true],
                        "fields": [{ "name": "id", "type": "string" }, { "name": "body", "type": "string" }] },
                    "traits": [{ "name": "Bg", "linkedEntity": "Note",
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                            { "from": "idle", "to": "idle", "event": "DONE", "effects": [["persist", "create", "Note", { "id": "n1", "body": "x" }]] }] } }],
                    "pages": [{ "name": "Jobs", "path": "/jobs", "traits": [{ "ref": "Bg" }] }]
                }]
            }))
            .expect("a program"))
            .expect("registered");
        let store = cache.clone();
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(_), .. } => IoAnswer::ServiceDeferred,
            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
        });
        let (told, ran) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |_, _, _, _, result| {
            let _ = told.lock().send(result.map(|outcomes| bg_refusals(&outcomes)).unwrap_or_else(|error| vec![error.to_string()]));
        });
        (attach(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, cache, ran)
    }

    /// EXEC-FIELD-3/-4: a keyed ask a program-session step made (a viewerless tick, an inbound hook) completes as a
    /// program-session step, so its write is the program's, not the anonymous viewer's.
    #[test]
    fn a_program_steps_ask_completes_as_a_program_step_and_its_write_is_the_programs() {
        let (sink, _kernel, cache, ran) = writing_completion_sink();
        {
            let turn = _kernel.program_turn();
            let parked = [crate::resumable::PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: defers("k1") }];
            let _held = turn.hold_ask_context(&turn.thread_context(), true, false, &parked);
            let scope = sink.begin_dispatch();
            assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        }
        complete_bg(&sink, "k1".to_string());
        let refused = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
        assert!(refused.is_empty(), "the program step's completion was refused nothing: {refused:?}");
        assert!(crate::entity_source::EntitySource::find(&*cache, "Note", "n1").unwrap().is_some(), "the program step's completion wrote the row");
    }

    #[test]
    fn control_an_anonymous_viewers_ask_completes_as_that_viewer_and_its_write_is_refused() {
        let (sink, kernel, cache, ran) = writing_completion_sink();
        {
            let _turn = kernel.host_turn(Some("tab-1"));
            let scope = sink.begin_dispatch_for(Some("tab-1"));
            assert!(matches!(scope.answer(&deferred, &defers("k1")), IoAnswer::ServiceDeferred));
        }
        complete_bg(&sink, "k1".to_string());
        let refused = ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
        assert!(
            refused.iter().any(|error| error.contains("the anonymous viewer may not write `Note` rows")),
            "the signed-out viewer's completion is refused by EXEC-FIELD-4, not by a host that never answered: {refused:?}"
        );
        assert!(crate::entity_source::EntitySource::find(&*cache, "Note", "n1").unwrap().is_none(), "a signed-out viewer's completion writes nothing no `anyone` opens");
    }

    /// The program-wide `Clock` and the page trait `View`: `beat` (Clock's tick) and `ASK` read `@user.id` into `mark`
    /// and make a keyed `os/wait`, whose `DONE` reads `@user.id` into `mark` again.
    fn marking_program() -> orbital_core_base::schema::types::OrbitalSchema {
        let ask = serde_json::json!([["set", "@entity.mark", "@user.id"], ["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }]]);
        let machine = serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "ASK", "effects": ask },
            { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.mark", "@user.id"]] }] });
        let entity = |name: &str| serde_json::json!({ "name": name, "persistence": "runtime",
            "fields": [{ "name": "id", "type": "string" }, { "name": "mark", "type": "string", "default": "" }] });
        from_json_value(&serde_json::json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
            { "name": "Jobs", "entity": entity("Job"),
              "traits": [{ "name": "Clock", "linkedEntity": "Job",
                  "ticks": [{ "name": "beat", "interval": 1000, "effects": ask }], "stateMachine": machine }],
              "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Clock" }] }] },
            { "name": "Ui", "entity": entity("Note"),
              "traits": [{ "name": "View", "linkedEntity": "Note", "stateMachine": machine }],
              "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] }] }))
        .expect("a program")
    }

    /// The `mark` the last executed step of `trait_name` in `outcomes` left.
    fn mark_of(outcomes: &DispatchOutcomes, trait_name: &str) -> Option<String> {
        outcomes.iter().rev().find(|(name, result)| name == trait_name && result.executed).and_then(|(_, result)| {
            serde_json::to_value(result.entity_data.to_value()).ok()?.get("mark")?.as_str().map(str::to_string)
        })
    }

    /// A kernel serving [`marking_program`] whose keyed asks defer, and the `mark` each completion's step left.
    fn marking_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, std::sync::mpsc::Receiver<Option<String>>, AskedKey) {
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
        kernel.register_schema(marking_program()).expect("registered");
        let asked = AskedKey::default();
        let recorded = asked.clone();
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                *recorded.0.lock() = Some((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            IoRequest::Os { key: Some(_), .. } => IoAnswer::ServiceDeferred,
            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
        });
        let (told, marks) = std::sync::mpsc::channel();
        let told = Mutex::new(told);
        let done: Arc<CompletionDone> = Arc::new(move |site: &CallSite, _: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            let _ = told.lock().send(result.ok().and_then(|outcomes| mark_of(&outcomes, &site.trait_name)));
        });
        (attach(KernelCompletionSink::new(kernel.clone(), answer, done)), kernel, marks, asked)
    }

    /// The last keyed ask the marking sink's answerer deferred, with its site.
    #[derive(Clone, Default)]
    struct AskedKey(Arc<Mutex<Option<(String, CallSite)>>>);

    /// Drive `started` through a dispatch scope for `client`: the keyed ask it deferred, with its site, and the `mark`
    /// `trait_name`'s step left.
    fn drive_marking(sink: &KernelCompletionSink, kernel: &RuntimeKernel, client: Option<&str>, started: Progress<DispatchOutcomes>, trait_name: &str) -> ((String, CallSite), Option<String>) {
        let asked = Mutex::new(None);
        let scope = sink.begin_dispatch_for(client);
        let answer = |ask: &crate::kernel::Answering, request: &IoRequest| {
            if let IoRequest::Os { key: Some(key), site: Some(site), .. } = request {
                *asked.lock() = Some((key.clone(), site.clone()));
            }
            scope.answer(&|request| sink.answer.answer(ask, request), request)
        };
        let outcomes = crate::resumable::drive_asked(kernel, started, &answer).expect("ran to its end");
        drop(scope);
        let asked = asked.lock().clone().expect("the step deferred its keyed ask");
        (asked, mark_of(&outcomes, trait_name))
    }

    fn complete_asked(sink: &Arc<KernelCompletionSink>, (key, site): (String, CallSite)) {
        let completing = sink.clone();
        std::thread::spawn(move || completing.complete(&site, &key, Ok(exited(0.0)))).join().expect("completed");
    }

    /// EXEC-IDENTITY-1 with EXEC-FIELD-3: a program-session tick reads the program session's signed-in identity, and the
    /// completion of its keyed ask continues that step, so it reads it too.
    #[test]
    fn a_completion_of_a_keyed_ask_a_program_session_tick_made_reads_the_program_sessions_signed_in_identity() {
        let (sink, kernel, marks, _) = marking_sink();
        kernel.program_turn().bind_test_identity(viewer("ada"));
        let started = kernel.program_turn().start_dispatch_tick("Clock", None, "beat").expect("the tick started");
        let (asked, ticked_as) = drive_marking(&sink, &kernel, None, started, "Clock");
        assert_eq!(ticked_as.as_deref(), Some("ada"));
        complete_asked(&sink, asked);
        let completed_as = marks.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
        assert_eq!(completed_as.as_deref(), Some("ada"), "the completion of the tick's ask did not continue the tick's identity");
    }

    #[test]
    fn control_a_completion_of_a_signed_out_program_ticks_keyed_ask_reads_anonymous() {
        let (sink, kernel, marks, _) = marking_sink();
        let started = kernel.program_turn().start_dispatch_tick("Clock", None, "beat").expect("the tick started");
        let (asked, ticked_as) = drive_marking(&sink, &kernel, None, started, "Clock");
        assert_eq!(ticked_as.as_deref(), Some("anonymous"));
        complete_asked(&sink, asked);
        let completed_as = marks.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
        assert_eq!(completed_as.as_deref(), Some("anonymous"));
    }

    #[test]
    fn control_a_completion_of_a_viewers_keyed_ask_reads_that_viewer() {
        use crate::kernel::viewer_dispatch::{PostTo, ViewerDispatch};
        let (sink, kernel, marks, asks) = marking_sink();
        let asked = {
            let turn = kernel.host_turn(Some("tab-1"));
            turn.bind_test_identity(viewer("bea"));
            let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: "View".to_string(), event: "ASK".to_string() };
            let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, |turn: &crate::kernel::Turn<'_>| turn.start_dispatch("View", None, "ASK", Value::Null, None, None));
            let outcomes = turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().expect("ASK ran to its end");
            assert_eq!(mark_of(&outcomes, "View").as_deref(), Some("bea"));
            asks.0.lock().clone().expect("the step deferred its keyed ask")
        };
        complete_asked(&sink, asked);
        let completed_as = marks.recv_timeout(std::time::Duration::from_secs(5)).expect("the completion ran");
        assert_eq!(completed_as.as_deref(), Some("bea"));
    }

    fn hook_program() -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&(serde_json::json!({
            "name": "HookApp", "inbound": ["h"], "typeContractVersion": 1,
            "orbitals": [{
                "name": "Hooks",
                "entity": { "name": "Req", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Hook", "linkedEntity": "Req",
                    "emits": [{ "event": "ANSWERED" }, { "event": "ASKED" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "HOOK", "inbound": { "name": "h", "answers": "ANSWERED" } }, { "key": "LATER" }, { "key": "DONE" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "HOOK", "effects": [["os/wait", 7, { "key": "up-1", "emit": { "success": "DONE" } }]] },
                            { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "ASKED", {}]] },
                            { "from": "idle", "to": "idle", "event": "LATER", "effects": [["emit", "ANSWERED", { "status": 200, "body": "{\"later\":true}" }]] }] } }] }]
        })))
        .expect("a program")
    }

    type Delivery = Arc<Mutex<Option<Arc<crate::kernel::mount_barrier::MountLineage>>>>;

    /// A kernel serving the hook program whose keyed asks defer.
    fn hook_sink() -> (Arc<KernelCompletionSink>, Arc<RuntimeKernel>, Delivery) {
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let config = KernelConfig {
            service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..KernelConfig::new(crate::support::THREADS)
        };
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(hook_program()).expect("registered");
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(_), .. } => IoAnswer::ServiceDeferred,
            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
        });
        let done: Arc<CompletionDone> = Arc::new(|_, _, _, _, _| {});
        let sink = attach(KernelCompletionSink::new(kernel.clone(), answer, done));
        (sink, kernel, Arc::default())
    }

    /// `Hook.LATER` queued to the program's mailbox in the delivery's lineage, as a host's work thread queues it without
    /// waiting; it does not start until the returned gate is sent on, so it is still queued when the keyed ask's
    /// completion has run.
    fn queue_later(kernel: &Arc<RuntimeKernel>, delivery: &Delivery) -> (crate::kernel::viewer_dispatch::ViewerReply, std::sync::mpsc::Sender<()>) {
        let (open, gate) = std::sync::mpsc::channel::<()>();
        let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: "Hook".to_string(), event: "LATER".to_string() };
        let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn| {
            let _ = gate.recv();
            turn.start_dispatch_program("Hook", "LATER", Value::Null)
        });
        let dispatch = crate::kernel::viewer_dispatch::ViewerDispatch::new(None, delivery.lock().clone(), start);
        match kernel.program_turn().send_program_dispatch(dispatch) {
            Ok(reply) => (reply, open),
            Err(_) => panic!("the program's mailbox did not take the dispatch"),
        }
    }

    /// The hook delivered in a lineage of its own: its handler asks a keyed `os/wait`; `between` runs before that ask's
    /// completion, which is then delivered; the delivery's answer.
    fn deliver_hook(sink: &Arc<KernelCompletionSink>, kernel: &Arc<RuntimeKernel>, delivery: &Delivery, between: impl FnOnce(&RuntimeKernel), after_completion: impl FnOnce(&crate::kernel::mount_barrier::MountLineage)) -> orbital_core_base::inbound::InboundAnswer {
        let route = kernel.inbound_route("h").expect("served");
        let wait = kernel.await_inbound(&route);
        *delivery.lock() = Some(wait.lineage());
        let keys = Mutex::new(Vec::new());
        let outcomes = {
            let scope = sink.begin_dispatch_in(None, Some(wait.lineage()));
            let answer = |ask: &crate::kernel::Answering, request: &IoRequest| {
                if let IoRequest::Os { key: Some(key), .. } = request {
                    keys.lock().push(key.clone());
                }
                scope.answer(&|request| sink.answer.answer(ask, request), request)
            };
            let turn = kernel.program_turn();
            let _chain = turn.in_lineage(Some(wait.lineage()));
            let started = turn.start_inbound(&route, [], "", None).expect("delivered");
            crate::resumable::drive_asked(kernel, started, &answer).expect("the delivering dispatch ran")
        };
        assert!(!RuntimeKernel::inbound_answered(&route, &outcomes), "the handler asked and did not answer");
        between(kernel);
        let key = keys.lock().first().cloned().expect("the handler deferred its keyed ask");
        let mut at = site(Some("DONE"), None);
        at.trait_name = "Hook".to_string();
        let completing = sink.clone();
        std::thread::spawn(move || completing.complete(&at, &key, Ok(exited(0.0)))).join().expect("completed");
        after_completion(&wait.lineage());
        wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(10)))
    }

    // G-CROSS-935: the answer comes from a program dispatch the completion queued, with no keyed call open in between.
    #[test]
    fn an_awaited_hook_answered_by_a_program_dispatch_its_completion_queued_reaches_its_caller() {
        let (sink, kernel, delivery) = hook_sink();
        let queued = Mutex::new(Vec::new());
        let answer = deliver_hook(
            &sink,
            &kernel,
            &delivery,
            |_| queued.lock().push(queue_later(&kernel, &delivery)),
            |_| {
                // The queued dispatch is ahead of the completion in the program's mailbox (EXEC-CONC-1): opening its gate
                // lets both run in order, and the wait must not answer while the queued dispatch's ticket is open.
                for (_, gate) in queued.lock().iter() {
                    gate.send(()).expect("the queued dispatch waits on its gate");
                }
            },
        );
        assert_eq!((answer.status, answer.body.as_str()), (200, r#"{"later":true}"#));
    }

    #[test]
    fn control_a_completion_that_queues_nothing_leaves_the_hook_unanswered() {
        let (sink, kernel, delivery) = hook_sink();
        let answer = deliver_hook(&sink, &kernel, &delivery, |_| {}, |_| {});
        assert_eq!(answer.status, 500);
        assert!(answer.body.contains("inbound-unanswered"), "{}", answer.body);
    }

    // G-CROSS-1186 (EXEC-INBOUND-1): a `per` delivery's row is work of the delivery: its own ask keeps the wait open, and
    // what it emits once answered reaches the wait.
    #[test]
    fn an_answer_that_follows_a_keyed_rows_deferred_ask_reaches_the_inbound_wait() {
        use crate::kernel::viewer_dispatch::{PostTo, ViewerDispatch};
        let program = from_json_value(&serde_json::json!({
            "name": "FleetApp", "inbound": ["deploy"], "typeContractVersion": 1,
            "orbitals": [{
                "name": "Work",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Desk", "linkedEntity": "Job",
                      "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }, { "event": "ANSWERED" }],
                      "listens": [{ "event": "BUILT", "triggers": "BUILT", "source": { "kind": "trait", "trait": "Line" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                          "events": [{ "key": "GO", "inbound": { "name": "deploy", "answers": "ANSWERED" } }, { "key": "BUILT" }],
                          "transitions": [
                              { "from": "idle", "to": "idle", "event": "GO", "effects": [["os/wait", 1, { "key": "host", "emit": { "success": "READ" } }]] },
                              { "from": "idle", "to": "idle", "event": "READ", "effects": [["emit", "WORK", { "key": "docs" }]] },
                              { "from": "idle", "to": "idle", "event": "BUILT", "effects": [["emit", "ANSWERED", { "status": 200, "body": "{}" }]] }] } },
                    { "name": "Line", "linkedEntity": "Job",
                      "emits": [{ "event": "BUILT", "scope": "external" }],
                      "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "WORK", "effects": [["os/wait", 7, { "key": "build", "emit": { "success": "DONE" } }]] },
                          { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "BUILT"]] }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }]
        }))
        .expect("a program");
        use crate::config::KernelConfig;
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let config = KernelConfig { service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..KernelConfig::new(crate::support::THREADS) };
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(program).expect("registered");
        let (asked, keys) = std::sync::mpsc::channel::<String>();
        let asked = Mutex::new(asked);
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), .. } => {
                asked.lock().send(key.clone()).expect("the test waits for the ask");
                IoAnswer::ServiceDeferred
            }
            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
        });
        let done: Arc<CompletionDone> = Arc::new(|_, _, _, _, _| {});
        let sink = attach(KernelCompletionSink::new(kernel.clone(), answer, done));
        let route = kernel.inbound_route("deploy").expect("served");
        let wait = kernel.await_inbound(&route);
        let started = route.clone();
        let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: started.trait_name.clone(), event: started.event.clone() };
        let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn| turn.start_inbound(&started, [], "", None));
        let outcomes = kernel.program_turn().post_dispatch(ViewerDispatch::new(None, Some(wait.lineage()), start), PostTo::Viewer).wait().expect("delivered");
        let complete = |trait_name: &str, row: &str, event: &str, key: String| {
            let mut at = site(Some(event), None);
            at.trait_name = trait_name.to_string();
            at.entity_id = row.to_string();
            let completing = sink.clone();
            std::thread::spawn(move || completing.complete(&at, &key, Ok(exited(0.0)))).join().expect("completed");
        };
        let ask = || keys.recv_timeout(std::time::Duration::from_secs(5)).expect("the step deferred its ask");
        complete("Desk", crate::process_result::RUNTIME_SINGLETON, "READ", ask());
        let key = ask();
        assert!(wait.lineage().open_tickets() > 0, "the row's ask holds no ticket of the delivery");
        complete("Line", "docs", "DONE", key);
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(10)));
        assert_eq!(answer.status, 200, "{answer:?}");
    }

    // EXEC-QUEUE-14, EXEC-INBOUND-1: a request whose message waits for its receiver's next state is open work of that
    // request, and what the message answers once released goes to the request that sent it, not to the one that released it.
    #[test]
    fn a_request_whose_message_waits_behind_a_running_one_gets_its_own_answer() {
        use crate::config::KernelConfig;
        use crate::kernel::viewer_dispatch::{PostTo, ViewerDispatch};
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let id = serde_json::json!([{ "name": "id", "type": "string" }]);
        let program = from_json_value(&serde_json::json!({
            "name": "DeskApp", "inbound": ["ask"], "typeContractVersion": 1,
            "orbitals": [{
                "name": "Work",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "asked", "type": "string" }] },
                "traits": [
                    { "name": "Desk", "linkedEntity": "Job",
                      "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": id }, { "event": "ANSWERED" }],
                      "listens": [{ "event": "WORKED", "triggers": "WORKED", "source": { "kind": "trait", "trait": "Line" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                          "events": [{ "key": "ASK", "inbound": { "name": "ask", "answers": "ANSWERED" } }, { "key": "WORKED" }],
                          "transitions": [
                              { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "WORK", { "id": "@payload.rawBody" }]] },
                              { "from": "idle", "to": "idle", "event": "WORKED", "effects": [["emit", "ANSWERED", { "status": 200, "body": "@payload.id" }]] }] } },
                    { "name": "Line", "linkedEntity": "Job",
                      "emits": [{ "event": "WORKED", "scope": "external", "payloadSchema": id }],
                      "listens": [{ "event": "WORK", "triggers": "WORK", "source": { "kind": "trait", "trait": "Desk" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "working" }], "transitions": [
                          { "from": "idle", "to": "working", "event": "WORK", "effects": [["set", "@entity.asked", "@payload.id"], ["os/wait", 7, { "key": "@payload.id", "emit": { "success": "DONE" } }]] },
                          { "from": "working", "to": "idle", "event": "DONE", "effects": [["emit", "WORKED", { "id": "@entity.asked" }]] }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }]
        }))
        .expect("a program");
        let config = KernelConfig { service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..KernelConfig::new(crate::support::THREADS) };
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(program).expect("registered");
        let (asked, keys) = std::sync::mpsc::channel::<String>();
        let asked = Mutex::new(asked);
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), .. } => {
                asked.lock().send(key.clone()).expect("the test waits for the ask");
                IoAnswer::ServiceDeferred
            }
            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
        });
        let done: Arc<CompletionDone> = Arc::new(|_, _, _, _, _| {});
        let sink = attach(KernelCompletionSink::new(kernel.clone(), answer, done));
        let route = kernel.inbound_route("ask").expect("served");
        let post = |body: &'static str| {
            let wait = kernel.await_inbound(&route);
            let started = route.clone();
            let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: started.trait_name.clone(), event: started.event.clone() };
            let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn| turn.start_inbound(&started, [], body, None));
            let outcomes = kernel.program_turn().post_dispatch(ViewerDispatch::new(None, Some(wait.lineage()), start), PostTo::Viewer).wait().expect("delivered");
            (wait, outcomes)
        };
        let finish = |key: String| {
            let mut at = site(Some("DONE"), None);
            at.trait_name = "Line".to_string();
            let completing = sink.clone();
            std::thread::spawn(move || completing.complete(&at, &key, Ok(exited(0.0)))).join().expect("completed");
        };
        let ask = |of: &str| keys.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_else(|error| panic!("the step of `{of}` deferred no ask: {error}"));
        let limit = Some(std::time::Duration::from_secs(5));
        let (first, first_outcomes) = post("a");
        let first_key = ask("a");
        let (second, second_outcomes) = post("b");
        let (third, third_outcomes) = post("c");
        assert!(second.lineage().open_tickets() > 0, "the waiting message is no open work of its request");
        finish(first_key);
        let first = first.answer(&first_outcomes, || false, limit);
        assert_eq!((first.status, first.body.as_str()), (200, "a"), "{first:?}");
        finish(ask("b"));
        let second = second.answer(&second_outcomes, || false, limit);
        assert_eq!((second.status, second.body.as_str()), (200, "b"), "{second:?}");
        finish(ask("c"));
        let third = third.answer(&third_outcomes, || false, limit);
        assert_eq!((third.status, third.body.as_str()), (200, "c"), "{third:?}");
    }

    // G-STD-773, the shape of std-mcp-http: the hook's trait hands two messages (a self-loop setup, then the work) to a
    // protocol trait that is busy with an earlier request, and the answer comes back through the hook's trait.
    #[test]
    fn a_request_whose_two_messages_wait_behind_a_busy_protocol_gets_its_answer_back_through_the_hook() {
        use crate::config::KernelConfig;
        use crate::kernel::viewer_dispatch::{PostTo, ViewerDispatch};
        use orbital_core_base::effect_types::RuntimeEnvironment;
        let id = serde_json::json!([{ "name": "id", "type": "string" }]);
        let program = from_json_value(&serde_json::json!({
            "name": "McpShape", "inbound": ["ask"], "typeContractVersion": 1,
            "orbitals": [{
                "name": "Work",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "asked", "type": "string" }] },
                "traits": [
                    { "name": "Front", "linkedEntity": "Job",
                      "emits": [{ "event": "SERVE", "scope": "external" }, { "event": "MESSAGE", "scope": "external", "payloadSchema": id }, { "event": "ANSWERED" }],
                      "listens": [{ "event": "REPLY", "triggers": "REPLIED", "source": { "kind": "trait", "trait": "Rpc" } }],
                      "stateMachine": { "states": [{ "name": "open", "isInitial": true }],
                          "events": [{ "key": "ASK", "inbound": { "name": "ask", "answers": "ANSWERED" } }, { "key": "REPLIED" }],
                          "transitions": [
                              { "from": "open", "to": "open", "event": "ASK", "effects": [["emit", "SERVE", {}], ["emit", "MESSAGE", { "id": "@payload.rawBody" }]] },
                              { "from": "open", "to": "open", "event": "REPLIED", "effects": [["emit", "ANSWERED", { "status": 200, "body": "@payload.id" }]] }] } },
                    { "name": "Rpc", "linkedEntity": "Job",
                      "emits": [{ "event": "REPLY", "scope": "external", "payloadSchema": id }],
                      "listens": [
                          { "event": "SERVE", "triggers": "SERVE", "source": { "kind": "trait", "trait": "Front" } },
                          { "event": "MESSAGE", "triggers": "MESSAGE", "source": { "kind": "trait", "trait": "Front" } }],
                      "stateMachine": { "states": [{ "name": "ready", "isInitial": true }, { "name": "calling" }], "transitions": [
                          { "from": "ready", "to": "ready", "event": "SERVE", "effects": [] },
                          { "from": "ready", "to": "calling", "event": "MESSAGE", "effects": [["set", "@entity.asked", "@payload.id"], ["os/wait", 7, { "key": "@payload.id", "emit": { "success": "DONE" } }]] },
                          { "from": "calling", "to": "ready", "event": "DONE", "effects": [["emit", "REPLY", { "id": "@entity.asked" }]] }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Front" }, { "ref": "Rpc" }] }] }]
        }))
        .expect("a program");
        let config = KernelConfig { service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..KernelConfig::new(crate::support::THREADS) };
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(program).expect("registered");
        let (asked, keys) = std::sync::mpsc::channel::<String>();
        let asked = Mutex::new(asked);
        let answer: Arc<dyn CompletionAnswerer> = answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), .. } => {
                asked.lock().send(key.clone()).expect("the test waits for the ask");
                IoAnswer::ServiceDeferred
            }
            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
        });
        let done: Arc<CompletionDone> = Arc::new(|_, _, _, _, _| {});
        let sink = attach(KernelCompletionSink::new(kernel.clone(), answer, done));
        let route = kernel.inbound_route("ask").expect("served");
        let post = |body: &'static str| {
            let wait = kernel.await_inbound(&route);
            let started = route.clone();
            let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: started.trait_name.clone(), event: started.event.clone() };
            let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn| turn.start_inbound(&started, [], body, None));
            let outcomes = kernel.program_turn().post_dispatch(ViewerDispatch::new(None, Some(wait.lineage()), start), PostTo::Viewer).wait().expect("delivered");
            (wait, outcomes)
        };
        let finish = |key: String| {
            let mut at = site(Some("DONE"), None);
            at.trait_name = "Rpc".to_string();
            let completing = sink.clone();
            std::thread::spawn(move || completing.complete(&at, &key, Ok(exited(0.0)))).join().expect("completed");
        };
        let ask = || keys.recv_timeout(std::time::Duration::from_secs(5)).expect("the step deferred its ask");
        let limit = Some(std::time::Duration::from_secs(5));
        let (first, first_outcomes) = post("a");
        let first_key = ask();
        let (second, second_outcomes) = post("b");
        assert!(second.lineage().open_tickets() > 0, "the waiting messages are no open work of their request");
        finish(first_key);
        let first = first.answer(&first_outcomes, || false, limit);
        assert_eq!((first.status, first.body.as_str()), (200, "a"), "{first:?}");
        finish(ask());
        let second = second.answer(&second_outcomes, || false, limit);
        assert_eq!((second.status, second.body.as_str()), (200, "b"), "{second:?}");
    }

    // The answer is emitted inside the cascade of a dispatch a keyed `program/dispatch` runs (SelfSubstrate::run_as posts it in the asker's lineage), before the call completes.
    #[test]
    fn an_awaited_hook_answered_inside_a_keyed_program_dispatchs_cascade_reaches_its_caller() {
        let (sink, kernel, delivery) = hook_sink();
        let lineage = Arc::clone(&delivery);
        let answer = deliver_hook(&sink, &kernel, &delivery, |kernel| {
            let turn = kernel.program_turn();
            let _chain = turn.in_lineage(lineage.lock().clone());
            turn.dispatch_continuing("Hook", None, "LATER", Value::Null, None, None).expect("the substrate's dispatch ran");
        }, |_| {});
        assert_eq!((answer.status, answer.body.as_str()), (200, r#"{"later":true}"#));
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
        assert!(completions.message("read", lease, &site(Some("OK"), None), Value::Null, Taken::unawaited()));
        assert_eq!(*closer.seen_after_close.lock(), vec![vec!["read".to_string()]], "the message's dispatch is still an open call");
        assert!(completions.live_keys().is_empty(), "once its dispatch has run, the closed stream is no open call");
        assert!(
            !completions.message("read", lease, &site(Some("OK"), None), Value::Null, Taken::unawaited()),
            "a closed stream takes no message"
        );
    }
    // G-ORBITAL-CORE-381: a deferred substrate op (a program/dispatch leg) waits on its dispatch, whose own I/O asks run on
    // the asking program's share of the I/O lane; deferred past that share, the legs must not hold it.
    #[test]
    fn g_orbital_core_381_substrate_legs_past_an_owners_io_share_all_answer() {
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let completions = handles.completions.clone();
        let owner = Arc::as_ptr(&completions) as usize;
        let legs = crate::os_host::workers::MAX_WORKERS / 4 + 4;
        let (done, landed) = std::sync::mpsc::channel();
        for n in 0..legs {
            let done = done.clone();
            let answer = Completions::defer_substrate(&completions, &format!("leg-{n}"), &rows_site(), "program/dispatch", &[], move || {
                let (io, io_done) = std::sync::mpsc::channel();
                crate::os_host::workers::Workers::shared().submit_for(owner, move || { let _ = io.send(()); }).unwrap();
                let answered = io_done.recv_timeout(std::time::Duration::from_secs(20)).is_ok();
                let _ = done.send(answered);
                Ok(Value::Null)
            });
            assert!(matches!(answer, IoAnswer::ServiceDeferred), "leg {n}: {answer:?}");
        }
        let answered = (0..legs).filter(|_| landed.recv_timeout(std::time::Duration::from_secs(30)).unwrap_or(false)).count();
        assert_eq!(answered, legs, "every leg's I/O ask ran while the legs waited");
        drop(handles);
    }

    // Control: I/O jobs alone past the owner's share still queue and all run (the share bounds, it never drops).
    #[test]
    fn control_io_jobs_past_an_owners_share_queue_and_all_run() {
        let owner = 0x380_usize;
        let jobs = crate::os_host::workers::MAX_WORKERS / 4 + 4;
        let (done, ran) = std::sync::mpsc::channel();
        for _ in 0..jobs {
            let done = done.clone();
            crate::os_host::workers::Workers::shared().submit_for(owner, move || { let _ = done.send(()); }).unwrap();
        }
        let count = (0..jobs).filter(|_| ran.recv_timeout(std::time::Duration::from_secs(20)).is_ok()).count();
        assert_eq!(count, jobs);
    }
}
