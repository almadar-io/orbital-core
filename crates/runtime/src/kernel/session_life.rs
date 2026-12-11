//! A client session's lifetime (EXEC-DIST-9). The kernel frees a session's states and frames once its live streams
//! have all dropped and nothing of its own runs or waits: no request it is serving, no work a host reports pending.
//! Hosts report only I/O facts (a stream opened or dropped, work outstanding); the kernel decides. A session whose
//! stream never opened is freed once it has been quiet for the expiry its host declared (owner 2026-11-28, G-CROSS-590).

use super::*;
use orbital_core_base::sync::Mutex;

/// Whether a host still has work in flight for a session (a keyed completion, a stream, a subscription of its own).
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
}

impl Life {
    /// No open stream and no request holds this lifetime.
    fn unheld(&self) -> bool {
        self.streams == 0 && self.active == 0
    }
}

/// What a session's end needs to delete the entity rows of the keyed rows only it held.
pub(super) struct RowEntities {
    source: Arc<dyn crate::entity_source::EntitySource>,
    listeners: super::program_snapshot::TableView<crate::listener::ListenerTable>,
    definitions: super::program_snapshot::TableView<HashMap<String, Arc<TraitDefinition>>>,
}

/// Every client session's lifetime, and what freeing one drops.
pub(super) struct SessionLives {
    lives: Mutex<HashMap<String, Life>>,
    unconnected_expiry_ms: RwLock<Option<i64>>,
    pending: RwLock<Option<Arc<dyn SessionPending>>>,
    guests: Arc<RwLock<HashMap<String, guests::GuestSession>>>,
    mounts: Arc<RwLock<mount_ledger::MountLedger>>,
    views: Arc<view_record::ViewRecords>,
    tables: dispatch_scope::InstanceTables,
    rows: std::sync::OnceLock<RowEntities>,
    ended: Arc<RwLock<HashMap<String, EndedSession>>>,
    /// Rows an ended session left waiting on a keyed ask, until the mount that revives it reads them.
    left_waiting: Mutex<HashSet<(String, String)>>,
    /// The program's kernel once a host serves its owners: a session's scheduler is found through it.
    program: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    /// Sessions whose end was asked for and has not run yet: its message waits for the session's scheduler's turn.
    ending: Mutex<HashSet<String>>,
    /// Who each keyed ask of a parked dispatch was made as, from its park to its resume (EXEC-FIELD-3).
    pub(super) ask_identities: super::identity_session::AskIdentities,
    /// The deferred asks a dropped parked dispatch ended, whose late answers are refused.
    pub(super) ask_calls: super::identity_session::AskCalls,
}

/// One drop step of a session's end, a panic in it logged and contained so the steps after it still run (EXEC-DIST-9).
fn contain_end_step<R>(session: &str, step: &str, work: impl FnOnce() -> R) -> Option<R> {
    match super::owners::contained(work) {
        Ok(done) => Some(done),
        Err(cause) => {
            tracing::error!(session, step, cause = %cause, "kernel: a step of a session's end panicked; the rest of the end went on");
            None
        }
    }
}

impl RowEntities {
    /// Delete the entity row of each keyed `(trait, row)` that no instance of the trait holds now.
    fn delete_unheld(&self, records: &dispatch_scope::ProcessRecords, rows: &[(String, String)]) {
        for (trait_name, row) in rows {
            if row == RUNTIME_SINGLETON || !self.listeners.read().is_keyed(trait_name) {
                continue;
            }
            if records.row_held_by_another_record(trait_name, row, None) {
                continue;
            }
            let entity_type = self.definitions.read().get(trait_name).and_then(|def| def.linked_entity.clone()).unwrap_or_else(|| trait_name.clone());
            if let Err(error) = self.source.delete(&entity_type, row) {
                tracing::warn!(trait_name, row, error, "kernel: a keyed row's entity row could not be deleted when its last session ended");
            }
        }
    }
}

