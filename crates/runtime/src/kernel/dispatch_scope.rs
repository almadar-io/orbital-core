//! Dispatch-scoped state: the stamp, i18n and entropy, and the session and locale guards.

use super::*;

/// Clears the dispatch stamp when the outermost entry that set it returns (or unwinds).
pub(super) struct DispatchStamp {
    pub(super) scratch: Option<Arc<run_scratch::RunScratch>>,
    pub(super) now: f64,
}

#[derive(Debug, Default, Clone)]
pub(super) struct KernelI18n {
    pub(super) viewer: Option<String>,
}

/// A `prob/*` seed source asking the kernel's host for four journaled random bytes.
pub(super) fn entropy_from(io: IoPort) -> EntropySource {
    EntropySource::new(move || {
        let raw = io.random(4)?;
        let bytes: [u8; 4] = raw.as_slice().try_into().map_err(|_| {
            format!(
                "prob/*: the host answered {} entropy bytes, not 4",
                raw.len()
            )
        })?;
        Ok(u32::from_le_bytes(bytes))
    })
}

/// The sealed-output boundary of a dispatch: an operator that draws entropy runs on entropy the kernel draws fresh and
/// never journals, and the port journals only its output.
pub(super) fn sealed_from(io: IoPort) -> SealedOutputs {
    SealedOutputs::new(move |op, args, compute| io.sealed(op, args, compute))
}

pub(super) use orbital_core_base::session_key::{escape_key_part, push_key_part, split_held_key, unescape_key_part, SessionKey, SESSION_SEPARATOR};

/// A session as the kernel's tables key it. A reserved id is refused at admission and in `program/step`, so one here
/// came past both: it is logged and no table is read or written for it.
pub(super) fn table_key(session: Option<&str>) -> Option<SessionKey> {
    match SessionKey::of(session) {
        Ok(key) => Some(key),
        Err(reserved) => {
            tracing::error!(session = %reserved.0, "kernel: a reserved session id reached a session table; no record is read or written for it");
            None
        }
    }
}

/// [`table_key`] of a viewer's id already held shared: no copy.
pub(super) fn table_key_shared(viewer: Arc<str>) -> Option<SessionKey> {
    match SessionKey::viewer_shared(viewer) {
        Ok(key) => Some(key),
        Err(reserved) => {
            tracing::error!(session = %reserved.0, "kernel: a reserved session id reached a session table; no record is read or written for it");
            None
        }
    }
}

/// What a trait was composed with: the payload of its composer's step, and where that payload is declared to hold rows.
#[derive(Clone, Default)]
pub(super) struct Composed {
    pub(super) payload: Value,
    pub(super) rows: Option<Arc<[super::row_gate::RowSite]>>,
}

/// The record that holds what is kept of one instance: a session's, the scheduled row's own, or a store call's frame.
pub(super) enum Holder {
    Session(SessionKey),
    Row(Arc<str>),
    StoreCall,
}

impl Holder {
    pub(super) fn at<'a>(&'a self, row: &'a str) -> ProcessRef<'a> {
        match self {
            Holder::Session(session) => ProcessRef::of(session),
            Holder::Row(owner) => ProcessRef::Row(owner, row),
            Holder::StoreCall => ProcessRef::StoreCall(row),
        }
    }

