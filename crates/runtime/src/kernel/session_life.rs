//! A client session's lifetime (EXEC-DIST-9). The kernel frees a session's states and frames once its live streams
//! have all dropped and nothing of its own runs or waits: no request it is serving, no work a host reports pending.
//! Hosts report only I/O facts (a stream opened or dropped, work outstanding); the kernel decides. A session whose
//! stream never opened is freed once it has been quiet for the expiry its host declared (owner 2026-11-28, G-CROSS-590).

use super::request::{Opened, RequestCaller, RequestDoor, RequestFailure};
use super::request_order::{NotKept, SessionOrders, Taken};
use super::*;
use crate::effects::response::{EventResponse, PageSight, RequestPlace};
use orbital_core_base::sync::Mutex;

/// Whether a host still has work in flight for a session: a keyed completion or an open stream of its own. An open
/// `program/live` only watches a program and is not work.
pub trait SessionPending: Send + Sync {
    fn pending(&self, session: &str) -> bool;

    /// Whether any finite ask (a deferred call, a completion being delivered) is in flight, whatever its session;
    /// a stream is not. A guest's opener session is held while this is true of the guest's host (EXEC-DIST-9).
    fn work_in_flight(&self) -> bool {
        false
    }

    /// The host's per-key tables, `(table, entries)`, for `program/inputs { turns }`'s `tables`.
    fn tables(&self) -> Vec<(&'static str, usize)> {
        Vec::new()
    }

    /// The kernel closed calls whose asker ended: the host cancels their work now.
    fn calls_closed(&self) {}

    /// `session` ended: the host drops the work it still holds for it.
    fn session_freed(&self, _session: &str) {}

    /// Close raw socket `sock` for the kernel outside any step (EXEC-HTTP-7); `None` when this host cannot.
    fn close_socket(&self, _sock: i64) -> Option<Result<(), OsError>> {
        None
    }

    /// Close the host's real GPU device `device`, which the kernel names because the session that opened it ended
    /// (EXEC-GPU-1); `None` when this host holds none.
    fn close_gpu_device(&self, _device: i64) -> Option<Result<(), OsError>> {
        None
    }
}

/// What an ended session leaves behind: the traits whose state it held, the only ones a reviving mount's carried copy
/// restores (EXEC-DIST-9).
pub(super) type EndedSession = Box<[Box<str>]>;

#[derive(Default)]
struct Life {
    streams: usize,
    opened: bool,
    dropped: bool,
    /// Its page said it is out of sight, and no stream opened since: a dropped stream is then not a closed tab.
    away: bool,
    /// The client kernel whose page this is: the last numbered mount's. The page before it has no word any more.
    page: Option<String>,
    /// The number of the request in which that page last said what it is: a word made before it says nothing.
    said: Option<u64>,
    active: usize,
    idle_since_ms: i64,
    admitted: bool,
    /// Moved on by every request admitted and every stream opened: a reading of "over and owed nothing" taken with the
    /// lives lock released is acted on only while this still reads the same.
    seq: u64,
    /// The requests its client kernels number (EXEC-CONC-8).
    orders: SessionOrders<NumberedRequest>,
}

/// How long a lifetime may stay idle, in milliseconds.
#[derive(Clone, Copy)]
struct IdleBounds {
    unconnected: Option<i64>,
    ended: Option<i64>,
}

impl Life {
    /// A record made by a numbered request alone: no process of the session has begun.
    fn unbegun_since(now: i64) -> Self {
        Self { idle_since_ms: now, ..Default::default() }
    }

    /// The session's process has begun: a mount set it up or it opened a stream. Without it only numbered requests are kept.
    fn begun(&self) -> bool {
        self.admitted || self.opened || self.dropped
    }

    /// No open stream and no request holds this lifetime.
    fn unheld(&self) -> bool {
        self.streams == 0 && self.active == 0
    }

    /// A numbered request of the session is being opened.
    fn opening(&self) -> bool {
        self.orders.opening()
    }

    /// How long it may stay idle: the host's unconnected expiry, and one whose process never began no longer than an ended
    /// mark is kept.
    fn may_idle(&self, bounds: IdleBounds) -> Option<i64> {
        match self.begun() {
            true => bounds.unconnected,
            false => bounds.unconnected.into_iter().chain(bounds.ended).min(),
        }
    }

    /// Its streams have all dropped and no page is out of sight that would open one again: the tab is gone.
    fn gone(&self) -> bool {
        self.dropped && !self.away
    }

    /// No stream is open, none was yet or its page is out of sight, and no request runs or is being opened: the declared
    /// expiry is counted on it.
    fn unconnected(&self) -> bool {
        (if self.dropped { self.away } else { !self.opened }) && self.active == 0 && !self.opening()
    }

    /// Take the word of its page. One that is back while its streams are down is about to open one: the session waits for it
    /// as for a hidden one.
    fn hears(&mut self, sight: PageSight, place: Option<&RequestPlace>) -> bool {
        if let Some(place) = place {
            if self.page.as_ref().is_some_and(|page| *page != place.by) || self.said.is_some_and(|number| number >= place.number) {
                return false;
            }
            self.page.get_or_insert_with(|| place.by.clone());
            self.said = Some(place.number);
        }
        let away = match sight {
            PageSight::Hidden => true,
            PageSight::Visible => self.away && self.dropped,
            PageSight::Closing => false,
        };
        std::mem::replace(&mut self.away, away) != away
    }

    /// A mount numbered by `by` arrived: another client kernel than the last one's is a new page.
    fn mounted_by(&mut self, by: &str) {
        if self.page.as_deref() != Some(by) {
            self.page = Some(by.to_string());
            self.said = None;
        }
    }

    /// Whether a mount opens a page of its own over streams that dropped, those of the page before it. A hidden page whose
    /// stream closed may mount too: it said so, and no other client kernel mounted since.
    fn is_new_page(&self) -> bool {
        self.dropped && !(self.away && self.said.is_some())
    }

    /// Whether nothing but work it owes keeps it: its tab closed, or its stream dropped on a host that keeps no page.
    fn ends_at_once(&self, bounds: IdleBounds) -> bool {
        self.gone() || (self.dropped && bounds.unconnected.is_none())
    }

    /// It was unconnected for as long as `bounds` allow.
    fn lapsed(&self, bounds: IdleBounds, now: i64) -> bool {
        self.unconnected() && self.may_idle(bounds).is_some_and(|expiry| now.saturating_sub(self.idle_since_ms) >= expiry)
    }

    /// The lifetime is over: no request holds it, and its tab is gone or it is unconnected and has been idle for as long
    /// as `bounds` allow.
    fn over(&self, bounds: IdleBounds, now: i64) -> bool {
        (self.ends_at_once(bounds) && self.active == 0 && !self.opening()) || self.lapsed(bounds, now)
    }

    /// The numbered requests an end leaves unopened.
    fn end_orders(&mut self) -> Vec<NumberedRequest> {
        self.orders.end(super::owners::MAILBOX_BOUND)
    }
}

/// What a numbered request hears when its turn to open comes, in a turn of its session's process, with the hold that
/// keeps its client's next request from opening; or why it is not opened.
type Opening<'t, 'k> = Result<(&'t crate::kernel::Turn<'k>, NextRequest), RequestFailure>;

/// A numbered request until it is opened: it is always told something, its drop included.
pub(crate) struct NumberedRequest {
    mounts: bool,
    open: Option<Box<dyn for<'t, 'k> FnOnce(Opening<'t, 'k>) + Send>>,
}

impl NumberedRequest {
    pub(crate) fn new(mounts: bool, open: impl for<'t, 'k> FnOnce(Opening<'t, 'k>) + Send + 'static) -> Self {
        Self { mounts, open: Some(Box::new(open)) }
    }

    fn open(mut self, turn: &crate::kernel::Turn<'_>, next: NextRequest) {
        if let Some(open) = self.open.take() {
            open(Ok((turn, next)));
        }
    }

    fn refuse(mut self, why: RequestFailure) {
        if let Some(open) = self.open.take() {
            open(Err(why));
        }
    }
}

impl Drop for NumberedRequest {
    fn drop(&mut self) {
        if let Some(open) = self.open.take() {
            open(Err(RequestFailure::never_opened()));
        }
    }
}

/// Held while a client kernel's numbered request is being opened; its next one opens when this drops.
pub(crate) struct NextRequest {
    kernel: std::sync::Weak<RuntimeKernel>,
    session: Arc<str>,
    by: Arc<str>,
}

impl Drop for NextRequest {
    fn drop(&mut self) {
        if let Some(kernel) = self.kernel.upgrade() {
            kernel.open_next(&self.session, &self.by);
        }
    }
}

/// What a session's end needs to delete the entity rows of the keyed rows only it held.
pub(super) struct RowEntities {
    handler: Arc<super::source_handler::EntitySourceHandler>,
    listeners: super::program_snapshot::TableView<crate::listener::ListenerTable>,
    definitions: super::program_snapshot::TableView<HashMap<String, Arc<TraitDefinition>>>,
    entities: super::program_snapshot::TableView<HashMap<String, Arc<orbital_core_base::schema::types::EntityDefinition>>>,
}

/// Heard once a session's end, run by another caller, has finished.
pub(super) type EndWaiter = Box<dyn FnOnce() + Send>;

/// Every client session's lifetime, and what freeing one drops.
pub(super) struct SessionLives {
    lives: Mutex<HashMap<String, Life>>,
    /// Whether the last wake computed skipped a session past its expiry whose own work still ran.
    busy_expired: std::sync::atomic::AtomicBool,
    unconnected_expiry_ms: RwLock<Option<i64>>,
    /// The opener of this guest follows it (`program/live { kind: "guest" }`): what any of its sessions is sent leaves on
    /// that one stream, so none of them is unconnected.
    followed: std::sync::atomic::AtomicBool,
    /// No lifetime whose process never began is idle from earlier than this; `i64::MAX` with none. A host that declares no
    /// unconnected expiry is woken by it alone, so no wake walks every lifetime.
    unbegun_from: std::sync::atomic::AtomicI64,
    /// `unbegun_from` moved earlier and the clock has not been told.
    unbegun_sooner: std::sync::atomic::AtomicBool,
    pending: super::handle_slot::HandleSlot<dyn SessionPending>,
    guests: Arc<guests::GuestTable>,
    mounts: Arc<RwLock<mount_ledger::MountLedger>>,
    tables: dispatch_scope::InstanceTables,
    rows: std::sync::OnceLock<RowEntities>,
    ended: Arc<RwLock<HashMap<String, EndedSession>>>,
    /// When each ended session was marked, in milliseconds; a mark older than the host's declared expiry is pruned.
    ended_at: Mutex<HashMap<String, i64>>,
    ended_expiry_ms: RwLock<Option<i64>>,
    /// The scratch sessions whose guard dropped, and when: the kind is recorded at the drop, never read from the id.
    /// Kept as long as an ended mark.
    dropped_scratch: Mutex<HashMap<String, i64>>,
    /// The scratch sessions whose guard dropped while work they started had not settled: freed as a quiet session is.
    held_scratch: Mutex<std::collections::HashSet<String>>,
    /// Rows an ended session left waiting on a keyed ask, until the mount that revives it reads them.
    left_waiting: Mutex<HashMap<(String, String), String>>,
    /// The program's kernel once a host serves its owners: a session's scheduler is found through it.
    program: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    /// Sessions whose end was asked for and has not finished; `Some`, holding who waits for it, once its end steps run.
    ending: Mutex<HashMap<String, Option<Vec<EndWaiter>>>>,
    /// Who each keyed ask of a parked dispatch was made as, from its park to its resume (EXEC-FIELD-3).
    pub(super) ask_identities: super::identity_session::AskIdentities,
    /// The deferred asks a dropped parked dispatch ended, whose late answers are refused.
    pub(super) ask_calls: super::identity_session::AskCalls,
}

impl RowEntities {
    /// Delete the entity row of the keyed `(trait, row)` when no instance of a trait linked to its entity holds it now.
    fn delete_unheld(&self, records: &dispatch_scope::ProcessRecords, (trait_name, row): &(String, String)) {
        if row == RUNTIME_SINGLETON || !self.listeners.read().is_keyed(trait_name) {
            return;
        }
        let definitions = self.definitions.read();
        let entity_type = definitions.get(trait_name).and_then(|def| def.linked_entity.clone()).unwrap_or_else(|| trait_name.clone());
        if records.row_held_by_another_instance(row, None, |other| dispatch_scope::linked_to(definitions.get(other), other, &entity_type)) {
            return;
        }
        // Only a `[runtime]` row lives and dies with its session; a persistent row goes by a `.lolo` line alone.
        if self.entities.read().get(&entity_type).is_none_or(|def| def.persistence != Some(orbital_core_base::schema::Persistence::Runtime)) {
            return;
        }
        if let Err(error) = self.handler.source.delete(&entity_type, row) {
            tracing::warn!(trait_name, row, error, "kernel: a keyed row's entity row could not be deleted when its last session ended");
        }
    }
}

/// How long an ended session's mark is kept when no host declares another bound (EXEC-DIST-9, G-ORBITAL-CORE-081): seven days, the longest a client may be away and still revive its session.
pub const DEFAULT_ENDED_SESSION_EXPIRY_MS: i64 = 7 * 24 * 60 * 60 * 1000;

impl SessionLives {
    pub(super) fn new(
        guests: Arc<guests::GuestTable>,
        mounts: Arc<RwLock<mount_ledger::MountLedger>>,
        tables: dispatch_scope::InstanceTables,
        ended: Arc<RwLock<HashMap<String, EndedSession>>>,
        program: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    ) -> Self {
        Self { lives: Mutex::new(HashMap::new()), busy_expired: std::sync::atomic::AtomicBool::new(false), unconnected_expiry_ms: RwLock::new(None), followed: std::sync::atomic::AtomicBool::new(false), unbegun_from: std::sync::atomic::AtomicI64::new(i64::MAX), unbegun_sooner: std::sync::atomic::AtomicBool::new(false), pending: Default::default(), guests, mounts, tables, rows: std::sync::OnceLock::new(), ended, ended_at: Mutex::new(HashMap::new()), ended_expiry_ms: RwLock::new(Some(DEFAULT_ENDED_SESSION_EXPIRY_MS)), dropped_scratch: Mutex::new(HashMap::new()), held_scratch: Mutex::new(Default::default()), left_waiting: Mutex::new(HashMap::new()), program, ending: Mutex::new(HashMap::new()), ask_identities: Arc::default(), ask_calls: Arc::default() }
    }

