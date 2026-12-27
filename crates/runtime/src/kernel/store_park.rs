//! EXEC-STORE-4, EXEC-STORE-7: a store ask is a call by reference. The asker parks on its call's reply slot; the
//! dispatch of the driver's work that replies fills it, or, once the asker has parked, the last of the work booked for
//! the call settling with no reply does. An identical read may follow a call whose driver has parked on its work.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::call::{CallSlot, Down, Landing, Tap};
use super::owners::OwnerPool;
use super::process::{CallChain, Origin, ProcessId};
use super::resumable::DispatchOutcomes;
use super::RuntimeKernel;
use crate::resumable::{DispatchContinuation, DispatchError, IoRequest, StoreAsk};
use crate::config::DispatchClock;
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

/// EXEC-STORE-8: the most landed reads the store seam keeps; a new one past it drops the oldest.
pub(crate) const READ_CACHE_ENTRIES: usize = 1024;

/// Whether `outcomes` carry the driver's reply to the ask `key`.
pub(crate) fn carries_reply(key: &str, outcomes: &DispatchOutcomes) -> bool {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).any(|er| {
        matches!(&er.effect, Effect::Emit { event, payload } if REPLY_EVENTS.contains(&event.as_str()) && reply_key(payload) == Some(key))
    })
}

fn reply_keys(outcomes: &DispatchOutcomes) -> Vec<&str> {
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

type StoreSlot = CallSlot<Arc<DispatchOutcomes>>;

/// One asker's call: the key the driver's reply carries (for a follower, the read it shares) and its reply slot.
#[derive(Clone)]
pub(crate) struct StoreCall {
    key: String,
    slot: Arc<StoreSlot>,
    /// The leader's slot: its chain is the open call's, shared by every asker of it.
    frame: Arc<StoreSlot>,
    follows: bool,
    /// The open call's [`FrameCall`], carried by the leader to its frame's process with the driver pass.
    cell: Option<Arc<FrameCall>>,
}

/// What the process of an open call's frame holds of the call (EXEC-CONC-14): the chain its waits are published on, the
/// works of every asker and the processes that asked. The process lives until the call ends.
pub(crate) struct FrameCall {
    /// The leader's reply slot, whose chain is the call's.
    slot: Arc<StoreSlot>,
    /// `None` once the call has ended. No other lock is taken while it is held.
    heard: Mutex<Option<(Origin, Vec<ProcessId>)>>,
    /// The frame's process, told when the call ends.
    home: OnceLock<(Weak<OwnerPool>, ProcessId)>,
}

impl FrameCall {
    pub(crate) fn open(&self) -> bool {
        self.heard.lock().is_some()
    }

    pub(crate) fn chain(&self, key: &str) -> Option<Arc<CallChain>> {
        self.open().then(|| self.slot.chain_of(|| ProcessId::store_call(key)))
    }

    pub(crate) fn origin(&self) -> Origin {
        self.heard.lock().as_ref().map_or_else(Origin::root, |(origin, _)| origin.clone())
    }

    pub(crate) fn askers(&self) -> Vec<ProcessId> {
        self.heard.lock().as_ref().map_or_else(Vec::new, |(_, askers)| askers.clone())
    }

    fn join(&self, more: &Origin) {
        if let Some((origin, _)) = self.heard.lock().as_mut() {
            origin.join(more);
        }
    }

    fn asked_by(&self, asker: ProcessId) {
        if let Some((_, askers)) = self.heard.lock().as_mut() {
            askers.push(asker);
        }
    }

    fn end(&self) {
        let ended = self.heard.lock().take();
        if ended.is_none() {
            return;
        }
        if let Some((pool, frame)) = self.home.get() {
            if let Some(pool) = pool.upgrade() {
                pool.rest(frame);
            }
        }
    }
}

/// The first pass of a store ask's driver, run as the first message of the ask's frame mailbox (EXEC-STORE-4): every
/// completion of the frame's asks queues behind it.
pub(crate) struct DriverPass {
    pub(crate) driver: DispatchContinuation,
    pub(crate) call: StoreCall,
    /// What the asking step stepped in when it sent the pass; the frame's turn starts from it.
    pub(crate) context: Arc<super::viewer_scope::RunContext>,
    /// The works of the turn that sent the pass.
    pub(crate) origin: Origin,
}

impl std::fmt::Debug for StoreCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreCall")
            .field("key", &self.key)
            .field("follows", &self.follows)
            .field("replied", &self.ready())
            .finish()
    }
}

impl StoreCall {
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// What a wait on this call rests on: the waits the frame answering it publishes.
    pub(crate) fn frame_work(&self) -> super::process::Work {
        super::process::Work::Call(self.frame.chain_of(|| ProcessId::store_call(&self.key)))
    }

    /// A follower runs no driver: its reply is the one the read it shares lands.
    pub(crate) fn follows(&self) -> bool {
        self.follows
    }

    /// What `frame`, the process of this call's frame in `pool`, holds of the call as the driver pass reaches it.
    pub(crate) fn hosted(&self, pool: &Arc<OwnerPool>, frame: &ProcessId) -> Option<Arc<FrameCall>> {
        let cell = Arc::clone(self.cell.as_ref()?);
        let _ = cell.home.set((Arc::downgrade(pool), frame.clone()));
        Some(cell)
    }

    pub(crate) fn ready(&self) -> bool {
        self.slot.ready()
    }

    pub(crate) fn reply(&self) -> Option<CallReply> {
        self.slot.reply()
    }

    /// Run `wake` once the reply has landed, at once when it already has; every wake registered runs.
    pub(crate) fn when_ready(&self, wake: Wake) {
        self.slot.when_ready(wake);
    }

    /// A caller that cannot wait in place ends its own call with no reply; a reply that came first stands.
    pub(crate) fn give_up(&self) {
        self.slot.fill(Ok(Arc::default()));
    }

    /// End this asker's call, and no other, for `down`; a reply that came first stands.
    pub(crate) fn end(&self, down: Down) {
        self.slot.fill(Err(down));
    }
}

struct OpenCall {
    cell: Arc<FrameCall>,
    key: String,
    driver: String,
    request: IoRequest,
    shares: bool,
    /// A read that may be kept once it lands (EXEC-STORE-8): no write to its entity started while it was in flight.
    keeps: bool,
    /// The asker's driver run has ended: from now on the call ends with no reply once its booked work has settled.
    parked: bool,
    /// Each caller's reply.
    callers: Vec<Arc<StoreSlot>>,
    /// The host keys of the driver's deferred asks booked for this call and not yet answered, once per booking.
    work: Vec<String>,
    /// When the call opened, by the kernel's dispatch clock.
    opened_ms: f64,
    /// Logged once as open past [`OPEN_CALL_REPORT_MS`].
    reported: bool,
    /// The stores this call writes that its driver writes one at a time (`serialWrites`); empty for any other call.
    serial: Vec<Box<str>>,
    /// The sending of the call's driver pass, kept while another write [`blocks`] it.
    held: Option<Held>,
    /// The stores of `serial` a kept pass takes its turn on: all but those an open write that caused this one holds.
    waits_on: Vec<Box<str>>,
    /// The call's driver pass was sent.
    sent: bool,
    /// The call takes a place of its driver's `maxOpen`: all but an ask an open call of the same driver made.
    counted: bool,
    /// The table ensure this call asks its driver, which every run that asks it meanwhile shares.
    ensure: Option<crate::resumable::EnsureIndexes>,
}

