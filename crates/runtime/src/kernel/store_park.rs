//! EXEC-STORE-4, EXEC-STORE-7: a store ask is a message to its driver's process, which alone keeps the calls that driver
//! answers. The asker parks on its call's reply slot. In its own turn the driver answers the ask from a kept read, lets it
//! follow an identical open one, sends it to a frame of its own, or keeps it until its turn comes; the dispatch of the
//! driver's work that replies ends the call, or, once the driver's run has parked, the last of the work booked for it does.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::call::{CallSlot, Down};
use super::owners::OwnerPool;
use super::process::{CallChain, Origin, ProcessId, Work};
use super::resumable::DispatchOutcomes;
use super::RuntimeKernel;
use crate::resumable::{DispatchError, IoRequest, StoreAsk};
use crate::store_driver::{reply_key, REPLY_EVENTS, ROWS_IDS, ROWS_LISTED, ROWS_PAGE, ROW_FOUND};
use orbital_core_base::effect_types::Effect;
use orbital_core_base::sync::{Mutex, OnceLock};
use core::hash::{BuildHasher, Hash, Hasher};
use std::sync::{Arc, Weak};

/// A host without threads answers each read inside its own dispatch: no two are in flight, so nothing is shared.
const SHARES: bool = cfg!(all(feature = "std", not(target_arch = "wasm32")));

/// An open call or keyed ask older than this is logged once, at WARN, when the kernel's tables are read. It ends
/// nothing (no timeout on a call, owner 2026-11-30): a reply takes milliseconds to a few seconds and a host's own
/// network asks give up within 30 s, so a minute open is an answer that is most likely lost.
pub(crate) const OPEN_CALL_REPORT_MS: f64 = 60_000.0;

/// EXEC-STORE-8: the most landed reads a store driver keeps; a new one past it drops the oldest.
pub(crate) const READ_CACHE_ENTRIES: usize = 1024;

/// Whether `outcomes` carry the driver's reply to the ask `key`.
pub(crate) fn carries_reply(key: &str, outcomes: &DispatchOutcomes) -> bool {
    reply_keys(outcomes).contains(&key)
}

pub(crate) fn reply_keys(outcomes: &DispatchOutcomes) -> Vec<&str> {
    outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter_map(|er| match &er.effect {
            Effect::Emit { event, payload } if REPLY_EVENTS.contains(&event.as_str()) => reply_key(payload),
            _ => None,
        })
        .collect()
}

/// What a call's reply slot holds: the outcomes of the dispatch that replied (none when the work settled without a
/// reply), or why the driver ended before it could reply. [`Down::Crashed`] and [`Down::Refused`] are the driver's pass
/// failing, which ends the asking dispatch as it would have in place ([`driver_failure`]).
pub(crate) type CallReply = Result<Arc<DispatchOutcomes>, Down>;

pub(crate) use super::call::Wake;

/// The error that ends the asking dispatch when `reply` says the driver's pass crashed or was refused.
pub(crate) fn driver_failure(reply: &CallReply) -> Option<DispatchError> {
    match reply {
        Err(down @ (Down::Crashed(_) | Down::Refused(_))) => Some(DispatchError::Down(down.clone())),
        _ => None,
    }
}

/// One asker's call, held by the asker and by the driver that answers it.
#[derive(Clone)]
pub(crate) struct StoreCall(Arc<Asking>);

struct Asking {
    key: String,
    slot: CallSlot<Arc<DispatchOutcomes>>,
    /// The key the driver's reply carries when it is another ask's: the read this one shares, or a kept one.
    answered_as: OnceLock<String>,
}

impl std::fmt::Debug for StoreCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreCall").field("key", &self.0.key).field("answered_as", &self.0.answered_as.get()).field("replied", &self.ready()).finish()
    }
}

impl StoreCall {
    pub(crate) fn new(key: &str, landing: Option<super::call::Landing>) -> Self {
        StoreCall(Arc::new(Asking { key: key.to_string(), slot: CallSlot::new(String::new(), landing), answered_as: OnceLock::new() }))
    }

    /// The key of the ask whose frame answers this call: its own, or that of the read it shares.
    pub(crate) fn key(&self) -> &str {
        self.0.answered_as.get().unwrap_or(&self.0.key)
    }

    /// What a wait on this call rests on: the waits the frame answering it publishes, or, for a call that shares a read,
    /// that read's.
    pub(crate) fn frame_work(&self) -> Work {
        Work::Call(self.chain())
    }

    fn chain(&self) -> Arc<CallChain> {
        self.0.slot.chain_of(|| ProcessId::store_call(&self.0.key))
    }

    /// Whether another ask's reply answers this call.
    #[cfg(test)]
    pub(crate) fn follows(&self) -> bool {
        self.0.answered_as.get().is_some()
    }

    pub(crate) fn ready(&self) -> bool {
        self.0.slot.ready()
    }

    pub(crate) fn reply(&self) -> Option<CallReply> {
        self.0.slot.reply()
    }

    /// Run `wake` once the reply has landed, at once when it already has; every wake registered runs.
    pub(crate) fn when_ready(&self, wake: Wake) {
        self.0.slot.when_ready(wake);
    }

    /// A caller that cannot wait in place ends its own call with no reply; a reply that came first stands.
    pub(crate) fn give_up(&self) {
        self.0.slot.fill(Ok(Arc::default()));
    }

    /// End this asker's call, and no other, for `down`; a reply that came first stands.
    pub(crate) fn end(&self, down: Down) {
        self.0.slot.fill(Err(down));
    }
}

/// The askers one ask to a driver answers. Dropped unanswered (the driver's process or its mail went with the kernel), it
/// ends them: an ask never waits forever.
struct Callers {
    driver: String,
    calls: Vec<StoreCall>,
}

impl Callers {
    fn answer(&mut self, reply: &CallReply) {
        for call in std::mem::take(&mut self.calls) {
            call.0.slot.fill(reply.clone());
        }
    }
}

impl Drop for Callers {
    fn drop(&mut self) {
        let Some(first) = self.calls.first() else { return };
        let down = Down::Ended(format!("store driver {} ended before it replied to ask {}", self.driver, first.0.key));
        for call in std::mem::take(&mut self.calls) {
            call.end(down.clone());
        }
    }
}

/// What the process of an open call's frame holds of the call (EXEC-CONC-14): the chain its waits are published on and
/// the works and processes of every asker, written by the driver alone. The process lives until the call ends.
pub(crate) struct FrameCall {
    /// The call of the ask the frame answers, whose chain is the frame's.
    call: StoreCall,
    /// The process that keeps the call.
    driver: ProcessId,
    /// `None` once the call has ended. No other lock is taken while it is held.
    heard: Mutex<Option<Heard>>,
    /// The frame's process, told when the call ends.
    home: OnceLock<(Weak<OwnerPool>, ProcessId)>,
}

struct Heard {
    origin: Origin,
    askers: Vec<ProcessId>,
}

impl FrameCall {
    fn new(call: StoreCall, driver: ProcessId, origin: Origin, asker: ProcessId) -> Arc<Self> {
        Arc::new(FrameCall { call, driver, heard: Mutex::new(Some(Heard { origin, askers: vec![asker] })), home: OnceLock::new() })
    }

    pub(crate) fn open(&self) -> bool {
        self.heard.lock().is_some()
    }

    pub(crate) fn chain(&self) -> Option<Arc<CallChain>> {
        self.open().then(|| self.call.chain())
    }

    pub(crate) fn origin(&self) -> Origin {
        self.heard.lock().as_ref().map_or_else(Origin::root, |heard| heard.origin.clone())
    }

    pub(crate) fn askers(&self) -> Vec<ProcessId> {
        self.heard.lock().as_ref().map_or_else(Vec::new, |heard| heard.askers.clone())
    }

    pub(crate) fn driver(&self) -> &ProcessId {
        &self.driver
    }

    /// `asker`, of `origin`'s works, waits for this call's reply too.
    fn joined_by(&self, asker: ProcessId, origin: &Origin) {
        if let Some(heard) = self.heard.lock().as_mut() {
            heard.askers.push(asker);
            heard.origin.join(origin);
        }
    }

    /// This is `frame`, a process of `pool`, from here on.
    pub(crate) fn hosted(self: &Arc<Self>, pool: &Arc<OwnerPool>, frame: &ProcessId) -> Arc<Self> {
        let _ = self.home.set((Arc::downgrade(pool), frame.clone()));
        Arc::clone(self)
    }

    /// The driver's work for this call deferred the host ask `work`: the call waits for it too.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn book(&self, work: &str) {
        self.tell(|key| DriverMail::Booked { key, work: work.to_string() });
    }

    /// The booking of `work`, answered when the guard drops (its completion has run, whatever it did).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn booked(self: Arc<Self>, work: &str) -> BookedWork {
        BookedWork { frame: self, work: work.to_string() }
    }

    /// The driver's own run ended without a reply: the call waits for the work booked for it, and ends with no reply at
    /// once when none is open.
    pub(crate) fn park(&self) {
        self.tell(|key| DriverMail::Parked { key });
    }

    /// Mail the driver a fact of this call while it is open.
    fn tell(&self, mail: impl FnOnce(String) -> DriverMail) {
        if let Some(pool) = self.open().then(|| self.home.get()).flatten().and_then(|(pool, _)| pool.upgrade()) {
            pool.tell_driver(self.driver.clone(), mail(self.call.0.key.clone()));
        }
    }

    fn end(&self) {
        if self.heard.lock().take().is_none() {
            return;
        }
        if let Some((pool, frame)) = self.home.get() {
            if let Some(pool) = pool.upgrade() {
                pool.frame_call_ended(frame);
            }
        }
    }
}

/// One booked ask of a store call's work: dropped once its completion has run (or the host ended it), it tells the
/// driver the ask is answered; the last one of a parked call ends that call with no reply.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct BookedWork {
    frame: Arc<FrameCall>,
    work: String,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for BookedWork {
    fn drop(&mut self) {
        let work = std::mem::take(&mut self.work);
        self.frame.tell(|key| DriverMail::Answered { key, work });
    }
}

/// The registrations a store driver answers to (EXEC-STORE-4): when the whole program, and when the driver's orbital,
/// was last registered. An ask made before either is answered by neither definition.
#[derive(Clone, Copy, Default)]
pub(crate) struct Registration {
    pub(crate) program: u64,
    pub(crate) driver: u64,
}

impl Registration {
    pub(crate) fn since(self) -> u64 {
        self.program.max(self.driver)
    }

    /// Whether what was made under `under` registrations predates one of these.
    pub(crate) fn outdates(self, under: u64) -> bool {
        under < self.since()
    }
}

