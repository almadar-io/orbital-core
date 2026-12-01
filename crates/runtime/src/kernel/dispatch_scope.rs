//! Dispatch-scoped state: the stamp, i18n and entropy, and the session and locale guards.

use super::*;

/// Clears the dispatch stamp when the outermost entry that set it returns (or unwinds).
pub(super) struct DispatchStamp {
    pub(super) slot: Option<Arc<RwLock<Option<f64>>>>,
    pub(super) now: f64,
}

#[derive(Debug, Default, Clone)]
pub(super) struct KernelI18n {
    pub(super) locales: Vec<String>,
    pub(super) catalogs: Arc<HashMap<String, Arc<HashMap<String, String>>>>,
    pub(super) viewer: Option<String>,
}

/// A `prob/*` seed source asking the kernel's host for four journaled random bytes.
pub(super) fn entropy_from(io: Arc<IoPort>) -> EntropySource {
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
pub(super) fn sealed_from(io: Arc<IoPort>) -> SealedOutputs {
    SealedOutputs::new(move |op, args, compute| io.sealed(op, args, compute))
}

/// Holds a request thread's session; dropping it restores the outer one, and a scratch session's frames go with it.
/// A thread steps a store driver's run until the guard drops (EXEC-STORE-4): its `@user` is the anonymous viewer.
pub struct SeamGuard {
    pub(super) slot: Arc<RwLock<HashSet<orbital_core_base::sync::ThreadKey>>>,
    pub(super) thread: orbital_core_base::sync::ThreadKey,
    pub(super) entered: bool,
}

impl Drop for SeamGuard {
    fn drop(&mut self) {
        if self.entered {
            self.slot.write().remove(&self.thread);
        }
    }
}

pub struct SessionGuard {
    pub(super) slot: Arc<RwLock<HashMap<orbital_core_base::sync::ThreadKey, Arc<str>>>>,
    pub(super) thread: orbital_core_base::sync::ThreadKey,
    pub(super) outer: Option<Arc<str>>,
    pub(super) scratch: Option<(SessionTables, Arc<view_record::ViewRecords>, String)>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        {
            let mut slot = self.slot.write();
            match self.outer.take() {
                Some(outer) => slot.insert(self.thread, outer),
                None => slot.remove(&self.thread),
            };
        }
        if let Some((tables, views, session)) = self.scratch.take() {
            // Ended first, so a completion checked from here on is dropped rather than stepped into what goes next.
            views.drop_session(&session);
            drop_session_instances(&tables, &session);
        }
    }
}

pub struct AskerGuard {
    pub(super) slot: Arc<RwLock<HashMap<orbital_core_base::sync::ThreadKey, Arc<str>>>>,
    pub(super) thread: orbital_core_base::sync::ThreadKey,
    pub(super) outer: Option<Arc<str>>,
}

impl Drop for AskerGuard {
    fn drop(&mut self) {
        let mut slot = self.slot.write();
        match self.outer.take() {
            Some(outer) => slot.insert(self.thread, outer),
            None => slot.remove(&self.thread),
        };
    }
}

/// The tables a session's trait instances live in, by the session-folded id.
#[derive(Clone)]
pub(super) struct SessionTables {
    pub(super) frames: Arc<RwLock<super::frame_table::FrameTable>>,
    pub(super) carried: Arc<RwLock<HashMap<(String, String), String>>>,
    pub(super) states: Arc<RwLock<StateMachineManager>>,
    pub(super) renders: Arc<RwLock<crate::render_store::RenderStore>>,
    pub(super) composed: Arc<RwLock<ValueMap>>,
    pub(super) deadlines: Arc<super::deadlines::Deadlines>,
    pub(super) repaint_seen: Arc<RwLock<HashMap<String, HashMap<String, super::repaint::Seen>>>>,
    pub(super) deferred_asks: Arc<RwLock<HashMap<(String, String), Vec<super::keyed_rows::DeferredAsk>>>>,
    /// Keyed rows dropped and not yet reported, by the session that dropped them.
    pub(super) removed_rows: Arc<RwLock<Vec<(Option<String>, String)>>>,
    pub(super) identities: Arc<RwLock<HashMap<String, super::identity_session::IdentityBinding>>>,
    pub(super) themes: Arc<RwLock<HashMap<String, Arc<str>>>>,
    pub(super) locales: Arc<RwLock<HashMap<String, Arc<str>>>>,
    pub(super) pages: Arc<RwLock<HashMap<String, SessionPage>>>,
    pub(super) mounts: super::SessionMounts,
    #[cfg(feature = "wire-drivers")]
    pub(super) sockets: Arc<super::tls_sockets::TlsSockets>,
}