/// The sending of a driver pass that waits its turn.
type Held = Box<dyn FnOnce() + Send>;

/// `other` holds up a write of `driver` to `stores` (EXEC-STORE-4): it writes one of them through the same driver and
/// either opened first or is already at its driver. A write the driver's own open call made (`counted` is false) waits
/// only for one at the driver: an unsent one may itself wait for the place that open call holds. The one rule both the
/// sending and the releasing read.
fn blocks(other: &OpenCall, opened_first: bool, driver: &str, stores: &[Box<str>], counted: bool) -> bool {
    other.driver == driver && (opened_first && counted || other.sent) && other.serial.iter().any(|store| stores.contains(store))
}

/// `origin`'s work is part of a call `driver` is answering: what it asks takes no place and waits for none.
fn made_by_its_driver(open: &[OpenCall], driver: &str, origin: &Origin) -> bool {
    open.iter().any(|other| other.sent && other.driver == driver && origin.part_of(&super::process::Work::Frame(Arc::from(other.key.as_str()))))
}

/// A call dropped with callers still waiting (its table went with the kernel) ends them: an ask never waits forever.
impl Drop for OpenCall {
    fn drop(&mut self) {
        self.cell.end();
        if self.callers.is_empty() {
            return;
        }
        let message = format!("store driver {} ended before it replied to ask {}", self.driver, self.key);
        for slot in std::mem::take(&mut self.callers) {
            slot.fill(Err(Down::Ended(message.clone())));
        }
    }
}

/// The store calls in flight, by the key of the ask whose driver answers them; shared by every kernel of a program.
/// Their ages read the kernel's dispatch clock (`None`: the wall clock).
#[derive(Clone, Default)]
pub(crate) struct StoreCalls {
    open: Arc<Mutex<Vec<OpenCall>>>,
    clock: Option<DispatchClock>,
    tap: Arc<Mutex<Option<Tap>>>,
    /// The landed reads kept for the `maxAgeMs` their reply carries (EXEC-STORE-8).
    kept: Arc<Mutex<KeptReads>>,
    /// How many open calls hold their driver pass: written under `open`'s lock, read off it where a call leaves, so
    /// a program with no serial driver takes no lock there.
    held: Arc<core::sync::atomic::AtomicUsize>,
    /// The entity types whose driver declared `serialWrites`, set at registration.
    serial_entities: Arc<Mutex<Vec<Box<str>>>>,
    declares_serial: Arc<core::sync::atomic::AtomicBool>,
    /// How many asks each driver that states `maxOpen` answers at the same time, set at registration.
    max_open: Arc<Mutex<Vec<(Box<str>, usize)>>>,
    bounds_a_driver: Arc<core::sync::atomic::AtomicBool>,
}

/// The kept reads, indexed by [`KeptReads::hash_of`]; [`same_read`] alone decides which one answers.
#[derive(Default)]
struct KeptReads {
    reads: hashbrown::HashTable<Kept>,
    hasher: hashbrown::DefaultHashBuilder,
    /// The order the next read is kept in: the lowest one held is the oldest.
    next: u64,
}

impl KeptReads {
    /// Hashes borrowed scalar fields of the ask only, so equal asks always hash alike and a lookup allocates nothing.
    fn hash_of(&self, driver: &str, request: &IoRequest) -> u64 {
        let mut state = self.hasher.build_hasher();
        driver.hash(&mut state);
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
}

/// Whether two store asks are the same read: the one notion a shared call and a kept read answer by.
fn same_read(driver: &str, request: &IoRequest, ask_driver: &str, ask_request: &IoRequest) -> bool {
    driver == ask_driver && request == ask_request
}

/// A landed read kept until `until_ms` by the dispatch clock (EXEC-STORE-8), answered under its leader's `key`.
struct Kept {
    driver: String,
    request: IoRequest,
    key: String,
    reply: Arc<DispatchOutcomes>,
    until_ms: f64,
    hash: u64,
    order: u64,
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

impl std::fmt::Debug for StoreCalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreCalls")
            .field("in_flight", &self.open.lock().len())
            .finish()
    }
}

fn entity_of(request: &IoRequest) -> Option<&str> {
    match request {
        IoRequest::ReadRow { entity_type, .. }
        | IoRequest::ListRows { entity_type, .. }
        | IoRequest::QueryRows { entity_type, .. } => Some(entity_type),
        _ => None,
    }
}

/// A write of the entity `request` reads is open: it may land before or after that read looks.
fn under_write(open: &[OpenCall], request: &IoRequest) -> bool {
    entity_of(request).is_some_and(|entity| {
        open.iter().any(|call| matches!(&call.request, IoRequest::WriteRows { batch, .. } if batch.ops.iter().any(|op| op.entity_type() == entity)))
    })
}

fn deliver(mut call: OpenCall, outcomes: &Arc<DispatchOutcomes>) {
    tracing::debug!(key = %call.key, callers = call.callers.len(), replied = carries_reply(&call.key, outcomes), "store-call: landed");
    call.cell.end();
    for slot in std::mem::take(&mut call.callers) {
        slot.fill(Ok(Arc::clone(outcomes)));
    }
}

fn end_callers(mut call: OpenCall, down: &Down) {
    call.cell.end();
    for slot in std::mem::take(&mut call.callers) {
        slot.fill(Err(down.clone()));
    }
}

impl StoreCalls {
    pub(crate) fn clocked(clock: Option<DispatchClock>) -> Self {
        Self { clock, ..Self::default() }
    }

    /// Record every call's landing on the schedule `tap` follows, as `call-landed:<ask key>`; `None` stops.
    pub(crate) fn follow(&self, tap: Option<Tap>) {
        *self.tap.lock() = tap;
    }

    fn landing_of(&self, key: &str) -> Option<Landing> {
        self.tap.lock().clone().map(|tap| Landing { tap, label: key.to_string() })
    }

    fn now(&self) -> f64 {
        match &self.clock {
            Some(clock) => clock(),
            None => orbital_core_base::time_util::now_millis_f64(),
        }
    }

    pub(crate) fn in_flight_count(&self) -> usize {
        self.open.lock().len()
    }

    /// The age in whole milliseconds of the oldest open call, 0 when none; each call open past
    /// [`OPEN_CALL_REPORT_MS`] is logged once. The calls stay open.
    pub(crate) fn oldest_age_ms(&self) -> usize {
        let mut open = self.open.lock();
        if open.is_empty() {
            return 0;
        }
        let now = self.now();
        let mut oldest: f64 = 0.0;
        for call in open.iter_mut() {
            let age = (now - call.opened_ms).max(0.0);
            oldest = oldest.max(age);
            if age >= OPEN_CALL_REPORT_MS && !call.reported {
                call.reported = true;
                tracing::warn!(key = %call.key, driver = %call.driver, entity = ?entity_of(&call.request), parked = call.parked, callers = call.callers.len(), work = ?call.work, age_ms = age as u64, "store-call: open past the report age, still waiting for its driver's reply");
            }
        }
        oldest as usize
    }

    pub(crate) fn booking_count(&self) -> usize {
        self.open.lock().iter().map(|call| call.work.len()).sum()
    }