/// The first pass of a store ask's driver, run as the first message of the ask's frame mailbox (EXEC-STORE-4): every
/// completion of the frame's asks queues behind it.
pub(crate) struct DriverPass {
    pub(crate) ask: Arc<StoreAsk>,
    pub(crate) frame: Arc<FrameCall>,
    /// What the asking step stepped in when it asked; the frame's turn starts from it.
    pub(crate) context: Arc<super::viewer_scope::RunContext>,
    /// The works of the turn that asked.
    pub(crate) origin: Origin,
    /// The registrations counted when the ask was made.
    pub(crate) under: u64,
}

impl DriverPass {
    pub(crate) fn key(&self) -> &str {
        &self.ask.key
    }

    pub(crate) fn call(&self) -> &StoreCall {
        &self.frame.call
    }
}

/// A message to a store driver's process.
pub(crate) enum DriverMail {
    Ask(Box<Asked>),
    /// A finished dispatch of the driver's work replied to the ask `key`.
    Replied { key: String, outcomes: Arc<DispatchOutcomes> },
    /// The driver's work for `key` deferred the host ask `work`: the call waits for it too.
    #[cfg(not(target_arch = "wasm32"))]
    Booked { key: String, work: String },
    /// The completion of that ask has run, or the host ended it.
    #[cfg(not(target_arch = "wasm32"))]
    Answered { key: String, work: String },
    /// The driver's run for `key` ended with no reply.
    Parked { key: String },
    /// The driver's pass for `key` failed, crashed or was refused.
    Failed { key: String, down: Down },
    /// The driver, or its whole program, was registered again: the turn reads the registrations and ends what predates them.
    Registered(Arc<super::scheduler::host_wait::OwnersAnswer>),
    /// A reader of the kernel's counts found a call open past [`OPEN_CALL_REPORT_MS`] that is not logged yet.
    Overdue,
}

/// One ask as its driver's process hears it.
pub(crate) struct Asked {
    ask: Arc<StoreAsk>,
    callers: Callers,
    asker: ProcessId,
    /// A step's own ask: it may share a read with another, and its write is one the shared reads look out for. A seed, an
    /// index ensure and a resolve's read are not (EXEC-STORE-6, EXEC-STORE-7).
    shared: bool,
    /// The stores the ask writes that its driver declares it writes one at a time (`serialWrites`).
    serial: Vec<Box<str>>,
    context: Arc<super::viewer_scope::RunContext>,
    origin: Origin,
    /// The registrations counted when the ask was made.
    under: u64,
}

impl Asked {
    pub(crate) fn new(ask: &StoreAsk, call: StoreCall, asker: ProcessId, shared: bool, serial: Vec<Box<str>>, context: Arc<super::viewer_scope::RunContext>, origin: Origin) -> Self {
        Asked { callers: Callers { driver: ask.driver.clone(), calls: vec![call] }, ask: Arc::new(ask.clone()), asker, shared, serial, context, origin, under: 0 }
    }

    pub(crate) fn under(mut self, registrations: u64) -> Self {
        self.under = registrations;
        self
    }
}

impl DriverMail {
    pub(crate) fn op(&self) -> Option<super::viewer_scope::OpId> {
        match self {
            DriverMail::Ask(asked) => asked.context.op(),
            _ => None,
        }
    }

    /// The driver's full mailbox refused this message: an ask's asker hears it.
    pub(crate) fn refuse(self, why: String) {
        if let DriverMail::Ask(mut asked) = self {
            asked.callers.answer(&Err(Down::Refused(why)));
        }
    }
}

struct OpenCall {
    ask: Arc<StoreAsk>,
    frame: Arc<FrameCall>,
    callers: Callers,
    shares: bool,
    /// A read that may be kept once it lands (EXEC-STORE-8): no write to its entity started while it was in flight.
    keeps: bool,
    /// When the call opened, by the kernel's dispatch clock.
    opened_ms: f64,
    /// Logged once as open past [`OPEN_CALL_REPORT_MS`].
    reported: bool,
    /// The stores this call writes that its driver writes one at a time (`serialWrites`); empty for any other call.
    serial: Vec<Box<str>>,
    /// The call's driver pass, kept while another write [`blocks`] it or no place is free.
    held: Option<Box<DriverPass>>,
    /// The stores of `serial` the pass takes its turn on: all but those an open write that caused this one holds.
    waits_on: Vec<Box<str>>,
    /// The call takes a place of its driver's `maxOpen`: all but an ask an open call of the driver made.
    counted: bool,
    /// The registrations counted when the ask was made.
    under: u64,
    /// The driver's run has ended: from now on the call ends with no reply once its booked work is answered.
    parked: bool,
    /// The host keys of the driver's deferred asks booked for this call and not yet answered, once per booking.
    work: Vec<String>,
}

impl Drop for OpenCall {
    fn drop(&mut self) {
        self.frame.end();
    }
}

impl OpenCall {
    fn sent(&self) -> bool {
        self.held.is_none()
    }

    fn age_ms(&self, now: f64) -> f64 {
        (now - self.opened_ms).max(0.0)
    }

    /// Open past [`OPEN_CALL_REPORT_MS`] and not logged yet.
    fn overdue(&self, now: f64) -> bool {
        !self.reported && self.age_ms(now) >= OPEN_CALL_REPORT_MS
    }

    /// The driver's own run ended and work it booked has not: a reply can still come.
    fn awaits_work(&self) -> bool {
        self.parked && !self.work.is_empty()
    }

    /// `origin`'s work is part of this call's.
    fn caused(&self, origin: &Origin) -> bool {
        origin.part_of(&Work::Frame(Arc::from(self.ask.key.as_str())))
    }
}

/// `other` holds up a write to `stores` (EXEC-STORE-4): it writes one of them and either opened first or is already at the
/// driver. A write the driver's own open call made (`counted` is false) waits only for one at the driver: an unsent one may
/// itself wait for the place that open call holds. The one rule both the sending and the releasing read.
fn blocks(other: &OpenCall, opened_first: bool, stores: &[Box<str>], counted: bool) -> bool {
    (opened_first && counted || other.sent()) && other.serial.iter().any(|store| stores.contains(store))
}

fn entity_of(request: &IoRequest) -> Option<&str> {
    match request {
        IoRequest::ReadRow { entity_type, .. }
        | IoRequest::ListRows { entity_type, .. }
        | IoRequest::QueryRows { entity_type, .. } => Some(entity_type),
        _ => None,
    }
}

/// Whether `write` writes the entity `read` reads.
fn writes_what(write: &IoRequest, read: &IoRequest) -> bool {
    match (write, entity_of(read)) {
        (IoRequest::WriteRows { batch, .. }, Some(entity)) => batch.ops.iter().any(|op| op.entity_type() == entity),
        _ => false,
    }
}

/// The landed reads a driver keeps for the `maxAgeMs` their replies carry (EXEC-STORE-8), indexed by [`KeptReads::hash_of`];
/// equal requests alone decide which one answers.
#[derive(Default)]
struct KeptReads {
    reads: hashbrown::HashTable<Kept>,
    hasher: hashbrown::DefaultHashBuilder,
    /// The order the next read is kept in: the lowest one held is the oldest.
    next: u64,
}

/// A landed read kept until `until_ms` by the dispatch clock, answered under the key of the `ask` that made it.
struct Kept {
    ask: Arc<StoreAsk>,
    reply: Arc<DispatchOutcomes>,
    until_ms: f64,
    hash: u64,
    order: u64,
}

impl KeptReads {
    /// Hashes borrowed scalar fields of the ask only, so equal asks always hash alike and a lookup allocates nothing.
    fn hash_of(&self, request: &IoRequest) -> u64 {
        let mut state = self.hasher.build_hasher();
        core::mem::discriminant(request).hash(&mut state);
        entity_of(request).hash(&mut state);
        match request {
            IoRequest::ReadRow { id, collection, .. } => (collection, id).hash(&mut state),
            IoRequest::ListRows { collection, limit, .. } => (collection, limit).hash(&mut state),
            IoRequest::QueryRows { collection, query, project, .. } => {
                (collection, query.offset, query.limit).hash(&mut state);
                core::mem::discriminant(project).hash(&mut state);
                if let Some(order) = &query.order {
                    order.field.hash(&mut state);
                    core::mem::discriminant(&order.direction).hash(&mut state);
                }
            }
            _ => {}
        }
        state.finish()
    }

    /// The kept read identical to `request`: the key it answers under and its reply. An expired one is dropped.
    fn answer(&mut self, request: &IoRequest, now: f64) -> Option<(String, Arc<DispatchOutcomes>)> {
        let hash = self.hash_of(request);
        let found = self.reads.find_entry(hash, |read| read.ask.request == *request).ok()?;
        if found.get().until_ms <= now {
            found.remove();
            return None;
        }
        let read = found.get();
        Some((read.ask.key.clone(), Arc::clone(&read.reply)))
    }

    fn keep(&mut self, ask: &Arc<StoreAsk>, reply: &Arc<DispatchOutcomes>, now: f64, ms: f64) {
        let hash = self.hash_of(&ask.request);
        if let Ok(found) = self.reads.find_entry(hash, |read| read.ask.request == ask.request) {
            found.remove();
        }
        if self.reads.len() >= READ_CACHE_ENTRIES {
            self.reads.retain(|read| read.until_ms > now);
        }
        if self.reads.len() >= READ_CACHE_ENTRIES {
            if let Some((hash, order)) = self.reads.iter().min_by_key(|read| read.order).map(|read| (read.hash, read.order)) {
                if let Ok(oldest) = self.reads.find_entry(hash, |read| read.order == order) {
                    oldest.remove();
                }
            }
        }
        let order = self.next;
        self.next += 1;
        self.reads.insert_unique(hash, Kept { ask: Arc::clone(ask), reply: Arc::clone(reply), until_ms: now + ms, hash, order }, |read| read.hash);
    }
}

/// The `maxAgeMs` of the read reply to `key` in `outcomes`: a whole number of milliseconds of at least 1.
fn kept_for(key: &str, outcomes: &DispatchOutcomes) -> Option<f64> {
    const KEPT: [&str; 4] = [ROW_FOUND, ROWS_LISTED, ROWS_PAGE, ROWS_IDS];
    outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .find_map(|er| match &er.effect {
            Effect::Emit { event, payload } if KEPT.contains(&event.as_str()) && reply_key(payload) == Some(key) => {
                payload.get_path("maxAgeMs").as_deref().and_then(|v| v.as_number())
            }
            _ => None,
        })
        .filter(|ms| *ms >= 1.0 && ms.fract() == 0.0)
}

