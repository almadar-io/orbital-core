//! The client view record (K5, EXEC-DIST-7): per session, the frames the kernel last sent, a version and the record's
//! epoch, and for a client of frame protocol 2 a bounded log of its last deltas. A response carries the diff of what its
//! dispatch wrote against the record, then the record advances; `frames_since` answers a client that fell behind with a
//! snapshot, or a protocol 2 client with the log merged from its version while the log reaches it. A protocol 1 client
//! is sent exactly what it was sent before epochs. The record is the one reconciliation owner: a client applies ops
//! only at the version they start from and never merges rows by its own rules.

use super::*;
use crate::effects::frame_delta::{FrameDelta, FrameEpoch, FrameIdentity, FrameLocale, FrameOp, FrameTheme};
use orbital_core_base::collections::IndexMap;
use orbital_core_base::sync::Mutex;

mod frame_log;
use frame_log::FrameLog;
pub mod client_fold;
use client_fold::{Confirmed, Folded, Owners, Paint};

/// The session of dispatches that name no client (ticks, boot, the client-role kernel's own responses), as the wire spells it.
pub use orbital_core_base::session_key::PROGRAM_WIRE as PROGRAM_SESSION;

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
    /// The locale the last delta carried; `None` until one did.
    locale: Option<FrameLocale>,
}

/// A frame as the record last sent it, and its held bytes (0 below protocol 2, which keeps no log).
struct HeldFrame {
    entity: SharedEntity,
    bytes: u64,
}

impl HeldFrame {
    /// What `frame` holds: its key and each of its fields, counted on its own, so one field changed is one field counted.
    fn measure(frame: &str, entity: &SharedEntity) -> u64 {
        frame.len() as u64 + entity.fields().into_iter().flatten().map(|(field, value)| Self::field_bytes(field, value)).sum::<u64>()
    }

    fn field_bytes(field: &Shared<String>, value: &Arc<Value>) -> u64 {
        let mut held = orbital_core_base::held::HeldBytes::default();
        held.field(field, value);
        held.bytes()
    }

