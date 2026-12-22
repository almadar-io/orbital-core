//! The one key of a session (EXEC-DIST-9): the program session, or a viewer's. The program session's wire spelling is
//! `$program`; no viewer may carry it, nor the empty id, so a viewer's records can never be the program session's. The
//! key an owner takes in a held key (`entity<sep>owner`) is built and parsed here and nowhere else.

use std::borrow::Cow;
use std::sync::Arc;

/// The program session's spelling on the wire (`FrameDelta.session`).
pub const PROGRAM_WIRE: &str = "$program";

/// Separates the entity id from its owning session in a held key.
pub const SESSION_SEPARATOR: char = '\u{1f}';

/// Escapes the separator and itself, so a held key holds the separator only once, between its entity id and its session.
const KEY_ESCAPE: char = '\u{1d}';

/// A viewer's session id: neither empty nor the program's spelling.
/// Only [`SessionKey::viewer`] and [`SessionKey::viewer_shared`] make one.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ViewerId(Arc<str>);

impl ViewerId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn arc(&self) -> &Arc<str> {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SessionKey {
    Program,
    Viewer(ViewerId),
}

/// A viewer id that names the program session or no session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReservedSession(pub String);

impl std::fmt::Display for ReservedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session id {:?} is reserved: a viewer's id is not empty and not {PROGRAM_WIRE}", self.0)
    }
}

impl SessionKey {
    /// A viewer's session.
    pub fn viewer(id: &str) -> Result<Self, ReservedSession> {
        if id.is_empty() || id == PROGRAM_WIRE {
            return Err(ReservedSession(id.to_string()));
        }
        Ok(SessionKey::Viewer(ViewerId(Arc::from(id))))
    }

    /// [`Self::viewer`] over an id already held shared: no copy.
    pub fn viewer_shared(id: Arc<str>) -> Result<Self, ReservedSession> {
        if id.is_empty() || &*id == PROGRAM_WIRE {
            return Err(ReservedSession(id.to_string()));
        }
        Ok(SessionKey::Viewer(ViewerId(id)))
    }

    /// `None` is the program session, as a thread's entered session reads.
    pub fn of(session: Option<&str>) -> Result<Self, ReservedSession> {
        session.map_or(Ok(SessionKey::Program), Self::viewer)
    }

    /// A session as a frame delta names it: `$program`, else the viewer's id.
    pub fn from_wire(session: &str) -> Result<Self, ReservedSession> {
        if session == PROGRAM_WIRE {
            return Ok(SessionKey::Program);
        }
        Self::viewer(session)
    }

    /// A session as a host key and an identity effect's argument spell it: the empty string is the program session.
    pub fn from_record(session: &str) -> Result<Self, ReservedSession> {
        if session.is_empty() {
            return Ok(SessionKey::Program);
        }
        Self::viewer(session)
    }

    /// The spelling on the wire: `$program`, else the viewer's id.
    pub fn wire(&self) -> &str {
        match self {
            SessionKey::Program => PROGRAM_WIRE,
            SessionKey::Viewer(id) => id.as_str(),
        }
    }

    /// The spelling host keys and identity effect arguments use: the empty string for the program session.
    pub fn record(&self) -> &str {
        match self {
            SessionKey::Program => "",
            SessionKey::Viewer(id) => id.as_str(),
        }
    }

    /// The viewer's id; `None` for the program session, as a thread's entered session holds it.
    pub fn viewer_id(&self) -> Option<&str> {
        match self {
            SessionKey::Program => None,
            SessionKey::Viewer(id) => Some(id.as_str()),
        }
    }

    /// The viewer's id as shared; `None` for the program session.
    pub fn viewer_arc(&self) -> Option<&Arc<str>> {
        match self {
            SessionKey::Program => None,
            SessionKey::Viewer(id) => Some(id.arc()),
        }
    }

    /// The key a trait instance of `entity_id` is held under in this session: the program session's holds no separator.
    pub fn held_key(&self, entity_id: &str) -> String {
        held_key(entity_id, self.viewer_id())
    }

    /// Whether this session owns the instance held under `key`.
    pub fn owns(&self, key: &str) -> bool {
        let owner = split_held_key(key).1;
        match self {
            SessionKey::Program => owner.is_none(),
            SessionKey::Viewer(id) => owner == Some(escape_key_part(id.as_str()).as_ref()),
        }
    }
}

pub fn escape_key_part(part: &str) -> Cow<'_, str> {
    if !part.contains([SESSION_SEPARATOR, KEY_ESCAPE]) {
        return Cow::Borrowed(part);
    }
    let mut escaped = String::with_capacity(part.len() + 2);
    push_key_part(&mut escaped, part);
    Cow::Owned(escaped)
}

