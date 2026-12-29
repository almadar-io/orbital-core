//! The identity of a process of the program (EXEC-CONC-15): the owner of one mailbox in the owner pool's one table.
//! Where a scheduler places it is not its identity.

use super::process_drive::AskId;
use hashbrown::Equivalent;
use orbital_core_base::session_key::SessionKey;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// A process of the program. A keyed row of a `[shared]` entity is one process for every trait bound to the entity, so
/// its `Row` parts are the entity, then the row; any other keyed row's are its trait, then the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProcessId {
    /// The program's own state: its boot singletons, its tick passes' ticks, its host dispatches.
    Program,
    /// One viewer's session.
    Session(Arc<str>),
    /// One trait of one viewer's session, by `(session, trait)`; the traits bound to one `[shared]` entity are one process,
    /// named by the entity (EXEC-CONC-15).
    Part(Arc<str>, Arc<str>),
    /// One instance `(trait, row)` of a keyed trait.
    Row(Arc<str>, Arc<str>),
    /// One store ask: the driver instances held under its key, run on the row kernel the key chose (EXEC-STORE-4).
    StoreCall(Arc<str>),
    /// A declared store driver, by its orbital's name: it alone keeps the calls it answers (EXEC-STORE-4).
    Driver(Arc<str>),
}

/// [`ProcessId`], borrowed: a lookup builds no id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ProcessRef<'a> {
    Program,
    Session(&'a str),
    Part(&'a str, &'a str),
    Row(&'a str, &'a str),
    StoreCall(&'a str),
    Driver(&'a str),
}

// Hashes as its borrowed form, so a table keyed by the id is looked up by either.
impl Hash for ProcessId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.borrowed().hash(state);
    }
}

impl Equivalent<ProcessId> for ProcessRef<'_> {
    fn equivalent(&self, id: &ProcessId) -> bool {
        *self == id.borrowed()
    }
}

impl ProcessId {
    /// The process whose record holds what this one keeps ([`ProcessRef::record`]).
    pub(super) fn into_record(self) -> ProcessId {
        match self {
            ProcessId::Part(session, _) => ProcessId::Session(session),
            own => own,
        }
    }

    pub(crate) fn viewer(id: &str) -> Self {
        ProcessId::Session(Arc::from(id))
    }

    pub(crate) fn part(session: &str, owner: &str) -> Self {
        ProcessId::Part(Arc::from(session), Arc::from(owner))
    }

    pub(crate) fn row(owner: &str, row: &str) -> Self {
        ProcessId::Row(Arc::from(owner), Arc::from(row))
    }

    pub(crate) fn store_call(key: &str) -> Self {
        ProcessId::StoreCall(Arc::from(key))
    }

    pub(crate) fn driver(name: &str) -> Self {
        ProcessId::Driver(Arc::from(name))
    }