    /// Write `field`, its bytes counted when `measured`.
    fn set(&mut self, field: &Shared<String>, value: &Value, measured: bool) {
        let held = |entity: &SharedEntity| entity.field_arc(field).filter(|_| measured).map_or(0, |value| Self::field_bytes(field, value));
        let gone = held(&self.entity);
        self.entity.set_field(field.clone(), value.clone());
        self.bytes = self.bytes - gone + held(&self.entity);
    }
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
            locale: None,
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
                held.bytes = HeldFrame::measure(frame, &held.entity);
                self.bytes += held.bytes;
            }
        } else if !self.logs() {
            self.log = FrameLog::default();
            self.states = IndexMap::default();
        }
    }

    fn hold(&mut self, frame: String, entity: SharedEntity) -> bool {
        let bytes = if self.logs() { HeldFrame::measure(&frame, &entity) } else { 0 };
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
                    let same = self.frames.get(&frame).is_some_and(|held| match held.entity.fields() {
                        Some(held_fields) => {
                            held_fields.len() == fields.len()
                                && fields.iter().all(|(field, value)| held.entity.get(field).is_some_and(|held| held.equals_sharing(value)))
                        }
                        None => held.entity.to_value().equals_sharing(&Value::object(fields.clone())),
                    });
                    if !same {
                        let whole = SharedEntity::from_value_ref(&Value::object(fields.clone()));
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
                        let before = held.bytes;
                        let mut changed = ValueMap::default();
                        for (field, value) in fields {
                            if !held.entity.get(&field).is_some_and(|held| held.equals_sharing(&value)) {
                                held.set(&field, &value, logs);
                                changed.insert(field, value);
                            }
                        }
                        self.bytes = self.bytes - before + held.bytes;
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
    fn advance(
        &mut self,
        ops: &mut Vec<FrameOp>,
        identity: Option<&FrameIdentity>,
        theme: Option<&FrameTheme>,
        locale: Option<&FrameLocale>,
    ) -> u64 {
        if self.version == 0 {
            ops.insert(0, FrameOp::Clear);
        }
        let from = self.version;
        self.version += 1;
        if self.logs() {
            self.log.push(from, ops, identity, theme, locale, self.bytes);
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
            locale: self.locale.clone(),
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
                locale: None,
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
                locale: merged.locale,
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

/// What one process keeps of its view: whether it is a scratch session, and its record. A request served by a process
/// that keeps no record (a scratch session, a fork) gets an unversioned delta: ops with no cursor, applied wherever
/// they land. It is dropped as one value with the process.
#[derive(Default)]
pub(super) struct ProcessView {
    scratch: bool,
    record: Option<Box<ViewRecord>>,
}

impl ProcessView {
    /// What this part holds: its record and its scratch mark.
    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        usize::from(self.record.is_some()) + usize::from(self.scratch)
    }
}

/// How this kernel makes view records; each record is its session's process's.
#[derive(Default)]
pub(super) struct ViewRecords {
    unversioned: std::sync::atomic::AtomicBool,
    epochs: Epochs,
}

impl ViewRecords {
    pub(super) fn keep_none(&self) {
        self.unversioned
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl dispatch_scope::ProcessRecords {
    pub(super) fn mark_scratch(&self, session: &str) {
        if let Some(key) = table_key(Some(session)) {
            self.write(&key, |process| process.view.scratch = true);
        }
    }

    pub(super) fn is_scratch(&self, key: &SessionKey) -> bool {
        self.read(key, |process| process.view.scratch).unwrap_or(false)
    }

    /// What `process` holds of its view.
    #[cfg(test)]
    pub(super) fn view_held_for(&self, process: &SessionKey) -> usize {
        self.read(process, |process| process.view.held()).unwrap_or(0)
    }

    fn view_sum(&self, mut of: impl FnMut(&ProcessView) -> u64) -> u64 {
        let mut sum = 0;
        self.each(|_, process| sum += of(&process.view));
        sum
    }

    pub(super) fn views_retained(&self) -> usize {
        self.view_sum(|view| u64::from(view.record.is_some())) as usize
    }

    pub(super) fn view_frame_count(&self) -> usize {
        self.view_sum(|view| view.record.as_ref().map_or(0, |record| record.frames.len() as u64)) as usize
    }

    pub(super) fn view_frame_bytes(&self) -> u64 {
        let mut held = orbital_core_base::held::HeldBytes::default();
        self.each(|_, process| {
            for (frame, entity) in process.view.record.iter().flat_map(|record| &record.frames) {
                held.raw(frame.capacity() as u64);
                held.entity(&entity.entity);
            }
        });
        held.bytes()
    }

    pub(super) fn scratch_count(&self) -> usize {
        self.view_sum(|view| u64::from(view.scratch)) as usize
    }

    /// The deltas every record's log keeps, summed over sessions.
    pub(super) fn view_log_entries(&self) -> usize {
        self.view_sum(|view| view.record.as_ref().map_or(0, |record| record.log.len() as u64)) as usize
    }

    /// The held bytes every record's log keeps, summed over sessions.
    pub(super) fn view_log_bytes(&self) -> u64 {
        self.view_sum(|view| view.record.as_ref().map_or(0, |record| record.log.bytes()))
    }
}

/// Where a delta is cursored: the record of one session, or nowhere.
enum Cursor {
    Session(SessionKey),
    None,
}

impl RuntimeKernel {

    /// The boot id every record this kernel makes from now on counts its epochs under; a host declares one so its
    /// restarts are told apart by something other than its clock.
    pub fn set_frames_boot(&self, boot: u64) {
        *self.view_records.epochs.boot.lock() = Some(boot);
    }

    /// Called after a write that may make `session`'s record: its end marks it before dropping the record, so a write
    /// that lands after the drop sees the mark here (EXEC-DIST-9).
    pub(super) fn forget_if_ended(&self, session: &SessionKey) {
        let ended = || session.viewer_id().is_some_and(|id| self.sessions.ended_sessions.read().contains_key(id) || self.session_lives.scratch_dropped(id));
        if ended() {
            self.records.forget_ended(session, ended);
        }
    }

    /// Sessions that keep a view record now.
    pub fn view_records_held(&self) -> usize {
        self.records.views_retained()
    }
}

impl crate::kernel::Turn<'_> {
    fn view_cursor(&self) -> Cursor {
        if self
            .kernel().view_records
            .unversioned
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Cursor::None;
        }
        let Some(key) = self.session_key() else {
            return Cursor::None;
        };
        if self.kernel().records.is_scratch(&key) {
            return Cursor::None;
        }
        Cursor::Session(key)
    }

    /// Put the diff of `writes` against this session's record on `response`, then advance the record. An empty diff
    /// changes nothing: no delta, no version bump.
    pub fn seal_frames(&self, response: &mut EventResponse, writes: Vec<(String, FrameWrite)>) {
        response.frames = self.diff_frames(writes);
        if let Some(delta) = response.frames.as_ref().filter(|delta| !delta.ops.is_empty()) {
            let ops = u32::try_from(delta.ops.len()).ok();
            self.hop(super::hop::HopKind::Sealed, super::hop::HopFacts { ops, ..Default::default() });
        }
    }

    /// The diff itself, for a caller that holds no response (a fold reporting what it painted).
    pub fn diff_frames(&self, writes: Vec<(String, FrameWrite)>) -> Option<FrameDelta> {
        let mut merged: Vec<(String, FrameWrite)> = Vec::with_capacity(writes.len());
        let mut last_of: HashMap<String, usize> = HashMap::with_capacity(writes.len());
        for (frame, write) in writes {
            match (last_of.get(&frame).map(|at| &mut merged[*at].1), write) {
                (Some(FrameWrite::Fields(held)), FrameWrite::Fields(more)) => held.extend(more),
                (_, write) => {
                    last_of.insert(frame.clone(), merged.len());
                    merged.push((frame, write));
                }
            }
        }
        let writes = merged;
        let identity = self.mirrored_identity();
        let theme = self.mirrored_theme();
        let locale = self.mirrored_locale();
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
                let locale = locale.filter(|locale| locale.code.is_some());
                (!ops.is_empty() || identity.is_some() || theme.is_some() || locale.is_some()).then_some(FrameDelta {
                    session: None,
                    epoch: None,
                    from: 0,
                    to: 0,
                    ops,
                    identity,
                    theme,
                    locale,
                })
            }
            Cursor::Session(session) => {
                // The server's own endpoint orbitals are not in the client's program (EXEC-ENDPOINT-5): their frames and
                // states, a keyed row's included, never enter the client's record, so they neither advance its versions
                // nor reach its snapshots.
                let writes: Vec<(String, FrameWrite)> = {
                    let endpoint = self.program().endpoint_traits.clone();
                    writes.into_iter().filter(|(frame, _)| !endpoint.contains(state_instance_parts(frame).0)).collect()
                };
                let delta = self.kernel().records.write(&session, |process| {
                let record = process.view.record.get_or_insert_with(|| Box::new(ViewRecord::new(self.kernel().view_records.epochs.next(|| self.kernel().clock_now()))));
                let mut ops = record.diff(writes);
                let sent = record.identity.clone().or_else(|| ops.is_empty().then(FrameIdentity::default));
                let changed = identity.filter(|current| sent.as_ref() != Some(current));
                // A session that never bound a theme sends none, so it never replaces a theme the client bound itself.
                let sent_theme = record.theme.clone().unwrap_or_default();
                let theme_changed = theme.filter(|current| sent_theme != *current);
                let sent_locale = record.locale.clone().unwrap_or_default();
                let locale_changed = locale.filter(|current| sent_locale != *current);
                if ops.is_empty() && changed.is_none() && theme_changed.is_none() && locale_changed.is_none() {
                    if record.version == 0 {
                        return None;
                    }
                    return Some(FrameDelta {
                        session: Some(session.wire().to_string()),
                        epoch: record.wire_epoch(),
                        from: record.version,
                        to: record.version,
                        ops,
                        identity: None,
                        theme: None,
                        locale: None,
                    });
                }
                if locale_changed.is_some() {
                    record.locale = locale_changed.clone();
                }
                if changed.is_some() {
                    record.identity = changed.clone();
                }
                if theme_changed.is_some() {
                    record.theme = theme_changed.clone();
                }
                let from = record.advance(&mut ops, changed.as_ref(), theme_changed.as_ref(), locale_changed.as_ref());
                Some(FrameDelta {
                    session: Some(session.wire().to_string()),
                    epoch: record.wire_epoch(),
                    from,
                    to: record.version,
                    ops,
                    identity: changed,
                    theme: theme_changed,
                    locale: locale_changed,
                })
                });
                self.kernel().forget_if_ended(&session);
                delta
            }
        }
    }

    /// A delegated leg carried the client's copy of the frame at `slot` (EXEC-DIST-11): the record holds those field
    /// values as what the client shows, so a host write is diffed against them and not against what the record last sent
    /// (EXEC-DIST-7). A field the browser reads that the copy lacks is dropped from the record, so the host's next write
    /// of it is a difference and is sent. A frame the record does not hold yet, or a session that keeps no record, changes nothing.
    pub(super) fn hold_client_copy(&self, slot: &(String, String), copy: &Value) {
        let Cursor::Session(session) = self.view_cursor() else { return };
        let Some(fields) = copy.as_object() else { return };
        let frame = self.kernel().client_frame_key(slot);
        let facts = self.kernel().browser_facts();
        let narrowed = facts.reads.get(slot.0.as_str());
        self.kernel().records.write_existing(ProcessRef::of(&session), |process| {
        let Some(record) = process.view.record.as_deref_mut() else { return };
        let logs = record.logs();
        let Some(held) = record.frames.get_mut(&frame) else { return };
        let before = held.bytes;
        let current = held.entity.to_value();
        if let Some(current) = current.as_object() {
            let lacking = |field: &str| fields.get(field).is_none() && narrowed.is_none_or(|read| read.keeps(field));
            if current.keys().any(|field| lacking(field.as_str())) {
                let kept: ValueMap = current
                    .iter()
                    .filter(|(field, _)| !lacking(field.as_str()))
                    .map(|(field, value)| (field.clone(), value.clone()))
                    .collect();
                if logs {
                    held.bytes -= held.entity.fields().into_iter().flatten().filter(|(field, _)| lacking(field.as_str())).map(|(field, value)| HeldFrame::field_bytes(field, value)).sum::<u64>();
                }
                held.entity = SharedEntity::from_value_ref(&Value::object(kept));
            }
        }
        for (field, value) in fields.iter() {
            if !held.entity.get(field).is_some_and(|held| held.equals_sharing(value)) {
                held.set(field, value, logs);
            }
        }
        record.bytes = record.bytes - before + held.bytes;
        });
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

    fn with_record<R>(&self, f: impl FnOnce(&str, &mut ViewRecord) -> R) -> Option<R> {
        let Cursor::Session(session) = self.view_cursor() else {
            return None;
        };
        let answer = self.kernel().records.write(&session, |process| {
            let record = process.view.record.get_or_insert_with(|| Box::new(ViewRecord::new(self.kernel().view_records.epochs.next(|| self.kernel().clock_now()))));
            Some(f(session.wire(), record))
        });
        self.kernel().forget_if_ended(&session);
        answer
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
            // A client is sent the frames of the traits its page declares; a boot trait's are the program's (EXEC-DIST-8, -9).
            let viewer = self.thread_session().is_some();
            let programs = |trait_name: &str| viewer && self.kernel().program_wide(trait_name);
            for (trait_name, outcome) in outcomes.iter().filter(|(trait_name, outcome)| !programs(trait_name) && !self.outcome_row_hidden(trait_name, outcome)) {
                if let Some(fields) = outcome
                    .entity_data
                    .fields()
                    .filter(|fields| !fields.is_empty())
                {
                    let intrinsic = self.kernel().trait_shared_intrinsic(trait_name);
                    for (k, v) in fields.iter() {
                        let own = intrinsic.as_ref().is_some_and(|names| names.iter().any(|n| n == k.as_str()));
                        let key = if own { trait_name.clone() } else { self.kernel().trait_frame_key(trait_name) };
                        whole.entry(key).or_default().insert(k.clone(), (**v).clone());
                    }
                }
            }
            let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
            let mut seed = |frames: &super::frame_table::FrameTable, eid: &str| {
                let mut held: Vec<(&String, &SharedEntity)> = frames
                    .iter()
                    .filter(|((_, frame_eid), frame)| {
                        frame_eid == eid && frame.fields().is_some_and(|f| !f.is_empty())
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
            };
            self.with_session_frames(|frames| seed(frames, eid));
            // A scheduled row's frames are in its own record, not the session's.
            let seeded = |trait_name: &str, outcome: &ProcessEventResult| {
                self.kernel().a_scheduled_row(trait_name, &outcome.entity_id) && !programs(trait_name) && !self.held_row_judged(trait_name, outcome).unwrap_or_else(|| self.row_hidden(trait_name, &outcome.entity_id, &outcome.entity_data))
            };
            for (trait_name, outcome) in outcomes.iter().filter(|(trait_name, outcome)| seeded(trait_name, outcome)) {
                self.with_frames(trait_name, &outcome.entity_id, |frames| seed(frames, &outcome.entity_id));
            }
            let mut writes: Vec<(String, FrameWrite)> = whole
                .into_iter()
                .map(|(key, fields)| (key, FrameWrite::Fields(fields)))
                .collect();
            self.push_state_writes(outcomes, &|t: &str| self.kernel().program_wide(t), true, &mut writes);
            self.cut_hidden_rows(outcomes, &mut writes);
            return writes;
        }
        let (mut written, mut gone) = self.step_writes(outcomes, true);
        self.sibling_writes(outcomes, |_, _| true, |sibling, row, saved, by_step| self.session_copy_refused(sibling, row, saved, by_step), |sibling, row, saved| {
            let key = self.kernel().row_frame_key(sibling, row);
            let Some(saved) = saved.filter(|saved| !self.kernel().a_scheduled_row(sibling, row) || !self.step_row_hidden(sibling, row, &super::live::saved_row(saved))) else {
                if !gone.contains(&key) {
                    gone.push(key);
                }
                return;
            };
            let fields = written.entry(key).or_default();
            for (k, v) in saved.as_object().into_iter().flat_map(|saved| saved.iter()) {
                fields.insert(k.clone(), v.clone());
            }
        });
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
        self.push_state_writes(outcomes, &|t: &str| self.kernel().program_wide(t), true, &mut writes);
        self.cut_hidden_rows(outcomes, &mut writes);
        writes
    }

    /// What each executed step of `outcomes` wrote, by frame key, and the frames of the rows that are gone. With `latest`
    /// a field is sent as its frame holds it now, else as the step wrote it.
    pub(super) fn step_writes(&self, outcomes: &[(String, ProcessEventResult)], latest: bool) -> (IndexMap<String, ValueMap>, Vec<String>) {
        let mut written: IndexMap<String, ValueMap> = IndexMap::default();
        let mut gone: Vec<String> = Vec::new();
        for (trait_name, outcome) in outcomes {
            // A boot trait's row lives in the program session (EXEC-FIELD-3), never in the viewer's record.
            if !outcome.executed || self.kernel().program_wide(trait_name) {
                continue;
            }
            let intrinsic = self.kernel().trait_shared_intrinsic(trait_name);
            let shared_key = self.kernel().row_frame_key(trait_name, &outcome.entity_id);
            // Each written field is sealed as its frame holds it now: a dispatch that parked after writing must not send
            // a value a later dispatch of the session has since replaced (EXEC-DIST-7).
            let shared_slot = self.kernel().entity_is_shared(&outcome.linked_entity);
            {
                let look = |own: bool, field: &str, wrote: &Value| -> Value {
                    if !latest {
                        return wrote.clone();
                    }
                    RuntimeKernel::with_frame_key(trait_name, &outcome.linked_entity, shared_slot && !own, |frame_key| {
                        self.with_frames(trait_name, &outcome.entity_id, |frames| frames.get_at(frame_key, &outcome.entity_id).and_then(|frame| frame.get(field)).unwrap_or(wrote).clone())
                    })
                };
                let fields = written.entry(shared_key.clone()).or_default();
                match &intrinsic {
                    Some(names) => {
                        let own_key = self.kernel().own_row_frame_key(trait_name, &outcome.entity_id);
                        for (k, v) in outcome.written_values() {
                            let own = names.iter().any(|n| n == k.as_str());
                            let key = if own { own_key.clone() } else { shared_key.clone() };
                            let now = look(own, k.as_str(), v);
                            written.entry(key).or_default().insert(k.clone(), now);
                        }
                    }
                    None => fields.extend(outcome.written_values().map(|(k, v)| (k.clone(), look(false, k.as_str(), v)))),
                }
            }
            let id = outcome.entity_data.get("id").filter(|id| !id.is_null());
            let own_key = intrinsic.as_ref().map(|_| self.kernel().own_row_frame_key(trait_name, &outcome.entity_id));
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
        (written, gone)
    }

    /// Bring the frames of the sibling instances `of` picks up to each row `outcomes` saved by an update, and hand each
    /// one refreshed to `wrote` with the saved row. An instance `refused` that row keeps no frame of it and is handed
    /// to `wrote` with none (EXEC-DIST-21).
    pub(super) fn sibling_writes(&self, outcomes: &[(String, ProcessEventResult)], of: impl Fn(&str, &str) -> bool, refused_to: impl Fn(&str, &str, &Value, Option<bool>) -> bool, mut wrote: impl FnMut(&str, &str, Option<&Value>)) {
        let own = self.session_key().filter(|session| session.viewer_id().is_some());
        for SavedUpdate { writer, row_key, entity_type, saved, refused: by_step } in self.saved_updates(outcomes) {
            let Some(id): Option<Value> = saved.as_object().and_then(|row| row.get("id")).cloned() else { continue };
            // Another trait of this session has saved the row since: its copy goes out with its own answer.
            if let (Some(session), Some(id)) = (&own, id.as_str()) {
                if self.kernel().records.saved_since(session, (entity_type, row_key, id), saved) {
                    continue;
                }
            }
            let defs = self.program().trait_definitions.clone();
            for (sibling, def) in defs.iter() {
                if def.linked_entity.as_deref() != Some(entity_type) || self.kernel().program_wide(sibling) {
                    continue;
                }
                if !of(sibling, row_key) {
                    continue;
                }
                let held = self
                    .kernel()
                    .with_instance_record(sibling, row_key, self.thread_session().as_deref(), |process| self.kernel().records.holds_state(process, sibling, row_key))
                    .unwrap_or(false);
                if !held {
                    continue;
                }
                let shared = self.kernel().entity_is_shared(entity_type);
                // Asked first: an entity no viewer is refused copies no row to judge.
                let refused = self.kernel().judges(entity_type) && refused_to(sibling, row_key, saved, by_step);
                let holds = if self.kernel().told_by_notice(writer, sibling, row_key) {
                    // Its own process writes it when told; what the asker is sent is the row as saved.
                    self.with_frames(sibling, row_key, |frames| {
                        let mut slot: (String, String) = (String::new(), String::new());
                        super::frames::frame_slot_into(&mut slot, sibling, entity_type, row_key, shared);
                        frames.get_at(&slot.0, &slot.1).and_then(|held| held.get("id")).is_none_or(|held| *held == id)
                    })
                } else {
                    self.refresh_frame(sibling, entity_type, row_key, &id, saved, refused)
                };
                if !holds {
                    continue;
                }
                wrote(sibling, row_key, Some(saved).filter(|_| !refused));
            }
        }
    }

    /// The rows `outcomes` saved by an update, which siblings copy.
    pub(super) fn saved_updates<'o>(&self, outcomes: &'o [(String, ProcessEventResult)]) -> Vec<SavedUpdate<'o>> {
        let mut saved = Vec::new();
        for (writer, outcome) in outcomes {
            if !outcome.executed || self.kernel().program_wide(writer) {
                continue;
            }
            let judged = outcome.drew.as_deref().map(|drew| &drew.saves_refused[..]).unwrap_or_default();
            for (at, (entity_type, row)) in outcome.effect_results.iter().filter_map(saved_update).enumerate() {
                saved.push(SavedUpdate { writer, row_key: &outcome.entity_id, entity_type, saved: row, refused: judged.get(at).copied() });
            }
        }
        saved
    }

    /// Copy `saved` into `trait_name`'s frame of `row_key`, or drop that frame when `refused`; false when the frame holds
    /// another row, or its record knows a later save of this one.
    fn refresh_frame(&self, trait_name: &str, entity_type: &str, row_key: &str, id: &Value, saved: &Value, refused: bool) -> bool {
        let mut slot: (String, String) = (String::new(), String::new());
        super::frames::frame_slot_into(&mut slot, trait_name, entity_type, row_key, self.kernel().entity_is_shared(entity_type));
        let (key, eid) = (&slot.0, &slot.1);
        let later = |record: &super::dispatch_scope::ProcessState| id.as_str().is_some_and(|id| record.saved_later((entity_type, row_key, id), saved));
        self.with_frames_unless(trait_name, row_key, later, |frames| {
            let mut next = match frames.get_at(key, eid) {
                Some(held) if held.get("id").is_some_and(|held_id| held_id != id) => return false,
                Some(held) => held.clone(),
                None => SharedEntity::empty_object(),
            };
            if refused {
                frames.remove_at(key, eid);
                return true;
            }
            for (k, v) in saved.as_object().into_iter().flat_map(|row| row.iter()) {
                next.set_field(k.clone(), v.clone());
            }
            frames.insert_at(key, eid, next);
            true
        })
        .unwrap_or(false)
    }

    fn holds_row_instance(&self, trait_name: &str, row: &str) -> bool {
        self.kernel()
            .with_instance_record(trait_name, row, None, |process| self.kernel().records.holds_state(process, trait_name, row))
            .unwrap_or(false)
    }

    /// Tell each sibling row process that holds a row `writer`'s step saved: it reads the row in its own turn
    /// ([`Self::reread_row`]), so nobody else writes its frame (EXEC-DIST-21).
    pub(super) fn tell_row_siblings(&self, writer: &str, outcome: &ProcessEventResult) {
        if !outcome.executed || self.kernel().program_wide(writer) {
            return;
        }
        let row_key = outcome.entity_id.as_str();
        for (entity_type, saved) in outcome.effect_results.iter().filter_map(saved_update) {
            let Some(id) = saved.as_object().and_then(|row| row.get("id")) else { continue };
            let defs = self.program().trait_definitions.clone();
            for (sibling, def) in defs.iter() {
                if def.linked_entity.as_deref() != Some(entity_type)
                    || self.kernel().program_wide(sibling)
                    || !self.kernel().told_by_notice(writer, sibling, row_key)
                    || !self.holds_row_instance(sibling, row_key)
                {
                    continue;
                }
                let Some(notice) = super::keyed_parks::RowNotice::post(&self.kernel().records, sibling, row_key) else { continue };
                let process = super::process::ProcessId::Row(self.kernel().row_owner(sibling), row_key.into());
                let id = id.clone();
                self.kernel().post_process_run(process, Box::new(move |turn| turn.reread_row(notice, id)));
            }
        }
    }

    /// A sibling told its row was saved reads it in its own turn and holds the row until its frame has it: a store that
    /// answers later (EXEC-STORE-4) leaves no step of the row between the read and the write.
    fn reread_row(&self, notice: super::keyed_parks::RowNotice, id: Value) {
        let (trait_name, row) = notice.of.clone();
        // Dropped before the read: a later save posts a new notice.
        drop(notice);
        if !self.holds_row_instance(&trait_name, &row) {
            return;
        }
        let Some(own) = self.kernel().self_ref.read().clone() else { return };
        let Some(asked) = id.as_str().map(str::to_string) else { return };
        let entity_type = self.kernel().linked_entity_of(&trait_name).unwrap_or_else(|| trait_name.clone());
        let held = self.hold_parked_turn(None, Some((trait_name.clone(), row.clone())), None);
        let process = self.running_process();
        self.judge_then(
            move |kernel: &RuntimeKernel, step: &orbital_core_eval::evaluator::context::BindingContext| {
                use crate::effects::executor::PersistenceHandler;
                let found = match step.step_role().ledger.as_deref().and_then(|ledger| kernel.rows.stepped(ledger)) {
                    Some(rows) => PersistenceHandler::find(&*rows, &entity_type, &asked),
                    None => PersistenceHandler::find(&*kernel.rows, &entity_type, &asked),
                };
                found.map_err(super::KernelError::Internal)
            },
            move |read| {
                let Some(kernel) = own.upgrade() else { return };
                kernel.post_judgement(process, Box::new(move |turn| {
                    turn.apply_reread(&trait_name, &row, &id, read);
                    drop(held);
                }));
            },
        );
    }

    fn apply_reread(&self, trait_name: &str, row: &str, id: &Value, read: Result<Option<Value>, super::KernelError>) {
        let saved = match read {
            Ok(Some(saved)) => saved,
            // Deleted since: its drop takes the frame.
            Ok(None) => return,
            Err(error) => {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, row, %error, "a saved row could not be read again");
                return;
            }
        };
        if !self.holds_row_instance(trait_name, row) {
            return;
        }
        let entity_type = self.kernel().linked_entity_of(trait_name).unwrap_or_else(|| trait_name.to_string());
        if self.refresh_frame(trait_name, &entity_type, row, id, &saved, false) {
            self.tell_reread_row(trait_name, row, &saved);
        }
    }

    /// `writes` without the frames and states of the shared rows this turn's viewer may not read; a page that holds one
    /// is told to drop it (EXEC-DIST-21).
    fn cut_hidden_rows(&self, outcomes: &[(String, ProcessEventResult)], writes: &mut Vec<(String, FrameWrite)>) {
        for (trait_name, outcome) in telling_steps(outcomes) {
            if self.held_row_judged(trait_name, outcome).unwrap_or_else(|| self.step_or_held_row_hidden(trait_name, &outcome.entity_id, &outcome.entity_data)) {
                self.cut_row(trait_name, &outcome.entity_id, writes);
            }
        }
    }

    /// `response` to a viewer without the states and emits of the shared rows it may not read (EXEC-DIST-21). A saved
    /// row's own notice stays: peers are sent it, and each receiver's door judges its row. `entity_id` names the row
    /// whose held states were echoed without a step.
    pub fn withhold_hidden(&self, response: &mut EventResponse, outcomes: &[(String, ProcessEventResult)], entity_id: Option<&str>) {
        if self.asking_session().is_none() {
            return;
        }
        if let Some(row) = entity_id {
            let judged = |name: &str| outcomes.iter().rev().find(|(of, outcome)| of == name && outcome.entity_id == row).and_then(|(_, outcome)| self.held_row_judged(name, outcome));
            response.states.retain(|trait_name, _| !judged(trait_name).unwrap_or_else(|| self.row_hidden(trait_name, row, &SharedEntity::null())));
        }
        let hidden: Vec<(&str, &str)> = telling_steps(outcomes)
            .filter(|(trait_name, outcome)| self.outcome_row_hidden(trait_name, outcome))
            .map(|(trait_name, outcome)| (trait_name.as_str(), outcome.entity_id.as_str()))
            .collect();
        if hidden.is_empty() {
            return;
        }
        tracing::debug!(target: "almadar:trace:access", rows = ?hidden, reason = super::hop::HopReason::ReadRefused.as_str(), "row states and emits withheld");
        response.states.retain(|trait_name, _| !hidden.iter().any(|(of, _)| *of == trait_name.as_str()));
        if let Some(hops) = response.transitions.as_mut() {
            hops.retain(|hop| !hidden.iter().any(|(of, _)| *of == hop.trait_name.as_str()));
        }
        if response.transitions.as_ref().is_some_and(Vec::is_empty) {
            response.transitions = None;
        }
        response.emitted_events.retain(|emitted| {
            let Some(source) = emitted.source.as_ref() else { return true };
            source.persist_success == Some(true)
                || !hidden.iter().any(|(of, row)| source.r#trait.as_deref() == Some(*of) && source.instance_key.as_deref().is_none_or(|key| key == *row))
        });
    }

    /// `writes` with every frame of `trait_name`'s `row` replaced by its removal.
    pub(super) fn cut_row(&self, trait_name: &str, row: &str, writes: &mut Vec<(String, FrameWrite)>) {
        tracing::debug!(target: "almadar:trace:access", trait_name, row, reason = super::hop::HopReason::ReadRefused.as_str(), "row frames withheld");
        let frame = self.kernel().row_frame_key(trait_name, row);
        let own = self.kernel().own_row_frame_key(trait_name, row);
        writes.retain(|(key, _)| *key != frame && *key != own);
        if own != frame {
            writes.push((own, FrameWrite::Removed));
        }
        writes.push((frame, FrameWrite::Removed));
    }

    /// The state a seal states for the instance `outcome` stepped (EXEC-DIST-7): the one its record publishes now,
    /// borrowed from `outcome` while no later step moved it. An instance no record holds is stated as the step left it,
    /// except a dropped keyed row, which only a step that left it in its initial state (EXEC-STEP-1b) may state.
    fn state_told<'o>(&self, trait_name: &str, outcome: &'o ProcessEventResult) -> Option<std::borrow::Cow<'o, str>> {
        use std::borrow::Cow;
        let (row, left) = (outcome.entity_id.as_str(), outcome.new_state.as_str());
        let held = self
            .with_row_process(trait_name, row, |process| {
                self.kernel().records.with_published_state(process, trait_name, row, |now| if now == left { Cow::Borrowed(left) } else { Cow::Owned(now.to_string()) })
            })
            .flatten();
        if held.is_some() {
            return held;
        }
        let stale = self.keyed_row_gone(trait_name, row) && self.kernel().get_initial_state(trait_name).as_deref() != Some(left);
        (!stale).then_some(Cow::Borrowed(left))
    }

    /// `response.states` under the frames' rule, for a client that reads them unversioned (protocol 1, EXEC-DIST-7): each
    /// trait it names is stated as [`Self::state_told`] says, the trait's last outcome winning. A newer state of a row the
    /// viewer may not read is not stated (EXEC-DIST-21).
    pub(super) fn restate_states(&self, response: &mut EventResponse, outcomes: &[(String, ProcessEventResult)]) {
        for (at, (trait_name, outcome)) in outcomes.iter().enumerate() {
            let Some(said) = response.states.get_mut(trait_name.as_str()) else { continue };
            let told = self
                .state_told(trait_name, outcome)
                .filter(|state| **state == *outcome.new_state || !self.step_or_held_row_hidden(trait_name, &outcome.entity_id, &outcome.entity_data));
            match told {
                Some(state) if said.as_str() != state => {
                    said.clear();
                    said.push_str(&state);
                }
                Some(_) => {}
                None if !outcomes[at + 1..].iter().any(|(later, _)| later == trait_name) => {
                    response.states.remove(trait_name.as_str());
                }
                None => {}
            }
        }
    }

    /// For a protocol 2 record only (EXEC-DIST-4): the state of each server-run trait instance a step of `outcomes` ran,
    /// keyed `Trait` or `Trait#row`, so it moves with the frames under the delta's version. With `latest` it is the state
    /// held now; else as the step left it, as [`Self::step_writes`] sends the fields.
    pub(super) fn push_state_writes(&self, outcomes: &[(String, ProcessEventResult)], boot: &dyn Fn(&str) -> bool, latest: bool, writes: &mut Vec<(String, FrameWrite)>) {
        let Some(session) = self.session_key() else {
            return;
        };
        let logs = self.kernel().records.read(&session, |process| process.view.record.as_deref().is_some_and(ViewRecord::logs)).unwrap_or(false);
        if !logs {
            return;
        }
        let defs = self.program().trait_definitions.clone();
        for (trait_name, outcome) in outcomes {
            let server_run = defs.get(trait_name).is_some_and(|def| self.kernel().dispatch_mode_of(def) == DispatchMode::PersistedAwaited);
            if !outcome.executed || !server_run || boot(trait_name) {
                continue;
            }
            // An instance named twice is told its held state twice; the diff sends it once.
            let state = if latest { self.state_told(trait_name, outcome).map(std::borrow::Cow::into_owned) } else { Some(outcome.new_state.clone()) };
            if let Some(state) = state {
                writes.push((self.kernel().own_row_frame_key(trait_name, &outcome.entity_id), FrameWrite::State(state)));
            }
        }
    }

    /// Whether keyed `row` of `trait_name` no longer exists: no instance in this session's record or the keyed row's own.
    pub(super) fn keyed_row_gone(&self, trait_name: &str, row: &str) -> bool {
        if !self.kernel().is_keyed_row(trait_name, row) {
            return false;
        }
        let in_session = self.session_key().is_some_and(|session| self.kernel().records.holds_state(ProcessRef::of(&session), trait_name, row));
        let in_row = self.kernel().records.holds_state(ProcessRef::Row(&self.kernel().row_owner(trait_name), row), trait_name, row);
        !in_session && !in_row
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
        self.restate_states(response, outcomes);
        self.withhold_hidden(response, outcomes, entity_id);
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
}

/// A row a step saved by an update.
pub(super) struct SavedUpdate<'o> {
    pub(super) writer: &'o str,
    pub(super) row_key: &'o str,
    pub(super) entity_type: &'o str,
    pub(super) saved: &'o Value,
    /// Whether the viewer the step answered may not read it; `None` when the step did not judge it.
    pub(super) refused: Option<bool>,
}

