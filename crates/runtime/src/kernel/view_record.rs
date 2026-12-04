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
use client_fold::{Confirmed, Folded, Layer, Message, Moved, Owners, Paint, Predicted};
pub use client_fold::FoldFlight;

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
    record: Option<ViewRecord>,
}

impl ProcessView {
    /// What this part holds: its record and its scratch mark.
    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        usize::from(self.record.is_some()) + usize::from(self.scratch)
    }
}

/// Every process's view, by process.
#[derive(Default)]
pub(super) struct ViewRecords {
    parts: Mutex<HashMap<SessionKey, ProcessView>>,
    unversioned: std::sync::atomic::AtomicBool,
    epochs: Epochs,
}

impl ViewRecords {
    pub(super) fn keep_none(&self) {
        self.unversioned
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) fn mark_scratch(&self, session: &str) {
        if let Some(key) = table_key(Some(session)) {
            self.parts.lock().entry(key).or_default().scratch = true;
        }
    }

    fn is_scratch(&self, key: &SessionKey) -> bool {
        self.parts.lock().get(key).is_some_and(|view| view.scratch)
    }

    /// Whether `session` is a scratch session whose guard has not dropped.
    pub(super) fn scratch_live(&self, session: &str) -> bool {
        table_key(Some(session)).is_some_and(|key| self.is_scratch(&key))
    }

    /// `process` ended: its view goes with it.
    pub(super) fn drop_process(&self, process: &SessionKey) {
        self.parts.lock().remove(process);
    }

    /// What `process` holds of its view.
    #[cfg(test)]
    pub(super) fn held_for(&self, process: &SessionKey) -> usize {
        self.parts.lock().get(process).map_or(0, ProcessView::held)
    }

    pub(super) fn retained(&self) -> usize {
        self.parts.lock().values().filter(|view| view.record.is_some()).count()
    }

    pub(super) fn frame_count(&self) -> usize {
        self.parts.lock().values().filter_map(|view| view.record.as_ref()).map(|record| record.frames.len()).sum()
    }

    pub(super) fn frame_bytes(&self) -> u64 {
        let mut held = orbital_core_base::held::HeldBytes::default();
        for record in self.parts.lock().values().filter_map(|view| view.record.as_ref()) {
            for (frame, entity) in &record.frames {
                held.raw(frame.capacity() as u64);
                held.entity(&entity.entity);
            }
        }
        held.bytes()
    }

    pub(super) fn scratch_count(&self) -> usize {
        self.parts.lock().values().filter(|view| view.scratch).count()
    }

    /// The deltas every record's log keeps, summed over sessions.
    pub(super) fn log_entries(&self) -> usize {
        self.parts.lock().values().filter_map(|view| view.record.as_ref()).map(|record| record.log.len()).sum()
    }

    /// The held bytes every record's log keeps, summed over sessions.
    pub(super) fn log_bytes(&self) -> u64 {
        self.parts.lock().values().filter_map(|view| view.record.as_ref()).map(|record| record.log.bytes()).sum()
    }
}

thread_local! {
    /// The frame slot a seal reads a written field's current value under, reused so a seal builds no key.
    static SEAL_SLOT: std::cell::RefCell<(String, String)> = const { std::cell::RefCell::new((String::new(), String::new())) };
}

/// Where a delta is cursored: the record of one session, or nowhere.
enum Cursor {
    Session(SessionKey),
    None,
}

