//! The client view record (K5, EXEC-DIST-7): per session, the frames the kernel last sent, a version and the record's
//! epoch, and for a client of frame protocol 2 a bounded log of its last deltas. A response carries the diff of what its
//! dispatch wrote against the record, then the record advances; `frames_since` answers a client that fell behind with a
//! snapshot, or a protocol 2 client with the log merged from its version while the log reaches it. A protocol 1 client
//! is sent exactly what it was sent before epochs. The record is the one reconciliation owner: a client applies ops
//! only at the version they start from and never merges rows by its own rules.

use super::*;
use crate::effects::frame_delta::{FrameDelta, FrameEpoch, FrameIdentity, FrameOp, FrameTheme};
use orbital_core_base::collections::IndexMap;
use orbital_core_base::sync::Mutex;

mod frame_log;
use frame_log::FrameLog;

/// The session of dispatches that name no client (ticks, boot, the client-role kernel's own responses).
pub const PROGRAM_SESSION: &str = "$program";

/// What a dispatch did to one frame.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameWrite {
    /// These fields, absolute; the frame's other fields stay.
    Fields(ValueMap),
    /// These fields and no others.
    Replaced(ValueMap),
    Removed,
    /// The trait instance the key names ran a step and is in this state: sealed for a protocol 2 record only.
    State(String),
}

struct ViewRecord {
    epoch: FrameEpoch,
    /// The frame protocol its client declared (`EventRequest.framesProtocol`): from 2 the record keeps its log and its
    /// deltas name the epoch; below, it sends exactly what it sent before epochs.
    protocol: u8,
    version: u64,
    frames: IndexMap<String, HeldFrame>,
    /// The state of each server-run trait instance the record sent, from protocol 2, so a snapshot carries them.
    states: IndexMap<String, String>,
    /// What a snapshot of `frames` holds, in held bytes, measured from protocol 2: the bound of `log`.
    bytes: u64,
    log: FrameLog,
    /// The identity the last delta carried; `None` until one did.
    identity: Option<FrameIdentity>,
    /// The theme the last delta carried; `None` until one did.
    theme: Option<FrameTheme>,
}

/// A frame as the record last sent it, and its held bytes (0 below protocol 2, which keeps no log).
struct HeldFrame {
    entity: SharedEntity,
    bytes: u64,
}

fn frame_held_bytes(frame: &str, entity: &SharedEntity) -> u64 {
    let mut held = orbital_core_base::held::HeldBytes::default();
    held.raw(frame.len() as u64);
    held.entity(entity);
    held.bytes()
}

/// The frame protocol whose clients are sent a delta's epoch, the merged log and `state` ops (EXEC-DIST-7): the one
/// this kernel folds as a client and declares on every leg it builds.
pub const FRAMES_PROTOCOL_LOG: u8 = 2;

impl ViewRecord {
    fn new(epoch: FrameEpoch) -> Self {
        Self {
            epoch,
            protocol: 1,
            version: 0,
            frames: IndexMap::default(),
            states: IndexMap::default(),
            bytes: 0,
            log: FrameLog::default(),
            identity: None,
            theme: None,
        }
    }

    fn logs(&self) -> bool {
        self.protocol >= FRAMES_PROTOCOL_LOG
    }

    /// The epoch a delta of this record names on the wire: only to a client that reads it.
    fn wire_epoch(&self) -> Option<Box<FrameEpoch>> {
        self.logs().then(|| Box::new(self.epoch))
    }

    /// The client declared `protocol`; a record that starts logging measures what it holds from here on.
    fn declare(&mut self, protocol: u8) {
        let measure = protocol >= FRAMES_PROTOCOL_LOG && !self.logs();
        self.protocol = protocol;
        if measure {
            self.bytes = 0;
            for (frame, held) in self.frames.iter_mut() {
                held.bytes = frame_held_bytes(frame, &held.entity);
                self.bytes += held.bytes;
            }
        } else if !self.logs() {
            self.log = FrameLog::default();
            self.states = IndexMap::default();
        }
    }

    fn hold(&mut self, frame: String, entity: SharedEntity) -> bool {
        let bytes = if self.logs() { frame_held_bytes(&frame, &entity) } else { 0 };
        self.bytes += bytes;
        match self.frames.insert(frame, HeldFrame { entity, bytes }) {
            Some(gone) => {
                self.bytes -= gone.bytes;
                true
            }
            None => false,
        }
    }

