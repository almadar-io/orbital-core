//! A client session's lifetime (EXEC-DIST-9). The kernel frees a session's states and frames once its live streams
//! have all dropped and nothing of its own runs or waits: no request it is serving, no work a host reports pending.
//! Hosts report only I/O facts (a stream opened or dropped, work outstanding); the kernel decides. A session whose
//! stream never opened is freed once it has been quiet for the expiry its host declared (owner 2026-11-28, G-CROSS-590).

use super::*;
use orbital_core_base::sync::Mutex;

/// Whether a host still has work in flight for a session (a keyed completion, a stream, a subscription of its own).
pub trait SessionPending: Send + Sync {
    fn pending(&self, session: &str) -> bool;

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

/// Every client session's lifetime, and what freeing one drops.
pub(super) struct SessionLives {
    lives: Mutex<HashMap<String, Life>>,
    unconnected_expiry_ms: RwLock<Option<i64>>,
    pending: RwLock<Option<Arc<dyn SessionPending>>>,
    guests: Arc<RwLock<HashMap<String, guests::GuestSession>>>,
    mounts: Arc<RwLock<mount_ledger::MountLedger>>,
    views: Arc<view_record::ViewRecords>,
    tables: dispatch_scope::SessionTables,
    ended: Arc<RwLock<HashMap<String, EndedSession>>>,
    /// Rows an ended session left waiting on a keyed ask, until the mount that revives it reads them.
    left_waiting: Mutex<HashSet<(String, String)>>,
    /// The program's kernel once a host serves its owners: a session's scheduler is found through it.
    program: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    /// Sessions whose end was asked for and has not run yet: its message waits for the session's scheduler's turn.
    ending: Mutex<HashSet<String>>,
    /// Who each thread's run steps as while the thread drives it (EXEC-FIELD-3).
    pub(super) run_identities: super::identity_session::RunIdentities,
    /// Who each keyed ask of a parked dispatch was made as, from its park to its resume (EXEC-FIELD-3).
    pub(super) ask_identities: super::identity_session::AskIdentities,
    /// The deferred asks a dropped parked dispatch ended, whose late answers are refused.
    pub(super) dropped_asks: super::identity_session::DroppedAsks,
}

impl SessionLives {
    pub(super) fn new(
        guests: Arc<RwLock<HashMap<String, guests::GuestSession>>>,
        mounts: Arc<RwLock<mount_ledger::MountLedger>>,
        views: Arc<view_record::ViewRecords>,
        tables: dispatch_scope::SessionTables,
        ended: Arc<RwLock<HashMap<String, EndedSession>>>,
        program: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    ) -> Self {
        Self { lives: Mutex::new(HashMap::new()), unconnected_expiry_ms: RwLock::new(None), pending: RwLock::new(None), guests, mounts, views, tables, ended, left_waiting: Mutex::new(HashSet::new()), program, ending: Mutex::new(HashSet::new()), run_identities: Arc::default(), ask_identities: Arc::default(), dropped_asks: Arc::default() }
    }

    /// Whether `session`'s end was asked for and has not run yet.
    pub(super) fn end_asked(&self, session: &str) -> bool {
        self.ending.lock().contains(session)
    }

    /// The sessions whose end was asked for and has not run yet.
    pub(super) fn ending_count(&self) -> usize {
        self.ending.lock().len()
    }

    /// The threads driving a run now, each holding its run's identity.
    pub(super) fn run_identity_count(&self) -> usize {
        self.run_identities.read().len()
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
        let asked = self.ending.lock().remove(session);
        if asked {
            self.free(session);
            if lives.get(session).is_some_and(Life::unheld) {
                lives.remove(session);
            }
        }
        asked
    }