impl SessionLives {
    pub(super) fn new(
        guests: Arc<RwLock<HashMap<String, guests::GuestSession>>>,
        mounts: Arc<RwLock<mount_ledger::MountLedger>>,
        views: Arc<view_record::ViewRecords>,
        tables: dispatch_scope::InstanceTables,
        ended: Arc<RwLock<HashMap<String, EndedSession>>>,
        program: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    ) -> Self {
        Self { lives: Mutex::new(HashMap::new()), unconnected_expiry_ms: RwLock::new(None), pending: RwLock::new(None), guests, mounts, views, tables, rows: std::sync::OnceLock::new(), ended, left_waiting: Mutex::new(HashSet::new()), program, ending: Mutex::new(HashSet::new()), ask_identities: Arc::default(), ask_calls: Arc::default() }
    }

    /// Link guest `handle` to the process that opened it; a program-wide guest (`None`) is linked to the program.
    pub(super) fn link_guest(&self, opener: Option<&str>, handle: &str) {
        if let Some(owner) = Self::owner(opener) {
            self.tables.records.link_guest(&owner, handle);
        }
    }

    pub(super) fn unlink_guest(&self, opener: Option<&str>, handle: &str) {
        if let Some(owner) = Self::owner(opener) {
            self.tables.records.unlink_guest(&owner, handle);
        }
    }

    fn owner(opener: Option<&str>) -> Option<dispatch_scope::ProcessKey> {
        SessionKey::of(opener).ok().map(|session| dispatch_scope::ProcessKey::from(&session))
    }

    /// How many guest links every process holds.
    #[cfg(test)]
    pub(super) fn guest_link_count(&self) -> usize {
        self.tables.records.guest_link_count()
    }

    /// Whether `session`'s end was asked for and has not finished running.
    pub(super) fn end_asked(&self, session: &str) -> bool {
        self.ending.lock().contains(session)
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
        self.ending.lock().insert(session.to_string());
        let program = self.program.read().as_ref().and_then(std::sync::Weak::upgrade);
        if program.is_some_and(|program| program.send_end_session(session)) {
            return true;
        }
        self.end_asked_for(session);
        false
    }

    /// End `session` if its end is still asked for, under the lives lock so a request is admitted before or after it. Its
    /// lifetime goes with it unless an open stream or a request of it must still find it; the last of those drops it.
    fn end_asked_for(&self, session: &str) -> bool {
        let mut lives = self.lives.lock();
        let asked = self.ending.lock().contains(session);
        if asked {
            self.free(session);
            self.ending.lock().remove(session);
            if lives.get(session).is_some_and(Life::unheld) {
                lives.remove(session);
            }
        }
        asked
    }

