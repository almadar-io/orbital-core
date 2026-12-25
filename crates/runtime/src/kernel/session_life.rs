//! A client session's lifetime (EXEC-DIST-9). The kernel frees a session's states and frames once its live streams
//! have all dropped and nothing of its own runs or waits: no request it is serving, no work a host reports pending.
//! Hosts report only I/O facts (a stream opened or dropped, work outstanding); the kernel decides. A session whose
//! stream never opened is freed once it has been quiet for the expiry its host declared (owner 2026-11-28, G-CROSS-590).

use super::request::{Opened, RequestCaller, RequestFailure};
use super::*;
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
    active: usize,
    idle_since_ms: i64,
    admitted: bool,
    /// Moved on by every request admitted and every stream opened: a reading of "over and owed nothing" taken with the
    /// lives lock released is acted on only while this still reads the same.
    seq: u64,
}

impl Life {
    /// No open stream and no request holds this lifetime.
    fn unheld(&self) -> bool {
        self.streams == 0 && self.active == 0
    }

    /// The lifetime is over: no request holds it, and its streams have all dropped or it never opened one and has been
    /// idle past the host's `expiry`.
    fn over(&self, expiry: Option<i64>, now: i64) -> bool {
        self.active == 0 && (self.dropped || (!self.opened && expiry.is_some_and(|expiry| now.saturating_sub(self.idle_since_ms) >= expiry)))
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
    pending: super::handle_slot::HandleSlot<dyn SessionPending>,
    guests: Arc<RwLock<HashMap<String, guests::GuestSession>>>,
    mounts: Arc<RwLock<mount_ledger::MountLedger>>,
    views: Arc<view_record::ViewRecords>,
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
    /// The locale each session's last request entered, the one work that session starts with no request in hand (a tick, a
    /// completion, a repaint) reads when no `locale/set` bound one (G-CROSS-992).
    request_locales: Mutex<HashMap<String, Arc<str>>>,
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
    /// Delete the entity row of the keyed `(trait, row)` when no instance of the trait holds it now.
    fn delete_unheld(&self, records: &dispatch_scope::ProcessRecords, (trait_name, row): &(String, String)) {
        if row == RUNTIME_SINGLETON || !self.listeners.read().is_keyed(trait_name) {
            return;
        }
        if records.row_held_by_another_record(trait_name, row, None) {
            return;
        }
        let entity_type = self.definitions.read().get(trait_name).and_then(|def| def.linked_entity.clone()).unwrap_or_else(|| trait_name.clone());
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
        guests: Arc<RwLock<HashMap<String, guests::GuestSession>>>,
        mounts: Arc<RwLock<mount_ledger::MountLedger>>,
        views: Arc<view_record::ViewRecords>,
        tables: dispatch_scope::InstanceTables,
        ended: Arc<RwLock<HashMap<String, EndedSession>>>,
        program: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    ) -> Self {
        Self { lives: Mutex::new(HashMap::new()), busy_expired: std::sync::atomic::AtomicBool::new(false), unconnected_expiry_ms: RwLock::new(None), pending: Default::default(), guests, mounts, views, tables, rows: std::sync::OnceLock::new(), ended, ended_at: Mutex::new(HashMap::new()), ended_expiry_ms: RwLock::new(Some(DEFAULT_ENDED_SESSION_EXPIRY_MS)), dropped_scratch: Mutex::new(HashMap::new()), held_scratch: Mutex::new(Default::default()), request_locales: Mutex::new(HashMap::new()), left_waiting: Mutex::new(HashMap::new()), program, ending: Mutex::new(HashMap::new()), ask_identities: Arc::default(), ask_calls: Arc::default() }
    }

    /// Link guest `handle` to the process `owner` that opened it.
    pub(super) fn link_guest(&self, owner: &dispatch_scope::ProcessId, handle: &str) {
        self.tables.records.link_guest(owner, handle);
    }

    pub(super) fn unlink_guest(&self, owner: &dispatch_scope::ProcessId, handle: &str) {
        self.tables.records.unlink_guest(owner, handle);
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

    /// End every guest the process `owner` is linked to.
    pub(super) fn close_guests_of(&self, owner: dispatch_scope::ProcessRef<'_>) {
        let linked = self.tables.records.take_guest_links(owner);
        for name in linked {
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

    /// How many guest links every process holds.
    #[cfg(test)]
    pub(super) fn guest_link_count(&self) -> usize {
        self.tables.records.guest_link_count()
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

    pub(super) fn remember_request_locale(&self, session: &str, locale: &str) {
        let mut held = self.request_locales.lock();
        if held.get(session).is_none_or(|kept| &**kept != locale) {
            held.insert(session.to_string(), Arc::from(locale));
        }
    }

    pub(super) fn forget_request_locale(&self, session: &str) {
        self.request_locales.lock().remove(session);
    }

    pub(super) fn request_locale(&self, session: &str) -> Option<Arc<str>> {
        self.request_locales.lock().get(session).cloned()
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
                lives.remove(session);
                if let Some(kernel) = self.kernel() {
                    kernel.session_mailbox_ends(session);
                }
            }
            waiters
        };
        for waiter in waiters.into_iter().flatten().chain(then) {
            self.contain_end_step(session, "waiter", waiter);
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
        if !self.working()(session) {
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
        self.free_quiet_one(session);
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
        self.contain_end_step(session, "monitors", || {
            if let Some(kernel) = self.kernel() {
                kernel.notify_proc_down(&super::process::ProcessId::viewer(session), "ended", None);
            }
        });
        if let Some(kernel) = self.kernel() {
            // Under the lock a request is admitted under: a mount that revived the session since this end marked it took
            // the mark away and began the mailbox anew, which this end then leaves.
            let _lives = self.lives.lock();
            let revived = mark && !self.ended.read().contains_key(session);
            if !revived {
                kernel.session_mailbox_ends(session);
            }
        }
        self.request_locales.lock().remove(session);
        self.contain_end_step(session, "view record", || self.views.drop_process(&key));
        let now = self.kernel().map_or_else(orbital_core_base::time_util::now_millis_f64, |kernel| kernel.clock_now());
        let dropped = dispatch_scope::drop_session_instances(&self.tables, &key, now, |step, work| {
            self.contain_end_step(session, step, work);
        });
        self.contain_end_step(session, "live order", || {
            if let Some(kernel) = self.kernel() {
                kernel.live_order.lock().remove(session);
            }
        });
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

    /// Whether every live stream `session` opened has dropped: its tab is gone.
    pub(super) fn streams_dropped(&self, session: &str) -> bool {
        self.lives.lock().get(session).is_some_and(|life| life.dropped)
    }

    /// Work `session` was owed ended, or its own process came to rest: a session whose lifetime is over and that is
    /// owed nothing else ends now, with no timer.
    pub(super) fn owed_work_ended(&self, session: &str) {
        self.free_quiet_one(session);
    }

    /// Ask for `session`'s end if its lifetime is over and nothing is owed to it (EXEC-DIST-9, EXEC-CONC-11). Read under
    /// the lives lock, asked for its owed work with that lock released (a mailbox's lock is never taken under it), then
    /// marked ending under the lives lock only if no request was admitted and no stream opened in between: such a
    /// request keeps the session, and its own end looks again. Called off every mailbox lock.
    fn free_quiet_one(&self, session: &str) {
        let expiry = *self.unconnected_expiry_ms.read();
        let now = orbital_core_base::time_util::now_millis();
        let read = self.lives.lock().get(session).filter(|life| life.over(expiry, now)).map(|life| life.seq);
        let Some(seq) = read else { return };
        if self.working()(session) {
            return;
        }
        {
            let mut lives = self.lives.lock();
            if !lives.get(session).is_some_and(|life| life.seq == seq && life.over(expiry, now)) {
                return;
            }
            lives.remove(session);
            self.ending.lock().entry(session.to_string()).or_insert(None);
        }
        // A dropped scratch session is nobody's to address: its end is the kernel's own step and is taken here, as it
        // is where its guard drops with nothing owed ([`Self::end_scratch`]), on every host alike.
        if self.held_scratch.lock().contains(session) {
            return self.end_asked_for(session, None);
        }
        self.request_end(session);
    }

    /// Whether work of a session's own has not settled: what its host reports pending, a guest it opened that works,
    /// or mail for one of its owners.
    fn working(&self) -> impl Fn(&str) -> bool + '_ {
        let pending = self.pending.get();
        let kernel = self.kernel();
        move |session: &str| {
            pending.as_ref().is_some_and(|p| p.pending(session))
                || kernel.as_ref().is_some_and(|kernel| kernel.session_owes(session))
                || self.guests.read().values().any(|guest| guest.opener_session.as_deref() == Some(session) && guest.kernel.work_in_flight())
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
        let Some(expiry) = *self.unconnected_expiry_ms.read() else { return (now, Vec::new()) };
        let unconnected: Vec<(String, i64)> =
            self.lives.lock().iter().filter(|(_, life)| !life.opened && !life.dropped && life.active == 0).map(|(session, life)| (session.clone(), life.idle_since_ms.saturating_add(expiry))).collect();
        // A session past its expiry is asked for its owed work with the lives lock released.
        let working = self.working();
        let mut busy = false;
        let waits = unconnected
            .into_iter()
            .filter(|(session, at)| {
                let names = *at > now || !working(session);
                busy |= !names;
                names
            })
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
        let Some(expiry) = *self.unconnected_expiry_ms.read() else { return false };
        let now = orbital_core_base::time_util::now_millis();
        self.lives.lock().get(session).is_some_and(|life| !life.opened && !life.dropped && life.active == 0 && now.saturating_sub(life.idle_since_ms) >= expiry)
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
        let expiry = *self.unconnected_expiry_ms.read();
        let now = orbital_core_base::time_util::now_millis();
        let lapsed: Vec<String> = self.lives.lock().iter().filter(|(_, life)| life.over(expiry, now)).map(|(session, _)| session.clone()).collect();
        for session in lapsed {
            self.free_quiet_one(&session);
        }
    }

    /// Admit one request into `client`'s session, atomically with freeing: a mount sets the session up, and revives an
    /// ended one, answering the traits whose state it held when it ended. Any other request is `Err` for an ended
    /// session and for one this kernel never set up (G-CROSS-706), and makes nothing for it.
    fn admit(&self, client: &str, mounting: bool) -> Result<std::collections::BTreeSet<String>, SessionEnded> {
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
            if !mounting && !lives.get(client).is_some_and(|life| life.admitted) {
                return Err(SessionEnded { session: client.to_string(), never_mounted: true, reserved: false });
            }
            Default::default()
        };
        let life = lives.entry(client.to_string()).or_default();
        // The session's process begins here: at its first request, and again when a mount revives it after an end.
        let set_up = revived || !life.admitted;
        life.admitted = true;
        life.active += 1;
        life.seq += 1;
        // Under the lock its end reads, so an end running beside this request cannot take the mailbox this one begins.
        if set_up {
            let dropped = life.dropped;
            if let Some(kernel) = self.kernel() {
                kernel.session_mailbox_begins(client, dropped);
            }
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
        {
            let mut lives = self.lives.lives.lock();
            if let Some(life) = lives.get_mut(&self.session) {
                life.streams = life.streams.saturating_sub(1);
                life.dropped = life.streams == 0;
                // Beside the fact it mirrors, under the same lock: whoever lets the session's last hold go reads it.
                if let Some(kernel) = self.lives.kernel() {
                    kernel.session_wants_end(&self.session, life.dropped);
                }
            }
        }
        // Set, then read: a hold let go before the mark did not look.
        self.lives.free_quiet_one(&self.session);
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
                    lives.remove(&self.session);
                    // The lifetime of an ended session goes here: so does a mailbox a mount began for it meanwhile.
                    if let Some(kernel) = self.lives.kernel() {
                        kernel.session_mailbox_ends(&self.session);
                    }
                }
            }
        }
        self.lives.free_quiet_one(&self.session);
        // A session gone quiet moves the clock's next wake to its expiry.
        if self.lives.unconnected_expiry_ms.read().is_some() {
            if let Some(kernel) = self.lives.kernel() {
                kernel.wake_moved();
            }
        }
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

    /// `session` opened a live stream; the returned hold is the stream, and dropping it is its end.
    pub fn open_session_stream(&self, session: &str) -> SessionStream {
        self.bind_session_ends();
        let mut lives = self.session_lives.lives.lock();
        let begins = !lives.contains_key(session);
        let life = lives.entry(session.to_string()).or_default();
        life.streams += 1;
        life.opened = true;
        life.dropped = false;
        life.seq += 1;
        // A session's process begins with its life record, whichever door makes it: work owed to it is counted from here.
        if begins {
            self.session_mailbox_begins(session, false);
        } else {
            self.session_wants_end(session, false);
        }
        SessionStream { lives: Arc::clone(&self.session_lives), session: session.to_string() }
    }

    /// How long a session whose live stream never opened may stay quiet before it is freed (EXEC-DIST-9). The host
    /// declares it; `None`, the default, never frees such a session.
    pub fn set_unconnected_session_expiry(&self, expiry: Option<std::time::Duration>) {
        *self.session_lives.unconnected_expiry_ms.write() = expiry.map(|expiry| i64::try_from(expiry.as_millis()).unwrap_or(i64::MAX));
        self.free_quiet_sessions();
    }

    /// How long an ended session's mark is kept (K4, G-ORBITAL-CORE-081): the longest a client may be away and still
    /// revive its session. The default is [`DEFAULT_ENDED_SESSION_EXPIRY_MS`], in force on every kernel with no host call; a host declares another, and `None` keeps every mark.
    pub fn set_ended_session_expiry(&self, expiry: Option<std::time::Duration>) {
        *self.session_lives.ended_expiry_ms.write() = expiry.map(|expiry| i64::try_from(expiry.as_millis()).unwrap_or(i64::MAX));
        self.session_lives.prune_ended();
    }

    /// Free every quiet session whose streams have dropped or whose unconnected expiry passed: a host calls it when
    /// work it reported pending ends, and on each tick pass.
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

    /// [`crate::kernel::Turn::open_request`] in the program's turn, once no asked-for end of the session a mounting
    /// `request` names is pending (EXEC-CONC-9a): `then` hears the opened request or its refusal, `SESSION_ENDED` when
    /// that end did not run.
    pub fn open_request_later(
        self: &Arc<Self>,
        orbital: String,
        request: EventRequest,
        caller: RequestCaller,
        op: Option<super::OpId>,
        then: Box<dyn FnOnce(Result<Opened, RequestFailure>) + Send>,
    ) {
        let mounting = request.client_id.clone().filter(|_| Self::request_mounts(&request));
        let kernel = Arc::clone(self);
        let open: Box<dyn FnOnce(bool) + Send> = Box::new(move |ended| match request.client_id.as_deref() {
            Some(client) if !ended => then(Err(SessionEnded::ended(client).into())),
            _ => {
                let turn = kernel.program_turn();
                let _op = op.map(|op| turn.enter_op(op));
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
        let restored = self.kernel().session_lives.admit(client, mounting)?;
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
        if self.owner_index().is_some()
            || super::scheduler::on_scheduler_thread()
            || self.answered().is_some_and(|answering| answering.parked())
            || self.mailbox().is_some()
            || self.on_seam()
            || self.inside_unit()
        {
            return None;
        }
        self.kernel().post_end_session(session, self.thread_op())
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
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default());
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
        // An asked-for end already refuses the session, so `session_ended` holds before it runs: the mark shows it ran.
        assert!(tombstone(&kernel, "ana").is_none(), "the end ran on the dropping thread");
        assert!(kernel.session_lives.end_asked("ana"), "control: the end is asked for and still to run");
        assert!(wakes.load(std::sync::atomic::Ordering::SeqCst) > 0, "the host was not told");
        kernel.settle_host_work();
        assert!(tombstone(&kernel, "ana").is_some(), "the host's drain ran the end");
        assert!(!kernel.session_lives.end_asked("ana"));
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
        assert_eq!(kernel.live_order.lock().len(), 2, "control: each session has an entry while it lives");
        drop(stream);
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"));
        assert!(!kernel.live_order.lock().contains_key("ana"));
        assert!(kernel.live_order.lock().contains_key("ben"), "control: another session keeps its entry");
        drop(other);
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
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::clone(&store) as Arc<dyn EntitySource>, Default::default());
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
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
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