    fn diff(&mut self, writes: Vec<(String, FrameWrite)>) -> Vec<FrameOp> {
        let logs = self.logs();
        let mut ops = Vec::new();
        for (frame, write) in writes {
            match write {
                FrameWrite::Removed => {
                    if let Some(gone) = self.frames.shift_remove(&frame) {
                        self.bytes -= gone.bytes;
                        ops.push(FrameOp::Del { frame });
                    }
                }
                FrameWrite::Replaced(fields) => {
                    let whole = SharedEntity::from_value_ref(&Value::object(fields.clone()));
                    let same = self
                        .frames
                        .get(&frame)
                        .is_some_and(|held| held.entity.to_value() == whole.to_value());
                    if !same {
                        if self.hold(frame.clone(), whole) {
                            ops.push(FrameOp::Del {
                                frame: frame.clone(),
                            });
                        }
                        ops.push(FrameOp::Put { frame, fields });
                    }
                }
                FrameWrite::Fields(fields) => match self.frames.get_mut(&frame) {
                    None => {
                        self.hold(
                            frame.clone(),
                            SharedEntity::from_value_ref(&Value::object(fields.clone())),
                        );
                        ops.push(FrameOp::Put { frame, fields });
                    }
                    Some(held) => {
                        let mut changed = ValueMap::default();
                        for (field, value) in fields {
                            if held.entity.get(&field) != Some(&value) {
                                held.entity.set_field(field.clone(), value.clone());
                                changed.insert(field, value);
                            }
                        }
                        if logs && !changed.is_empty() {
                            let bytes = frame_held_bytes(&frame, &held.entity);
                            self.bytes = self.bytes - held.bytes + bytes;
                            held.bytes = bytes;
                        }
                        FrameOp::push_set(&mut ops, frame, changed);
                    }
                },
                FrameWrite::State(state) if logs => {
                    if self.states.get(&frame) != Some(&state) {
                        self.states.insert(frame.clone(), state.clone());
                        ops.push(FrameOp::State { frame, state });
                    }
                }
                FrameWrite::State(_) => {}
            }
        }
        ops
    }

    /// Number the delta `ops` the record just diffed (the record's first starts from nothing) and, from protocol 2,
    /// keep it in the log; answers the version it starts from.
    fn advance(&mut self, ops: &mut Vec<FrameOp>, identity: Option<&FrameIdentity>, theme: Option<&FrameTheme>) -> u64 {
        if self.version == 0 {
            ops.insert(0, FrameOp::Clear);
        }
        let from = self.version;
        self.version += 1;
        if self.logs() {
            self.log.push(from, ops, identity, theme, self.bytes);
        }
        from
    }

    fn snapshot(&self, session: &str) -> FrameDelta {
        let mut ops = vec![FrameOp::Clear];
        for (frame, held) in &self.frames {
            let fields = held.entity.to_value().as_object().cloned().unwrap_or_default();
            ops.push(FrameOp::Put {
                frame: frame.clone(),
                fields,
            });
        }
        for (frame, state) in &self.states {
            ops.push(FrameOp::State { frame: frame.clone(), state: state.clone() });
        }
        FrameDelta {
            session: Some(session.to_string()),
            epoch: self.wire_epoch(),
            from: 0,
            to: self.version,
            ops,
            identity: self.identity.clone(),
            theme: self.theme.clone(),
        }
    }

    /// What a client at `since` of this record needs: nothing when it is current, else a snapshot; with `from_log` (a
    /// protocol 2 client), the log merged from `since` while the log reaches it, unless the client names another epoch.
    fn since(&self, session: &str, since: u64, from_log: bool, epoch: Option<FrameEpoch>) -> FrameDelta {
        if epoch.is_some_and(|epoch| epoch != self.epoch) {
            return self.snapshot(session);
        }
        if since == self.version {
            return FrameDelta {
                session: Some(session.to_string()),
                epoch: self.wire_epoch(),
                from: since,
                to: since,
                ops: Vec::new(),
                identity: None,
                theme: None,
            };
        }
        let log = if from_log && self.logs() { self.log.merged_since(since, self.version) } else { None };
        match log {
            Some(merged) => FrameDelta {
                session: Some(session.to_string()),
                epoch: self.wire_epoch(),
                from: since,
                to: self.version,
                ops: merged.ops,
                identity: merged.identity,
                theme: merged.theme,
            },
            None => self.snapshot(session),
        }
    }
}

/// Where each new record's epoch comes from: this kernel's boot id and its count of records made. The boot id is the
/// host's when it declares one, else the kernel's dispatch clock in ms when the first record is made: the wall clock in
/// a host, so a restarted server is another boot; the pinned clock of a fixture, so two kernels built alike agree.
#[derive(Default)]
struct Epochs {
    boot: Mutex<Option<u64>>,
    lives: std::sync::atomic::AtomicU32,
}

impl Epochs {
    fn next(&self, clock_ms: impl FnOnce() -> f64) -> FrameEpoch {
        let boot = *self.boot.lock().get_or_insert_with(|| clock_ms() as u64);
        FrameEpoch { boot, life: self.lives.fetch_add(1, std::sync::atomic::Ordering::SeqCst) }
    }
}

/// Every session's record. A request served by a session that keeps none (a scratch session, a fork) gets an
/// unversioned delta: ops with no cursor, applied wherever they land.
#[derive(Default)]
pub(super) struct ViewRecords {
    records: Mutex<HashMap<String, ViewRecord>>,
    scratch: Mutex<HashSet<String>>,
    unversioned: std::sync::atomic::AtomicBool,
    epochs: Epochs,
}