    /// Free `session` and mark it ended: a request but a mount to it is refused until a mount revives it. A session
    /// freed again keeps every trait it held in its mark.
    pub(super) fn free(&self, session: &str) {
        self.end(session, true);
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
        // Ended first, so a message checked from here on is dropped rather than stepped into what goes next.
        if mark {
            self.ended.write().entry(session.to_string()).or_default();
        }
        contain_end_step(session, "guests", || {
            let linked = self.tables.records.take_guest_links(dispatch_scope::KeyRef::of(&key));
            for name in linked {
                let closed = self.guests.write().remove(&name);
                if let Some(guest) = closed {
                    #[cfg(feature = "wire-drivers")]
                    let host = self.program.read().as_ref().and_then(std::sync::Weak::upgrade).and_then(|kernel| kernel.tls.host_handle());
                    #[cfg(not(feature = "wire-drivers"))]
                    let host = None;
                    super::guests::end_guest_process(&name, &guest, host);
                }
            }
        });
        contain_end_step(session, "view record", || self.views.drop_process(&key));
        contain_end_step(session, "renders", || self.tables.renders.write().drop_process(&key));
        let now = self.program.read().as_ref().and_then(std::sync::Weak::upgrade).map_or_else(orbital_core_base::time_util::now_millis_f64, |kernel| kernel.clock_now());
        let dropped = contain_end_step(session, "instances", || dispatch_scope::drop_session_instances(&self.tables, &key, now)).unwrap_or_default();
        contain_end_step(session, "mounts", || self.mounts.write().release(&key));
        let closed_devices = contain_end_step(session, "arenas and gpu devices", || {
            self.program.read().as_ref().and_then(std::sync::Weak::upgrade).map_or_else(Vec::new, |kernel| {
                kernel.end_session_mem(session);
                kernel.end_session_gpu(session)
            })
        })
        .unwrap_or_default();
        if let Some(rows) = self.rows.get() {
            contain_end_step(session, "entity rows", || rows.delete_unheld(&self.tables.records, &dropped.rows));
        }
        if mark {
            contain_end_step(session, "ended mark", || {
                self.left_waiting.lock().extend(dropped.waiting);
                let mut held = dropped.held;
                let mut ended = self.ended.write();
                if let Some(before) = ended.get(session) {
                    held.extend(before.iter().map(|name| name.to_string()));
                }
                ended.insert(session.to_string(), held.into_iter().map(String::into_boxed_str).collect());
            });
        }
        contain_end_step(session, "dropped asks", || self.ask_calls.release_session(session));
        let pending = self.pending.read().clone();
        if let Some(pending) = pending {
            contain_end_step(session, "host gpu devices", || {
                for device in closed_devices {
                    if let Some(Err(error)) = pending.close_gpu_device(device) {
                        tracing::warn!(session, device, error = %error.message, "the host could not close a gpu device the kernel ended");
                    }
                }
            });
            contain_end_step(session, "host work", || pending.session_freed(session));
        }
    }

    pub(super) fn life_count(&self) -> usize {
        self.lives.lock().len()
    }

    pub(super) fn left_waiting_count(&self) -> usize {
        self.left_waiting.lock().len()
    }

    pub(super) fn pending_tables(&self) -> Vec<(&'static str, usize)> {
        let pending = self.pending.read().clone();
        pending.map(|pending| pending.tables()).unwrap_or_default()
    }

    /// Whether an ended session left `row` waiting on a keyed ask; read once, by the mount that revives it.
    pub(super) fn take_left_waiting(&self, row: &(String, String)) -> bool {
        self.left_waiting.lock().remove(row)
    }

    /// Whether every live stream `session` opened has dropped: its tab is gone.
    pub(super) fn streams_dropped(&self, session: &str) -> bool {
        self.lives.lock().get(session).is_some_and(|life| life.dropped)
    }

    /// Whether a session is quiet now: its streams have all dropped, or it never opened one and has been quiet past the
    /// host's expiry, and nothing of its own runs or is pending.
    fn quiet_now(&self) -> impl Fn(&str, &Life) -> bool {
        let pending = self.pending.read().clone();
        let expiry = *self.unconnected_expiry_ms.read();
        let now = orbital_core_base::time_util::now_millis();
        let guest_busy: std::collections::HashSet<String> = self
            .guests
            .read()
            .values()
            .filter(|guest| guest.kernel.work_in_flight())
            .filter_map(|guest| guest.opener_session.clone())
            .collect();
        let mailed: std::collections::HashSet<String> = self
            .program
            .read()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .map(|kernel| kernel.sessions_with_owner_mail())
            .unwrap_or_default();
        move |session: &str, life: &Life| {
            let ended = life.dropped || (!life.opened && expiry.is_some_and(|expiry| now.saturating_sub(life.idle_since_ms) >= expiry));
            ended && life.active == 0 && !pending.as_ref().is_some_and(|p| p.pending(session)) && !guest_busy.contains(session) && !mailed.contains(session)
        }
    }

    /// How many milliseconds until the first stream-less session's declared expiry passes; `None` with no expiry declared
    /// or no such session. The kernel's clock wakes then to free it (EXEC-DIST-9).
    pub(super) fn next_expiry_in_ms(&self) -> Option<u64> {
        let expiry = (*self.unconnected_expiry_ms.read())?;
        let now = orbital_core_base::time_util::now_millis();
        self.lives
            .lock()
            .values()
            .filter(|life| !life.opened && !life.dropped && life.active == 0)
            .map(|life| u64::try_from(life.idle_since_ms.saturating_add(expiry).saturating_sub(now)).unwrap_or(0))
            .min()
    }