    /// The process whose record this is, for the instance `row`.
    pub(super) fn process(&self, row: &str) -> ProcessId {
        match self {
            Holder::Session(session) => ProcessId::from(session),
            Holder::Row(owner) => ProcessId::Row(Arc::clone(owner), Arc::from(row)),
            Holder::StoreCall => ProcessId::store_call(row),
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// Whether `trait_name`, or a trait that composes it, was composed over a payload that holds rows some viewer may be
    /// refused: in this session, or for the scheduled row `row` in the row's record.
    pub(super) fn composed_over_judged_rows(&self, trait_name: &str, row: Option<&str>) -> bool {
        let program = self.program();
        let judged = |record: &ProcessState| {
            !record.composed.is_empty()
                && std::iter::once(trait_name)
                    .chain(program.embed_index.ancestors(trait_name).iter().map(String::as_str))
                    .any(|name| record.composed.get(name).is_some_and(|composed| self.kernel().any_judged(&composed.rows)))
        };
        let records = &self.kernel().records;
        let of_the_row = row.and_then(|row| self.composed_holder(trait_name, row).and_then(|holder| records.read_at(holder.at(row), &judged))).unwrap_or(false);
        of_the_row || self.session_key().is_some_and(|key| records.read(&key, &judged).unwrap_or(false))
    }

    /// This thread's session as the tables key it.
    pub(super) fn session_key(&self) -> Option<SessionKey> {
        table_key(self.thread_session().as_deref())
    }

    /// The record holding the frames and carried row of `trait_name`'s instance `row`: the one that holds its state
    /// ([`Self::with_row_process`]).
    pub(super) fn instance_holder(&self, trait_name: &str, row: &str) -> Option<Holder> {
        self.with_row_process(trait_name, row, |process| match process {
            ProcessRef::Program => Some(Holder::Session(SessionKey::Program)),
            ProcessRef::Session(viewer) | ProcessRef::Part(viewer, _) => table_key(Some(viewer)).map(Holder::Session),
            ProcessRef::Row(..) if self.kernel().a_scheduled_row(trait_name, row) => Some(Holder::Row(self.kernel().row_owner(trait_name))),
            // An unplaced keyed row's frames stay where the writers that name no instance put them (the client fold).
            ProcessRef::Row(..) => self.session_key().map(Holder::Session),
            ProcessRef::StoreCall(_) => Some(Holder::StoreCall),
            ProcessRef::Driver(_) => None,
        })
        .flatten()
    }

    /// Where the composed payload of `trait_name`'s instance `row` is: the instance's own record when that is a scheduled
    /// row's or a store call's, else its composer's session's.
    fn composed_holder(&self, trait_name: &str, row: &str) -> Option<Holder> {
        match self.instance_holder(trait_name, row)? {
            Holder::Session(_) => self.session_key().map(Holder::Session),
            own => Some(own),
        }
    }

    /// The payload `trait_name`'s instance `row` was last composed with.
    pub(super) fn composed_of(&self, trait_name: &str, row: &str) -> Option<Composed> {
        self.kernel().records.composed(self.composed_holder(trait_name, row)?.at(row), trait_name)
    }

    /// The payload `trait_name` was last composed with in this thread's session, for a read that names no one instance.
    pub(super) fn session_composed_of(&self, trait_name: &str) -> Option<Composed> {
        self.kernel().records.composed(&self.session_key()?, trait_name)
    }

    /// Whether this thread's session holds a composed payload for `trait_name`, for a read that names no one instance.
    pub(super) fn session_has_composed(&self, trait_name: &str) -> bool {
        self.session_key().is_some_and(|key| self.kernel().records.has_composed(&key, trait_name))
    }

    pub(super) fn set_composed(&self, trait_name: &str, row: &str, payload: Option<Composed>) {
        if let Some(holder) = self.composed_holder(trait_name, row) {
            self.kernel().records.set_composed(holder.at(row), trait_name, payload);
        }
    }
}

pub(super) use super::process::{ProcessId, ProcessRef};

/// What a store ask's frame keeps beside what every process holds.
#[derive(Default)]
pub(super) struct FrameLife {
    /// Whether the ask's frame is still the one a driver answers; false once the ask ended, while deferred asks of its
    /// instances wait on the host.
    pub(super) open: bool,
    /// The traits whose instances the frame holds under its key.
    pub(super) held: Vec<String>,
}

pub(super) use super::armed_table::TickKey;

/// What one process owns, as one value: dropping it drops all of it (EXEC-DIST-9).
#[derive(Default)]
pub(super) struct ProcessState {
    /// The traits awaiting their lifecycle event and the deliveries held for them.
    pub(super) mount: super::SessionMount,
    /// Deliveries postponed for an instance, by `(trait, row)` (EXEC-QUEUE-14), each as its sender's message: its context,
    /// and a ticket of its delivery chain, open while it waits (EXEC-INBOUND-1).
    pub(super) postponed: HashMap<(String, String), VecDeque<Box<super::owners::SentUnit>>>,
    /// Keyed asks a row's step deferred and the host has not completed, by `(trait, row)`.
    pub(super) deferred_asks: HashMap<(String, String), Vec<super::keyed_rows::DeferredAsk>>,
    /// Trait frames (`(set @entity.X)` writes), keyed `(frame key, row id)`: a `[shared]` entity's frame is
    /// `$shared::<Entity>` for every trait bound to it, any other trait's is its own name (Runtime Spec Clause 2.3).
    /// `@entity` is the row with the frame over it.
    pub(super) frames: super::frame_table::FrameTable,
    /// Frame slot -> the id of the row a carried row named: that trait reads that row under its frame, not the
    /// dispatch's address (G-CROSS-256).
    pub(super) carried_rows: orbital_core_base::collections::HashMap<super::frame_table::FrameSlot, String>,
    /// What each rendered instance's `@entity` was read from at the last repaint check, by trait then entity id: its
    /// frame versions, its store row and the frame epoch.
    pub(super) repaint_seen: HashMap<String, HashMap<String, super::repaint::Seen>>,
    /// Keyed rows dropped and not yet reported to the session's client, as frame keys.
    pub(super) removed_rows: Vec<String>,
    /// Trait -> the payload its composer last composed it with: what its own `@callsitePayload` reads.
    pub(super) composed: HashMap<String, Composed>,
    /// Mem ids a step of this process minted and did not commit, kept for its replay.
    pub(super) mem_spare: HashMap<String, std::collections::VecDeque<i64>>,
    /// Each row as the store last answered a save this session's work made, by `(entity, instance row, id)`: a copy of
    /// an earlier answer never replaces it.
    pub(super) saved_rows: HashMap<(String, String, String), Value>,
    /// A store call's life; empty for every other process.
    pub(super) frame: FrameLife,
    /// The trait instances this process owns, by `(trait, row)`: no session is part of a key, the record is the owner.
    pub(super) states: StateMachineManager,
    /// What the process last rendered, freed with it.
    pub(super) renders: crate::render_store::ProcessRenders,
    /// Render writes other processes sent this one, in the order made, not yet made in `renders`.
    pub(super) render_mail: Vec<crate::render_store::RenderWrite>,
    /// A session's client view: the frames last sent and their version (K5).
    pub(super) view: super::view_record::ProcessView,
    /// A session's pushes of watched rows that wait on a judgement.
    pub(super) waiting_pushes: super::live::WaitingPushes,
    /// Set, under the record's lock, by the removal that took it out of the table: a writer that found the record
    /// before then looks it up again.
    gone: bool,
    /// Counts up over the records made: of two records of one name, the later has the higher.
    life: u64,
    /// How many steps this process ran (EXEC-CONC-1a).
    steps: u64,
    /// Which of the [`FactIndex`] sets this record is in, as last written (bit 0 asks, 1 instances).
    indexed: u8,
}

/// What a session tells other processes of itself, as it last stood: a value they read without its record.
#[derive(Clone, Default)]
pub(super) struct Published {
    /// Who the session is now, once it took part in the identity effects (EXEC-IDENTITY-1).
    pub(super) identity: Option<super::identity_session::IdentityBinding>,
    /// The identity entity's write count the row in `identity` was read at; past it the row is not held. `None` for a row
    /// a server named to this client kernel, which only that server replaces (EXEC-IDENTITY-4).
    identity_row_at: Option<u32>,
    /// The theme key `theme/set` bound (G-CROSS-395).
    pub(super) theme: Option<Arc<str>>,
    /// The locale `locale/set` bound (G-CROSS-941).
    pub(super) locale: Option<Arc<str>>,
    /// The locale a session's last request entered: what work it starts with no request in hand (a tick, a completion, a
    /// repaint) reads when no `locale/set` bound one (G-CROSS-992).
    request_locale: Option<Arc<str>>,
    /// The page the session opened by its last route mount (EXEC-DIST-15).
    pub(super) page: Option<SessionPage>,
}

/// One process's record behind its own lock, and what it publishes, which is written under that lock.
#[derive(Default)]
struct ProcessSlot {
    state: RwLock<ProcessState>,
    published: RwLock<Option<Arc<Published>>>,
    /// The state each instance of this process is in: written by the process as it writes its record, read by every other.
    states: RwLock<PublishedStates>,
}

/// State names by trait, then row.
type PublishedStates = HashMap<String, HashMap<String, String>>;

fn publish_state(published: &RwLock<PublishedStates>, trait_name: &str, row: Option<&str>, now: Option<&str>) {
    let Some(row) = row else { return };
    let mut states = published.write();
    let Some(now) = now else {
        if let Some(rows) = states.get_mut(trait_name) {
            rows.remove(row);
        }
        return;
    };
    match states.get_mut(trait_name).and_then(|rows| rows.get_mut(row)) {
        Some(held) if held == now => {}
        Some(held) => {
            held.clear();
            held.push_str(now);
        }
        None => {
            states.entry(trait_name.to_string()).or_default().insert(row.to_string(), now.to_string());
        }
    }
}

type Slot = Arc<ProcessSlot>;

/// Every process's record by its key.
///
/// Lock order: the table lock first, then at most one record's lock, then a published value's. A closure runs under its record's lock and never
/// calls back into the table. The table lock is held only to find, insert or remove a record, or to walk it one record
/// at a time, so two processes' commits never wait on each other. The live window table is locked before the table and
/// never under a record's lock.
#[derive(Default)]
pub(super) struct ProcessRecords {
    records: RwLock<hashbrown::HashMap<ProcessId, Slot>>,
    /// Each client session's numbered live frames, by session id, outside the records: the session's stream door and the
    /// publish path write them, its end takes them (EXEC-DIST-9). Whether a session exists is not read from it.
    live_windows: RwLock<HashMap<String, orbital_core_base::sync::Mutex<super::LiveFrames>>>,
    /// The live frames of an ended session that were not yet sent, by client, with the kernel clock (ms) at its end: kept
    /// for the declared reconnect window, then dropped (EXEC-DIST-9, `KernelConfig::live_reconnect_window_ms`).
    ended_live: super::rare::Rare<HashMap<String, (super::LiveFrames, f64)>>,
    /// Each session's push order by frame version (EXEC-DIST-9), beside its window and outside its record: publishers
    /// other than the session's turn write it, under the session's own lock.
    live_orders: RwLock<HashMap<String, orbital_core_base::sync::Mutex<super::live::SessionOrder>>>,
    /// Bumped when something every frame reads changes (the registered entity defaults): a record not made yet reads it too.
    frame_epoch: std::sync::atomic::AtomicU64,
    /// The [`ProcessState::life`] of the last record made.
    lives: std::sync::atomic::AtomicU64,
    /// How many times the persistent `[identity]` entity was written: a row read before the last one is not held by a
    /// session. 32 bits, so a run's note of it fits in `RunIdentity`'s padding.
    identity_writes: std::sync::atomic::AtomicU32,
    /// The armed deadline rows, by process. Lock order: the table, a record, then this.
    pub(super) armed: super::armed_table::ArmedTable,
    /// The processes whose record holds each fact the whole-table reads look for. Written under the record's lock, after
    /// it; a reader copies it out before it locks a record.
    facts: RwLock<FactIndex>,
    /// The keys each process's completions are held behind; its own lock, never a record's.
    pub(super) open_keys: super::keyed_parks::OpenKeys,
    /// The saved-row notices sibling row processes have not read yet.
    pub(super) row_notices: super::keyed_parks::RowNotices,
    /// Told of each instance's change of state ([`Self::change_state`]).
    state_entries: super::deadlines::StateEntries,
    /// The guests the kernel holds, each naming its owner: a process that owns one is not idle.
    guests: Arc<super::guests::GuestTable>,
    /// How many records a whole-table read (a cancel of keys, an instance listing or drop) locked.
    #[cfg(test)]
    fact_visits: std::sync::atomic::AtomicUsize,
}

const HOLDS_ASKS: u8 = 1;
const HOLDS_INSTANCES: u8 = 2;

/// The processes whose record holds deferred asks or trait instances, each with that record's life.
#[derive(Default)]
struct FactIndex {
    asks: hashbrown::HashMap<ProcessId, u64>,
    instances: hashbrown::HashMap<ProcessId, u64>,
}

impl ProcessRecords {
    /// Empty records that tell `state_entries` of each instance's change of state.
    pub(super) fn noting(state_entries: super::deadlines::StateEntries, guests: Arc<super::guests::GuestTable>) -> Self {
        Self { state_entries, guests, ..Self::default() }
    }

    /// `f` over `states`, which may change only `trait_name`'s instance `row`: a step, a replayed or undone one, a reset,
    /// a creation, a restore and a removal all change a state here, so an entry into a state a tick runs in is noted
    /// whatever made it. `ticks` is read before the record is locked.
    fn change_state<R>(&self, ticks: &super::deadlines::StateTicks, published: &RwLock<PublishedStates>, states: &mut StateMachineManager, trait_name: &str, row: Option<&str>, f: impl FnOnce(&mut StateMachineManager) -> R) -> R {
        let ticked = ticks.names(trait_name);
        let from = if ticked { states.get_state(trait_name, row).map(|state| state.current_state.clone()) } else { None };
        let answer = f(states);
        let to = states.get_state(trait_name, row).map(|state| state.current_state.as_str());
        publish_state(published, trait_name, row, to);
        if ticked {
            self.state_entries.note(ticks, trait_name, from.as_deref(), to);
        }
        answer
    }

    /// The state `trait_name`'s instance `row` is in, as the process `process` names last wrote it; no record is locked.
    pub(super) fn published_state(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) -> Option<String> {
        self.with_published_state(process, trait_name, row, str::to_string)
    }

    /// [`Self::published_state`] read in place, with no copy; `read` takes no lock.
    pub(super) fn with_published_state<R>(&self, process: ProcessRef<'_>, trait_name: &str, row: &str, read: impl FnOnce(&str) -> R) -> Option<R> {
        let slot = self.slot(&process)?;
        let states = slot.states.read();
        let answer = states.get(trait_name).and_then(|rows| rows.get(row)).map(|state| read(state));
        answer
    }

    /// Brings the fact index in line with `record`, which the caller holds the lock of; the index is touched only when a
    /// fact appeared or went.
    fn reindex(&self, key: ProcessRef<'_>, record: &mut ProcessState) {
        let key = key.record();
        let now = if record.deferred_asks.is_empty() { 0 } else { HOLDS_ASKS }
            | if record.states.instances().next().is_some() { HOLDS_INSTANCES } else { 0 };
        if now == record.indexed {
            return;
        }
        let Some(process) = key.owned() else { return };
        let mut guard = self.facts.write();
        let facts = &mut *guard;
        for (bit, held) in [(HOLDS_ASKS, &mut facts.asks), (HOLDS_INSTANCES, &mut facts.instances)] {
            if held.get(&key).is_some_and(|life| *life > record.life) {
                continue;
            }
            if now & bit != 0 {
                held.insert(process.clone(), record.life);
            } else {
                held.remove(&key);
            }
        }
        record.indexed = now;
    }

    fn unindex_facts(&self, key: &ProcessRef<'_>, life: u64) {
        let mut guard = self.facts.write();
        let facts = &mut *guard;
        for held in [&mut facts.asks, &mut facts.instances] {
            if held.get(key).is_some_and(|of| *of <= life) {
                held.remove(key);
            }
        }
    }

    fn holders(&self, pick: impl FnOnce(&FactIndex) -> &hashbrown::HashMap<ProcessId, u64>) -> Vec<ProcessId> {
        pick(&self.facts.read()).keys().cloned().collect()
    }

    #[cfg(test)]
    fn visit_fact_holder(&self) {
        self.fact_visits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(super) fn rows_read(&self) -> usize {
        self.fact_visits.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(super) fn mark_all_frames(&self) {
        self.frame_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) fn frame_epoch(&self) -> u64 {
        self.frame_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(super) fn note_identity_write(&self) {
        self.identity_writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) fn identity_writes(&self) -> u32 {
        self.identity_writes.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(super) fn read<R>(&self, session: &SessionKey, f: impl FnOnce(&ProcessState) -> R) -> Option<R> {
        self.read_at(ProcessRef::of(session), f)
    }

    /// `f` over the record of the process `key` names; `None` when it has none.
    pub(super) fn read_at<R>(&self, key: ProcessRef<'_>, f: impl FnOnce(&ProcessState) -> R) -> Option<R> {
        let slot = self.slot(&key)?;
        let record = slot.state.read();
        if record.gone {
            return None;
        }
        Some(f(&record))
    }

    fn slot(&self, key: &ProcessRef<'_>) -> Option<Slot> {
        self.records.read().get(&key.record()).cloned()
    }

    fn slot_or_insert(&self, key: &ProcessId) -> Slot {
        if let Some(slot) = self.slot(&key.borrowed()) {
            return slot;
        }
        let made = || Arc::new(ProcessSlot { state: RwLock::new(ProcessState { life: self.lives.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1, ..Default::default() }), ..Default::default() });
        let own = key.borrowed().record().owned().unwrap_or_else(|| key.clone());
        self.records.write().entry(own).or_insert_with(made).clone()
    }

    /// Takes the record `key` names out of the table when `spent` holds of it, decided under the record's lock.
    fn remove_if(&self, key: ProcessRef<'_>, spent: impl Fn(&ProcessState) -> bool) {
        let key = key.record();
        if !self.read_at(key, &spent).unwrap_or(false) {
            return;
        }
        let mut records = self.records.write();
        let Some(slot) = records.get(&key).cloned() else { return };
        let mut record = slot.state.write();
        if spent(&record) {
            record.gone = true;
            self.armed.forget(&key, record.life);
            self.unindex_facts(&key, record.life);
            drop(record);
            records.remove(&key);
            // A settled frame is over, keys and all; a keyed row's record only went idle.
            if matches!(key, ProcessRef::StoreCall(_)) {
                self.open_keys.forget(&key);
            }
        }
    }

    /// [`Self::read`] for a process with no record yet: `f` sees a record that holds nothing.
    pub(super) fn read_or_empty<'a, R>(&self, key: impl Into<ProcessRef<'a>>, f: impl FnOnce(&ProcessState) -> R) -> R {
        let Some(slot) = self.slot(&key.into()) else { return f(&ProcessState::default()) };
        let record = slot.state.read();
        if record.gone {
            drop(record);
            return f(&ProcessState::default());
        }
        f(&record)
    }

    /// The key of every record; no record is read.
    pub(super) fn keys(&self) -> Vec<ProcessId> {
        self.records.read().keys().cloned().collect()
    }

    /// `f` for every record, with its key.
    pub(super) fn each(&self, mut f: impl FnMut(&ProcessId, &ProcessState)) {
        for (key, slot) in self.records.read().iter() {
            f(key, &slot.state.read());
        }
    }

    /// The key of the record it wrote; `None` when the session already held `locale`.
    pub(super) fn remember_request_locale(&self, session: &str, locale: &str) -> Option<SessionKey> {
        if self.published_at(ProcessRef::Session(session)).is_some_and(|published| published.request_locale.as_deref() == Some(locale)) {
            return None;
        }
        let key = table_key(Some(session))?;
        self.publish(&key, |published| Arc::make_mut(published.get_or_insert_with(Default::default)).request_locale = Some(Arc::from(locale)));
        Some(key)
    }

    pub(super) fn forget_request_locale(&self, session: &str) {
        self.republish(ProcessRef::Session(session), |published| {
            if let Some(now) = published.as_mut().filter(|now| now.request_locale.is_some()) {
                Arc::make_mut(now).request_locale = None;
            }
        });
    }

    pub(super) fn request_locale(&self, session: &str) -> Option<Arc<str>> {
        self.published_at(ProcessRef::Session(session))?.request_locale.clone()
    }

    /// Takes away the record work that outlived `session`'s end wrote for it, whatever it holds: the end harvested its own.
    pub(super) fn drop_ended(&self, session: &SessionKey, still_ended: impl Fn() -> bool) {
        self.remove_if(ProcessRef::of(session), |_| still_ended());
    }

    /// Takes away a record a late write made for an ended session. One still holding what the end harvests stays.
    pub(super) fn forget_ended(&self, session: &SessionKey, still_ended: impl Fn() -> bool) {
        let process = ProcessRef::of(session);
        // Asked again under the record's lock: a mount may have revived the session and written since.
        self.remove_if(process, |record| still_ended() && self.idle(&process, record));
    }

    /// `f` over the push order of `session`; with `make` one is made when it has none.
    pub(super) fn with_live_order<R>(&self, session: &str, make: bool, f: impl FnOnce(&mut super::live::SessionOrder) -> R) -> Option<R> {
        if let Some(order) = self.live_orders.read().get(session) {
            return Some(f(&mut order.lock()));
        }
        make.then(|| f(&mut self.live_orders.write().entry(session.to_string()).or_default().lock()))
    }

    pub(super) fn drop_live_order(&self, session: &str) {
        self.live_orders.write().remove(session);
    }

    #[cfg(test)]
    pub(super) fn live_order_sessions(&self) -> std::collections::BTreeSet<String> {
        self.live_orders.read().keys().cloned().collect()
    }

    pub(super) fn write<R>(&self, session: &SessionKey, f: impl FnOnce(&mut ProcessState) -> R) -> R {
        self.write_key(&ProcessId::from(session), f)
    }

    /// `f` over the record of the process `key` names, made when it has none.
    fn write_key<R>(&self, key: &ProcessId, f: impl FnOnce(&mut ProcessState) -> R) -> R {
        self.write_slot(key, |record, _| f(record))
    }

    /// [`Self::write_key`] with the record's published states, for a write that changes one.
    fn write_slot<R>(&self, key: &ProcessId, f: impl FnOnce(&mut ProcessState, &RwLock<PublishedStates>) -> R) -> R {
        loop {
            let slot = self.slot_or_insert(key);
            let mut record = slot.state.write();
            if !record.gone {
                let answer = f(&mut record, &slot.states);
                self.reindex(key.borrowed(), &mut record);
                return answer;
            }
        }
    }

    /// `f` over the record of the process `key` names when it has one: a process with none gets none made.
    pub(super) fn write_existing<R>(&self, key: ProcessRef<'_>, f: impl FnOnce(&mut ProcessState) -> R) -> Option<R> {
        self.write_existing_slot(key, |record, _| f(record))
    }

    fn write_existing_slot<R>(&self, key: ProcessRef<'_>, f: impl FnOnce(&mut ProcessState, &RwLock<PublishedStates>) -> R) -> Option<R> {
        loop {
            let slot = self.slot(&key)?;
            let mut record = slot.state.write();
            if !record.gone {
                let answer = f(&mut record, &slot.states);
                self.reindex(key, &mut record);
                return Some(answer);
            }
        }
    }

    /// Records `page` as the page `session` opened.
    pub(super) fn set_page(&self, session: &SessionKey, page: SessionPage) {
        self.publish(session, |published| Arc::make_mut(published.get_or_insert_with(Default::default)).page = Some(page));
    }

    /// What `session` publishes now; its record is not locked.
    pub(super) fn published(&self, session: &SessionKey) -> Option<Arc<Published>> {
        self.published_at(ProcessRef::of(session))
    }

    fn published_at(&self, key: ProcessRef<'_>) -> Option<Arc<Published>> {
        let slot = self.slot(&key)?;
        let published = slot.published.read().clone();
        published
    }

    /// How many processes publish a value `of` holds of.
    pub(super) fn published_count(&self, of: impl Fn(&Published) -> bool) -> usize {
        self.records.read().values().filter(|slot| slot.published.read().as_deref().is_some_and(&of)).count()
    }

    /// `f` over what `session` publishes, under its record's lock; the record is made when it has none.
    fn publish<R>(&self, session: &SessionKey, f: impl FnOnce(&mut Option<Arc<Published>>) -> R) -> R {
        let key = ProcessId::from(session);
        loop {
            let slot = self.slot_or_insert(&key);
            let record = slot.state.write();
            if !record.gone {
                return f(&mut slot.published.write());
            }
        }
    }

    /// [`Self::publish`] for a session that has a record: one with none gets none made.
    fn republish(&self, key: ProcessRef<'_>, f: impl FnOnce(&mut Option<Arc<Published>>)) {
        loop {
            let Some(slot) = self.slot(&key) else { return };
            let record = slot.state.write();
            if !record.gone {
                f(&mut slot.published.write());
                return;
            }
        }
    }

    /// Forgets the frames at `key` and, when `own`, at `trait_name`, and the carried row, for `row` in the record of
    /// `process`; a row's own record also forgets what the trait was composed with.
    pub(super) fn remove_row_frames(&self, process: ProcessRef<'_>, key: &str, trait_name: &str, row: &str, own: bool) {
        self.write_at(process, |record| {
            record.frames.remove_at(key, row);
            if own {
                record.frames.remove_at(trait_name, row);
            }
            record.carried_rows.remove(&(key.to_string(), row.to_string()));
            if matches!(process, ProcessRef::Row(..)) {
                record.composed.remove(trait_name);
            }
        });
    }

    /// `f` over the record of the process `key` names, made when it has none; a record already there builds no id.
    fn write_at<R>(&self, key: ProcessRef<'_>, f: impl FnOnce(&mut ProcessState) -> R) -> R {
        let key = key.record();
        if let Some(slot) = self.slot(&key) {
            let mut record = slot.state.write();
            if !record.gone {
                let answer = f(&mut record);
                self.reindex(key, &mut record);
                return answer;
            }
        }
        let id = match key {
            ProcessRef::Program => ProcessId::Program,
            ProcessRef::Session(viewer) | ProcessRef::Part(viewer, _) => ProcessId::viewer(viewer),
            ProcessRef::Row(owner, row) => ProcessId::row(owner, row),
            ProcessRef::StoreCall(frame) => ProcessId::store_call(frame),
            ProcessRef::Driver(name) => ProcessId::driver(name),
        };
        self.write_key(&id, f)
    }

    /// Notes `frame` as a removed row of `session`.
    pub(super) fn push_removed_row(&self, session: &SessionKey, frame: String) {
        self.write(session, |record| record.removed_rows.push(frame));
    }

    /// Drops the frame of `trait_name`'s `row` from the record of `key` and notes `frame` as a removed row.
    pub(super) fn drop_refused_frame(&self, key: &ProcessId, trait_name: &str, row: &str, frame: String) {
        self.write_key(key, |record| {
            record.frames.remove_at(trait_name, row);
            record.removed_rows.push(frame);
        });
    }

    /// Queues `ask` as a deferred ask of `slot` in `session`'s record.
    #[cfg(test)]
    pub(super) fn push_deferred_ask(&self, session: &SessionKey, slot: (String, String), ask: super::keyed_rows::DeferredAsk) {
        self.write(session, |record| record.deferred_asks.entry(slot).or_default().push(ask));
    }

    /// Makes an empty postponed queue for `slot` in the record of `key`.
    #[cfg(test)]
    pub(super) fn touch_postponed(&self, key: &ProcessId, slot: (String, String)) {
        self.write_key(key, |record| {
            record.postponed.entry(slot).or_default();
        });
    }

    /// Makes `trait_def`'s instance `row` in the record of `key`.
    #[cfg(test)]
    pub(super) fn create_instance_in(&self, key: &ProcessId, trait_def: &TraitDefinition, row: &str) {
        self.write_instance(key, &trait_def.name, row, |states| {
            states.get_or_create_state(trait_def, Some(row), 0).expect("the instance is made");
        });
    }

    /// Marks the frame record of `key` open.
    #[cfg(test)]
    pub(super) fn mark_frame_open(&self, key: &ProcessId) {
        self.write_key(key, |record| record.frame.open = true);
    }

    /// Puts the trait of `commit` back to the state its step left, in the record of `process`, unless it moved meanwhile.
    pub(super) fn unmove_commit(&self, process: ProcessRef<'_>, commit: &ProvisionalCommit) {
        self.write_commit(process, commit, |_| {});
    }

    /// Puts the trait of `commit` back to the state its step left and applies `then` to it, in one write of the record of
    /// `process`, unless the trait moved meanwhile.
    fn write_commit(&self, process: ProcessRef<'_>, commit: &ProvisionalCommit, then: impl FnOnce(&mut TraitState)) {
        let (trait_name, row) = (commit.trait_name.as_str(), Some(commit.entity_id.as_str()));
        let ticks = self.state_entries.ticks();
        self.write_existing_slot(process, |record, published| {
            self.change_state(&ticks, published, &mut record.states, trait_name, row, |states| {
                if let Some(held) = states.get_state_mut(trait_name, row).filter(|held| held.current_state == commit.to) {
                    *held = commit.from.clone();
                    then(held);
                }
            })
        });
    }

    /// Commits the replayed step of `commit` to `new_state` at `at_millis` in the record of `process`, unless the trait moved.
    pub(super) fn commit_replayed_in(&self, process: ProcessRef<'_>, commit: &ProvisionalCommit, new_state: &str, at_millis: i64) {
        self.write_commit(process, commit, |held| held.transition_to(new_state, at_millis));
    }

    /// Counts one more step of `process`, in its own record: above every step of a record of its name made before.
    pub(super) fn number_step(&self, process: ProcessRef<'_>) -> u64 {
        self.write_existing(process, |record| {
            record.steps += 1;
            (record.life << 32) + record.steps
        })
        .unwrap_or(0)
    }

    /// Takes the ids an uncommitted step minted, from the record of `process`.
    pub(super) fn take_mem_spare(&self, process: ProcessRef<'_>) -> std::collections::VecDeque<i64> {
        self.write_existing(process, |record| record.mem_spare.remove(process.part())).flatten().unwrap_or_default()
    }

    /// Clears the spare ids of the record of `process`, when it has one.
    pub(super) fn clear_mem_spare(&self, process: ProcessRef<'_>) {
        self.write_existing(process, |record| record.mem_spare.remove(process.part()));
    }

    /// Keeps `spare` as the spare ids of `process`.
    pub(super) fn set_mem_spare(&self, process: &ProcessId, spare: std::collections::VecDeque<i64>) {
        self.write_key(process, |record| record.mem_spare.insert(process.borrowed().part().to_string(), spare));
    }

    /// Notes `saved` as the store's answer to a save of row `id` of `entity` by an instance on `row` that works for
    /// `session`, in the order the answers are taken in.
    pub(super) fn note_saved(&self, session: &SessionKey, (entity, row, id): (&str, &str, &str), saved: &Value) {
        self.write_existing(ProcessRef::of(session), |record| {
            record.saved_rows.insert((entity.to_string(), row.to_string(), id.to_string()), saved.clone());
        });
    }

    /// Whether `session`'s work took in an answer to a later save of that row than the one that answered `saved`.
    pub(super) fn saved_since(&self, session: &SessionKey, of: (&str, &str, &str), saved: &Value) -> bool {
        self.read(session, |record| record.saved_later(of, saved)).unwrap_or(false)
    }

    /// Notes `now` as what the repaint of `trait_name`'s `entity_id` last saw in `session`; whether it differs from before.
    pub(super) fn note_repaint_seen(&self, session: &SessionKey, trait_name: &str, entity_id: &str, now: super::repaint::Seen) -> bool {
        self.write(session, |record| {
            let last = record.repaint_seen.get_mut(trait_name).and_then(|by_id| by_id.get_mut(entity_id));
            match last {
                Some(last) => {
                    let moved = !last.same(&now);
                    *last = now;
                    moved
                }
                None => {
                    record.repaint_seen.entry(trait_name.to_string()).or_default().insert(entity_id.to_string(), now);
                    true
                }
            }
        })
    }

    /// `f` over the frame table of the record of `key`, made when it has none.
    pub(super) fn write_frames_with<'a, R>(&self, key: impl Into<ProcessRef<'a>>, f: impl FnOnce(&mut super::frame_table::FrameTable) -> R) -> R {
        self.write_at(key.into(), |record| f(&mut record.frames))
    }

    /// [`Self::write_frames_with`] unless `stale` says so of the record, read under the same lock.
    pub(super) fn write_frames_unless<'a, R>(&self, key: impl Into<ProcessRef<'a>>, stale: impl FnOnce(&ProcessState) -> bool, f: impl FnOnce(&mut super::frame_table::FrameTable) -> R) -> Option<R> {
        self.write_at(key.into(), |record| (!stale(record)).then(|| f(&mut record.frames)))
    }

    /// `f` over the states of the record of `key`, made when it has none, to change `trait_name`'s instance `row`.
    pub(super) fn write_instance<R>(&self, key: &ProcessId, trait_name: &str, row: &str, f: impl FnOnce(&mut StateMachineManager) -> R) -> R {
        let ticks = self.state_entries.ticks();
        self.write_slot(key, |record, published| self.change_state(&ticks, published, &mut record.states, trait_name, Some(row), f))
    }

    /// Makes `held` the instances of the record of `key`, made when it has none: any other it held is gone.
    pub(super) fn restore_instances(&self, key: &ProcessId, held: &[TraitState]) {
        let ticks = self.state_entries.ticks();
        self.write_slot(key, |record, published| {
            let kept: std::collections::HashSet<(&str, Option<&str>)> = held.iter().map(|state| (state.trait_name.as_str(), state.entity_id.as_deref())).collect();
            let gone: Vec<(String, Option<String>)> = record
                .states
                .instances()
                .filter(|state| !kept.contains(&(state.trait_name.as_str(), state.entity_id.as_deref())))
                .map(|state| (state.trait_name.clone(), state.entity_id.clone()))
                .collect();
            for (trait_name, row) in gone {
                self.change_state(&ticks, published, &mut record.states, &trait_name, row.as_deref(), |states| states.remove_trait_instance(&trait_name, row.as_deref()));
            }
            for state in held {
                self.change_state(&ticks, published, &mut record.states, &state.trait_name, state.entity_id.as_deref(), |states| states.insert_state(state.clone()));
            }
        });
    }

    /// `f` over the states of the record of `key`, made when it has none; no change it makes is noted.
    #[cfg(test)]
    pub(super) fn write_states_with<R>(&self, key: &ProcessId, f: impl FnOnce(&mut StateMachineManager) -> R) -> R {
        self.write_slot(key, |record, published| {
            let answer = f(&mut record.states);
            let mut now = published.write();
            now.clear();
            for state in record.states.instances() {
                if let Some(row) = &state.entity_id {
                    now.entry(state.trait_name.clone()).or_default().insert(row.clone(), state.current_state.clone());
                }
            }
            answer
        })
    }

    /// Notes `slot` as reading the row `id` named, or as reading its own when `id` is `None`, in the record of `key`.
    pub(super) fn set_carried_row<'a>(&self, key: impl Into<ProcessRef<'a>>, slot: super::frame_table::FrameSlot, id: Option<String>) {
        self.write_at(key.into(), |record| match id {
            Some(id) => record.carried_rows.insert(slot, id),
            None => record.carried_rows.remove(&slot),
        });
    }

    /// Resets `trait_def`'s instance `row` to its initial state at `now_ms` in the record of `process`, when it has one.
    pub(super) fn reset_trait_in(&self, process: ProcessRef<'_>, trait_def: &TraitDefinition, row: &str, now_ms: i64) {
        let ticks = self.state_entries.ticks();
        let _ = self.write_existing_slot(process, |record, published| self.change_state(&ticks, published, &mut record.states, &trait_def.name, Some(row), |states| states.reset_trait(trait_def, Some(row), now_ms)));
    }

    /// Resumes the live window of `client`, the session of `key`, made from `kept` when it has none; its cursor. The
    /// session's record is made when it has none: an open stream's session exists.
    pub(super) fn resume_live(&self, key: &SessionKey, kept: Option<super::LiveFrames>, boot_id: &str, capacity: usize, client: &str, since: Option<&str>) -> u64 {
        let mut kept = kept;
        loop {
            {
                let mut windows = self.live_windows.write();
                if self.holds(ProcessRef::of(key)) {
                    let window = windows.entry(client.to_string()).or_insert_with(|| {
                        orbital_core_base::sync::Mutex::new(kept.take().unwrap_or_else(|| super::LiveFrames::new(boot_id, capacity)))
                    });
                    return window.get_mut().resume(client, since);
                }
            }
            // The record is made with no window guard held: a session's own turn may hold its record.
            self.write(key, |_| ());
        }
    }

    /// Gives `client` a live window when its process `process` has a record and it has none.
    pub(super) fn open_live_window(&self, process: ProcessRef<'_>, client: &str, boot_id: &str, capacity: usize) {
        if self.live_windows.read().contains_key(client) {
            return;
        }
        let mut windows = self.live_windows.write();
        if self.holds(process) {
            windows.entry(client.to_string()).or_insert_with(|| orbital_core_base::sync::Mutex::new(super::LiveFrames::new(boot_id, capacity)));
        }
    }

    /// `f` over the live window of `client`, when it has one.
    fn with_live<R>(&self, client: &str, f: impl FnOnce(&mut super::LiveFrames) -> R) -> Option<R> {
        self.live_windows.read().get(client).map(|window| f(&mut window.lock()))
    }

    /// The clients holding a live window.
    pub(super) fn live_clients(&self) -> Vec<String> {
        self.live_windows.read().keys().cloned().collect()
    }

    /// Admits `item` to the live window of `client`; whether it had one.
    pub(super) fn admit_live(&self, client: &str, item: crate::effects::LiveBroadcastItem) -> bool {
        self.with_live(client, |frames| frames.admit(item)).is_some()
    }

    pub(super) fn reserve_live(&self, client: &str, slot: u64) -> bool {
        self.with_live(client, |frames| frames.reserve(slot)).is_some()
    }

    pub(super) fn fill_live(&self, client: &str, slot: u64, item: crate::effects::LiveBroadcastItem) {
        self.with_live(client, |frames| frames.fill(slot, item));
    }

    pub(super) fn drop_live_slot(&self, client: &str, slot: u64) {
        self.with_live(client, |frames| frames.drop_slot(slot));
    }

    /// Keeps `error` for the next read of the live window of `client`; whether it had one.
    pub(super) fn fail_live(&self, client: &str, error: super::KernelError) -> bool {
        self.with_live(client, |frames| frames.fail(error)).is_some()
    }

    pub(super) fn live_failed(&self, client: &str) -> bool {
        self.with_live(client, |frames| frames.failed()).unwrap_or(false)
    }

    /// How many frames the live window of `client` keeps.
    pub(super) fn live_kept(&self, client: &str) -> usize {
        self.with_live(client, |frames| frames.kept()).unwrap_or(0)
    }

    /// The next live frame after `cursor` for `client`, or the failure its window keeps.
    pub(super) fn next_live(&self, client: &str, cursor: u64) -> Result<Option<(u64, String, crate::effects::LiveBroadcastItem)>, super::KernelError> {
        let read = self.with_live(client, |frames| match frames.take_failure() {
            Some(error) => Err(error),
            None => Ok(frames.next_after(client, cursor)),
        });
        read.unwrap_or(Ok(None))
    }

    pub(super) fn theme(&self, session: &SessionKey) -> Option<Arc<str>> {
        self.published(session)?.theme.clone()
    }

    pub(super) fn locale(&self, session: &SessionKey) -> Option<Arc<str>> {
        self.published(session)?.locale.clone()
    }

    /// Binds `theme` to `session`; `None` unbinds it and creates no record.
    pub(super) fn set_theme(&self, session: &SessionKey, theme: Option<Arc<str>>) {
        match theme {
            Some(theme) => self.publish(session, |published| Arc::make_mut(published.get_or_insert_with(Default::default)).theme = Some(theme)),
            None => self.republish(ProcessRef::of(session), |published| {
                if let Some(now) = published.as_mut().filter(|now| now.theme.is_some()) {
                    Arc::make_mut(now).theme = None;
                }
            }),
        }
    }

    /// Binds `locale` to `session`; `None` unbinds it and creates no record.
    pub(super) fn set_locale(&self, session: &SessionKey, locale: Option<Arc<str>>) {
        match locale {
            Some(locale) => self.publish(session, |published| Arc::make_mut(published.get_or_insert_with(Default::default)).locale = Some(locale)),
            None => self.republish(ProcessRef::of(session), |published| {
                if let Some(now) = published.as_mut().filter(|now| now.locale.is_some()) {
                    Arc::make_mut(now).locale = None;
                }
            }),
        }
    }

    pub(super) fn composed<'a>(&self, key: impl Into<ProcessRef<'a>>, trait_name: &str) -> Option<Composed> {
        self.read_at(key.into(), |record| record.composed.get(trait_name).cloned()).flatten()
    }

    /// Reads the identity binding of `session` in place; `None` when it has none.
    pub(super) fn identity_with<R>(&self, session: &SessionKey, f: impl FnOnce(&super::identity_session::IdentityBinding) -> R) -> Option<R> {
        self.held_identity(&*self.published(session)?, f)
    }

    /// `f` over `published`'s binding, its row left out when the identity entity was written since it was read: no writer
    /// reaches into another process's record to drop it (EXEC-IDENTITY-1).
    fn held_identity<R>(&self, published: &Published, f: impl FnOnce(&super::identity_session::IdentityBinding) -> R) -> Option<R> {
        use super::identity_session::IdentityBinding;
        match published.identity.as_ref()? {
            IdentityBinding::Subject { subject, user: Some(_) } if self.identity_row_outdated(published) => {
                Some(f(&IdentityBinding::Subject { subject: Arc::clone(subject), user: None }))
            }
            binding => Some(f(binding)),
        }
    }

    fn identity_row_outdated(&self, published: &Published) -> bool {
        published.identity_row_at.is_some_and(|at| at != self.identity_writes())
    }

    pub(super) fn identity(&self, session: &SessionKey) -> Option<super::identity_session::IdentityBinding> {
        self.identity_with(session, Clone::clone)
    }

    /// Binds `binding` to `session`; answers what it was bound to before.
    pub(super) fn set_identity(&self, session: &SessionKey, binding: super::identity_session::IdentityBinding) -> Option<super::identity_session::IdentityBinding> {
        self.bind_identity(session, binding, Some(self.identity_writes()))
    }

    /// Binds what the server named to `session` of a client kernel (EXEC-IDENTITY-4).
    pub(super) fn mirror_identity(&self, session: &SessionKey, binding: super::identity_session::IdentityBinding) {
        self.bind_identity(session, binding, None);
    }

    fn bind_identity(&self, session: &SessionKey, binding: super::identity_session::IdentityBinding, at: Option<u32>) -> Option<super::identity_session::IdentityBinding> {
        self.publish(session, |published| {
            let published = Arc::make_mut(published.get_or_insert_with(Default::default));
            let previous = self.held_identity(published, Clone::clone);
            published.identity = Some(binding);
            published.identity_row_at = at;
            previous
        })
    }

    /// The one rule for a persistent identity's row kept by a session (EXEC-IDENTITY-1): `row` is stamped `since`, the
    /// identity writes it was noted at, so it is held only while that is still the count. `signs_in` binds `subject`;
    /// otherwise only the session's own cold binding of `subject` takes the row.
    pub(super) fn keep_identity_row(&self, session: &SessionKey, subject: &Arc<str>, row: std::borrow::Cow<'_, orbital_core_base::value::Value>, since: u32, signs_in: bool) {
        use super::identity_session::IdentityBinding;
        let kept = |published: &mut Published| {
            published.identity = Some(IdentityBinding::Subject { subject: Arc::clone(subject), user: Some(row.into_owned()) });
            published.identity_row_at = Some(since);
        };
        if signs_in {
            self.publish(session, |published| kept(Arc::make_mut(published.get_or_insert_with(Default::default))));
            return;
        }
        self.republish(ProcessRef::of(session), |published| {
            let takes = published.as_deref().is_some_and(|now| {
                matches!(&now.identity, Some(IdentityBinding::Subject { subject: held, user }) if held == subject && (user.is_none() || self.identity_row_outdated(now)))
            });
            if let Some(now) = published.as_mut().filter(|_| takes) {
                kept(Arc::make_mut(now));
            }
        });
    }

    /// Puts back what `session` was bound to: `None` unbinds it and creates no record.
    pub(super) fn restore_identity(&self, session: &SessionKey, previous: Option<super::identity_session::IdentityBinding>) {
        match previous {
            Some(previous) => {
                self.set_identity(session, previous);
            }
            None => self.republish(ProcessRef::of(session), |published| {
                if let Some(now) = published.as_mut().filter(|now| now.identity.is_some()) {
                    Arc::make_mut(now).identity = None;
                }
            }),
        }
    }

    /// Takes every session's identity binding from `other`, as a fork starts with them.
    pub(super) fn copy_identities_from(&self, other: &ProcessRecords) {
        let bound: Vec<(SessionKey, super::identity_session::IdentityBinding)> = other
            .records
            .read()
            .iter()
            .filter_map(|(process, slot)| {
                let published = slot.published.read().clone()?;
                Some((process.session()?, other.held_identity(&published, Clone::clone)?))
            })
            .collect();
        for (session, binding) in bound {
            self.set_identity(&session, binding);
        }
    }

    pub(super) fn page(&self, session: &SessionKey) -> Option<SessionPage> {
        self.published(session)?.page.clone()
    }

    pub(super) fn has_composed(&self, session: &SessionKey, trait_name: &str) -> bool {
        self.read(session, |record| record.composed.contains_key(trait_name)).unwrap_or(false)
    }

    /// Records the payload `trait_name` was composed with in the record of `key`; `None` forgets it and creates no record.
    pub(super) fn set_composed<'a>(&self, key: impl Into<ProcessRef<'a>>, trait_name: &str, payload: Option<Composed>) {
        let key = key.into();
        match payload {
            Some(payload) => self.write_at(key, |record| {
                record.composed.insert(trait_name.to_string(), payload);
            }),
            None => {
                self.write_existing(key, |record| {
                    record.composed.remove(trait_name);
                });
            }
        }
    }