impl ViewRecords {
    pub(super) fn keep_none(&self) {
        self.unversioned
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) fn mark_scratch(&self, session: &str) {
        self.scratch.lock().insert(session.to_string());
    }

    /// Whether `session` is a scratch session whose guard has not dropped.
    pub(super) fn scratch_live(&self, session: &str) -> bool {
        self.scratch.lock().contains(session)
    }

    /// `session` ended: its record goes with it.
    pub(super) fn drop_session(&self, session: &str) {
        self.records.lock().remove(session);
        self.scratch.lock().remove(session);
    }

    pub(super) fn retained(&self) -> usize {
        self.records.lock().len()
    }

    pub(super) fn frame_count(&self) -> usize {
        self.records.lock().values().map(|record| record.frames.len()).sum()
    }

    pub(super) fn frame_bytes(&self) -> u64 {
        let mut held = orbital_core_base::held::HeldBytes::default();
        for record in self.records.lock().values() {
            for (frame, entity) in &record.frames {
                held.raw(frame.capacity() as u64);
                held.entity(&entity.entity);
            }
        }
        held.bytes()
    }

    pub(super) fn scratch_count(&self) -> usize {
        self.scratch.lock().len()
    }

    /// The deltas every record's log keeps, summed over sessions.
    pub(super) fn log_entries(&self) -> usize {
        self.records.lock().values().map(|record| record.log.len()).sum()
    }

    /// The held bytes every record's log keeps, summed over sessions.
    pub(super) fn log_bytes(&self) -> u64 {
        self.records.lock().values().map(|record| record.log.bytes()).sum()
    }
}

thread_local! {
    /// The frame slot a seal reads a written field's current value under, reused so a seal builds no key.
    static SEAL_SLOT: std::cell::RefCell<(String, String)> = const { std::cell::RefCell::new((String::new(), String::new())) };
}

/// Where a delta is cursored: the record of one session, or nowhere.
enum Cursor {
    Session(String),
    None,
}