    /// The program registered `drivers` again: their open calls end, each asker failing with the ask named. A
    /// registration replaces a driver orbital's definition, so the work booked under the old one answers nobody.
    pub(crate) fn end_driven_by(&self, drivers: &[String]) {
        let ended: Vec<OpenCall> = {
            let mut open = self.open.lock();
            let (ended, kept): (Vec<OpenCall>, Vec<OpenCall>) =
                std::mem::take(&mut *open).into_iter().partition(|call| drivers.contains(&call.driver));
            *open = kept;
            ended
        };
        self.kept.lock().reads.retain(|read| !drivers.contains(&read.driver));
        for call in ended {
            tracing::debug!(key = %call.key, driver = %call.driver, "store-call: its driver was registered again");
            let down = Down::ReRegistered(format!("store driver {} was registered again before it replied to ask {}", call.driver, call.key));
            end_callers(call, &down);
        }
        // The ended calls' kept passes went with them; the count is read again.
        self.send_released();
    }

    /// The program was registered again: every open call ends, whatever its driver, each asker failing with the ask named.
    pub(crate) fn end_all(&self) {
        let ended: Vec<OpenCall> = {
            let mut open = self.open.lock();
            // Every kept pass goes with its call.
            self.held.store(0, core::sync::atomic::Ordering::Relaxed);
            std::mem::take(&mut *open)
        };
        self.kept.lock().reads.clear();
        for call in ended {
            tracing::debug!(key = %call.key, driver = %call.driver, "store-call: the program was registered again");
            let down = Down::ReRegistered(format!("the program was registered again before store driver {} replied to ask {}", call.driver, call.key));
            end_callers(call, &down);
        }
    }

    /// The call for a step's `ask`: a follower of an identical read whose driver has parked on its own work, or a call
    /// of its own. A write stops every call reading an entity it writes from taking followers, and a read opened while that
    /// write is open takes none either. The call's frame is then
    /// part of `origin`'s works too. A join is a wait: when `declines` says the open call's frame waits on `origin`,
    /// the asker takes a call of its own (EXEC-CONC-14). `asker` is the process whose turn asks.
    pub(crate) fn call_for(&self, ask: &StoreAsk, origin: &Origin, asker: ProcessId, declines: impl Fn(Arc<CallChain>) -> bool) -> StoreCall {
        let now = self.now();
        let landing = self.landing_of(&ask.key);
        let serial = self.serial_of(&ask.request);
        let mut open = self.open.lock();
        if let IoRequest::WriteRows { batch, .. } = &ask.request {
            for call in open.iter_mut() {
                if entity_of(&call.request).is_some_and(|entity| batch.ops.iter().any(|op| op.entity_type() == entity)) {
                    call.shares = false;
                    call.keeps = false;
                }
            }
            self.kept.lock().reads.retain(|kept| !entity_of(&kept.request).is_some_and(|entity| batch.ops.iter().any(|op| op.entity_type() == entity)));
        }
        // A read opened while a write of its entity is still open may look before or after that write lands, so it is
        // nobody else's answer and is not kept.
        let mut shares = SHARES && ask.ensure.is_none() && entity_of(&ask.request).is_some() && !under_write(&open, &ask.request);
        let mut judged: Option<String> = None;
        if shares {
            // A read still waiting for its driver answers another like it too, except one that driver's own open call made:
            // the place waited for may be that call's.
            let follows_held = self.bounds_a_driver() && !made_by_its_driver(&open, &ask.driver, origin);
            loop {
                if let Some(call) = self.kept_answer(ask, now) {
                    return call;
                }
                let Some(call) = open
                    .iter_mut()
                    .find(|call| call.shares && (call.parked || follows_held && call.held.is_some()) && same_read(&call.driver, &call.request, &ask.driver, &ask.request))
                else {
                    break;
                };
                match judged.take() {
                    Some(key) if key == call.key => {
                        let slot = Arc::new(StoreSlot::new(String::new(), landing));
                        call.callers.push(Arc::clone(&slot));
                        call.cell.asked_by(asker);
                        call.cell.join(origin);
                        return StoreCall { key, slot, frame: Arc::clone(&call.cell.slot), follows: true, cell: None };
                    }
                    _ => {
                        // Judged off the calls' lock, which is never held over a process's.
                        let key = call.key.clone();
                        let chain = call.cell.slot.chain_of(|| ProcessId::store_call(&key));
                        drop(open);
                        let declined = declines(chain);
                        open = self.open.lock();
                        // A write issued while the lock was away did not see this read.
                        if under_write(&open, &ask.request) {
                            shares = false;
                            break;
                        }
                        if declined {
                            break;
                        }
                        judged = Some(key);
                    }
                }
            }
        }
        Self::open(&mut open, ask, asker, shares, now, landing, origin.clone(), serial)
    }

    /// The open call `key` answers an asker of `origin`'s works too.
    pub(crate) fn join_origin(&self, key: &str, origin: &Origin) {
        if let Some(call) = self.open.lock().iter().find(|call| call.key == key) {
            call.cell.join(origin);
        }
    }

    /// A follower answered at once by a kept landed read identical to `ask` (EXEC-STORE-8); an expired one is dropped.
    fn kept_answer(&self, ask: &StoreAsk, now: f64) -> Option<StoreCall> {
        let mut kept = self.kept.lock();
        let hash = kept.hash_of(&ask.driver, &ask.request);
        let found = kept.reads.find_entry(hash, |read| same_read(&read.driver, &read.request, &ask.driver, &ask.request)).ok()?;
        if found.get().until_ms <= now {
            found.remove();
            return None;
        }
        let read = found.get();
        let slot = Arc::new(StoreSlot::new(String::new(), self.landing_of(&ask.key)));
        slot.fill(Ok(Arc::clone(&read.reply)));
        tracing::debug!(key = %ask.key, kept = %read.key, "store-call: answered by a kept read");
        Some(StoreCall { key: read.key.clone(), frame: Arc::clone(&slot), slot, follows: true, cell: None })
    }

    /// Keep `call`'s landed read for the `maxAgeMs` its reply carries, when it may be kept (EXEC-STORE-8).
    fn keep(&self, call: &OpenCall, outcomes: &Arc<DispatchOutcomes>) {
        if !call.keeps {
            return;
        }
        let Some(ms) = kept_for(&call.key, outcomes) else {
            return;
        };
        let now = self.now();
        let mut kept = self.kept.lock();
        let hash = kept.hash_of(&call.driver, &call.request);
        if let Ok(found) = kept.reads.find_entry(hash, |read| same_read(&read.driver, &read.request, &call.driver, &call.request)) {
            found.remove();
        }
        if kept.reads.len() >= READ_CACHE_ENTRIES {
            kept.reads.retain(|read| read.until_ms > now);
        }
        if kept.reads.len() >= READ_CACHE_ENTRIES {
            if let Some((hash, order)) = kept.reads.iter().min_by_key(|read| read.order).map(|read| (read.hash, read.order)) {
                if let Ok(oldest) = kept.reads.find_entry(hash, |read| read.order == order) {
                    oldest.remove();
                }
            }
        }
        let order = kept.next;
        kept.next += 1;
        let read = Kept {
            driver: call.driver.clone(),
            request: call.request.clone(),
            key: call.key.clone(),
            reply: Arc::clone(outcomes),
            until_ms: now + ms,
            hash,
            order,
        };
        kept.reads.insert_unique(hash, read, |read| read.hash);
    }