    pub(crate) fn borrowed(&self) -> ProcessRef<'_> {
        match self {
            ProcessId::Program => ProcessRef::Program,
            ProcessId::Session(viewer) => ProcessRef::Session(viewer),
            ProcessId::Part(session, owner) => ProcessRef::Part(session, owner),
            ProcessId::Row(owner, row) => ProcessRef::Row(owner, row),
            ProcessId::StoreCall(key) => ProcessRef::StoreCall(key),
            ProcessId::Driver(name) => ProcessRef::Driver(name),
        }
    }

    pub(crate) fn is_session(&self) -> bool {
        matches!(self, ProcessId::Session(_))
    }

    pub(crate) fn is_store_call(&self) -> bool {
        matches!(self, ProcessId::StoreCall(_))
    }

    /// The viewer's id; `None` for every process that is not a viewer's session.
    pub(super) fn viewer_id(&self) -> Option<&str> {
        match self {
            ProcessId::Session(id) => Some(id),
            _ => None,
        }
    }

    /// The session this process is, or is a trait of; `None` for every other process.
    pub(super) fn of_session(&self) -> Option<&Arc<str>> {
        match self {
            ProcessId::Session(id) | ProcessId::Part(id, _) => Some(id),
            _ => None,
        }
    }

    /// The viewer's id as shared; `None` for every process that is not a viewer's session.
    pub(super) fn viewer_arc(&self) -> Option<&Arc<str>> {
        match self {
            ProcessId::Session(id) => Some(id),
            _ => None,
        }
    }

    /// The session this process is, or is a trait of: the program's or a viewer's; `None` for a keyed row, a store call and a reserved id.
    pub(super) fn session(&self) -> Option<SessionKey> {
        match self {
            ProcessId::Program => Some(SessionKey::Program),
            ProcessId::Session(id) | ProcessId::Part(id, _) => SessionKey::viewer_shared(Arc::clone(id)).ok(),
            ProcessId::Row(..) | ProcessId::StoreCall(_) | ProcessId::Driver(_) => None,
        }
    }

    /// The process as the `.lolo` kernel spells an owner: `program`, `session:<viewer>`, `session-trait:<trait>@<viewer>`, `<trait>#<row>` (a `[shared]`
    /// entity's row: `<entity>#<row>`), `store-call:<key>`, `store-driver:<orbital>`.
    pub(crate) fn spelled(&self) -> String {
        match self {
            ProcessId::Program => "program".to_string(),
            ProcessId::Session(viewer) => format!("session:{viewer}"),
            ProcessId::Part(session, owner) => format!("session-trait:{owner}@{session}"),
            ProcessId::Row(owner, row) => format!("{owner}#{row}"),
            ProcessId::StoreCall(key) => format!("store-call:{key}"),
            ProcessId::Driver(name) => format!("store-driver:{name}"),
        }
    }

    /// The process a spelling names: the inverse of [`Self::spelled`]. `None` for a spelling that names none.
    pub(crate) fn parse(spelled: &str) -> Option<ProcessId> {
        if spelled == "program" {
            return Some(ProcessId::Program);
        }
        if let Some(viewer) = spelled.strip_prefix("session:") {
            return (!viewer.is_empty()).then(|| ProcessId::viewer(viewer));
        }
        if let Some((owner, viewer)) = spelled.strip_prefix("session-trait:").and_then(|named| named.split_once('@')) {
            return (!viewer.is_empty() && !owner.is_empty()).then(|| ProcessId::part(viewer, owner));
        }
        if let Some(key) = spelled.strip_prefix("store-call:") {
            return (!key.is_empty()).then(|| ProcessId::store_call(key));
        }
        if let Some(name) = spelled.strip_prefix("store-driver:") {
            return (!name.is_empty()).then(|| ProcessId::driver(name));
        }
        let (owner, row) = spelled.split_once('#')?;
        (!owner.is_empty() && !row.is_empty()).then(|| ProcessId::row(owner, row))
    }
}

impl<'a> ProcessRef<'a> {
    /// The session's trait this is; empty for a process whose record is its own.
    pub(super) fn part(self) -> &'a str {
        match self {
            ProcessRef::Part(_, owner) => owner,
            _ => "",
        }
    }

    /// The process whose record holds what this one keeps: a session's traits keep theirs in the session's.
    pub(super) fn record(self) -> ProcessRef<'a> {
        match self {
            ProcessRef::Part(session, _) => ProcessRef::Session(session),
            own => own,
        }
    }

    pub(super) fn of(session: &'a SessionKey) -> Self {
        match session {
            SessionKey::Program => ProcessRef::Program,
            SessionKey::Viewer(id) => ProcessRef::Session(id.as_str()),
        }
    }

    /// The owned id of the process this names: the one allocation a read that found something to do pays. `None` for a
    /// reserved viewer id.
    pub(super) fn owned(&self) -> Option<ProcessId> {
        match *self {
            ProcessRef::Program => Some(ProcessId::Program),
            ProcessRef::Session(id) => SessionKey::viewer(id).ok().map(|session| ProcessId::from(&session)),
            ProcessRef::Part(session, owner) => SessionKey::viewer(session).is_ok().then(|| ProcessId::part(session, owner)),
            ProcessRef::Row(owner, row) => Some(ProcessId::row(owner, row)),
            ProcessRef::StoreCall(key) => Some(ProcessId::store_call(key)),
            ProcessRef::Driver(name) => Some(ProcessId::driver(name)),
        }
    }
}