    /// The frame keys of the keyed rows `session` dropped since its client was last told.
    pub(super) fn take_removed_rows(&self, session: &SessionKey) -> Vec<String> {
        self.write_existing(ProcessRef::of(session), |record| std::mem::take(&mut record.removed_rows)).unwrap_or_default()
    }

    pub(super) fn keep_ended_live(&self, client: &str, frames: super::LiveFrames, ended_at: f64) {
        self.ended_live.write().insert(client.to_string(), (frames, ended_at));
    }

    /// Drop every ended session's frames kept past `window_ms` at `now`.
    pub(super) fn sweep_ended_live(&self, now: f64, window_ms: f64) {
        if !self.ended_live.is_empty() {
            self.ended_live.write().retain(|_, (_, at)| now - *at <= window_ms);
        }
    }

    /// The frames `client`'s ended session kept, when `now` is inside the window of its end.
    pub(super) fn take_ended_live(&self, client: &str, now: f64, window_ms: f64) -> Option<super::LiveFrames> {
        self.sweep_ended_live(now, window_ms);
        self.ended_live.write().remove(client).map(|(frames, _)| frames)
    }

    /// Drops the record of `session`, with every table it holds, and the live window of `client`, its id, under one hold
    /// of the window table: a stream opening meanwhile resumes neither. Answers both.
    pub(super) fn end_session_record(&self, session: &SessionKey, client: &str) -> (Option<ProcessState>, Option<super::LiveFrames>) {
        let mut windows = self.live_windows.write();
        let window = windows.remove(client).map(orbital_core_base::sync::Mutex::into_inner);
        (self.drop_process(ProcessRef::of(session)), window)
    }

    /// The exit of the process `key` names: its record goes with every table it holds, and is answered.
    pub(super) fn drop_process(&self, key: ProcessRef<'_>) -> Option<ProcessState> {
        let key = key.record();
        // Before the record is looked up: a process may hold a key and have no record.
        self.open_keys.forget(&key);
        // The table is let go before the record is waited for: a process still in its step holds up no other.
        let (slot, made) = {
            let mut records = self.records.write();
            // Every record of this name made from here on has a higher life than `made`.
            (records.remove(&key)?, self.lives.load(std::sync::atomic::Ordering::Relaxed))
        };
        // Before the wait below: the clock takes no row of a process that is gone.
        self.armed.forget(&key, made);
        let mut record = slot.state.write();
        let taken = std::mem::take(&mut *record);
        record.gone = true;
        *slot.published.write() = None;
        slot.states.write().clear();
        self.armed.forget(&key, taken.life);
        self.unindex_facts(&key, taken.life);
        drop(record);
        let ticks = self.state_entries.ticks();
        for state in taken.states.instances() {
            self.state_entries.note(&ticks, &state.trait_name, Some(state.current_state.as_str()), None);
        }
        Some(taken)
    }

    /// Whether the process `key` names has a record.
    pub(super) fn holds(&self, key: ProcessRef<'_>) -> bool {
        self.records.read().contains_key(&key.record())
    }

    /// `trait_name`'s instance `row` as the process `process` names holds it, copied; `None` when it holds none.
    pub(super) fn state_in(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) -> Option<TraitState> {
        self.read_at(process, |record| record.states.get_state(trait_name, Some(row)).cloned()).flatten()
    }

    /// Whether the process `process` names holds `trait_name`'s instance `row`.
    pub(super) fn holds_state(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) -> bool {
        self.read_at(process, |record| record.states.get_state(trait_name, Some(row)).is_some()).unwrap_or(false)
    }