/// The entity and row `result` saved by an update, which siblings copy.
pub(super) fn saved_update(result: &crate::kernel::EffectResult) -> Option<(&str, &Value)> {
    let orbital_core_base::effect_types::Effect::Persist { operation: orbital_core_base::effect_types::PersistOperation::Update, entity_type, .. } = &result.effect else { return None };
    if result.is_failed() {
        return None;
    }
    let row = result.return_value.as_ref()?;
    row.as_object()?.get("id").filter(|id| !id.is_null())?;
    Some((entity_type.as_str(), row))
}

impl RuntimeKernel {
    /// Whether `sibling` hears of `writer`'s save on `row` by message: its instance is a row process's and keeps a frame of
    /// its own, in the writer's process or another. Traits of a `[shared]` entity step one frame, which has the save.
    pub(super) fn told_by_notice(&self, writer: &str, sibling: &str, row: &str) -> bool {
        let one_frame = || self.a_scheduled_row(writer, row) && self.linked_entity_of(sibling).is_some_and(|entity| self.entity_is_shared(&entity));
        sibling != writer && self.a_scheduled_row(sibling, row) && !one_frame()
    }
}

/// What a client acknowledged of the server sessions' records (EXEC-DIST-7): the confirmed record per session.
#[derive(Default)]
pub(super) struct InboundViews {
    views: Mutex<ViewTable>,
    /// The states a host sent of server-run traits whose lazy orbital is still pending (EXEC-LOAD-2), keyed as a `state`
    /// op is: each is shown when its page's program lands.
    waiting_states: Mutex<ByResidence<std::collections::BTreeMap<String, String>>>,
}