impl RuntimeKernel {

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn seal_frames(&self, response: &mut EventResponse, writes: Vec<(String, FrameWrite)>) {
        self.turn_here().seal_frames(response, writes)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn diff_frames(&self, writes: Vec<(String, FrameWrite)>) -> Option<FrameDelta> {
        self.turn_here().diff_frames(writes)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn frames_since(&self, since: u64) -> Option<FrameDelta> {
        self.turn_here().frames_since(since)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn frames_since_at(&self, since: u64, epoch: Option<FrameEpoch>) -> Option<FrameDelta> {
        self.turn_here().frames_since_at(since, epoch)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn frames_since_for(&self, since: u64, protocol: u8) -> Option<FrameDelta> {
        self.turn_here().frames_since_for(since, protocol)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn declare_frames_protocol(&self, protocol: u8) {
        self.turn_here().declare_frames_protocol(protocol)
    }

    /// The boot id every record this kernel makes from now on counts its epochs under; a host declares one so its
    /// restarts are told apart by something other than its clock.
    pub fn set_frames_boot(&self, boot: u64) {
        *self.view_records.epochs.boot.lock() = Some(boot);
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn frame_writes(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        entity_id: Option<&str>,
        whole_frames: bool,
    ) -> Vec<(String, FrameWrite)> {
        self.turn_here().frame_writes(outcomes, entity_id, whole_frames)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn seal_outcomes(
        &self,
        response: &mut EventResponse,
        outcomes: &[(String, ProcessEventResult)],
        entity_id: Option<&str>,
        whole_frames: bool,
    ) {
        self.turn_here().seal_outcomes(response, outcomes, entity_id, whole_frames)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn response_for(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        seed_trait: &str,
        event: &str,
    ) -> EventResponse {
        self.turn_here().response_for(outcomes, seed_trait, event)
    }

    /// Sessions that keep a view record now.
    pub fn view_records_held(&self) -> usize {
        self.view_records.retained()
    }
}

impl crate::kernel::Turn<'_> {
    fn view_cursor(&self) -> Cursor {
        if self
            .view_records
            .unversioned
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Cursor::None;
        }
        let Some(key) = self.session_key() else {
            return Cursor::None;
        };
        if self.view_records.is_scratch(&key) {
            return Cursor::None;
        }
        Cursor::Session(key)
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
                // The server's own endpoint orbitals are not in the client's program (EXEC-ENDPOINT-5): their frames
                // never enter the client's record, so they neither advance its versions nor reach its snapshots.
                let writes: Vec<(String, FrameWrite)> = {
                    let endpoint = self.program().endpoint_traits.clone();
                    writes.into_iter().filter(|(frame, _)| !endpoint.contains(frame)).collect()
                };
                let mut parts = self.view_records.parts.lock();
                let record = parts
                    .entry(session.clone())
                    .or_default()
                    .record
                    .get_or_insert_with(|| ViewRecord::new(self.view_records.epochs.next(|| self.clock_now())));
                let mut ops = record.diff(writes);
                let sent = record.identity.clone().or_else(|| ops.is_empty().then(FrameIdentity::default));
                let changed = identity.filter(|current| sent.as_ref() != Some(current));
                // A session that never bound a theme sends none, so it never replaces a theme the client bound itself.
                let sent_theme = record.theme.clone().unwrap_or_default();
                let theme_changed = theme.filter(|current| sent_theme != *current);
                let sent_locale = record.locale.clone().unwrap_or_default();
                let locale_changed = locale.filter(|current| sent_locale != *current);
                if ops.is_empty() && changed.is_none() && theme_changed.is_none() && locale_changed.is_none() {
                    return None;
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

    fn with_record<R>(&self, f: impl FnOnce(&str, &mut ViewRecord) -> R) -> Option<R> {
        let Cursor::Session(session) = self.view_cursor() else {
            return None;
        };
        let mut parts = self.view_records.parts.lock();
        let record = parts
            .entry(session.clone())
            .or_default()
            .record
            .get_or_insert_with(|| ViewRecord::new(self.view_records.epochs.next(|| self.clock_now())));
        Some(f(session.wire(), record))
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
        let registered = self.program();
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
            let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
            self.with_frames(|frames| {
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
            });
            let mut writes: Vec<(String, FrameWrite)> = whole
                .into_iter()
                .map(|(key, fields)| (key, FrameWrite::Fields(fields)))
                .collect();
            let boot = &registered.boot_traits;
            self.push_state_writes(outcomes, &|t: &str| boot.contains(t), &mut writes);
            return writes;
        }
        let mut written: IndexMap<String, ValueMap> = IndexMap::default();
        let mut gone: Vec<String> = Vec::new();
        let boot = &registered.boot_traits;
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
                let look = |slot: &mut (String, String), own: bool, field: &str, wrote: &Value| -> Value {
                    super::frames::frame_slot_into(slot, trait_name, &outcome.linked_entity, &outcome.entity_id, shared_slot && !own);
                    self.with_frames(|frames| frames.get(&*slot).and_then(|frame| frame.get(field)).unwrap_or(wrote).clone())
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
        let Some(session) = self.session_key() else {
            return;
        };
        let logs = self.view_records.parts.lock().get(&session).and_then(|view| view.record.as_ref()).is_some_and(ViewRecord::logs);
        if !logs {
            return;
        }
        let defs = self.program().trait_definitions.clone();
        for (trait_name, outcome) in outcomes {
            let server_run = defs.get(trait_name).is_some_and(|def| self.dispatch_mode_of(def) == DispatchMode::PersistedAwaited);
            if outcome.executed && server_run && !boot(trait_name) {
                writes.push((self.own_row_frame_key(trait_name, &outcome.entity_id), FrameWrite::State(outcome.new_state.clone())));
            }
        }
    }

    /// Whether keyed `row` of `trait_name` no longer exists: no instance in this session's record or the keyed row's own.
    pub(super) fn keyed_row_gone(&self, trait_name: &str, row: &str) -> bool {
        if !self.is_keyed_row(trait_name, row) {
            return false;
        }
        let in_session = self.session_key().is_some_and(|session| self.records.holds_state(KeyRef::of(&session), trait_name, row));
        let in_row = self.records.holds_state(KeyRef::Row(&self.row_owner(trait_name), row), trait_name, row);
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

/// What a client acknowledged of the server sessions' records, and its own predictions (EXEC-DIST-7a): the confirmed
/// layer per session, the frames an open prediction covers, one layer per open flight, and the writes of the dispatch
/// running now, which join its flight's layer once it has one.
#[derive(Default)]
pub(super) struct InboundViews {
    views: Mutex<HashMap<String, Confirmed>>,
    predictions: Mutex<Predictions>,
    /// Whether a local frame write is a prediction or touches a covered frame: never on a server kernel.
    tracking: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Predictions {
    covered: std::collections::BTreeMap<String, Option<ValueMap>>,
    states: std::collections::BTreeMap<String, String>,
    layers: Vec<Layer>,
    pending: Option<Predicted>,
    moved: Moved,
    /// The open layers of optimistic dispatches: the ones a flight ending unanswered rolls back.
    rolls_back: std::collections::BTreeSet<u64>,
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

    /// A gap a held delta waits behind and no resync was handed out for yet: the version to ask `framesSince` from.
    fn gap(&self) -> Option<FramesResync> {
        let mut views = self.views.lock();
        let (session, view) = views.iter_mut().find(|(_, view)| !view.held.is_empty() && view.asked != Some(view.version))?;
        view.asked = Some(view.version);
        Some(FramesResync { session: session.clone(), since: view.version })
    }

    /// `resync` handed out once: `None` when one was already handed out for its session at that version.
    fn claim(&self, resync: FramesResync) -> Option<FramesResync> {
        let mut views = self.views.lock();
        let Some(view) = views.get_mut(&resync.session) else { return Some(resync) };
        (view.asked != Some(resync.since)).then(|| {
            view.asked = Some(resync.since);
            resync
        })
    }

    pub(super) fn tracking(&self) -> bool {
        self.tracking.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn track(&self, predictions: &Predictions) {
        let on = predictions.pending.is_some() || !predictions.covered.is_empty() || !predictions.states.is_empty();
        self.tracking.store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// A local write to `frame`: part of the dispatch running now, or acknowledged at once.
    pub(super) fn note_write(&self, frame: String, before: Option<ValueMap>, written: ValueMap) {
        let mut predictions = self.predictions.lock();
        match &mut predictions.pending {
            Some(pending) => pending.entry(frame).or_insert_with(|| (before, ValueMap::default())).1.extend(written),
            None => {
                let Predictions { covered, layers, .. } = &mut *predictions;
                client_fold::acknowledge(covered, layers, &frame, &written);
            }
        }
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

/// What a dropped prediction repainted: the frames it wrote back and the state each trait it moved went back to.
#[derive(Debug, Default)]
pub struct RolledBack {
    pub frames: Option<FrameDelta>,
    pub states: Vec<(String, String)>,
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
    /// The trait instances the fold moved, by trait: what its `state` ops moved or a dropped layer restored.
    pub states: Vec<(String, String)>,
}

impl RuntimeKernel {
    /// The trait a frame is written through and its entity type: the frame's own trait, or any trait bound to the
    /// `[shared]` entity.
    fn frame_home(&self, frame: &str) -> Option<(String, String)> {
        let defs = self.program().trait_definitions.clone();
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

    /// Whether `delta` writes a frame a trait this program declares owns: a trait's own frame, a `[shared]` entity's
    /// frame, or a trait instance's state.
    pub(crate) fn delta_writes_declared_frame(&self, delta: &FrameDelta) -> bool {
        delta.ops.iter().any(|op| match op {
            FrameOp::Put { frame, .. } | FrameOp::Del { frame } => self.frame_home(frame).is_some(),
            FrameOp::Set { frames } => frames.iter().any(|(frame, _)| self.frame_home(frame).is_some()),
            FrameOp::State { frame, .. } => {
                let trait_name = frame.split_once(super::keyed_rows::ROW_FRAME_SEPARATOR).map_or(frame.as_str(), |(t, _)| t);
                self.trait_dispatch_mode(trait_name).is_some()
            }
            FrameOp::Clear => false,
        })
    }

    /// Whether the client keeps its own copy of every trait bound to `frame`: a host's report of it is ignored.
    fn frame_is_kept_here(&self, frame: &str, kept_here: &dyn Fn(&str) -> bool) -> bool {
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
        let Some(entity) = frame.strip_prefix("$shared::") else { return false };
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

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn apply_server_frames(
        &self,
        delta: Option<&FrameDelta>,
        kept_here: &dyn Fn(&str) -> bool,
        flight: FoldFlight,
    ) -> Result<FramesApplied, KernelError> {
        self.turn_here().apply_server_frames(delta, kept_here, flight)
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
                    let trait_name = frame.split_once(super::keyed_rows::ROW_FRAME_SEPARATOR).map_or(frame.as_str(), |(t, _)| t);
                    if self.trait_dispatch_mode(trait_name).is_none() {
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
                return Err(KernelError::InvalidResponse(format!("it writes frame `{frame}`, which this program does not declare")));
            };
            let row = Value::object(fields.clone());
            let keyed = match &row {
                Value::Object(map) if !map.contains_key("id") => {
                    let mut map = map.clone();
                    map.insert(orbital_core_base::static_key!("id"), Value::string(RUNTIME_SINGLETON.to_string()));
                    Value::Object(map)
                }
                _ => row.clone(),
            };
            if let Some(misfit) = self.rows_misfit(&entity_type, [&keyed]) {
                return Err(KernelError::InvalidResponse(misfit));
            }
        }
        Ok(())
    }

    /// Run the one client fold over session `key`'s confirmed layer and the open layers, and keep what it answers.
    fn fold_client(&self, key: &str, keep_view: bool, message: Message<'_>, flight: FoldFlight, owners: &Owners<'_>) -> Folded {
        let mut views = self.inbound_views.views.lock();
        let mut predictions = self.inbound_views.predictions.lock();
        let held = views.remove(key);
        let keep_view = keep_view || held.is_some();
        let mut confirmed = held.unwrap_or_default();
        confirmed.covered = std::mem::take(&mut predictions.covered);
        confirmed.states = std::mem::take(&mut predictions.states);
        let layers = std::mem::take(&mut predictions.layers);
        let mut folded = client_fold::fold(confirmed, layers, message, flight, owners);
        predictions.covered = std::mem::take(&mut folded.confirmed.covered);
        predictions.states = std::mem::take(&mut folded.confirmed.states);
        predictions.layers = std::mem::take(&mut folded.layers);
        let Predictions { layers, rolls_back, .. } = &mut *predictions;
        rolls_back.retain(|flight| layers.iter().any(|layer| layer.flight == *flight));
        self.inbound_views.track(&predictions);
        if keep_view {
            views.insert(key.to_string(), folded.confirmed.clone());
        }
        folded
    }

    /// Whether this client owns the state of trait instance `instance`: only a server-run trait's is the host's (EXEC-DIST-4).
    fn state_owned_here(&self, instance: &str) -> bool {
        self.trait_dispatch_mode(state_instance_parts(instance).0) != Some(DispatchMode::PersistedAwaited)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn note_moves(&self, outcomes: &[(String, ProcessEventResult)]) {
        self.turn_here().note_moves(outcomes)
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

    /// A fold's own resync, handed out once (EXEC-DIST-7): `None` when this client already asks for it.
    pub fn claim_resync(&self, resync: FramesResync) -> Option<FramesResync> {
        self.inbound_views.claim(resync)
    }

    /// The writes of the dispatch about to run are its predictions (EXEC-DIST-7a): held until [`Self::end_prediction`].
    pub fn begin_prediction(&self) {
        let mut predictions = self.inbound_views.predictions.lock();
        predictions.pending = Some(Predicted::new());
        predictions.moved.clear();
        self.inbound_views.track(&predictions);
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn end_prediction(&self, flight: Option<u64>, rolls_back: bool) {
        self.turn_here().end_prediction(flight, rolls_back)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn drop_prediction(&self, flight: u64) -> RolledBack {
        self.turn_here().drop_prediction(flight)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn confirmed_trait(&self, trait_name: &str, entity_id: Option<&str>) -> TraitSnapshot {
        self.turn_here().confirmed_trait(trait_name, entity_id)
    }
}

impl crate::kernel::Turn<'_> {
    /// Fold a server's frame delta (or an answer that carried none) into this kernel's frames through the one client fold
    /// (EXEC-DIST-7, EXEC-DIST-7a), closing the layer of the flight it answers, then adopt the `state` ops, identity,
    /// theme and locale of every delta it applied in version order. A frame only traits the client keeps its own copy of read, and
    /// a field only `[client]` traits set, keep the client's value (EXEC-DIST-4).
    pub fn apply_server_frames(
        &self,
        delta: Option<&FrameDelta>,
        kept_here: &dyn Fn(&str) -> bool,
        flight: FoldFlight,
    ) -> Result<FramesApplied, KernelError> {
        if let Some(delta) = delta {
            self.check_server_delta(delta, kept_here)?;
        }
        let key = delta.and_then(|delta| delta.session.clone()).unwrap_or_default();
        let here = |frame: &str, field: &str| self.frame_is_kept_here(frame, kept_here) || self.field_owned_here(frame, field);
        let state_here = |instance: &str| self.state_owned_here(instance);
        let owners = Owners { here: &here, state_here: &state_here };
        let folded = self.fold_client(&key, delta.is_some(), Message::Delta(delta), flight, &owners);
        let writes = self.paint_client(&folded.paint, &here);
        let moved = self.restate_client(&folded.states);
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
            resync: folded.resync.map(|since| FramesResync { session: key, since }),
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
        let owned: std::collections::HashMap<(String, String), bool> = self.with_frames(|frames| {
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
        self.with_frames_mut(|frames| {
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
                    frames.insert(slot, merged);
                    writes.push((frame.clone(), FrameWrite::Fields(fields.clone())));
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
                Paint::Replace(Some(fields)) => {
                    frames.insert(slot, SharedEntity::from_value_ref(&Value::object(fields.clone())));
                    writes.push((frame.clone(), FrameWrite::Replaced(fields.clone())));
                }
                Paint::Replace(None) => {
                    frames.remove(&slot);
                    writes.push((frame.clone(), FrameWrite::Removed));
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

    /// The trait instances `outcomes` moved: part of the dispatch running now, or acknowledged at once (EXEC-DIST-7a).
    pub fn note_moves(&self, outcomes: &[(String, ProcessEventResult)]) {
        if !self.inbound_views.tracking() {
            return;
        }
        let mut moves = Moved::new();
        for (trait_name, result) in outcomes.iter().filter(|(_, result)| result.executed) {
            match moves.entry(state_instance(trait_name, &result.state_entity_id)) {
                std::collections::btree_map::Entry::Occupied(mut held) => held.get_mut().1.clone_from(&result.new_state),
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((result.previous_state.clone(), result.new_state.clone()));
                }
            }
        }
        self.note_moved(moves);
    }

    pub(super) fn note_moved(&self, moves: Moved) {
        let acknowledged = {
            let mut predictions = self.inbound_views.predictions.lock();
            if predictions.pending.is_some() {
                for (instance, (before, after)) in moves {
                    match predictions.moved.entry(instance) {
                        std::collections::btree_map::Entry::Occupied(mut held) => held.get_mut().1 = after,
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert((before, after));
                        }
                    }
                }
                return;
            }
            if predictions.states.is_empty() {
                return;
            }
            moves.into_iter().filter(|(_, (before, after))| before != after).collect::<Moved>()
        };
        if !acknowledged.is_empty() {
            self.fold_predictions(Message::Moved(&acknowledged), FoldFlight::None);
        }
    }

    /// The dispatch begun with [`Self::begin_prediction`] ran: its writes and the states it moved (noted with
    /// [`Self::note_moves`]) join `flight`'s layer, or with no flight (it owed the host nothing) are acknowledged at once.
    /// `rolls_back`: the dispatch is optimistic, so its flight ending unanswered drops its predictions (EXEC-DIST-3).
    pub fn end_prediction(&self, flight: Option<u64>, rolls_back: bool) {
        let (pending, moved) = {
            let mut predictions = self.inbound_views.predictions.lock();
            let pending = predictions.pending.take();
            let moved = std::mem::take(&mut predictions.moved);
            self.inbound_views.track(&predictions);
            (pending, moved)
        };
        let Some(pending) = pending else { return };
        let folds = flight.map_or(FoldFlight::None, FoldFlight::One);
        self.fold_predictions(Message::Predicted(&pending), folds);
        let moved: Moved = moved.into_iter().filter(|(_, (before, after))| before != after).collect();
        if !moved.is_empty() {
            self.fold_predictions(Message::Moved(&moved), folds);
        }
        if let (Some(flight), true) = (flight, rolls_back) {
            let mut predictions = self.inbound_views.predictions.lock();
            if predictions.layers.iter().any(|layer| layer.flight == flight) {
                predictions.rolls_back.insert(flight);
            }
        }
    }

    /// `flight` ended unanswered (its leg failed, was refused, or the host gave up on it, or a host never needed its
    /// leg). An optimistic dispatch's predictions drop, the frames it wrote and the states it moved: the rollback
    /// (EXEC-DIST-3). Any other dispatch is never rolled back and no answer will come for it, so everything it ran is
    /// acknowledged. A flight whose answer folded has no layer left.
    pub fn drop_prediction(&self, flight: u64) -> RolledBack {
        if self.inbound_views.predictions.lock().rolls_back.remove(&flight) {
            let (writes, states) = self.fold_predictions(Message::Refused, FoldFlight::One(flight));
            let states = states.iter().map(|(instance, state)| (state_instance_parts(instance).0.to_string(), state.clone())).collect();
            return RolledBack { frames: self.diff_frames(writes), states };
        }
        let here = |_: &str, _: &str| true;
        let state_here = |_: &str| true;
        let owners = Owners { here: &here, state_here: &state_here };
        let folded = self.fold_client("", false, Message::Delta(None), FoldFlight::One(flight), &owners);
        self.paint_client(&folded.paint, &here);
        self.restate_client(&folded.states);
        RolledBack::default()
    }

    fn fold_predictions(&self, message: Message<'_>, flight: FoldFlight) -> (Vec<(String, FrameWrite)>, Vec<(String, String)>) {
        let here = |frame: &str, field: &str| self.field_owned_here(frame, field);
        let state_here = |instance: &str| self.state_owned_here(instance);
        let owners = Owners { here: &here, state_here: &state_here };
        let folded = self.fold_client("", false, message, flight, &owners);
        let writes = self.paint_client(&folded.paint, &here);
        self.restate_client(&folded.states);
        (writes, folded.states)
    }

    /// A trait instance as this client acknowledged it: its state and its frames with no open prediction on them (what
    /// a remount carries, EXEC-DIST-9).
    pub fn confirmed_trait(&self, trait_name: &str, entity_id: Option<&str>) -> TraitSnapshot {
        let shown = self.snapshot_trait(trait_name, entity_id);
        let predictions = self.inbound_views.predictions.lock();
        if predictions.covered.is_empty() && predictions.states.is_empty() {
            return shown;
        }
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let state = predictions.states.get(&state_instance(trait_name, eid)).cloned().unwrap_or(shown.state);
        let entity_type = self
            .program()
            .trait_definitions
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string());
        let mut slots = vec![self.frame_slot(trait_name, &entity_type, eid)];
        if self.shared_intrinsic_fields(&entity_type).is_some() {
            slots.push(self.own_frame_slot(trait_name, eid));
        }
        let mut entity: Option<SharedEntity> = None;
        for slot in &slots {
            let part = match predictions.covered.get(&self.client_frame_key(slot)) {
                Some(acknowledged) => acknowledged.as_ref().map(|fields| SharedEntity::from_value_ref(&Value::object(fields.clone()))),
                None => self.with_frames(|frames| frames.get(slot).cloned()),
            };
            entity = match (entity, part) {
                (Some(held), Some(part)) => Some(held.merged(&part)),
                (held, part) => held.or(part),
            };
        }
        TraitSnapshot { state, entity: entity.map_or(Value::Null, |entity| entity.to_value()) }
    }
}

/// The key a client keeps a trait instance's state under: `Trait`, or `Trait#row` for an instance of another entity id.
pub(super) fn state_instance(trait_name: &str, entity_id: &str) -> String {
    if entity_id == RUNTIME_SINGLETON {
        trait_name.to_string()
    } else {
        format!("{trait_name}{}{entity_id}", super::keyed_rows::ROW_FRAME_SEPARATOR)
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