    /// A call that stops no read from sharing: a seed, an index ensure, a resolve's read. An ensure another run has open
    /// is the same work, so its asker waits for that one's reply (EXEC-STORE-6); no other is shared.
    pub(crate) fn own(&self, ask: &StoreAsk, asker: ProcessId) -> StoreCall {
        let now = self.now();
        let landing = self.landing_of(&ask.key);
        let serial = self.serial_of(&ask.request);
        let mut open = self.open.lock();
        if SHARES && ask.ensure.is_some() {
            if let Some(call) = open.iter_mut().find(|call| call.driver == ask.driver && call.ensure == ask.ensure) {
                let slot = Arc::new(StoreSlot::new(String::new(), landing));
                call.callers.push(Arc::clone(&slot));
                call.cell.asked_by(asker);
                return StoreCall { key: call.key.clone(), slot, frame: Arc::clone(&call.cell.slot), follows: true, cell: None };
            }
        }
        Self::open(&mut open, ask, asker, false, now, landing, Origin::root(), serial)
    }

    /// `serial` is set here, under the lock that orders the calls: a later call always finds an earlier write marked.
    fn open(open: &mut Vec<OpenCall>, ask: &StoreAsk, asker: ProcessId, shares: bool, opened_ms: f64, landing: Option<Landing>, origin: Origin, serial: Vec<Box<str>>) -> StoreCall {
        let slot = Arc::new(StoreSlot::new(String::new(), landing));
        let cell = Arc::new(FrameCall { slot: Arc::clone(&slot), heard: Mutex::new(Some((origin, vec![asker]))), home: OnceLock::new() });
        open.push(OpenCall {
            cell: Arc::clone(&cell),
            key: ask.key.clone(),
            driver: ask.driver.clone(),
            request: ask.request.clone(),
            shares,
            keeps: shares,
            parked: false,
            callers: vec![Arc::clone(&slot)],
            work: Vec::new(),
            opened_ms,
            reported: false,
            serial,
            held: None,
            waits_on: Vec::new(),
            sent: false,
            counted: true,
            ensure: ask.ensure.clone(),
        });
        StoreCall { key: ask.key.clone(), frame: Arc::clone(&slot), slot, follows: false, cell: Some(cell) }
    }

    /// `entity_type`'s driver declared (or no longer declares) that its writes to one store run one at a time
    /// (`serialWrites`): read when a call opens.
    pub(crate) fn declare_serial(&self, entity_type: &str, serial: bool) {
        let mut declared = self.serial_entities.lock();
        declared.retain(|entity| &**entity != entity_type);
        if serial {
            declared.push(Box::from(entity_type));
        }
        self.declares_serial.store(!declared.is_empty(), core::sync::atomic::Ordering::Relaxed);
    }