impl RuntimeKernel {
    fn view_cursor(&self) -> Cursor {
        if self
            .view_records
            .unversioned
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Cursor::None;
        }
        match self.thread_session() {
            None => Cursor::Session(PROGRAM_SESSION.to_string()),
            Some(session) if self.view_records.scratch.lock().contains(&*session) => Cursor::None,
            Some(session) => Cursor::Session(session.to_string()),
        }
    }

    /// Put the diff of `writes` against this session's record on `response`, then advance the record. An empty diff
    /// changes nothing: no delta, no version bump.
    pub fn seal_frames(&self, response: &mut EventResponse, writes: Vec<(String, FrameWrite)>) {
        response.frames = self.diff_frames(writes);
    }

    /// The diff itself, for a caller that holds no response (a fold reporting what it painted).
    pub fn diff_frames(&self, writes: Vec<(String, FrameWrite)>) -> Option<FrameDelta> {
        let mut merged: Vec<(String, FrameWrite)> = Vec::new();
        for (frame, write) in writes {
            let last = merged.iter_mut().rev().find(|(held, _)| *held == frame);
            match (last, write) {
                (Some((_, FrameWrite::Fields(held))), FrameWrite::Fields(more)) => {
                    held.extend(more)
                }
                (_, write) => merged.push((frame, write)),
            }
        }
        let writes = merged;
        let identity = self.mirrored_identity();
        let theme = self.mirrored_theme();
        match self.view_cursor() {
            Cursor::None => {
                let mut ops = Vec::new();
                for (frame, write) in writes {
                    match write {
                        FrameWrite::Removed => ops.push(FrameOp::Del { frame }),
                        FrameWrite::Replaced(fields) => {
                            ops.push(FrameOp::Del {
                                frame: frame.clone(),
                            });
                            ops.push(FrameOp::Put { frame, fields });
                        }
                        FrameWrite::Fields(fields) => {
                            FrameOp::push_set(&mut ops, frame, fields);
                        }
                        FrameWrite::State(_) => {}
                    }
                }
                let identity = identity.filter(|identity| identity.user.is_some());
                let theme = theme.filter(|theme| theme.key.is_some());
                (!ops.is_empty() || identity.is_some() || theme.is_some()).then_some(FrameDelta {
                    session: None,
                    epoch: None,
                    from: 0,
                    to: 0,
                    ops,
                    identity,
                    theme,
                })
            }
            Cursor::Session(session) => {
                // The server's own endpoint orbitals are not in the client's program (EXEC-ENDPOINT-5): their frames
                // never enter the client's record, so they neither advance its versions nor reach its snapshots.
                let writes: Vec<(String, FrameWrite)> = {
                    let endpoint = self.registry.endpoint_traits.read();
                    writes.into_iter().filter(|(frame, _)| !endpoint.contains(frame)).collect()
                };
                let mut records = self.view_records.records.lock();
                let record = records
                    .entry(session.clone())
                    .or_insert_with(|| ViewRecord::new(self.view_records.epochs.next(|| self.clock_now())));
                let mut ops = record.diff(writes);
                let sent = record.identity.clone().or_else(|| ops.is_empty().then(FrameIdentity::default));
                let changed = identity.filter(|current| sent.as_ref() != Some(current));
                // A session that never bound a theme sends none, so it never replaces a theme the client bound itself.
                let sent_theme = record.theme.clone().unwrap_or_default();
                let theme_changed = theme.filter(|current| sent_theme != *current);
                if ops.is_empty() && changed.is_none() && theme_changed.is_none() {
                    return None;
                }
                if changed.is_some() {
                    record.identity = changed.clone();
                }
                if theme_changed.is_some() {
                    record.theme = theme_changed.clone();
                }
                let from = record.advance(&mut ops, changed.as_ref(), theme_changed.as_ref());
                Some(FrameDelta {
                    session: Some(session),
                    epoch: record.wire_epoch(),
                    from,
                    to: record.version,
                    ops,
                    identity: changed,
                    theme: theme_changed,
                })
            }
        }
    }

    /// What a client at version `since` of this session's record needs: nothing when it is current, else a snapshot
    /// (`from` 0, `clear` and every frame). `None` when this session keeps no record. The answer a protocol 1 client
    /// gets; [`Self::frames_since_at`] is protocol 2's.
    pub fn frames_since(&self, since: u64) -> Option<FrameDelta> {
        self.with_record(|session, record| record.since(session, since, false, None))
    }

    /// [`Self::frames_since`] for a client of frame protocol 2: the record's log merged from `since` while the log
    /// reaches it, the missing deltas and not a snapshot (EXEC-DIST-7). A client that names the epoch its version
    /// counts in and names another one, or a version the log no longer reaches, is sent the snapshot.
    pub fn frames_since_at(&self, since: u64, epoch: Option<FrameEpoch>) -> Option<FrameDelta> {
        self.with_record(|session, record| record.since(session, since, true, epoch))
    }

    /// The `framesSince` answer a client of frame `protocol` (0 or 1: protocol 1) is owed.
    pub fn frames_since_for(&self, since: u64, protocol: u8) -> Option<FrameDelta> {
        if protocol >= FRAMES_PROTOCOL_LOG {
            self.frames_since_at(since, None)
        } else {
            self.frames_since(since)
        }
    }

    /// The client of this session declared frame `protocol` (`EventRequest.framesProtocol`): from 2 its record keeps a
    /// log and names its epoch on every delta.
    pub fn declare_frames_protocol(&self, protocol: u8) {
        self.with_record(|_, record| record.declare(protocol));
    }

    /// The boot id every record this kernel makes from now on counts its epochs under; a host declares one so its
    /// restarts are told apart by something other than its clock.
    pub fn set_frames_boot(&self, boot: u64) {
        *self.view_records.epochs.boot.lock() = Some(boot);
    }

    fn with_record<R>(&self, f: impl FnOnce(&str, &mut ViewRecord) -> R) -> Option<R> {
        let Cursor::Session(session) = self.view_cursor() else {
            return None;
        };
        let mut records = self.view_records.records.lock();
        let record = records
            .entry(session.clone())
            .or_insert_with(|| ViewRecord::new(self.view_records.epochs.next(|| self.clock_now())));
        Some(f(&session, record))
    }

    /// The frames of the current session a dispatch wrote, as [`FrameWrite`]s by frame key: each executed step's
    /// `set`s and its row `id`, a `[shared]` frame once. With `whole_frames` (a `request.mount`) every non-empty
    /// frame of the session instead, which seeds the viewer.
    pub fn frame_writes(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        entity_id: Option<&str>,
        whole_frames: bool,
    ) -> Vec<(String, FrameWrite)> {
        if whole_frames {
            let mut whole: IndexMap<String, ValueMap> = IndexMap::default();
            for (trait_name, outcome) in outcomes {
                if let Some(fields) = outcome
                    .entity_data
                    .fields()
                    .filter(|fields| !fields.is_empty())
                {
                    let intrinsic = self.trait_shared_intrinsic(trait_name);
                    for (k, v) in fields.iter() {
                        let own = intrinsic.as_ref().is_some_and(|names| names.iter().any(|n| n == k.as_str()));
                        let key = if own { trait_name.clone() } else { self.trait_frame_key(trait_name) };
                        whole.entry(key).or_default().insert(k.clone(), (**v).clone());
                    }
                }
            }
            let eid = self.session_eid(entity_id.unwrap_or(RUNTIME_SINGLETON));
            let frames = self.frames.read();
            let mut held: Vec<(&String, &SharedEntity)> = frames
                .iter()
                .filter(|((_, frame_eid), frame)| {
                    *frame_eid == eid && frame.fields().is_some_and(|f| !f.is_empty())
                })
                .map(|((key, _), frame)| (key, frame))
                .collect();
            held.sort_by(|a, b| a.0.cmp(b.0));
            for (key, frame) in held {
                if let Some(fields) = frame.fields() {
                    whole
                        .entry(key.clone())
                        .or_default()
                        .extend(fields.iter().map(|(k, v)| (k.clone(), (**v).clone())));
                }
            }
            let mut writes: Vec<(String, FrameWrite)> = whole
                .into_iter()
                .map(|(key, fields)| (key, FrameWrite::Fields(fields)))
                .collect();
            let boot = self.registry.boot_traits.read();
            self.push_state_writes(outcomes, &|t: &str| boot.contains(t), &mut writes);
            return writes;
        }
        let mut written: IndexMap<String, ValueMap> = IndexMap::default();
        let mut gone: Vec<String> = Vec::new();
        let boot = self.registry.boot_traits.read();
        let session = self.thread_session();
        for (trait_name, outcome) in outcomes {
            // A boot trait's row lives in the program session (EXEC-FIELD-3), never in the viewer's record.
            if !outcome.executed || boot.contains(trait_name) {
                continue;
            }
            let intrinsic = self.trait_shared_intrinsic(trait_name);
            let shared_key = self.row_frame_key(trait_name, &outcome.entity_id);
            // Each written field is sealed as its frame holds it now: a dispatch that parked after writing must not send
            // a value a later dispatch of the session has since replaced (EXEC-DIST-7).
            let shared_slot = self.entity_is_shared(&outcome.linked_entity);
            SEAL_SLOT.with(|slot| {
                let mut slot = slot.borrow_mut();
                let frames = self.frames.read();
                let look = |slot: &mut (String, String), own: bool, field: &str, wrote: &Value| -> Value {
                    super::frames::frame_slot_into(slot, trait_name, &outcome.linked_entity, &outcome.entity_id, session.as_deref(), shared_slot && !own);
                    frames.get(&*slot).and_then(|frame| frame.get(field)).unwrap_or(wrote).clone()
                };
                let fields = written.entry(shared_key.clone()).or_default();
                match &intrinsic {
                    Some(names) => {
                        let own_key = self.own_row_frame_key(trait_name, &outcome.entity_id);
                        for (k, v) in outcome.written_values() {
                            let own = names.iter().any(|n| n == k.as_str());
                            let key = if own { own_key.clone() } else { shared_key.clone() };
                            let now = look(&mut *slot, own, k.as_str(), v);
                            written.entry(key).or_default().insert(k.clone(), now);
                        }
                    }
                    None => fields.extend(outcome.written_values().map(|(k, v)| (k.clone(), look(&mut *slot, false, k.as_str(), v)))),
                }
            });
            let id = outcome.entity_data.get("id").filter(|id| !id.is_null());
            let own_key = intrinsic.as_ref().map(|_| self.own_row_frame_key(trait_name, &outcome.entity_id));
            for key in std::iter::once(&shared_key).chain(own_key.as_ref()) {
                if let (Some(fields), Some(id)) = (written.get_mut(key), id) {
                    fields.insert(orbital_core_base::static_key!("id"), id.clone());
                }
            }
            // A row dropped before this seal may have had its removal taken by another seal of the session (EXEC-DIST-7).
            if self.keyed_row_gone(trait_name, &outcome.entity_id) {
                for key in std::iter::once(&shared_key).chain(own_key.as_ref()) {
                    if written.contains_key(key) && !gone.contains(key) {
                        gone.push(key.clone());
                    }
                }
            }
        }
        let mut writes: Vec<(String, FrameWrite)> = written
            .into_iter()
            .map(|(key, fields)| (key, FrameWrite::Fields(fields)))
            .collect();
        let mut removed = self.take_removed_rows();
        for frame in gone {
            if !removed.contains(&frame) {
                removed.push(frame);
            }
        }
        writes.extend(removed.into_iter().map(|frame| (frame, FrameWrite::Removed)));
        self.push_state_writes(outcomes, &|t: &str| boot.contains(t), &mut writes);
        writes
    }

    /// For a protocol 2 record only (EXEC-DIST-4): the state of each server-run trait instance a step of `outcomes` ran,
    /// keyed `Trait` or `Trait#row`, so it moves with the frames under the delta's version.
    fn push_state_writes(&self, outcomes: &[(String, ProcessEventResult)], boot: &dyn Fn(&str) -> bool, writes: &mut Vec<(String, FrameWrite)>) {
        let session = self.thread_session();
        let logs = self
            .view_records
            .records
            .lock()
            .get(session.as_deref().unwrap_or(PROGRAM_SESSION))
            .is_some_and(ViewRecord::logs);
        if !logs {
            return;
        }
        let defs = self.registry.trait_definitions.read();
        for (trait_name, outcome) in outcomes {
            let server_run = defs.get(trait_name).is_some_and(|def| self.dispatch_mode_of(def) == DispatchMode::PersistedAwaited);
            if outcome.executed && server_run && !boot(trait_name) {
                writes.push((self.own_row_frame_key(trait_name, &outcome.entity_id), FrameWrite::State(outcome.new_state.clone())));
            }
        }
    }

    /// Whether keyed `row` of `trait_name` no longer exists: no instance in this session or the program session.
    fn keyed_row_gone(&self, trait_name: &str, row: &str) -> bool {
        if !self.is_keyed_row(trait_name, row) {
            return false;
        }
        let in_session = self.session_eid(row);
        let states = self.state_manager.read();
        states.get_state(trait_name, Some(row)).is_none() && states.get_state(trait_name, Some(in_session.as_str())).is_none()
    }

    /// Seal what `outcomes` wrote onto `response`: [`Self::frame_writes`] then [`Self::seal_frames`].
    pub fn seal_outcomes(
        &self,
        response: &mut EventResponse,
        outcomes: &[(String, ProcessEventResult)],
        entity_id: Option<&str>,
        whole_frames: bool,
    ) {
        let writes = self.frame_writes(outcomes, entity_id, whole_frames);
        self.seal_frames(response, writes);
    }

    /// The response of a dispatch that ran `outcomes`, its frames sealed against this session's record.
    pub fn response_for(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        seed_trait: &str,
        event: &str,
    ) -> EventResponse {
        let mut response = EventResponse::from_process_results(outcomes, seed_trait, event);
        self.seal_outcomes(&mut response, outcomes, None, false);
        response
    }

    /// Sessions that keep a view record now.
    pub fn view_records_held(&self) -> usize {
        self.view_records.retained()
    }
}