/// One `T` for each kernel a client's requests run on: the server, and the kernel that keeps the browser's rows
/// (EXEC-DIST-6).
#[derive(Debug, Default)]
pub(crate) struct ByResidence<T> {
    server: T,
    browser: T,
}

/// The steps of `outcomes` that tell a viewer something of their row: the last one on each row, whose state is sent, and
/// any earlier one that wrote or emitted. A new row is made by a step that does neither, on a row nobody owns yet.
fn telling_steps(outcomes: &[(String, ProcessEventResult)]) -> impl Iterator<Item = &(String, ProcessEventResult)> {
    outcomes.iter().enumerate().filter_map(|(at, step)| {
        let (trait_name, outcome) = step;
        let told = outcome.written_values().next().is_some()
            || outcome.effect_results.iter().any(|result| matches!(result.effect, orbital_core_base::effect_types::Effect::Emit { .. }));
        let last = !outcomes[at + 1..].iter().any(|(later, next)| later == trait_name && next.entity_id == outcome.entity_id);
        (told || last).then_some(step)
    })
}

impl<T> ByResidence<T> {
    pub(crate) fn get(&self, at: LegResidence) -> &T {
        match at {
            LegResidence::Server => &self.server,
            LegResidence::Browser => &self.browser,
        }
    }