    /// The program kernel these lives serve, while it is alive.
    fn kernel(&self) -> Option<Arc<RuntimeKernel>> {
        self.program.read().as_ref().and_then(std::sync::Weak::upgrade)
    }

    /// One drop step of a session's end: a panic in it is contained, so the steps after it still run, and reported as a
    /// contained dispatch's crash is (EXEC-DIST-9).
    fn contain_end_step<R>(&self, subject: &str, step: &str, work: impl FnOnce() -> R) -> Option<R> {
        match super::owners::contained(work) {
            Ok(done) => Some(done),
            Err(cause) => {
                let cause = format!("the {step} step of the end of {subject} panicked: {cause}");
                match self.kernel() {
                    Some(kernel) => {
                        let _ = kernel.dispatch_crashed(&cause, None);
                    }
                    None => tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, cause = %cause, "kernel: a step of a session's end panicked"),
                }
                None
            }
        }
    }

    /// End every guest the process `owner` opened: the guest table names each guest's owner, so no record is touched.
    pub(super) fn close_guests_of(&self, owner: dispatch_scope::ProcessRef<'_>) {
        if self.guests.is_empty() {
            return;
        }
        let mut owned: Vec<String> = self.guests.read().iter().filter(|(_, guest)| guest.owner.borrowed() == owner).map(|(name, _)| name.clone()).collect();
        // Opening order: a handle is `guest-<n>`, counted up.
        owned.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        for name in owned {
            let closed = self.guests.write().remove(&name);
            if let Some(guest) = closed {
                #[cfg(feature = "wire-drivers")]
                let host = self.kernel().and_then(|kernel| kernel.tls.host_handle());
                #[cfg(not(feature = "wire-drivers"))]
                let host = None;
                self.contain_end_step(&name, "guest", || super::guests::end_guest_process(&name, &guest, host));
            }
        }
    }

    /// Whether `session`'s end was asked for and has not finished running.
    pub(super) fn end_asked(&self, session: &str) -> bool {
        self.ending.lock().contains_key(session)
    }

    /// The sessions whose end was asked for and has not run yet.
    pub(super) fn ending_count(&self) -> usize {
        self.ending.lock().len()
    }

    /// The keyed asks of parked dispatches holding the identity they were made as.
    pub(super) fn ask_identity_count(&self) -> usize {
        self.ask_identities.read().len()
    }

    /// Ask for `session`'s end (EXEC-DIST-9): once a host serves owners it is a message to the session's scheduler, run
    /// in that owner's turn, and the caller returns at once (`true`); else it ends here (`false`).
    fn request_end(&self, session: &str) -> bool {
        self.ending.lock().entry(session.to_string()).or_insert(None);
        let program = self.kernel();
        if program.is_some_and(|program| program.send_end_session(session)) {
            return true;
        }
        self.end_asked_for(session, None);
        false
    }

    /// End `session` if its end is still asked for and no caller runs it: claimed under the lives lock, so a request is
    /// admitted before or after it, then run with no lock held while the asked-for mark keeps refusing requests. Its
    /// lifetime goes with it unless an open stream or a request of it must still find it; the last of those drops it.
    /// `then` runs once the end has finished, whoever runs it, at once when none is asked for.
    fn end_asked_for(&self, session: &str, then: Option<EndWaiter>) {
        let ended = {
            let _lives = self.lives.lock();
            let mut ending = self.ending.lock();
            match ending.get_mut(session) {
                Some(run @ None) => {
                    *run = Some(Vec::new());
                    false
                }
                Some(Some(waiters)) => return waiters.extend(then),
                None => true,
            }
        };
        if ended {
            if let Some(then) = then {
                then();
            }
            return;
        }
        self.free(session);
        let waiters = {
            let mut lives = self.lives.lock();
            let waiters = self.ending.lock().remove(session).flatten();
            // A mount that revived the session since this end marked it keeps its lifetime and its mailbox.
            let over = self.ended.read().contains_key(session) || self.scratch_dropped(session);
            if over && lives.get(session).is_some_and(Life::unheld) {
                self.retire(&mut lives, session);
                if let Some(kernel) = self.kernel() {
                    kernel.session_mailbox_ends(session);
                }
            }
            waiters
        };
        for waiter in waiters.into_iter().flatten().chain(then) {
            self.contain_end_step(session, "waiter", waiter);
        }
        self.expiry_moved();
    }

    /// Take `session`'s lifetime away. What its client kernels were counted to stays until the session's expiry, so a late
    /// copy of a request that ran never runs in the session a mount begins anew; and so does what arrived since the end
    /// answered what waited ([`Self::end`]): it may be that mount.
    fn retire(&self, lives: &mut HashMap<String, Life>, session: &str) {
        let Some(life) = lives.remove(session) else { return };
        if !life.orders.is_empty() {
            lives.insert(session.to_string(), Life { orders: life.orders, ..self.unbegun_life() });
        }
    }

    /// A lifetime no process has begun, idle from now. Made under the lives lock.
    fn unbegun_life(&self) -> Life {
        let now = orbital_core_base::time_util::now_millis();
        self.note_unbegun(now);
        Life::unbegun_since(now)
    }

    /// A lifetime no process has begun is idle from `since`. Under the lives lock.
    fn note_unbegun(&self, since: i64) {
        if self.unbegun_from.fetch_min(since, std::sync::atomic::Ordering::AcqRel) > since {
            self.unbegun_sooner.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Read again how long the lifetimes no process has begun are idle, as `lives` has them.
    fn renote_unbegun(&self, lives: &HashMap<String, Life>) {
        let from = lives.values().filter(|life| !life.begun() && !life.opening()).map(|life| life.idle_since_ms).min();
        self.unbegun_from.store(from.unwrap_or(i64::MAX), std::sync::atomic::Ordering::Release);
    }

    /// When the lifetimes no process has begun are looked at next, on a host that declares no unconnected expiry.
    fn unbegun_until(&self) -> Option<i64> {
        let from = self.unbegun_from.load(std::sync::atomic::Ordering::Acquire);
        let ended = *self.ended_expiry_ms.read();
        ended.filter(|_| from != i64::MAX).map(|ended| from.saturating_add(ended))
    }

    fn idle_bounds(&self) -> IdleBounds {
        let followed = self.followed.load(std::sync::atomic::Ordering::Acquire);
        IdleBounds { unconnected: self.unconnected_expiry_ms.read().filter(|_| !followed), ended: *self.ended_expiry_ms.read() }
    }

    /// Answer each request a session's end left unopened. Called off every lock.
    fn refuse_unopened(&self, session: &str, unopened: Vec<NumberedRequest>) {
        for request in unopened {
            self.contain_end_step(session, "unopened request", || request.refuse(SessionEnded::ended(session).into()));
        }
    }

    /// End `session` on this thread, its lifetime with it; while another caller is running its end, leave it to that
    /// caller. `then` runs once the end has finished, whoever runs it.
    pub(super) fn end_here(&self, session: &str, then: Option<EndWaiter>) {
        self.ending.lock().entry(session.to_string()).or_insert(None);
        self.end_asked_for(session, then);
    }

    /// Free `session` and mark it ended: a request but a mount to it is refused until a mount revives it. A session
    /// freed again keeps every trait it held in its mark.
    pub(super) fn free(&self, session: &str) {
        let held = self.held_scratch.lock().remove(session);
        if held {
            return self.retire_scratch(session);
        }
        self.end(session, true);
    }

    /// The guard of the scratch session `session` dropped: it ends now, or, while work it started has not settled,
    /// once it is quiet (EXEC-DIST-9).
    pub(super) fn end_scratch(&self, session: &str) {
        if !self.working(false)(session) {
            return self.retire_scratch(session);
        }
        self.held_scratch.lock().insert(session.to_string());
        {
            let mut lives = self.lives.lock();
            lives.entry(session.to_string()).or_default().dropped = true;
            if let Some(kernel) = self.kernel() {
                kernel.session_wants_end(session, true);
            }
        }
        // The work may have settled between the check and the mark: whoever let the last hold go before the mark did
        // not look, so this does.
        self.may_be_quiet(session);
    }

    /// Recorded first, so a message checked from here on is dropped, then ended with no ended mark (a scratch id is
    /// never reused, so no mount revives it).
    fn retire_scratch(&self, session: &str) {
        self.dropped_scratch.lock().insert(session.to_string(), orbital_core_base::time_util::now_millis());
        self.end(session, false);
    }

    /// Whether `session` is a scratch session whose guard dropped.
    pub(super) fn scratch_dropped(&self, session: &str) -> bool {
        self.dropped_scratch.lock().contains_key(session)
    }

    /// `session` is opened again: the end that was over is not its next one's.
    pub(super) fn forget_end(&self, session: &str) {
        self.ended_at.lock().remove(session);
    }

    /// Whether `session` has ended and its end has taken what its record held.
    pub(super) fn end_is_over(&self, session: &str) -> bool {
        self.ended_at.lock().contains_key(session)
    }

    /// End `session`, every path alike (EXEC-DIST-9): the guests it opened, its view record, its instances, frames and
    /// timers, its mount ledger entry, the entity row of each keyed row no other session holds (EXEC-STEP-1b), and
    /// the host's work for it. `mark`: leave the ended mark a later request is refused by; a scratch id is never
    /// reused, so it needs none.
    pub(super) fn end(&self, session: &str, mark: bool) {
        let key = match SessionKey::viewer(session) {
            Ok(key) => key,
            Err(reserved) => {
                tracing::error!(session = %reserved.0, "kernel: a reserved session id was asked to end; the program session is never ended");
                return;
            }
        };
        let already_ended = self.ended.read().contains_key(session);
        // Ended first, so a message checked from here on is dropped rather than stepped into what goes next.
        if mark {
            self.ended.write().entry(session.to_string()).or_default();
        }
        if mark && !already_ended {
            self.contain_end_step(session, "freed listeners", || {
                if let Some(kernel) = self.kernel() {
                    kernel.notify_session_freed(session);
                }
            });
        }
        self.contain_end_step(session, "guests", || {
            self.close_guests_of(dispatch_scope::ProcessRef::of(&key));
        });
        self.contain_end_step(session, "parked host asks", || {
            if let Some(kernel) = self.kernel() {
                kernel.abandon_host_parks_of(session);
            }
        });
        self.contain_end_step(session, "monitors", || {
            if let Some(kernel) = self.kernel() {
                kernel.notify_proc_down(&super::process::ProcessId::viewer(session), "ended", None);
            }
        });
        let unopened = {
            // Under the lock a request is admitted under: a mount that revived the session since this end marked it took
            // the mark away and began the mailbox anew, which this end then leaves.
            let mut lives = self.lives.lock();
            let revived = mark && !self.ended.read().contains_key(session);
            if revived {
                Vec::new()
            } else {
                if let Some(kernel) = self.kernel() {
                    kernel.session_mailbox_ends(session);
                }
                lives.get_mut(session).map(Life::end_orders).unwrap_or_default()
            }
        };
        self.refuse_unopened(session, unopened);
        let now = self.kernel().map_or_else(orbital_core_base::time_util::now_millis_f64, |kernel| kernel.clock_now());
        let dropped = dispatch_scope::drop_session_instances(&self.tables, &key, now, |step, work| {
            self.contain_end_step(session, step, work);
        });
        self.contain_end_step(session, "live order", || self.tables.records.drop_live_order(session));
        self.contain_end_step(session, "run names", || {
            if let Some(kernel) = self.kernel() {
                kernel.release_runs(&key);
            }
        });
        self.contain_end_step(session, "mounts", || self.mounts.write().release(&key));
        self.contain_end_step(session, "arenas", || {
            if let Some(kernel) = self.kernel() {
                kernel.end_session_mem(session);
            }
        });
        let mut closed_devices = Vec::new();
        self.contain_end_step(session, "gpu devices", || {
            if let Some(kernel) = self.kernel() {
                closed_devices = kernel.end_session_gpu(session);
            }
        });
        if let Some(rows) = self.rows.get() {
            for row in &dropped.rows {
                self.contain_end_step(session, "entity rows", || rows.delete_unheld(&self.tables.records, row));
            }
        }
        if mark {
            self.contain_end_step(session, "ended mark", || {
                self.left_waiting.lock().extend(dropped.waiting.into_iter().map(|row| (row, session.to_string())));
                let mut held = dropped.held;
                // Stamps before marks, the order `prune_ended` takes them.
                let mut ended_at = self.ended_at.lock();
                let mut ended = self.ended.write();
                if let Some(before) = ended.get(session) {
                    held.extend(before.iter().map(|name| name.to_string()));
                }
                ended.insert(session.to_string(), held.into_iter().map(String::into_boxed_str).collect());
                ended_at.insert(session.to_string(), orbital_core_base::time_util::now_millis());
            });
        }
        self.contain_end_step(session, "dropped asks", || self.ask_calls.release_session(session));
        let pending = self.pending.get();
        if let Some(pending) = pending {
            for device in closed_devices {
                self.contain_end_step(session, "host gpu devices", || {
                    if let Some(Err(error)) = pending.close_gpu_device(device) {
                        tracing::warn!(session, device, error = %error.message, "the host could not close a gpu device the kernel ended");
                    }
                });
            }
            self.contain_end_step(session, "host work", || pending.session_freed(session));
        }
    }

    pub(super) fn life_count(&self) -> usize {
        self.lives.lock().len()
    }

    pub(super) fn left_waiting_count(&self) -> usize {
        self.left_waiting.lock().len()
    }

    pub(super) fn pending_tables(&self) -> Vec<(&'static str, usize)> {
        let pending = self.pending.get();
        pending.map(|pending| pending.tables()).unwrap_or_default()
    }

    /// Whether an ended session left `row` waiting on a keyed ask; read once, by the mount that revives it.
    pub(super) fn take_left_waiting(&self, row: &(String, String)) -> bool {
        self.left_waiting.lock().remove(row).is_some()
    }

    /// Whether only what `session` already holds still keeps it: its tab is gone, its host keeps no page, or its expiry
    /// passed. It is owed nothing new.
    pub(super) fn waits_to_end(&self, session: &str) -> bool {
        let bounds = self.idle_bounds();
        let now = orbital_core_base::time_util::now_millis();
        self.lives.lock().get(session).is_some_and(|life| life.ends_at_once(bounds) || life.lapsed(bounds, now))
    }

    /// `session`'s page says what it is (EXEC-DIST-9). It sets no session up and revives none.
    fn page_says(&self, session: &str, sight: PageSight, place: Option<&RequestPlace>) {
        let bounds = self.idle_bounds();
        {
            let mut lives = self.lives.lock();
            let Some(life) = lives.get_mut(session) else { return };
            if !life.hears(sight, place) {
                return;
            }
            life.seq += 1;
            self.mirror_end(session, life, bounds);
        }
        self.may_be_quiet(session);
        self.expiry_moved();
    }

    /// Whether the last hold on `session`'s work ends it, beside the fact it mirrors and under the same lock: whoever lets
    /// that hold go reads it.
    fn mirror_end(&self, session: &str, life: &Life, bounds: IdleBounds) {
        if let Some(kernel) = self.kernel() {
            kernel.session_wants_end(session, life.ends_at_once(bounds));
        }
    }

    /// Work `session` was owed ended, or its own process came to rest: a session whose lifetime is over and that is
    /// owed nothing else ends now, with no timer.
    pub(super) fn owed_work_ended(&self, session: &str) {
        self.may_be_quiet(session);
    }

    /// The record of the ask `host_key` went: its session may be owed nothing now.
    pub(super) fn ask_ended(&self, host_key: &str) {
        if let Some(Some(session)) = super::resumable::call_key_session(host_key) {
            self.owed_work_ended(session);
        }
    }

    /// Something that may have held `session` ended. A session with a process is told so by message and decides in its
    /// own turn (EXEC-DIST-9); with no mailbox or no host running one, the caller looks here. Called off every mailbox lock.
    fn may_be_quiet(&self, session: &str) {
        let bounds = self.idle_bounds();
        let now = orbital_core_base::time_util::now_millis();
        let begun = self.lives.lock().get(session).filter(|life| life.over(bounds, now)).map(Life::begun);
        let Some(begun) = begun else { return };
        if begun && self.kernel().is_some_and(|kernel| kernel.send_quiet_check(session)) {
            return;
        }
        self.free_quiet_one(session, false);
    }

    /// Ask for `session`'s end if its lifetime is over and nothing is owed to it (EXEC-DIST-9, EXEC-CONC-11). Read under
    /// the lives lock, asked for its owed work with that lock released (a mailbox's lock is never taken under it), then
    /// marked ending under the lives lock only if no request was admitted and no stream opened in between: such a
    /// request keeps the session, and its own end looks again. `own_turn`: the session's quiet check is the message
    /// running, so it is not counted as the session's work. Called off every mailbox lock.
    fn free_quiet_one(&self, session: &str, own_turn: bool) {
        let bounds = self.idle_bounds();
        let now = orbital_core_base::time_util::now_millis();
        let read = self.lives.lock().get(session).filter(|life| life.over(bounds, now)).map(|life| (life.seq, life.begun()));
        let Some((seq, begun)) = read else { return };
        if begun && self.working(own_turn)(session) {
            return;
        }
        let (begun, unopened) = {
            let mut lives = self.lives.lock();
            let Some(life) = lives.get_mut(session).filter(|life| life.seq == seq && life.over(bounds, now)) else {
                return;
            };
            let begun = life.begun();
            let unopened = if begun {
                // Its end answers what waits.
                self.retire(&mut lives, session);
                Vec::new()
            } else {
                // No process of the session has begun: nothing of it is left to end.
                let unopened = life.end_orders();
                lives.remove(session);
                unopened
            };
            if begun {
                self.ending.lock().entry(session.to_string()).or_insert(None);
            }
            (begun, unopened)
        };
        self.refuse_unopened(session, unopened);
        if !begun {
            return;
        }
        // A dropped scratch session is nobody's to address: its end is the kernel's own step and is taken here, as it
        // is where its guard drops with nothing owed ([`Self::end_scratch`]), on every host alike.
        if self.held_scratch.lock().contains(session) {
            return self.end_asked_for(session, None);
        }
        self.request_end(session);
    }

    /// A session gone quiet, or one that only keeps numbered requests, moves the clock's next wake to its expiry.
    fn expiry_moved(&self) {
        let sooner = self.unbegun_sooner.swap(false, std::sync::atomic::Ordering::AcqRel);
        if sooner || self.unconnected_expiry_ms.read().is_some() {
            if let Some(kernel) = self.kernel() {
                kernel.wake_moved();
            }
        }
    }

    /// Whether work of a session's own has not settled: what its host reports pending, a guest it opened that works,
    /// or mail for one of its owners.
    fn working(&self, own_turn: bool) -> impl Fn(&str) -> bool + '_ {
        let pending = self.pending.get();
        let kernel = self.kernel();
        move |session: &str| {
            // The mailbox is read first: a quiet check marks its mailbox to be looked at again when its own work is found.
            kernel.as_ref().is_some_and(|kernel| match own_turn {
                true => kernel.session_owes_beside_check(session),
                false => kernel.session_owes(session),
            }) || self.tables.records.holds_ask_of(session)
                || pending.as_ref().is_some_and(|p| p.pending(session))
                || !self.guests.is_empty() && self.guests.read().values().any(|guest| guest.opener_session.as_deref() == Some(session) && guest.kernel.work_in_flight())
        }
    }

    /// The instant of the earliest session expiry that names a wake: [`Self::next_expiry_in_ms`]'s own input.
    pub(super) fn earliest_expiry_at_ms(&self) -> Option<i64> {
        self.named_expiries().1.into_iter().map(|(_, at)| at).min()
    }

    /// How many milliseconds until the first stream-less session's declared expiry passes; `None` with no expiry declared
    /// or no such session. The kernel's clock wakes then to free it (EXEC-DIST-9).
    /// A session past its expiry whose own work still runs names no wake: it is freed when that work ends
    /// ([`Self::expired_unfreed`]), or the clock would re-arm at 0 ms until then (G-ORBITAL-CORE-366).
    pub(super) fn next_expiry_in_ms(&self) -> Option<u64> {
        self.expiry_waits().into_iter().map(|(_, left)| left).min()
    }

    /// Each stream-less session that names a wake, with how many milliseconds until its expiry passes (0: past it, and
    /// freed on the clock's next pass).
    pub(super) fn expiry_waits(&self) -> Vec<(String, u64)> {
        let (now, named) = self.named_expiries();
        named.into_iter().map(|(session, at)| (session, u64::try_from(at.saturating_sub(now)).unwrap_or(0))).collect()
    }

    /// The wall instant read, and each stream-less session that names a wake with the instant its expiry passes.
    fn named_expiries(&self) -> (i64, Vec<(String, i64)>) {
        let now = orbital_core_base::time_util::now_millis();
        let bounds = self.idle_bounds();
        if bounds.unconnected.is_none() {
            return (now, self.unbegun_until().map(|at| ("that no mount set up".to_string(), at)).into_iter().collect());
        }
        let unconnected: Vec<(String, bool, i64)> = self
            .lives
            .lock()
            .iter()
            .filter(|(_, life)| life.unconnected())
            .filter_map(|(session, life)| Some((session.clone(), life.begun(), life.idle_since_ms.saturating_add(life.may_idle(bounds)?))))
            .collect();
        // A session past its expiry is asked for its owed work with the lives lock released.
        let working = self.working(false);
        let mut busy = false;
        let waits = unconnected
            .into_iter()
            .filter(|(session, begun, at)| {
                let names = *at > now || !begun || !working(session);
                busy |= !names;
                names
            })
            .map(|(session, _, at)| (session, at))
            .collect();
        self.busy_expired.store(busy, std::sync::atomic::Ordering::Release);
        (now, waits)
    }

    /// Whether `session` is past its expiry with no stream and no request yet not freed, its own work still running: when
    /// a message of it ends the clock looks again.
    pub(super) fn expired_unfreed(&self, session: &str) -> bool {
        if !self.busy_expired.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let Some(expiry) = self.idle_bounds().unconnected else { return false };
        let now = orbital_core_base::time_util::now_millis();
        self.lives.lock().get(session).is_some_and(|life| life.unconnected() && now.saturating_sub(life.idle_since_ms) >= expiry)
    }

    /// Drop the ended mark of every session ended longer ago than the expiry the host declared: no client can still present
    /// it, so a request naming it is refused as one this kernel never set up. Under the lives lock, so a mount revives a
    /// mark before it is pruned or finds it gone, never between (K4).
    fn prune_ended(&self) {
        let Some(expiry) = *self.ended_expiry_ms.read() else {
            return;
        };
        let now = orbital_core_base::time_util::now_millis();
        self.dropped_scratch.lock().retain(|_, at| now.saturating_sub(*at) < expiry);
        let _lives = self.lives.lock();
        let mut stamps = self.ended_at.lock();
        let expired: Vec<String> = stamps.iter().filter(|(_, at)| now.saturating_sub(**at) >= expiry).map(|(session, _)| session.clone()).collect();
        if expired.is_empty() {
            return;
        }
        let mut ended = self.ended.write();
        let mut waiting = self.left_waiting.lock();
        for session in expired {
            stamps.remove(&session);
            ended.remove(&session);
            waiting.retain(|_, left_by| *left_by != session);
        }
    }

    /// How many ended marks carry a stamp the expiry reads.
    #[cfg(test)]
    pub(super) fn ended_stamp_count(&self) -> usize {
        self.ended_at.lock().len()
    }

    /// Ask for the end of every quiet session (EXEC-DIST-9, EXEC-CONC-11), each by [`Self::free_quiet_one`]: a request
    /// is admitted either before (it keeps the session) or after (it is refused), never between. Each end is a message
    /// to its session's scheduler; the thread that noticed the quiet waits on nothing. The one walk of every lifetime:
    /// a host's pass and the clock's, never a message's or a request's end.
    fn free_quiet(&self) {
        self.prune_ended();
        let bounds = self.idle_bounds();
        let now = orbital_core_base::time_util::now_millis();
        let lapsed: Vec<String> = {
            let lives = self.lives.lock();
            self.renote_unbegun(&lives);
            lives.iter().filter(|(_, life)| life.over(bounds, now)).map(|(session, _)| session.clone()).collect()
        };
        if lapsed.is_empty() {
            return;
        }
        for session in lapsed {
            self.may_be_quiet(&session);
        }
        self.renote_unbegun(&self.lives.lock());
    }

    /// Admit one request into `client`'s session, atomically with freeing: a mount sets the session up, and revives an
    /// ended one, answering the traits whose state it held when it ended. Any other request is `Err` for an ended
    /// session and for one this kernel never set up (G-CROSS-706), and makes nothing for it.
    fn admit(&self, client: &str, mounting: bool, wire: bool) -> Result<std::collections::BTreeSet<String>, SessionEnded> {
        // A scratch session is the kernel's own: only its own requests (a completion of its asks) enter it again.
        let own = SessionKey::viewer(client).is_ok_and(|key| self.tables.records.is_scratch(&key));
        if own && (wire || mounting) {
            return Err(SessionEnded { session: client.to_string(), never_mounted: true, reserved: false });
        }
        let bounds = self.idle_bounds();
        let mut lives = self.lives.lock();
        if self.scratch_dropped(client) || (!mounting && self.end_asked(client)) {
            return Err(SessionEnded::ended(client));
        }
        let revived = self.ended.read().contains_key(client);
        let restored = if revived {
            if !mounting {
                return Err(SessionEnded::ended(client));
            }
            let ended = self.ended.write().remove(client).unwrap_or_default();
            self.ended_at.lock().remove(client);
            ended.iter().map(|name| name.to_string()).collect()
        } else {
            if !mounting && !own && !lives.get(client).is_some_and(|life| life.admitted) {
                return Err(SessionEnded { session: client.to_string(), never_mounted: true, reserved: false });
            }
            Default::default()
        };
        let life = lives.entry(client.to_string()).or_default();
        // The session's process begins here: at its first request, and again when a mount revives it after an end.
        let set_up = revived || !life.admitted;
        if set_up {
            life.orders.revive();
        }
        life.admitted = true;
        life.active += 1;
        life.seq += 1;
        // The streams that dropped were those of the page before: the page this mount opens has still to open its own, and
        // has not said it is out of sight.
        let new_page = mounting && life.is_new_page();
        if new_page {
            life.dropped = false;
            life.opened = false;
            life.away = false;
        }
        // Under the lock its end reads, so an end running beside this request cannot take the mailbox this one begins.
        if set_up {
            if let Some(kernel) = self.kernel() {
                kernel.session_mailbox_begins(client, life.ends_at_once(bounds));
            }
        } else if new_page {
            self.mirror_end(client, life, bounds);
        }
        drop(lives);
        Ok(restored)
    }
}