    /// Whether any process holds `row` under a trait `linked` holds of, the instance `except` names aside
    /// (EXEC-STEP-1b): read from the states each process publishes; no record is read.
    pub(super) fn row_held_by_another_instance(&self, row: &str, except: Option<(ProcessRef<'_>, &str)>, linked: impl Fn(&str) -> bool) -> bool {
        self.records.read().iter().any(|(process, slot)| {
            slot.states.read().iter().any(|(trait_name, rows)| {
                rows.contains_key(row) && linked(trait_name) && except.is_none_or(|(of, own)| own != trait_name.as_str() || of != process.borrowed())
            })
        })
    }

    /// Whether the process `process` names holds `row` for a trait other than `trait_name`: it outlives that one's drop.
    pub(super) fn held_by_another_trait(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) -> bool {
        self.read_at(process, |record| record.states.instances().any(|held| held.trait_name != trait_name && held.entity_id.as_deref() == Some(row))).unwrap_or(false)
    }

    /// Removes `trait_name`'s instance `row` from the process `process` names; a keyed row's record goes when that
    /// leaves it holding nothing.
    pub(super) fn remove_state(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) {
        let ticks = self.state_entries.ticks();
        self.write_existing_slot(process, |record, published| self.change_state(&ticks, published, &mut record.states, trait_name, Some(row), |states| states.remove_trait_instance(trait_name, Some(row))));
        if matches!(process, ProcessRef::Row(..)) {
            self.remove_if(process, |record| self.idle(&process, record));
        }
    }

    /// `(row, state)` of each instance of `trait_name` the session `session` owns. The program owns its own record, every
    /// keyed row's and every store call's; a viewer owns its session's.
    pub(super) fn instances_of(&self, session: &SessionKey, trait_name: &str) -> Vec<(String, String)> {
        let mut found = Vec::new();
        let mut take = |record: &ProcessState| {
            found.extend(record.states.instances().filter(|state| state.trait_name == trait_name).filter_map(|state| Some((state.entity_id.clone()?, state.current_state.clone()))));
        };
        match session {
            SessionKey::Viewer(_) => {
                self.read(session, |record| take(record));
            }
            SessionKey::Program => {
                for process in self.holders(|facts| &facts.instances) {
                    if matches!(process, ProcessId::Session(_)) {
                        continue;
                    }
                    #[cfg(test)]
                    self.visit_fact_holder();
                    self.read_at(process.borrowed(), |record| take(record));
                }
            }
        }
        found
    }

    /// Whether some keyed row of `owner` holds `trait_name` in a state `runs` holds of. It stops at the first.
    pub(super) fn any_row_in(&self, owner: &str, trait_name: &str, runs: impl Fn(&str) -> bool) -> bool {
        self.records.read().iter().any(|(key, slot)| {
            let ProcessId::Row(of, row) = key else { return false };
            if &**of != owner {
                return false;
            }
            #[cfg(test)]
            self.visit_fact_holder();
            slot.state.read().states.get_state(trait_name, Some(&**row)).is_some_and(|state| runs(&state.current_state))
        })
    }

    /// Drops every instance of `traits` the session `session` owns, in the records it owns (as [`Self::instances_of`]).
    pub(super) fn drop_instances_of_traits(&self, session: &SessionKey, traits: &[String]) {
        let ticks = self.state_entries.ticks();
        let clear = |record: &mut ProcessState, published: &RwLock<PublishedStates>| {
            let held: Vec<(String, Option<String>)> = record
                .states
                .instances()
                .filter(|state| traits.contains(&state.trait_name))
                .map(|state| (state.trait_name.clone(), state.entity_id.clone()))
                .collect();
            for (trait_name, row) in held {
                self.change_state(&ticks, published, &mut record.states, &trait_name, row.as_deref(), |states| states.remove_trait_instance(&trait_name, row.as_deref()));
            }
        };
        match session {
            SessionKey::Viewer(_) => {
                self.write_existing_slot(ProcessRef::of(session), clear);
            }
            SessionKey::Program => {
                for process in self.holders(|facts| &facts.instances) {
                    if matches!(process, ProcessId::Session(_)) {
                        continue;
                    }
                    #[cfg(test)]
                    self.visit_fact_holder();
                    self.armed.forget_traits(process.borrowed(), traits);
                    let emptied = self.write_existing_slot(process.borrowed(), |record, published| {
                        clear(record, published);
                        matches!(process, ProcessId::Row(..)) && self.idle(&process.borrowed(), record)
                    });
                    if emptied == Some(true) {
                        self.remove_if(process.borrowed(), |record| self.idle(&process.borrowed(), record));
                    }
                }
            }
        }
    }

    /// How many instances every record holds.
    pub(super) fn state_count(&self) -> usize {
        self.count(|record| record.states.stats().active_instances)
    }

    pub(super) fn count(&self, mut of: impl FnMut(&ProcessState) -> usize) -> usize {
        let mut total = 0;
        self.each(|_, record| total += of(record));
        total
    }
}

impl ProcessRecords {
    /// `f` over the mount of `session`, made when it has none.
    pub(super) fn with_mount<R>(&self, session: &SessionKey, f: impl FnOnce(&mut super::SessionMount) -> R) -> R {
        self.write(session, |record| f(&mut record.mount))
    }

    pub(super) fn mount_awaits(&self, session: &SessionKey, trait_name: &str) -> bool {
        self.read(session, |record| record.mount.awaiting.contains(trait_name)).unwrap_or(false)
    }

    pub(super) fn mount_awaiting(&self, session: &SessionKey) -> Vec<String> {
        self.read(session, |record| record.mount.awaiting.iter().cloned().collect()).unwrap_or_default()
    }

    pub(super) fn mount_holds_row(&self, session: &SessionKey, trait_name: &str, row: &str) -> bool {
        self.read(session, |record| record.mount.held.get(trait_name).is_some_and(|held| held.iter().any(|i| i.row.as_deref() == Some(row)))).unwrap_or(false)
    }

    /// Holds `item` in `session`'s mount; answers it back when its trait no longer awaits its lifecycle event.
    pub(super) fn mount_hold(&self, session: &SessionKey, item: CascadeItem) -> Option<CascadeItem> {
        if !self.mount_awaits(session, &item.trait_name) {
            return Some(item);
        }
        self.write(session, |record| {
            if record.mount.awaiting.contains(&item.trait_name) {
                record.mount.held.entry(item.trait_name.clone()).or_default().push(item);
                None
            } else {
                Some(item)
            }
        })
    }

    /// The held deliveries and the awaiting traits, summed over every process.
    pub(super) fn mount_counts(&self) -> (usize, usize) {
        let mut counts = (0, 0);
        self.each(|_, record| {
            counts.0 += record.mount.held.values().map(Vec::len).sum::<usize>();
            counts.1 += record.mount.awaiting.len();
        });
        counts
    }

    /// Keeps `sent` for its instance until its next state change; at the bound the oldest goes, handed back: ending it
    /// closes its chain's ticket, which must not happen under the record's lock.
    pub(super) fn postpone<'a>(&self, key: impl Into<ProcessRef<'a>>, instance: (String, String), sent: Box<super::owners::SentUnit>) -> Option<Box<super::owners::SentUnit>> {
        self.write_at(key.into(), |record| {
            let held = record.postponed.entry(instance).or_default();
            let dropped = if held.len() >= super::POSTPONED_BOUND { held.pop_front() } else { None };
            held.push_back(sent);
            dropped
        })
    }

    /// The deliveries postponed for `instance`, in arrival order.
    pub(super) fn take_postponed<'a>(&self, key: impl Into<ProcessRef<'a>>, instance: &(String, String)) -> VecDeque<Box<super::owners::SentUnit>> {
        let key = key.into();
        if !self.read_at(key, |record| !record.postponed.is_empty()).unwrap_or(false) {
            return VecDeque::new();
        }
        self.write_at(key, |record| record.postponed.remove(instance).unwrap_or_default())
    }

    pub(super) fn postponed_holds<'a>(&self, key: impl Into<ProcessRef<'a>>, instance: &(String, String)) -> bool {
        self.read_at(key.into(), |record| record.postponed.contains_key(instance)).unwrap_or(false)
    }

    pub(super) fn forget_postponed<'a>(&self, key: impl Into<ProcessRef<'a>>, instance: &(String, String)) {
        let ended = self.write_existing(key.into(), |record| record.postponed.remove(instance));
        drop(ended);
    }

    /// Forgets the rows `session` armed for `traits` and the instants they fired at.
    pub(super) fn forget_deadlines_of(&self, session: &SessionKey, traits: &[String]) {
        self.armed.forget_traits(ProcessRef::of(session), traits);
    }

    /// Arms `row` of `tick` at `due`, or disarms it when `due` is `None`.
    pub(super) fn rearm_deadline(&self, owner: impl Into<ProcessId>, trait_name: &str, tick: impl Into<super::deadlines::DeadlineKey>, row: impl Into<super::deadlines::DeadlineRow>, due: Option<f64>) {
        let (owner, tick, row) = (owner.into(), tick.into(), row.into());
        match due {
            // Under the record's lock, so an ending process takes what was armed with it.
            Some(due) => self.write_key(&owner, |record| self.armed.arm(owner.clone(), record.life, trait_name, tick, row, due)),
            None => self.armed.disarm(owner.borrowed(), trait_name, tick, row),
        }
    }

    pub(super) fn armed_table(&self) -> Vec<(ProcessId, TickKey, super::deadlines::DeadlineRow, f64)> {
        self.armed.table()
    }

    pub(super) fn take_due_deadlines(&self, trait_name: &str, tick: impl Into<super::deadlines::DeadlineKey>, now: f64, fires: impl Fn(&super::deadlines::DeadlineRow) -> bool) -> Vec<(ProcessId, super::deadlines::DeadlineRow)> {
        self.armed.take_due(trait_name, tick, now, fires)
    }

    pub(super) fn any_armed(&self) -> bool {
        self.armed.any()
    }

    pub(super) fn due_deadline_ticks(&self, now: f64) -> std::collections::BTreeSet<TickKey> {
        self.armed.due_ticks(now)
    }

    pub(super) fn next_deadlines(&self) -> std::collections::BTreeMap<TickKey, f64> {
        self.armed.next()
    }

    pub(super) fn armed_rows(&self) -> usize {
        self.armed.armed_rows()
    }

    pub(super) fn fired_rows(&self) -> usize {
        self.armed.fired_rows()
    }

    /// Forgets the armed instants and the fired ones of `trait_name`'s `row` held by the process `process` names.
    pub(super) fn forget_row_deadlines(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) {
        self.armed.forget_row(process, trait_name, row);
    }

    /// Whether the process of `record` has nothing left that keeps it.
    fn idle(&self, key: &ProcessRef<'_>, record: &ProcessState) -> bool {
        record.is_idle() && !self.armed.holds(key) && (self.guests.is_empty() || !self.guests.read().values().any(|guest| guest.owner.borrowed() == *key))
    }
}

impl ProcessRecords {
    /// A store ask's frame opens, holding the instance of its driver `driver` under `key`.
    pub(super) fn open_frame(&self, key: &str, driver: &str) {
        self.write_key(&ProcessId::store_call(key), |record| {
            record.frame.open = true;
            if !record.frame.held.iter().any(|held| held == driver) {
                record.frame.held.push(driver.to_string());
            }
        });
    }

    /// An instance of `trait_name` is created under `key`: when `key` is an open frame, its record holds it.
    pub(super) fn hold_in_frame(&self, key: &str, trait_name: &str) {
        self.write_existing(ProcessRef::StoreCall(key), |record| {
            if record.frame.open && !record.frame.held.iter().any(|held| held == trait_name) {
                record.frame.held.push(trait_name.to_string());
            }
        });
    }

    /// Whether `key` names the frame of a store ask a driver is answering now.
    pub(super) fn frame_open(&self, key: &str) -> bool {
        self.read_at(ProcessRef::StoreCall(key), |record| record.frame.open).unwrap_or(false)
    }

    /// Whether `key` names a frame whose ask ended but whose instances still wait on the host.
    pub(super) fn frame_retired(&self, key: &str) -> bool {
        self.read_at(ProcessRef::StoreCall(key), |record| !record.frame.open).unwrap_or(false)
    }

    /// The open frames and the retired ones.
    pub(super) fn frame_counts(&self) -> (usize, usize) {
        let mut counts = (0, 0);
        self.each(|process, record| match process {
            ProcessId::StoreCall(_) if record.frame.open => counts.0 += 1,
            ProcessId::StoreCall(_) => counts.1 += 1,
            _ => {}
        });
        counts
    }

    /// The ask of frame `key` ended: it is no longer the frame a driver answers. Answers the traits it holds.
    pub(super) fn close_frame(&self, key: &str) -> Vec<String> {
        self.write_existing(ProcessRef::StoreCall(key), |record| {
            record.frame.open = false;
            record.frame.held.clone()
        })
        .unwrap_or_default()
    }

    /// `trait_name`'s instance under frame `key` is gone: the frame holds it no more, and its record goes when that was
    /// its last and no deferred ask remains.
    pub(super) fn release_from_frame(&self, key: &str, trait_name: &str) {
        self.write_existing(ProcessRef::StoreCall(key), |record| record.frame.held.retain(|held| held != trait_name));
        self.settle_frame(key);
    }

    /// Whether frame `key` holds `trait_name`'s instance.
    pub(super) fn frame_holds(&self, key: &str, trait_name: &str) -> bool {
        self.read_at(ProcessRef::StoreCall(key), |record| record.frame.held.iter().any(|held| held == trait_name)).unwrap_or(false)
    }

    /// The record of frame `key` goes once its ask ended and it holds no instance and no deferred ask.
    pub(super) fn settle_frame(&self, key: &str) {
        self.remove_if(ProcessRef::StoreCall(key), |record| !record.frame.open && record.frame.held.is_empty() && record.deferred_asks.is_empty() && record.states.instances().next().is_none());
    }

    /// Ends `trait_name`'s `row` in the process `process` names: its deferred asks and postponed deliveries go, and the
    /// record goes when that leaves it holding nothing.
    pub(super) fn exit_row(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) {
        let slot = (trait_name.to_string(), row.to_string());
        let ended = self.write_existing(process, |record| {
            record.deferred_asks.remove(&slot);
            let postponed = record.postponed.remove(&slot);
            (self.idle(&process, record), postponed)
        });
        if ended.is_some_and(|(idle, _)| idle) && matches!(process, ProcessRef::Row(..)) {
            self.remove_if(process, |record| self.idle(&process, record));
        }
    }
}

impl ProcessState {
    /// Whether this session's work took in an answer to a later save of row `id` than the one that answered `saved`.
    pub(super) fn saved_later(&self, (entity, row, id): (&str, &str, &str), saved: &Value) -> bool {
        if self.saved_rows.is_empty() {
            return false;
        }
        let Some(last) = self.saved_rows.get(&(entity.to_string(), row.to_string(), id.to_string())) else { return false };
        last.as_object().zip(saved.as_object()).is_some_and(|(last, saved)| last.iter().any(|(field, value)| saved.get(field.as_str()).is_some_and(|copied| !copied.equals_sharing(value))))
    }

    /// Whether the record holds no table and no instance: a keyed row's process ends with the last thing it held.
    pub(super) fn is_idle(&self) -> bool {
        self.holds_no_work() && self.states.instances().next().is_none() && self.renders.held() == 0 && self.render_mail.is_empty()
    }

    /// Whether the record holds no open work, whatever instances it keeps.
    fn holds_no_work(&self) -> bool {
        self.deferred_asks.is_empty()
            && self.postponed.is_empty()
            && self.frames.is_empty()
            && self.carried_rows.is_empty()
            && self.mem_spare.is_empty()
            && self.waiting_pushes.is_empty()
    }
}

impl ProcessRecords {
    pub(super) fn has_deferred(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) -> bool {
        self.read_at(process, |record| record.deferred_asks.get(&(trait_name.to_string(), row.to_string())).is_some_and(|asks| !asks.is_empty())).unwrap_or(false)
    }

    pub(super) fn deferred_count(&self) -> usize {
        self.count(|record| record.deferred_asks.values().map(Vec::len).sum())
    }

    /// Removes the deferred asks of `trait_name`'s `row`; answers whether it held any.
    pub(super) fn take_deferred(&self, session: &SessionKey, trait_name: &str, row: &str) -> bool {
        self.write_existing(ProcessRef::of(session), |record| {
            record.deferred_asks.remove(&(trait_name.to_string(), row.to_string())).is_some_and(|list| !list.is_empty())
        })
        .unwrap_or(false)
    }

    /// The traits `session` holds an instance or an open deferred ask of.
    pub(super) fn traits_held(&self, session: &SessionKey) -> std::collections::BTreeSet<String> {
        self.read_at(ProcessRef::of(session), |record| {
            record.states.instances().map(|state| state.trait_name.clone()).chain(record.deferred_asks.keys().map(|(trait_name, _)| trait_name.clone())).collect()
        })
        .unwrap_or_default()
    }

    /// Removes `session`'s open deferred asks of `traits`, as `(trait, row, key)`.
    pub(super) fn take_deferred_of(&self, session: &SessionKey, traits: &[String]) -> Vec<(String, String, String)> {
        let asks = |record: &ProcessState| record.deferred_asks.keys().any(|(trait_name, _)| traits.contains(trait_name));
        if !self.read_at(ProcessRef::of(session), asks).unwrap_or(false) {
            return Vec::new();
        }
        self.write_existing(ProcessRef::of(session), |record| {
            let mut ended = Vec::new();
            record.deferred_asks.retain(|(trait_name, row), list| {
                let goes = traits.contains(trait_name);
                if goes {
                    ended.extend(list.iter().map(|ask| (trait_name.clone(), row.clone(), ask.key.clone())));
                }
                !goes
            });
            ended
        })
        .unwrap_or_default()
    }

    /// Records `ask` for `trait_name`'s `row` unless one with its key and routes is there already.
    pub(super) fn note_deferred(&self, process: &ProcessId, trait_name: String, row: String, ask: impl FnOnce() -> super::keyed_rows::DeferredAsk, key: &str, routes: &[String]) {
        self.write_key(process, |record| {
            let list = record.deferred_asks.entry((trait_name, row)).or_default();
            let ask = ask();
            // Two keyless calls share a key and are still two calls.
            let keyed = !super::resumable::program_call_key(key).is_empty();
            match list.iter_mut().find(|held| keyed && held.key == key && held.routes == routes) {
                Some(held) => {
                    held.program &= ask.program;
                    held.posted_to = held.posted_to.take().or(ask.posted_to);
                }
                None => list.push(ask),
            }
        });
    }

    /// Whether `session` is owed a recorded ask (EXEC-DIST-9): a call made in or for it, whichever process its answer
    /// steps, or a stream its own process holds. A `program/live` watch is no work.
    pub(super) fn holds_ask_of(&self, session: &str) -> bool {
        self.records.read().iter().any(|(process, slot)| {
            let own = process.viewer_id() == Some(session);
            slot.state.read().deferred_asks.values().flatten().any(|ask| {
                (own || !ask.stream) && ask.call.operator != "program/live" && super::resumable::call_key_session(&ask.key) == Some(Some(session))
            })
        })
    }

    /// The deferred asks of every process, as `(trait, ask)`.
    pub(super) fn all_deferred(&self) -> Vec<(String, super::keyed_rows::DeferredAsk)> {
        let mut all = Vec::new();
        self.each(|_, record| {
            all.extend(record.deferred_asks.iter().flat_map(|((trait_name, _), list)| list.iter().map(move |ask| (trait_name.clone(), ask.clone()))));
        });
        all
    }