    pub(crate) fn get_mut(&mut self, at: LegResidence) -> &mut T {
        match at {
            LegResidence::Server => &mut self.server,
            LegResidence::Browser => &mut self.browser,
        }
    }

    pub(crate) fn each(&self) -> [(LegResidence, &T); 2] {
        [(LegResidence::Server, &self.server), (LegResidence::Browser, &self.browser)]
    }
}

/// The confirmed records by session, one for each kernel that runs a session under that name and numbers its own frames,
/// and the one record of deltas that name no session.
#[derive(Default)]
struct ViewTable {
    by_session: HashMap<String, ByResidence<Option<Confirmed>>>,
    sessionless: Option<Confirmed>,
}

impl ViewTable {
    fn records(&self) -> impl Iterator<Item = (&String, LegResidence, &Confirmed)> {
        self.by_session.iter().flat_map(|(session, records)| records.each().into_iter().filter_map(move |(at, record)| record.as_ref().map(|record| (session, at, record))))
    }

    fn record(&self, session: &str, at: LegResidence) -> Option<&Confirmed> {
        self.by_session.get(session)?.get(at).as_ref()
    }

    fn take(&mut self, session: Option<&str>, at: LegResidence) -> Option<Confirmed> {
        match session {
            Some(session) => self.by_session.get_mut(session)?.get_mut(at).take(),
            None => self.sessionless.take(),
        }
    }