/// One open live stream of a session; dropping it is the stream's end.
pub struct SessionStream {
    lives: Arc<SessionLives>,
    session: String,
}

impl Drop for SessionStream {
    fn drop(&mut self) {
        let bounds = self.lives.idle_bounds();
        {
            let mut lives = self.lives.lives.lock();
            if let Some(life) = lives.get_mut(&self.session) {
                life.streams = life.streams.saturating_sub(1);
                life.dropped = life.streams == 0;
                life.idle_since_ms = orbital_core_base::time_util::now_millis();
                self.lives.mirror_end(&self.session, life, bounds);
            }
        }
        // Set, then read: a hold let go before the mark did not look.
        self.lives.may_be_quiet(&self.session);
        self.lives.expiry_moved();
    }
}

/// One request a session is serving, held from its start to its end (a parked dispatch included), so the session is
/// not freed under it.
pub struct SessionActive {
    lives: Arc<SessionLives>,
    session: String,
}

impl SessionActive {
    pub fn session(&self) -> &str {
        &self.session
    }
}

impl Drop for SessionActive {
    fn drop(&mut self) {
        {
            let mut lives = self.lives.lives.lock();
            if let Some(life) = lives.get_mut(&self.session) {
                life.active = life.active.saturating_sub(1);
                life.idle_since_ms = orbital_core_base::time_util::now_millis();
                if life.unheld() && self.lives.ended.read().contains_key(&self.session) {
                    self.lives.retire(&mut lives, &self.session);
                    // The lifetime of an ended session goes here: so does a mailbox a mount began for it meanwhile.
                    if let Some(kernel) = self.lives.kernel() {
                        kernel.session_mailbox_ends(&self.session);
                    }
                }
            }
        }
        self.lives.may_be_quiet(&self.session);
        self.lives.expiry_moved();
    }
}

