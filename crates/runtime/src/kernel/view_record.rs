//! The client view record (K5, EXEC-DIST-7): per session, the frames the kernel last sent and a version. A response
//! carries the diff of what its dispatch wrote against the record, then the record advances; `frames_since` answers
//! a client that fell behind with a snapshot. The record is the one reconciliation owner: a client applies ops only at
//! the version they start from and never merges rows by its own rules.

use super::*;
use crate::effects::frame_delta::{FrameDelta, FrameIdentity, FrameLocale, FrameOp, FrameTheme};
use orbital_core_base::collections::IndexMap;
use orbital_core_base::sync::Mutex;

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
}

#[derive(Default)]
struct ViewRecord {
    version: u64,
    frames: IndexMap<String, SharedEntity>,
    /// The identity the last delta carried; `None` until one did.
    identity: Option<FrameIdentity>,
    /// The theme the last delta carried; `None` until one did.
    theme: Option<FrameTheme>,
    /// The locale the last delta carried; `None` until one did.
    locale: Option<FrameLocale>,
}

impl ViewRecord {
    fn diff(&mut self, writes: Vec<(String, FrameWrite)>) -> Vec<FrameOp> {
        let mut ops = Vec::new();
        for (frame, write) in writes {
            match write {
                FrameWrite::Removed => {
                    if self.frames.shift_remove(&frame).is_some() {
                        ops.push(FrameOp::Del { frame });
                    }
                }
                FrameWrite::Replaced(fields) => {
                    let whole = SharedEntity::from_value_ref(&Value::object(fields.clone()));
                    let same = self
                        .frames
                        .get(&frame)
                        .is_some_and(|held| held.to_value() == whole.to_value());
                    if !same {
                        if self.frames.insert(frame.clone(), whole).is_some() {
                            ops.push(FrameOp::Del {
                                frame: frame.clone(),
                            });
                        }
                        ops.push(FrameOp::Put { frame, fields });
                    }
                }
                FrameWrite::Fields(fields) => match self.frames.get_mut(&frame) {
                    None => {
                        self.frames.insert(
                            frame.clone(),
                            SharedEntity::from_value_ref(&Value::object(fields.clone())),
                        );
                        ops.push(FrameOp::Put { frame, fields });
                    }
                    Some(held) => {
                        let mut changed = ValueMap::default();
                        for (field, value) in fields {
                            if held.get(&field) != Some(&value) {
                                held.set_field(field.clone(), value.clone());
                                changed.insert(field, value);
                            }
                        }
                        FrameOp::push_set(&mut ops, frame, changed);
                    }
                },
            }
        }
        ops
    }

    fn snapshot(&self, session: &str) -> FrameDelta {
        let mut ops = vec![FrameOp::Clear];
        for (frame, held) in &self.frames {
            let fields = held.to_value().as_object().cloned().unwrap_or_default();
            ops.push(FrameOp::Put {
                frame: frame.clone(),
                fields,
            });
        }
        FrameDelta {
            session: Some(session.to_string()),
            from: 0,
            to: self.version,
            ops,
            identity: self.identity.clone(),
            theme: self.theme.clone(),
            locale: self.locale.clone(),
        }
    }
}

/// Every session's record. A request served by a session that keeps none (a scratch session, a fork) gets an
/// unversioned delta: ops with no cursor, applied wherever they land.
#[derive(Default)]
pub(super) struct ViewRecords {
    records: Mutex<HashMap<String, ViewRecord>>,
    scratch: Mutex<HashSet<String>>,
    unversioned: std::sync::atomic::AtomicBool,
}

impl ViewRecords {
    pub(super) fn keep_none(&self) {
        self.unversioned
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) fn mark_scratch(&self, session: &str) {
        self.scratch.lock().insert(session.to_string());
    }

    /// `session` ended: its record goes with it.
    pub(super) fn drop_session(&self, session: &str) {
        self.records.lock().remove(session);
        self.scratch.lock().remove(session);
    }