pub fn push_key_part(into: &mut String, part: &str) {
    if !part.contains([SESSION_SEPARATOR, KEY_ESCAPE]) {
        into.push_str(part);
        return;
    }
    for c in part.chars() {
        match c {
            KEY_ESCAPE => into.extend([KEY_ESCAPE, 'd']),
            SESSION_SEPARATOR => into.extend([KEY_ESCAPE, 's']),
            other => into.push(other),
        }
    }
}

pub fn unescape_key_part(part: &str) -> Cow<'_, str> {
    if !part.contains(KEY_ESCAPE) {
        return Cow::Borrowed(part);
    }
    let mut plain = String::with_capacity(part.len());
    let mut chars = part.chars();
    while let Some(c) = chars.next() {
        if c != KEY_ESCAPE {
            plain.push(c);
            continue;
        }
        match chars.next() {
            Some('d') => plain.push(KEY_ESCAPE),
            Some('s') => plain.push(SESSION_SEPARATOR),
            Some(other) => plain.extend([KEY_ESCAPE, other]),
            None => plain.push(KEY_ESCAPE),
        }
    }
    Cow::Owned(plain)
}

/// The key a trait instance is held under: `entity_id`, then the separator and `session` when a session owns it. For a
/// table that keeps the owner as an optional id; a session holds [`SessionKey::held_key`].
pub fn held_key(entity_id: &str, session: Option<&str>) -> String {
    let mut key = String::with_capacity(entity_id.len() + session.map_or(0, |session| session.len() + 1));
    push_key_part(&mut key, entity_id);
    if let Some(session) = session {
        key.push(SESSION_SEPARATOR);
        push_key_part(&mut key, session);
    }
    key
}

/// A held key as its escaped entity id and the escaped session that owns it (`None`: the program session).
pub fn split_held_key(key: &str) -> (&str, Option<&str>) {
    match key.split_once(SESSION_SEPARATOR) {
        Some((entity, session)) => (entity, Some(session)),
        None => (key, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_viewer_cannot_be_the_program_session_nor_no_session() {
        assert_eq!(SessionKey::viewer("").unwrap_err(), ReservedSession(String::new()));
        assert_eq!(SessionKey::viewer(PROGRAM_WIRE).unwrap_err(), ReservedSession(PROGRAM_WIRE.to_string()));
        assert_eq!(SessionKey::of(Some("")).unwrap_err(), ReservedSession(String::new()));
        assert!(SessionKey::from_wire("").is_err());
        assert!(SessionKey::from_record(PROGRAM_WIRE).is_err());
    }

    #[test]
    fn control_an_ordinary_id_is_a_viewer_and_each_spelling_reads_back() {
        let tab = SessionKey::viewer("tab").unwrap();
        assert_ne!(tab, SessionKey::Program);
        assert_eq!((tab.wire(), tab.record(), tab.viewer_id()), ("tab", "tab", Some("tab")));
        assert_eq!(SessionKey::of(None).unwrap(), SessionKey::Program);
        assert_eq!(SessionKey::from_wire(PROGRAM_WIRE).unwrap(), SessionKey::Program);
        assert_eq!(SessionKey::from_record("").unwrap(), SessionKey::Program);
        assert_eq!((SessionKey::Program.wire(), SessionKey::Program.record(), SessionKey::Program.viewer_id()), (PROGRAM_WIRE, "", None));
    }

    #[test]
    fn a_held_key_holding_the_escape_or_the_separator_reads_back_as_it_was() {
        for entity in ["plain", "a\u{1f}b", "a\u{1d}b", "\u{1d}\u{1f}\u{1d}d"] {
            for session in [SessionKey::Program, SessionKey::viewer("ana").unwrap(), SessionKey::viewer("a\u{1f}na").unwrap()] {
                let key = session.held_key(entity);
                let (held_entity, owner) = split_held_key(&key);
                assert_eq!(unescape_key_part(held_entity), entity);
                assert_eq!(owner.map(|owner| unescape_key_part(owner).into_owned()), session.viewer_id().map(str::to_string));
                assert_eq!(key.matches(SESSION_SEPARATOR).count(), usize::from(session.viewer_id().is_some()));
                assert!(session.owns(&key));
            }
        }
    }

    #[test]
    fn a_session_owns_only_its_own_keys() {
        let (ana, ben) = (SessionKey::viewer("ana").unwrap(), SessionKey::viewer("ben").unwrap());
        let lookalike = SessionKey::Program.held_key(&format!("x{SESSION_SEPARATOR}ana"));
        assert!(!ana.owns(&lookalike) && SessionKey::Program.owns(&lookalike));
        assert!(!ben.owns(&ana.held_key("x")) && !SessionKey::Program.owns(&ana.held_key("x")));
    }
}