    /// Put `record` back under `session`; refused when another writer made one meanwhile.
    fn put(&mut self, session: Option<&str>, at: LegResidence, record: Confirmed) -> Result<(), KernelError> {
        let slot = match session {
            Some(session) => self.by_session.entry(session.to_string()).or_default().get_mut(at),
            None => &mut self.sessionless,
        };
        if slot.is_some() {
            return Err(KernelError::Internal(format!(
                "a second writer made the confirmed record of session {} while its fold ran",
                session.unwrap_or("(none)")
            )));
        }
        *slot = Some(record);
        Ok(())
    }
}

impl InboundViews {
    pub(super) fn view_count(&self) -> usize {
        let views = self.views.lock();
        views.records().count() + usize::from(views.sessionless.is_some())
    }

    /// Whether a host numbered a record's epoch to this client: it speaks frame protocol 2, so its server-run traits'
    /// states reach this client as `state` ops and never through the unversioned `states`.
    pub(super) fn versioned(&self) -> bool {
        self.views.lock().records().any(|(_, _, view)| view.epoch.is_some())
    }

    /// A gap a held delta waits behind and no resync was handed out for yet: the version to ask `framesSince` from.
    fn gap(&self) -> Option<FramesResync> {
        let gap = self
            .views
            .lock()
            .records()
            .find(|(_, _, view)| !view.held.is_empty() && view.asked != Some(view.version))
            .map(|(session, at, view)| FramesResync { session: session.clone(), since: view.version, at })?;
        self.claim(gap)
    }

    /// Each session's record this client holds, as the resync that asks for its frames since the version held.
    fn held(&self) -> Vec<FramesResync> {
        let views = self.views.lock();
        let mut held: Vec<FramesResync> = views.records().map(|(session, at, view)| FramesResync { session: session.clone(), since: view.version, at }).collect();
        held.sort_by(|a, b| a.session.cmp(&b.session));
        held
    }

    /// Whether `delta`, which the server pushed, starts past the version held of its record.
    fn ahead(&self, delta: &FrameDelta) -> bool {
        let Some(session) = delta.session.as_deref() else { return false };
        let (version, epoch) = self.views.lock().record(session, LegResidence::Server).map_or((0, None), |view| (view.version, view.epoch));
        delta.from > version && (epoch.is_none() || delta.epoch.as_deref().copied() == epoch)
    }

    /// `resync` handed out once: `None` when one was already handed out for its record at that version.
    fn claim(&self, resync: FramesResync) -> Option<FramesResync> {
        let mut views = self.views.lock();
        let Some(view) = views.by_session.get_mut(&resync.session).and_then(|records| records.get_mut(resync.at).as_mut()) else { return Some(resync) };
        (view.asked != Some(resync.since)).then(|| {
            view.asked = Some(resync.since);
            resync
        })
    }
}

/// The records this client must fetch the frames of again: its version of `session` fell behind a delta.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct FramesResync {
    pub session: String,
    pub since: u64,
    /// The kernel that numbers those frames. A host that reads the resync as text posts to the server alone.
    #[serde(skip, default = "server_residence")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(skip))]
    pub at: LegResidence,
}

fn server_residence() -> LegResidence {
    LegResidence::Server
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
    /// The trait instances the fold moved, by trait: what its `state` ops moved.
    pub states: Vec<(String, String)>,
}