    /// Ends the ask `key` of `trait_name`'s `row`; answers whether it held one and whether that left the row with none,
    /// `None` when the row held none at all.
    pub(super) fn end_deferred_ask(&self, process: ProcessRef<'_>, trait_name: &str, row: &str, key: &str) -> Option<(bool, bool)> {
        self.write_existing(process, |record| {
            let asks = &mut record.deferred_asks;
            let slot = (trait_name.to_string(), row.to_string());
            let list = asks.get_mut(&slot)?;
            let before = list.len();
            if super::resumable::program_call_key(key).is_empty() {
                if let Some(at) = list.iter().position(|ask| ask.key == key) {
                    list.remove(at);
                }
            } else {
                list.retain(|ask| ask.key != key);
            }
            let removed = list.len() < before;
            let emptied = list.is_empty() && before > 0;
            if list.is_empty() {
                asks.remove(&slot);
            }
            Some((removed, emptied))
        })
        .flatten()
    }

    /// Ends the asks of `trait_name`'s `row` that `event` answers under the payload key `answer`; answers whether that
    /// left the row with none, `None` when it held none.
    /// Whether the slot's last ask ended, and, when `named`, the service of a deferred call this completion ended with
    /// whether `event` is that call's failure route.
    pub(super) fn settle_deferred(&self, process: ProcessRef<'_>, trait_name: &str, row: &str, event: &str, (call, programs): (&str, Option<&str>), named: bool) -> Option<(bool, Option<(String, bool)>)> {
        if !self.read_at(process, |record| !record.deferred_asks.is_empty()).unwrap_or(false) {
            return None;
        }
        self.write_existing(process, |record| {
            let asks = &mut record.deferred_asks;
            let slot = (trait_name.to_string(), row.to_string());
            let list = asks.get_mut(&slot)?;
            let ends = |ask: &super::keyed_rows::DeferredAsk| ask.routes.iter().any(|r| r == event) && (ask.key == call || (ask.program && programs == Some(ask.key.as_str())));
            if !list.iter().any(ends) {
                return None;
            }
            let service = if named {
                list.iter().find(|ask| ends(ask) && ask.call.operator == "call-service").and_then(|ask| {
                    let service = ask.call.args.first().and_then(Value::as_str)?.to_string();
                    Some((service, ask.failure.as_deref() == Some(event)))
                })
            } else {
                None
            };
            list.retain(|ask| !ends(ask));
            let emptied = list.is_empty();
            if emptied {
                asks.remove(&slot);
            }
            Some((emptied, service))
        })
        .flatten()
    }
}

/// The table a session's trait instances live in: its record, which holds its renders too.
#[derive(Clone)]
pub(super) struct InstanceTables {
    pub(super) records: Arc<ProcessRecords>,
    #[cfg(feature = "wire-drivers")]
    pub(super) sockets: Arc<super::tls_sockets::TlsSockets>,
}

/// Each process's renders, which live in its record, and what no process owns of them (the content another process's
/// equal render shares). A call locks one record, then at most the shared index.
pub(super) struct Renders {
    records: Arc<ProcessRecords>,
    shared: crate::render_store::SharedRenders,
}

impl Renders {
    pub(super) fn new(records: Arc<ProcessRecords>) -> Self {
        Self { records, shared: crate::render_store::SharedRenders::default() }
    }

    /// The mark of a render write about to be sent to the process that owns what it changes.
    pub(super) fn made_to_send(&self) -> crate::render_store::Made {
        self.shared.made_to_send()
    }

    /// Make `write`, sent by a process that does not own `owner`'s renders, in them.
    pub(super) fn apply(&self, owner: &SessionKey, write: crate::render_store::RenderWrite) {
        use crate::render_store::RenderWrite;
        match write {
            RenderWrite::Paint { trait_name, entity_id, renders, flushed, judged_for, made } => {
                self.records.write(owner, |record| record.renders.record(&self.shared, (&trait_name, &entity_id), renders, &flushed, judged_for.as_ref(), made))
            }
            RenderWrite::Host { trait_name, slot, content, at } => self.host_painted_at(owner, &trait_name, &slot, content.as_ref(), at),
            RenderWrite::Forget { traits, at } => self.forget_traits_at(owner, traits.iter().map(String::as_str), at),
            RenderWrite::Clear { at } => self.clear_at(owner, at),
        }
    }

    /// Leave `write` for the process that owns `owner`'s renders, unless its session `ended`: asked under the record's
    /// lock, as an end marks the session before it drops the record (EXEC-DIST-9).
    pub(super) fn mail(&self, owner: &SessionKey, write: crate::render_store::RenderWrite, ended: impl Fn() -> bool) {
        self.records.write(owner, |record| {
            if !ended() {
                record.render_mail.push(write);
            }
        });
        if ended() {
            self.records.forget_ended(owner, ended);
        }
    }

    /// Make, in `owner`'s process, what was mailed to it.
    pub(super) fn drain(&self, owner: &SessionKey) {
        let mail = self.records.write_existing(ProcessRef::of(owner), |record| std::mem::take(&mut record.render_mail));
        for write in mail.into_iter().flatten() {
            self.apply(owner, write);
        }
    }

    /// `f` over the renders of the process `process` names, `None` when it has no record.
    fn with_part<R>(&self, process: Option<&SessionKey>, f: impl FnOnce(Option<&crate::render_store::ProcessRenders>) -> R) -> R {
        let mut f = Some(f);
        let read = process.and_then(|process| self.records.read(process, |record| (f.take().expect("f is taken once"))(Some(&record.renders))));
        match read {
            Some(answer) => answer,
            None => (f.take().expect("a record that was not read leaves f"))(None),
        }
    }

    pub(super) fn record(&self, viewer: &SessionKey, trait_name: &str, entity_id: &str, renders: Vec<crate::render_store::Painted>, flushed: &BindingContext, judged_for: Option<&Value>) {
        if renders.is_empty() {
            return;
        }
        let made = self.shared.made_here();
        self.records.write(viewer, |record| record.renders.record(&self.shared, (trait_name, entity_id), renders, flushed, judged_for, made));
    }

    pub(super) fn share_with_previous(&self, trait_name: &str, entity_id: &str, slot: &str, content: Value) -> Value {
        let process = crate::render_store::owner_of(entity_id);
        self.with_part(process.as_ref(), |own| crate::render_store::share_with_previous(own, &self.shared, trait_name, entity_id, slot, content))
    }

    pub(super) fn share_source_with_previous(&self, trait_name: &str, entity_id: &str, slot: &str, source: Value) -> Value {
        let process = crate::render_store::owner_of(entity_id);
        self.with_part(process.as_ref(), |own| crate::render_store::share_source_with_previous(own, &self.shared, trait_name, entity_id, slot, source))
    }

    pub(super) fn map_memo(&self, process: Option<&SessionKey>, trait_name: &str, entity_id: &str, slot: &str) -> orbital_core_eval::evaluator::map_memo::SharedMapMemo {
        match process {
            Some(process) => self.records.write(process, |record| record.renders.map_memo(&self.shared, trait_name, entity_id, slot)),
            None => crate::render_store::fresh_map_memo(&self.shared, trait_name, slot),
        }
    }

    /// A memo nothing keeps, for a render in a process that does not own the slot's renders.
    pub(super) fn unkept_memo(&self, trait_name: &str, slot: &str) -> orbital_core_eval::evaluator::map_memo::SharedMapMemo {
        crate::render_store::fresh_map_memo(&self.shared, trait_name, slot)
    }

    /// What `trait_name` shows on each slot for `entity_id`: the kernel's own renders, and the host's paints of the
    /// slots it painted since, in paint order. With `reader`, a viewer's id, nothing drawn over the rows another one reads.
    pub(super) fn shown(&self, session: Option<&str>, trait_name: &str, entity_id: &str, reader: Option<&Value>) -> Vec<(String, Value)> {
        let held = crate::render_store::owner_of(entity_id);
        let mut out = self.with_part(held.as_ref(), |part| part.map(|part| part.held_slots(trait_name, entity_id, reader)).unwrap_or_default());
        let painted = SessionKey::of(session).ok();
        out.extend(self.with_part(painted.as_ref(), |part| part.map(|part| part.host_painted_slots(trait_name)).unwrap_or_default()));
        out
    }

    /// Whether `trait_name` shows, for `entity_id`, a drawing over the rows one viewer reads.
    pub(super) fn holds_judged(&self, trait_name: &str, entity_id: &str) -> bool {
        self.with_part(crate::render_store::owner_of(entity_id).as_ref(), |part| part.is_some_and(|part| part.holds_judged(trait_name, entity_id)))
    }

    pub(super) fn shows_guest_view(&self, session: Option<&str>, trait_name: &str) -> bool {
        let process = SessionKey::of(session).ok();
        self.with_part(process.as_ref(), |part| part.is_some_and(|part| part.shows_guest_view(trait_name)))
    }

    pub(super) fn host_painted(&self, viewer: &SessionKey, trait_name: &str, slot: &str, content: Option<&Value>) {
        self.host_painted_at(viewer, trait_name, slot, content, self.shared.made_here().at);
    }

    fn host_painted_at(&self, viewer: &SessionKey, trait_name: &str, slot: &str, content: Option<&Value>, at: u64) {
        if content.is_some_and(|content| !content.is_null()) {
            self.records.write(viewer, |record| {
                record.renders.hear(&self.shared);
                record.renders.host_painted(trait_name, slot, content, at)
            });
        } else {
            self.records.write_existing(ProcessRef::of(viewer), |record| {
                record.renders.hear(&self.shared);
                record.renders.host_painted(trait_name, slot, content, at)
            });
        }
    }

    pub(super) fn forget_traits<'a>(&self, viewer: &SessionKey, traits: impl IntoIterator<Item = &'a str>) {
        self.forget_traits_at(viewer, traits, self.shared.made_here().at);
    }

    fn forget_traits_at<'a>(&self, viewer: &SessionKey, traits: impl IntoIterator<Item = &'a str>, at: u64) {
        // A write not yet heard is marked before the instances it names are gone.
        self.records.write_existing(ProcessRef::of(viewer), |record| {
            record.renders.hear(&self.shared);
            record.renders.forget_traits(traits, at)
        });
    }

    pub(super) fn clear(&self, viewer: &SessionKey) {
        self.clear_at(viewer, self.shared.made_here().at);
    }

    fn clear_at(&self, viewer: &SessionKey, at: u64) {
        self.records.write_existing(ProcessRef::of(viewer), |record| record.renders.clear(at));
    }

    /// A kernel write to each of `entity_types`; each process hears it in its own turn.
    pub(super) fn mark_rows_changed(&self, entity_types: &std::collections::BTreeSet<String>) {
        self.shared.note_rows_changed(entity_types);
    }

    pub(super) fn take_rows_written(&self, process: &SessionKey, mine: impl Fn(&str) -> Option<String>) -> std::collections::BTreeMap<String, std::collections::BTreeSet<String>> {
        self.records.write_existing(ProcessRef::of(process), |record| {
            record.renders.hear(&self.shared);
            record.renders.take_rows_written(mine)
        })
        .unwrap_or_default()
    }

    /// The repaints of `process`'s renders. They run with its instances taken out of the record, so the readers they
    /// call reach the record as any other would.
    pub(super) fn stale<M, L, E, EV, RU, RL>(&self, process: &SessionKey, reads: crate::render_store::StaleReads<'_, M, L, E, EV, RU, RL>) -> Vec<crate::render_store::Stale>
    where
        M: Fn(&str) -> Option<String>,
        L: Fn(&str) -> bool,
        E: Fn(&str, &str) -> Option<Value>,
        EV: Fn(&str, &str) -> Value,
        RU: Fn(&str, &BindingContext, &Value, crate::render_store::Judged) -> BindingContext,
        RL: Fn(&BindingContext, &Value) -> BindingContext,
    {
        let Some(mut lent) = self.records.write_existing(ProcessRef::of(process), |record| {
            record.renders.hear(&self.shared);
            record.renders.lend()
        }) else {
            return Vec::new();
        };
        let out = lent.stale(&self.shared, reads);
        self.records.write(process, |record| record.renders.take_back(lent));
        out
    }

    pub(super) fn instance_count(&self) -> usize {
        self.records.count(|record| record.renders.instance_count())
    }

    pub(super) fn map_count(&self) -> usize {
        self.records.count(|record| record.renders.map_count())
    }

    pub(super) fn host_paint_count(&self) -> usize {
        self.records.count(|record| record.renders.host_paint_count())
    }

    pub(super) fn rows_written_count(&self) -> usize {
        self.records.count(|record| record.renders.rows_written_count())
    }

    pub(super) fn slot_count(&self) -> usize {
        self.records.count(|record| record.renders.slot_count())
    }

    #[cfg(test)]
    pub(super) fn held_for(&self, process: &SessionKey) -> usize {
        self.records.read(process, |record| record.renders.held()).unwrap_or(0)
    }

    #[cfg(test)]
    pub(super) fn kept(&self, trait_name: &str, entity_id: &str, slot: &str) -> Option<(Value, Value)> {
        let process = crate::render_store::owner_of(entity_id)?;
        self.records.read(&process, |record| record.renders.kept(trait_name, entity_id, slot)).flatten()
    }
}

/// The page a session opened by its last route mount, with the route and that route's params it opened it with: what
/// every later lifecycle run of the page in the session carries again (EXEC-DIST-15).
#[derive(Clone, Debug)]
pub(super) struct SessionPage {
    pub(super) page: Arc<str>,
    pub(super) route: Arc<str>,
    pub(super) params: Value,
}

/// Whether `trait_name`, declared as `def`, is linked to `entity_type`; a trait that names no entity is its own.
pub(super) fn linked_to(def: Option<&Arc<TraitDefinition>>, trait_name: &str, entity_type: &str) -> bool {
    def.and_then(|def| def.linked_entity.as_deref()).unwrap_or(trait_name) == entity_type
}

/// What a session's end took from the instance tables.
#[derive(Default)]
pub(super) struct Dropped {
    /// The traits whose state it held.
    pub(super) held: std::collections::BTreeSet<String>,
    /// The rows it left waiting on a keyed ask, `(trait, row)`: an ended session's mark keeps both (EXEC-DIST-9).
    pub(super) waiting: Vec<(String, String)>,
    /// The `(trait, row)` of every instance it held, `row` as the program names it.
    pub(super) rows: Vec<(String, String)>,
}

/// Drop everything `session` owned from the instance tables; the program session owns what is never dropped.
/// `contain` runs each part of the drop so a part that fails loses none of what the others collected.
pub(super) fn drop_session_instances(tables: &InstanceTables, session: &SessionKey, now: f64, mut contain: impl FnMut(&str, &mut dyn FnMut())) -> Dropped {
    let InstanceTables {
        records,
        #[cfg(feature = "wire-drivers")]
        sockets,
    } = tables;
    let Some(id) = session.viewer_id() else {
        return Dropped::default();
    };
    #[cfg(feature = "wire-drivers")]
    contain("sockets", &mut || sockets.end_session(id));
    let mut dropped = Dropped::default();
    let mut record = None;
    let mut window = None;
    contain("instances", &mut || (record, window) = records.end_session_record(session, id));
    contain("live frames", &mut || {
        let ended = window.take().map(|mut frames| {
            frames.abandon_judging();
            frames
        });
        if let Some(frames) = ended.filter(|frames| frames.has_unsent()) {
            records.keep_ended_live(id, frames, now);
        }
    });
    let Some(mut record) = record else {
        return dropped;
    };
    contain("held instances", &mut || {
        for state in record.states.instances() {
            dropped.held.insert(state.trait_name.clone());
            if let Some(row) = state.entity_id.as_deref() {
                dropped.rows.push((state.trait_name.clone(), row.to_string()));
            }
        }
    });
    contain("waiting rows", &mut || {
        let asks = std::mem::take(&mut record.deferred_asks);
        dropped.waiting.extend(asks.into_iter().filter(|(_, asks)| !asks.is_empty()).map(|((trait_name, row), _)| (trait_name, session.held_key(&row))));
    });
    dropped
}

/// Holds a dispatch's viewer locale; dropping it clears the slot. JS twin: `OrbitalEventRequest.locale`.
pub struct LocaleGuard {
    pub(super) scratch: Arc<run_scratch::RunScratch>,
}

impl Drop for LocaleGuard {
    fn drop(&mut self) {
        *self.scratch.dispatch_locale.write() = None;
    }
}

impl Drop for DispatchStamp {
    fn drop(&mut self) {
        if let Some(scratch) = &self.scratch {
            *scratch.dispatch_now.write() = None;
        }
    }
}