/// What a driver's turn reads beside its message.
pub(crate) struct DriverFacts<'a> {
    /// The most asks the driver declares it answers at the same time (`maxOpen`); `None` for no bound.
    pub(crate) max_open: Option<usize>,
    pub(crate) now: f64,
    /// The number a follower's wait goes by.
    pub(crate) wait: u64,
    pub(crate) registered: Registration,
    /// Whether a call of `origin`'s works waiting on the open call of `chain` would close a wait cycle (EXEC-CONC-14).
    pub(crate) declines: &'a dyn Fn(Arc<CallChain>, &Origin) -> bool,
}

/// What a driver's turn sends once its message has run.
#[derive(Default)]
pub(crate) struct DriverSends {
    ended: Vec<(OpenCall, CallReply)>,
    answered: Option<(Callers, CallReply)>,
    pub(crate) passes: Vec<Box<DriverPass>>,
    /// The process whose wait now rests on another ask's call, and the works that wait is part of.
    pub(crate) moved: Option<(ProcessId, Origin)>,
}

impl DriverSends {
    /// Answer the askers of every call that ended. Called off every process's lock: each answer wakes its asker.
    pub(crate) fn answer(&mut self) {
        for (mut call, reply) in std::mem::take(&mut self.ended) {
            tracing::debug!(key = %call.ask.key, callers = call.callers.calls.len(), failed = reply.is_err(), "store-call: ended");
            call.frame.end();
            call.callers.answer(&reply);
        }
        if let Some((mut callers, reply)) = self.answered.take() {
            callers.answer(&reply);
        }
    }
}

/// Why an ask made under `under` registrations is answered by no definition.
fn registered_again(ask: &StoreAsk, under: u64, registered: Registration) -> Down {
    let StoreAsk { driver, key, .. } = ask;
    Down::ReRegistered(if under < registered.program {
        format!("the program was registered again before store driver {driver} replied to ask {key}")
    } else {
        format!("store driver {driver} was registered again before it replied to ask {key}")
    })
}

/// A store driver's process: the calls it answers now, in the order they opened, and the reads it keeps.
#[derive(Default)]
pub(crate) struct DriverCalls {
    open: Vec<OpenCall>,
    kept: KeptReads,
    /// The registration the kept reads were landed under or after.
    seen: u64,
}

impl DriverCalls {
    /// Nothing is open and nothing is kept: the process may leave.
    pub(crate) fn is_empty(&self) -> bool {
        self.open.is_empty() && self.kept.reads.is_empty()
    }

    pub(crate) fn open_count(&self) -> usize {
        self.open.len()
    }

    pub(crate) fn booked_count(&self) -> usize {
        self.open.iter().map(|call| call.work.len()).sum()
    }

    /// The age of the oldest open call, 0 when none, and whether a call is overdue ([`OpenCall::overdue`]). A read only:
    /// the driver's own turn logs ([`DriverMail::Overdue`]).
    pub(crate) fn oldest_age_ms(&self, now: f64) -> (f64, bool) {
        let oldest = self.open.iter().map(|call| call.age_ms(now)).fold(0.0, f64::max);
        (oldest, self.open.iter().any(|call| call.overdue(now)))
    }

    /// Log each overdue call, once. The calls stay open.
    fn report_overdue(&mut self, now: f64) {
        for call in self.open.iter_mut().filter(|call| call.overdue(now)) {
            call.reported = true;
            tracing::warn!(key = %call.ask.key, driver = %call.ask.driver, entity = ?entity_of(&call.ask.request), parked = call.parked, callers = call.callers.calls.len(), work = call.work.len(), age_ms = call.age_ms(now) as u64, "store-call: open past the report age, still waiting for its driver's reply");
        }
    }