/// The page a session opened by its last route mount, with the route and that route's params it opened it with: what
/// every later lifecycle run of the page in the session carries again (EXEC-DIST-15).
#[derive(Clone, Debug)]
pub(super) struct SessionPage {
    pub(super) page: Arc<str>,
    pub(super) route: Arc<str>,
    pub(super) params: Value,
}

/// Drop everything `session` owned. Answers the traits whose state it held and the rows it left waiting on a keyed
/// ask, `(trait, row)`: an ended session's mark keeps both (EXEC-DIST-9).
pub(super) fn drop_session_instances(tables: &SessionTables, session: &str) -> (std::collections::BTreeSet<String>, Vec<(String, String)>) {
    let SessionTables { frames, carried, states, renders, composed, deadlines, repaint_seen, deferred_asks, removed_rows, identities, themes, locales, pages, mounts, .. } = tables;
    #[cfg(feature = "wire-drivers")]
    tables.sockets.end_session(session);
    deadlines.forget_session(session);
    let suffix = session_suffix(session);
    frames.write().retain(|(_, eid), _| !eid.ends_with(&suffix));
    carried.write().retain(|(_, eid), _| !eid.ends_with(&suffix));
    renders.write().forget_held_under(&suffix);
    composed.write().retain(|held_under, _| !held_under.ends_with(suffix.as_str()));
    repaint_seen.write().retain(|_, by_id| {
        by_id.retain(|held_under, _| !held_under.ends_with(suffix.as_str()));
        !by_id.is_empty()
    });
    let mut waiting = Vec::new();
    deferred_asks.write().retain(|key, asks| {
        let mine = key.1.ends_with(suffix.as_str());
        if mine && !asks.is_empty() {
            waiting.push(key.clone());
        }
        !mine
    });
    removed_rows.write().retain(|(owner, _)| owner.as_deref() != Some(session));
    identities.write().remove(session);
    themes.write().remove(session);
    locales.write().remove(session);
    pages.write().remove(session);
    mounts.write().remove(&Some(Arc::<str>::from(session)));
    let mut held = std::collections::BTreeSet::new();
    states.write().retain_instances(|state| {
        let mine = state.entity_id.as_deref().is_some_and(|eid| eid.ends_with(&suffix));
        if mine {
            held.insert(state.trait_name.clone());
        }
        !mine
    });
    (held, waiting)
}

pub(super) const SESSION_SEPARATOR: char = '\u{1f}';

pub(super) fn session_suffix(session: &str) -> String {
    format!("{SESSION_SEPARATOR}{session}")
}

/// Holds a dispatch's viewer locale; dropping it clears the slot. JS twin: `OrbitalEventRequest.locale`.
pub struct LocaleGuard {
    pub(super) slot: Arc<RwLock<Option<String>>>,
}

impl Drop for LocaleGuard {
    fn drop(&mut self) {
        *self.slot.write() = None;
    }
}

impl Drop for DispatchStamp {
    fn drop(&mut self) {
        if let Some(slot) = &self.slot {
            *slot.write() = None;
        }
    }
}