impl RuntimeKernel {
    /// The trait a frame is written through and its entity type: the frame's own trait, or any trait bound to the
    /// `[shared]` entity.
    pub(super) fn frame_home_of(program: &super::program_snapshot::ProgramSnapshot, frame: &str) -> Option<(String, String)> {
        let frame = state_instance_parts(frame).0;
        let defs = &program.trait_definitions;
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

    fn frame_home(&self, frame: &str) -> Option<(String, String)> {
        Self::frame_home_of(&self.program(), frame)
    }

    /// Whether `frame` is the frame of a trait a still pending lazy orbital holds (EXEC-LOAD-2): a server that ran that
    /// page writes it before this client loads the page's program, and it waits in the frames until then.
    fn frame_of_pending_lazy_trait(&self, frame: &str) -> bool {
        let trait_name = state_instance_parts(frame).0;
        !frame.starts_with("$shared::") && super::lazy::holds_listeners_of(&self.program(), trait_name)
    }

    /// Whether `delta` writes a frame a trait this program declares owns: a trait's own frame, a `[shared]` entity's
    /// frame, or a trait instance's state.
    pub(crate) fn delta_writes_declared_frame(&self, delta: &FrameDelta) -> bool {
        delta.ops.iter().any(|op| match op {
            FrameOp::Put { frame, .. } | FrameOp::Del { frame } => self.frame_home(frame).is_some() || self.frame_of_pending_lazy_trait(frame),
            FrameOp::Set { frames } => frames.iter().any(|(frame, _)| self.frame_home(frame).is_some() || self.frame_of_pending_lazy_trait(frame)),
            FrameOp::State { frame, .. } => self.host_mode_of(frame).is_some(),
            FrameOp::Clear => false,
        })
    }

    /// Whether the client keeps its own copy of every trait bound to `frame`: a host's report of it is ignored.
    fn frame_is_kept_here(&self, frame: &str, kept_here: &dyn Fn(&str) -> bool) -> bool {
        let frame = state_instance_parts(frame).0;
        let defs = self.program().trait_definitions.clone();
        match frame.strip_prefix("$shared::") {
            Some(entity) => defs
                .values()
                .filter(|def| def.linked_entity.as_deref() == Some(entity))
                .all(|def| kept_here(&def.name)),
            None => kept_here(frame),
        }
    }

    /// Whether `field` of the `[shared]` frame `frame` is the client's, from the program alone: a `[client]` trait
    /// bound to its entity sets it and no other bound trait does (a `set` whose target is not a literal field sets them
    /// all). A field both sides set is the host's (K5 S10 rules it).
    fn field_owned_here(&self, frame: &str, field: &str) -> bool {
        let Some(entity) = state_instance_parts(frame).0.strip_prefix("$shared::") else { return false };
        let defs = self.program().trait_definitions.clone();
        let (mut client, mut host) = (false, false);
        for def in defs.values().filter(|def| def.linked_entity.as_deref() == Some(entity)) {
            if !trait_sets_field(def, field) {
                continue;
            }
            if self.dispatch_mode_of(def) == DispatchMode::HybridClientOnly {
                client = true;
            } else {
                host = true;
            }
        }
        client && !host
    }

    /// A delta that writes a frame this program does not declare, a row its entity refuses, or the state of a trait it
    /// does not declare is refused whole, before anything folds.
    fn check_server_delta(&self, delta: &FrameDelta, kept_here: &dyn Fn(&str) -> bool) -> Result<(), KernelError> {
        let mut writes: Vec<(&String, &ValueMap)> = Vec::new();
        for op in &delta.ops {
            match op {
                FrameOp::Put { frame, fields } => writes.push((frame, fields)),
                FrameOp::Set { frames } => writes.extend(frames.iter().map(|(frame, fields)| (frame, fields))),
                FrameOp::State { frame, .. } => {
                    if self.host_mode_of(frame).is_none() {
                        let trait_name = state_instance_parts(frame).0;
                        return Err(KernelError::InvalidResponse(format!("it moves the state of trait `{trait_name}`, which this program does not declare")));
                    }
                }
                FrameOp::Del { .. } | FrameOp::Clear => {}
            }
        }
        for (frame, fields) in writes {
            if self.frame_is_kept_here(frame, kept_here) {
                continue;
            }
            let Some((_, entity_type)) = self.frame_home(frame) else {
                if self.frame_of_pending_lazy_trait(frame) {
                    continue;
                }
                return Err(KernelError::InvalidResponse(format!("it writes frame `{frame}`, which this program does not declare")));
            };
            let mut row = fields.clone();
            for field in self.fields_unset_by(&entity_type, fields) {
                row.shift_remove(field.as_str());
            }
            if !row.contains_key("id") {
                row.insert(orbital_core_base::static_key!("id"), Value::string(state_instance_parts(frame).1.to_string()));
            }
            if let Some(misfit) = self.rows_misfit(&entity_type, [&Value::object(row)]) {
                return Err(KernelError::InvalidResponse(misfit));
            }
        }
        Ok(())
    }

    /// The fields of `entity_type` a host's frame of `fields` leaves with no value: null in a field not declared nullable
    /// that is optional, which holds a value or nothing, or is one row, which its viewer may be refused.
    pub(super) fn fields_unset_by(&self, entity_type: &str, fields: &ValueMap) -> Vec<String> {
        if !fields.values().any(Value::is_null) {
            return Vec::new();
        }
        Self::fields_unset_in(&self.program(), entity_type, fields)
    }

    /// [`Self::fields_unset_by`] by the declaration `program` holds.
    pub(super) fn fields_unset_in(program: &super::program_snapshot::ProgramSnapshot, entity_type: &str, fields: &ValueMap) -> Vec<String> {
        let Some(definition) = program.entity_definitions.get(entity_type) else { return Vec::new() };
        definition
            .fields
            .iter()
            .filter(|f| f.nullable != Some(true))
            .filter_map(|f| Some((f.name.as_deref()?, f.required == Some(true))))
            .filter(|(name, required)| {
                fields.get(*name).is_some_and(Value::is_null) && (!required || super::row_gate::holds_one_row(program, entity_type, name))
            })
            .map(|(name, _)| name.to_string())
            .collect()
    }

    /// Run the one client fold over session `key`'s confirmed record of the kernel at `from`, and keep what it answers.
    fn fold_client(&self, key: Option<&str>, from: LegResidence, keep_view: bool, delta: Option<&FrameDelta>, owners: &Owners<'_>) -> Result<Folded, KernelError> {
        let held = self.inbound_views.views.lock().take(key, from);
        let keep_view = keep_view || held.is_some();
        let mut folded = client_fold::fold(held.unwrap_or_default(), delta, owners);
        if keep_view {
            let confirmed = std::mem::take(&mut folded.confirmed);
            self.inbound_views.views.lock().put(key, from, confirmed)?;
        }
        Ok(folded)
    }

    /// Whether this client owns the state of trait instance `instance`: only a server-run trait's is the host's (EXEC-DIST-4).
    fn state_owned_here(&self, instance: &str) -> bool {
        self.host_mode_of(instance) != Some(DispatchMode::PersistedAwaited)
    }

    /// The dispatch mode of the trait `instance` is of: a registered trait's own, else the one its pending lazy stub names.
    fn host_mode_of(&self, instance: &str) -> Option<DispatchMode> {
        let trait_name = state_instance_parts(instance).0;
        self.declared_mode_in(&self.program(), trait_name)
    }

    /// Show the states that waited for the lazy orbital holding `traits`, now that it is loaded; one its trait does not
    /// declare is refused.
    pub(super) fn show_waiting_states(&self, traits: &[String]) {
        let mut landed: Vec<(String, String)> = Vec::new();
        {
            let mut waiting = self.inbound_views.waiting_states.lock();
            for at in [LegResidence::Server, LegResidence::Browser] {
                waiting.get_mut(at).retain(|instance, state| {
                    let waits = !traits.iter().any(|t| t == state_instance_parts(instance).0);
                    if !waits {
                        landed.push((instance.clone(), state.clone()));
                    }
                    waits
                });
            }
        }
        if landed.is_empty() {
            return;
        }
        let program = self.program();
        landed.retain(|(instance, state)| {
            let declared = program.trait_definitions.get(state_instance_parts(instance).0).is_some_and(|def| def.state_machine.states.iter().any(|s| s.name == *state));
            if !declared {
                tracing::warn!(%instance, %state, "refused a state held for a lazy page: its trait does not declare it");
            }
            declared
        });
        self.program_turn().restate_client(&landed);
    }

    /// The frame key a client slot folds under: the slot's key, with its row when that is not the singleton.
    pub(super) fn client_frame_key(&self, slot: &(String, String)) -> String {
        if slot.1 == RUNTIME_SINGLETON {
            slot.0.clone()
        } else {
            format!("{}{}{}", slot.0, super::keyed_rows::ROW_FRAME_SEPARATOR, slot.1)
        }
    }

    /// The resync a held delta still waits on, if one does and none was handed out for it yet.
    pub fn frames_gap(&self) -> Option<FramesResync> {
        self.inbound_views.gap()
    }

    /// Whether the host sealed versions before `delta` that this client has not folded (EXEC-DIST-9).
    pub(crate) fn frames_ahead(&self, delta: &FrameDelta) -> bool {
        self.inbound_views.ahead(delta)
    }

    /// The frames version this client holds of `session`'s record (EXEC-DIST-7); `None` when it holds no record of it.
    pub fn held_frames(&self) -> Vec<FramesResync> {
        self.inbound_views.held()
    }

    /// A fold's own resync, handed out once (EXEC-DIST-7): `None` when this client already asks for it.
    pub fn claim_resync(&self, resync: FramesResync) -> Option<FramesResync> {
        self.inbound_views.claim(resync)
    }

}

impl crate::kernel::Turn<'_> {
    /// Fold the frame delta of the kernel at `from` (or an answer that carried none) into this kernel's frames through the
    /// one client fold (EXEC-DIST-7), then adopt the `state` ops, identity, theme and locale of every delta it applied in version order.
    /// A frame only `[client]` traits read, and a field only `[client]` traits set, keep the client's value (EXEC-DIST-4);
    /// every other frame is painted as the host sent it.
    pub fn apply_server_frames(&self, delta: Option<&FrameDelta>, from: LegResidence) -> Result<FramesApplied, KernelError> {
        let client_only = |t: &str| self.kernel().trait_dispatch_mode(t) == Some(DispatchMode::HybridClientOnly);
        if let Some(delta) = delta {
            self.kernel().check_server_delta(delta, &client_only)?;
        }
        let key = delta.and_then(|delta| delta.session.as_deref());
        let here = |frame: &str, field: &str| self.kernel().frame_is_kept_here(frame, &client_only) || self.kernel().field_owned_here(frame, field);
        let state_here = |instance: &str| self.kernel().state_owned_here(instance);
        let owners = Owners { here: &here, state_here: &state_here };
        let folded = self.kernel().fold_client(key, from, delta.is_some(), delta, &owners)?;
        let writes = self.paint_client(&folded.paint, &here);
        if folded.applied.iter().any(FrameDelta::is_snapshot) {
            self.kernel().inbound_views.waiting_states.lock().get_mut(from).clear();
        }
        let (waiting, shown): (Vec<_>, Vec<_>) = folded.states.into_iter().partition(|(instance, _)| self.kernel().trait_dispatch_mode(state_instance_parts(instance).0).is_none());
        if !waiting.is_empty() {
            self.kernel().inbound_views.waiting_states.lock().get_mut(from).extend(waiting);
        }
        let moved = self.restate_client(&shown);
        for applied in &folded.applied {
            if let Some(identity) = &applied.identity {
                self.mirror_identity(identity);
            }
            if let Some(theme) = &applied.theme {
                self.mirror_theme(theme);
            }
            if let Some(locale) = &applied.locale {
                self.mirror_locale(locale);
            }
        }
        Ok(FramesApplied {
            writes,
            resync: folded.resync.zip(key).map(|(since, session)| FramesResync { session: session.to_string(), since, at: from }),
            ids: HashMap::new(),
            host_left: Vec::new(),
            states: moved,
        })
    }