#[cfg(test)]
mod session_end_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config())
    }

    fn key(session: &str) -> SessionKey {
        SessionKey::viewer(session).expect("an ordinary viewer id")
    }

    /// Binds a theme, a locale, a page and an identity to the session `turn` steps in; answers that session.
    fn bind_viewer(kernel: &RuntimeKernel, turn: &crate::kernel::Turn<'_>) -> SessionKey {
        let session = turn.session_key().expect("a viewer session is named");
        kernel.records.set_theme(&session, Some(Arc::from("dark")));
        kernel.records.set_locale(&session, Some(Arc::from("ar")));
        turn.record_session_page("Home", "/");
        kernel.records.set_identity(&session, super::super::identity_session::IdentityBinding::Anonymous);
        session
    }

    fn holds_viewer(kernel: &RuntimeKernel, session: &SessionKey) -> [bool; 4] {
        [
            kernel.records.theme(session).is_some(),
            kernel.records.locale(session).is_some(),
            kernel.records.page(session).is_some(),
            kernel.records.identity(session).is_some(),
        ]
    }

    #[test]
    fn a_scratch_sessions_theme_page_and_identity_go_with_its_guard() {
        let kernel = kernel();
        let session = {
            let scratch = kernel.enter_scratch_session();
            let session = bind_viewer(&kernel, &kernel.host_turn(scratch.scratch_id()));
            assert_eq!(holds_viewer(&kernel, &session), [true; 4], "control: the scratch session bound them");
            session
        };
        assert_eq!(holds_viewer(&kernel, &session), [false; 4], "a dropped scratch session's theme, page or identity is still held");
    }

    #[test]
    fn control_a_named_sessions_theme_page_and_identity_outlive_its_guard() {
        let kernel = kernel();
        {
            bind_viewer(&kernel, &kernel.host_turn(Some("ana")));
        }
        assert_eq!(holds_viewer(&kernel, &key("ana")), [true; 4]);
    }

    #[test]
    fn a_freed_sessions_theme_page_and_identity_go_with_it() {
        let kernel = kernel();
        {
            bind_viewer(&kernel, &kernel.host_turn(Some("ana")));
        }
        kernel.free_session("ana");
        assert_eq!(holds_viewer(&kernel, &key("ana")), [false; 4]);
    }

    #[test]
    fn a_sessions_published_values_are_read_without_its_record() {
        let kernel = kernel();
        let session = bind_viewer(&kernel, &kernel.host_turn(Some("ana")));
        kernel.records.remember_request_locale("ana", "sl");
        let (done, waited) = std::sync::mpsc::channel();
        let answered = kernel.records.write(&session, |_| {
            let (kernel, session) = (Arc::clone(&kernel), session.clone());
            std::thread::spawn(move || {
                let read = (holds_viewer(&kernel, &session), kernel.records.request_locale("ana"));
                done.send(read).expect("the test still listens");
            });
            waited.recv_timeout(std::time::Duration::from_secs(5)).ok()
        });
        assert_eq!(answered, Some(([true; 4], Some(Arc::from("sl")))), "the read waited on ana's record");
    }

    /// The rows `ana` is told were written after `Task` is written and `gone` is forgotten.
    fn told_after_forgetting(gone: &str) -> Vec<String> {
        let kernel = kernel();
        let session = bind_viewer(&kernel, &kernel.host_turn(Some("ana")));
        let source = Value::string("x".to_string());
        kernel.renders.record(&session, "List", "r1", vec![("main".to_string(), source.clone(), source, None)], &Default::default(), None);
        kernel.renders.mark_rows_changed(&std::collections::BTreeSet::from(["Task".to_string()]));
        kernel.renders.forget_traits(&session, [gone]);
        kernel.renders.take_rows_written(&session, |held| Some(held.to_string())).into_keys().collect()
    }

    #[test]
    fn a_write_heard_late_is_still_told_after_its_trait_is_forgotten() {
        assert_eq!(told_after_forgetting("List"), vec!["r1".to_string()]);
    }

    #[test]
    fn control_a_write_is_told_when_another_trait_is_forgotten() {
        assert_eq!(told_after_forgetting("Other"), vec!["r1".to_string()]);
    }

    #[test]
    fn a_row_write_takes_no_other_processs_record() {
        let kernel = kernel();
        let session = bind_viewer(&kernel, &kernel.host_turn(Some("ana")));
        let (done, waited) = std::sync::mpsc::channel();
        let answered = kernel.records.write(&session, |_| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                kernel.renders.mark_rows_changed(&std::collections::BTreeSet::from(["Task".to_string()]));
                done.send(()).expect("the test still listens");
            });
            waited.recv_timeout(std::time::Duration::from_secs(5)).ok()
        });
        assert_eq!(answered, Some(()), "the write waited on ana's record");
    }

    #[test]
    fn listing_processes_takes_no_processs_record() {
        let kernel = kernel();
        let session = bind_viewer(&kernel, &kernel.host_turn(Some("ana")));
        let listed = kernel.process_rows().len();
        assert!(listed >= 2, "control: the program and ana are listed");
        let (done, waited) = std::sync::mpsc::channel();
        let answered = kernel.records.write(&session, |_| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || done.send(kernel.process_rows().len()).expect("the test still listens"));
            waited.recv_timeout(std::time::Duration::from_secs(5)).ok()
        });
        assert_eq!(answered, Some(listed), "the listing waited on ana's record");
    }

    #[test]
    fn a_revived_session_publishes_nothing_of_its_ended_life() {
        let kernel = kernel();
        bind_viewer(&kernel, &kernel.host_turn(Some("ana")));
        kernel.free_session("ana");
        kernel.revive_session("ana");
        let ana = key("ana");
        assert!(kernel.records.identity(&ana).is_none() && kernel.records.page(&ana).is_none());
        bind_viewer(&kernel, &kernel.host_turn(Some("ana")));
        assert!(kernel.records.identity(&ana).is_some() && kernel.records.page(&ana).is_some(), "control: the new life publishes");
    }

    /// Puts one entry in each of the four tables of `session`'s record: its mount, postponed mail, deadlines and deferred asks.
    fn fill_record(kernel: &RuntimeKernel, session: &SessionKey) {
        let row = || ("T".to_string(), "r1".to_string());
        kernel.records.with_mount(session, |mount| {
            mount.awaiting.insert("T".to_string());
        });
        kernel.records.postpone(session, row(), Box::new(super::super::owners::SentUnit::resting_at("T", "r1")));
        kernel.records.rearm_deadline(session, "T", "tick", row(), Some(1.0));
        let ask = super::super::keyed_rows::DeferredAsk {
            program: false,
            posted_to: None,
            failure: None,
            key: "k1".to_string(),
            routes: vec!["DONE".to_string()],
            call: crate::resumable::DeferredCall { operator: "os/http".to_string(), args: Vec::new() },
            stream: false,
            seq: kernel.deferred_asks_mark(),
        };
        kernel.records.write(session, |record| record.deferred_asks.entry(row()).or_default().push(ask));
    }

    /// What the record of `session` holds in the four tables; zeros when it has no record.
    fn held_in_record(kernel: &RuntimeKernel, session: &SessionKey) -> [usize; 4] {
        kernel
            .records
            .read(session, |record| {
                [
                    record.mount.awaiting.len(),
                    record.postponed.len(),
                    kernel.records.armed.rows_of(ProcessRef::of(session)),
                    record.deferred_asks.len(),
                ]
            })
            .unwrap_or([0; 4])
    }

    #[test]
    fn a_session_end_drops_one_record_that_holds_every_table() {
        let kernel = kernel();
        fill_record(&kernel, &key("ana"));
        fill_record(&kernel, &key("ben"));
        assert_eq!(held_in_record(&kernel, &key("ana")), [1; 4], "control: ana's record holds one entry in each table");
        kernel.free_session("ana");
        assert_eq!(held_in_record(&kernel, &key("ana")), [0; 4], "a freed session's record still holds mounts, mail, deadlines or asks");
        assert_eq!(held_in_record(&kernel, &key("ben")), [1; 4], "control: another live session keeps its entries");
        assert_eq!(kernel.records.armed_rows(), 1, "the deadline count reads through the records");
        assert_eq!(kernel.records.deferred_count(), 1, "the deferred ask count reads through the records");
    }

    fn viewing_kernel() -> Arc<RuntimeKernel> {
        let kernel = kernel();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "views", "typeContractVersion": 1, "orbitals": [{
                "name": "Ui",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "View", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "NOOP" }] } }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn hold_view(kernel: &RuntimeKernel, session: &str) {
        kernel.host_turn(Some(session)).create_instance("View", RUNTIME_SINGLETON, 0).expect("the instance is made");
    }

    fn views_in(kernel: &RuntimeKernel, session: &str) -> Option<usize> {
        kernel.records.read(&key(session), |record| record.states.instances().count())
    }

    #[test]
    fn a_session_end_takes_its_instances_with_its_record() {
        let kernel = viewing_kernel();
        hold_view(&kernel, "ana");
        hold_view(&kernel, "ben");
        assert_eq!((views_in(&kernel, "ana"), kernel.records.state_count()), (Some(1), 2), "control: each session's record holds its own instance");
        kernel.free_session("ana");
        assert_eq!(views_in(&kernel, "ana"), None, "a freed session's record still holds its instances");
        assert_eq!(views_in(&kernel, "ben"), Some(1), "control: another live session keeps its instance");
        assert_eq!(kernel.records.state_count(), 1, "the instance count reads through the records");
    }

    #[test]
    fn introspection_answers_only_the_sessions_own_instances() {
        let kernel = viewing_kernel();
        hold_view(&kernel, "ana");
        hold_view(&kernel, "ben");
        let turn = kernel.host_turn(Some("ana"));
        let Value::Array(rows) = turn.session_instances("View") else { panic!("the instances are an array") };
        assert_eq!(rows.len(), 1, "a second session's instance is listed in ana's");
        let by_trait = orbital_core_base::json_value::value_to_json(&Value::array(kernel.instances_by_trait()));
        assert_eq!((by_trait[0]["instances"].as_f64(), by_trait[0]["sessions"].as_f64()), (Some(2.0), Some(2.0)), "control: the program-wide count sees both sessions");
        assert_eq!(by_trait[0]["processes"], serde_json::json!([{ "process": "session", "instances": 2 }]), "the count names the process kind that holds each instance");
        assert_eq!(by_trait[0]["waits"], serde_json::json!([{ "on": "session: nothing", "instances": 2 }]), "the count names what each instance waits on");
    }

    fn fill_frames(kernel: &RuntimeKernel, session: &SessionKey) {
        kernel.records.write(session, |record| {
            record.frames.insert_at("T", "r1", SharedEntity::empty_object());
            record.carried_rows.insert(("T".to_string(), "r1".to_string()), "row".to_string());
        });
    }

    fn held_frames(kernel: &RuntimeKernel, session: &SessionKey) -> [usize; 2] {
        kernel.records.read(session, |record| [record.frames.len(), record.carried_rows.len()]).unwrap_or([0; 2])
    }

    #[test]
    fn a_session_end_leaves_its_frames_and_carried_rows_nowhere_and_a_live_sessions_stay() {
        let kernel = kernel();
        fill_frames(&kernel, &key("ana"));
        fill_frames(&kernel, &key("ben"));
        assert_eq!(held_frames(&kernel, &key("ana")), [1; 2], "control: ana's record holds a frame and a carried row");
        kernel.free_session("ana");
        assert_eq!(held_frames(&kernel, &key("ana")), [0; 2], "a freed session's frames or carried rows are still held");
        assert_eq!(held_frames(&kernel, &key("ben")), [1; 2], "control: another live session keeps its frames and carried rows");
        assert!(kernel.frame_sessions().iter().all(|session| session != "ana"), "an ended session still names a frame");
    }

    fn removed_for(kernel: &RuntimeKernel) -> Vec<Option<String>> {
        kernel
            .records
            .records
            .read()
            .iter()
            .flat_map(|(owner, record)| {
                let removed = record.state.read().removed_rows.len();
                std::iter::repeat_n(owner.viewer_id().map(str::to_string), removed)
            })
            .collect()
    }

    fn note_removed(kernel: &RuntimeKernel, session: &str) {
        kernel.records.write(&key(session), |record| record.removed_rows.push("Row\u{1e}r1".to_string()));
    }

    #[test]
    fn a_freed_sessions_unreported_removed_rows_go_with_it() {
        let kernel = kernel();
        note_removed(&kernel, "ana");
        note_removed(&kernel, "ben");
        kernel.free_session("ana");
        assert_eq!(removed_for(&kernel), vec![Some("ben".to_string())], "a freed session's removed rows are still held");
    }

    #[test]
    fn control_a_live_sessions_removed_rows_outlive_its_guard() {
        let kernel = kernel();
        {
            let _turn = kernel.host_turn(Some("ana"));
            note_removed(&kernel, "ana");
        }
        assert_eq!(removed_for(&kernel), vec![Some("ana".to_string())]);
    }

    #[test]
    fn a_scratch_sessions_removed_rows_go_with_its_guard() {
        let kernel = kernel();
        {
            let scratch = kernel.enter_scratch_session();
            let session = scratch.scratch_id().expect("a scratch session is entered").to_string();
            note_removed(&kernel, &session);
            assert_eq!(removed_for(&kernel).len(), 1, "control: the scratch session noted its removed row");
        }
        assert!(removed_for(&kernel).is_empty(), "a dropped scratch session's removed rows are still held");
    }

    #[test]
    fn a_scratch_session_is_ended_once_its_guard_drops() {
        let kernel = kernel();
        let session = {
            let scratch = kernel.enter_scratch_session();
            let session = scratch.scratch_id().expect("a scratch session is entered").to_string();
            assert!(!kernel.session_ended(&session), "control: a held scratch session is live");
            session
        };
        assert!(kernel.session_ended(&session), "a dropped scratch session is not ended");
        assert!(!kernel.session_ended("scratch-x") && !kernel.session_ended("scratch-01") && !kernel.session_ended("scratch-99"), "an id this kernel never issued reads as ended");
    }

    #[test]
    fn a_session_spelled_like_a_scratch_one_is_not_scratch_without_the_owners_record() {
        let kernel = kernel();
        drop(kernel.enter_scratch_session());
        kernel.set_ended_session_expiry(Some(std::time::Duration::from_secs(60)));
        for named in ["scratch-1", "scratch-00", "scratch-"] {
            assert!(!kernel.session_ended(named), "{named} was read as a dropped scratch session from its spelling");
        }
        assert!(kernel.session_ended("scratch-0"), "control: the minted and dropped scratch session is ended");
        kernel.set_ended_session_expiry(Some(std::time::Duration::ZERO));
        assert!(!kernel.session_ended("scratch-0"), "a dropped scratch session's record outlived the declared expiry");
    }

    /// `Src`'s `GO` emits `OPEN` with the payload's key; the page trait `SessionRow` and, with `program_wide`, the boot
    /// trait `Keyed` hear it `per` that key and move to `open`, so the row is not quiet.
    fn keyed_rows(program_wide: bool) -> Arc<RuntimeKernel> {
        let kernel = kernel();
        kernel.register_schema(keyed_rows_schema(program_wide)).unwrap();
        kernel
    }

    fn keyed_rows_schema(program_wide: bool) -> OrbitalSchema {
        use orbital_core_base::json_value::from_json_value;
        use serde_json::json;
        let listener = |name: &str| json!({ "name": name, "linkedEntity": "Row",
            "listens": [{ "event": "OPEN", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Src" }, "key": ["str/concat", "", "@payload.key"] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "open" }],
                "transitions": [{ "from": "idle", "to": "open", "event": "OPEN", "effects": [] }] } });
        let mut traits = vec![
            json!({ "name": "Src", "linkedEntity": "Row",
                "emits": [{ "event": "OPEN", "payloadSchema": [{ "name": "key", "type": "string", "required": true }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "OPEN", { "key": "@payload.key" }]] }] } }),
            listener("SessionRow"),
        ];
        let mut pages = vec![json!({ "name": "Home", "path": "/", "traits": [{ "ref": "Src" }, { "ref": "SessionRow" }] })];
        if program_wide {
            traits.push(listener("Keyed"));
            pages.push(json!({ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Keyed" }] }));
        }
        from_json_value(&json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{ "name": "Rows",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": traits, "pages": pages }] }))
        .unwrap()
    }

// Regression guard: passes on today's main; red if instance_holder follows the state record for an unplaced row.
    #[test]
    fn an_unplaced_keyed_rows_frames_are_where_the_client_fold_paints_them() {
        // A browser's copy is no process of its own (a served kernel's route-page row is one, EXEC-DIST-9).
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Client, store, crate::support::config());
        kernel.register_schema(keyed_rows_schema(false)).unwrap();
        kernel.program_turn().with_frames_mut("SessionRow", "r1", |frames| frames.insert_at("SessionRow", "r1", SharedEntity::empty_object()));
        assert!(kernel.records.read(&SessionKey::Program, |record| record.frames.get_at("SessionRow", "r1").is_some()).unwrap_or(false));
    }

    /// EXEC-CONC-10, G-CROSS-1178: a later step of a keyed row the trait already holds reads the row, then waits on its
    /// host; its replay reads the row again before it asks anything else.
    #[test]
    fn a_keyed_rows_step_that_waits_on_its_host_replays_from_its_row_read() {
        use crate::resumable::{BlockingHost, HostAnswered, IoAnswer, IoReply, IoRequest, Progress};
        // An `[identity]` row steps in its caller's run; a route page's other keyed rows are processes of their own (EXEC-DIST-9).
        let mut schema = serde_json::to_value(keyed_identity_schema("runtime")).unwrap();
        let orbital = &mut schema["orbitals"][0];
        orbital["traits"][1]["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "open", "to": "open", "event": "OPEN", "effects": [["audio/play-sound", "chime"]] }));
        let cache = Arc::new(InMemoryEntityCache::new());
        let config = crate::config::KernelConfig { substrate_handler: Some(Arc::new(HostAnswered)), runtime_rows_in_kernel: true, ..crate::support::config() };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, config);
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&schema).unwrap()).unwrap();
        let turn = kernel.host_turn(Some("s1"));
        let mut asked_host = 0;
        for _ in 0..2 {
        let mut progress = turn.start_dispatch("SessionRow", Some("k1"), "OPEN", Value::Null, None, None).unwrap();
        while let Progress::Await { continuation, requests } = progress {
            let replies = requests
                .iter()
                .map(|pending| IoReply {
                    id: pending.id,
                    answer: match &pending.request {
                        IoRequest::Substrate { .. } => {
                            asked_host += 1;
                            IoAnswer::Substrate(Ok(Value::Null))
                        }
                        other => BlockingHost { source: cache.as_ref(), service: None, substrate: None }.answer(other),
                    },
                })
                .collect();
            progress = kernel.resume(continuation, replies).unwrap();
        }
        }
        assert_eq!(asked_host, 1, "the second step asked its host once and went on");
        assert!(holds_open(&kernel, Some("s1"), "SessionRow", "k1"));
    }

    fn open_row(kernel: &RuntimeKernel, session: &str, key: &str) {
        use orbital_core_base::json_value::from_json_value;
        let turn = kernel.host_turn(Some(session));
        turn.dispatch("Src", None, "GO", from_json_value(&serde_json::json!({ "key": key })).unwrap()).unwrap();
    }

    /// Whether `session` (`None`: the program session) holds `trait_name`'s row `row` open.
    fn holds_open(kernel: &RuntimeKernel, session: Option<&str>, trait_name: &str, row: &str) -> bool {
        let turn = kernel.host_turn(session);
        turn.get_state(trait_name, Some(row)).is_some_and(|state| state.current_state == "open")
    }

    fn entity_row(kernel: &RuntimeKernel, id: &str) -> bool {
        kernel.entity_source().find("Row", id).unwrap().is_some()
    }

    /// EXEC-DIST-9 with EXEC-STEP-1a: a session's end drops no keyed row, one whose payload-chosen key ends like that
    /// session's suffix included.
    #[test]
    fn a_sessions_end_drops_no_keyed_row_whatever_its_key_ends_like() {
        let kernel = keyed_rows(true);
        let lookalike = format!("x{SESSION_SEPARATOR}ana");
        open_row(&kernel, "ben", &lookalike);
        open_row(&kernel, "ana", "own");
        assert!(holds_open(&kernel, None, "Keyed", &lookalike) && holds_open(&kernel, None, "SessionRow", "own"), "control: both rows were opened");
        kernel.free_session("ana");
        assert!(holds_open(&kernel, None, "Keyed", &lookalike), "the lookalike row went with ana");
        assert!(holds_open(&kernel, None, "SessionRow", "own"), "the row ana opened went with her");
    }

    /// EXEC-DIST-9 with EXEC-STEP-1a: rows `x<sep>ana` and `x` are two instances, whichever session made each.
    #[test]
    fn a_row_whose_key_looks_like_a_session_suffix_is_its_own_row() {
        let kernel = keyed_rows(true);
        let lookalike = format!("x{SESSION_SEPARATOR}ana");
        open_row(&kernel, "ben", &lookalike);
        assert!(holds_open(&kernel, None, "Keyed", &lookalike), "control: the row exists");
        assert!(!kernel.frame_sessions().iter().any(|session| session == "ana"), "a row's key made ana look like a frame holder");
        assert!(!holds_open(&kernel, None, "SessionRow", "x"), "the lookalike key made row x");
        open_row(&kernel, "ana", "x");
        assert!(holds_open(&kernel, None, "SessionRow", "x") && holds_open(&kernel, None, "SessionRow", &lookalike), "the two rows are not two");
    }

    /// EXEC-STEP-1b with EXEC-DIST-9: a keyed row that is not quiet, and its entity row, outlive the session that made it.
    #[test]
    fn a_keyed_row_and_its_entity_row_outlive_the_session_that_made_it() {
        let kernel = keyed_rows(false);
        open_row(&kernel, "ana", "solo");
        assert!(holds_open(&kernel, Some("ana"), "SessionRow", "solo") && entity_row(&kernel, "solo"), "control: the row and its entity row exist");
        kernel.free_session("ana");
        assert!(holds_open(&kernel, None, "SessionRow", "solo"), "the row went with ana");
        assert!(entity_row(&kernel, "solo"), "the entity row went with ana");
    }

    #[test]
    fn every_session_steps_the_one_process_of_a_key() {
        let kernel = keyed_rows(false);
        open_row(&kernel, "ana", "k");
        let made_by_ana = kernel.owner_of_site("SessionRow", "k");
        open_row(&kernel, "ben", "k");
        assert_ne!(made_by_ana, ProcessId::Program, "the row is no process of its own");
        assert!(kernel.records.state_in(ProcessRef::Row("SessionRow", "k"), "SessionRow", "k").is_some(), "the row's record holds no instance");
        assert_eq!(made_by_ana, kernel.owner_of_site("SessionRow", "k"));
        assert!(!kernel.frame_sessions().iter().any(|session| session == "ana" || session == "ben"), "a session holds the row's frame");
    }

    #[test]
    fn a_route_pages_row_back_at_its_defaults_is_dropped_whoever_made_it() {
        let mut schema = serde_json::to_value(keyed_rows_schema(false)).unwrap();
        schema["orbitals"][0]["traits"][1]["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "open", "to": "idle", "event": "OPEN", "effects": [] }));
        let kernel = kernel();
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&schema).unwrap()).unwrap();
        open_row(&kernel, "ana", "k");
        assert!(entity_row(&kernel, "k"), "control: a busy row is held");
        open_row(&kernel, "ben", "k");
        assert!(!entity_row(&kernel, "k"), "a quiet row was kept");
    }

    #[test]
    fn a_clients_carried_copy_does_not_set_a_shared_rows_state() {
        let kernel = keyed_rows(false);
        open_row(&kernel, "ana", "k");
        let carried = crate::effects::response::TraitFrom { r#trait: "SessionRow".to_string(), from: "idle".to_string(), event: None };
        kernel.host_turn(Some("ben")).seed_leg(&[carried], None, Some("k"));
        assert!(holds_open(&kernel, None, "SessionRow", "k"), "ben's copy rewound the row");
    }

    #[test]
    fn a_route_pages_identity_row_ends_with_its_session() {
        let kernel = keyed_identity_rows("persistent");
        open_row(&kernel, "ana", "solo");
        assert!(holds_open(&kernel, Some("ana"), "SessionRow", "solo"), "control: ana holds her row");
        assert!(!holds_open(&kernel, None, "SessionRow", "solo"), "an identity row became a shared process");
        kernel.free_session("ana");
        assert!(!holds_open(&kernel, Some("ana"), "SessionRow", "solo"));
        assert!(entity_row(&kernel, "solo"), "control: no `.lolo` line deletes a persistent row");
    }

    #[test]
    fn control_a_keyed_rows_entity_row_stays_while_another_session_holds_it() {
        let kernel = keyed_rows(false);
        open_row(&kernel, "ana", "both");
        open_row(&kernel, "ben", "both");
        kernel.free_session("ana");
        assert!(holds_open(&kernel, Some("ben"), "SessionRow", "both"));
        assert!(entity_row(&kernel, "both"));
    }

    /// [`keyed_rows`] with its entity the `[identity]` of `persistence`.
    fn keyed_identity_rows(persistence: &str) -> Arc<RuntimeKernel> {
        let kernel = kernel();
        kernel.register_schema(keyed_identity_schema(persistence)).unwrap();
        kernel
    }

    fn keyed_identity_schema(persistence: &str) -> OrbitalSchema {
        let mut schema = serde_json::to_value(keyed_rows_schema(false)).unwrap();
        schema["orbitals"][0]["entity"] = serde_json::json!({ "name": "Row", "persistence": persistence, "identity": true, "read_policy": true, "access_waivers": { "create_anyone": true }, "update_policy": true, "delete_policy": true,
            "fields": [{ "name": "id", "type": "string" }] });
        orbital_core_base::json_value::from_json_value(&schema).unwrap()
    }

    /// Binds `cara` with a held identity row, and answers a probe for whether her session still holds one.
    fn cara_holds_a_row(kernel: &RuntimeKernel) -> impl Fn() -> bool + '_ {
        use super::super::identity_session::IdentityBinding;
        let cara = key("cara");
        kernel.records.set_identity(&cara, IdentityBinding::Subject { subject: Arc::from("u1"), user: Some(orbital_core_base::value::Value::string("row")) });
        move || matches!(kernel.records.identity(&cara), Some(IdentityBinding::Subject { user: Some(_), .. }))
    }

    // EXEC-IDENTITY-1: a `[runtime]` identity row and the binding holding it are the session's, and go with it.
    #[test]
    fn a_session_end_drops_the_runtime_identity_row_and_what_the_session_held() {
        use super::super::identity_session::IdentityBinding;
        let kernel = keyed_identity_rows("runtime");
        open_row(&kernel, "ana", "solo");
        assert!(entity_row(&kernel, "solo"), "control: the identity row exists");
        kernel.records.set_identity(&key("ana"), IdentityBinding::Subject { subject: Arc::from("u2"), user: Some(orbital_core_base::value::Value::string("solo")) });
        kernel.free_session("ana");
        assert!(!entity_row(&kernel, "solo"), "the runtime row went with ana");
        assert!(kernel.records.identity(&key("ana")).is_none(), "ana's held row went with her session");
    }

    #[test]
    fn control_a_session_end_keeps_a_persistent_identity_row_and_the_held_rows() {
        let kernel = keyed_identity_rows("persistent");
        open_row(&kernel, "ana", "solo");
        let held = cara_holds_a_row(&kernel);
        kernel.free_session("ana");
        assert!(entity_row(&kernel, "solo"), "no `.lolo` line deletes a persistent row");
        assert!(held());
    }

    #[test]
    fn a_keyed_row_made_in_the_identity_entity_is_an_identity_write() {
        let kernel = keyed_identity_rows("persistent");
        let held = cara_holds_a_row(&kernel);
        open_row(&kernel, "ana", "made");
        assert!(entity_row(&kernel, "made"), "control: the row was made");
        assert!(!held());
    }

    // EXEC-IDENTITY-1: the write is counted, not swept, so it waits on no other session's record.
    #[test]
    fn an_identity_write_takes_no_other_sessions_record() {
        let kernel = keyed_identity_rows("persistent");
        let held = cara_holds_a_row(&kernel);
        assert!(held(), "control: the row is held before the write");
        let (done, waited) = std::sync::mpsc::channel();
        let finished = kernel.records.read(&key("cara"), |_| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                kernel.rows.note_row_written(kernel.io.view(None), "Row", false);
                done.send(()).expect("the test still listens");
            });
            waited.recv_timeout(std::time::Duration::from_secs(5)).is_ok()
        });
        assert_eq!(finished, Some(true), "the write waited on cara's record");
        assert!(!held());
    }

    #[test]
    fn control_a_keyed_row_made_in_another_entity_keeps_the_held_rows() {
        let kernel = keyed_rows(false);
        let held = cara_holds_a_row(&kernel);
        open_row(&kernel, "ana", "made");
        assert!(entity_row(&kernel, "made"), "control: the row was made");
        assert!(held());
    }

    /// Run `op` as one step, replayed until it asks its host nothing more; `failing` writes are answered as errors. When
    /// `waits_after`, the step asks its host one more thing after `op`. Answers the identity writes counted.
    fn identity_writes_of(
        waits_after: bool,
        failing: bool,
        op: impl Fn(&crate::kernel::Turn<'_>) -> Result<(), crate::kernel::Fault>,
    ) -> u32 {
        use crate::kernel::viewer_scope::RunContext;
        use crate::resumable::{Exchange, IoAnswer, IoRequest};
        use orbital_core_base::value::Value;
        let kernel = keyed_identity_rows("persistent");
        let before = kernel.records.identity_writes();
        let turn = kernel.host_turn(Some("ana"));
        let mut journal = Vec::new();
        let mut writes = 0;
        for _ in 0..6 {
            let ((), end) = kernel.io.run_step_as(journal, Default::default(), Default::default(), |io| {
                let _frame = turn.enter_context(&RunContext::default().in_step(io.step_handle().cloned()));
                let _ = op(&turn);
                if waits_after && !io.suspended() {
                    let _ = io.find("Row", "later");
                }
            });
            journal = end.journal;
            if end.pending.is_empty() {
                assert_eq!(writes, 1, "control: the step asked its store one write");
                return kernel.records.identity_writes() - before;
            }
            for request in end.pending {
                let dropped = || "the connection dropped after the write".to_string();
                let answer = match &request {
                    IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
                    IoRequest::CreateRow { data, .. } => {
                        writes += 1;
                        IoAnswer::Row(if failing { Err(dropped()) } else { Ok(data.clone()) })
                    }
                    IoRequest::DeleteRow { .. } => {
                        writes += 1;
                        IoAnswer::Deleted(if failing { Err(dropped()) } else { Ok(()) })
                    }
                    other => panic!("an unexpected ask: {other:?}"),
                };
                journal.push(Exchange::new(request, answer));
            }
        }
        panic!("the step never stopped asking");
    }

    fn make_k1(turn: &crate::kernel::Turn<'_>) -> Result<(), crate::kernel::Fault> {
        turn.create_keyed_row("SessionRow", "k1")
    }

    fn drop_k1(turn: &crate::kernel::Turn<'_>) -> Result<(), crate::kernel::Fault> {
        turn.drop_keyed_row("SessionRow", "k1")
    }

    // EXEC-IDENTITY-1: a keyed row's write counts once however often its step replays, whatever the store answered.
    #[test]
    fn a_replayed_keyed_identity_write_is_counted_once() {
        assert_eq!(identity_writes_of(true, false, make_k1), 1, "create");
        assert_eq!(identity_writes_of(true, false, drop_k1), 1, "delete");
    }

    #[test]
    fn a_keyed_identity_write_answered_as_an_error_is_counted() {
        assert_eq!(identity_writes_of(false, true, make_k1), 1, "create");
        assert_eq!(identity_writes_of(false, true, drop_k1), 1, "delete");
    }

    #[test]
    fn control_a_keyed_identity_write_answered_ok_with_no_replay_is_counted_once() {
        assert_eq!(identity_writes_of(false, false, make_k1), 1, "create");
        assert_eq!(identity_writes_of(false, false, drop_k1), 1, "delete");
    }

    /// An entity source that records, at each delete, whether its kernel already reads `session` as ended.
    struct EndWatch {
        inner: InMemoryEntityCache,
        kernel: std::sync::OnceLock<std::sync::Weak<RuntimeKernel>>,
        session: &'static str,
        seen: std::sync::Mutex<Vec<bool>>,
    }

    impl EntitySource for EndWatch {
        fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
            self.inner.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
            self.inner.find(entity_type, id)
        }
        fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.inner.write(entity_type, id, data)
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.inner.create(entity_type, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            let ended = self.kernel.get().and_then(std::sync::Weak::upgrade).is_some_and(|kernel| kernel.session_ended(self.session));
            self.seen.lock().unwrap().push(ended);
            self.inner.delete(entity_type, id)
        }
        fn clear(&self) -> Result<(), String> {
            self.inner.clear()
        }
        fn count(&self) -> Result<usize, String> {
            self.inner.count()
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
            self.inner.list(entity_type)
        }
    }

    fn watched_kernel(session: &'static str) -> (Arc<RuntimeKernel>, Arc<EndWatch>) {
        let watch = Arc::new(EndWatch { inner: InMemoryEntityCache::new(), kernel: Default::default(), session, seen: Default::default() });
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, watch.clone() as Arc<dyn EntitySource>, crate::support::config());
        watch.kernel.set(Arc::downgrade(&kernel)).ok();
        kernel.register_schema(keyed_identity_schema("runtime")).unwrap();
        (kernel, watch)
    }

    /// EXEC-DIST-9: the session reads as ended before any of its end's drop steps run, a store delete included.
    #[test]
    fn a_session_reads_as_ended_while_its_end_deletes_its_rows() {
        let (kernel, watch) = watched_kernel("ana");
        open_row(&kernel, "ana", "solo");
        assert!(watch.seen.lock().unwrap().is_empty(), "control: nothing was deleted before the end");
        kernel.free_session("ana");
        assert_eq!(*watch.seen.lock().unwrap(), vec![true], "the keyed row's entity row was deleted while its session still read as live");
    }

    #[test]
    fn control_a_live_session_reads_as_live_while_another_ends() {
        let (kernel, watch) = watched_kernel("ana");
        open_row(&kernel, "ben", "solo");
        kernel.free_session("ben");
        assert_eq!(*watch.seen.lock().unwrap(), vec![false], "ana reads as ended while only ben's session ended");
    }

    /// An entity source whose first delete panics.
    struct PanicsOnFirstDelete {
        inner: InMemoryEntityCache,
        panicked: std::sync::atomic::AtomicBool,
    }

    impl EntitySource for PanicsOnFirstDelete {
        fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
            self.inner.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
            self.inner.find(entity_type, id)
        }
        fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.inner.write(entity_type, id, data)
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.inner.create(entity_type, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            assert!(self.panicked.swap(true, std::sync::atomic::Ordering::SeqCst), "the first delete panics");
            self.inner.delete(entity_type, id)
        }
        fn clear(&self) -> Result<(), String> {
            self.inner.clear()
        }
        fn count(&self) -> Result<usize, String> {
            self.inner.count()
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
            self.inner.list(entity_type)
        }
    }

    /// EXEC-DIST-9: a part of the instance drop that fails leaves what the other parts collected.
    #[test]
    fn a_failed_part_of_the_instance_drop_keeps_the_rows_and_waiting_entries_of_the_others() {
        let dropped_without = |failing: &str| {
            let kernel = kernel();
            kernel.register_schema(keyed_identity_schema("runtime")).unwrap();
            open_row(&kernel, "ana", "one");
            fill_record(&kernel, &key("ana"));
            let tables = InstanceTables {
                records: Arc::clone(&kernel.records),
                #[cfg(feature = "wire-drivers")]
                sockets: Arc::clone(&kernel.tls),
            };
            let dropped = drop_session_instances(&tables, &key("ana"), 0.0, |step, work| {
                if step != failing {
                    work();
                }
            });
            (!dropped.rows.is_empty(), !dropped.waiting.is_empty())
        };
        assert_eq!(dropped_without(""), (true, true), "control: a clean drop returns both");
        assert_eq!(dropped_without("waiting rows"), (true, false));
        assert_eq!(dropped_without("held instances"), (false, true));
        assert_eq!(dropped_without("live frames"), (true, true));
    }

    fn end_session_tables(kernel: &RuntimeKernel, session: &str) {
        let tables = InstanceTables {
            records: Arc::clone(&kernel.records),
            #[cfg(feature = "wire-drivers")]
            sockets: Arc::clone(&kernel.tls),
        };
        drop_session_instances(&tables, &key(session), 0.0, |_, work| work());
    }

    fn give_window(kernel: &RuntimeKernel, session: &str) {
        let session_key = key(session);
        kernel.records.set_theme(&session_key, Some("dark".into()));
        kernel.records.open_live_window(ProcessRef::of(&session_key), session, "boot", 4);
        assert_eq!(kernel.records.live_clients(), vec![session.to_string()], "control: the session holds a window");
    }

    #[test]
    fn control_a_session_end_with_no_stream_opening_takes_its_window() {
        let kernel = kernel();
        give_window(&kernel, "ana");
        end_session_tables(&kernel, "ana");
        assert!(kernel.records.live_clients().is_empty());
    }

    /// EXEC-DIST-9: the end is stopped between taking the record out of the table and finishing, and a stream opens there.
    #[test]
    fn a_stream_opening_while_its_sessions_end_runs_keeps_a_window() {
        let kernel = kernel();
        kernel.register_schema(keyed_rows_schema(false)).unwrap();
        give_window(&kernel, "ana");
        let ana = key("ana");
        let process = ProcessRef::of(&ana);
        let slot = kernel.records.slot(&process).expect("the record");
        let held = slot.state.read();
        let ending = Arc::clone(&kernel);
        let end = std::thread::spawn(move || end_session_tables(&ending, "ana"));
        let bound = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while kernel.records.slot(&process).is_some() {
            assert!(std::time::Instant::now() < bound, "the end never took the record out");
            std::thread::yield_now();
        }
        let opening = Arc::clone(&kernel);
        let open = std::thread::spawn(move || opening.open_live_stream("ana", None).expect("the stream opens"));
        // A stream that does not wait for the end finishes inside this pause; one that does is still waiting after it.
        let pause = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while !open.is_finished() && std::time::Instant::now() < pause {
            std::thread::yield_now();
        }
        drop(held);
        end.join().expect("the end");
        let mut stream = open.join().expect("the open");
        assert_eq!(kernel.records.live_clients(), vec!["ana".to_string()], "the end took the window the open stream reads");
        let item = crate::effects::LiveBroadcastItem::call_message("ONE".to_string(), Value::Null, "Src".to_string(), Some("ana".to_string()));
        assert_eq!(kernel.live_publish(&item), vec!["ana".to_string()]);
        assert_eq!(stream.next(&kernel).expect("the stream reads").map(|frame| frame.item.event).as_deref(), Some("ONE"));
    }

    /// EXEC-DIST-9: a panic deleting one keyed row's entity row leaves no other row of the session undeleted.
    #[test]
    fn a_panicking_row_delete_is_reported_and_the_sessions_other_rows_still_go() {
        let source = Arc::new(PanicsOnFirstDelete { inner: InMemoryEntityCache::new(), panicked: Default::default() });
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, source as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(keyed_identity_schema("runtime")).unwrap();
        open_row(&kernel, "ana", "one");
        open_row(&kernel, "ana", "two");
        assert!(entity_row(&kernel, "one") && entity_row(&kernel, "two"), "control: both entity rows exist");
        kernel.free_session("ana");
        assert_eq!([entity_row(&kernel, "one"), entity_row(&kernel, "two")].into_iter().filter(|kept| *kept).count(), 1, "only the row whose delete panicked stays");
        assert_eq!(kernel.dispatches_crashed(), 1);
        assert!(kernel.session_ended("ana"));
    }

    fn open_guest_for(kernel: &RuntimeKernel, opener: &str) {
        open_named_guest_for(kernel, opener, "guest-1");
    }

    fn open_named_guest_for(kernel: &RuntimeKernel, opener: &str, handle: &str) {
        let source = Arc::new(InMemoryEntityCache::new());
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, source.clone() as Arc<dyn EntitySource>, crate::support::config());
        let mut guest = crate::kernel::GuestSession::fresh(guest_kernel, source, None);
        guest.opener_session = Some(opener.to_string());
        guest.owner = ProcessId::from(&SessionKey::viewer(opener).unwrap());
        kernel.guests.write().insert(handle.to_string(), guest);
    }

    fn open_owned_guest(kernel: &RuntimeKernel, owner: ProcessId, handle: &str) {
        let source = Arc::new(InMemoryEntityCache::new());
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, source.clone() as Arc<dyn EntitySource>, crate::support::config());
        let mut guest = crate::kernel::GuestSession::fresh(guest_kernel, source, None);
        guest.owner = owner;
        kernel.guests.write().insert(handle.to_string(), guest);
    }

    /// G-ORBITAL-CORE-388: a guest a keyed row's process opened ends when the row does.
    #[test]
    fn a_guest_a_keyed_row_opened_ends_with_the_row() {
        let kernel = kernel();
        open_owned_guest(&kernel, ProcessId::row("T", "r1"), "guest-1");
        kernel.session_lives.close_guests_of(ProcessRef::Row("T", "r1"));
        assert!(kernel.guests.read().get("guest-1").is_none());
    }

    /// G-ORBITAL-CORE-388: a guest the program process opened outlives every session; `program/close` unlinks it.
    #[test]
    fn a_program_process_guest_stays_until_program_close() {
        let kernel = kernel();
        open_owned_guest(&kernel, ProcessId::Program, "guest-1");
        open_named_guest_for(&kernel, "ana", "guest-2");
        kernel.session_lives.end("ana", true);
        assert!(kernel.guests.read().get("guest-1").is_some());
        assert_eq!(kernel.guests.read().len(), 1);
        kernel.host_turn(None).close_guest(&[Value::string("guest-1".to_string())]).expect("close");
        assert!(kernel.guests.read().is_empty());
    }

    /// EXEC-CONC-7 with EXEC-DIST-9: a guest belongs to the session that opened it, a scratch session included.
    #[test]
    fn a_scratch_sessions_guest_goes_with_its_guard() {
        let kernel = kernel();
        {
            let scratch = kernel.enter_scratch_session();
            let session = scratch.scratch_id().expect("a scratch session is entered").to_string();
            open_guest_for(&kernel, &session);
            assert_eq!(kernel.guests.read().len(), 1, "control: the scratch session opened its guest");
        }
        assert!(kernel.guests.read().is_empty(), "a dropped scratch session's guest is still open");
    }

    #[test]
    fn control_a_freed_sessions_guest_goes_with_it() {
        let kernel = kernel();
        open_guest_for(&kernel, "ana");
        kernel.free_session("ana");
        assert!(kernel.guests.read().is_empty());
    }

    /// A process's links end with it: an ended session leaves no guest and no link entry anywhere.
    #[test]
    fn an_ended_sessions_guest_links_leave_with_its_record() {
        let kernel = kernel();
        open_named_guest_for(&kernel, "ana", "guest-ana");
        open_named_guest_for(&kernel, "ben", "guest-ben");
        assert_eq!(kernel.guests.read().len(), 2, "control: each session's guest is open");
        kernel.free_session("ana");
        assert!(!kernel.guests.read().contains_key("guest-ana"), "the ended session's guest is still open");
        assert!(kernel.guests.read().contains_key("guest-ben"), "another session's guest was closed");
    }

    /// Whether `T`'s row `r1` still has a process after its one instance goes.
    fn row_outlives_its_instance(owns_a_guest: bool) -> bool {
        let kernel = kernel();
        let row = ProcessId::row("T", "r1");
        if owns_a_guest {
            open_owned_guest(&kernel, row.clone(), "guest-1");
        }
        kernel.records.write_instance(&row, "T", "r1", |_| {});
        kernel.records.remove_state(row.borrowed(), "T", "r1");
        kernel.records.holds(row.borrowed())
    }

    #[test]
    fn a_row_holding_only_a_guest_is_not_idle() {
        assert!(row_outlives_its_instance(true));
    }

    #[test]
    fn control_a_row_holding_nothing_ends() {
        assert!(!row_outlives_its_instance(false));
    }

    #[test]
    fn closing_a_processs_guests_takes_no_record() {
        let kernel = kernel();
        open_owned_guest(&kernel, ProcessId::row("T", "r1"), "guest-1");
        let (held, holds) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                kernel.records.write_key(&ProcessId::row("T", "r1"), |_| {
                    held.send(()).expect("the test waits for it");
                    released.recv().expect("the test releases it");
                });
            })
        };
        holds.recv().expect("the holder holds its record");
        let (closed, was_closed) = std::sync::mpsc::channel();
        let closer = {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                kernel.session_lives.close_guests_of(ProcessRef::Row("T", "r1"));
                closed.send(()).expect("the test waits for it");
            })
        };
        let answered = was_closed.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
        release.send(()).expect("the holder waits for it");
        holder.join().expect("the holder ends");
        closer.join().expect("the closer ends");
        assert!(answered, "closing the guests waited for the owner's record");
        assert!(kernel.guests.read().is_empty());
    }

    #[derive(Default)]
    struct FreedSessions(std::sync::Mutex<Vec<String>>);

    impl crate::kernel::SessionPending for FreedSessions {
        fn pending(&self, _session: &str) -> bool {
            false
        }

        fn session_freed(&self, session: &str) {
            self.0.lock().unwrap().push(session.to_string());
        }
    }

    fn told_freed(kernel: &RuntimeKernel) -> Arc<FreedSessions> {
        let freed = Arc::new(FreedSessions::default());
        kernel.set_session_pending(Arc::clone(&freed) as Arc<dyn crate::kernel::SessionPending>);
        freed
    }

    /// EXEC-DIST-9: a scratch session's end is a session end, so the host is told to drop the work it holds for it.
    #[test]
    fn a_scratch_sessions_end_is_told_to_the_host() {
        let kernel = kernel();
        let freed = told_freed(&kernel);
        let session = {
            let scratch = kernel.enter_scratch_session();
            scratch.scratch_id().expect("a scratch session is entered").to_string()
        };
        assert_eq!(*freed.0.lock().unwrap(), vec![session], "the host was never told the scratch session ended");
    }

    #[test]
    fn control_a_freed_sessions_end_is_told_to_the_host() {
        let kernel = kernel();
        let freed = told_freed(&kernel);
        kernel.free_session("ana");
        assert_eq!(*freed.0.lock().unwrap(), vec!["ana".to_string()]);
    }
}

