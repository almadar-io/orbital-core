//! Which traits each client has mounted (EXEC-TICK-4): the set a server-role kernel runs mount-scoped ticks for. A
//! client's entries leave when it unmounts them, when the host releases the client, and when its session is freed
//! (EXEC-DIST-9). A browser's kernel holds its one client here too; its enter/leave record (`EmbeddedKernel::enter`) emits
//! the `$UNMOUNT` legs the server's ledger consumes.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// The `(orbital, trait)` pairs one process has mounted; a process that holds none has no part.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct ProcessMounts(BTreeSet<(String, String)>);

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct MountLedger {
    parts: BTreeMap<SessionKey, ProcessMounts>,
    /// Per session, the `(trait, row)`s its page's `$MOUNT .. per` lines named: the rows it has open (EXEC-DIST-9).
    open: BTreeMap<SessionKey, BTreeSet<(String, String)>>,
}


impl MountLedger {
    /// Whether `process` holds a trait it did not hold before.
    pub(super) fn mount(
        &mut self,
        process: &SessionKey,
        orbital: &str,
        traits: impl IntoIterator<Item = String>,
    ) -> bool {
        let held = &mut self.parts.entry(process.clone()).or_default().0;
        let before = held.len();
        held.extend(traits.into_iter().map(|t| (orbital.to_string(), t)));
        let gained = held.len() > before;
        if held.is_empty() {
            self.parts.remove(process);
        }
        gained
    }

    pub(super) fn unmount(
        &mut self,
        process: &SessionKey,
        orbital: &str,
        traits: impl IntoIterator<Item = String>,
    ) {
        let traits: Vec<String> = traits.into_iter().collect();
        if let Some(open) = self.open.get_mut(process) {
            open.retain(|(t, _)| !traits.contains(t));
        }
        let Some(held) = self.parts.get_mut(process) else {

            return;
        };
        for t in traits {
            held.0.remove(&(orbital.to_string(), t));
        }
        if held.0.is_empty() {
            self.parts.remove(process);
        }
    }

    pub(super) fn release(&mut self, process: &SessionKey) {
        self.parts.remove(process);
        self.open.remove(process);
    }

    fn lists(&self, process: &SessionKey, trait_name: &str, row: &str) -> bool {
        self.open.get(process).is_some_and(|open| open.iter().any(|(t, r)| t == trait_name && r == row))
    }

    /// What `process` has mounted.
    #[cfg(test)]
    pub(super) fn held_for(&self, process: &SessionKey) -> usize {
        self.parts.get(process).map_or(0, |held| held.0.len())
    }

    pub(super) fn client_count(&self) -> usize {
        self.parts.len()
    }

    pub(super) fn mounted_count(&self) -> usize {
        self.parts.values().map(|held| held.0.len()).sum()
    }

    /// Whether `process` has mounted anything: a client that has not has told the kernel nothing of its page.
    pub(super) fn knows_page_of(&self, process: &SessionKey) -> bool {
        self.parts.contains_key(process)
    }

    /// Whether `process` has `trait_name` mounted.
    pub(super) fn mounted_by(&self, process: &SessionKey, trait_name: &str) -> bool {
        self.parts.get(process).is_some_and(|held| held.0.iter().any(|(_, t)| t == trait_name))
    }

    pub(super) fn holds(&self, trait_name: &str) -> bool {
        self.parts
            .values()
            .any(|held| held.0.iter().any(|(_, t)| t == trait_name))
    }
}

impl crate::kernel::Turn<'_> {
    /// The client's mount ledger follows its requests (EXEC-TICK-4): a request that mounts
    /// ([`RuntimeKernel::request_mounts`]) mounts the traits it names for the client, and with a mount batch every trait
    /// of the page its route opens for the viewer of this turn's session (EXEC-SEED-8), each under its owning orbital, as
    /// the client's kernel holds them. A request naming no client is no client's mount (the host's own boot mount). It is
    /// recorded once the request is admitted and judged, so a refused request leaves no entry.
    pub fn record_request_mount(&self, orbital: &str, request: &crate::effects::response::EventRequest) {
        let Some(client) = request.client_id.as_deref() else {
            return;
        };
        if !RuntimeKernel::request_mounts(request) {
            return;
        }
        let traits: Vec<String> = match request.mount_batch() {
            Some(seeds) => seeds.iter().map(|seed| seed.r#trait.clone()).collect(),
            None => request.target_trait.iter().cloned().collect(),
        };
        if let Some(page) = request.mount_batch().and_then(|_| self.page_of_mount(request)) {
            for (name, owner) in page.orbital_by_trait {
                self.kernel().mount_client(client, &owner, [name]);
            }
        }
        self.kernel().mount_client(client, orbital, traits);
    }
}