    /// Ask for the end of every quiet session (EXEC-DIST-9, EXEC-CONC-11): chosen and marked ending under the lives lock,
    /// so a request is admitted either before (it keeps the session) or after (it is refused), never between. Each end is
    /// a message to its session's scheduler; the thread that noticed the quiet waits on nothing.
    fn free_quiet(&self) {
        let quiet: Vec<String> = {
            let quiet = self.quiet_now();
            let mut lives = self.lives.lock();
            let chosen: Vec<String> = lives.iter().filter(|(session, life)| quiet(session.as_str(), *life)).map(|(session, _)| session.clone()).collect();
            let mut ending = self.ending.lock();
            for session in &chosen {
                lives.remove(session);
                ending.insert(session.clone());
            }
            chosen
        };
        for session in quiet {
            self.request_end(&session);
        }
    }

    /// Admit one request into `client`'s session, atomically with freeing: a mount sets the session up, and revives an
    /// ended one, answering the traits whose state it held when it ended. Any other request is `Err` for an ended
    /// session and for one this kernel never set up (G-CROSS-706), and makes nothing for it.
    fn admit(&self, client: &str, mounting: bool) -> Result<std::collections::BTreeSet<String>, SessionEnded> {
        let mut lives = self.lives.lock();
        if !mounting && self.end_asked(client) {
            return Err(SessionEnded::ended(client));
        }
        let restored = if self.ended.read().contains_key(client) {
            if !mounting {
                return Err(SessionEnded::ended(client));
            }
            let ended = self.ended.write().remove(client).unwrap_or_default();
            ended.iter().map(|name| name.to_string()).collect()
        } else {
            if !mounting && !lives.get(client).is_some_and(|life| life.admitted) {
                return Err(SessionEnded { session: client.to_string(), never_mounted: true, reserved: false });
            }
            Default::default()
        };
        let life = lives.entry(client.to_string()).or_default();
        life.admitted = true;
        life.active += 1;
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
        if let Some(life) = self.lives.lives.lock().get_mut(&self.session) {
            life.streams = life.streams.saturating_sub(1);
            life.dropped = life.streams == 0;
        }
        self.lives.free_quiet();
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
                }
            }
        }
        self.lives.free_quiet();
        // A session gone quiet moves the clock's next wake to its expiry.
        if self.lives.unconnected_expiry_ms.read().is_some() {
            if let Some(kernel) = self.lives.program.read().as_ref().and_then(std::sync::Weak::upgrade) {
                kernel.wake_moved();
            }
        }
    }
}

/// A request's session as the kernel admits it (EXEC-DIST-9).
pub enum RequestSession {
    /// The program session: the request names no client.
    Program,
    /// A scratch session of its own, dropped when the guard drops (a client request naming no client).
    Scratch(SessionEntry),
    /// The client's session, held active while the request runs. `restored`: when the request is a mount reviving an
    /// ended session, the traits whose state that session held; the mount's carried copy restores only those.
    Client { active: SessionActive, restored: std::collections::BTreeSet<String> },
}

impl RuntimeKernel {
    /// Hand the session lives what an end needs from this kernel; the first kernel to ask binds it.
    pub(super) fn bind_session_ends(&self) {
        self.session_lives.rows.get_or_init(|| RowEntities {
            source: Arc::clone(&self.entity_source),
            listeners: super::program_snapshot::TableView::of(&self.registry.program, |p| &p.listeners),
            definitions: super::program_snapshot::TableView::of(&self.registry.program, |p| &p.trait_definitions),
        });
    }

    /// The host's report of work in flight per session, read before a quiet session is freed.
    pub fn set_session_pending(&self, pending: Arc<dyn SessionPending>) {
        #[cfg(feature = "wire-drivers")]
        self.tls.set_host(Arc::clone(&pending));
        *self.session_lives.pending.write() = Some(pending);
    }