/// A request's session as the kernel admits it (EXEC-DIST-9).
pub enum RequestSession {
    /// No session of its own: a running step's own dispatch naming no client, run as that step. It grants no authority.
    Program,
    /// A scratch session of its own for the signed-out visitor (any other request naming no client).
    Scratch(SessionEntry),
    /// The client's session, held active while the request runs. `restored`: when the request is a mount reviving an
    /// ended session, the traits whose state that session held; the mount's carried copy restores only those.
    Client { active: SessionActive, restored: std::collections::BTreeSet<String> },
}

impl RuntimeKernel {
    /// Hand the session lives what an end needs from this kernel; the first kernel to ask binds it.
    pub(super) fn bind_session_ends(&self) {
        self.session_lives.rows.get_or_init(|| RowEntities {
            handler: Arc::clone(&self.rows),
            listeners: super::program_snapshot::TableView::of(&self.registry.program, |p| &p.listeners),
            definitions: super::program_snapshot::TableView::of(&self.registry.program, |p| &p.trait_definitions),
            entities: super::program_snapshot::TableView::of(&self.registry.program, |p| &p.entity_definitions),
        });
    }

    /// The host's report of work in flight per session, read before a quiet session is freed.
    pub fn set_session_pending(&self, pending: Arc<dyn SessionPending>) {
        #[cfg(feature = "wire-drivers")]
        self.tls.set_host(Arc::clone(&pending));
        self.session_lives.pending.set(Some(pending));
    }

    /// Tell the host to cancel the work of the calls just closed.
    pub(super) fn tell_calls_closed(&self) {
        if let Some(pending) = self.session_lives.pending.get() {
            pending.calls_closed();
        }
    }

    /// `session` opened a live stream; the returned hold is the stream, and dropping it is its end.
    pub fn open_session_stream(&self, session: &str) -> SessionStream {
        self.bind_session_ends();
        let mut lives = self.session_lives.lives.lock();
        let begins = !lives.get(session).is_some_and(Life::begun);
        let life = lives.entry(session.to_string()).or_default();
        life.streams += 1;
        life.opened = true;
        life.dropped = false;
        life.away = false;
        life.seq += 1;
        // A session's process begins with its life record, whichever door makes it: work owed to it is counted from here.
        if begins {
            self.session_mailbox_begins(session, false);
        } else {
            self.session_wants_end(session, false);
        }
        SessionStream { lives: Arc::clone(&self.session_lives), session: session.to_string() }
    }

    /// How long a session whose live stream never opened, or closed under a page that said it is out of sight, may stay
    /// quiet before it is freed (EXEC-DIST-9). The host
    /// declares it; `None`, the default, never frees such a session.
    pub fn set_unconnected_session_expiry(&self, expiry: Option<std::time::Duration>) {
        *self.session_lives.unconnected_expiry_ms.write() = expiry.map(|expiry| i64::try_from(expiry.as_millis()).unwrap_or(i64::MAX));
        self.free_quiet_sessions();
    }

    /// The opener of this guest follows it from now until it closes it: no session of the guest is freed as unconnected.
    pub(super) fn followed_by_opener(&self) {
        self.session_lives.followed.store(true, std::sync::atomic::Ordering::Release);
    }

    /// How long an ended session's mark is kept (K4, G-ORBITAL-CORE-081): the longest a client may be away and still
    /// revive its session. The default is [`DEFAULT_ENDED_SESSION_EXPIRY_MS`], in force on every kernel with no host call; a host declares another, and `None` keeps every mark.
    pub fn set_ended_session_expiry(&self, expiry: Option<std::time::Duration>) {
        *self.session_lives.ended_expiry_ms.write() = expiry.map(|expiry| i64::try_from(expiry.as_millis()).unwrap_or(i64::MAX));
        self.session_lives.prune_ended();
        self.session_lives.unbegun_sooner.store(true, std::sync::atomic::Ordering::Release);
        self.session_lives.expiry_moved();
    }

    /// Free every quiet session whose streams have dropped or whose unconnected expiry passed: the completion sink calls
    /// it when a completion ends, and a tick pass calls it.
    pub fn free_quiet_sessions(&self) {
        let _call = self.host_drain();
        self.session_lives.free_quiet();
        self.settle_host_work();
    }

    /// Whether this kernel's host reports a finite ask in flight ([`SessionPending::work_in_flight`]).
    pub fn work_in_flight(&self) -> bool {
        self.session_lives.pending.get().is_some_and(|pending| pending.work_in_flight())
    }

    /// Whether anything is in flight or owed for this kernel (EXEC-CONC-10): an owner's mail, turn, ask, dispatch or
    /// parked turn; a due tick sent or handed out and not ended; a `[background]` tick its trait's state waits on; a
    /// finite ask or reply gate its host reports. An open stream is not: it is the host's own open call.
    pub fn work_owed(&self) -> bool {
        self.owner_work_in_flight()
            || self.due_ticks_open()
            || !self.program_turn().pending_background_ticks().is_empty()
            || self.work_in_flight()
    }

    /// Ask for `session`'s end (EXEC-DIST-9); `false` when it ended here, its host no longer serving the kernel.
    pub(super) fn request_session_end(&self, session: &str) -> bool {
        let _call = self.host_drain();
        let posted = self.session_lives.request_end(session);
        if posted {
            self.settle_host_work();
        }
        posted
    }

    /// Ask for `session`'s end and hand `then` whether it has run, holding no thread and draining nothing: a message to
    /// the session's scheduler behind what is queued there; with no host serving, the session ends here.
    pub(super) fn end_session_then(&self, session: &str, then: Box<dyn FnOnce(bool) + Send>) {
        self.bind_session_ends();
        self.session_lives.ending.lock().entry(session.to_string()).or_insert(None);
        let Some(slot) = self.post_end_session(session, None) else {
            let (lives, asked) = (Arc::clone(&self.session_lives), session.to_string());
            self.session_lives.end_asked_for(session, Some(Box::new(move || then(!lives.end_asked(&asked)))));
            return;
        };
        let (lives, ended, session) = (Arc::clone(&self.session_lives), Arc::clone(&slot), session.to_string());
        slot.when_ready(Box::new(move || {
            if let Some(Err(down)) = ended.take() {
                tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, session, down = %down, "a session's asked-for end did not run");
            }
            then(!lives.end_asked(&session));
        }));
    }

    /// Open a request `session`'s client kernel numbered `place` when every request it made before it has been opened, in
    /// the order it made them, whatever order they arrive in (EXEC-CONC-8). Each is opened as a message of the session's
    /// process, behind what the one before it posted there, so what it is judged by is what the earlier ones left. One
    /// whose turn has not come waits as data of the session: no thread and no timer waits for it.
    pub(crate) fn open_in_order(self: &Arc<Self>, session: &str, place: &RequestPlace, request: NumberedRequest) {
        if let Err(reserved) = SessionKey::viewer(session) {
            return request.refuse(SessionEnded::reserved(&reserved).into());
        }
        self.bind_session_ends();
        let arrival = {
            let mut lives = self.session_lives.lives.lock();
            let life = lives.entry(session.to_string()).or_insert_with(|| self.session_lives.unbegun_life());
            if request.mounts {
                life.mounted_by(&place.by);
            }
            life.orders.arrive(&place.by, place.number, place.floor, super::owners::MAILBOX_BOUND, request)
        };
        if let Some((why, request)) = arrival.refused {
            request.refuse(match why {
                NotKept::Stale => RequestFailure::stale(place),
                NotKept::Full => RequestFailure::no_room(place),
                NotKept::Misplaced => RequestFailure::misplaced(place),
            });
        }
        match arrival.opens {
            true => self.open_next(session, &place.by),
            false => self.session_lives.expiry_moved(),
        }
    }

    /// The answer to a request that only says what its client's page is (EXEC-DIST-9), at every door before anything of it
    /// runs: it waits for no turn of the session, which may be busy for as long as the page is hidden.
    pub fn page_says(self: &Arc<Self>, request: &EventRequest) -> Option<EventResponse> {
        let sight = request.sight?;
        if let Some(client) = request.client_id.as_deref() {
            self.bind_session_ends();
            self.session_lives.page_says(client, sight, request.order.as_ref());
            if let Some(place) = &request.order {
                self.answered_at_the_door(client, place);
            }
        }
        Some(EventResponse::success(""))
    }

    /// A door answers the request numbered `place` itself: the ones its client made after it do not wait for it.
    pub fn answered_at_the_door(self: &Arc<Self>, session: &str, place: &RequestPlace) {
        if SessionKey::viewer(session).is_err() {
            return;
        }
        self.bind_session_ends();
        let opens = {
            let mut lives = self.session_lives.lives.lock();
            let life = lives.entry(session.to_string()).or_insert_with(|| self.session_lives.unbegun_life());
            life.orders.answered(&place.by, place.number, place.floor, super::owners::MAILBOX_BOUND)
        };
        match opens {
            true => self.open_next(session, &place.by),
            false => self.session_lives.expiry_moved(),
        }
    }

    /// Post the opening of the next numbered request of `by` that has nothing left before it; with none, the opening is
    /// over, and a session that ended meanwhile answers what still waited.
    fn open_next(self: &Arc<Self>, session: &str, by: &str) {
        let taken = {
            let mut lives = self.session_lives.lives.lock();
            let Some(life) = lives.get_mut(session) else { return };
            let Some(taken) = life.orders.take(by, super::owners::MAILBOX_BOUND) else { return };
            // A refused request used its number, and its client's next may be on its way naming a floor below it: what was
            // opened is kept until the expiry, counted from here, of a session no mount set up too.
            if matches!(taken, Taken::Done) {
                life.idle_since_ms = orbital_core_base::time_util::now_millis();
                if !life.begun() {
                    self.session_lives.note_unbegun(life.idle_since_ms);
                }
            }
            taken
        };
        let request = match taken {
            Taken::Open(request) => request,
            // The session has ended for these: nothing is left to hand back a second time.
            Taken::Refuse(unopened) => {
                self.session_lives.refuse_unopened(session, unopened);
                return self.open_next(session, by);
            }
            Taken::Done => {
                self.session_lives.may_be_quiet(session);
                return self.session_lives.expiry_moved();
            }
        };
        let next = NextRequest { kernel: Arc::downgrade(self), session: Arc::from(session), by: Arc::from(by) };
        if !request.mounts {
            return self.post_opening(session, request, next);
        }
        let (kernel, named) = (Arc::clone(self), session.to_string());
        self.after_session_end(
            session,
            Box::new(move |ended| match ended {
                true => kernel.post_opening(&named, request, next),
                false => request.refuse(SessionEnded::ended(&named).into()),
            }),
        );
    }

    fn post_opening(&self, session: &str, request: NumberedRequest, next: NextRequest) {
        self.post_host_run(Some(session), false, Box::new(move |turn| request.open(turn, next)));
    }

    /// [`crate::kernel::Turn::open_request`] in `door`'s turn, once no asked-for end of the session a mounting
    /// `request` names is pending (EXEC-CONC-9a): `then` hears the opened request or its refusal, `SESSION_ENDED` when
    /// that end did not run. A request its client numbered is opened in its place ([`Self::open_in_order`]).
    pub fn open_request_later(
        self: &Arc<Self>,
        orbital: String,
        request: EventRequest,
        caller: RequestCaller,
        door: RequestDoor,
        then: Box<dyn FnOnce(Result<Opened, RequestFailure>) + Send>,
    ) {
        if let Some(heard) = self.page_says(&request) {
            return then(Ok(Opened::Answered(Box::new(heard))));
        }
        let mounting = request.client_id.clone().filter(|_| Self::request_mounts(&request));
        if let (Some(place), Some(client)) = (request.order.clone(), request.client_id.clone()) {
            let numbered = NumberedRequest::new(mounting.is_some(), move |opening| {
                let (message, next) = match opening {
                    Ok(opening) => opening,
                    Err(refused) => return then(Err(refused)),
                };
                let turn = message.carrying((door.turn)(message.kernel()));
                let _op = door.op.map(|op| turn.enter_op(op));
                let mut opened = turn.open_request(&orbital, &request, caller);
                let next = match &mut opened {
                    Ok(Opened::Run(run)) => run.keep_next(next, door.leg),
                    _ => Some(next),
                };
                then(opened);
                // Its dispatch is in the session's mailbox now, ahead of the next request's opening.
                drop(next);
            });
            return self.open_in_order(&client, &place, numbered);
        }
        let kernel = Arc::clone(self);
        let open: Box<dyn FnOnce(bool) + Send> = Box::new(move |ended| match request.client_id.as_deref() {
            Some(client) if !ended => then(Err(SessionEnded::ended(client).into())),
            _ => {
                let turn = (door.turn)(&kernel);
                let _op = door.op.map(|op| turn.enter_op(op));
                then(turn.open_request(&orbital, &request, caller))
            }
        });
        match mounting {
            Some(client) => self.after_session_end(&client, open),
            None => open(true),
        }
    }

    /// Run `then` once no asked-for end of `client`'s session is pending: at once when none is, else when the posted end
    /// has run, `false` when it did not.
    fn after_session_end(&self, client: &str, then: Box<dyn FnOnce(bool) + Send>) {
        if !self.session_lives.end_asked(client) {
            return then(true);
        }
        self.end_session_then(client, then)
    }

    /// The quiet check `session`'s mailbox runs: the session decides about its own end.
    pub(super) fn session_checks_quiet(&self, session: &str) {
        self.bind_session_ends();
        self.session_lives.free_quiet_one(session, true);
    }

    /// The end message `session`'s mailbox runs on this, its scheduler kernel: it runs only if no dispatch of the session
    /// waits on a call, else hands `ended` back to be sent again; it never waits. `ended` is answered once the end has
    /// finished, whoever runs it.
    pub(super) fn end_session_now(&self, session: &str, ended: Option<super::call::Callee<()>>) -> Result<(), Option<super::call::Callee<()>>> {
        self.bind_session_ends();
        if self.session_waits_on_call(session) {
            return Err(ended);
        }
        let then = ended.map(|ended| -> EndWaiter { Box::new(move || ended.answer(Ok(()))) });
        self.session_lives.end_asked_for(session, then);
        Ok(())
    }
}