impl<'a> From<&'a SessionKey> for ProcessRef<'a> {
    fn from(session: &'a SessionKey) -> Self {
        ProcessRef::of(session)
    }
}

impl From<&ProcessId> for ProcessId {
    fn from(process: &ProcessId) -> Self {
        process.clone()
    }
}

impl From<&SessionKey> for ProcessId {
    fn from(session: &SessionKey) -> Self {
        match session {
            SessionKey::Program => ProcessId::Program,
            SessionKey::Viewer(id) => ProcessId::Session(Arc::clone(id.arc())),
        }
    }
}

/// A piece of work a process can wait on and a message can be part of (EXEC-CONC-14).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Work {
    /// Done by, or needing, the program's process.
    Program,
    /// A due tick's firing.
    Tick(String, String),
    /// A store call.
    Frame(Arc<str>),
    /// An owner call.
    Call(Arc<CallChain>),
    /// A host ask.
    Ask(AskId),
}

/// A call as the waits name it: who asked it, and what the parked turns of its work wait on, as each published it at its
/// park. It travels with every wait on the call, so a receiver judges what rests on it without reading any process.
pub(crate) struct CallChain {
    serial: u64,
    /// The process whose turn sent the call.
    caller: ProcessId,
    /// Each parked turn's wait, by its number. No other lock is taken while it is held.
    parked: orbital_core_base::sync::Mutex<Vec<(u64, Arc<[Work]>)>>,
}

impl CallChain {
    pub(crate) fn of(serial: u64, caller: ProcessId) -> Self {
        CallChain { serial, caller, parked: orbital_core_base::sync::Mutex::new(Vec::new()) }
    }

    pub(crate) fn caller(&self) -> &ProcessId {
        &self.caller
    }

    /// Add to `works` what the parked turns of this call's work wait on, each once.
    pub(crate) fn add_waited(&self, works: &mut Vec<Work>) {
        for (_, on) in self.parked.lock().iter() {
            for work in on.iter() {
                if !works.contains(work) {
                    works.push(work.clone());
                }
            }
        }
    }

    pub(crate) fn publish(&self, wait: u64, on: Arc<[Work]>) {
        self.parked.lock().push((wait, on));
    }

    pub(crate) fn retract(&self, wait: u64) {
        self.parked.lock().retain(|(id, _)| *id != wait);
    }
}

// A call is the one its serial names.
impl PartialEq for CallChain {
    fn eq(&self, other: &Self) -> bool {
        self.serial == other.serial
    }
}

impl Eq for CallChain {}

impl std::hash::Hash for CallChain {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.serial.hash(state);
    }
}

impl std::fmt::Debug for CallChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.serial)
    }
}

impl Work {
    /// Whether this work can itself wait on further work.
    pub(crate) fn rests(&self) -> bool {
        matches!(self, Work::Frame(_) | Work::Call(_))
    }
}

/// Whether a message's sender waits in place for its reply: only then is the message part of the sender's works (EXEC-CONC-14).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sender {
    Waits,
    DoesNotWait,
}

/// The works a message or turn is part of. Never serialized or recorded. Empty allocates nothing; a clone shares.
#[derive(Clone, Debug)]
pub(crate) struct Origin(Option<Arc<[Work]>>);

impl Origin {
    /// Work nobody waits on.
    pub(crate) const fn root() -> Self {
        Origin(None)
    }

    fn works(&self) -> &[Work] {
        self.0.as_deref().unwrap_or_default()
    }

    pub(crate) fn part_of(&self, work: &Work) -> bool {
        self.works().contains(work)
    }

    /// The works of this origin that can wait on further work.
    pub(crate) fn resting(&self) -> impl Iterator<Item = &Work> {
        self.works().iter().filter(|work| work.rests())
    }

    /// A turn of these works parks on `on` as wait `wait`: every call among them carries it from here on.
    pub(crate) fn note_parked(&self, wait: u64, on: &[Work]) {
        if on.is_empty() || self.calls().next().is_none() {
            return;
        }
        let on: Arc<[Work]> = on.into();
        self.calls().for_each(|call| call.publish(wait, Arc::clone(&on)));
    }

    /// The turn [`Self::note_parked`] told of is parked no more.
    pub(crate) fn note_unparked(&self, wait: u64) {
        self.calls().for_each(|call| call.retract(wait));
    }