    /// `session` opened a live stream; the returned hold is the stream, and dropping it is its end.
    pub fn open_session_stream(&self, session: &str) -> SessionStream {
        self.bind_session_ends();
        let mut lives = self.session_lives.lives.lock();
        let life = lives.entry(session.to_string()).or_default();
        life.streams += 1;
        life.opened = true;
        life.dropped = false;
        SessionStream { lives: Arc::clone(&self.session_lives), session: session.to_string() }
    }

    /// How long a session whose live stream never opened may stay quiet before it is freed (EXEC-DIST-9). The host
    /// declares it; `None`, the default, never frees such a session.
    pub fn set_unconnected_session_expiry(&self, expiry: Option<std::time::Duration>) {
        *self.session_lives.unconnected_expiry_ms.write() = expiry.map(|expiry| i64::try_from(expiry.as_millis()).unwrap_or(i64::MAX));
        self.session_lives.free_quiet();
    }

    /// Free every quiet session whose streams have dropped or whose unconnected expiry passed: a host calls it when
    /// work it reported pending ends, and on each tick pass.
    pub fn free_quiet_sessions(&self) {
        self.session_lives.free_quiet();
    }

    /// Whether this kernel's host reports a finite ask in flight ([`SessionPending::work_in_flight`]).
    pub fn work_in_flight(&self) -> bool {
        self.session_lives.pending.read().as_ref().is_some_and(|pending| pending.work_in_flight())
    }

    /// Ask for `session`'s end (EXEC-DIST-9); `false` when it ended here, its host no longer serving the kernel.
    pub(super) fn request_session_end(&self, session: &str) -> bool {
        self.session_lives.request_end(session)
    }

    /// Run `session`'s asked-for end in its scheduler's turn (EXEC-DIST-9): the message its mailbox holds, or a mount that
    /// must not overtake it. The turn is taken once no dispatch of the session waits on a call, so the session's
    /// dispatch in hand ends first.
    /// The end message `session`'s mailbox runs on this, its scheduler kernel: it runs only if no dispatch of the session
    /// waits on a call, else answers `false` and is sent again; it never waits.
    pub(super) fn end_session_now(&self, session: &str) -> bool {
        self.bind_session_ends();
        if self.session_waits_on_call(session) {
            return false;
        }
        self.session_lives.end_asked_for(session);
        true
    }
}