/// What a client holds of the server sessions' records: the version it is at and each frame's id.
#[derive(Default)]
pub(super) struct InboundViews {
    views: Mutex<HashMap<String, InboundView>>,
}

impl InboundViews {
    pub(super) fn view_count(&self) -> usize {
        self.views.lock().len()
    }

    /// Whether a host numbered a record's epoch to this client: it speaks frame protocol 2, so its server-run traits'
    /// states reach this client as `state` ops and never through the unversioned `states`.
    pub(super) fn versioned(&self) -> bool {
        self.views.lock().values().any(|view| view.epoch.is_some())
    }

    /// A gap a held delta waits behind: the version to ask `framesSince` from.
    fn gap(&self) -> Option<FramesResync> {
        self.views
            .lock()
            .iter()
            .find(|(_, view)| !view.held.is_empty())
            .map(|(session, view)| FramesResync { session: session.clone(), since: view.version })
    }
}

/// The most deltas a client holds ahead of a gap (EXEC-DIST-7); past it the oldest goes, and the resync fills it.
const HELD_DELTAS: usize = 32;

#[derive(Default, Clone)]
struct InboundView {
    version: u64,
    /// The epoch `version` counts in; `None` until a host named one.
    epoch: Option<FrameEpoch>,
    ids: HashMap<String, String>,
    known: std::collections::BTreeSet<String>,
    /// Deltas that start past `version`, waiting for the ones between.
    held: Vec<FrameDelta>,
}