#[cfg(test)]
mod record_lock_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_process_writing_its_record_does_not_wait_for_another_process_holding_its_own() {
        let records = Arc::new(ProcessRecords::default());
        let (held_a, a_holds) = mpsc::channel();
        let (release_a, a_released) = mpsc::channel::<()>();
        let holder = {
            let records = records.clone();
            std::thread::spawn(move || {
                records.write_key(&ProcessId::row("Owner", "a"), |record| {
                    record.removed_rows.push("a".to_string());
                    held_a.send(()).expect("the test waits for it");
                    a_released.recv().expect("the test releases it");
                });
            })
        };
        a_holds.recv().expect("the holder holds its record");
        let (wrote_b, b_wrote) = mpsc::channel();
        let writer = {
            let records = records.clone();
            std::thread::spawn(move || {
                records.write_key(&ProcessId::row("Owner", "b"), |record| record.removed_rows.push("b".to_string()));
                wrote_b.send(()).expect("the test waits for it");
            })
        };
        let wrote = b_wrote.recv_timeout(Duration::from_secs(5)).is_ok();
        release_a.send(()).expect("the holder waits for it");
        holder.join().expect("the holder ends");
        writer.join().expect("the writer ends");
        assert!(wrote, "a write to row b waited for row a's record lock");
    }

    #[test]
    fn a_dropped_record_answers_what_it_held_and_a_later_write_makes_a_new_one() {
        let records = ProcessRecords::default();
        let key = ProcessId::row("Owner", "a");
        records.write_key(&key, |record| record.removed_rows.push("a".to_string()));
        let dropped = records.drop_process(key.borrowed()).expect("the record existed");
        assert_eq!(dropped.removed_rows, vec!["a".to_string()]);
        assert!(!records.holds(key.borrowed()));
        records.write_key(&key, |record| assert!(record.removed_rows.is_empty()));
    }
}


