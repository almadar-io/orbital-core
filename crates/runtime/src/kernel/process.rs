//! The identity of a process of the program (EXEC-CONC-15): the owner of one mailbox in the owner pool's one table.
//! Where a scheduler places it is not its identity.

use orbital_core_base::session_key::{SessionKey, ViewerId};
use std::borrow::Borrow;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// A process of the program.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ProcessId {
    /// The program's own state: its boot singletons, its tick passes' ticks, its host dispatches.
    Program,
    /// One viewer's session.
    Session(String),
    /// One instance `(trait, row)` of a keyed trait.
    Row(String, String),
    /// One store ask: the driver instances held under its key, run on the row kernel the key chose (EXEC-STORE-4).
    StoreCall(String),
}

impl ProcessId {
    pub(crate) fn is_session(&self) -> bool {
        matches!(self, ProcessId::Session(_))
    }

    pub(crate) fn is_store_call(&self) -> bool {
        matches!(self, ProcessId::StoreCall(_))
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
}

impl ProcessId {
    /// The process a spelling names: the inverse of [`Self::spelled`]. `None` for a spelling that names none.
    pub(crate) fn parse(spelled: &str) -> Option<ProcessId> {
        if spelled == "program" {
            return Some(ProcessId::Program);
        }
        if let Some(viewer) = spelled.strip_prefix("session:") {
            return (!viewer.is_empty()).then(|| ProcessId::Session(viewer.to_string()));
        }
        if let Some(key) = spelled.strip_prefix("store-call:") {
            return (!key.is_empty()).then(|| ProcessId::StoreCall(key.to_string()));
        }
        let (owner, row) = spelled.split_once('#')?;
        (!owner.is_empty() && !row.is_empty()).then(|| ProcessId::Row(owner.to_string(), row.to_string()))
    }

    /// The record table's borrowed key for this process.
    pub(super) fn key_ref(&self) -> KeyRef<'_> {
        match self {
            ProcessId::Program => KeyRef::Program,
            ProcessId::Session(viewer) => KeyRef::Session(viewer),
            ProcessId::Row(owner, row) => KeyRef::Row(owner, row),
            ProcessId::StoreCall(key) => KeyRef::Frame(key),
        }
    }
}

/// One message a process started, as the `.lolo` kernel replays it (G-CROSS-993): the recorded-schedule format of the
/// host twins (`twin.schema.json`, `recordedEntry`). The message's schedule point is spelled from it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedEntry {
    pub process: String,
    pub message: &'static str,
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
    pub(crate) fn of(process: String, message: &'static str) -> Self {
        RecordedEntry { process, message, trait_name: None, event: None, tick: None, key: None, route: None, completion: None, units: None, parked: None }
    }

    /// The message kinds a record names.
    const MESSAGES: [&'static str; 10] = ["deliver", "tick", "completion", "call", "due-tick", "continue", "end-session", "dispatch", "pass", "host-run"];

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
        let message = Self::MESSAGES.iter().copied().find(|known| *known == message).ok_or_else(|| format!("`{message}` is not a message kind"))?;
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
        let text = |field: &Option<String>| field.clone().unwrap_or_default();
        let (trait_name, event, tick, key) = (text(&self.trait_name), text(&self.event), text(&self.tick), text(&self.key));
        let frame = self.process.strip_prefix("store-call:");
        match (self.message, frame) {
            ("completion", Some(frame)) => format!("store-call:{frame}:completion:{}:{key}", self.completion.unwrap_or_default()),
            ("completion", None) => format!("message:completion:{}:{key}", self.completion.unwrap_or_default()),
            ("continue", Some(frame)) => format!("store-call:{frame}:continue:{key}"),
            ("pass", _) => format!("store-call:{key}:pass"),
            ("dispatch", _) => "message:dispatch".to_string(),
            ("tick" | "due-tick", _) => format!("message:{}:{trait_name}:{tick}", self.message),
            ("deliver" | "call", _) => format!("message:{}:{trait_name}:{event}", self.message),
            (message, _) => format!("message:{message}:{key}"),
        }
    }
}