    pub(super) fn retained(&self) -> usize {
        self.records.lock().len()
    }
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
                    }
                }
                let identity = identity.filter(|identity| identity.user.is_some());
                let theme = theme.filter(|theme| theme.key.is_some());
                let locale = locale.filter(|locale| locale.code.is_some());
                (!ops.is_empty() || identity.is_some() || theme.is_some() || locale.is_some()).then_some(FrameDelta {
                    session: None,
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
                    let endpoint = self.registry.endpoint_traits.read();
                    writes.into_iter().filter(|(frame, _)| !endpoint.contains(frame)).collect()
                };
                let mut records = self.view_records.records.lock();
                let record = records.entry(session.clone()).or_default();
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
                if record.version == 0 {
                    ops.insert(0, FrameOp::Clear);
                }
                let from = record.version;
                record.version += 1;
                Some(FrameDelta {
                    session: Some(session),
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
    /// (`from` 0, `clear` and every frame). `None` when this session keeps no record.
    pub fn frames_since(&self, since: u64) -> Option<FrameDelta> {
        let Cursor::Session(session) = self.view_cursor() else {
            return None;
        };
        let mut records = self.view_records.records.lock();
        let record = records.entry(session.clone()).or_default();
        if since == record.version {
            return Some(FrameDelta {
                session: Some(session),
                from: since,
                to: since,
                ops: Vec::new(),
                identity: None,
                theme: None,
                locale: None,
            });
        }
        Some(record.snapshot(&session))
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
            return whole
                .into_iter()
                .map(|(key, fields)| (key, FrameWrite::Fields(fields)))
                .collect();
        }
        let mut written: IndexMap<String, ValueMap> = IndexMap::default();
        let boot = self.registry.boot_traits.read();
        for (trait_name, outcome) in outcomes {
            // A boot trait's row lives in the program session (EXEC-FIELD-3), never in the viewer's record.
            if !outcome.executed || boot.contains(trait_name) {
                continue;
            }
            let intrinsic = self.trait_shared_intrinsic(trait_name);
            let shared_key = self.row_frame_key(trait_name, &outcome.entity_id);
            let fields = written.entry(shared_key.clone()).or_default();
            match &intrinsic {
                None => fields.extend(outcome.written_values().map(|(k, v)| (k.clone(), v.clone()))),
                Some(names) => {
                    let own_key = self.own_row_frame_key(trait_name, &outcome.entity_id);
                    for (k, v) in outcome.written_values() {
                        let key = if names.iter().any(|n| n == k.as_str()) { own_key.clone() } else { shared_key.clone() };
                        written.entry(key).or_default().insert(k.clone(), v.clone());
                    }
                }
            }
            let id = outcome.entity_data.get("id").filter(|id| !id.is_null());
            let own_key = intrinsic.as_ref().map(|_| self.own_row_frame_key(trait_name, &outcome.entity_id));
            for key in std::iter::once(&shared_key).chain(own_key.as_ref()) {
                if let (Some(fields), Some(id)) = (written.get_mut(key), id) {
                    fields.insert(orbital_core_base::static_key!("id"), id.clone());
                }
            }
        }
        let mut writes: Vec<(String, FrameWrite)> = written
            .into_iter()
            .map(|(key, fields)| (key, FrameWrite::Fields(fields)))
            .collect();
        writes.extend(self.take_removed_rows().into_iter().map(|frame| (frame, FrameWrite::Removed)));
        writes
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
    /// Frames a server wrote for traits of a lazy page this kernel has not loaded yet (EXEC-LOAD-2), by frame, with the
    /// row id each names: written when that page's program registers.
    held_lazy: Mutex<HashMap<String, (FrameWrite, String)>>,
}

#[derive(Default, Clone)]
struct InboundView {
    version: u64,
    ids: HashMap<String, String>,
    known: std::collections::BTreeSet<String>,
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

    /// Whether `frame` is a trait a lazy page of a registered program declares, whose program is not loaded here yet.
    fn frame_of_unloaded_lazy_page(&self, frame: &str) -> bool {
        !frame.starts_with("$shared::")
            && self.registry.schemas.read().values().any(|schema| {
                schema.lazy_pages.iter().flatten().any(|page| page.traits.iter().any(|t| t.name == frame))
            })
    }

    /// Writes the frames held for lazy pages whose traits this kernel now holds: called once a program registers.
    pub(super) fn apply_held_lazy_frames(&self) {
        let ready: Vec<(String, (FrameWrite, String))> = {
            let mut held = self.inbound_views.held_lazy.lock();
            if held.is_empty() {
                return;
            }
            let names: Vec<String> = held.keys().filter(|frame| self.frame_home(frame).is_some()).cloned().collect();
            names.into_iter().filter_map(|name| held.remove(&name).map(|write| (name, write))).collect()
        };
        for (frame, (write, id)) in ready {
            let Some((trait_name, entity_type)) = self.frame_home(&frame) else { continue };
            match write {
                FrameWrite::Fields(fields) => {
                    let mut row = fields.clone();
                    row.entry(orbital_core_base::static_key!("id")).or_insert_with(|| Value::string(id.clone()));
                    if let Some(misfit) = self.rows_misfit(&entity_type, [&Value::object(row)]) {
                        tracing::warn!(frame = %frame, misfit = %misfit, "a held lazy-page frame does not fit its entity; not written");
                        continue;
                    }
                    self.write_trait_frame(&trait_name, &entity_type, &id, &SharedEntity::from_value_ref(&Value::object(fields)));
                }
                FrameWrite::Removed => self.remove_trait_frame(&trait_name, &entity_type, &id),
                FrameWrite::Replaced(_) => {}
            }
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

    /// Fold a server's frame delta into this kernel's frames, at the version it starts from: a delta already applied
    /// (`to` at or behind the version held) changes nothing, a gap applies nothing and asks for a resync, a snapshot
    /// replaces. `base` is the rows the leg carried, by frame: a field equal to the client's own is the host echoing
    /// it, not a write. A frame only traits the client keeps its own copy of read keeps the client's value (EXEC-DIST-4).
    pub fn apply_server_frames(
        &self,
        delta: &FrameDelta,
        kept_here: &dyn Fn(&str) -> bool,
        base: Option<&HashMap<String, ValueMap>>,
    ) -> Result<FramesApplied, KernelError> {
        let key = delta.session.clone().unwrap_or_default();
        let mut views = self.inbound_views.views.lock();
        let held = views.get(&key).cloned().unwrap_or_default();
        if let Some(session) = &delta.session {
            if !delta.is_snapshot() {
                if delta.to <= held.version && !(delta.from == held.version && delta.ops.is_empty())
                {
                    return Ok(FramesApplied::default());
                }
                if delta.from != held.version {
                    return Ok(FramesApplied {
                        resync: Some(FramesResync {
                            session: session.clone(),
                            since: held.version,
                        }),
                        ..Default::default()
                    });
                }
            }
        }
        let mut ids = held.ids.clone();
        let mut known = held.known.clone();
        let mut writes: Vec<(String, FrameWrite)> = Vec::new();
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
            }
        }
        let mut applied = Vec::new();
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
                    applied.push((frame, FrameWrite::Fields(fields)));
                }
                other => applied.push((frame, other)),
            }
        }
        let (applied, waiting): (Vec<(String, FrameWrite)>, Vec<(String, FrameWrite)>) = applied
            .into_iter()
            .partition(|(frame, _)| self.frame_home(frame).is_some() || !self.frame_of_unloaded_lazy_page(frame));
        if !waiting.is_empty() {
            let mut held_lazy = self.inbound_views.held_lazy.lock();
            for (frame, write) in waiting {
                let id = ids.get(&frame).cloned().unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
                match (held_lazy.get_mut(&frame), write) {
                    (Some((FrameWrite::Fields(prior), _)), FrameWrite::Fields(fields)) => prior.extend(fields),
                    (_, write) => {
                        held_lazy.insert(frame, (write, id));
                    }
                }
            }
        }
        for (frame, write) in &applied {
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
        for (frame, write) in &applied {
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
                FrameWrite::Replaced(_) => {}
            }
        }
        if let Some(identity) = &delta.identity {
            self.mirror_identity(identity);
        }
        if let Some(theme) = &delta.theme {
            self.mirror_theme(theme);
        }
        if let Some(locale) = &delta.locale {
            self.mirror_locale(locale);
        }
        let version = if delta.session.is_some() {
            delta.to
        } else {
            held.version
        };
        views.insert(
            key,
            InboundView {
                version,
                ids: ids.clone(),
                known,
            },
        );
        Ok(FramesApplied {
            writes: applied,
            resync: None,
            ids,
            host_left: Vec::new(),
        })
    }
}