/// What a client does with a versioned delta (EXEC-DIST-7).
enum Admit {
    Apply,
    /// Already applied: `to` at or behind the version held.
    Skip,
    /// It starts past the version held: kept until the gap closes.
    Hold,
    /// Another incarnation's versions, not a snapshot: they never compare with the ones held.
    Foreign,
}

impl InboundView {
    /// A client at `h` applies a delta when `from ≤ h < to` in the epoch it holds, ignores it when `to ≤ h`, holds it
    /// when `from > h`; another epoch's delta applies only as a snapshot. An unversioned-epoch (protocol 1) snapshot
    /// always applies, as a revived protocol 1 record restarts its versions.
    fn admit(&self, delta: &FrameDelta) -> Admit {
        let theirs = delta.epoch.as_deref().copied();
        if theirs.is_some() && self.epoch.is_some() && theirs != self.epoch {
            return if delta.is_snapshot() { Admit::Apply } else { Admit::Foreign };
        }
        if theirs.is_none() && delta.is_snapshot() {
            return Admit::Apply;
        }
        if delta.to <= self.version && !(delta.from == self.version && delta.ops.is_empty()) {
            return Admit::Skip;
        }
        if delta.from <= self.version {
            Admit::Apply
        } else {
            Admit::Hold
        }
    }

    fn hold(&mut self, delta: &FrameDelta) {
        if self.held.len() >= HELD_DELTAS {
            self.held.remove(0);
        }
        self.held.push(delta.clone());
    }

    /// The held delta that applies now, taken; held deltas already passed, or of another epoch, are dropped.
    fn take_ready(&mut self) -> Option<FrameDelta> {
        let (version, epoch) = (self.version, self.epoch);
        self.held.retain(|held| held.to > version && held.epoch.as_deref().copied().is_none_or(|theirs| Some(theirs) == epoch));
        let at = self.held.iter().position(|held| held.from <= version)?;
        Some(self.held.remove(at))
    }
}

/// The records this client must fetch the frames of again: its version of `session` fell behind a delta.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct FramesResync {
    pub session: String,
    pub since: u64,
}

/// A server delta folded into this kernel: the writes it made (what a painter of this kernel's frames is owed) or
/// the resync a version gap calls for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FramesApplied {
    pub writes: Vec<(String, FrameWrite)>,
    pub resync: Option<FramesResync>,
    /// The id each written frame is held under.
    pub ids: HashMap<String, String>,
    /// The listeners of the answer's delivered emits the host's step list shows it did not run, which this fold ran:
    /// their steps are this client's to post (EXEC-DIST-10).
    pub host_left: Vec<String>,
}