/// A process as the kernel's record table keys it: the same four processes as [`ProcessId`], held by shared parts. A
/// keyed row of a `[shared]` entity is one process for every trait bound to the entity, so its `Row` parts are the
/// entity, then the row; any other keyed row's are its trait, then the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProcessKey {
    Program,
    Session(ViewerId),
    Row(Arc<str>, Arc<str>),
    Frame(Arc<str>),
}

/// A process as a read names it, borrowed: a lookup builds no key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum KeyRef<'a> {
    Program,
    Session(&'a str),
    Row(&'a str, &'a str),
    Frame(&'a str),
}

impl<'a> KeyRef<'a> {
    pub(super) fn of(session: &'a SessionKey) -> Self {
        match session {
            SessionKey::Program => KeyRef::Program,
            SessionKey::Viewer(id) => KeyRef::Session(id.as_str()),
        }
    }

    /// The owned key of the process this names: the one allocation a read that found something to do pays.
    pub(super) fn owned(&self) -> Option<ProcessKey> {
        match *self {
            KeyRef::Program => Some(ProcessKey::Program),
            KeyRef::Session(id) => SessionKey::of(Some(id)).ok().map(|session| ProcessKey::from(&session)),
            KeyRef::Row(owner, row) => Some(ProcessKey::row(owner, row)),
            KeyRef::Frame(key) => Some(ProcessKey::frame(key)),
        }
    }
}

impl From<&SessionKey> for ProcessKey {
    fn from(session: &SessionKey) -> Self {
        match session {
            SessionKey::Program => ProcessKey::Program,
            SessionKey::Viewer(id) => ProcessKey::Session(id.clone()),
        }
    }
}

/// What a record table looks a process up by, owned or borrowed.
pub(super) trait AsKey {
    fn key_ref(&self) -> KeyRef<'_>;
}

impl AsKey for ProcessKey {
    fn key_ref(&self) -> KeyRef<'_> {
        match self {
            ProcessKey::Program => KeyRef::Program,
            ProcessKey::Session(id) => KeyRef::Session(id.as_str()),
            ProcessKey::Row(owner, row) => KeyRef::Row(owner, row),
            ProcessKey::Frame(key) => KeyRef::Frame(key),
        }
    }
}

impl AsKey for KeyRef<'_> {
    fn key_ref(&self) -> KeyRef<'_> {
        *self
    }
}

impl Hash for ProcessKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_ref().hash(state);
    }
}

impl Hash for dyn AsKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_ref().hash(state);
    }
}

impl PartialEq for dyn AsKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key_ref() == other.key_ref()
    }
}

impl Eq for dyn AsKey + '_ {}

impl<'a> Borrow<dyn AsKey + 'a> for ProcessKey {
    fn borrow(&self) -> &(dyn AsKey + 'a) {
        self
    }
}

impl ProcessKey {
    pub(super) fn row(owner: &str, row: &str) -> Self {
        ProcessKey::Row(Arc::from(owner), Arc::from(row))
    }

    pub(super) fn frame(key: &str) -> Self {
        ProcessKey::Frame(Arc::from(key))
    }

    /// The viewer's id; `None` for every process that is not a viewer's session.
    pub(super) fn viewer_id(&self) -> Option<&str> {
        match self {
            ProcessKey::Session(id) => Some(id.as_str()),
            _ => None,
        }
    }

    /// The viewer's id as shared; `None` for every process that is not a viewer's session.
    pub(super) fn viewer_arc(&self) -> Option<&Arc<str>> {
        match self {
            ProcessKey::Session(id) => Some(id.arc()),
            _ => None,
        }
    }

    /// The session this process is: the program's or a viewer's; `None` for a keyed row and a store call.
    pub(super) fn session(&self) -> Option<SessionKey> {
        match self {
            ProcessKey::Program => Some(SessionKey::Program),
            ProcessKey::Session(id) => Some(SessionKey::Viewer(id.clone())),
            ProcessKey::Row(..) | ProcessKey::Frame(_) => None,
        }
    }
}