    /// Paint what a fold answers onto this kernel's frames; the writes a painter of them is owed.
    fn paint_client(&self, paint: &[(String, Paint)], here: &dyn Fn(&str, &str) -> bool) -> Vec<(String, FrameWrite)> {
        let mut writes = Vec::with_capacity(paint.len());
        // `here` reads held state, which the write of the frames' record excludes: it is decided before the write for
        // each field a removed frame holds, and a field that arrives meanwhile is kept.
        let owned: std::collections::HashMap<(String, String), bool> = self.with_session_frames(|frames| {
            paint
                .iter()
                .filter(|(_, painted)| matches!(painted, Paint::Remove))
                .flat_map(|(frame, _)| {
                    let slot = match frame.split_once(super::keyed_rows::ROW_FRAME_SEPARATOR) {
                        Some((key, row)) => (key.to_string(), row.to_string()),
                        None => (frame.clone(), RUNTIME_SINGLETON.to_string()),
                    };
                    let fields = frames.get(&slot).and_then(|held| held.to_value().as_object().cloned()).unwrap_or_default();
                    fields.into_iter().map(|(field, _)| (frame.clone(), field.to_string())).collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .into_iter()
        .map(|(frame, field)| {
            let owned = here(&frame, &field);
            ((frame, field), owned)
        })
        .collect();
        let unset: Vec<(&str, Vec<String>)> = paint
            .iter()
            .filter_map(|(frame, painted)| match painted {
                Paint::Merge(fields) if fields.values().any(Value::is_null) => {
                    let (_, entity) = self.kernel().frame_home(frame)?;
                    Some((frame.as_str(), self.kernel().fields_unset_by(&entity, fields)))
                }
                _ => None,
            })
            .filter(|(_, fields)| !fields.is_empty())
            .collect();
        self.with_session_frames_mut(|frames| {
        for (frame, painted) in paint {
            let slot = match frame.split_once(super::keyed_rows::ROW_FRAME_SEPARATOR) {
                Some((key, row)) => (key.to_string(), row.to_string()),
                None => (frame.clone(), RUNTIME_SINGLETON.to_string()),
            };
            match painted {
                Paint::Merge(fields) => {
                    let merged = frames
                        .get(&slot)
                        .cloned()
                        .unwrap_or_default()
                        .merged(&SharedEntity::from_value_ref(&Value::object(fields.clone())));
                    let gone = |field: &str| {
                        fields.get(field).is_some_and(Value::is_null)
                            && unset.iter().any(|(of, names)| *of == frame.as_str() && names.iter().any(|name| name == field))
                    };
                    if !fields.keys().any(|field| gone(field.as_str())) {
                        frames.insert(slot, merged);
                        writes.push((frame.clone(), FrameWrite::Fields(fields.clone())));
                        continue;
                    }
                    let mut kept = merged.to_value().as_object().cloned().unwrap_or_default();
                    kept.retain(|field, _| !gone(field.as_str()));
                    frames.insert(slot, SharedEntity::from_value_ref(&Value::object(kept.clone())));
                    writes.push((frame.clone(), FrameWrite::Replaced(kept)));
                }
                Paint::Remove => {
                    let kept: ValueMap = frames
                        .get(&slot)
                        .and_then(|held| held.to_value().as_object().cloned())
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|(field, _)| owned.get(&(frame.clone(), field.to_string())).copied().unwrap_or(true))
                        .collect();
                    if kept.is_empty() {
                        frames.remove(&slot);
                        writes.push((frame.clone(), FrameWrite::Removed));
                    } else {
                        frames.insert(slot, SharedEntity::from_value_ref(&Value::object(kept.clone())));
                        writes.push((frame.clone(), FrameWrite::Replaced(kept)));
                    }
                }
            }
        }
        });
        writes
    }

    /// Show each trait instance in the state a fold answers; the instances that moved, by trait.
    fn restate_client(&self, states: &[(String, String)]) -> Vec<(String, String)> {
        let mut moved = Vec::new();
        if states.is_empty() {
            return moved;
        }
        let now_ms = self.entry_ms();
        for (instance, state) in states {
            let (trait_name, row) = state_instance_parts(instance);
            let _ = self.create_instance_then(trait_name, row, now_ms, |held| {
                if held.current_state != *state {
                    held.transition_to(state, now_ms);
                    moved.push((trait_name.to_string(), state.clone()));
                }
            });
        }
        moved
    }

}

/// The trait and entity id a [`state_instance`] key names.
fn state_instance_parts(instance: &str) -> (&str, &str) {
    instance.split_once(super::keyed_rows::ROW_FRAME_SEPARATOR).unwrap_or((instance, RUNTIME_SINGLETON))
}

/// Whether a step of `def` may `set` `field` of its entity: a literal `@entity.<field>` target, or a target that is not
/// a literal field.
fn trait_sets_field(def: &TraitDefinition, field: &str) -> bool {
    fn sets(expr: &orbital_core_base::schema::sexpr::SExpression, field: &str) -> bool {
        use orbital_core_base::schema::sexpr::SExpression;
        match expr {
            SExpression::Array(items) => {
                if let [SExpression::String(op), target, ..] = items.as_slice() {
                    if op.as_str() == "set" {
                        let named = match target {
                            SExpression::String(target) => target
                                .strip_prefix("@entity.")
                                .map(|path| path.split('.').next() == Some(field))
                                .unwrap_or(target.as_str() == "@entity"),
                            _ => true,
                        };
                        if named {
                            return true;
                        }
                    }
                }
                items.iter().any(|item| sets(item, field))
            }
            SExpression::Object(fields) => fields.values().any(|value| sets(value, field)),
            _ => false,
        }
    }
    let transitions = def.state_machine.transitions.iter().flat_map(|t| t.effects.iter().flatten());
    let ticks = def.ticks.iter().flatten().flat_map(|tick| tick.effects.iter());
    transitions.chain(ticks).any(|effect| sets(effect, field))
}

#[cfg(test)]
mod fold_client_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::mpsc;
    use std::time::Duration;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(
            RuntimeEnvironment::Client,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            crate::config::KernelConfig { environment: RuntimeEnvironment::Client, ..crate::support::config() },
        )
    }

    fn delta(session: Option<&str>, frame: &str) -> FrameDelta {
        FrameDelta {
            session: session.map(str::to_string),
            ops: vec![FrameOp::Put { frame: frame.to_string(), fields: ValueMap::from_iter([("n".into(), Value::Number(1.0))]) }],
            ..FrameDelta::default()
        }
    }

    #[test]
    fn a_fold_owner_closure_can_read_the_views_table() {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let kernel = kernel();
            let reads = |_: &str, _: &str| kernel.inbound_views.view_count() == 0;
            let state = |_: &str| kernel.inbound_views.view_count() == 0;
            let owners = Owners { here: &reads, state_here: &state };
            let folded = kernel.fold_client(Some("s1"), LegResidence::Server, true, Some(&delta(Some("s1"), "f")), &owners);
            let _ = done.send(folded.is_ok());
        });
        assert_eq!(finished.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    #[test]
    fn control_the_folded_record_is_back_in_the_table_after_the_fold() {
        let kernel = kernel();
        let here = |_: &str, _: &str| false;
        let state = |_: &str| false;
        let owners = Owners { here: &here, state_here: &state };
        kernel.fold_client(Some("s1"), LegResidence::Server, true, Some(&delta(Some("s1"), "f")), &owners).unwrap();
        let table = kernel.inbound_views.views.lock();
        let record = table.record("s1", LegResidence::Server).expect("the record is back");
        assert_eq!(record.version, 0);
        assert_eq!(table.records().count(), 1);
    }

    /// A snapshot of `boot`'s record of `s1` that writes `frame`.
    fn snapshot(boot: u64, frame: &str) -> FrameDelta {
        let mut snapshot = FrameDelta { from: 0, to: 1, epoch: Some(Box::new(FrameEpoch { boot, life: 0 })), ..delta(Some("s1"), frame) };
        snapshot.ops.insert(0, FrameOp::Clear);
        snapshot
    }

    /// Two kernels run a session of the same name; a snapshot of one clears only what that one wrote.
    #[test]
    fn a_snapshot_of_the_stores_record_clears_nothing_of_the_servers() {
        let kernel = kernel();
        let (here, state) = (|_: &str, _: &str| false, |_: &str| false);
        let owners = Owners { here: &here, state_here: &state };
        let fold = |from, delta: FrameDelta| kernel.fold_client(Some("s1"), from, true, Some(&delta), &owners).unwrap();
        fold(LegResidence::Server, snapshot(1, "a"));
        let folded = fold(LegResidence::Browser, snapshot(2, "b"));
        assert_eq!(folded.paint.iter().map(|(frame, _)| frame.as_str()).collect::<Vec<_>>(), ["b"]);
        assert_eq!(kernel.held_frames().iter().map(|held| (held.at, held.since)).collect::<Vec<_>>(), [(LegResidence::Server, 1), (LegResidence::Browser, 1)]);
        let folded = fold(LegResidence::Server, snapshot(3, "b"));
        assert!(folded.paint.iter().any(|(frame, _)| frame == "a"), "control: its own snapshot does");
    }

    #[test]
    fn a_missing_session_is_absent_not_the_empty_string() {
        let kernel = kernel();
        let here = |_: &str, _: &str| false;
        let state = |_: &str| false;
        let owners = Owners { here: &here, state_here: &state };
        kernel.fold_client(None, LegResidence::Server, true, Some(&delta(None, "f")), &owners).unwrap();
        let table = kernel.inbound_views.views.lock();
        assert!(!table.by_session.contains_key(""));
        assert!(table.by_session.is_empty());
        assert!(table.sessionless.is_some());
    }
}