impl RuntimeKernel {
    /// The trait a frame is written through and its entity type: the frame's own trait, or any trait bound to the
    /// `[shared]` entity.
    fn frame_home(&self, frame: &str) -> Option<(String, String)> {
        let defs = self.registry.trait_definitions.read();
        match frame.strip_prefix("$shared::") {
            Some(entity) => defs
                .values()
                .filter(|def| def.linked_entity.as_deref() == Some(entity))
                .map(|def| def.name.clone())
                .min()
                .map(|name| (name, entity.to_string())),
            None => defs.get(frame).map(|def| {
                (
                    def.name.clone(),
                    def.linked_entity
                        .clone()
                        .unwrap_or_else(|| def.name.clone()),
                )
            }),
        }
    }

    /// Whether the client keeps its own copy of every trait bound to `frame`: a host's report of it is ignored.
    fn frame_is_kept_here(&self, frame: &str, kept_here: &dyn Fn(&str) -> bool) -> bool {
        let defs = self.registry.trait_definitions.read();
        match frame.strip_prefix("$shared::") {
            Some(entity) => defs
                .values()
                .filter(|def| def.linked_entity.as_deref() == Some(entity))
                .all(|def| kept_here(&def.name)),
            None => kept_here(frame),
        }
    }

    pub(super) fn remove_trait_frame(&self, trait_name: &str, entity_type: &str, entity_id: &str) {
        let slot = self.frame_slot(trait_name, entity_type, entity_id);
        let mut frames = self.frames.write();
        frames.remove(&slot);
        if self.shared_intrinsic_fields(entity_type).is_some() {
            frames.remove(&self.own_frame_slot(trait_name, entity_id));
        }
    }

    /// Fold a server's frame delta into this kernel's frames by its range (EXEC-DIST-7): at a held version `h` with
    /// `from ≤ h < to` it applies, with `to ≤ h` it changes nothing, past `h` it is held until the deltas between arrive
    /// (and asks for a resync meanwhile), and another epoch's delta applies only as a snapshot. A delta that applies
    /// lets every held delta that now follows it apply too. `base` is the rows the leg carried, by frame: a field equal
    /// to the client's own is the host echoing it, not a write. A frame only traits the client keeps its own copy of
    /// read keeps the client's value (EXEC-DIST-4).
    pub fn apply_server_frames(
        &self,
        delta: &FrameDelta,
        kept_here: &dyn Fn(&str) -> bool,
        base: Option<&HashMap<String, ValueMap>>,
    ) -> Result<FramesApplied, KernelError> {
        let key = delta.session.clone().unwrap_or_default();
        let mut views = self.inbound_views.views.lock();
        let mut view = views.get(&key).cloned().unwrap_or_default();
        if let Some(session) = &delta.session {
            match view.admit(delta) {
                Admit::Apply => {}
                Admit::Skip => return Ok(FramesApplied::default()),
                Admit::Hold => {
                    view.hold(delta);
                    let since = view.version;
                    views.insert(key, view);
                    return Ok(FramesApplied { resync: Some(FramesResync { session: session.clone(), since }), ..Default::default() });
                }
                Admit::Foreign => {
                    return Ok(FramesApplied { resync: Some(FramesResync { session: session.clone(), since: 0 }), ..Default::default() });
                }
            }
        }
        let mut applied = FramesApplied::default();
        self.apply_frame_delta(&mut view, delta, kept_here, base, &mut applied)?;
        if let Some(session) = &delta.session {
            while let Some(next) = view.take_ready() {
                if let Err(refused) = self.apply_frame_delta(&mut view, &next, kept_here, None, &mut applied) {
                    views.insert(key, view);
                    return Err(refused);
                }
            }
            if !view.held.is_empty() {
                applied.resync = Some(FramesResync { session: session.clone(), since: view.version });
            }
        }
        applied.ids = view.ids.clone();
        views.insert(key, view);
        Ok(applied)
    }

    /// The resync a held delta still waits on, if one does.
    pub fn frames_gap(&self) -> Option<FramesResync> {
        self.inbound_views.gap()
    }