    /// Free `session` and mark it ended: a request but a mount to it is refused until a mount revives it. A session
    /// freed again keeps every trait it held in its mark.
    pub(super) fn free(&self, session: &str) {
        self.guests.write().retain(|name, guest| {
            let ends = guest.opener_session.as_deref() == Some(session);
            if ends {
                guest.kernel.end_reply_waits(name);
            }
            !ends
        });
        let (mut held, waiting) = dispatch_scope::drop_session_instances(&self.tables, session);
        self.left_waiting.lock().extend(waiting);
        self.views.drop_session(session);
        self.mounts.write().release(session);
        let mut ended = self.ended.write();
        if let Some(before) = ended.get(session) {
            held.extend(before.iter().map(|name| name.to_string()));
        }
        ended.insert(session.to_string(), held.into_iter().map(String::into_boxed_str).collect());
        drop(ended);
        let pending = self.pending.read().clone();
        if let Some(pending) = pending {
            pending.session_freed(session);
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
        move |session: &str, life: &Life| {
            let ended = life.dropped || (!life.opened && expiry.is_some_and(|expiry| now.saturating_sub(life.idle_since_ms) >= expiry));
            ended && life.active == 0 && !pending.as_ref().is_some_and(|p| p.pending(session))
        }
    }

    /// Ask for the end of every quiet session (EXEC-DIST-9, EXEC-CONC-10): chosen and marked ending under the lives lock,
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
                return Err(SessionEnded { session: client.to_string(), never_mounted: true });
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
    }
}

/// A request's session as the kernel admits it (EXEC-DIST-9).
pub enum RequestSession {
    /// The program session: the request names no client.
    Program,
    /// A scratch session of its own, dropped when the guard drops (a client request naming no client).
    Scratch(SessionGuard),
    /// The client's session, held active while the request runs. `restored`: when the request is a mount reviving an
    /// ended session, the traits whose state that session held; the mount's carried copy restores only those.
    Client { active: SessionActive, restored: std::collections::BTreeSet<String> },
}

impl RuntimeKernel {
    /// The host's report of work in flight per session, read before a quiet session is freed.
    pub fn set_session_pending(&self, pending: Arc<dyn SessionPending>) {
        #[cfg(feature = "wire-drivers")]
        self.tls.set_host(Arc::clone(&pending));
        *self.session_lives.pending.write() = Some(pending);
    }

    /// `session` opened a live stream; the returned hold is the stream, and dropping it is its end.
    pub fn open_session_stream(&self, session: &str) -> SessionStream {
        let mut lives = self.session_lives.lives.lock();
        let life = lives.entry(session.to_string()).or_default();
        life.streams += 1;
        life.opened = true;
        life.dropped = false;
        SessionStream { lives: Arc::clone(&self.session_lives), session: session.to_string() }
    }