    /// One turn of the driver's process.
    pub(crate) fn take(&mut self, mail: DriverMail, facts: &DriverFacts<'_>) -> DriverSends {
        let mut sends = DriverSends::default();
        let since = facts.registered.since();
        if since > self.seen {
            self.seen = since;
            self.kept.reads.clear();
        }
        let mut ask = None;
        // What this message itself ends goes first: a reply made before a registration still answers its askers.
        match mail {
            DriverMail::Ask(asked) => ask = Some(asked),
            DriverMail::Replied { key, outcomes } => {
                if let Some(call) = self.leave(&key) {
                    if let Some(ms) = (call.keeps && !facts.registered.outdates(call.under)).then(|| kept_for(&key, &outcomes)).flatten() {
                        self.kept.keep(&call.ask, &outcomes, facts.now, ms);
                    }
                    sends.ended.push((call, Ok(outcomes)));
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            DriverMail::Booked { key, work } => {
                if let Some(call) = self.open.iter_mut().find(|call| call.ask.key == key) {
                    call.work.push(work);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            DriverMail::Answered { key, work } => {
                if let Some(call) = self.open.iter_mut().find(|call| call.ask.key == key) {
                    if let Some(one) = call.work.iter().position(|booked| *booked == work) {
                        call.work.remove(one);
                    }
                }
                self.leave_settled(&key, &mut sends);
            }
            DriverMail::Parked { key } => {
                if let Some(call) = self.open.iter_mut().find(|call| call.ask.key == key) {
                    call.parked = true;
                }
                self.leave_settled(&key, &mut sends);
            }
            DriverMail::Failed { key, down } => sends.ended.extend(self.leave(&key).map(|call| (call, Err(down)))),
            DriverMail::Registered(_) => {}
            DriverMail::Overdue => self.report_overdue(facts.now),
        }
        // Before anything is released: a held pass of an older registration is never sent.
        self.end_registered_before(facts.registered, &mut sends);
        if let Some(asked) = ask {
            self.asked(*asked, facts, &mut sends);
        }
        self.release(facts, &mut sends);
        sends
    }

    /// A parked call with no booked work left ends with no reply.
    fn leave_settled(&mut self, key: &str, sends: &mut DriverSends) {
        if self.open.iter().any(|call| call.ask.key == key && call.parked && call.work.is_empty()) {
            sends.ended.extend(self.leave(key).map(|call| (call, Ok(Arc::default()))));
        }
    }

    fn end_registered_before(&mut self, registered: Registration, sends: &mut DriverSends) {
        let mut at = 0;
        while at < self.open.len() {
            if !registered.outdates(self.open[at].under) {
                at += 1;
                continue;
            }
            let call = self.open.remove(at);
            let why = registered_again(&call.ask, call.under, registered);
            sends.ended.push((call, Err(why)));
        }
    }

    fn leave(&mut self, key: &str) -> Option<OpenCall> {
        self.open.iter().position(|call| call.ask.key == key).map(|at| self.open.remove(at))
    }

    /// The places the driver has left; none stated is no bound.
    fn places_left(&self, max_open: Option<usize>) -> usize {
        max_open.map_or(usize::MAX, |most| most.saturating_sub(self.open.iter().filter(|call| call.sent() && call.counted).count()))
    }

    /// `origin`'s work is part of a call the driver is answering: what it asks takes no place and waits for none.
    fn made_by_this_driver(&self, origin: &Origin) -> bool {
        self.open.iter().any(|call| call.sent() && call.caused(origin))
    }

    fn asked(&mut self, asked: Asked, facts: &DriverFacts<'_>, sends: &mut DriverSends) {
        if facts.registered.outdates(asked.under) {
            let why = registered_again(&asked.ask, asked.under, facts.registered);
            sends.answered = Some((asked.callers, Err(why)));
            return;
        }
        if asked.shared {
            for call in self.open.iter_mut().filter(|call| writes_what(&asked.ask.request, &call.ask.request)) {
                call.shares = false;
                call.keeps = false;
            }
            self.kept.reads.retain(|kept| !writes_what(&asked.ask.request, &kept.ask.request));
        }
        let of_driver = self.made_by_this_driver(&asked.origin);
        // A read opened while a write of its entity is still open may look before or after that write lands, so it is
        // nobody else's answer and is not kept.
        let shares = SHARES && asked.shared && asked.ask.ensure.is_none() && entity_of(&asked.ask.request).is_some() && !self.open.iter().any(|call| writes_what(&call.ask.request, &asked.ask.request));
        if shares {
            if let Some((key, reply)) = self.kept.answer(&asked.ask.request, facts.now) {
                tracing::debug!(key = %asked.ask.key, kept = %key, "store-call: answered by a kept read");
                for call in &asked.callers.calls {
                    let _ = call.0.answered_as.set(key.clone());
                }
                sends.answered = Some((asked.callers, Ok(reply)));
                return;
            }
        }
        if let Some(at) = self.shared_call(&asked, shares, of_driver).filter(|at| asked.ask.ensure.is_some() || !(facts.declines)(self.open[*at].frame.call.chain(), &asked.origin)) {
            self.follow(at, asked, facts.wait, sends);
            return;
        }
        self.open_call(asked, shares, of_driver, facts.now);
    }

    /// The open call `asked` may wait for instead of one of its own: an identical read whose
    /// frame has told that only work it booked is still to come, or that still waits for its place or was asked by another
    /// trait of the same opening of the page (not for an ask the driver's own open call made: the place, or the turn, may
    /// be that call's);
    /// or the same table ensure (EXEC-STORE-6). Never the call whose own work asks: its frame cannot end while that work waits
    /// in it (EXEC-CONC-14).
    fn shared_call(&self, asked: &Asked, shares: bool, of_driver: bool) -> Option<usize> {
        if SHARES && asked.ask.ensure.is_some() {
            return self.open.iter().position(|call| call.ask.ensure == asked.ask.ensure && !call.caused(&asked.origin));
        }
        if !shares {
            return None;
        }
        self.open.iter().position(|call| call.shares && !call.caused(&asked.origin) && (call.awaits_work() || !of_driver && (!call.sent() || call.frame.origin().beside(&asked.origin))) && call.ask.request == asked.ask.request)
    }

    /// `asked` waits for the open call at `at`. Its own call's chain now rests on that call's, so whoever judges a wait on it
    /// reads on (EXEC-CONC-14).
    fn follow(&mut self, at: usize, mut asked: Asked, wait: u64, sends: &mut DriverSends) {
        let lead = &mut self.open[at];
        lead.frame.joined_by(asked.asker.clone(), &asked.origin);
        let on: Arc<[Work]> = [Work::Frame(Arc::from(lead.ask.key.as_str())), lead.frame.call.frame_work()].into();
        for call in std::mem::take(&mut asked.callers.calls) {
            let _ = call.0.answered_as.set(lead.ask.key.clone());
            call.chain().publish(wait, Arc::clone(&on));
            lead.callers.calls.push(call);
        }
        sends.moved = Some((asked.asker, asked.origin));
    }

    /// `asked` opens a call of its own, whose pass [`Self::release`] sends in its turn. A write waits for every open write of
    /// one of its serial stores, store by store: one an open write that caused this one holds is not waited on, since
    /// that write cannot leave before this one.
    fn open_call(&mut self, asked: Asked, shares: bool, of_driver: bool, now: f64) {
        let Asked { ask, callers, asker, serial, context, origin, under, .. } = asked;
        let waits_on = serial.iter().filter(|store| !self.open.iter().any(|before| before.serial.contains(*store) && before.caused(&origin))).cloned().collect();
        let driver = ProcessId::driver(&ask.driver);
        let frame = FrameCall::new(callers.calls[0].clone(), driver, origin.clone(), asker);
        let held = Some(Box::new(DriverPass { ask: Arc::clone(&ask), frame: Arc::clone(&frame), context, origin, under }));
        self.open.push(OpenCall { ask, frame, callers, shares, keeps: shares, opened_ms: now, reported: false, serial, held, waits_on, counted: !of_driver, under, parked: false, work: Vec::new() });
    }

    /// Send the kept passes whose turn has come, oldest first: a write once no other [`blocks`] it, any counted ask while a
    /// place is free.
    fn release(&mut self, facts: &DriverFacts<'_>, sends: &mut DriverSends) {
        if self.open.iter().all(OpenCall::sent) {
            return;
        }
        let mut places = self.places_left(facts.max_open);
        for at in 0..self.open.len() {
            let call = &self.open[at];
            if call.sent() || call.counted && places == 0 {
                continue;
            }
            if !call.waits_on.is_empty() && self.open.iter().enumerate().any(|(i, other)| i != at && blocks(other, i < at, &call.waits_on, call.counted)) {
                continue;
            }
            if call.counted {
                places -= 1;
            }
            sends.passes.extend(self.open[at].held.take());
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// Ask `ask` of its driver's process: the leg waits on the call's reply. `shared`: a step's own ask ([`Asked::shared`]).
    pub(crate) fn ask_driver(&self, ask: StoreAsk, shared: bool, seed: Option<crate::resumable::SeedClaim>) -> crate::resumable::StoreLeg {
        let call = StoreCall::new(&ask.key, self.call_landing(|| ask.key.clone()));
        let kernel = self.kernel();
        let asked = Asked::new(&ask, call.clone(), self.running_process(), shared, kernel.io.serial_stores_of(&ask.request), self.store_ask_envelope(), self.origin()).under(kernel.program().registrations);
        kernel.owner_pool().tell_driver(ProcessId::driver(&ask.driver), DriverMail::Ask(Box::new(asked)));
        crate::resumable::StoreLeg { ask, call, seed, round: None }
    }
}

impl RuntimeKernel {
    /// The replies `outcomes` carry, each sent to the driver whose open call it answers (EXEC-STORE-4): the ask's frame
    /// names its driver.
    pub(crate) fn offer_store_replies(&self, outcomes: &DispatchOutcomes) {
        let keys = reply_keys(outcomes);
        if keys.is_empty() {
            return;
        }
        let pool = self.owner_pool();
        let mut shared = None;
        for (at, key) in keys.iter().enumerate() {
            let Some(frame) = pool.frame_call(key).filter(|_| !keys[..at].contains(key)) else { continue };
            let outcomes = Arc::clone(shared.get_or_insert_with(|| Arc::new(outcomes.clone())));
            pool.tell_driver(frame.driver().clone(), DriverMail::Replied { key: (*key).to_string(), outcomes });
        }
    }

    /// The driver's pass for call `key` failed, crashed or was refused: every caller of it ends for `down`.
    pub(crate) fn fail_store_call(&self, key: &str, down: Down) {
        let pool = self.owner_pool();
        if let Some(frame) = pool.frame_call(key) {
            pool.tell_driver(frame.driver().clone(), DriverMail::Failed { key: key.to_string(), down });
        }
    }

    /// `drivers` were registered again: their open calls end, each asker failing with the ask named.
    pub(super) fn drivers_registered_again(&self, drivers: &[String], answer: &Arc<super::scheduler::host_wait::OwnersAnswer>) {
        let pool = self.owner_pool();
        for id in pool.driver_processes().into_iter().filter(|id| matches!(id, ProcessId::Driver(name) if drivers.iter().any(|driver| **driver == **name))) {
            pool.tell_driver(id, DriverMail::Registered(Arc::clone(answer)));
        }
    }

    /// The program was registered again: every open store call ends, whatever its driver.
    pub(super) fn end_every_store_call(&self, answer: &Arc<super::scheduler::host_wait::OwnersAnswer>) {
        let pool = self.owner_pool();
        for id in pool.driver_processes() {
            pool.tell_driver(id, DriverMail::Registered(Arc::clone(answer)));
        }
    }

    /// Whether `row` is the frame of a store ask a driver is answering now (EXEC-STORE-4).
    pub(crate) fn is_store_call_row(&self, row: &str) -> bool {
        self.records.frame_open(row)
    }

    /// Whether `row` is the frame of a store ask that ended while an instance of it still waits on deferred I/O.
    pub(crate) fn is_retired_store_ask(&self, row: &str) -> bool {
        self.records.frame_retired(row)
    }

    /// The frame of store ask `key` opens: its record holds the driver `driver`'s instance under the key.
    pub(crate) fn open_store_call(&self, key: &str, driver: &str) {
        self.records.open_frame(key, driver);
    }

    #[cfg(test)]
    pub(crate) fn open_store_call_for_test(&self, key: &str) {
        self.records.mark_frame_open(&super::process::ProcessId::store_call(key));
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::row_query::{RowWriteBatch, RowWriteFailureMode, RowWriteOp};
    use orbital_core_base::value::Value;
    use std::collections::BTreeMap;

    /// The processes of the drivers asked, each message run as one turn of its driver, with no kernel round them.
    #[derive(Clone)]
    struct Drivers(Arc<Mutex<Turned>>);

    struct Turned {
        calls: BTreeMap<String, DriverCalls>,
        serial: Vec<String>,
        max_open: Option<usize>,
        clock: Arc<std::sync::atomic::AtomicU64>,
        sent: Vec<String>,
        registrations: u64,
        program_registered: u64,
        registered: BTreeMap<String, u64>,
    }

    impl Default for Drivers {
        fn default() -> Self {
            Drivers::clocked(Arc::default())
        }
    }

    impl Drivers {
        fn clocked(clock: Arc<std::sync::atomic::AtomicU64>) -> Self {
            Drivers(Arc::new(Mutex::new(Turned { calls: BTreeMap::new(), serial: Vec::new(), max_open: None, clock, sent: Vec::new(), registrations: 0, program_registered: 0, registered: BTreeMap::new() })))
        }

        fn turn(&self, driver: &str, mail: DriverMail, declines: &dyn Fn(Arc<CallChain>, &Origin) -> bool) {
            let mut sends = {
                let mut turned = self.0.lock();
                let registered = Registration { program: turned.program_registered, driver: turned.registered.get(driver).copied().unwrap_or(0) };
                let facts = DriverFacts { max_open: turned.max_open, now: turned.now(), wait: 1, registered, declines };
                turned.calls.entry(driver.to_string()).or_default().take(mail, &facts)
            };
            sends.answer();
            self.0.lock().sent.extend(sends.passes.iter().map(|pass| pass.key().to_string()));
        }

        fn end(&self, key: &str, mail: impl FnOnce(String) -> DriverMail) {
            let driver = self.0.lock().calls.iter().find(|(_, calls)| calls.open.iter().any(|call| call.ask.key == key)).map(|(driver, _)| driver.clone());
            if let Some(driver) = driver {
                self.turn(&driver, mail(key.to_string()), &|_, _| false);
            }
        }

        fn asked(&self, ask: &StoreAsk, origin: &Origin, asker: ProcessId, shared: bool, declines: impl Fn(Arc<CallChain>) -> bool) -> StoreCall {
            let call = StoreCall::new(&ask.key, None);
            let serial = match &ask.request {
                IoRequest::WriteRows { collections, .. } => collections.iter().filter(|(entity, _)| self.0.lock().serial.iter().any(|declared| **declared == ***entity)).map(|(_, store)| Box::from(store.as_str())).collect(),
                _ => Vec::new(),
            };
            let asked = Asked::new(ask, call.clone(), asker, shared, serial, Arc::default(), origin.clone()).under(self.0.lock().registrations);
            self.turn(&ask.driver, DriverMail::Ask(Box::new(asked)), &|chain, _| declines(chain));
            call
        }

        fn call_for(&self, ask: &StoreAsk, origin: &Origin, asker: ProcessId, declines: impl Fn(Arc<CallChain>) -> bool) -> StoreCall {
            self.asked(ask, origin, asker, true, declines)
        }

        fn own(&self, ask: &StoreAsk, asker: ProcessId) -> StoreCall {
            self.asked(ask, &Origin::root(), asker, false, |_| false)
        }

        /// What the frame, which has no pool here, would have told its driver.
        fn book(&self, key: &str, work: &str) {
            self.end(key, |key| DriverMail::Booked { key, work: work.to_string() });
        }

        fn booked(&self, key: &str, work: &str) -> Booked {
            Booked { drivers: self.clone(), key: key.to_string(), work: work.to_string() }
        }

        fn park(&self, call: &StoreCall) {
            self.end(call.key(), |key| DriverMail::Parked { key });
        }

        /// A registration published and not yet told to any driver: of the whole program, or of one driver's orbital.
        fn publish(&self, driver: Option<&str>) {
            let mut turned = self.0.lock();
            turned.registrations += 1;
            let now = turned.registrations;
            match driver {
                Some(driver) => {
                    turned.registered.insert(driver.to_string(), now);
                }
                None => turned.program_registered = now,
            }
        }

        fn land(&self, key: &str, outcomes: &DispatchOutcomes) {
            self.end(key, |key| DriverMail::Replied { key, outcomes: Arc::new(outcomes.clone()) });
        }

        fn offer(&self, outcomes: &DispatchOutcomes) {
            for key in reply_keys(outcomes) {
                self.land(key, outcomes);
            }
        }

        fn fail_call(&self, key: &str, down: &Down) {
            self.end(key, |key| DriverMail::Failed { key, down: down.clone() });
        }

        fn end_driven_by(&self, drivers: &[String]) {
            for driver in drivers {
                self.publish(Some(driver));
                self.turn(driver, DriverMail::Registered(crate::kernel::scheduler::host_wait::OwnersAnswer::pair().0), &|_, _| false);
            }
        }

        fn end_all(&self) {
            self.publish(None);
            let drivers: Vec<String> = self.0.lock().calls.keys().cloned().collect();
            for driver in drivers {
                self.turn(&driver, DriverMail::Registered(crate::kernel::scheduler::host_wait::OwnersAnswer::pair().0), &|_, _| false);
            }
        }

        fn declare_serial(&self, entity: &str, serial: bool) {
            let mut turned = self.0.lock();
            turned.serial.retain(|declared| declared != entity);
            turned.serial.extend(serial.then(|| entity.to_string()));
        }

        fn in_flight_count(&self) -> usize {
            self.0.lock().calls.values().map(DriverCalls::open_count).sum()
        }

        fn booking_count(&self) -> usize {
            self.0.lock().calls.values().map(DriverCalls::booked_count).sum()
        }

        fn kept_count(&self) -> usize {
            self.0.lock().calls.values().map(|calls| calls.kept.reads.len()).sum()
        }

        fn oldest_age_ms(&self) -> usize {
            let (oldest, overdue) = {
                let turned = self.0.lock();
                let now = turned.now();
                let mut oldest = 0.0_f64;
                let mut overdue = Vec::new();
                for (driver, calls) in &turned.calls {
                    let (age, unlogged) = calls.oldest_age_ms(now);
                    oldest = oldest.max(age);
                    if unlogged {
                        overdue.push(driver.clone());
                    }
                }
                (oldest, overdue)
            };
            for driver in overdue {
                self.turn(&driver, DriverMail::Overdue, &|_, _| false);
            }
            oldest as usize
        }

        /// The keys whose driver pass was sent, in the order they were sent.
        fn sent(&self) -> Vec<String> {
            self.0.lock().sent.clone()
        }
    }

    impl Turned {
        fn now(&self) -> f64 {
            self.clock.load(std::sync::atomic::Ordering::SeqCst) as f64
        }
    }

    /// A booking answered when dropped, as [`BookedWork`] is in a pool.
    struct Booked {
        drivers: Drivers,
        key: String,
        work: String,
    }

    impl Drop for Booked {
        fn drop(&mut self) {
            let work = std::mem::take(&mut self.work);
            self.drivers.end(&self.key, |key| DriverMail::Answered { key, work });
        }
    }

    // A registration the driver has not been told of yet: the reply ahead of that notice sends no held write.
    #[test]
    fn a_reply_taken_after_a_registration_sends_no_held_write_of_the_old_one() {
        for driver in [None, Some("Rows")] {
            let calls = serial_calls(&["Project"]);
            let a = opened(&calls, "a", write("Project"));
            let b = opened(&calls, "b", write("Project"));
            calls.publish(driver);
            calls.land("a", &DispatchOutcomes::default());
            assert!(a.reply().is_some_and(|reply| reply.is_ok()), "the write already sent was answered");
            assert_eq!(calls.sent(), ["a"], "the held write was sent under the old registration");
            assert!(matches!(b.reply(), Some(Err(Down::ReRegistered(_)))));
        }
    }

    #[test]
    fn control_a_registration_of_another_driver_sends_the_held_write() {
        let calls = serial_calls(&["Project"]);
        let _a = opened(&calls, "a", write("Project"));
        let b = opened(&calls, "b", write("Project"));
        calls.publish(Some("Other"));
        calls.land("a", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "b"]);
        assert!(!b.ready());
    }

    #[test]
    fn a_read_kept_before_a_registration_not_yet_told_answers_nothing() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        calls.publish(Some("Rows"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    fn ask(key: &str, request: IoRequest) -> StoreAsk {
        StoreAsk {
            driver: "Rows".into(),
            key: key.into(),
            request,
            ensure: None,
        }
    }

    fn read(entity: &str, id: &str) -> IoRequest {
        IoRequest::ReadRow {
            entity_type: entity.into(),
            id: id.into(),
            collection: entity.into(),
        }
    }

    fn write(entity: &str) -> IoRequest {
        IoRequest::write_rows_in(RowWriteBatch {
                ops: vec![RowWriteOp::Upsert {
                    entity_type: entity.into(),
                    data: Value::Null,
                }],
                on_failure: RowWriteFailureMode::Atomic,
            }, str::to_string)
    }

    /// A read whose driver deferred work `w-<key>` and has parked on it.
    fn parked_read(calls: &Drivers, key: &str, entity: &str, id: &str) -> StoreCall {
        let call = calls.call_for(&ask(key, read(entity, id)), &Origin::root(), ProcessId::Program, |_| false);
        calls.book(key, &format!("w-{key}"));
        calls.park(&call);
        call
    }

    #[test]
    fn an_identical_read_in_flight_is_followed_and_answered_by_the_leaders_reply() {
        let calls = Drivers::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        let follow = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(!lead.follows());
        assert!(follow.follows());
        assert_eq!(follow.key(), "s1");
        assert!(!follow.ready());
        calls.land("s1", &DispatchOutcomes::default());
        assert!(follow.ready());
        assert!(follow.reply().is_some());
        assert!(lead.ready());
    }

    #[test]
    fn control_a_different_read_leads_its_own() {
        let calls = Drivers::default();
        let _first = parked_read(&calls, "s1", "Project", "p1");
        assert!(!calls.call_for(&ask("s2", read("Project", "p2")), &Origin::root(), ProcessId::Program, |_| false).follows());
        assert!(!calls.call_for(&ask("s3", read("Task", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    // The reply timer's step runs in the frame it watches and may need the row that frame is reading.
    #[test]
    fn a_read_made_inside_an_open_reads_own_frame_leads_its_own() {
        let calls = Drivers::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        let inner = calls.call_for(&ask("s2", read("Project", "p1")), &inside("s1"), ProcessId::store_call("s1"), |_| false);
        assert!(!inner.follows(), "it would wait for the frame it runs in");
        assert_eq!(calls.sent(), ["s1", "s2"]);
        calls.land("s2", &DispatchOutcomes::default());
        assert!(inner.ready() && !lead.ready());
    }

    #[test]
    fn control_a_read_made_inside_another_reads_frame_is_followed() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let _other = parked_read(&calls, "s2", "Task", "t1");
        assert_eq!(calls.call_for(&ask("s3", read("Project", "p1")), &inside("s2"), ProcessId::store_call("s2"), |_| false).key(), "s1");
    }

    #[test]
    fn a_landed_read_takes_no_more_followers() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        calls.land("s1", &DispatchOutcomes::default());
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_write_to_the_entity_stops_a_read_in_flight_from_taking_followers() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_a_write_to_another_entity_keeps_the_read_shared() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let _write = calls.call_for(&ask("w1", write("Task")), &Origin::root(), ProcessId::Program, |_| false);
        assert_eq!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).key(), "s1");
    }

    #[test]
    fn a_leader_whose_driver_failed_ends_its_followers_with_none() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let follow = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.land("s1", &DispatchOutcomes::default());
        assert_eq!(follow.reply().map(|r| r.map(|o| o.len())), Some(Ok(0)));
        assert!(!calls.call_for(&ask("s3", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    fn reply(key: &str) -> DispatchOutcomes {
        reply_as(crate::store_driver::STORE_FAILED, key)
    }

    fn reply_as(event: &str, key: &str) -> DispatchOutcomes {
        use orbital_core_base::effect_types::{Effect, EffectResult};
        let payload = Value::object(orbital_core_base::value::ValueMap::from_iter([("key".into(), Value::String(key.into()))]));
        let emit = EffectResult::executed(Effect::Emit { event: event.to_string(), payload });
        let result = crate::process_result::ProcessEventResult {
            ran_as: Default::default(),
            step: 0,
            cost: None,
            notices: Vec::new(),
            event: Some("TIMER_DUE".to_string()),
            executed: true,
            previous_state: "running".to_string(),
            new_state: "idle".to_string(),
            effects_executed: 1,
            effect_results: vec![emit],
            entity_data: crate::shared_entity::SharedEntity::null(),
            linked_entity: "Rows".to_string(),
            payload: std::sync::Arc::new(Value::Null),
            entry: None,
            fired_arm: None,
            transition_index: None,
            entity_id: key.into(),
            state_entity_id: key.into(),
            guards: Vec::new(),
            effect_runs: Vec::new(),
            cascade_dropped: Vec::new(),
            cascade_cut: None,
            consumed_emits: Vec::new(),
            emit_source: Default::default(),
            failure: None,
            callsite_payload: None,
            written: crate::shared_entity::SharedEntity::null(),
            drew: None,
        };
        vec![("RowsDriver".to_string(), result)]
    }

    fn one_reply(call: &StoreCall) -> bool {
        call.reply().is_some_and(|reply| reply.is_ok_and(|outcomes| outcomes.len() == 1))
    }

    // G-CROSS-922: a deadline tick runs outside the ask's lineage; the reply it emits still answers the ask by key.
    #[test]
    fn a_reply_emitted_outside_the_asks_lineage_reaches_the_ask_by_its_key() {
        let calls = Drivers::default();
        let leg = calls.call_for(&ask("s1", read("Person", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.offer(&reply("s1"));
        assert!(one_reply(&leg));
    }

    #[test]
    fn a_reply_outside_the_lineage_reaches_an_unshared_ask_and_its_followers() {
        let calls = Drivers::default();
        let own = calls.own(&ask("w1", read("Person", "p2")), ProcessId::Program);
        let lead = parked_read(&calls, "s1", "Person", "p1");
        let follow = calls.call_for(&ask("s2", read("Person", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(follow.follows());
        calls.offer(&reply("w1"));
        calls.offer(&reply("s1"));
        assert!(one_reply(&own));
        assert!(follow.ready());
        drop(lead);
        assert!(one_reply(&follow));
    }

    #[test]
    fn control_a_reply_naming_another_ask_leaves_the_ask_waiting() {
        let calls = Drivers::default();
        let leg = calls.call_for(&ask("s1", read("Person", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.offer(&reply("s9"));
        assert!(!leg.ready());
    }

    #[test]
    fn edge_a_reply_for_an_ask_already_ended_is_dropped() {
        let calls = Drivers::default();
        let ended = calls.own(&ask("w1", read("Person", "p1")), ProcessId::Program);
        calls.park(&ended);
        calls.offer(&reply("w1"));
        assert_eq!(ended.reply().map(|r| r.map(|o| o.len())), Some(Ok(0)));
        assert!(!calls.own(&ask("w2", read("Person", "p2")), ProcessId::Program).ready());
    }

    #[test]
    fn edge_the_first_reply_stands_when_the_lineage_and_the_key_both_offer() {
        let calls = Drivers::default();
        let leg = calls.own(&ask("w1", read("Person", "p1")), ProcessId::Program);
        calls.offer(&reply("w1"));
        calls.land("w1", &DispatchOutcomes::default());
        calls.offer(&reply("w1"));
        assert!(one_reply(&leg));
    }

    #[test]
    fn a_write_never_shares() {
        let calls = Drivers::default();
        let first = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        calls.book("w1", "w");
        calls.park(&first);
        assert!(!calls.call_for(&ask("w2", write("Project")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_read_whose_leader_is_still_running_its_driver_leads_its_own() {
        let calls = Drivers::default();
        let _running = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_call_parked_with_no_booked_work_ends_at_once_with_no_reply() {
        let calls = Drivers::default();
        let call = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.park(&call);
        assert_eq!(call.reply().map(|r| r.map(|o| o.len())), Some(Ok(0)));
        assert_eq!(calls.in_flight_count(), 0);
    }

    #[test]
    fn a_parked_call_ends_with_no_reply_once_its_last_booked_work_is_answered() {
        let calls = Drivers::default();
        let call = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.book("s1", "k1");
        calls.book("s1", "k2");
        calls.park(&call);
        drop(calls.booked("s1", "k1"));
        assert!(!call.ready());
        drop(calls.booked("s1", "k2"));
        assert_eq!(call.reply().map(|r| r.map(|o| o.len())), Some(Ok(0)));
    }

    #[test]
    fn control_work_booked_again_under_the_same_key_while_its_completion_runs_keeps_the_call_open() {
        let calls = Drivers::default();
        let call = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.book("s1", "read");
        calls.park(&call);
        let running = calls.booked("s1", "read");
        calls.book("s1", "read");
        drop(running);
        assert!(!call.ready());
    }

    #[test]
    fn control_a_call_whose_work_is_answered_before_it_parks_waits_for_the_park() {
        let calls = Drivers::default();
        let call = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.book("s1", "k1");
        drop(calls.booked("s1", "k1"));
        assert!(!call.ready());
        calls.park(&call);
        assert_eq!(call.reply().map(|r| r.map(|o| o.len())), Some(Ok(0)));
    }

    #[test]
    fn a_driver_registered_again_ends_its_open_calls_naming_each_ask() {
        let calls = Drivers::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        let follow = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.end_driven_by(&["Rows".to_string()]);
        for call in [&lead, &follow] {
            let ended = call.reply().expect("the call ended").expect_err("with no reply");
            assert!(ended.contains("store driver Rows") && ended.contains("s1"), "{ended}");
        }
        assert_eq!((calls.in_flight_count(), calls.booking_count()), (0, 0));
    }

    #[test]
    fn control_another_drivers_registration_leaves_the_call_open() {
        let calls = Drivers::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        calls.end_driven_by(&["Other".to_string()]);
        assert!(!lead.ready());
        assert_eq!((calls.in_flight_count(), calls.booking_count()), (1, 1));
    }

    #[test]
    fn a_table_dropped_with_callers_waiting_ends_them() {
        let calls = Drivers::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        drop(calls);
        assert!(lead.reply().is_some_and(|reply| reply.is_err_and(|ended| ended.contains("store driver Rows"))));
    }

    #[test]
    fn every_path_that_ends_a_call_leaves_no_call_and_no_booking() {
        let calls = Drivers::default();
        let replied = parked_read(&calls, "s1", "Project", "p1");
        calls.land("s1", &DispatchOutcomes::default());
        let settled = parked_read(&calls, "s2", "Project", "p2");
        drop(calls.booked("s2", "w-s2"));
        let failed = calls.call_for(&ask("s3", read("Project", "p3")), &Origin::root(), ProcessId::Program, |_| false);
        calls.book("s3", "w-s3");
        calls.land("s3", &DispatchOutcomes::default());
        let ended = parked_read(&calls, "s4", "Project", "p4");
        calls.end_driven_by(&["Rows".to_string()]);
        assert!([&replied, &settled, &failed, &ended].iter().all(|call| call.ready()));
        assert_eq!((calls.in_flight_count(), calls.booking_count()), (0, 0));
        assert_eq!(calls.oldest_age_ms(), 0);
    }

    #[test]
    fn a_caller_that_gives_up_ends_only_its_own_call() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let follow = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        follow.give_up();
        assert!(follow.ready());
        assert_eq!(calls.in_flight_count(), 1);
    }

    fn counting_wake(woken: &Arc<std::sync::atomic::AtomicUsize>) -> Wake {
        let woken = Arc::clone(woken);
        Box::new(move || {
            woken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
    }

    // P5-4: an asker parked on its call is woken exactly once, by the reply that lands, on every path that ends a call.
    #[test]
    fn a_parked_asker_is_woken_once_by_whatever_ends_its_call() {
        for path in ["reply", "settled", "registered", "dropped"] {
            let calls = Drivers::default();
            let call = parked_read(&calls, "s1", "Project", "p1");
            let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            call.when_ready(counting_wake(&woken));
            assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 0, "{path}");
            match path {
                "reply" => calls.land("s1", &DispatchOutcomes::default()),
                "settled" => drop(calls.booked("s1", "w-s1")),
                "registered" => calls.end_driven_by(&["Rows".to_string()]),
                _ => drop(calls),
            }
            assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1, "{path}");
            call.give_up();
            assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1, "a second fill woke the asker again ({path})");
        }
    }

    // Control: a wake registered after the reply landed runs at once.
    #[test]
    fn control_a_wake_registered_after_the_reply_runs_at_once() {
        let calls = Drivers::default();
        let call = parked_read(&calls, "s1", "Project", "p1");
        calls.land("s1", &DispatchOutcomes::default());
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        call.when_ready(counting_wake(&woken));
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Calls on a clock the test moves, starting at `start` ms.
    fn clocked_calls(start: u64) -> (Drivers, Arc<std::sync::atomic::AtomicU64>) {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(start));
        (Drivers::clocked(Arc::clone(&now)), now)
    }

    fn set(now: &std::sync::atomic::AtomicU64, ms: u64) {
        now.store(ms, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn an_open_calls_age_grows_with_the_kernel_clock_and_is_zero_once_it_ends_by_each_path() {
        for path in ["reply", "settled", "registered"] {
            let (calls, now) = clocked_calls(1_000);
            let _call = parked_read(&calls, "s1", "Project", "p1");
            assert_eq!(calls.oldest_age_ms(), 0, "{path}");
            set(&now, 1_250);
            assert_eq!(calls.oldest_age_ms(), 250, "{path}");
            set(&now, 1_700);
            assert_eq!(calls.oldest_age_ms(), 700, "{path}");
            match path {
                "reply" => calls.land("s1", &DispatchOutcomes::default()),
                "settled" => drop(calls.booked("s1", "w-s1")),
                _ => calls.end_driven_by(&["Rows".to_string()]),
            }
            assert_eq!(calls.oldest_age_ms(), 0, "{path}");
        }
    }

    #[test]
    fn the_oldest_of_several_open_calls_is_reported() {
        let (calls, now) = clocked_calls(1_000);
        let _first = parked_read(&calls, "s1", "Project", "p1");
        set(&now, 1_300);
        let _second = parked_read(&calls, "s2", "Project", "p2");
        set(&now, 1_600);
        assert_eq!(calls.oldest_age_ms(), 600);
        calls.land("s1", &DispatchOutcomes::default());
        assert_eq!(calls.oldest_age_ms(), 300);
    }

    #[test]
    fn a_declined_join_opens_a_call_of_its_own_and_leaves_the_open_call_untouched() {
        let calls = Drivers::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        let asker = Origin::root().also(super::super::process::Work::Program);
        let own = calls.call_for(&ask("s2", read("Project", "p1")), &asker, ProcessId::Program, |_| true);
        assert!(!own.follows());
        assert_eq!(own.key(), "s2");
        {
            let turned = calls.0.lock();
            let open = &turned.calls["Rows"].open;
            assert_eq!(open.iter().map(|call| (call.ask.key.as_str(), call.callers.calls.len())).collect::<Vec<_>>(), [("s1", 1), ("s2", 1)]);
            assert!(open[0].frame.origin() == Origin::root());
            assert!(open[1].frame.origin() == asker && open[1].shares && !open[1].parked);
        }
        calls.land("s1", &DispatchOutcomes::default());
        assert!(lead.ready() && !own.ready());
        calls.book("s2", "w-s2");
        calls.park(&own);
        let later = calls.call_for(&ask("s3", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(later.follows() && later.key() == "s2");
    }

    #[test]
    fn control_a_join_that_closes_no_cycle_still_follows() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let follow = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(follow.follows() && follow.key() == "s1");
        assert_eq!(calls.in_flight_count(), 1);
    }

    #[test]
    fn a_follower_reads_the_age_of_the_call_it_joined() {
        let (calls, now) = clocked_calls(1_000);
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        set(&now, 1_400);
        let _follow = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        assert_eq!(calls.oldest_age_ms(), 400);
    }

    #[test]
    fn a_call_open_past_the_report_age_is_reported_once_and_stays_open() {
        let (calls, now) = clocked_calls(0);
        let call = parked_read(&calls, "s1", "Project", "p1");
        set(&now, OPEN_CALL_REPORT_MS as u64 - 1);
        calls.oldest_age_ms();
        assert!(!calls.0.lock().calls["Rows"].open[0].reported);
        set(&now, OPEN_CALL_REPORT_MS as u64);
        assert_eq!(calls.oldest_age_ms(), OPEN_CALL_REPORT_MS as usize);
        assert!(calls.0.lock().calls["Rows"].open[0].reported);
        assert!(!call.ready(), "a report ends nothing");
        assert_eq!((calls.in_flight_count(), calls.booking_count()), (1, 1));
    }

    #[test]
    fn control_with_no_call_open_the_oldest_age_is_zero() {
        let (calls, now) = clocked_calls(1_000);
        set(&now, 90_000);
        assert_eq!(calls.oldest_age_ms(), 0);
    }

    /// A `ROW_FOUND` reply to `key` that says it stays good for 30 s.
    fn found(key: &str) -> DispatchOutcomes {
        found_for(key, Some(30_000.0))
    }

    fn found_for(key: &str, max_age_ms: Option<f64>) -> DispatchOutcomes {
        use orbital_core_base::effect_types::{Effect, EffectResult};
        let mut outcomes = reply_as(crate::store_driver::ROW_FOUND, key);
        let mut fields = orbital_core_base::value::ValueMap::from_iter([("key".into(), Value::String(key.into()))]);
        if let Some(ms) = max_age_ms {
            fields.insert("maxAgeMs".into(), Value::from(ms));
        }
        outcomes[0].1.effect_results = vec![EffectResult::executed(Effect::Emit {
            event: crate::store_driver::ROW_FOUND.to_string(),
            payload: Value::object(fields),
        })];
        outcomes
    }

    /// Read `id` of `entity` under `key` and land `outcomes` for it.
    fn landed_read(calls: &Drivers, key: &str, entity: &str, id: &str, outcomes: &DispatchOutcomes) {
        let _call = calls.call_for(&ask(key, read(entity, id)), &Origin::root(), ProcessId::Program, |_| false);
        calls.land(key, outcomes);
    }

    // EXEC-STORE-8: a landed read is kept for the maxAgeMs its reply carries and answers an identical read.
    #[test]
    fn a_landed_read_answers_an_identical_read_within_its_replys_max_age() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        let again = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(again.follows());
        assert_eq!(again.key(), "s1");
        assert!(again.ready());
        assert!(one_reply(&again));
        assert_eq!(calls.in_flight_count(), 0, "a kept read opens no call");
    }

    #[test]
    fn a_reply_offered_outside_the_call_is_kept_as_one_landed_in_it() {
        let calls = Drivers::default();
        let _call = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.offer(&found("s1"));
        assert_eq!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).key(), "s1");
    }

    #[test]
    fn control_a_reply_with_no_max_age_is_not_kept() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found_for("s1", None));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn edge_a_reply_whose_max_age_is_zero_or_fractional_is_not_kept() {
        for ms in [0.0, 0.5, 1.5] {
            let calls = Drivers::default();
            landed_read(&calls, "s1", "Project", "p1", &found_for("s1", Some(ms)));
            assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows(), "{ms}");
        }
    }

    #[test]
    fn control_a_kept_read_answers_no_different_read() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p2")), &Origin::root(), ProcessId::Program, |_| false).follows());
        assert!(!calls.call_for(&StoreAsk { driver: "Other".into(), ..ask("s3", read("Project", "p1")) }, &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn two_equal_asks_find_one_kept_answer_and_a_differing_ask_does_not() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        for key in ["s2", "s3"] {
            assert_eq!(calls.call_for(&ask(key, read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).key(), "s1");
        }
        assert_eq!(calls.kept_count(), 1);
        assert!(!calls.call_for(&ask("s4", read("Project", "p2")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_write_to_the_entity_drops_its_kept_reads() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_a_write_to_another_entity_keeps_the_kept_read() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        let _write = calls.call_for(&ask("w1", write("Task")), &Origin::root(), ProcessId::Program, |_| false);
        assert_eq!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).key(), "s1");
    }

    #[test]
    fn a_kept_read_expires_by_the_kernel_clock() {
        let (calls, now) = clocked_calls(1_000);
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        set(&now, 30_999);
        assert!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows(), "still inside its max age");
        set(&now, 31_000);
        assert!(!calls.call_for(&ask("s3", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_read_whose_entity_was_written_while_it_was_in_flight_is_not_kept() {
        let calls = Drivers::default();
        let _lead = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        calls.land("s1", &found("s1"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_failed_read_is_not_kept() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &reply("s1"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_an_unshared_ask_is_never_kept() {
        let calls = Drivers::default();
        let _own = calls.own(&ask("s1", read("Project", "p1")), ProcessId::Program);
        calls.land("s1", &found("s1"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_driver_registered_again_drops_its_kept_reads() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        calls.end_driven_by(&["Rows".to_string()]);
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn edge_the_kept_reads_hold_at_most_their_entry_limit_and_drop_the_oldest() {
        let calls = Drivers::default();
        for n in 0..=READ_CACHE_ENTRIES {
            let key = format!("s{n}");
            landed_read(&calls, &key, "Project", &format!("p{n}"), &found(&key));
        }
        assert!(!calls.call_for(&ask("x0", read("Project", "p0")), &Origin::root(), ProcessId::Program, |_| false).follows());
        let last = format!("p{READ_CACHE_ENTRIES}");
        assert!(calls.call_for(&ask("x1", read("Project", &last)), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_read_opened_while_a_write_is_open_takes_no_followers() {
        let calls = Drivers::default();
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        calls.land("w1", &DispatchOutcomes::default());
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_read_opened_while_a_write_is_open_is_not_kept() {
        let calls = Drivers::default();
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        calls.land("w1", &DispatchOutcomes::default());
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_a_read_opened_after_the_write_landed_is_shared_and_kept() {
        let calls = Drivers::default();
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        calls.land("w1", &DispatchOutcomes::default());
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        assert!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
        calls.land("s1", &found("s1"));
        assert!(calls.call_for(&ask("s3", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_an_open_write_of_another_entity_leaves_a_new_read_shared() {
        let calls = Drivers::default();
        let _write = calls.call_for(&ask("w1", write("Task")), &Origin::root(), ProcessId::Program, |_| false);
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        assert!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    /// Calls whose driver writes `entities` one store at a time.
    fn serial_calls(entities: &[&str]) -> Drivers {
        let calls = Drivers::default();
        for entity in entities {
            calls.declare_serial(entity, true);
        }
        calls
    }

    fn opened(calls: &Drivers, key: &str, request: IoRequest) -> StoreCall {
        calls.call_for(&ask(key, request), &Origin::root(), ProcessId::Program, |_| false)
    }

    #[test]
    fn the_later_of_two_writes_to_a_serial_store_is_kept_until_the_first_lands() {
        let calls = serial_calls(&["Project"]);
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        assert_eq!(calls.sent(), ["a"]);
        calls.land("a", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "b"]);
    }

    #[test]
    fn a_kept_write_is_sent_when_the_write_before_it_fails() {
        let calls = serial_calls(&["Project"]);
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        assert_eq!(calls.sent(), ["a"]);
        calls.fail_call("a", &Down::Ended("failed".to_string()));
        assert_eq!(calls.sent(), ["a", "b"]);
    }

    #[test]
    fn a_kept_write_is_sent_when_the_write_before_it_parks_with_no_work() {
        let calls = serial_calls(&["Project"]);
        let a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        assert_eq!(calls.sent(), ["a"]);
        calls.park(&a);
        assert_eq!(calls.sent(), ["a", "b"]);
    }

    #[test]
    fn a_kept_write_is_sent_when_the_last_booked_work_of_the_write_before_it_is_answered() {
        let calls = serial_calls(&["Project"]);
        let a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        calls.book("a", "w-a");
        calls.park(&a);
        assert_eq!(calls.sent(), ["a"]);
        drop(calls.booked("a", "w-a"));
        assert_eq!(calls.sent(), ["a", "b"]);
    }

    #[test]
    fn three_writes_are_sent_one_after_another_in_the_order_they_opened() {
        let calls = serial_calls(&["Project"]);
        for key in ["a", "b", "c"] {
            let _call = opened(&calls, key, write("Project"));
        }
        assert_eq!(calls.sent(), ["a"]);
        calls.land("a", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "b"]);
        calls.land("b", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "b", "c"]);
    }

    #[test]
    fn a_write_made_by_the_work_of_an_open_write_is_sent_ahead_of_a_kept_one() {
        let calls = serial_calls(&["Project"]);
        let _w1 = opened(&calls, "w1", write("Project"));
        let _w2 = opened(&calls, "w2", write("Project"));
        let inside = Origin::root().also(super::super::process::Work::Frame(Arc::from("w1")));
        let _n = calls.call_for(&ask("n", write("Project")), &inside, ProcessId::Program, |_| false);
        assert_eq!(calls.sent(), ["w1", "n"]);
        calls.land("n", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["w1", "n"]);
        calls.land("w1", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["w1", "n", "w2"]);
    }

    #[test]
    fn control_writes_to_a_store_no_driver_declared_serial_are_all_sent_at_once() {
        let calls = Drivers::default();
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        assert_eq!(calls.sent(), ["a", "b"]);
    }

    #[test]
    fn control_writes_to_two_different_serial_stores_do_not_wait_on_each_other() {
        let calls = serial_calls(&["Project", "Task"]);
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Task"));
        assert_eq!(calls.sent(), ["a", "b"]);
    }

    #[test]
    fn control_a_read_is_never_kept() {
        let calls = serial_calls(&["Project"]);
        let _write = opened(&calls, "w1", write("Project"));
        let _read = opened(&calls, "s1", read("Project", "p1"));
        assert_eq!(calls.sent(), ["w1", "s1"]);
    }

    #[test]
    fn registering_the_program_again_drops_the_kept_sends_and_ends_their_askers() {
        let calls = serial_calls(&["Project"]);
        let _a = opened(&calls, "a", write("Project"));
        let b = opened(&calls, "b", write("Project"));
        calls.end_all();
        assert_eq!(calls.sent(), ["a"]);
        assert!(b.reply().is_some_and(|reply| reply.is_err()));
        assert_eq!(calls.in_flight_count(), 0);
    }

    #[test]
    fn an_entity_that_stops_declaring_serial_is_no_longer_ordered() {
        let calls = serial_calls(&["Project"]);
        calls.declare_serial("Project", false);
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        assert_eq!(calls.sent(), ["a", "b"]);
    }

    /// Calls whose driver "Rows" answers at most `most` asks at the same time.
    fn bounded_calls(most: usize) -> Drivers {
        let calls = Drivers::default();
        calls.0.lock().max_open = Some(most);
        calls
    }

    #[test]
    fn asks_past_a_drivers_max_open_are_sent_oldest_first_as_places_come_free() {
        let calls = bounded_calls(1);
        for (key, id) in [("a", "p1"), ("b", "p2"), ("c", "p3")] {
            let _call = opened(&calls, key, read("Project", id));
        }
        assert_eq!(calls.sent(), ["a"]);
        calls.fail_call("a", &Down::Ended("failed".to_string()));
        assert_eq!(calls.sent(), ["a", "b"]);
        calls.land("b", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "b", "c"]);
    }

    #[test]
    fn what_an_open_call_asks_of_its_own_driver_takes_no_place() {
        let calls = bounded_calls(1);
        let _a = opened(&calls, "a", read("Project", "p1"));
        let _b = opened(&calls, "b", read("Project", "p2"));
        made_by(&calls, "a", "n", read("Project", "p3"));
        assert_eq!(calls.sent(), ["a", "n"]);
        calls.land("n", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "n"], "the nested ask gave back a place it never took");
        calls.land("a", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "n", "b"]);
    }

    #[test]
    fn a_nested_write_does_not_wait_for_a_write_that_waits_for_its_callers_place() {
        let calls = bounded_calls(1);
        calls.declare_serial("Project", true);
        let _h = opened(&calls, "h", read("Task", "t1"));
        let _w1 = opened(&calls, "w1", write("Project"));
        made_by(&calls, "h", "n", write("Project"));
        assert_eq!(calls.sent(), ["h", "n"], "h waits for n, n for w1 and w1 for h's place");
        calls.land("h", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["h", "n"], "w1 writes the store n is still writing");
        calls.land("n", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["h", "n", "w1"]);
    }

    #[test]
    fn a_read_waiting_for_its_driver_answers_an_identical_one_too() {
        let calls = bounded_calls(1);
        let _a = opened(&calls, "a", read("Project", "p1"));
        let _b = opened(&calls, "b", read("Project", "p2"));
        assert!(opened(&calls, "c", read("Project", "p2")).follows());
        assert!(!calls.call_for(&ask("n", read("Project", "p2")), &inside("a"), ProcessId::Program, |_| false).follows(), "a would wait for b, and b waits for a's place");
    }

    #[test]
    fn an_ensure_in_flight_answers_the_next_run_that_asks_the_same_one() {
        let ensure = |key: &str, entity: &str| StoreAsk {
            ensure: Some(crate::resumable::EnsureIndexes { entity_type: entity.into(), indexes: Vec::new(), fields: Vec::new() }),
            ..ask(key, read(entity, ""))
        };
        let calls = Drivers::default();
        let _first = calls.own(&ensure("e1", "Project"), ProcessId::Program);
        let second = calls.own(&ensure("e2", "Project"), ProcessId::Program);
        assert!(second.follows());
        assert!(!calls.own(&ensure("e3", "Task"), ProcessId::Program).follows());
        calls.land("e1", &DispatchOutcomes::default());
        assert!(second.ready());
        assert!(!calls.own(&ensure("e4", "Project"), ProcessId::Program).follows());
    }

    #[test]
    fn an_ensure_asked_inside_the_same_ensures_own_frame_leads_its_own() {
        let calls = Drivers::default();
        let ensure = |key: &str| StoreAsk {
            ensure: Some(crate::resumable::EnsureIndexes { entity_type: "Project".into(), indexes: Vec::new(), fields: Vec::new() }),
            ..ask(key, read("Project", ""))
        };
        let _lead = calls.own(&ensure("e1"), ProcessId::Program);
        assert!(!calls.asked(&ensure("e2"), &inside("e1"), ProcessId::store_call("e1"), false, |_| false).follows());
        assert!(calls.asked(&ensure("e3"), &inside("s9"), ProcessId::store_call("s9"), false, |_| false).follows(), "control: another frame's");
    }

    /// An origin that is part of the frame of the store ask `key`.
    fn inside(key: &str) -> Origin {
        Origin::root().also(super::super::process::Work::Frame(Arc::from(key)))
    }

    /// A write the work of the open write `of` makes, opened and asked to be sent.
    fn made_by(calls: &Drivers, of: &str, key: &'static str, request: IoRequest) {
        let _call = calls.call_for(&ask(key, request), &inside(of), ProcessId::Program, |_| false);
    }

    #[test]
    fn a_kept_write_is_sent_when_the_write_before_it_is_answered_by_its_driver() {
        let calls = serial_calls(&["Project"]);
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        assert_eq!(calls.sent(), ["a"]);
        calls.offer(&reply("a"));
        assert_eq!(calls.sent(), ["a", "b"]);
    }

    // A write is held only by writes of its own driver, so they end together; another driver's kept write stays counted.
    #[test]
    fn a_kept_write_ends_unsent_with_its_driver_and_another_drivers_kept_write_is_still_released() {
        let calls = serial_calls(&["Project", "Task"]);
        let _a = opened(&calls, "a", write("Project"));
        let b = opened(&calls, "b", write("Project"));
        for key in ["c", "d"] {
            let _call = calls.call_for(&StoreAsk { driver: "Other".into(), ..ask(key, write("Task")) }, &Origin::root(), ProcessId::Program, |_| false);
        }
        assert_eq!(calls.sent(), ["a", "c"]);
        calls.end_driven_by(&["Rows".to_string()]);
        assert!(b.reply().is_some_and(|reply| reply.is_err()));
        assert_eq!(calls.sent(), ["a", "c"]);
        calls.land("c", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "c", "d"]);
    }

    #[test]
    fn registering_again_leaves_no_kept_count_behind() {
        let calls = serial_calls(&["Project"]);
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        calls.end_all();
        assert_eq!(calls.in_flight_count(), 0);
        let _c = opened(&calls, "c", write("Project"));
        assert_eq!(calls.sent(), ["a", "c"]);
    }

    #[test]
    fn a_kept_write_waits_for_a_write_its_predecessors_work_made_that_is_still_at_its_driver() {
        let calls = serial_calls(&["Project"]);
        let _w1 = opened(&calls, "w1", write("Project"));
        let _w2 = opened(&calls, "w2", write("Project"));
        made_by(&calls, "w1", "n", write("Project"));
        assert_eq!(calls.sent(), ["w1", "n"]);
        calls.land("w1", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["w1", "n"]);
        calls.land("n", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["w1", "n", "w2"]);
    }

    #[test]
    fn a_write_to_two_stores_made_by_the_work_of_a_writer_of_one_still_waits_on_the_other() {
        let calls = serial_calls(&["Project", "Task"]);
        let _w0 = opened(&calls, "w0", write("Project"));
        let _w1 = opened(&calls, "w1", write("Task"));
        let both = IoRequest::write_rows_in(
            RowWriteBatch {
                ops: ["Project", "Task"].map(|entity| RowWriteOp::Upsert { entity_type: entity.into(), data: Value::Null }).into(),
                on_failure: RowWriteFailureMode::Atomic,
            },
            str::to_string,
        );
        made_by(&calls, "w1", "n", both);
        assert_eq!(calls.sent(), ["w0", "w1"]);
        calls.land("w0", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["w0", "w1", "n"]);
    }

    // Both are exempt from the store their cause holds, so neither waits for the other.
    #[test]
    fn two_writes_made_by_one_open_writes_work_are_both_sent_at_once() {
        let calls = serial_calls(&["Project"]);
        let _w1 = opened(&calls, "w1", write("Project"));
        made_by(&calls, "w1", "n1", write("Project"));
        made_by(&calls, "w1", "n2", write("Project"));
        assert_eq!(calls.sent(), ["w1", "n1", "n2"]);
    }

    #[test]
    fn a_read_after_a_landed_write_follows_no_read_opened_before_the_write() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let _write = opened(&calls, "w1", write("Project"));
        calls.land("w1", &DispatchOutcomes::default());
        assert!(!opened(&calls, "s2", read("Project", "p1")).follows());
    }

    #[test]
    fn control_a_read_after_a_landed_write_of_another_entity_follows_the_open_read() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let _write = opened(&calls, "w1", write("Task"));
        calls.land("w1", &DispatchOutcomes::default());
        assert_eq!(opened(&calls, "s2", read("Project", "p1")).key(), "s1");
    }

    #[test]
    fn a_read_in_flight_across_a_whole_write_is_not_kept() {
        let calls = Drivers::default();
        let _lead = opened(&calls, "s1", read("Project", "p1"));
        let _write = opened(&calls, "w1", write("Project"));
        calls.land("w1", &DispatchOutcomes::default());
        calls.land("s1", &found("s1"));
        assert!(!opened(&calls, "s2", read("Project", "p1")).follows());
    }

    #[test]
    fn control_a_read_in_flight_across_a_write_of_another_entity_is_kept() {
        let calls = Drivers::default();
        let _lead = opened(&calls, "s1", read("Project", "p1"));
        let _write = opened(&calls, "w1", write("Task"));
        calls.land("w1", &DispatchOutcomes::default());
        calls.land("s1", &found("s1"));
        assert!(opened(&calls, "s2", read("Project", "p1")).follows());
    }

    #[test]
    fn a_landed_write_leaves_no_read_kept_before_it() {
        let calls = Drivers::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        let _write = opened(&calls, "w1", write("Project"));
        calls.land("w1", &DispatchOutcomes::default());
        assert!(!opened(&calls, "s2", read("Project", "p1")).follows());
    }

    #[test]
    fn a_reply_taken_after_a_registration_is_not_kept() {
        let calls = Drivers::default();
        let _lead = opened(&calls, "s1", read("Project", "p1"));
        calls.publish(Some("Rows"));
        calls.land("s1", &found("s1"));
        assert!(!opened(&calls, "s2", read("Project", "p1")).follows());
    }

    #[test]
    fn control_a_reply_taken_after_another_drivers_registration_is_kept() {
        let calls = Drivers::default();
        let _lead = opened(&calls, "s1", read("Project", "p1"));
        calls.publish(Some("Other"));
        calls.land("s1", &found("s1"));
        assert!(opened(&calls, "s2", read("Project", "p1")).follows());
    }

    #[test]
    fn an_ask_made_before_a_registration_is_refused_and_sends_no_pass() {
        for driver in [None, Some("Rows")] {
            let calls = Drivers::default();
            calls.publish(driver);
            let call = StoreCall::new("s1", None);
            let asked = Asked::new(&ask("s1", read("Project", "p1")), call.clone(), ProcessId::Program, true, Vec::new(), Arc::default(), Origin::root()).under(0);
            calls.turn("Rows", DriverMail::Ask(Box::new(asked)), &|_, _| false);
            assert!(matches!(call.reply(), Some(Err(Down::ReRegistered(_)))));
            assert!(calls.sent().is_empty());
            assert_eq!(calls.in_flight_count(), 0);
        }
    }

    #[test]
    fn control_an_ask_made_after_a_registration_is_sent() {
        for driver in [None, Some("Rows")] {
            let calls = Drivers::default();
            calls.publish(driver);
            let call = opened(&calls, "s1", read("Project", "p1"));
            assert!(!call.ready());
            assert_eq!(calls.sent(), ["s1"]);
        }
    }

    #[test]
    fn a_later_write_does_not_overtake_a_held_write_on_the_store_they_share() {
        let calls = serial_calls(&["Project", "Task"]);
        let _a = opened(&calls, "a", write("Project"));
        let both = IoRequest::write_rows_in(
            RowWriteBatch {
                ops: ["Project", "Task"].map(|entity| RowWriteOp::Upsert { entity_type: entity.into(), data: Value::Null }).into(),
                on_failure: RowWriteFailureMode::Atomic,
            },
            str::to_string,
        );
        let _b = opened(&calls, "b", both);
        let _c = opened(&calls, "c", write("Task"));
        assert_eq!(calls.sent(), ["a"]);
        calls.land("a", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "b"]);
        calls.land("b", &DispatchOutcomes::default());
        assert_eq!(calls.sent(), ["a", "b", "c"]);
    }

    #[test]
    fn control_a_later_write_passes_a_held_write_it_shares_no_store_with() {
        let calls = serial_calls(&["Project", "Task"]);
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        let _c = opened(&calls, "c", write("Task"));
        assert_eq!(calls.sent(), ["a", "c"]);
    }

    #[test]
    fn a_follower_is_listed_among_the_askers_of_the_call_it_joined() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let follower = ProcessId::viewer("v");
        let _follow = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), follower.clone(), |_| false);
        assert!(calls.0.lock().calls["Rows"].open[0].frame.askers() == [ProcessId::Program, follower]);
    }

    #[test]
    fn control_an_asker_of_another_row_is_not_listed_on_the_open_call() {
        let calls = Drivers::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let _other = calls.call_for(&ask("s2", read("Project", "p2")), &Origin::root(), ProcessId::viewer("v"), |_| false);
        assert!(calls.0.lock().calls["Rows"].open[0].frame.askers() == [ProcessId::Program]);
    }
}