impl crate::kernel::Turn<'_> {
    /// Admit a request into its session (EXEC-DIST-19): a request naming `client` runs in that client's session, held
    /// active until the returned hold drops. `mounting` is [`Self::request_mounts`]: a mount sets the session up and
    /// revives an ended one; any other request to an ended session, or to one this kernel never set up, is refused.
    /// A request from a client (`wire`) naming none gets a scratch session; any other runs in the program session.
    pub fn admit_request(&self, client: Option<&str>, mounting: bool, wire: bool) -> Result<RequestSession, SessionEnded> {
        self.bind_session_ends();
        let Some(client) = client else {
            return Ok(if wire { RequestSession::Scratch(self.enter_scratch_session()) } else { RequestSession::Program });
        };
        if let Err(reserved) = SessionKey::viewer(client) {
            return Err(SessionEnded::reserved(&reserved));
        }
        if mounting && self.session_lives.end_asked(client) && !self.end_session_by_message(client) {
            return Err(SessionEnded::ended(client));
        }
        let restored = self.session_lives.admit(client, mounting)?;
        Ok(RequestSession::Client {
            active: SessionActive { lives: Arc::clone(&self.session_lives), session: client.to_string() },
            restored,
        })
    }

    /// A host's thread waits for `session`'s asked-for end (P-058 L8, owner 2026-12-01): on a served kernel it is a message
    /// to the session's scheduler run after the end already queued, the caller waiting on its reply. Answers whether the end has run: a thread running a step on the session's kernel cannot wait
    /// for a turn that needs it, so the end stays queued, nothing blocks, and the caller is refused.
    pub(super) fn end_session_by_message(&self, session: &str) -> bool {
        match self.send_end_session_waited(session) {
            Some(ended) => {
                let waited = super::owners::OwnerPool::wait_in_place(Some(&*self.owners), "a session's asked-for end", || ended.ready(), || ended.wait_landed());
                if let Err(down) = waited.map_err(|refused| super::call::Down::Refused(refused.to_string())).and_then(|()| ended.wait()) {
                    tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, session, down = %down, "a session's asked-for end did not run");
                }
            }
            None => {}
        }
        !self.session_lives.end_asked(session)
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
                "ticks": [{ "name": "late", "interval": 100, "runsInBackground": true, "appliesTo": ["asking"], "afterEntryMs": 60000, "effects": [] }] }] }] }))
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
        fn run_completion(&self, _: &RuntimeKernel, _: crate::kernel::owners::OwnerCompletion, _: bool) {}
        fn completion_waits(&self, _: &str, _: &dyn Fn(&str) -> bool) -> bool {
            false
        }
    }

    /// Answers a dispatch's row asks from `store`.
    struct StoreAnswers(Arc<InMemoryEntityCache>);

    impl crate::kernel::process_drive::AskScope for StoreAnswers {
        fn answer(&self, _: &RuntimeKernel, request: &crate::resumable::IoRequest) -> crate::resumable::IoAnswer {
            crate::resumable::BlockingHost { source: &*self.0 as &dyn EntitySource, service: None, substrate: None }.answer(request)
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
        let stepping = {
            let _on = kernel.in_mailbox_of(owner);
            kernel.hold_session_turn(Some("ana")).expect("a session's process holds its session's turn")
        };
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
        let on = kernel.in_mailbox_of(owner);
        let parked = kernel.hold_session_turn(Some("ana")).expect("a session's process holds its session's turn");
        let turn = kernel.program_turn();
        let stepping = turn.enter_unit(Arc::new(crate::kernel::viewer_dispatch::RunContext::default()));
        kernel.free_session("ana");
        assert_eq!(kernel.queued_session_ends("ana"), vec![false], "the end is queued behind the session's parked message");
        assert!(turn.admit_request(Some("ana"), true, true).is_err(), "the mount ran past the queued end");
        assert_eq!(kernel.queued_session_ends("ana"), vec![false], "the refused mount dropped or ran the queued end");
        drop(stepping);
        drop(parked);
        drop(on);
        until("the queued end ran in its scheduler's turn", || !kernel.owner_work_in_flight() && kernel.queued_session_ends("ana").is_empty());
        assert!(kernel.program_turn().admit_request(Some("ana"), true, true).is_ok(), "the mount after the end was refused");
    }

    /// Control: with no owners served, the stream's end frees its quiet session at once.
    #[test]
    fn control_a_quiet_session_with_no_owners_is_freed_when_its_stream_drops() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        drop(stream);
        assert!(kernel.session_ended("ana"));
    }

    /// A session freed on the routine path leaves no armed deadline row behind (EXEC-DIST-9, EXEC-TICK-9).
    #[test]
    fn a_quiet_session_leaves_no_armed_deadline() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        assert_eq!(kernel.armed_rows(), 1, "the session armed its row");
        drop(stream);
        assert!(kernel.session_ended("ana"));
        assert_eq!(kernel.armed_rows(), 0, "the freed session's deadline row is still armed");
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
        fn run_completion(&self, _: &RuntimeKernel, completion: crate::kernel::owners::OwnerCompletion, _: bool) {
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
        let n = turn.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").and_then(Value::as_number);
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

    /// Control: one free on the routine path marks the session ended with the traits it held, as the host's free does.
    #[test]
    fn control_one_quiet_free_marks_what_the_session_held() {
        let kernel = program();
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        drop(stream);
        assert_eq!(tombstone(&kernel, "ana"), Some(vec!["Ask".to_string()]));
    }
}