    /// Admit a request into its session (EXEC-DIST-9): a request naming `client` runs in that client's session, held
    /// active until the returned hold drops. `mounting` is [`Self::request_mounts`]: a mount sets the session up and
    /// revives an ended one; any other request to an ended session, or to one this kernel never set up, is refused.
    /// A request from a client (`wire`) naming none gets a scratch session; any other runs in the program session.
    pub fn admit_request(&self, client: Option<&str>, mounting: bool, wire: bool) -> Result<RequestSession, SessionEnded> {
        let Some(client) = client else {
            return Ok(if wire { RequestSession::Scratch(self.enter_scratch_session()) } else { RequestSession::Program });
        };
        if mounting && self.session_lives.end_asked(client) {
            self.end_session_by_message(client);
        }
        let restored = self.session_lives.admit(client, mounting)?;
        Ok(RequestSession::Client {
            active: SessionActive { lives: Arc::clone(&self.session_lives), session: client.to_string() },
            restored,
        })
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

    /// Ask for `session`'s end (EXEC-DIST-9); `false` when it ended here, with no owners served.
    pub(super) fn request_session_end(&self, session: &str) -> bool {
        self.session_lives.request_end(session)
    }

    /// Run `session`'s asked-for end in its scheduler's turn (EXEC-DIST-9): the message its mailbox holds, or a mount that
    /// must not overtake it. The turn is taken once no dispatch of the session waits on a call and the dispatch holding the
    /// lane has ended, so the session's dispatch in hand ends first.
    /// The end message `session`'s mailbox runs on this, its scheduler kernel: it takes the lane only if it is free now and
    /// no dispatch of the session waits on a call, else answers `false` and is sent again; it never waits on the lane.
    pub(super) fn end_session_now(&self, session: &str) -> bool {
        let Some(_turn) = self.lane.try_enter() else { return false };
        if self.session_waits_on_call(session) {
            return false;
        }
        if self.session_lives.end_asked_for(session) {
            self.forget_session_deadlines(session);
        }
        true
    }

    /// A host's thread waits for `session`'s asked-for end (P-058 L8, owner 2026-12-01): on a served kernel it is a message
    /// to the session's scheduler run after the end already queued, the caller waiting on its reply; in place where a
    /// viewer's dispatch would run in place, with no owners served, or when the message went unrun.
    pub(super) fn end_session_by_message(&self, session: &str) {
        if self.send_end_session_waited(session).is_some_and(|ended| ended.recv().is_ok()) {
            return;
        }
        self.end_session_in_turn(session);
    }

    pub(super) fn end_session_in_turn(&self, session: &str) {
        let owner = self.viewer_owner(session);
        let kernel = owner.as_deref().unwrap_or(self);
        let _turn = kernel.enter_lane_for(None, Some(session)).ok();
        if self.session_lives.end_asked_for(session) {
            self.forget_session_deadlines(session);
        }
    }
}

/// A request but a mount to a session that ended, or that this kernel never set up (EXEC-DIST-9, G-CROSS-706): both are
/// `SESSION_ENDED`; the text says which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEnded {
    pub session: String,
    pub never_mounted: bool,
}

impl SessionEnded {
    fn ended(session: &str) -> Self {
        Self { session: session.to_string(), never_mounted: false }
    }
}

impl std::fmt::Display for SessionEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.never_mounted {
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
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default()));
        kernel.register_schema(schema).unwrap();
        kernel
    }

    struct Idle;

    impl crate::kernel::owners::OwnerRunner for Idle {
        fn run_owned(&self, _: &RuntimeKernel, _: (&str, &str, &str), _: crate::resumable::Progress<crate::resumable::DispatchOutcomes>) {}
        fn run_completion(&self, _: &RuntimeKernel, _: crate::kernel::owners::OwnerCompletion, _: bool) {}
        fn completion_waits(&self, _: &str) -> bool {
            false
        }
        fn run_store_pass(&self, _: &RuntimeKernel, _: crate::resumable::Progress<crate::resumable::DispatchOutcomes>) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
            Ok(Default::default())
        }
        fn run_called(&self, _: &RuntimeKernel, _: crate::resumable::Progress<crate::resumable::DispatchOutcomes>, _: Option<&crate::kernel::owners::HostHandle>) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
            Ok(Default::default())
        }
    }

    fn ask_in(kernel: &RuntimeKernel, session: &str) {
        let _session = kernel.enter_session(session);
        kernel.dispatch("Ask", None, "ASK", Value::Null).unwrap();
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

    /// EXEC-CONC-10: a session whose stream drops while its scheduler holds its turn is freed in that turn, after it.
    #[test]
    fn a_quiet_session_is_freed_in_its_schedulers_turn() {
        let kernel = program();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Idle);
        kernel.serve_owners(Arc::downgrade(&runner));
        let stream = kernel.open_session_stream("ana");
        ask_in(&kernel, "ana");
        let owner = kernel.viewer_owner("ana").expect("a host serves the program's owners");
        let stepping = owner.lane.enter(None).unwrap();
        let freeing = std::thread::spawn(move || drop(stream));
        until("the stream's end neither waited for the owner's turn nor freed", || freeing.is_finished() || owner.lane.waiting() == 1);
        assert_eq!(kernel.armed_rows(), 1, "the quiet path freed the session while its scheduler held its turn");
        drop(stepping);
        until("the session's end ran in its scheduler's turn", || !kernel.owner_work_in_flight());
        freeing.join().unwrap();
        assert!(kernel.session_ended("ana"), "the session is freed once its scheduler's turn ends");
        assert_eq!(kernel.armed_rows(), 0);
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
            let _scratch = kernel.enter_scratch_session();
            kernel.dispatch("Ask", None, "ASK", Value::Null).unwrap();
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
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, Arc::clone(&store) as Arc<dyn EntitySource>, Default::default()));
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    /// Drives each owner message's dispatch to its end, answering row asks from the program's store.
    struct Drives {
        store: Arc<InMemoryEntityCache>,
        failures: orbital_core_base::sync::Mutex<Vec<String>>,
    }

    impl crate::kernel::owners::OwnerRunner for Drives {
        fn run_owned(&self, kernel: &RuntimeKernel, _: (&str, &str, &str), progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>) {
            let answer = |request: &crate::resumable::IoRequest| crate::resumable::BlockingHost { source: &*self.store, service: None, substrate: None }.answer(request);
            if let Err(error) = crate::resumable::drive_blocking(kernel, progress, &answer) {
                self.failures.lock().push(error.to_string());
            }
        }
        fn run_completion(&self, _: &RuntimeKernel, completion: crate::kernel::owners::OwnerCompletion, _: bool) {
            self.failures.lock().push(format!("no completion was asked for, got one for {}", completion.key));
        }
        fn completion_waits(&self, _: &str) -> bool {
            false
        }
        fn run_store_pass(&self, kernel: &RuntimeKernel, progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
            let answer = |request: &crate::resumable::IoRequest| crate::resumable::BlockingHost { source: &*self.store, service: None, substrate: None }.answer(request);
            crate::resumable::drive_blocking(kernel, progress, &answer)
        }
        fn run_called(&self, kernel: &RuntimeKernel, progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>, _: Option<&crate::kernel::owners::HostHandle>) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
            self.run_store_pass(kernel, progress)
        }
    }

    fn serve(kernel: &Arc<RuntimeKernel>, store: &Arc<InMemoryEntityCache>) -> Arc<Drives> {
        let runner = Arc::new(Drives { store: Arc::clone(store), failures: orbital_core_base::sync::Mutex::new(Vec::new()) });
        let served: Arc<dyn crate::kernel::owners::OwnerRunner> = runner.clone();
        kernel.serve_owners(Arc::downgrade(&served));
        runner
    }

    fn beat_ask_in(kernel: &RuntimeKernel, session: &str) {
        let _session = kernel.enter_session(session);
        kernel.dispatch("Beat", None, "ASK", Value::Null).unwrap();
    }

    fn send_pulse_and_drain(kernel: &Arc<RuntimeKernel>, session: &str) {
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        let kept = kernel.send_tick_rows("Beat", "pulse", Some(Arc::from(session)), vec![(singleton.clone(), singleton)]);
        assert!(kept.is_empty(), "the session's scheduler, not the program kernel, owns its tick");
        until("the tick message drained", || !kernel.owner_work_in_flight());
    }

    /// The session's `Beat` state, and the `n` its tick sets.
    fn beat_in(kernel: &RuntimeKernel, session: &str) -> (Option<String>, Option<f64>) {
        let _session = kernel.enter_session(session);
        let state = kernel.get_state("Beat", None).map(|state| state.current_state);
        let n = kernel.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").and_then(Value::as_number);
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
        assert_eq!(beat_in(&kernel, "ben"), (Some("asking".to_string()), Some(1.0)), "the tick message never ran");
        assert!(runner.failures.lock().is_empty(), "{:?}", runner.failures.lock());
    }

    /// G-CROSS-686: a session its host freed with no stream open leaves no lifetime behind, and its mount revives it.
    #[test]
    fn a_session_its_host_freed_with_no_stream_open_leaves_no_lifetime_behind() {
        let kernel = program();
        drop(kernel.admit_request(Some("ana"), true, false).expect("a mount sets the session up"));
        ask_in(&kernel, "ana");
        assert_eq!(kernel.session_lives.life_count(), 1, "control: the mount made the session's lifetime");
        kernel.free_session("ana");
        assert_eq!(kernel.session_lives.life_count(), 0, "the ended session's lifetime was left behind");
        assert!(kernel.admit_request(Some("ana"), false, false).is_err(), "a request to the ended session was admitted");
        drop(kernel.admit_request(Some("ana"), true, false).expect("a mount revives the session"));
        assert!(!kernel.session_ended("ana"));
        assert!(kernel.admit_request(Some("ana"), false, false).is_ok(), "the revived session refused a request");
    }

    /// A session its host freed while one of its requests runs keeps its lifetime for that request, so a reviving mount's
    /// count stays whole, and drops it when the request ends.
    #[test]
    fn a_session_its_host_freed_while_a_request_runs_drops_its_lifetime_when_the_request_ends() {
        let kernel = program();
        drop(kernel.admit_request(Some("ana"), true, false).expect("a mount sets the session up"));
        let running = kernel.admit_request(Some("ana"), false, false).expect("the live session admits a request");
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
        drop(kernel.admit_request(Some("ana"), true, false).expect("a mount sets the session up"));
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