    /// Some driver declared `serialWrites`: a program with none never takes the path that keeps a pass.
    pub(crate) fn declares_serial(&self) -> bool {
        self.declares_serial.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// `driver` states (or no longer states) that it answers at most `most` asks at the same time (`maxOpen`).
    pub(crate) fn declare_max_open(&self, driver: &str, most: Option<usize>) {
        let mut stated = self.max_open.lock();
        stated.retain(|(bounded, _)| &**bounded != driver);
        stated.extend(most.map(|most| (Box::from(driver), most)));
        self.bounds_a_driver.store(!stated.is_empty(), core::sync::atomic::Ordering::Relaxed);
    }

    /// Some driver states `maxOpen`: a program with none never takes the path that keeps a pass.
    pub(crate) fn bounds_a_driver(&self) -> bool {
        self.bounds_a_driver.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// The places `driver` has left among `open`; none stated is no bound.
    fn places_left(&self, open: &[OpenCall], driver: &str) -> usize {
        let Some(most) = self.max_open.lock().iter().find(|(bounded, _)| **bounded == *driver).map(|(_, most)| *most) else {
            return usize::MAX;
        };
        most.saturating_sub(open.iter().filter(|call| call.sent && call.counted && call.driver == driver).count())
    }

    /// The stores `request` writes whose driver writes them one at a time; none for a read.
    fn serial_of(&self, request: &IoRequest) -> Vec<Box<str>> {
        let IoRequest::WriteRows { collections, .. } = request else {
            return Vec::new();
        };
        if !self.declares_serial() {
            return Vec::new();
        }
        let declared = self.serial_entities.lock();
        collections.iter().filter(|(entity, _)| declared.iter().any(|d| **d == **entity)).map(|(_, store)| Box::from(store.as_str())).collect()
    }

    /// Send `key`'s driver pass in its turn (EXEC-STORE-4). A write to stores its driver writes one at a time is kept
    /// until every earlier open write of one of them by that driver has left `open`; `send` runs then, off the calls'
    /// lock. A write the work of such an earlier call makes (`origin` is part of its frame) is sent now, ahead of
    /// whatever else waits: the call that made it cannot leave before it. Any ask waits, oldest first, while its driver
    /// answers as many as its `maxOpen` states; one the driver's own open call made takes no place, for the same reason.
    pub(crate) fn send_in_turn(&self, key: &str, origin: &Origin, send: Held) {
        let send = {
            let mut open = self.open.lock();
            match open.iter().position(|call| call.key == key) {
                None => Some(send),
                Some(at) => {
                    let driver = open[at].driver.as_str();
                    // Store by store: a store an open write that caused this one holds is not waited on.
                    let waits_on: Vec<Box<str>> = open[at]
                        .serial
                        .iter()
                        .filter(|store| {
                            !open[..at].iter().any(|before| {
                                before.driver == driver
                                    && before.serial.contains(*store)
                                    && origin.part_of(&super::process::Work::Frame(Arc::from(before.key.as_str())))
                            })
                        })
                        .cloned()
                        .collect();
                    let counted = !made_by_its_driver(&open, driver, origin);
                    let waits_a_write = open.iter().enumerate().any(|(i, other)| i != at && blocks(other, i < at, driver, &waits_on, counted));
                    let waits_a_place = counted && self.bounds_a_driver() && (self.places_left(&open, driver) == 0 || open[..at].iter().any(|other| other.driver == driver && other.counted && other.held.is_some() && other.waits_on.is_empty()));
                    let call = &mut open[at];
                    call.counted = counted;
                    if waits_a_write || waits_a_place {
                        tracing::debug!(key = %call.key, driver = %call.driver, waits_a_write, "store-call: its pass waits its turn");
                        call.held = Some(send);
                        call.waits_on = waits_on;
                        self.held.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        None
                    } else {
                        call.sent = true;
                        Some(send)
                    }
                }
            }
        };
        if let Some(send) = send {
            send();
        }
    }

    /// Send the kept passes whose turn has come: called wherever a call leaves `open`.
    fn send_released(&self) {
        if self.held.load(core::sync::atomic::Ordering::Relaxed) == 0 {
            return;
        }
        let ready: Vec<Held> = {
            let mut open = self.open.lock();
            let mut ready = Vec::new();
            // Each driver's places are counted once, then taken one by one as its asks are sent, oldest first.
            let mut places: Vec<(String, usize)> = Vec::new();
            for at in 0..open.len() {
                let call = &open[at];
                if call.held.is_none() {
                    continue;
                }
                let of_driver = places.iter().position(|(driver, _)| *driver == call.driver).unwrap_or_else(|| {
                    places.push((call.driver.clone(), self.places_left(&open, &call.driver)));
                    places.len() - 1
                });
                if call.counted && places[of_driver].1 == 0 {
                    continue;
                }
                if !call.waits_on.is_empty() && open.iter().enumerate().any(|(i, other)| i != at && blocks(other, i < at, &call.driver, &call.waits_on, call.counted)) {
                    continue;
                }
                let call = &mut open[at];
                call.sent = true;
                if call.counted {
                    places[of_driver].1 -= 1;
                }
                ready.extend(call.held.take());
            }
            self.held.store(open.iter().filter(|call| call.held.is_some()).count(), core::sync::atomic::Ordering::Relaxed);
            ready
        };
        for send in ready {
            send();
        }
    }

    /// Every caller of `key` has `outcomes`: the driver replied in its own run, or failed (no reply).
    pub(crate) fn land(&self, key: &str, outcomes: &DispatchOutcomes) {
        // Kept under the calls' lock, so a write issued next finds the kept read and drops it.
        let landed = {
            let mut open = self.open.lock();
            open.iter().position(|call| call.key == key).map(|at| {
                let call = open.remove(at);
                let outcomes = Arc::new(outcomes.clone());
                self.keep(&call, &outcomes);
                (call, outcomes)
            })
        };
        if let Some((call, outcomes)) = landed {
            deliver(call, &outcomes);
            self.send_released();
        }
    }

    /// The driver's pass for call `key` failed, crashed or was refused: every caller of it ends for `down`.
    pub(crate) fn fail_call(&self, key: &str, down: &Down) {
        let failed = {
            let mut open = self.open.lock();
            open.iter().position(|call| call.key == key).map(|at| open.remove(at))
        };
        if let Some(call) = failed {
            end_callers(call, down);
            self.send_released();
        }
    }

    /// The driver's own run ended without a reply: the call now waits for the work booked for it, and ends with no
    /// reply at once when none is open.
    pub(crate) fn park(&self, call: &StoreCall) {
        let settled = {
            let mut open = self.open.lock();
            let Some(at) = open.iter().position(|c| c.key == call.key) else { return };
            open[at].parked = true;
            let done = open[at].work.is_empty();
            done.then(|| open.remove(at))
        };
        if let Some(settled) = settled {
            deliver(settled, &Arc::default());
            self.send_released();
        }
    }

    /// A finished dispatch's outcomes reply to every call whose key a reply event carries.
    pub(crate) fn offer(&self, outcomes: &DispatchOutcomes) {
        let keys = reply_keys(outcomes);
        if keys.is_empty() {
            return;
        }
        let (landed, outcomes) = {
            let mut open = self.open.lock();
            let (landed, kept): (Vec<OpenCall>, Vec<OpenCall>) =
                std::mem::take(&mut *open).into_iter().partition(|call| keys.contains(&call.key.as_str()));
            *open = kept;
            if landed.is_empty() {
                return;
            }
            let outcomes = Arc::new(outcomes.clone());
            for call in &landed {
                self.keep(call, &outcomes);
            }
            (landed, outcomes)
        };
        for call in landed {
            deliver(call, &outcomes);
        }
        self.send_released();
    }

    /// The driver's work for call `key` deferred the host ask `work`: the call waits for it too.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn book(&self, key: &str, work: &str) {
        if let Some(call) = self.open.lock().iter_mut().find(|call| call.key == key) {
            call.work.push(work.to_string());
        }
    }

    /// The booking of `work` for call `key`, answered when the guard drops (its completion has run, whatever it did).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn booked(&self, key: &str, work: &str) -> BookedWork {
        BookedWork { calls: self.clone(), key: key.to_string(), work: work.to_string() }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn answered(&self, key: &str, work: &str) {
        let settled = {
            let mut open = self.open.lock();
            let Some(at) = open.iter().position(|c| c.key == key) else { return };
            let call = &mut open[at];
            if let Some(one) = call.work.iter().position(|w| w == work) {
                call.work.remove(one);
            }
            let done = call.parked && call.work.is_empty();
            done.then(|| open.remove(at))
        };
        if let Some(settled) = settled {
            deliver(settled, &Arc::default());
            self.send_released();
        }
    }
}

/// One booked ask of a store call's work: dropped once its completion has run (or the host ended it), it is answered,
/// and the last one of a parked call ends that call with no reply.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct BookedWork {
    calls: StoreCalls,
    key: String,
    work: String,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for BookedWork {
    fn drop(&mut self) {
        self.calls.answered(&self.key, &self.work);
    }
}

impl RuntimeKernel {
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
    fn parked_read(calls: &StoreCalls, key: &str, entity: &str, id: &str) -> StoreCall {
        let call = calls.call_for(&ask(key, read(entity, id)), &Origin::root(), ProcessId::Program, |_| false);
        calls.book(key, &format!("w-{key}"));
        calls.park(&call);
        call
    }