#[cfg(test)]
mod deadline_index_tests {
    use super::*;
    use std::sync::atomic::Ordering::SeqCst;

    fn key(session: &str) -> SessionKey {
        SessionKey::viewer(session).expect("an ordinary viewer id")
    }

    fn armed(records: &ProcessRecords, session: &str, row: &str, due: f64) {
        records.rearm_deadline(&key(session), "Line", "due", ("Row".to_string(), row.to_string()), Some(due));
    }

    #[test]
    fn a_due_take_locks_only_the_records_with_a_row_armed_on_its_tick() {
        let records = ProcessRecords::default();
        for i in 0..50 {
            records.write(&key(&format!("idle{i}")), |_| ());
        }
        armed(&records, "armed", "r1", 10.0);
        records.armed.visits.store(0, SeqCst);
        let taken = records.take_due_deadlines("Line", "due", 20.0, |_| true);
        assert_eq!(taken.len(), 1);
        assert_eq!(records.armed.visits.load(SeqCst), 1, "a tick's take locked records holding no row of it");
    }

    /// A process ended while its last step still runs holds up no other, and its end takes only what it armed itself.
    #[test]
    fn an_end_that_waits_for_its_step_locks_no_other_process_and_keeps_its_successors_deadline() {
        let records = Arc::new(ProcessRecords::default());
        armed(&records, "ana", "old", 10.0);
        let ana = key("ana");
        let slot = records.slot(&ProcessRef::of(&ana)).expect("the record");
        let step = slot.state.read();
        let ending = Arc::clone(&records);
        let end = std::thread::spawn(move || ending.drop_process(ProcessRef::of(&key("ana"))).is_some());
        let bound = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while records.records.try_read().is_none_or(|table| table.contains_key(&ProcessRef::of(&ana))) {
            assert!(std::time::Instant::now() < bound, "the end held the table while it waited for the step");
            std::thread::yield_now();
        }
        assert!(records.take_due_deadlines("Line", "due", 20.0, |_| true).is_empty(), "the clock fired a deadline of a process that is gone");
        armed(&records, "ana", "new", 10.0);
        drop(step);
        assert!(end.join().expect("the end"));
        let rows: Vec<_> = records.take_due_deadlines("Line", "due", 20.0, |_| true).into_iter().map(|(_, row)| row).collect();
        assert_eq!(rows, vec![super::super::deadlines::DeadlineRow::from(("Row".to_string(), "new".to_string()))]);
    }

    #[test]
    fn control_every_armed_process_is_still_found_and_a_row_fires_once() {
        let records = ProcessRecords::default();
        armed(&records, "a", "r1", 10.0);
        armed(&records, "b", "r2", 30.0);
        assert_eq!(records.next_deadlines().get(&TickKey::from((orbital_core_base::value::Shared::from("Line"), crate::kernel::deadlines::DeadlineKey::from("due")))), Some(&10.0));
        assert_eq!(records.take_due_deadlines("Line", "due", 20.0, |_| true).len(), 1);
        assert!(records.take_due_deadlines("Line", "due", 20.0, |_| true).is_empty(), "a row fires once per instant");
        assert_eq!(records.take_due_deadlines("Line", "due", 40.0, |_| true).len(), 1);
        assert!(records.due_deadline_ticks(50.0).is_empty());
        armed(&records, "a", "r3", 60.0);
        assert_eq!(records.next_deadlines().get(&TickKey::from((orbital_core_base::value::Shared::from("Line"), crate::kernel::deadlines::DeadlineKey::from("due")))), Some(&60.0),"a process emptied once is armed again");
    }
}

#[cfg(test)]
mod fact_index_tests {
    use super::*;
    use std::sync::atomic::Ordering::SeqCst;

    fn ask(key: &str) -> super::super::keyed_rows::DeferredAsk {
        super::super::keyed_rows::DeferredAsk {
            program: false,
            posted_to: None,
            failure: None,
            key: key.to_string(),
            routes: vec!["DONE".to_string()],
            stream: false,
            call: crate::resumable::DeferredCall { operator: "os/http".to_string(), args: Vec::new() },
            seq: 0,
        }
    }

    #[test]
    fn only_work_owed_to_a_session_holds_it() {
        let owed = |holder: &str, stream: bool, operator: &str| {
            let records = ProcessRecords::default();
            let mut recorded = ask(&crate::resumable::host_call_key(Some("ana"), "T", "r1", "k1"));
            recorded.stream = stream;
            recorded.call.operator = operator.to_string();
            records.push_deferred_ask(&SessionKey::viewer(holder).expect("an ordinary viewer id"), ("T".to_string(), "r1".to_string()), recorded);
            records.holds_ask_of("ana")
        };
        assert!(owed("bo", false, "os/http"), "a call made for ana is owed to her, whichever process holds it");
        assert!(owed("ana", true, "os/tcp-listen"), "her own process's stream steps her process");
        assert!(!owed("bo", true, "os/tcp-listen"), "another process's stream is not owed to her");
        assert!(!owed("ana", false, "program/live"), "control: a watch");
    }

    fn fact_views_kernel() -> Arc<RuntimeKernel> {
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store, crate::support::config());
        let machine = serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "NOOP" }] });
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "views", "typeContractVersion": 1, "orbitals": [{
                "name": "Ui",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "View", "linkedEntity": "Note", "stateMachine": machine },
                    { "name": "Other", "linkedEntity": "Note", "stateMachine": machine }
                ]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn hold_in_row(kernel: &RuntimeKernel, trait_name: &str, row: &str) {
        let trait_def = kernel.program().trait_definitions[trait_name].clone();
        kernel.records.write_key(&ProcessId::row("Owner", row), |record| {
            record.states.get_or_create_state(&trait_def, Some(row), 0).expect("the instance is made");
        });
    }

    #[test]
    fn an_instance_listing_and_drop_lock_only_the_records_that_hold_an_instance() {
        let kernel = fact_views_kernel();
        for i in 0..40 {
            kernel.host_turn(Some(&format!("tab-{i}"))).create_instance("View", RUNTIME_SINGLETON, 0).expect("the instance is made");
        }
        for i in 0..50 {
            kernel.records.write_key(&ProcessId::row("Owner", &format!("idle{i}")), |record| record.removed_rows.push("x".to_string()));
        }
        hold_in_row(&kernel, "View", "v1");
        hold_in_row(&kernel, "View", "v2");
        for row in ["o1", "o2", "o3"] {
            hold_in_row(&kernel, "Other", row);
        }
        kernel.records.fact_visits.store(0, SeqCst);
        let listed = kernel.records.instances_of(&SessionKey::Program, "View");
        assert_eq!(listed.len(), 2, "the program lists the View instances its keyed rows hold");
        assert_eq!(kernel.records.fact_visits.load(SeqCst), 5, "a listing locked records holding no instance, or the sessions the program does not own");
        kernel.records.fact_visits.store(0, SeqCst);
        kernel.records.drop_instances_of_traits(&SessionKey::Program, &["View".to_string()]);
        assert_eq!(kernel.records.fact_visits.load(SeqCst), 5, "a drop locked records holding no instance");
        assert!(kernel.records.instances_of(&SessionKey::Program, "View").is_empty(), "control: the dropped instances are gone");
        kernel.records.fact_visits.store(0, SeqCst);
        assert_eq!(kernel.records.instances_of(&SessionKey::Program, "Other").len(), 3, "control: another trait's instances stay");
        assert_eq!(kernel.records.fact_visits.load(SeqCst), 3, "a record emptied by the drop stayed indexed");
        assert_eq!(kernel.records.instances_of(&SessionKey::viewer("tab-7").expect("an ordinary viewer id"), "View").len(), 1, "control: a session lists its own instance");
    }

    #[test]
    fn a_dropped_record_leaves_the_fact_index() {
        let records = ProcessRecords::default();
        let key = ProcessId::row("Owner", "a");
        records.write_key(&key, |record| {
            record.deferred_asks.insert(("T".to_string(), "a".to_string()), vec![ask("k1")]);
        });
        records.drop_process(key.borrowed());
        assert!(records.holders(|facts| &facts.asks).is_empty());
    }
}
