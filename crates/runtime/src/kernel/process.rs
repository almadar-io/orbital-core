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
    /// One instance `(trait, row)` of a keyed trait.
    Row(Arc<str>, Arc<str>),
    /// One store ask: the driver instances held under its key, run on the row kernel the key chose (EXEC-STORE-4).
    StoreCall(Arc<str>),
}

/// [`ProcessId`], borrowed: a lookup builds no id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ProcessRef<'a> {
    Program,
    Session(&'a str),
    Row(&'a str, &'a str),
    StoreCall(&'a str),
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
    pub(crate) fn viewer(id: &str) -> Self {
        ProcessId::Session(Arc::from(id))
    }

    pub(crate) fn row(owner: &str, row: &str) -> Self {
        ProcessId::Row(Arc::from(owner), Arc::from(row))
    }

    pub(crate) fn store_call(key: &str) -> Self {
        ProcessId::StoreCall(Arc::from(key))
    }

    pub(crate) fn borrowed(&self) -> ProcessRef<'_> {
        match self {
            ProcessId::Program => ProcessRef::Program,
            ProcessId::Session(viewer) => ProcessRef::Session(viewer),
            ProcessId::Row(owner, row) => ProcessRef::Row(owner, row),
            ProcessId::StoreCall(key) => ProcessRef::StoreCall(key),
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

    /// The viewer's id as shared; `None` for every process that is not a viewer's session.
    pub(super) fn viewer_arc(&self) -> Option<&Arc<str>> {
        match self {
            ProcessId::Session(id) => Some(id),
            _ => None,
        }
    }

    /// The session this process is: the program's or a viewer's; `None` for a keyed row, a store call and a reserved id.
    pub(super) fn session(&self) -> Option<SessionKey> {
        match self {
            ProcessId::Program => Some(SessionKey::Program),
            ProcessId::Session(id) => SessionKey::viewer_shared(Arc::clone(id)).ok(),
            ProcessId::Row(..) | ProcessId::StoreCall(_) => None,
        }
    }

    /// The process as the `.lolo` kernel spells an owner: `program`, `session:<viewer>`, `<trait>#<row>` (a `[shared]`
    /// entity's row: `<entity>#<row>`), `store-call:<key>`.
    pub(crate) fn spelled(&self) -> String {
        match self {
            ProcessId::Program => "program".to_string(),
            ProcessId::Session(viewer) => format!("session:{viewer}"),
            ProcessId::Row(owner, row) => format!("{owner}#{row}"),
            ProcessId::StoreCall(key) => format!("store-call:{key}"),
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
        if let Some(key) = spelled.strip_prefix("store-call:") {
            return (!key.is_empty()).then(|| ProcessId::store_call(key));
        }
        let (owner, row) = spelled.split_once('#')?;
        (!owner.is_empty() && !row.is_empty()).then(|| ProcessId::row(owner, row))
    }
}

impl<'a> ProcessRef<'a> {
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
            ProcessRef::Row(owner, row) => Some(ProcessId::row(owner, row)),
            ProcessRef::StoreCall(key) => Some(ProcessId::store_call(key)),
        }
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
    Call(u64),
    /// A host ask.
    Ask(AskId),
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
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedEntry {
    pub process: String,
    pub message: RecordedMessage,
    #[serde(rename = "trait", skip_serializing_if = "Option::is_none")]
    pub trait_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tick: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The route a mount's dispatch opens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// A completion's kind, spelled in its point only.
    #[serde(skip)]
    pub completion: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,
}

impl RecordedEntry {
    pub(crate) fn of(process: String, message: RecordedMessage) -> Self {
        RecordedEntry { process, message, trait_name: None, event: None, tick: None, key: None, route: None, completion: None, units: None, parked: None }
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
        Ok(RecordedEntry { trait_name: text("trait")?, event: text("event")?, tick: text("tick")?, key: text("key")?, route: text("route")?, units, parked, ..RecordedEntry::of(process, message) })
    }

    /// The schedule point that records this message's start on its process.
    pub(crate) fn point(&self) -> String {
        self.step().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{Origin, RecordedEntry, RecordedMessage, Work};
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
        let second = first.also(Work::Call(1));
        assert!(second.part_of(&frame("a")) && second.part_of(&Work::Call(1)));
        assert!(!first.part_of(&Work::Call(1)));
        assert!(!second.part_of(&frame("b")) && !second.part_of(&Work::Call(2)));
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
            let base = RecordedEntry::of("program".to_string(), kind);
            let text = |value: &str| Some(value.to_string());
            let entry = match kind {
                RecordedMessage::Deliver | RecordedMessage::Call => RecordedEntry { trait_name: text("T"), event: text("E"), units: Some(2), parked: Some(false), ..base },
                RecordedMessage::Tick | RecordedMessage::DueTick => RecordedEntry { trait_name: text("T"), tick: text("beat"), ..base },
                RecordedMessage::Completion | RecordedMessage::Continue | RecordedMessage::EndSession | RecordedMessage::Pass | RecordedMessage::Drop => RecordedEntry { key: text("k"), ..base },
                RecordedMessage::Dispatch => RecordedEntry { route: text("/a"), event: text("$MOUNT"), ..base },
                RecordedMessage::HostRun => base,
            };
            let written = serde_json::to_string(&entry).unwrap();
            let again = read(&written).unwrap();
            assert_eq!(serde_json::to_string(&again).unwrap(), written, "{}", kind.as_str());
        }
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
        assert_eq!(read(r#"{"process":"program","message":"host-run"}"#), Ok(RecordedEntry::of("program".to_string(), RecordedMessage::HostRun)));
    }
}