    fn calls(&self) -> impl Iterator<Item = &CallChain> {
        self.works().iter().filter_map(|work| match work {
            Work::Call(call) => Some(&**call),
            Work::Program | Work::Tick(..) | Work::Ask(_) | Work::Frame(_) => None,
        })
    }

    /// What a send nobody waits on is still part of: a store frame stays open until its driver emits the reply, which the
    /// send's answer may be what it waits for.
    #[must_use]
    pub(crate) fn for_unwaited_send(&self) -> Self {
        self.works().iter().filter(|work| matches!(work, Work::Frame(_))).fold(Origin::root(), |origin, work| origin.also(work.clone()))
    }

    /// Whether both are work one message of a session's own process called its traits for, side by side.
    pub(crate) fn beside(&self, other: &Origin) -> bool {
        self.calls().any(|call| matches!(call.caller, ProcessId::Session(_)) && other.calls().any(|with| with.caller == call.caller))
    }

    /// This origin and `work` too.
    #[must_use]
    pub(crate) fn also(&self, work: Work) -> Self {
        if self.part_of(&work) {
            return self.clone();
        }
        Origin(Some(self.works().iter().cloned().chain(std::iter::once(work)).collect()))
    }

    pub(crate) fn join(&mut self, other: &Origin) {
        if other.works().iter().all(|work| self.part_of(work)) {
            return;
        }
        if self.0.is_none() {
            self.0.clone_from(&other.0);
            return;
        }
        let added = other.works().iter().filter(|work| !self.part_of(work));
        self.0 = Some(self.works().iter().chain(added).cloned().collect::<Vec<_>>().into());
    }
}

// A set: the order the works were added in is not part of it.
impl PartialEq for Origin {
    fn eq(&self, other: &Self) -> bool {
        self.works().len() == other.works().len() && other.works().iter().all(|work| self.part_of(work))
    }
}

impl Eq for Origin {}

/// The kind of an owner's message, as a record names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordedMessage {
    Deliver,
    Tick,
    Completion,
    Call,
    DueTick,
    Continue,
    EndSession,
    Dispatch,
    Pass,
    HostRun,
    Drop,
}

impl RecordedMessage {
    const ALL: [RecordedMessage; 11] = [Self::Deliver, Self::Tick, Self::Completion, Self::Call, Self::DueTick, Self::Continue, Self::EndSession, Self::Dispatch, Self::Pass, Self::HostRun, Self::Drop];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Deliver => "deliver",
            Self::Tick => "tick",
            Self::Completion => "completion",
            Self::Call => "call",
            Self::DueTick => "due-tick",
            Self::Continue => "continue",
            Self::EndSession => "end-session",
            Self::Dispatch => "dispatch",
            Self::Pass => "pass",
            Self::HostRun => "host-run",
            Self::Drop => "drop",
        }
    }

    pub(crate) fn parse(spelled: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == spelled)
    }
}

/// One message a process started, as the `.lolo` kernel replays it (G-CROSS-993): the recorded-schedule format of the
/// host twins (`twin.schema.json`, `recordedEntry`). The message's schedule point is spelled from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEntry {
    pub process: String,
    pub what: RecordedWhat,
    pub units: Option<usize>,
    pub parked: Option<bool>,
}

/// What a recorded message carries, by kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedWhat {
    Deliver { trait_name: String, event: String },
    Tick { trait_name: String, tick: String },
    /// The completion's kind is spelled in its point only, so an entry read from the format has none.
    Completion { key: String, kind: Option<&'static str> },
    Call { trait_name: String, event: String },
    DueTick { trait_name: String, tick: String },
    Continue { key: String },
    EndSession { key: String },
    Dispatch(DispatchTarget),
    Pass { key: String },
    HostRun,
    Drop { key: String },
}

/// What a recorded dispatch starts at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchTarget {
    /// Nothing is recording: the names are not copied out.
    Unnamed,
    Event { trait_name: String, event: String },
    Each { event: String },
    Announce { route: String },
    Mount { route: String },
    /// `seeds`, or a kernel entry.
    Kernel { key: String },
}