impl crate::kernel::Turn<'_> {
    /// Admit a request into its session (EXEC-DIST-19): a request naming `client` runs in that client's session, held
    /// active until the returned hold drops. `mounting` is [`Self::request_mounts`]: a mount sets the session up and
    /// revives an ended one; any other request to an ended session, or to one this kernel never set up, is refused.
    /// A request naming no client is the signed-out visitor's, in a scratch session, unless a running step posted it
    /// (no `wire`): that one keeps the step's own session, asker and authority.
    pub fn admit_request(&self, client: Option<&str>, mounting: bool, wire: bool) -> Result<RequestSession, SessionEnded> {
        self.kernel().bind_session_ends();
        let Some(client) = client else {
            return Ok(if !wire && (self.program_step() || self.asking_session().is_some()) {
                RequestSession::Program
            } else {
                RequestSession::Scratch(self.kernel().enter_scratch_session())
            });
        };
        if let Err(reserved) = SessionKey::viewer(client) {
            return Err(SessionEnded::reserved(&reserved));
        }
        if mounting && self.kernel().session_lives.end_asked(client) && !self.await_session_end(client) {
            return Err(SessionEnded::ended(client));
        }
        let restored = self.kernel().session_lives.admit(client, mounting, wire)?;
        Ok(RequestSession::Client {
            active: SessionActive { lives: Arc::clone(&self.kernel().session_lives), session: client.to_string() },
            restored,
        })
    }

    /// Post `session`'s asked-for end (P-058 L8) behind any end already queued in its scheduler's mailbox and return the
    /// slot that fills once it has run. `None`, posting nothing, for a thread running a step or a turn: it cannot wait
    /// for a turn that needs it, so the end stays queued.
    #[must_use]
    pub(super) fn end_session_by_message(&self, session: &str) -> Option<Arc<super::call::CallSlot<()>>> {
        if !self.may_wait_for_a_turn() {
            return None;
        }
        self.kernel().post_end_session(session, self.thread_op())
    }

    /// Whether this is a host's entry outside any step or turn, which may wait for a process's turn (EXEC-CONC-9a).
    pub(super) fn may_wait_for_a_turn(&self) -> bool {
        !(self.owner_index().is_some()
            || super::scheduler::on_scheduler_thread()
            || self.answered().is_some_and(|answering| answering.parked())
            || self.mailbox().is_some()
            || self.on_seam()
            || self.inside_unit())
    }

    /// For a synchronous host entry outside any turn (EXEC-CONC-9a): post the end and take its result through the host
    /// wait. Answers whether the end has run.
    pub(super) fn await_session_end(&self, session: &str) -> bool {
        if let Some(ended) = self.end_session_by_message(session) {
            let waited = super::scheduler::host_wait::wait_for_session_end(&self.kernel().owners, &ended);
            let down = match waited {
                Ok(()) => ended.take().and_then(Result::err),
                Err(refused) => Some(super::call::Down::Refused(refused.to_string())),
            };
            if let Some(down) = down {
                tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, session, down = %down, "a session's asked-for end did not run");
            }
        }
        !self.kernel().session_lives.end_asked(session)
    }
}

/// A request but a mount to a session that ended, or that this kernel never set up (EXEC-DIST-19, G-CROSS-706): both are
/// `SESSION_ENDED`; the text says which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEnded {
    pub session: String,
    pub never_mounted: bool,
    /// The id is the program session's or empty: no client may be admitted under it, so it was never a session.
    pub reserved: bool,
}

impl SessionEnded {
    fn ended(session: &str) -> Self {
        Self { session: session.to_string(), never_mounted: false, reserved: false }
    }

    fn reserved(reserved: &orbital_core_base::session_key::ReservedSession) -> Self {
        Self { session: reserved.0.clone(), never_mounted: false, reserved: true }
    }
}