    /// One admitted delta applied to this kernel's frames and to `view`, its writes added to `applied`. Nothing is
    /// written, and `view` is left as it was, when the delta is refused.
    fn apply_frame_delta(
        &self,
        view: &mut InboundView,
        delta: &FrameDelta,
        kept_here: &dyn Fn(&str) -> bool,
        base: Option<&HashMap<String, ValueMap>>,
        applied: &mut FramesApplied,
    ) -> Result<(), KernelError> {
        let mut ids = view.ids.clone();
        let mut known = view.known.clone();
        let mut writes: Vec<(String, FrameWrite)> = Vec::new();
        let mut states: Vec<(String, String)> = Vec::new();
        let push_fields = |writes: &mut Vec<(String, FrameWrite)>,
                           frame: &str,
                           fields: ValueMap| {
            match writes.iter_mut().rev().find(|(held, _)| held == frame) {
                Some((_, FrameWrite::Fields(held))) => held.extend(fields),
                _ => writes.push((frame.to_string(), FrameWrite::Fields(fields))),
            }
        };
        for op in &delta.ops {
            match op {
                FrameOp::Clear => {
                    for frame in std::mem::take(&mut known) {
                        writes.push((frame, FrameWrite::Removed));
                    }
                    ids.clear();
                }
                FrameOp::Del { frame } => {
                    ids.remove(frame);
                    known.remove(frame);
                    writes.push((frame.clone(), FrameWrite::Removed));
                }
                FrameOp::Put { frame, fields } => {
                    known.insert(frame.clone());
                    push_fields(&mut writes, frame, fields.clone())
                }
                FrameOp::Set { frames } => {
                    for (frame, fields) in frames {
                        known.insert(frame.clone());
                        push_fields(&mut writes, frame, fields.clone());
                    }
                }
                FrameOp::State { frame, state } => match states.iter_mut().find(|(held, _)| held == frame) {
                    Some((_, held)) => held.clone_from(state),
                    None => states.push((frame.clone(), state.clone())),
                },
            }
        }
        let mut frames = Vec::new();
        for (frame, write) in writes {
            if self.frame_is_kept_here(&frame, kept_here) {
                continue;
            }
            match write {
                FrameWrite::Fields(mut fields) => {
                    if let Some(carried) = base.and_then(|base| base.get(&frame)) {
                        fields = fields
                            .into_iter()
                            .filter(|(field, value)| {
                                field == "id" || carried.get(field) != Some(value)
                            })
                            .collect();
                    }
                    // A trait's frame is the one its own steps read; the `id` its row names is a field of it.
                    frames.push((frame, FrameWrite::Fields(fields)));
                }
                other => frames.push((frame, other)),
            }
        }
        for (frame, write) in &frames {
            let Some((_, entity_type)) = self.frame_home(frame) else {
                return Err(KernelError::Internal(format!("server response refused: it writes frame `{frame}`, which this program does not declare")));
            };
            if let FrameWrite::Fields(fields) = write {
                let row = Value::object(fields.clone());
                let id = ids
                    .get(frame)
                    .cloned()
                    .unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
                let keyed = match &row {
                    Value::Object(map) if !map.contains_key("id") => {
                        let mut map = map.clone();
                        map.insert(orbital_core_base::static_key!("id"), Value::string(id));
                        Value::Object(map)
                    }
                    _ => row.clone(),
                };
                if let Some(misfit) = self.rows_misfit(&entity_type, [&keyed]) {
                    return Err(KernelError::Internal(format!(
                        "server response refused: {misfit}"
                    )));
                }
            }
        }
        let mut moved: Vec<(String, String, String)> = Vec::new();
        for (instance, state) in states {
            let (trait_name, row) = match instance.split_once(super::keyed_rows::ROW_FRAME_SEPARATOR) {
                Some((trait_name, row)) => (trait_name.to_string(), row.to_string()),
                None => (instance.clone(), RUNTIME_SINGLETON.to_string()),
            };
            match self.trait_dispatch_mode(&trait_name) {
                None => {
                    return Err(KernelError::Internal(format!("server response refused: it moves the state of trait `{trait_name}`, which this program does not declare")));
                }
                // The host sends only its own traits' states; one the client commits itself stays the client's.
                Some(DispatchMode::PersistedAwaited) => moved.push((trait_name, row, state)),
                Some(_) => {}
            }
        }
        for (frame, write) in &frames {
            let Some((trait_name, entity_type)) = self.frame_home(frame) else {
                continue;
            };
            let id = ids
                .get(frame)
                .cloned()
                .unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
            match write {
                FrameWrite::Fields(fields) => {
                    self.write_trait_frame(
                        &trait_name,
                        &entity_type,
                        &id,
                        &SharedEntity::from_value_ref(&Value::object(fields.clone())),
                    );
                }
                FrameWrite::Removed => self.remove_trait_frame(&trait_name, &entity_type, &id),
                FrameWrite::Replaced(_) | FrameWrite::State(_) => {}
            }
        }
        if !moved.is_empty() {
            let mut state_manager = self.state_manager.write();
            for (trait_name, row, state) in &moved {
                let entity_id = self.state_key(Some(row.as_str()));
                if state_manager.get_or_create_state(trait_name, entity_id.as_deref()).is_ok() {
                    if let Some(held) = state_manager.get_state_mut(trait_name, entity_id.as_deref()) {
                        held.transition_to(state);
                    }
                }
            }
        }
        if let Some(identity) = &delta.identity {
            self.mirror_identity(identity);
        }
        if let Some(theme) = &delta.theme {
            self.mirror_theme(theme);
        }
        if delta.session.is_some() {
            view.version = delta.to;
            if let Some(epoch) = delta.epoch.as_deref() {
                if view.epoch != Some(*epoch) {
                    view.held.clear();
                }
                view.epoch = Some(*epoch);
            }
        }
        view.ids = ids;
        view.known = known;
        applied.writes.extend(frames);
        Ok(())
    }
}