impl serde::Serialize for RecordedEntry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Written<'a> {
            process: &'a str,
            message: RecordedMessage,
            #[serde(rename = "trait", skip_serializing_if = "Option::is_none")]
            trait_name: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            event: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tick: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            key: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            route: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            units: Option<usize>,
            #[serde(skip_serializing_if = "Option::is_none")]
            parked: Option<bool>,
        }
        let written = Written {
            process: &self.process,
            message: self.message(),
            trait_name: self.trait_name(),
            event: self.event(),
            tick: self.tick(),
            key: self.key(),
            route: self.route(),
            units: self.units,
            parked: self.parked,
        };
        serde::Serialize::serialize(&written, serializer)
    }
}

impl RecordedEntry {
    pub(crate) fn of(process: String, what: RecordedWhat) -> Self {
        RecordedEntry { process, what, units: None, parked: None }
    }

    pub fn message(&self) -> RecordedMessage {
        match &self.what {
            RecordedWhat::Deliver { .. } => RecordedMessage::Deliver,
            RecordedWhat::Tick { .. } => RecordedMessage::Tick,
            RecordedWhat::Completion { .. } => RecordedMessage::Completion,
            RecordedWhat::Call { .. } => RecordedMessage::Call,
            RecordedWhat::DueTick { .. } => RecordedMessage::DueTick,
            RecordedWhat::Continue { .. } => RecordedMessage::Continue,
            RecordedWhat::EndSession { .. } => RecordedMessage::EndSession,
            RecordedWhat::Dispatch(_) => RecordedMessage::Dispatch,
            RecordedWhat::Pass { .. } => RecordedMessage::Pass,
            RecordedWhat::HostRun => RecordedMessage::HostRun,
            RecordedWhat::Drop { .. } => RecordedMessage::Drop,
        }
    }

    pub fn trait_name(&self) -> Option<&str> {
        match &self.what {
            RecordedWhat::Deliver { trait_name, .. }
            | RecordedWhat::Tick { trait_name, .. }
            | RecordedWhat::Call { trait_name, .. }
            | RecordedWhat::DueTick { trait_name, .. }
            | RecordedWhat::Dispatch(DispatchTarget::Event { trait_name, .. }) => Some(trait_name),
            _ => None,
        }
    }

    pub fn event(&self) -> Option<&str> {
        match &self.what {
            RecordedWhat::Deliver { event, .. }
            | RecordedWhat::Call { event, .. }
            | RecordedWhat::Dispatch(DispatchTarget::Event { event, .. } | DispatchTarget::Each { event }) => Some(event),
            RecordedWhat::Dispatch(DispatchTarget::Announce { .. }) => Some("$MOUNT"),
            _ => None,
        }
    }

    pub fn tick(&self) -> Option<&str> {
        match &self.what {
            RecordedWhat::Tick { tick, .. } | RecordedWhat::DueTick { tick, .. } => Some(tick),
            _ => None,
        }
    }

    pub fn key(&self) -> Option<&str> {
        match &self.what {
            RecordedWhat::Completion { key, .. }
            | RecordedWhat::Continue { key }
            | RecordedWhat::EndSession { key }
            | RecordedWhat::Pass { key }
            | RecordedWhat::Drop { key }
            | RecordedWhat::Dispatch(DispatchTarget::Kernel { key }) => Some(key),
            RecordedWhat::Dispatch(DispatchTarget::Mount { .. }) => Some("mount"),
            _ => None,
        }
    }

    /// The route a mount's dispatch opens.
    pub fn route(&self) -> Option<&str> {
        match &self.what {
            RecordedWhat::Dispatch(DispatchTarget::Announce { route } | DispatchTarget::Mount { route }) => Some(route),
            _ => None,
        }
    }