    #[test]
    fn an_identical_read_in_flight_is_followed_and_answered_by_the_leaders_reply() {
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
        let _first = parked_read(&calls, "s1", "Project", "p1");
        assert!(!calls.call_for(&ask("s2", read("Project", "p2")), &Origin::root(), ProcessId::Program, |_| false).follows());
        assert!(!calls.call_for(&ask("s3", read("Task", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_landed_read_takes_no_more_followers() {
        let calls = StoreCalls::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        calls.land("s1", &DispatchOutcomes::default());
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_write_to_the_entity_stops_a_read_in_flight_from_taking_followers() {
        let calls = StoreCalls::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_a_write_to_another_entity_keeps_the_read_shared() {
        let calls = StoreCalls::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let _write = calls.call_for(&ask("w1", write("Task")), &Origin::root(), ProcessId::Program, |_| false);
        assert_eq!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).key(), "s1");
    }

    #[test]
    fn a_leader_whose_driver_failed_ends_its_followers_with_none() {
        let calls = StoreCalls::default();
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
        };
        vec![("RowsDriver".to_string(), result)]
    }

    fn one_reply(call: &StoreCall) -> bool {
        call.reply().is_some_and(|reply| reply.is_ok_and(|outcomes| outcomes.len() == 1))
    }

    // G-CROSS-922: a deadline tick runs outside the ask's lineage; the reply it emits still answers the ask by key.
    #[test]
    fn a_reply_emitted_outside_the_asks_lineage_reaches_the_ask_by_its_key() {
        let calls = StoreCalls::default();
        let leg = calls.call_for(&ask("s1", read("Person", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.offer(&reply("s1"));
        assert!(one_reply(&leg));
    }

    #[test]
    fn a_reply_outside_the_lineage_reaches_an_unshared_ask_and_its_followers() {
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
        let leg = calls.call_for(&ask("s1", read("Person", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.offer(&reply("s9"));
        assert!(!leg.ready());
    }

    #[test]
    fn edge_a_reply_for_an_ask_already_ended_is_dropped() {
        let calls = StoreCalls::default();
        let ended = calls.own(&ask("w1", read("Person", "p1")), ProcessId::Program);
        calls.park(&ended);
        calls.offer(&reply("w1"));
        assert_eq!(ended.reply().map(|r| r.map(|o| o.len())), Some(Ok(0)));
        assert!(!calls.own(&ask("w2", read("Person", "p2")), ProcessId::Program).ready());
    }

    #[test]
    fn edge_the_first_reply_stands_when_the_lineage_and_the_key_both_offer() {
        let calls = StoreCalls::default();
        let leg = calls.own(&ask("w1", read("Person", "p1")), ProcessId::Program);
        calls.offer(&reply("w1"));
        calls.land("w1", &DispatchOutcomes::default());
        calls.offer(&reply("w1"));
        assert!(one_reply(&leg));
    }

    #[test]
    fn a_write_never_shares() {
        let calls = StoreCalls::default();
        let first = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        calls.book("w1", "w");
        calls.park(&first);
        assert!(!calls.call_for(&ask("w2", write("Project")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_read_whose_leader_is_still_running_its_driver_leads_its_own() {
        let calls = StoreCalls::default();
        let _running = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_call_parked_with_no_booked_work_ends_at_once_with_no_reply() {
        let calls = StoreCalls::default();
        let call = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.park(&call);
        assert_eq!(call.reply().map(|r| r.map(|o| o.len())), Some(Ok(0)));
        assert_eq!(calls.in_flight_count(), 0);
    }

    #[test]
    fn a_parked_call_ends_with_no_reply_once_its_last_booked_work_is_answered() {
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
        let call = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.book("s1", "k1");
        drop(calls.booked("s1", "k1"));
        assert!(!call.ready());
        calls.park(&call);
        assert_eq!(call.reply().map(|r| r.map(|o| o.len())), Some(Ok(0)));
    }

    #[test]
    fn a_driver_registered_again_ends_its_open_calls_naming_each_ask() {
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        calls.end_driven_by(&["Other".to_string()]);
        assert!(!lead.ready());
        assert_eq!((calls.in_flight_count(), calls.booking_count()), (1, 1));
    }

    #[test]
    fn a_table_dropped_with_callers_waiting_ends_them() {
        let calls = StoreCalls::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        drop(calls);
        assert!(lead.reply().is_some_and(|reply| reply.is_err_and(|ended| ended.contains("store driver Rows"))));
    }

    #[test]
    fn every_path_that_ends_a_call_leaves_no_call_and_no_booking() {
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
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
            let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
        let call = parked_read(&calls, "s1", "Project", "p1");
        calls.land("s1", &DispatchOutcomes::default());
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        call.when_ready(counting_wake(&woken));
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Calls on a clock the test moves, starting at `start` ms.
    fn clocked_calls(start: u64) -> (StoreCalls, Arc<std::sync::atomic::AtomicU64>) {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(start));
        let read = Arc::clone(&now);
        let clock: DispatchClock = Arc::new(move || read.load(std::sync::atomic::Ordering::SeqCst) as f64);
        (StoreCalls::clocked(Some(clock)), now)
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
        let calls = StoreCalls::default();
        let lead = parked_read(&calls, "s1", "Project", "p1");
        let asker = Origin::root().also(super::super::process::Work::Program);
        let own = calls.call_for(&ask("s2", read("Project", "p1")), &asker, ProcessId::Program, |_| true);
        assert!(!own.follows());
        assert_eq!(own.key(), "s2");
        {
            let open = calls.open.lock();
            assert_eq!(open.iter().map(|call| (call.key.as_str(), call.callers.len())).collect::<Vec<_>>(), [("s1", 1), ("s2", 1)]);
            assert!(open[0].cell.origin() == Origin::root());
            assert!(open[1].cell.origin() == asker && open[1].shares && !open[1].parked);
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
        let calls = StoreCalls::default();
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
        assert!(!calls.open.lock()[0].reported);
        set(&now, OPEN_CALL_REPORT_MS as u64);
        assert_eq!(calls.oldest_age_ms(), OPEN_CALL_REPORT_MS as usize);
        assert!(calls.open.lock()[0].reported);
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
    fn landed_read(calls: &StoreCalls, key: &str, entity: &str, id: &str, outcomes: &DispatchOutcomes) {
        let _call = calls.call_for(&ask(key, read(entity, id)), &Origin::root(), ProcessId::Program, |_| false);
        calls.land(key, outcomes);
    }

    // EXEC-STORE-8: a landed read is kept for the maxAgeMs its reply carries and answers an identical read.
    #[test]
    fn a_landed_read_answers_an_identical_read_within_its_replys_max_age() {
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
        let _call = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        calls.offer(&found("s1"));
        assert_eq!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).key(), "s1");
    }

    #[test]
    fn control_a_reply_with_no_max_age_is_not_kept() {
        let calls = StoreCalls::default();
        landed_read(&calls, "s1", "Project", "p1", &found_for("s1", None));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn edge_a_reply_whose_max_age_is_zero_or_fractional_is_not_kept() {
        for ms in [0.0, 0.5, 1.5] {
            let calls = StoreCalls::default();
            landed_read(&calls, "s1", "Project", "p1", &found_for("s1", Some(ms)));
            assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows(), "{ms}");
        }
    }

    #[test]
    fn control_a_kept_read_answers_no_different_read() {
        let calls = StoreCalls::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p2")), &Origin::root(), ProcessId::Program, |_| false).follows());
        assert!(!calls.call_for(&StoreAsk { driver: "Other".into(), ..ask("s3", read("Project", "p1")) }, &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn two_equal_asks_find_one_kept_answer_and_a_differing_ask_does_not() {
        let calls = StoreCalls::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        for key in ["s2", "s3"] {
            assert_eq!(calls.call_for(&ask(key, read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).key(), "s1");
        }
        assert_eq!(calls.kept.lock().reads.len(), 1);
        assert!(!calls.call_for(&ask("s4", read("Project", "p2")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_write_to_the_entity_drops_its_kept_reads() {
        let calls = StoreCalls::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_a_write_to_another_entity_keeps_the_kept_read() {
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
        let _lead = calls.call_for(&ask("s1", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false);
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        calls.land("s1", &found("s1"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_failed_read_is_not_kept() {
        let calls = StoreCalls::default();
        landed_read(&calls, "s1", "Project", "p1", &reply("s1"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_an_unshared_ask_is_never_kept() {
        let calls = StoreCalls::default();
        let _own = calls.own(&ask("s1", read("Project", "p1")), ProcessId::Program);
        calls.land("s1", &found("s1"));
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_driver_registered_again_drops_its_kept_reads() {
        let calls = StoreCalls::default();
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        calls.end_driven_by(&["Rows".to_string()]);
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn edge_the_kept_reads_hold_at_most_their_entry_limit_and_drop_the_oldest() {
        let calls = StoreCalls::default();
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
        let calls = StoreCalls::default();
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        calls.land("w1", &DispatchOutcomes::default());
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_read_opened_while_a_write_is_open_is_not_kept() {
        let calls = StoreCalls::default();
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        landed_read(&calls, "s1", "Project", "p1", &found("s1"));
        calls.land("w1", &DispatchOutcomes::default());
        assert!(!calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn a_write_issued_while_a_join_is_judged_leaves_the_new_read_unshared() {
        let calls = StoreCalls::default();
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        let own = calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| {
            let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
            false
        });
        assert!(!own.follows());
        calls.book("s2", "w-s2");
        calls.park(&own);
        calls.land("w1", &DispatchOutcomes::default());
        assert!(!calls.call_for(&ask("s3", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_a_read_opened_after_the_write_landed_is_shared_and_kept() {
        let calls = StoreCalls::default();
        let _write = calls.call_for(&ask("w1", write("Project")), &Origin::root(), ProcessId::Program, |_| false);
        calls.land("w1", &DispatchOutcomes::default());
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        assert!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
        calls.land("s1", &found("s1"));
        assert!(calls.call_for(&ask("s3", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    #[test]
    fn control_an_open_write_of_another_entity_leaves_a_new_read_shared() {
        let calls = StoreCalls::default();
        let _write = calls.call_for(&ask("w1", write("Task")), &Origin::root(), ProcessId::Program, |_| false);
        let _lead = parked_read(&calls, "s1", "Project", "p1");
        assert!(calls.call_for(&ask("s2", read("Project", "p1")), &Origin::root(), ProcessId::Program, |_| false).follows());
    }

    /// The keys whose driver pass was sent, in the order they were sent.
    type Sent = Arc<Mutex<Vec<&'static str>>>;

    /// Calls whose driver writes `entities` one store at a time.
    fn serial_calls(entities: &[&str]) -> StoreCalls {
        let calls = StoreCalls::default();
        for entity in entities {
            calls.declare_serial(entity, true);
        }
        calls
    }

    fn opened(calls: &StoreCalls, key: &str, request: IoRequest) -> StoreCall {
        calls.call_for(&ask(key, request), &Origin::root(), ProcessId::Program, |_| false)
    }

    fn send_from(calls: &StoreCalls, sent: &Sent, key: &'static str, origin: &Origin) {
        let sent = Arc::clone(sent);
        calls.send_in_turn(key, origin, Box::new(move || sent.lock().push(key)));
    }

    fn send(calls: &StoreCalls, sent: &Sent, key: &'static str) {
        send_from(calls, sent, key, &Origin::root());
    }

    fn keys(sent: &Sent) -> Vec<&'static str> {
        sent.lock().clone()
    }

    #[test]
    fn the_later_of_two_writes_to_a_serial_store_is_kept_even_when_it_asks_to_be_sent_first() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "b");
        assert!(keys(&sent).is_empty());
        send(&calls, &sent, "a");
        assert_eq!(keys(&sent), ["a"]);
        calls.land("a", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["a", "b"]);
    }

    #[test]
    fn a_kept_write_is_sent_when_the_write_before_it_fails() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "a");
        send(&calls, &sent, "b");
        assert_eq!(keys(&sent), ["a"]);
        calls.fail_call("a", &Down::Ended("failed".to_string()));
        assert_eq!(keys(&sent), ["a", "b"]);
    }

    #[test]
    fn a_kept_write_is_sent_when_the_write_before_it_parks_with_no_work() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "a");
        send(&calls, &sent, "b");
        assert_eq!(keys(&sent), ["a"]);
        calls.park(&a);
        assert_eq!(keys(&sent), ["a", "b"]);
    }

    #[test]
    fn a_kept_write_is_sent_when_the_last_booked_work_of_the_write_before_it_is_answered() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "a");
        send(&calls, &sent, "b");
        calls.book("a", "w-a");
        calls.park(&a);
        assert_eq!(keys(&sent), ["a"]);
        drop(calls.booked("a", "w-a"));
        assert_eq!(keys(&sent), ["a", "b"]);
    }

    #[test]
    fn three_writes_are_sent_one_after_another_in_the_order_they_opened() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        for key in ["a", "b", "c"] {
            let _call = opened(&calls, key, write("Project"));
        }
        for key in ["c", "b", "a"] {
            send(&calls, &sent, key);
        }
        assert_eq!(keys(&sent), ["a"]);
        calls.land("a", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["a", "b"]);
        calls.land("b", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["a", "b", "c"]);
    }

    #[test]
    fn a_write_made_by_the_work_of_an_open_write_is_sent_ahead_of_a_kept_one() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _w1 = opened(&calls, "w1", write("Project"));
        send(&calls, &sent, "w1");
        let _w2 = opened(&calls, "w2", write("Project"));
        send(&calls, &sent, "w2");
        let inside = Origin::root().also(super::super::process::Work::Frame(Arc::from("w1")));
        let _n = calls.call_for(&ask("n", write("Project")), &inside, ProcessId::Program, |_| false);
        send_from(&calls, &sent, "n", &inside);
        assert_eq!(keys(&sent), ["w1", "n"]);
        calls.land("n", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["w1", "n"]);
        calls.land("w1", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["w1", "n", "w2"]);
    }

    #[test]
    fn control_writes_to_a_store_no_driver_declared_serial_are_all_sent_at_once() {
        let (calls, sent) = (StoreCalls::default(), Sent::default());
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "b");
        send(&calls, &sent, "a");
        assert_eq!(keys(&sent), ["b", "a"]);
    }

    #[test]
    fn control_writes_to_two_different_serial_stores_do_not_wait_on_each_other() {
        let (calls, sent) = (serial_calls(&["Project", "Task"]), Sent::default());
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Task"));
        send(&calls, &sent, "b");
        send(&calls, &sent, "a");
        assert_eq!(keys(&sent), ["b", "a"]);
    }

    #[test]
    fn control_a_read_is_never_kept() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _write = opened(&calls, "w1", write("Project"));
        let _read = opened(&calls, "s1", read("Project", "p1"));
        send(&calls, &sent, "s1");
        assert_eq!(keys(&sent), ["s1"]);
    }

    #[test]
    fn registering_the_program_again_drops_the_kept_sends_and_ends_their_askers() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _a = opened(&calls, "a", write("Project"));
        let b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "a");
        send(&calls, &sent, "b");
        calls.end_all();
        assert_eq!(keys(&sent), ["a"]);
        assert!(b.reply().is_some_and(|reply| reply.is_err()));
        assert_eq!(calls.in_flight_count(), 0);
    }

    #[test]
    fn an_entity_that_stops_declaring_serial_is_no_longer_ordered() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        calls.declare_serial("Project", false);
        assert!(!calls.declares_serial());
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "b");
        send(&calls, &sent, "a");
        assert_eq!(keys(&sent), ["b", "a"]);
    }

    /// Calls whose driver "Rows" answers at most `most` asks at the same time.
    fn bounded_calls(most: usize) -> StoreCalls {
        let calls = StoreCalls::default();
        calls.declare_max_open("Rows", Some(most));
        calls
    }

    #[test]
    fn asks_past_a_drivers_max_open_are_sent_oldest_first_as_places_come_free() {
        let (calls, sent) = (bounded_calls(1), Sent::default());
        for (key, id) in [("a", "p1"), ("b", "p2"), ("c", "p3")] {
            let _call = opened(&calls, key, read("Project", id));
            send(&calls, &sent, key);
        }
        assert_eq!(keys(&sent), ["a"]);
        calls.fail_call("a", &Down::Ended("failed".to_string()));
        assert_eq!(keys(&sent), ["a", "b"]);
        calls.land("b", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["a", "b", "c"]);
    }

    #[test]
    fn what_an_open_call_asks_of_its_own_driver_takes_no_place() {
        let (calls, sent) = (bounded_calls(1), Sent::default());
        let _a = opened(&calls, "a", read("Project", "p1"));
        send(&calls, &sent, "a");
        let _b = opened(&calls, "b", read("Project", "p2"));
        send(&calls, &sent, "b");
        made_by(&calls, &sent, "a", "n", read("Project", "p3"));
        assert_eq!(keys(&sent), ["a", "n"]);
        calls.land("n", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["a", "n"], "the nested ask gave back a place it never took");
        calls.land("a", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["a", "n", "b"]);
    }

    #[test]
    fn a_nested_write_does_not_wait_for_a_write_that_waits_for_its_callers_place() {
        let (calls, sent) = (bounded_calls(1), Sent::default());
        calls.declare_serial("Project", true);
        let _h = opened(&calls, "h", read("Task", "t1"));
        send(&calls, &sent, "h");
        let _w1 = opened(&calls, "w1", write("Project"));
        send(&calls, &sent, "w1");
        made_by(&calls, &sent, "h", "n", write("Project"));
        assert_eq!(keys(&sent), ["h", "n"], "h waits for n, n for w1 and w1 for h's place");
        calls.land("h", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["h", "n"], "w1 writes the store n is still writing");
        calls.land("n", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["h", "n", "w1"]);
    }

    #[test]
    fn a_read_waiting_for_its_driver_answers_an_identical_one_too() {
        let (calls, sent) = (bounded_calls(1), Sent::default());
        let _a = opened(&calls, "a", read("Project", "p1"));
        send(&calls, &sent, "a");
        let _b = opened(&calls, "b", read("Project", "p2"));
        send(&calls, &sent, "b");
        assert!(opened(&calls, "c", read("Project", "p2")).follows());
        assert!(!calls.call_for(&ask("n", read("Project", "p2")), &inside("a"), ProcessId::Program, |_| false).follows(), "a would wait for b, and b waits for a's place");
    }

    #[test]
    fn an_ensure_in_flight_answers_the_next_run_that_asks_the_same_one() {
        let ensure = |key: &str, entity: &str| StoreAsk {
            ensure: Some(crate::resumable::EnsureIndexes { entity_type: entity.into(), indexes: Vec::new(), fields: Vec::new() }),
            ..ask(key, read(entity, ""))
        };
        let calls = StoreCalls::default();
        let _first = calls.own(&ensure("e1", "Project"), ProcessId::Program);
        let second = calls.own(&ensure("e2", "Project"), ProcessId::Program);
        assert!(second.follows());
        assert!(!calls.own(&ensure("e3", "Task"), ProcessId::Program).follows());
        calls.land("e1", &DispatchOutcomes::default());
        assert!(second.ready());
        assert!(!calls.own(&ensure("e4", "Project"), ProcessId::Program).follows());
    }

    /// An origin that is part of the frame of the store ask `key`.
    fn inside(key: &str) -> Origin {
        Origin::root().also(super::super::process::Work::Frame(Arc::from(key)))
    }

    /// A write the work of the open write `of` makes, opened and asked to be sent.
    fn made_by(calls: &StoreCalls, sent: &Sent, of: &str, key: &'static str, request: IoRequest) {
        let origin = inside(of);
        let _call = calls.call_for(&ask(key, request), &origin, ProcessId::Program, |_| false);
        send_from(calls, sent, key, &origin);
    }

    #[test]
    fn a_kept_write_is_sent_when_the_write_before_it_is_answered_by_its_driver() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "a");
        send(&calls, &sent, "b");
        assert_eq!(keys(&sent), ["a"]);
        calls.offer(&reply("a"));
        assert_eq!(keys(&sent), ["a", "b"]);
    }

    // A write is held only by writes of its own driver, so they end together; another driver's kept write stays counted.
    #[test]
    fn a_kept_write_ends_unsent_with_its_driver_and_another_drivers_kept_write_is_still_released() {
        let (calls, sent) = (serial_calls(&["Project", "Task"]), Sent::default());
        let _a = opened(&calls, "a", write("Project"));
        let b = opened(&calls, "b", write("Project"));
        for key in ["c", "d"] {
            let _call = calls.call_for(&StoreAsk { driver: "Other".into(), ..ask(key, write("Task")) }, &Origin::root(), ProcessId::Program, |_| false);
        }
        for key in ["a", "b", "c", "d"] {
            send(&calls, &sent, key);
        }
        assert_eq!(keys(&sent), ["a", "c"]);
        calls.end_driven_by(&["Rows".to_string()]);
        assert!(b.reply().is_some_and(|reply| reply.is_err()));
        assert_eq!(keys(&sent), ["a", "c"]);
        calls.land("c", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["a", "c", "d"]);
    }

    #[test]
    fn registering_again_leaves_no_kept_count_behind() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _a = opened(&calls, "a", write("Project"));
        let _b = opened(&calls, "b", write("Project"));
        send(&calls, &sent, "a");
        send(&calls, &sent, "b");
        calls.end_all();
        assert_eq!(calls.held.load(core::sync::atomic::Ordering::Relaxed), 0);
        let _c = opened(&calls, "c", write("Project"));
        send(&calls, &sent, "c");
        assert_eq!(keys(&sent), ["a", "c"]);
    }

    #[test]
    fn a_kept_write_waits_for_a_write_its_predecessors_work_made_that_is_still_at_its_driver() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _w1 = opened(&calls, "w1", write("Project"));
        send(&calls, &sent, "w1");
        let _w2 = opened(&calls, "w2", write("Project"));
        send(&calls, &sent, "w2");
        made_by(&calls, &sent, "w1", "n", write("Project"));
        assert_eq!(keys(&sent), ["w1", "n"]);
        calls.land("w1", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["w1", "n"]);
        calls.land("n", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["w1", "n", "w2"]);
    }

    #[test]
    fn a_write_to_two_stores_made_by_the_work_of_a_writer_of_one_still_waits_on_the_other() {
        let (calls, sent) = (serial_calls(&["Project", "Task"]), Sent::default());
        let _w0 = opened(&calls, "w0", write("Project"));
        send(&calls, &sent, "w0");
        let _w1 = opened(&calls, "w1", write("Task"));
        send(&calls, &sent, "w1");
        let both = IoRequest::write_rows_in(
            RowWriteBatch {
                ops: ["Project", "Task"].map(|entity| RowWriteOp::Upsert { entity_type: entity.into(), data: Value::Null }).into(),
                on_failure: RowWriteFailureMode::Atomic,
            },
            str::to_string,
        );
        made_by(&calls, &sent, "w1", "n", both);
        assert_eq!(keys(&sent), ["w0", "w1"]);
        calls.land("w0", &DispatchOutcomes::default());
        assert_eq!(keys(&sent), ["w0", "w1", "n"]);
    }

    // Both are exempt from the store their cause holds, so neither waits for the other.
    #[test]
    fn two_writes_made_by_one_open_writes_work_are_both_sent_at_once() {
        let (calls, sent) = (serial_calls(&["Project"]), Sent::default());
        let _w1 = opened(&calls, "w1", write("Project"));
        send(&calls, &sent, "w1");
        made_by(&calls, &sent, "w1", "n1", write("Project"));
        made_by(&calls, &sent, "w1", "n2", write("Project"));
        assert_eq!(keys(&sent), ["w1", "n1", "n2"]);
    }
}