impl RuntimeKernel {
    /// `client`'s page mount named `trait_name`'s row `row` by the trait's `$MOUNT .. per` line: the page has it open
    /// until it leaves or the session ends.
    pub(super) fn note_open(&self, client: &str, trait_name: &str, row: &str) {
        if !self.a_shown_row(trait_name, row) || self.session_ended(client) {
            return;
        }
        let Some(process) = table_key(Some(client)) else { return };
        self.mount_ledger.write().open.entry(process).or_default().insert((trait_name.to_string(), row.to_string()));
    }

    #[cfg(test)]
    pub(crate) fn note_open_for_test(&self, client: &str, trait_name: &str, row: &str) {
        self.note_open(client, trait_name, row);
    }

    /// `process` opens a page by its route: what that mount's lines name replaces the rows it had open.
    pub(super) fn forget_open(&self, process: &SessionKey) {
        self.mount_ledger.write().open.remove(process);
    }

    /// Whether `viewer`'s page has `trait_name`'s row `row` open.
    pub(super) fn shows_row(&self, viewer: &str, trait_name: &str, row: &str) -> bool {
        table_key(Some(viewer)).is_some_and(|process| self.mount_ledger.read().lists(&process, trait_name, row))
    }

    /// The viewers who have `trait_name`'s row `row` open.
    pub(super) fn watchers_of(&self, trait_name: &str, row: &str) -> Vec<std::sync::Arc<str>> {
        let open: Vec<std::sync::Arc<str>> = {
            let ledger = self.mount_ledger.read();
            ledger
                .open
                .keys()
                .filter(|process| ledger.lists(process, trait_name, row) && ledger.mounted_by(process, trait_name))
                .filter_map(|process| process.viewer_arc().cloned())
                .collect()
        };
        // Asked with the ledger unlocked: a session's end writes the ledger.
        open.into_iter().filter(|viewer| !self.session_ended(viewer)).collect()
    }

    /// `client` has mounted `traits` of `orbital`: their mount-scoped ticks run while any client holds them, so the next
    /// wake may come earlier.
    pub fn mount_client<I, S>(&self, client: &str, orbital: &str, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        if let Some(process) = table_key(Some(client)) {
            let gained = self.mount_ledger.write().mount(&process, orbital, traits.into_iter().map(Into::into));
            if gained {
                self.ticks_may_run_sooner();
            }
        }
    }

    /// Whether `request` mounts (EXEC-TICK-6): a mount batch ([`EventRequest::mount_batch`], an empty one included), or a
    /// lone lifecycle event. The one test the mount ledger records by and session admission sets a session up by
    /// (EXEC-DIST-19).
    ///
    /// [`EventRequest::mount_batch`]: crate::effects::response::EventRequest::mount_batch
    pub fn request_mounts(request: &crate::effects::response::EventRequest) -> bool {
        request.mount_batch().is_some() || crate::effects::response::LifecycleEvent::parse(&request.event).is_some()
    }

    /// `client` has unmounted `traits` of `orbital`.
    pub fn unmount_client<I, S>(&self, client: &str, orbital: &str, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        if let Some(process) = table_key(Some(client)) {
            self.mount_ledger.write().unmount(&process, orbital, traits.into_iter().map(Into::into));
            self.forget_unrun_phases();
        }
    }

    /// `$UNMOUNT` (EXEC-TICK-6): releases, for its client, the traits the request names in `unmount`, and dispatches
    /// nothing; one naming none is refused by name. `None` for any other request. Every server-role host answers an
    /// `$UNMOUNT` here, before it admits the request.
    pub fn release_request(&self, orbital: &str, request: &crate::effects::response::EventRequest) -> Option<crate::effects::response::EventResponse> {
        use crate::effects::response::EventResponse;
        if request.event != orbital_core_base::bus_event::UNMOUNT_EVENT {
            return None;
        }
        let Some(traits) = request.unmount.clone() else {
            return Some(EventResponse::error("an `$UNMOUNT` names the traits it releases in `unmount`"));
        };
        if let Some(client) = request.client_id.as_deref() {
            self.unmount_client(client, orbital, traits);
        }
        Some(EventResponse::success(""))
    }

    /// `client` is gone: everything it had mounted is released.
    pub fn release_client(&self, client: &str) {
        if let Some(process) = table_key(Some(client)) {
            self.mount_ledger.write().release(&process);
            self.forget_unrun_phases();
        }
    }

    /// A guest's viewed page, held by the program session its mount steps in: replaces what that session held.
    pub(crate) fn view_program_page(&self, by_orbital: BTreeMap<String, Vec<String>>) {
        self.mount_ledger.write().release(&SessionKey::Program);
        self.forget_unrun_phases();
        let mut gained = false;
        {
            let mut ledger = self.mount_ledger.write();
            for (orbital, traits) in by_orbital {
                gained |= ledger.mount(&SessionKey::Program, &orbital, traits);
            }
        }
        if gained {
            self.ticks_may_run_sooner();
        }
    }