    /// A record of the recorded-schedule format (`sched/recorded`, `twin.schema.json`'s `recordedEntry`) as an entry: the
    /// reverse of its serialization, refusing a field the format does not name. A completion's kind is not in the format.
    pub fn read(value: &orbital_core_base::value::Value) -> Result<Self, String> {
        use orbital_core_base::value::Value;
        let fields = value.as_object().ok_or_else(|| "a recorded entry is a record".to_string())?;
        if let Some(key) = fields.keys().find(|key| !["process", "message", "trait", "event", "tick", "key", "route", "units", "parked"].contains(&key.as_str())) {
            return Err(format!("a recorded entry has no field `{}`", key.as_str()));
        }
        let text = |name: &str| -> Result<Option<String>, String> {
            match fields.get(name) {
                None | Some(Value::Null) => Ok(None),
                Some(value) => value.as_str().map(|text| Some(text.to_string())).ok_or_else(|| format!("`{name}` is text")),
            }
        };
        let process = text("process")?.ok_or_else(|| "`process` is missing".to_string())?;
        let message = text("message")?.ok_or_else(|| "`message` is missing".to_string())?;
        let message = RecordedMessage::parse(&message).ok_or_else(|| format!("`{message}` is not a message kind"))?;
        let units = match fields.get("units") {
            None | Some(Value::Null) => None,
            Some(Value::Int(units)) => Some(usize::try_from(*units).map_err(|_| "`units` is a count".to_string())?),
            Some(Value::Number(units)) if units.fract() == 0.0 && *units >= 0.0 => Some(*units as usize),
            Some(_) => return Err("`units` is a count".to_string()),
        };
        let parked = match fields.get("parked") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(parked)) => Some(*parked),
            Some(_) => return Err("`parked` is true or false".to_string()),
        };
        use RecordedMessage as Kind;
        let what = match (message, text("trait")?, text("event")?, text("tick")?, text("key")?, text("route")?) {
            (Kind::Deliver, Some(trait_name), Some(event), None, None, None) => RecordedWhat::Deliver { trait_name, event },
            (Kind::Call, Some(trait_name), Some(event), None, None, None) => RecordedWhat::Call { trait_name, event },
            (Kind::Tick, Some(trait_name), None, Some(tick), None, None) => RecordedWhat::Tick { trait_name, tick },
            (Kind::DueTick, Some(trait_name), None, Some(tick), None, None) => RecordedWhat::DueTick { trait_name, tick },
            (Kind::Completion, None, None, None, Some(key), None) => RecordedWhat::Completion { key, kind: None },
            (Kind::Continue, None, None, None, Some(key), None) => RecordedWhat::Continue { key },
            (Kind::EndSession, None, None, None, Some(key), None) => RecordedWhat::EndSession { key },
            (Kind::Pass, None, None, None, Some(key), None) => RecordedWhat::Pass { key },
            (Kind::Drop, None, None, None, Some(key), None) => RecordedWhat::Drop { key },
            (Kind::HostRun, None, None, None, None, None) => RecordedWhat::HostRun,
            (Kind::Dispatch, None, None, None, None, None) => RecordedWhat::Dispatch(DispatchTarget::Unnamed),
            (Kind::Dispatch, Some(trait_name), Some(event), None, None, None) => RecordedWhat::Dispatch(DispatchTarget::Event { trait_name, event }),
            (Kind::Dispatch, None, Some(event), None, None, None) => RecordedWhat::Dispatch(DispatchTarget::Each { event }),
            (Kind::Dispatch, None, Some(event), None, None, Some(route)) if event == "$MOUNT" => RecordedWhat::Dispatch(DispatchTarget::Announce { route }),
            (Kind::Dispatch, None, None, None, Some(key), Some(route)) if key == "mount" => RecordedWhat::Dispatch(DispatchTarget::Mount { route }),
            (Kind::Dispatch, None, None, None, Some(key), None) => RecordedWhat::Dispatch(DispatchTarget::Kernel { key }),
            _ => return Err(format!("a `{}` record does not carry these fields", message.as_str())),
        };
        Ok(RecordedEntry { units, parked, ..RecordedEntry::of(process, what) })
    }

    /// The schedule point that records this message's start on its process.
    pub(crate) fn point(&self) -> String {
        self.step().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{DispatchTarget, Origin, RecordedEntry, RecordedMessage, RecordedWhat, Work};
    use orbital_core_base::json_value::from_json_str;
    use orbital_core_base::value::Value;
    use std::sync::Arc;

    fn frame(key: &str) -> Work {
        Work::Frame(Arc::from(key))
    }

    #[test]
    fn the_root_origin_is_part_of_nothing_and_equals_another_root() {
        assert!(!Origin::root().part_of(&Work::Program));
        assert_eq!(Origin::root(), Origin::root());
        assert!(Origin::root().0.is_none());
        assert_ne!(Origin::root(), Origin::root().also(Work::Program));
    }

    #[test]
    fn also_adds_one_work_and_leaves_the_origin_it_started_from() {
        let first = Origin::root().also(frame("a"));
        let call = |serial| Work::Call(Arc::new(super::CallChain::of(serial, super::ProcessId::Program)));
        let second = first.also(call(1));
        assert!(second.part_of(&frame("a")) && second.part_of(&call(1)));
        assert!(!first.part_of(&call(1)));
        assert!(!second.part_of(&frame("b")) && !second.part_of(&call(2)));
        assert_eq!(second.also(frame("a")), second);
    }

    #[test]
    fn join_is_the_union_whatever_the_order() {
        let tick = Work::Tick("T".to_string(), "beat".to_string());
        let left = Origin::root().also(frame("a")).also(tick.clone());
        let right = Origin::root().also(tick.clone()).also(Work::Program);
        let mut joined = left.clone();
        joined.join(&right);
        assert_eq!(joined, Origin::root().also(Work::Program).also(tick).also(frame("a")));
        let mut from_root = Origin::root();
        from_root.join(&left);
        assert_eq!(from_root, left);
        joined.join(&Origin::root());
        assert!(joined.part_of(&Work::Program));
    }

    fn read(text: &str) -> Result<RecordedEntry, String> {
        RecordedEntry::read(&from_json_str::<Value>(text).unwrap())
    }

    #[test]
    fn every_recorded_message_kind_round_trips_byte_identically() {
        let spelled = RecordedMessage::ALL.map(RecordedMessage::as_str);
        assert_eq!(spelled, ["deliver", "tick", "completion", "call", "due-tick", "continue", "end-session", "dispatch", "pass", "host-run", "drop"]);
        for kind in RecordedMessage::ALL {
            let text = |value: &str| value.to_string();
            let what = match kind {
                RecordedMessage::Deliver => RecordedWhat::Deliver { trait_name: text("T"), event: text("E") },
                RecordedMessage::Call => RecordedWhat::Call { trait_name: text("T"), event: text("E") },
                RecordedMessage::Tick => RecordedWhat::Tick { trait_name: text("T"), tick: text("beat") },
                RecordedMessage::DueTick => RecordedWhat::DueTick { trait_name: text("T"), tick: text("beat") },
                RecordedMessage::Completion => RecordedWhat::Completion { key: text("k"), kind: Some("complete") },
                RecordedMessage::Continue => RecordedWhat::Continue { key: text("k") },
                RecordedMessage::EndSession => RecordedWhat::EndSession { key: text("k") },
                RecordedMessage::Pass => RecordedWhat::Pass { key: text("k") },
                RecordedMessage::Drop => RecordedWhat::Drop { key: text("k") },
                RecordedMessage::Dispatch => RecordedWhat::Dispatch(DispatchTarget::Announce { route: text("/a") }),
                RecordedMessage::HostRun => RecordedWhat::HostRun,
            };
            let base = RecordedEntry::of("program".to_string(), what);
            let entry = match kind {
                RecordedMessage::Deliver | RecordedMessage::Call => RecordedEntry { units: Some(2), parked: Some(false), ..base },
                _ => base,
            };
            assert_eq!(entry.message(), kind);
            let written = serde_json::to_string(&entry).unwrap();
            let again = read(&written).unwrap();
            assert_eq!(serde_json::to_string(&again).unwrap(), written, "{}", kind.as_str());
        }
    }

    #[test]
    fn every_recorded_kind_writes_the_bytes_the_struct_wrote() {
        let text = |value: &str| value.to_string();
        let plain = |what| RecordedEntry::of("program".to_string(), what);
        let counted = |what, units, parked| RecordedEntry { units: Some(units), parked: Some(parked), ..plain(what) };
        let dispatch = |target| plain(RecordedWhat::Dispatch(target));
        let rows = [
            (counted(RecordedWhat::Deliver { trait_name: text("T"), event: text("E") }, 2, false), r#"{"process":"program","message":"deliver","trait":"T","event":"E","units":2,"parked":false}"#),
            (plain(RecordedWhat::Call { trait_name: text("T"), event: text("E") }), r#"{"process":"program","message":"call","trait":"T","event":"E"}"#),
            (plain(RecordedWhat::Tick { trait_name: text("T"), tick: text("beat") }), r#"{"process":"program","message":"tick","trait":"T","tick":"beat"}"#),
            (plain(RecordedWhat::DueTick { trait_name: text("T"), tick: text("beat") }), r#"{"process":"program","message":"due-tick","trait":"T","tick":"beat"}"#),
            (plain(RecordedWhat::Completion { key: text("k"), kind: Some("complete") }), r#"{"process":"program","message":"completion","key":"k"}"#),
            (counted(RecordedWhat::Continue { key: text("k") }, 0, true), r#"{"process":"program","message":"continue","key":"k","units":0,"parked":true}"#),
            (plain(RecordedWhat::EndSession { key: text("k") }), r#"{"process":"program","message":"end-session","key":"k"}"#),
            (plain(RecordedWhat::Pass { key: text("k") }), r#"{"process":"program","message":"pass","key":"k"}"#),
            (plain(RecordedWhat::Drop { key: text("k") }), r#"{"process":"program","message":"drop","key":"k"}"#),
            (plain(RecordedWhat::HostRun), r#"{"process":"program","message":"host-run"}"#),
            (dispatch(DispatchTarget::Unnamed), r#"{"process":"program","message":"dispatch"}"#),
            (dispatch(DispatchTarget::Event { trait_name: text("T"), event: text("E") }), r#"{"process":"program","message":"dispatch","trait":"T","event":"E"}"#),
            (dispatch(DispatchTarget::Each { event: text("E") }), r#"{"process":"program","message":"dispatch","event":"E"}"#),
            (dispatch(DispatchTarget::Announce { route: text("/a") }), r#"{"process":"program","message":"dispatch","event":"$MOUNT","route":"/a"}"#),
            (dispatch(DispatchTarget::Mount { route: text("/a") }), r#"{"process":"program","message":"dispatch","key":"mount","route":"/a"}"#),
            (dispatch(DispatchTarget::Kernel { key: text("seeds") }), r#"{"process":"program","message":"dispatch","key":"seeds"}"#),
        ];
        for (mut entry, literal) in rows {
            assert_eq!(serde_json::to_string(&entry).unwrap(), literal);
            let again = read(literal).unwrap();
            if let RecordedWhat::Completion { kind, .. } = &mut entry.what {
                *kind = None;
            }
            assert_eq!(again, entry, "{literal}");
            assert_eq!(serde_json::to_string(&again).unwrap(), literal);
        }
    }

    #[test]
    fn a_record_with_a_field_no_kind_carries_is_refused() {
        assert_eq!(read(r#"{"process":"program","message":"deliver","key":"k"}"#), Err("a `deliver` record does not carry these fields".to_string()));
    }

    #[test]
    fn a_process_id_is_spelled_and_found_borrowed() {
        use super::{ProcessId, ProcessRef};
        let ids = [ProcessId::Program, ProcessId::viewer("s"), ProcessId::row("T", "r"), ProcessId::store_call("k")];
        assert_eq!(ids.each_ref().map(ProcessId::spelled), ["program", "session:s", "T#r", "store-call:k"]);
        let held: hashbrown::HashSet<ProcessId> = ids.iter().cloned().collect();
        for id in &ids {
            assert_eq!(ProcessId::parse(&id.spelled()).as_ref(), Some(id));
            assert!(held.contains(&id.borrowed()));
        }
        assert!(!held.contains(&ProcessRef::Session("other")));
    }

    #[test]
    fn an_unknown_message_kind_is_refused() {
        assert_eq!(read(r#"{"process":"program","message":"guest-tick-pass"}"#), Err("`guest-tick-pass` is not a message kind".to_string()));
    }

    #[test]
    fn control_a_known_message_kind_is_read() {
        assert_eq!(read(r#"{"process":"program","message":"host-run"}"#), Ok(RecordedEntry::of("program".to_string(), RecordedWhat::HostRun)));
    }
}