impl std::fmt::Display for SessionEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.reserved {
            write!(f, "{}", orbital_core_base::session_key::ReservedSession(self.session.clone()))
        } else if self.never_mounted {
            write!(f, "session {} was never mounted here: mount first", self.session)
        } else {
            write!(f, "session {} ended: mount again with the frames the client holds", self.session)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::RuntimeKernel;
    use super::{NumberedRequest, RequestPlace};
    use crate::kernel::session_life::DEFAULT_ENDED_SESSION_EXPIRY_MS;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    /// A session trait whose `asking` state arms a deadline row a minute after entry.
    fn program() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "lives", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Ask", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking", "timeBoundMs": 60000 }], "transitions": [
                    { "from": "idle", "to": "asking", "event": "ASK" }] },
                "ticks": [{ "name": "late", "interval": 100, "runsInBackground": true, "appliesTo": ["asking"], "afterEntryMs": 60000, "effects": [["log", "tick"]] }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.register_schema(schema).unwrap();
        kernel
    }

    struct Idle;

    impl crate::kernel::owners::OwnerRunner for Idle {
        fn scope(&self, _: crate::kernel::process_drive::AskScopeOf<'_>) -> Box<dyn crate::kernel::process_drive::AskScope> {
            Box::new(StoreAnswers(Arc::new(InMemoryEntityCache::new())))
        }
        fn report(&self, _: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) {}
        fn run_completion(&self, _: &RuntimeKernel, _: &crate::kernel::Turn<'_>, _: crate::kernel::owners::OwnerCompletion, _: bool) {}
        fn completion_waits(&self, _: &str, _: &dyn Fn(&str) -> bool) -> bool {
            false
        }
    }

    /// Answers a dispatch's row asks from `store`.
    struct StoreAnswers(Arc<InMemoryEntityCache>);

    impl crate::kernel::process_drive::AskScope for StoreAnswers {
        fn answer(&self, _: &RuntimeKernel, _: &crate::kernel::Answering, request: &crate::resumable::IoRequest) -> crate::resumable::IoAnswer {
            crate::resumable::BlockingHost { source: &*self.0 as &dyn EntitySource, service: None, substrate: None }.answer(request)
        }

        fn start_later(&self, kernel: &RuntimeKernel, ask: &crate::kernel::Answering, request: &crate::resumable::IoRequest, done: crate::resumable::LaterDone) {
            done(self.answer(kernel, ask, request))
        }
    }

    fn ask_in(kernel: &RuntimeKernel, session: &str) {
        let turn = kernel.host_turn(Some(session));
        turn.dispatch("Ask", None, "ASK", Value::Null).unwrap();
    }

    type Told = std::sync::mpsc::Receiver<Result<(), &'static str>>;

    /// Request `number` of `ana`'s client kernel `by`, told whether it was opened or why not.
    fn arrives(kernel: &Arc<RuntimeKernel>, by: &str, number: u64, floor: u64) -> Told {
        let (tx, rx) = std::sync::mpsc::channel();
        let request = NumberedRequest::new(false, move |opening| {
            let _ = tx.send(opening.map(|_| ()).map_err(|refused| refused.into_parts().1));
        });
        kernel.open_in_order("ana", &RequestPlace { by: by.to_string(), number, floor }, request);
        rx
    }

    fn lives(kernel: &RuntimeKernel) -> usize {
        kernel.session_lives.lives.lock().len()
    }

    #[test]
    fn a_session_keeps_no_more_waiting_requests_than_a_mailbox_holds() {
        let kernel = program();
        let kept: Vec<Told> = (0..super::super::owners::MAILBOX_BOUND as u64).map(|n| arrives(&kernel, "k", n + 2, 1)).collect();
        assert!(kept.iter().all(|told| told.try_recv().is_err()), "control: those under the bound are kept");
        assert_eq!(arrives(&kernel, "k", 1 << 20, 1).try_recv(), Ok(Err("DISPATCH_REFUSED")));
        assert_eq!(arrives(&kernel, "another", 2, 1).try_recv(), Ok(Err("DISPATCH_REFUSED")));
    }

    #[test]
    fn a_host_with_no_expiry_is_woken_to_forget_a_session_no_mount_set_up() {
        let kernel = program();
        assert_eq!(kernel.next_wake_in_ms(0), None, "control: nothing else wakes this kernel");
        kernel.set_ended_session_expiry(Some(std::time::Duration::from_secs(60)));
        let kept = arrives(&kernel, "k", 2, 1);
        assert!(kernel.next_wake_in_ms(0).is_some_and(|left| (1..=60_000).contains(&left)));
        kernel.set_ended_session_expiry(Some(std::time::Duration::ZERO));
        kernel.free_quiet_sessions();
        assert_eq!(kept.recv_timeout(std::time::Duration::from_secs(5)), Ok(Err("SESSION_ENDED")));
        assert_eq!((lives(&kernel), kernel.next_wake_in_ms(0)), (0, None));
    }

    #[test]
    fn an_idle_hosts_own_clock_forgets_a_session_no_mount_set_up() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        assert!(kernel.keep_clock());
        kernel.set_ended_session_expiry(Some(std::time::Duration::from_millis(50)));
        let kept = arrives(&kernel, "k", 2, 1);
        assert_eq!(kept.recv_timeout(std::time::Duration::from_secs(5)), Ok(Err("SESSION_ENDED")));
    }

    #[test]
    fn a_mount_after_a_session_ended_with_requests_waiting_waits_for_none_of_them() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        let wait = std::time::Duration::from_secs(5);
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount sets the session up"));
        assert_eq!(arrives(&kernel, "k", 1, 1).recv_timeout(wait), Ok(Ok(())));
        let held = [arrives(&kernel, "k", 3, 2), arrives(&kernel, "k", 4, 2)];
        kernel.free_session("ana");
        for told in held {
            assert_eq!(told.recv_timeout(wait), Ok(Err("SESSION_ENDED")));
        }
        let mount = arrives(&kernel, "k", 5, 2);
        assert!(mount.recv_timeout(std::time::Duration::from_millis(50)).is_err(), "number 2 is still on its way");
        assert_eq!(arrives(&kernel, "k", 2, 2).recv_timeout(wait), Ok(Ok(())));
        assert_eq!(mount.recv_timeout(wait), Ok(Ok(())));
    }

    #[test]
    fn an_expired_session_no_mount_set_up_answers_and_forgets_what_it_kept() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        kernel.set_unconnected_session_expiry(Some(std::time::Duration::from_millis(20)));
        let kept = arrives(&kernel, "k", 2, 1);
        kernel.free_quiet_sessions();
        assert!(kept.try_recv().is_err(), "control: it waits until the expiry");
        std::thread::sleep(std::time::Duration::from_millis(30));
        kernel.free_quiet_sessions();
        assert_eq!(kept.recv_timeout(std::time::Duration::from_secs(5)), Ok(Err("SESSION_ENDED")));
        assert_eq!(lives(&kernel), 0);
        assert_eq!(tombstone(&kernel, "ana"), None, "a session that never began leaves no ended mark");
    }

    #[test]
    fn a_session_of_a_guest_its_opener_follows_is_not_unconnected() {
        let quiet = |followed: bool| {
            let kernel = program();
            kernel.set_unconnected_session_expiry(Some(std::time::Duration::from_millis(20)));
            if followed {
                kernel.followed_by_opener();
            }
            drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount sets a session up"));
            std::thread::sleep(std::time::Duration::from_millis(40));
            kernel.free_quiet_sessions();
            lives(&kernel)
        };
        assert_eq!(quiet(false), 0, "control: nothing follows it, so it is freed");
        assert_eq!(quiet(true), 1);
    }

    #[test]
    fn what_was_opened_for_a_session_that_never_began_is_counted_on_until_its_expiry() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        kernel.set_unconnected_session_expiry(Some(std::time::Duration::from_millis(500)));
        let opened = |number, floor| arrives(&kernel, "k", number, floor).recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(opened(5, 5), Ok(Ok(())));
        assert_eq!(opened(6, 5), Ok(Ok(())), "its floor names a number already used");
        kernel.free_quiet_sessions();
        assert_eq!(lives(&kernel), 1);
        until("the record outlived its expiry", || {
            kernel.free_quiet_sessions();
            lives(&kernel) == 0
        });
        assert_eq!(tombstone(&kernel, "ana"), None);
    }

    #[test]
    fn a_host_with_no_expiry_forgets_what_it_kept_with_its_ended_marks() {
        let kernel = program();
        kernel.set_ended_session_expiry(Some(std::time::Duration::from_millis(20)));
        let kept = arrives(&kernel, "k", 2, 1);
        std::thread::sleep(std::time::Duration::from_millis(30));
        kernel.free_quiet_sessions();
        assert_eq!(kept.recv_timeout(std::time::Duration::from_secs(5)), Ok(Err("SESSION_ENDED")));
        assert_eq!(lives(&kernel), 0);
    }

    #[test]
    fn a_kernel_that_goes_away_answers_the_requests_it_kept() {
        let kernel = program();
        let kept = arrives(&kernel, "k", 2, 1);
        drop(kernel);
        assert_eq!(kept.recv_timeout(std::time::Duration::from_secs(5)), Ok(Err("DISPATCH_ENDED")));
    }

    #[test]
    fn a_request_whose_opening_crashes_leaves_the_next_one_to_open() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        kernel.open_in_order("ana", &RequestPlace { by: "k".to_string(), number: 1, floor: 1 }, NumberedRequest::new(false, |_| panic!("the opening crashed")));
        assert_eq!(arrives(&kernel, "k", 2, 1).recv_timeout(std::time::Duration::from_secs(5)), Ok(Ok(())));
    }

    fn tombstone(kernel: &RuntimeKernel, session: &str) -> Option<Vec<String>> {
        kernel.sessions.ended_sessions.read().get(session).map(|held| held.iter().map(|name| name.to_string()).collect())
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < give_up, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// EXEC-CONC-13: a session whose stream drops while its own message is parked is freed once that message is given back.
    #[test]
    fn a_quiet_session_is_freed_in_its_schedulers_turn() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        let owner = kernel.viewer_owner("ana").expect("a host serves the program's owners");
        let stepping = kernel.message_turn(owner).hold_session_turn(Some("ana")).expect("a session's process holds its session's turn");
        let freeing = std::thread::spawn(move || drop(stream));
        until("the stream's end neither queued behind the session's turn nor freed", || freeing.is_finished() || !kernel.queued_session_ends("ana").is_empty());
        assert_eq!(kernel.armed_rows(), 1, "the quiet path freed the session while its own message was parked");
        drop(stepping);
        until("the session's end ran in its scheduler's turn", || !kernel.owner_work_in_flight());
        freeing.join().unwrap();
        assert!(kernel.session_ended("ana"), "the session is freed once its parked message is given back");
        assert_eq!(kernel.armed_rows(), 0);
    }

    /// G-CROSS-686: a host thread that runs a step on the session's scheduler kernel and mounts a session whose end is queued
    /// is refused, never blocked and never run past the queued end; once the session's parked message is given back the end
    /// runs and the mount revives the session.
    #[test]
    fn a_mount_from_a_thread_stepping_on_the_sessions_kernel_is_refused_and_the_end_stays_queued() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        let _stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        let owner = kernel.viewer_owner("ana").expect("a host serves the program's owners");
        let on = kernel.message_turn(owner);
        let parked = on.hold_session_turn(Some("ana")).expect("a session's process holds its session's turn");
        let turn = on.carrying(kernel.program_turn());
        let stepping = turn.enter_unit(Arc::new(crate::kernel::viewer_dispatch::RunContext::default()));
        turn.kernel().free_session("ana");
        assert_eq!(kernel.queued_session_ends("ana"), vec![false], "the end is queued behind the session's parked message");
        assert!(turn.admit_request(Some("ana"), true, true).is_err(), "the mount ran past the queued end");
        assert_eq!(kernel.queued_session_ends("ana"), vec![false], "the refused mount dropped or ran the queued end");
        drop(stepping);
        drop(parked);
        drop(on);
        until("the queued end ran in its scheduler's turn", || !kernel.owner_work_in_flight() && kernel.queued_session_ends("ana").is_empty());
        assert!(kernel.program_turn().admit_request(Some("ana"), true, true).is_ok(), "the mount after the end was refused");
    }

    #[test]
    fn a_mounting_request_to_a_session_with_an_end_pending_parks_never_waits() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        let _stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        let owner = kernel.viewer_owner("ana").expect("a host serves the program's owners");
        let on = kernel.message_turn(owner);
        let parked = on.hold_session_turn(Some("ana")).expect("a session's process holds its session's turn");
        on.carrying(kernel.program_turn()).kernel().free_session("ana");
        let (tx, rx) = std::sync::mpsc::channel();
        let (asked, returned) = std::sync::mpsc::channel();
        let asking = Arc::clone(&kernel);
        std::thread::spawn(move || {
            asking.after_session_end("ana", Box::new(move |ended| { let _ = tx.send(ended); }));
            let _ = asked.send(());
        });
        returned.recv_timeout(std::time::Duration::from_secs(5)).expect("the ask waited for the queued end");
        assert!(rx.try_recv().is_err(), "admitted while the end was still queued");
        drop(parked);
        drop(on);
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
        assert!(kernel.program_turn().admit_request(Some("ana"), true, true).is_ok(), "the mount after the end was refused");
    }

    #[test]
    fn control_a_session_with_no_end_asked_is_admitted_at_once() {
        let kernel = program();
        let (tx, rx) = std::sync::mpsc::channel();
        kernel.after_session_end("ana", Box::new(move |ended| { let _ = tx.send(ended); }));
        assert_eq!(rx.try_recv(), Ok(true));
    }

    #[test]
    fn a_session_end_by_message_returns_without_waiting() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        let _stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        let owner = kernel.viewer_owner("ana").expect("a host serves the program's owners");
        let on = kernel.message_turn(owner);
        let parked = on.hold_session_turn(Some("ana")).expect("a session's process holds its session's turn");
        on.carrying(kernel.program_turn()).kernel().free_session("ana");
        let (posted, returned) = std::sync::mpsc::channel();
        let asking = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let _ = posted.send(asking.program_turn().end_session_by_message("ana"));
        });
        let ended = returned.recv_timeout(std::time::Duration::from_secs(5)).expect("posting the end waited for it").expect("a host's thread posts the end");
        assert!(!ended.ready(), "the end ran past the session's parked message");
        assert_eq!(kernel.queued_session_ends("ana"), vec![false, true]);
        let (done, ran) = std::sync::mpsc::channel();
        ended.when_ready(Box::new(move || {
            let _ = done.send(());
        }));
        drop(parked);
        drop(on);
        ran.recv_timeout(std::time::Duration::from_secs(5)).expect("the posted end never ran");
    }

    fn served_by_its_callers() -> (Arc<RuntimeKernel>, Arc<dyn crate::kernel::owners::OwnerRunner>) {
        let kernel = program();
        ask_in(&kernel, "ana");
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(crate::kernel::here_runner::HereRunner::on(Some(Default::default())));
        kernel.serve_owners(Arc::downgrade(&runner));
        (kernel, runner)
    }

    fn awaited_on_a_host_thread(kernel: &Arc<RuntimeKernel>) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        let asking = Arc::clone(kernel);
        std::thread::spawn(move || {
            let _ = tx.send(asking.program_turn().await_session_end("ana"));
        });
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the wait did not end")
    }

    #[test]
    fn a_host_thread_awaiting_a_session_end_serves_the_scheduler() {
        let (kernel, _runner) = served_by_its_callers();
        assert!(kernel.request_session_end("ana"));
        assert!(awaited_on_a_host_thread(&kernel));
        assert!(kernel.session_ended("ana"));
        assert_eq!(kernel.armed_rows(), 0);
    }

    #[test]
    fn control_awaiting_with_no_end_asked_leaves_the_session() {
        let (kernel, _runner) = served_by_its_callers();
        assert!(awaited_on_a_host_thread(&kernel));
        assert!(!kernel.session_ended("ana"));
    }

    #[test]
    fn control_a_session_end_by_message_from_a_thread_inside_a_unit_posts_nothing() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        let turn = kernel.program_turn();
        let _stepping = turn.enter_unit(Arc::new(crate::kernel::viewer_dispatch::RunContext::default()));
        assert!(turn.end_session_by_message("ana").is_none());
        assert!(kernel.queued_session_ends("ana").is_empty());
    }

    /// A host whose end callback reads the session lives and asks to enter the ending session.
    struct ReentersOnFree {
        kernel: orbital_core_base::sync::Mutex<Option<std::sync::Weak<RuntimeKernel>>>,
        seen: orbital_core_base::sync::Mutex<Option<(usize, bool)>>,
    }

    impl super::SessionPending for ReentersOnFree {
        fn pending(&self, _: &str) -> bool {
            false
        }

        fn session_freed(&self, session: &str) {
            let kernel = self.kernel.lock().as_ref().and_then(std::sync::Weak::upgrade);
            if let Some(kernel) = kernel {
                let lives = kernel.session_lives.life_count();
                let refused = kernel.program_turn().admit_request(Some(session), false, false).is_err();
                *self.seen.lock() = Some((lives, refused));
            }
        }
    }

    fn end_with_reentering_host() -> (usize, bool) {
        let kernel = program();
        let host = Arc::new(ReentersOnFree { kernel: orbital_core_base::sync::Mutex::new(Some(Arc::downgrade(&kernel))), seen: orbital_core_base::sync::Mutex::new(None) });
        kernel.set_session_pending(host.clone());
        ask_in(&kernel, "ana");
        let (done, finished) = std::sync::mpsc::channel();
        let ending = Arc::clone(&kernel);
        std::thread::spawn(move || {
            ending.request_session_end("ana");
            let _ = done.send(());
        });
        finished.recv_timeout(std::time::Duration::from_secs(5)).expect("the session's end deadlocked on a host callback re-entering the kernel");
        let seen = host.seen.lock().take();
        seen.expect("the host's end callback never ran")
    }

    #[test]
    fn a_host_callback_during_free_can_reenter_the_kernel() {
        let (_, _) = end_with_reentering_host();
    }

    #[test]
    fn control_a_request_during_end_is_refused() {
        let (_, refused) = end_with_reentering_host();
        assert!(refused, "a request entered the session while its end ran");
    }

    /// A host that installs itself again when asked about its work, and reads the kernel when dropped.
    struct ReinstallsOnAsk {
        kernel: std::sync::Weak<RuntimeKernel>,
        dropped: std::sync::mpsc::Sender<bool>,
    }

    impl super::SessionPending for ReinstallsOnAsk {
        fn pending(&self, _: &str) -> bool {
            false
        }

        fn work_in_flight(&self) -> bool {
            let Some(kernel) = self.kernel.upgrade() else {
                return false;
            };
            let (dropped, _) = std::sync::mpsc::channel();
            kernel.set_session_pending(Arc::new(ReinstallsOnAsk { kernel: std::sync::Weak::new(), dropped }));
            true
        }
    }

    impl Drop for ReinstallsOnAsk {
        fn drop(&mut self) {
            if let Some(kernel) = self.kernel.upgrade() {
                let _ = self.dropped.send(kernel.work_in_flight());
            }
        }
    }

    #[test]
    fn work_in_flight_asks_the_host_outside_the_lock() {
        let kernel = program();
        let (dropped, _seen) = std::sync::mpsc::channel();
        kernel.set_session_pending(Arc::new(ReinstallsOnAsk { kernel: Arc::downgrade(&kernel), dropped }));
        let (done, answered) = std::sync::mpsc::channel();
        let asking = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let _ = done.send(asking.work_in_flight());
        });
        assert!(answered.recv_timeout(std::time::Duration::from_secs(5)).expect("the host was asked under the slot's lock"));
        assert!(!kernel.work_in_flight(), "the host installed from inside the ask answers next");
    }

    #[test]
    fn control_a_replaced_session_host_is_dropped_outside_the_lock() {
        let kernel = program();
        let (dropped, seen) = std::sync::mpsc::channel();
        kernel.set_session_pending(Arc::new(ReinstallsOnAsk { kernel: Arc::downgrade(&kernel), dropped }));
        let replacing = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let (dropped, _) = std::sync::mpsc::channel();
            replacing.set_session_pending(Arc::new(ReinstallsOnAsk { kernel: std::sync::Weak::new(), dropped }));
        });
        assert!(!seen.recv_timeout(std::time::Duration::from_secs(5)).expect("the replaced host's drop read the kernel"));
    }

    /// A host whose end callback holds the session's end open until the test releases it.
    struct HoldsTheEnd {
        ending: std::sync::mpsc::Sender<()>,
        release: orbital_core_base::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl super::SessionPending for HoldsTheEnd {
        fn pending(&self, _: &str) -> bool {
            false
        }

        fn session_freed(&self, _: &str) {
            let _ = self.ending.send(());
            let _ = self.release.lock().recv_timeout(std::time::Duration::from_secs(5));
        }
    }

    #[test]
    fn an_end_asked_while_another_caller_runs_it_is_heard_once_it_has_run() {
        let kernel = program();
        let (ending, began) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        kernel.set_session_pending(Arc::new(HoldsTheEnd { ending, release: orbital_core_base::sync::Mutex::new(released) }));
        ask_in(&kernel, "ana");
        let (done, finished) = std::sync::mpsc::channel();
        let running = Arc::clone(&kernel);
        std::thread::spawn(move || {
            running.request_session_end("ana");
            let _ = done.send(());
        });
        began.recv_timeout(std::time::Duration::from_secs(5)).expect("the end never ran");
        let (heard, answers) = std::sync::mpsc::channel();
        kernel.end_session_then("ana", Box::new(move |ended| { let _ = heard.send(ended); }));
        assert_eq!(answers.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "answered before the running end finished");
        release.send(()).expect("the end waits");
        assert_eq!(answers.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
        finished.recv_timeout(std::time::Duration::from_secs(5)).expect("the end did not return");
    }

    #[test]
    fn an_end_message_that_finds_the_end_running_is_answered_once_it_has_run() {
        let kernel = program();
        let (ending, began) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        kernel.set_session_pending(Arc::new(HoldsTheEnd { ending, release: orbital_core_base::sync::Mutex::new(released) }));
        ask_in(&kernel, "ana");
        let (done, finished) = std::sync::mpsc::channel();
        let running = Arc::clone(&kernel);
        std::thread::spawn(move || {
            running.session_lives.end_here("ana", None);
            let _ = done.send(());
        });
        began.recv_timeout(std::time::Duration::from_secs(5)).expect("the end never ran");
        let (heard, answers) = std::sync::mpsc::channel();
        kernel.end_session_then("ana", Box::new(move |ended| { let _ = heard.send(ended); }));
        kernel.settle_host_work();
        assert_eq!(answers.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "the end message was answered before the running end finished");
        release.send(()).expect("the end waits");
        assert_eq!(answers.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
        finished.recv_timeout(std::time::Duration::from_secs(5)).expect("the end did not return");
    }

    #[test]
    fn control_an_end_asked_with_none_running_is_heard_at_once() {
        let kernel = program();
        ask_in(&kernel, "ana");
        let (heard, answers) = std::sync::mpsc::channel();
        kernel.end_session_then("ana", Box::new(move |ended| { let _ = heard.send(ended); }));
        kernel.settle_host_work();
        assert_eq!(answers.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
    }

    #[test]
    fn a_session_ending_beside_the_pruning_of_old_marks_does_not_deadlock() {
        let kernel = program();
        kernel.set_ended_session_expiry(Some(std::time::Duration::ZERO));
        let (done, finished) = std::sync::mpsc::channel();
        let (ending, pruning, done_pruning) = (Arc::clone(&kernel), Arc::clone(&kernel), done.clone());
        std::thread::spawn(move || {
            for n in 0..2000 {
                ending.free_session(&format!("s{n}"));
            }
            let _ = done.send(());
        });
        std::thread::spawn(move || {
            for _ in 0..2000 {
                pruning.session_lives.prune_ended();
            }
            let _ = done_pruning.send(());
        });
        for _ in 0..2 {
            finished.recv_timeout(std::time::Duration::from_secs(5)).expect("an end and a prune deadlocked");
        }
    }

    /// EXEC-DIST-9: a pass ends no session whose lifetime is not over.
    #[test]
    fn a_pass_with_no_lifetime_over_ends_no_session() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        kernel.free_quiet_sessions();
        assert!(!kernel.session_ended("ana"), "an open stream's lifetime is not over");
        drop(stream);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "control: a dropped lifetime with nothing owed ends");
    }

    /// Control: with no owners served, the stream's end frees its quiet session at the host's next drain.
    #[test]
    fn control_a_quiet_session_with_no_owners_is_freed_when_its_stream_drops() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        drop(stream);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"));
        assert!(tombstone(&kernel, "ana").is_some(), "the drain ran the end");
    }

    #[test]
    fn a_kernel_with_an_open_due_tick_owes_work() {
        let kernel = program();
        assert!(kernel.hand_tick_out("Ask", "late"));
        assert!(!kernel.owner_work_in_flight(), "only the tick's book shows it");
        assert!(kernel.work_owed());
        kernel.tick_handed_back("Ask", "late");
        assert!(!kernel.work_owed());
    }

    #[test]
    fn control_an_idle_kernel_owes_no_work() {
        assert!(!program().work_owed());
    }

    fn told(kernel: &RuntimeKernel) -> Arc<std::sync::atomic::AtomicUsize> {
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let into = Arc::clone(&wakes);
        kernel.on_landed(Arc::new(move || {
            into.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        wakes
    }

    // EXEC-CONC-3: a stream dropped on another thread runs no turn there; its host is told and runs the end.
    #[test]
    fn a_stream_dropped_off_the_host_thread_ends_nothing_until_the_host_drains() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        let wakes = told(&kernel);
        std::thread::spawn(move || drop(stream)).join().expect("the drop returns");
        assert!(tombstone(&kernel, "ana").is_none(), "the end ran on the dropping thread");
        assert!(!kernel.session_ended("ana"), "control: the session has still to look for itself");
        assert!(wakes.load(std::sync::atomic::Ordering::SeqCst) > 0, "the host was not told");
        kernel.settle_host_work();
        assert!(tombstone(&kernel, "ana").is_some(), "the host's drain ran the end");
        assert!(!kernel.session_lives.end_asked("ana"));
    }

    /// A page whose stream dropped, its session's end still to be looked at, then a request with `mounting`: whether the
    /// session is over once that request is answered.
    fn over_after_a_request_of_a_dropped_page(mounting: bool) -> bool {
        let kernel = program();
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("the page before opens"));
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        std::thread::spawn(move || drop(stream)).join().expect("the drop returns");
        assert!(!kernel.session_ended("ana"), "control: the session has still to look for itself");
        drop(kernel.program_turn().admit_request(Some("ana"), mounting, false).expect("the request is admitted"));
        kernel.settle_host_work();
        kernel.session_ended("ana")
    }

    // EXEC-DIST-9: a reloaded page opens in the session of the page before it, whose stream has just dropped.
    #[test]
    fn a_page_opened_before_the_page_befores_end_was_looked_at_keeps_the_session() {
        assert!(!over_after_a_request_of_a_dropped_page(true), "the page before's dropped stream ended the session of the new page");
    }

    #[test]
    fn control_a_click_of_a_page_whose_streams_dropped_does_not_keep_its_session() {
        assert!(over_after_a_request_of_a_dropped_page(false));
    }

    #[test]
    fn control_a_host_door_that_posts_and_drains_wakes_nobody() {
        let kernel = program();
        ask_in(&kernel, "ana");
        let wakes = told(&kernel);
        kernel.free_session("ana");
        assert!(kernel.session_ended("ana"));
        assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// An ended session leaves no push-order entry behind (EXEC-DIST-9).
    #[test]
    fn an_ended_session_leaves_no_live_order_entry() {
        let kernel = program();
        let push = |session: &str| {
            let response: crate::effects::EventResponse = orbital_core_base::json_value::from_json_value(&json!({
                "success": true,
                "frames": { "session": session, "epoch": { "boot": 1, "life": 1 }, "from": 0, "to": 1, "ops": [] }
            }))
            .unwrap();
            crate::effects::LiveBroadcastItem::dispatched("Main".to_string(), "Ask", "DONE", &Value::Null, "", response, session)
        };
        let stream = kernel.open_session_stream("ana");
        let other = kernel.open_session_stream("ben");
        kernel.live_release(push("ana"));
        kernel.live_release(push("ben"));
        assert_eq!(kernel.records.live_order_sessions().len(), 2, "control: each session has an entry while it lives");
        drop(stream);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"));
        assert!(!kernel.records.live_order_sessions().contains("ana"));
        assert!(kernel.records.live_order_sessions().contains("ben"), "control: another session keeps its entry");
        drop(other);
    }

    /// A frame sealed or asked for after its session ended leaves no process behind (EXEC-DIST-9).
    #[test]
    fn a_frame_sealed_after_its_session_ended_makes_no_record() {
        let kernel = program();
        let ana = crate::kernel::dispatch_scope::ProcessRef::Session("ana");
        let seal = || {
            let turn = kernel.host_turn(Some("ana"));
            let _locale = turn.enter_locale(Some("ar")).expect("a program declaring no locales accepts any");
            turn.declare_frames_protocol(2);
            turn.diff_frames(Vec::new());
        };
        seal();
        assert!(kernel.records.holds(ana), "control: a live session keeps its record");
        kernel.free_session("ana");
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"));
        seal();
        assert!(!kernel.records.holds(ana));
    }

    /// A session freed on the routine path leaves no armed deadline row behind (EXEC-DIST-9, EXEC-TICK-9).
    #[test]
    fn a_quiet_session_leaves_no_armed_deadline() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        assert_eq!(kernel.armed_rows(), 1, "the session armed its row");
        drop(stream);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"));
        assert_eq!(kernel.armed_rows(), 0,"the freed session's deadline row is still armed");
        assert_eq!(kernel.next_deadline_ms(), None);
    }

    /// Control: a session whose stream is open keeps its armed row.
    #[test]
    fn control_a_live_sessions_deadline_stays_armed() {
        let kernel = program();
        let _stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        kernel.free_quiet_sessions();
        assert!(!kernel.session_ended("ana"));
        assert_eq!(kernel.armed_rows(), 1);
    }

    /// A scratch session's guard drops the deadline rows its request armed with the rest of what it held.
    #[test]
    fn a_scratch_sessions_armed_deadline_goes_with_its_guard() {
        let kernel = program();
        {
            let scratch = kernel.enter_scratch_session();
            kernel.host_turn(scratch.scratch_id()).dispatch("Ask", None, "ASK", Value::Null).unwrap();
            assert_eq!(kernel.armed_rows(), 1, "the scratch session armed its row");
        }
        assert_eq!(kernel.armed_rows(), 0, "the dropped scratch session's deadline row is still armed");
    }

    /// Control: leaving a named session keeps its row armed; only its end forgets it.
    #[test]
    fn control_a_named_sessions_deadline_outlives_its_guard() {
        let kernel = program();
        ask_in(&kernel, "ana");
        assert_eq!(kernel.armed_rows(), 1);
        kernel.free_session("ana");
        assert_eq!(kernel.armed_rows(), 0);
    }

    /// A session freed by its host and then quiet on the routine path keeps, in its ended mark, the traits it held, so a
    /// reviving mount still restores them.
    #[test]
    fn a_session_freed_twice_keeps_what_it_held_in_its_ended_mark() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        kernel.free_session("ana");
        assert_eq!(tombstone(&kernel, "ana"), Some(vec!["Ask".to_string()]));
        drop(stream);
        assert_eq!(tombstone(&kernel, "ana"), Some(vec!["Ask".to_string()]), "the second free emptied the ended mark");
    }

    /// An ended mark older than the expiry its host declared is pruned (K4, G-ORBITAL-CORE-081), many sessions alike.
    #[test]
    fn ended_marks_older_than_the_hosts_expiry_are_pruned() {
        let kernel = program();
        kernel.set_ended_session_expiry(Some(std::time::Duration::from_millis(40)));
        for n in 0..50 {
            let session = format!("s{n}");
            ask_in(&kernel, &session);
            kernel.free_session(&session);
        }
        assert_eq!(kernel.sessions.ended_sessions.read().len(), 50);
        std::thread::sleep(std::time::Duration::from_millis(80));
        kernel.free_quiet_sessions();
        assert_eq!(kernel.sessions.ended_sessions.read().len(), 0, "ended marks outlived the declared expiry");
        assert_eq!(kernel.session_lives.ended_stamp_count(), 0);
    }

    /// A kernel no host declared an expiry for still prunes a mark older than the default bound (G-ORBITAL-CORE-081).
    #[test]
    fn a_kernel_with_no_declared_expiry_prunes_marks_older_than_the_default_bound() {
        let kernel = program();
        ask_in(&kernel, "old");
        kernel.free_session("old");
        ask_in(&kernel, "fresh");
        kernel.free_session("fresh");
        let aged = orbital_core_base::time_util::now_millis() - DEFAULT_ENDED_SESSION_EXPIRY_MS - 1;
        kernel.session_lives.ended_at.lock().insert("old".to_string(), aged);
        kernel.free_quiet_sessions();
        assert!(tombstone(&kernel, "old").is_none(), "a mark past the default bound was kept");
        assert!(tombstone(&kernel, "fresh").is_some(), "control: a recent mark is kept");
    }

    /// A row an ended session left waiting leaves with the session's mark, so sessions that never return do not pile up rows.
    #[test]
    fn rows_left_waiting_leave_with_the_expired_mark_of_their_session() {
        let kernel = program();
        ask_in(&kernel, "old");
        kernel.free_session("old");
        ask_in(&kernel, "fresh");
        kernel.free_session("fresh");
        let lives = &kernel.session_lives;
        lives.left_waiting.lock().insert(("T".to_string(), "old-row".to_string()), "old".to_string());
        lives.left_waiting.lock().insert(("T".to_string(), "fresh-row".to_string()), "fresh".to_string());
        let aged = orbital_core_base::time_util::now_millis() - DEFAULT_ENDED_SESSION_EXPIRY_MS - 1;
        lives.ended_at.lock().insert("old".to_string(), aged);
        kernel.free_quiet_sessions();
        assert!(!lives.take_left_waiting(&("T".to_string(), "old-row".to_string())), "the expired session's row is gone");
        assert!(lives.take_left_waiting(&("T".to_string(), "fresh-row".to_string())), "control: a recent session keeps its row");
    }

    /// Control: with the expiry declared off every mark stays.
    #[test]
    fn control_ended_marks_stay_when_the_host_declares_no_expiry() {
        let kernel = program();
        kernel.set_ended_session_expiry(None);
        ask_in(&kernel, "ana");
        kernel.free_session("ana");
        std::thread::sleep(std::time::Duration::from_millis(20));
        kernel.free_quiet_sessions();
        assert!(tombstone(&kernel, "ana").is_some());
    }

    /// Work a session starts with no request in hand reads the locale its last request entered (G-CROSS-992).
    #[test]
    fn a_session_with_no_bound_locale_starts_later_work_in_its_last_requests_locale() {
        let kernel = program();
        {
            let turn = kernel.host_turn(Some("ana"));
            let _locale = turn.enter_locale(Some("ar")).expect("a program declaring no locales accepts any");
        }
        assert_eq!(kernel.host_turn(Some("ana")).stamp_locale().as_deref(), Some("ar"), "later work in the session lost the request's locale");
        assert_eq!(kernel.host_turn(Some("bo")).stamp_locale(), None, "control: another session reads none of it");
        assert_eq!(kernel.program_turn().stamp_locale(), None, "control: the program session reads none of it");
        kernel.session_lives.end("ana", true);
        assert_eq!(kernel.host_turn(Some("ana")).stamp_locale(), None, "the ended session kept its locale");
    }

    fn arena_in(kernel: &RuntimeKernel, session: Option<&str>) {
        let turn = kernel.host_turn(session);
        let owner = turn.thread_session();
        turn.with_staged_mem(|table| table.arena_new(crate::kernel::mem_table::ArenaKind::Bump, 64, None, owner)).expect("an arena");
        turn.settle_mem(true);
    }

    fn arenas_held(kernel: &RuntimeKernel) -> usize {
        kernel.mem.read().entry_count()
    }

    #[test]
    fn a_session_that_minted_an_arena_frees_it_when_it_ends() {
        let kernel = program();
        arena_in(&kernel, Some("ana"));
        assert_eq!(arenas_held(&kernel), 1);
        kernel.free_session("ana");
        assert_eq!(arenas_held(&kernel), 0, "the arena outlived the session that minted it");
    }

    #[test]
    fn control_another_sessions_arena_and_a_program_owned_arena_survive_a_sessions_end() {
        let kernel = program();
        arena_in(&kernel, Some("ana"));
        arena_in(&kernel, Some("bo"));
        arena_in(&kernel, None);
        assert_eq!(arenas_held(&kernel), 3);
        kernel.free_session("ana");
        assert_eq!(arenas_held(&kernel), 2, "the end freed an arena another session or the program owns");
        kernel.free_session("bo");
        assert_eq!(arenas_held(&kernel), 1, "a session's end freed the program-owned arena");
    }

    /// A session trait whose `pulse` tick, in any state, sets `@entity.n`.
    fn beat_program() -> (Arc<RuntimeKernel>, Arc<InMemoryEntityCache>) {
        let schema = from_json_value(&json!({ "name": "beats", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [{ "name": "Beat", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }], "transitions": [
                    { "from": "idle", "to": "asking", "event": "ASK" }] },
                "ticks": [{ "name": "pulse", "interval": 100, "runsInBackground": true, "effects": [["set", "@entity.n", 1]] }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::clone(&store) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    /// Drives each owner message's dispatch to its end, answering row asks from the program's store.
    struct Drives {
        store: Arc<InMemoryEntityCache>,
        failures: orbital_core_base::sync::Mutex<Vec<String>>,
    }

    impl crate::kernel::owners::OwnerRunner for Drives {
        fn scope(&self, _: crate::kernel::process_drive::AskScopeOf<'_>) -> Box<dyn crate::kernel::process_drive::AskScope> {
            Box::new(StoreAnswers(self.store.clone()))
        }
        fn report(&self, _: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, result: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) {
            if let Err(error) = result {
                self.failures.lock().push(error.to_string());
            }
        }
        fn run_completion(&self, _: &RuntimeKernel, _: &crate::kernel::Turn<'_>, completion: crate::kernel::owners::OwnerCompletion, _: bool) {
            self.failures.lock().push(format!("no completion was asked for, got one for {}", completion.key));
        }
        fn completion_waits(&self, _: &str, _: &dyn Fn(&str) -> bool) -> bool {
            false
        }
    }

    fn serve(kernel: &Arc<RuntimeKernel>, store: &Arc<InMemoryEntityCache>) -> Arc<Drives> {
        let runner = Arc::new(Drives { store: Arc::clone(store), failures: orbital_core_base::sync::Mutex::new(Vec::new()) });
        let served: Arc<dyn crate::kernel::owners::OwnerRunner> = runner.clone();
        kernel.serve_owners(Arc::downgrade(&served));
        runner
    }

    fn beat_ask_in(kernel: &RuntimeKernel, session: &str) {
        let turn = kernel.host_turn(Some(session));
        turn.dispatch("Beat", None, "ASK", Value::Null).unwrap();
    }

    fn send_pulse_and_drain(kernel: &Arc<RuntimeKernel>, session: &str) {
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        let kept = kernel.program_turn().send_tick_rows("Beat", "pulse", Some(Arc::from(session)), vec![(singleton.clone(), singleton)], false);
        assert!(kept.is_empty(), "the session's scheduler, not the program kernel, owns its tick");
        until("the tick message drained", || !kernel.owner_work_in_flight());
    }

    /// The session's `Beat` state, and the `n` its tick sets.
    fn beat_in(kernel: &RuntimeKernel, session: &str) -> (Option<String>, Option<f64>) {
        let turn = kernel.host_turn(Some(session));
        let state = turn.get_state("Beat", None).map(|state| state.current_state);
        let n = turn.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").as_deref().and_then(Value::as_number);
        (state, n)
    }

    /// EXEC-DIST-9: a tick message for a session that ended before it drained is dropped, not stepped into state the
    /// session no longer has.
    #[test]
    fn a_tick_message_for_a_freed_session_recreates_nothing() {
        let (kernel, store) = beat_program();
        let runner = serve(&kernel, &store);
        beat_ask_in(&kernel, "ana");
        assert_eq!(beat_in(&kernel, "ana"), (Some("asking".to_string()), None));
        kernel.free_session("ana");
        until("the session's end ran", || !kernel.owner_work_in_flight());
        assert_eq!(beat_in(&kernel, "ana"), (None, None));
        send_pulse_and_drain(&kernel, "ana");
        assert_eq!(beat_in(&kernel, "ana"), (None, None), "the tick re-created the freed session's state");
        assert!(runner.failures.lock().is_empty(), "{:?}", runner.failures.lock());
    }

    /// Control: the same message for a session that has not ended steps it there.
    #[test]
    fn control_a_tick_message_for_a_live_session_steps_it() {
        let (kernel, store) = beat_program();
        let runner = serve(&kernel, &store);
        beat_ask_in(&kernel, "ben");
        assert_eq!(beat_in(&kernel, "ben"), (Some("asking".to_string()), None));
        send_pulse_and_drain(&kernel, "ben");
        until("the tick message stepped the session", || beat_in(&kernel, "ben").1 == Some(1.0));
        assert_eq!(beat_in(&kernel, "ben"), (Some("asking".to_string()), Some(1.0)), "the tick message never ran");
        assert!(runner.failures.lock().is_empty(), "{:?}", runner.failures.lock());
    }

    /// G-CROSS-686: a session its host freed with no stream open leaves no lifetime behind, and its mount revives it.
    #[test]
    fn a_session_its_host_freed_with_no_stream_open_leaves_no_lifetime_behind() {
        let kernel = program();
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount sets the session up"));
        ask_in(&kernel, "ana");
        assert_eq!(kernel.session_lives.life_count(), 1, "control: the mount made the session's lifetime");
        kernel.free_session("ana");
        assert_eq!(kernel.session_lives.life_count(), 0, "the ended session's lifetime was left behind");
        assert!(kernel.program_turn().admit_request(Some("ana"), false, false).is_err(), "a request to the ended session was admitted");
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount revives the session"));
        assert!(!kernel.session_ended("ana"));
        assert!(kernel.program_turn().admit_request(Some("ana"), false, false).is_ok(), "the revived session refused a request");
    }

    /// A session its host freed while one of its requests runs keeps its lifetime for that request, so a reviving mount's
    /// count stays whole, and drops it when the request ends.
    #[test]
    fn a_session_its_host_freed_while_a_request_runs_drops_its_lifetime_when_the_request_ends() {
        let kernel = program();
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount sets the session up"));
        let running = kernel.program_turn().admit_request(Some("ana"), false, false).expect("the live session admits a request");
        kernel.free_session("ana");
        assert_eq!(kernel.session_lives.life_count(), 1, "the running request's lifetime went with the session");
        drop(running);
        assert_eq!(kernel.session_lives.life_count(), 0, "the ended session's lifetime outlived its last request");
    }

    /// Control: a session freed by its host while its stream is open keeps its lifetime until that stream drops.
    #[test]
    fn control_a_session_its_host_freed_keeps_its_lifetime_while_its_stream_is_open() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        drop(kernel.program_turn().admit_request(Some("ana"), true, false).expect("a mount sets the session up"));
        kernel.free_session("ana");
        assert_eq!(kernel.session_lives.life_count(), 1, "the open stream's lifetime went with the session");
        drop(stream);
        assert_eq!(kernel.session_lives.life_count(), 0, "the dropped stream's lifetime was left behind");
    }

    struct HostWork {
        panics: bool,
        told: std::sync::atomic::AtomicUsize,
    }

    impl crate::kernel::session_life::SessionPending for HostWork {
        fn pending(&self, _: &str) -> bool {
            false
        }

        fn session_freed(&self, _: &str) {
            self.told.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(!self.panics, "the host's end step panics");
        }
    }

    fn freed_with_host_work(panics: bool) -> (Arc<RuntimeKernel>, Arc<HostWork>) {
        let kernel = program();
        let host = Arc::new(HostWork { panics, told: Default::default() });
        kernel.set_session_pending(Arc::clone(&host) as Arc<dyn crate::kernel::session_life::SessionPending>);
        ask_in(&kernel, "ana");
        kernel.free_session("ana");
        (kernel, host)
    }

    /// EXEC-DIST-9: a panic in one step of a session's end is contained, and the end still finishes.
    #[test]
    fn a_panicking_end_step_is_reported_and_the_rest_still_run() {
        let (kernel, host) = freed_with_host_work(true);
        assert_eq!(host.told.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tombstone(&kernel, "ana"), Some(vec!["Ask".to_string()]));
        assert!(!kernel.session_lives.end_asked("ana"), "the panic left the end unfinished");
        assert_eq!(kernel.armed_rows(), 0);
        assert_eq!(kernel.dispatches_crashed(), 1, "the contained panic was not reported");
        assert!(kernel.program_turn().admit_request(Some("ana"), false, false).is_err(), "a request to the ended session was admitted");
    }

    #[test]
    fn control_a_sound_end_tells_the_host_once() {
        let (kernel, host) = freed_with_host_work(false);
        assert_eq!(host.told.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tombstone(&kernel, "ana"), Some(vec!["Ask".to_string()]));
        assert_eq!(kernel.dispatches_crashed(), 0);
    }

    struct Unsettled(std::sync::atomic::AtomicBool);

    impl crate::kernel::session_life::SessionPending for Unsettled {
        fn pending(&self, _: &str) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn dropped_scratch(unsettled: bool) -> (Arc<RuntimeKernel>, Arc<Unsettled>, String) {
        let kernel = program();
        let host = Arc::new(Unsettled(unsettled.into()));
        kernel.set_session_pending(Arc::clone(&host) as Arc<dyn crate::kernel::session_life::SessionPending>);
        let scratch = kernel.enter_scratch_session();
        let id = scratch.scratch_id().expect("a scratch id").to_string();
        drop(scratch);
        (kernel, host, id)
    }

    #[test]
    fn q1_a_scratch_session_lives_until_the_work_it_started_settles() {
        let (kernel, host, id) = dropped_scratch(true);
        assert!(!kernel.session_ended(&id), "the scratch session went with its work still pending");
        host.0.store(false, std::sync::atomic::Ordering::SeqCst);
        kernel.free_quiet_sessions();
        assert!(kernel.session_ended(&id));
        assert_eq!(tombstone(&kernel, &id), None, "a scratch session leaves no ended mark");
        assert_eq!(kernel.session_lives.life_count(), 0);
    }

    #[test]
    fn control_q1_a_scratch_session_with_nothing_pending_ends_with_its_guard() {
        let (kernel, _host, id) = dropped_scratch(false);
        assert!(kernel.session_ended(&id));
        assert_eq!(kernel.session_lives.life_count(), 0);
    }

    fn sends_refused(kernel: &RuntimeKernel) -> Option<usize> {
        kernel.due_tick_tables().into_iter().find(|(name, _)| *name == "sendsRefused").map(|(_, count)| count)
    }

    /// EXEC-TICK-9: an armed event is off the table when it is mailed, so a full mailbox never drops it.
    #[test]
    fn an_armed_event_is_mailed_past_a_full_mailbox_while_a_row_tick_is_refused() {
        let (kernel, _store) = beat_program();
        let row = crate::process_result::RUNTIME_SINGLETON.to_string();
        let send = |tick: &str, rows: Vec<(String, String)>| {
            kernel.program_turn().send_tick_rows("Beat", tick, Some(Arc::from("ana")), rows, false);
        };
        for _ in 0..crate::kernel::owners::MAILBOX_BOUND {
            send("pulse", vec![(row.clone(), row.clone())]);
        }
        assert_eq!(sends_refused(&kernel), Some(0));
        let armed = crate::kernel::deadlines::DeadlineKey::Armed("WORK".into()).spelled();
        send(armed.as_str(), vec![("WORK".to_string(), String::new())]);
        assert_eq!(sends_refused(&kernel), Some(0), "the armed event was refused and lost");
        send("pulse", vec![(row.clone(), row.clone())]);
        assert_eq!(sends_refused(&kernel), Some(1), "control: ordinary mail is still bounded");
    }

    /// What a monitor of `Line#r9` holds after `tick` runs on that row.
    fn heard_after_row_tick(tick: &str) -> serde_json::Value {
        let sm = |transitions: serde_json::Value| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions });
        let schema = from_json_value(&json!({ "name": "row-tick-monitor", "typeContractVersion": 1,
            "osGrants": { "proc": [
                { "target": "lifecycle", "kinds": ["create", "drop"] },
                { "target": "mailbox", "kinds": ["post", "take", "hold", "release", "monitor"] }] },
            "orbitals": [{
                "name": "Shop",
                "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Desk", "linkedEntity": "Cart", "stateMachine": sm(json!([
                        { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["proc/submit", "@payload.cmds", { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                        { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }])) },
                    { "name": "Watch", "linkedEntity": "Cart",
                      "listens": [{ "event": "$PROC_DOWN", "triggers": "DOWN", "key": "@payload.id" }],
                      "stateMachine": sm(json!([
                        { "from": "idle", "to": "idle", "event": "MON", "effects": [["proc/submit", [{ "monitor": { "id": "Line#r9" } }], { "emit": { "success": "MONITORED", "failure": "MONITORED" } }]] },
                        { "from": "idle", "to": "idle", "event": "MONITORED" },
                        { "from": "idle", "to": "idle", "event": "DOWN" }])) },
                    { "name": "Line", "linkedEntity": "Cart",
                      "emits": [{ "event": "TALLY", "scope": "external", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                      "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                      "stateMachine": sm(json!([{ "from": "idle", "to": "idle", "event": "WORK" }])),
                      "ticks": [
                        { "name": "boom", "interval": 100, "effects": [["emit", "TALLY", { "n": "not a number" }]] },
                        { "name": "calm", "interval": 100, "effects": [["log", "tick"]] }] }
                ],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Watch" }, { "ref": "Line" }] }] }] }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(schema).unwrap();
        kernel.serve_here();
        let submit = |cmds: serde_json::Value| {
            kernel.program_turn().dispatch("Desk", None, "SUBMIT", from_json_value::<Value>(&json!({ "cmds": cmds })).unwrap()).unwrap();
            serde_json::to_value(&kernel.program_turn().snapshot_trait("Desk", None).entity).unwrap()["got"].clone()
        };
        submit(json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "create": { "kind": "row", "key": "Watch#w1" } }]));
        kernel.program_turn().dispatch("Watch", Some("w1"), "MON", Value::Null).unwrap();
        submit(json!([{ "hold": { "id": "Watch#w1" } }]));
        kernel.program_turn().send_tick_rows("Line", tick, None, vec![("r9".to_string(), "r9".to_string())], false);
        kernel.settle_host_work();
        submit(json!([{ "take": { "id": "Watch#w1" } }]))["value"]["answers"][0].clone()
    }

    #[test]
    fn a_failed_row_tick_tells_its_monitors() {
        let heard = heard_after_row_tick("boom");
        assert_eq!(heard["payload"]["reason"], json!("crashed"), "{heard}");
    }

    #[test]
    fn control_a_row_tick_that_ran_tells_no_monitor() {
        assert_eq!(heard_after_row_tick("calm"), serde_json::Value::Null);
    }

    /// Control: one free on the routine path marks the session ended with the traits it held, as the host's free does.
    #[test]
    fn control_one_quiet_free_marks_what_the_session_held() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        drop(stream);
        kernel.settle_host_work();
        assert_eq!(tombstone(&kernel, "ana"), Some(vec!["Ask".to_string()]));
    }
}
