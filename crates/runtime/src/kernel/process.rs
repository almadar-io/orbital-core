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
    Frame(String),
}

impl ProcessId {
    pub(crate) fn is_session(&self) -> bool {
        matches!(self, ProcessId::Session(_))
    }

    pub(crate) fn is_frame(&self) -> bool {
        matches!(self, ProcessId::Frame(_))
    }

    /// The process as the `.lolo` kernel spells an owner: `program`, `session:<viewer>`, `<trait>#<row>` (a `[shared]`
    /// entity's row: `<entity>#<row>`), `frame:<key>`.
    pub(crate) fn spelled(&self) -> String {
        match self {
            ProcessId::Program => "program".to_string(),
            ProcessId::Session(viewer) => format!("session:{viewer}"),
            ProcessId::Row(owner, row) => format!("{owner}#{row}"),
            ProcessId::Frame(key) => format!("frame:{key}"),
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

    /// The session this process is: the program's or a viewer's; `None` for a keyed row and a store frame.
    pub(super) fn session(&self) -> Option<SessionKey> {
        match self {
            ProcessKey::Program => Some(SessionKey::Program),
            ProcessKey::Session(id) => Some(SessionKey::Viewer(id.clone())),
            ProcessKey::Row(..) | ProcessKey::Frame(_) => None,
        }
    }
}