#[cfg(test)]
mod session_end_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> RuntimeKernel {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default())
    }

    /// Binds a theme, a locale, a page and an identity to the session this thread is in; answers that session.
    fn bind_viewer(kernel: &RuntimeKernel) -> String {
        let session = kernel.thread_session().expect("a session is entered").to_string();
        kernel.sessions.themes.write().insert(session.clone(), Arc::from("dark"));
        kernel.sessions.locales.write().insert(session.clone(), Arc::from("ar"));
        kernel.record_session_page("Home", "/");
        kernel.sessions.identities.write().insert(session.clone(), super::super::identity_session::IdentityBinding::Anonymous);
        session
    }

    fn holds_viewer(kernel: &RuntimeKernel, session: &str) -> [bool; 4] {
        [
            kernel.sessions.themes.read().contains_key(session),
            kernel.sessions.locales.read().contains_key(session),
            kernel.sessions.pages.read().contains_key(session),
            kernel.sessions.identities.read().contains_key(session),
        ]
    }

    #[test]
    fn a_scratch_sessions_theme_page_and_identity_go_with_its_guard() {
        let kernel = kernel();
        let session = {
            let _scratch = kernel.enter_scratch_session();
            let session = bind_viewer(&kernel);
            assert_eq!(holds_viewer(&kernel, &session), [true; 4], "control: the scratch session bound them");
            session
        };
        assert_eq!(holds_viewer(&kernel, &session), [false; 4], "a dropped scratch session's theme, page or identity is still held");
    }

    #[test]
    fn control_a_named_sessions_theme_page_and_identity_outlive_its_guard() {
        let kernel = kernel();
        {
            let _session = kernel.enter_session("ana");
            bind_viewer(&kernel);
        }
        assert_eq!(holds_viewer(&kernel, "ana"), [true; 4]);
    }

    #[test]
    fn a_freed_sessions_theme_page_and_identity_go_with_it() {
        let kernel = kernel();
        {
            let _session = kernel.enter_session("ana");
            bind_viewer(&kernel);
        }
        kernel.free_session("ana");
        assert_eq!(holds_viewer(&kernel, "ana"), [false; 4]);
    }

    fn removed_for(kernel: &RuntimeKernel) -> Vec<Option<String>> {
        kernel.removed_rows.read().iter().map(|(owner, _)| owner.clone()).collect()
    }

    fn note_removed(kernel: &RuntimeKernel, session: &str) {
        kernel.removed_rows.write().push((Some(session.to_string()), "Row\u{1e}r1".to_string()));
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
            let _session = kernel.enter_session("ana");
            note_removed(&kernel, "ana");
        }
        assert_eq!(removed_for(&kernel), vec![Some("ana".to_string())]);
    }

    #[test]
    fn a_scratch_sessions_removed_rows_go_with_its_guard() {
        let kernel = kernel();
        {
            let _scratch = kernel.enter_scratch_session();
            let session = kernel.thread_session().expect("a scratch session is entered").to_string();
            note_removed(&kernel, &session);
            assert_eq!(removed_for(&kernel).len(), 1, "control: the scratch session noted its removed row");
        }
        assert!(removed_for(&kernel).is_empty(), "a dropped scratch session's removed rows are still held");
    }

    #[test]
    fn a_scratch_session_is_ended_once_its_guard_drops() {
        let kernel = kernel();
        let session = {
            let _scratch = kernel.enter_scratch_session();
            let session = kernel.thread_session().expect("a scratch session is entered").to_string();
            assert!(!kernel.session_ended(&session), "control: a held scratch session is live");
            session
        };
        assert!(kernel.session_ended(&session), "a dropped scratch session is not ended");
        assert!(!kernel.session_ended("scratch-x") && !kernel.session_ended("scratch-01") && !kernel.session_ended("scratch-99"), "an id this kernel never issued reads as ended");
    }

    /// `Src`'s `GO` emits `OPEN` with the payload's key; the page trait `SessionRow` and, with `program_wide`, the boot
    /// trait `Keyed` hear it `per` that key and move to `open`, so the row is not quiet.
    fn keyed_rows(program_wide: bool) -> RuntimeKernel {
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
        let schema = from_json_value(&json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{ "name": "Rows",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": traits, "pages": pages }] }))
        .unwrap();
        let kernel = kernel();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn open_row(kernel: &RuntimeKernel, session: &str, key: &str) {
        use orbital_core_base::json_value::from_json_value;
        let _session = kernel.enter_session(session);
        kernel.dispatch("Src", None, "GO", from_json_value(&serde_json::json!({ "key": key })).unwrap()).unwrap();
    }

    /// Whether `session` (`None`: the program session) holds `trait_name`'s row `row` open.
    fn holds_open(kernel: &RuntimeKernel, session: Option<&str>, trait_name: &str, row: &str) -> bool {
        let _session = session.map(|session| kernel.enter_session(session));
        kernel.get_state(trait_name, Some(row)).is_some_and(|state| state.current_state == "open")
    }

    fn entity_row(kernel: &RuntimeKernel, id: &str) -> bool {
        kernel.entity_source().find("Row", id).unwrap().is_some()
    }

    /// EXEC-DIST-9 with EXEC-STEP-1a: a program-session row whose payload-chosen key ends like `ana`'s session suffix
    /// is no instance of `ana`'s, so `ana`'s end leaves it, while `ana`'s own row goes.
    #[test]
    #[ignore = "G-ORBITAL-CORE-278: red until P-058 removes the defect"]
    fn a_program_rows_key_that_ends_like_a_session_id_survives_that_sessions_end() {
        let kernel = keyed_rows(true);
        let lookalike = format!("x{SESSION_SEPARATOR}ana");
        open_row(&kernel, "ben", &lookalike);
        open_row(&kernel, "ben", "plain");
        open_row(&kernel, "ana", "own");
        assert!(holds_open(&kernel, None, "Keyed", &lookalike) && holds_open(&kernel, None, "Keyed", "plain"), "control: ben's dispatches opened the program rows");
        assert!(holds_open(&kernel, Some("ana"), "SessionRow", "own"), "control: ana opened her own row");
        kernel.free_session("ana");
        assert!(holds_open(&kernel, None, "Keyed", "plain"), "control: an ordinary program row outlives ana's end");
        assert!(!holds_open(&kernel, Some("ana"), "SessionRow", "own"), "control: ana's own row went with her");
        assert!(holds_open(&kernel, None, "Keyed", &lookalike), "ana's end dropped a program row whose key only ends like her session id");
    }

    /// EXEC-STEP-1b with EXEC-DIST-9: a keyed row's entity row goes with the end of the only session that held an instance of it.
    #[test]
    #[ignore = "G-ORBITAL-CORE-280: red until P-058 removes the defect"]
    fn a_keyed_rows_entity_row_goes_with_the_only_session_that_held_it() {
        let kernel = keyed_rows(false);
        open_row(&kernel, "ana", "solo");
        assert!(holds_open(&kernel, Some("ana"), "SessionRow", "solo") && entity_row(&kernel, "solo"), "control: ana's row and its entity row exist");
        kernel.free_session("ana");
        assert!(!holds_open(&kernel, Some("ana"), "SessionRow", "solo"), "control: ana's instance went with her");
        assert!(!entity_row(&kernel, "solo"), "the entity row of a keyed row no session holds any more is still in the entity source");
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

    fn open_guest_for(kernel: &RuntimeKernel, opener: &str) {
        let source = Arc::new(InMemoryEntityCache::new());
        let guest_kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, source.clone() as Arc<dyn EntitySource>, Default::default()));
        let mut guest = crate::kernel::GuestSession::fresh(guest_kernel, source, None);
        guest.opener_session = Some(opener.to_string());
        kernel.guests.write().insert("guest-1".to_string(), guest);
    }

    /// EXEC-CONC-7 with EXEC-DIST-9: a guest belongs to the session that opened it, a scratch session included.
    #[test]
    #[ignore = "G-ORBITAL-CORE-280: red until P-058 removes the defect"]
    fn a_scratch_sessions_guest_goes_with_its_guard() {
        let kernel = kernel();
        {
            let _scratch = kernel.enter_scratch_session();
            let session = kernel.thread_session().expect("a scratch session is entered").to_string();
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
    #[ignore = "G-ORBITAL-CORE-280: red until P-058 removes the defect"]
    fn a_scratch_sessions_end_is_told_to_the_host() {
        let kernel = kernel();
        let freed = told_freed(&kernel);
        let session = {
            let _scratch = kernel.enter_scratch_session();
            kernel.thread_session().expect("a scratch session is entered").to_string()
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