    /// The live sessions whose process a tick of the session-placed `trait_name` is (owner ruling Q2): those holding it
    /// mounted now, so with none the tick steps nothing. `None` when the tick is no session's: a program-wide, keyed or
    /// endpoint-mounted trait, a trait no page lists, or a browser's one-page kernel.
    pub(super) fn tick_sessions(&self, trait_name: &str) -> Option<Vec<SessionKey>> {
        if self.effect_executor.environment().is_client() || !self.lives_with_its_page(trait_name) {
            return None;
        }
        let mut sessions: Vec<SessionKey> = self
            .mount_ledger
            .read()
            .parts
            .iter()
            .filter(|(_, held)| held.0.iter().any(|(_, t)| t == trait_name))
            .map(|(process, _)| process.clone())
            .collect();
        sessions.retain(|session| session.viewer_id().is_none_or(|viewer| !self.session_ended(viewer)));
        Some(sessions)
    }

    /// Whether `trait_name` is placed on route pages only and each session has its own: its instance lives as long as the
    /// visit to its page.
    pub(super) fn lives_with_its_page(&self, trait_name: &str) -> bool {
        !self.endpoint_mounted(trait_name) && self.program().page_listed_traits.contains(trait_name) && self.owner_class(trait_name) == super::owners::OwnerClass::Session
    }

    /// Whether some client has `trait_name` mounted.
    pub fn trait_mounted(&self, trait_name: &str) -> bool {
        self.mount_ledger.read().holds(trait_name)
    }

    /// Whether `trait_name` is listed on, or embedded by a trait listed on, a protocol endpoint page (`boot`, `http`,
    /// `stdio`): the kernel mounts it when the program starts, with no viewer, for the program's life (EXEC-ENDPOINT-3).
    pub fn endpoint_mounted(&self, trait_name: &str) -> bool {
        self.program().endpoint_mounted_traits.contains(trait_name)
    }

    /// Whether `tick` of `trait_name` fires on this kernel's clock (EXEC-TICK-6): a `[background]` tick always; any other
    /// while a client holds its trait or while the trait is endpoint-mounted ([`Self::endpoint_mounted`]). A browser's
    /// kernel runs the ticks a browser fires (EXEC-TICK-3) of the traits its page holds.
    pub fn tick_runs(&self, trait_name: &str, tick: &str) -> bool {
        if self.fired_by_other_half(trait_name) {
            return false;
        }
        if self.effect_executor.environment().is_client() {
            return self.trait_mounted(trait_name) && (self.is_armed_tick(tick) || self.browser_fires_tick(trait_name, tick));
        }
        self.is_armed_tick(tick)
            || self.tick_of(trait_name, tick).is_some_and(|t| t.background)
            || self.trait_mounted(trait_name)
            || self.endpoint_mounted(trait_name)
    }

    /// Whether this kernel runs `tick` of `trait_name` when it is posted: a tick it fires itself ([`Self::tick_runs`]), or
    /// the write leg of one a browser fired ([`Self::judged_where_fired`]).
    pub fn runs_posted_tick(&self, trait_name: &str, tick: &str) -> bool {
        self.tick_runs(trait_name, tick) || self.judged_where_fired(trait_name, tick)
    }

    /// Whether a client's leg of `tick` carries the write of a firing the browser's kernel has judged (EXEC-TICK-3): this
    /// kernel keeps the browser's rows ([`ProgramHalves::Store`]) and a browser fires the tick. The mount, state, wait,
    /// guard and instant were judged once, there; a serving kernel judges every leg itself.
    ///
    /// [`ProgramHalves::Store`]: crate::config::ProgramHalves::Store
    pub(crate) fn judged_where_fired(&self, trait_name: &str, tick: &str) -> bool {
        self.config.halves == crate::config::ProgramHalves::Store && self.browser_fires_tick(trait_name, tick)
    }

    /// Whether this client's kernel has a server that runs the other half of the program.
    pub(crate) fn server_runs_a_half(&self) -> bool {
        self.config.halves == crate::config::ProgramHalves::Split
    }

    /// Whether the other kernel of a split program fires `trait_name`'s ticks (EXEC-TICK-3, [`ProgramHalves::Split`]): a
    /// server's browser fires those of the traits a browser runs, and a browser's server fires every other trait's.
    ///
    /// [`ProgramHalves::Split`]: crate::config::ProgramHalves::Split
    fn fired_by_other_half(&self, trait_name: &str) -> bool {
        if self.config.halves == crate::config::ProgramHalves::Whole {
            return false;
        }
        let browser_run = self.browser_placed(trait_name);
        if self.effect_executor.environment().is_client() {
            !browser_run
        } else {
            browser_run && !self.runs_client_traits()
        }
    }
}
