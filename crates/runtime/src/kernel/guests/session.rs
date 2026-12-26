//! A guest session's lifetime, its owner and the turns posted to it.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;

impl GuestSession {
    /// Why `caller`'s session may not reach this guest by `name`; `None` when it opened it (EXEC-CONC-7).
    pub(in crate::kernel) fn opener_refusal(&self, caller: Option<&str>, name: &str) -> Option<String> {
        (caller != self.opener_session.as_deref()).then(|| format!("guest '{name}' belongs to the session that opened it (EXEC-CONC-7)"))
    }
}

/// A guest unlinked from its opener ends as a process (EXEC-CONC-7): its reply waits, its clock, and the sockets it opened
/// and still holds, closed through `host`, the opener's kernel's host. Every path that drops a guest kernel calls this.
pub(in crate::kernel) fn end_guest_process(name: &str, guest: &GuestSession, host: Option<Arc<dyn super::SessionPending>>) {
    guest.kernel.end_reply_waits(name);
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    guest.kernel.stop_clock();
    #[cfg(feature = "wire-drivers")]
    guest.kernel.tls.end_program(host);
    #[cfg(not(feature = "wire-drivers"))]
    drop(host);
}

pub(super) fn guest_failed(refused: AgentPortFailure) -> crate::effects::executor::SubstrateFailure {
    crate::effects::executor::SubstrateFailure { message: refused.error, errors: refused.errors }
}

impl RuntimeKernel {
    /// Whether an opener's `program/open` built this kernel, however it is hosted and scheduled.
    pub fn is_guest(&self) -> bool {
        self.settings.ends_with_opener.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(in crate::kernel) fn mark_guest(&self) {
        self.settings.ends_with_opener.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A hosted guest no scheduler threads or host runner serve is served by its opener's scheduler, as a host-less one is
/// (EXEC-CONC-7): a queue of its own has no thread while the opener's thread waits on the guest.
pub(super) fn serve_hosted_by_opener(guest: &Arc<RuntimeKernel>, opener: &RuntimeKernel, name: &str) -> Result<(), crate::kernel::KernelError> {
    let own = guest.owner_pool().guest_name.read().is_none() && guest.program_turn().here_program().is_some();
    match own {
        true => guest.serve_as_guest_of(opener, name),
        false => Ok(()),
    }
}

/// Run `work` as a message of the process that owns it: the client session `session`'s, else the program's (EXEC-CONC-7).
pub(in crate::kernel) fn in_owner(kernel: &Arc<RuntimeKernel>, session: Option<&str>, work: impl for<'k> FnOnce(&crate::kernel::Turn<'k>) + Send + 'static) {
    kernel.post_host_run(session, false, Box::new(work));
}

/// Run `work` as a message of the guest's program process (EXEC-CONC-7): what reads the guest's state to decide, and
/// every write of it, happens in such a turn, never in its opener's.
pub(super) fn in_guest(guest: &Arc<RuntimeKernel>, work: impl for<'k> FnOnce(&crate::kernel::Turn<'k>) + Send + 'static) {
    in_owner(guest, None, work)
}

/// `done`, answered as unanswered if it is dropped uncalled, as a posted host run that never runs drops it.
pub(in crate::kernel) fn owed(done: super::guest_hosting::GuestLegDone) -> super::guest_hosting::GuestLegDone {
    let owed = Owed(Some(done));
    Box::new(move |answered| owed.answer(answered))
}

impl Owed {
    fn answer(mut self, answered: Result<Value, crate::effects::executor::SubstrateFailure>) {
        if let Some(done) = self.0.take() {
            done(answered);
        }
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() {
            done(Err(crate::resumable::GuestWorkOnce::unanswered()));
        }
    }
}

/// One dispatch `start` begins in the guest `turn` steps, for the tab `viewer` (the program when none), posted to the
/// guest's process.
pub(super) fn post_to_guest(
    turn: &crate::kernel::Turn<'_>,
    viewer: Option<&str>,
    target: Option<(&str, &str)>,
    start: DispatchStart,
    scope: Option<Arc<dyn AskScope>>,
    locale: Option<&str>,
) -> ViewerReply {
    let mut dispatch = ViewerDispatch::new(viewer.map(str::to_string), None, start).in_locale(locale);
    if let Some((trait_name, row)) = target {
        dispatch = dispatch.addressed_to(trait_name, row);
    }
    if let Some(scope) = scope {
        dispatch = dispatch.answered_by(scope);
    }
    turn.post_dispatch(dispatch, PostTo::Guest { calls_back: false })
}

impl RuntimeKernel {
    /// The kernel the open guest `handle` runs on, for a host or test that sends it messages of its own.
    pub fn guest_kernel(&self, handle: &str) -> Option<Arc<RuntimeKernel>> {
        self.guests.read().get(handle).map(|session| Arc::clone(&session.kernel))
    }
}

impl crate::kernel::Turn<'_> {
    /// The guest `handle` names, or the failure naming it.
    pub(in crate::kernel) fn guest(&self, handle: &Value, op: &str) -> Result<GuestSession, AgentPortFailure> {
        let name = guest_handle(handle, op)?;
        let session = self
            .kernel().guests
            .read()
            .get(name)
            .cloned()
            .ok_or_else(|| {
                guest_refusal(
                    orbital_core_base::os::OsErrorKind::Closed,
                    format!("{op}: no open guest '{name}' (it was never opened or is closed)"),
                )
            })?;
        if let Some(refused) = session.opener_refusal(self.thread_session().as_deref(), name) {
            return Err(guest_refusal(orbital_core_base::os::OsErrorKind::Denied, format!("{op}: {refused}")));
        }
        Ok(session)
    }

    /// The grants the calling orbital holds, after checking they let it give a guest its own lane or host ports.
    pub(super) fn may_spawn_guest(&self, op: &str) -> Result<OsGrants, AgentPortFailure> {
        let (asker, _) = self.caller_position();
        let held = self
            .kernel().program()
            .os_grants
            .for_orbital(asker.as_deref())
            .clone();
        if !held.kernel_allows(KernelKind::Spawn, None) {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                format!(
                    "{op}: no kernel guest grant covers it (asked from orbital {}, trait {})",
                    asker.as_deref().unwrap_or("none"),
                    self.caller_position().1
                ),
            ));
        }
        Ok(held)
    }

    /// `program/open program options`: register the program in a guest kernel, mount its boot traits and its routed page and answer
    /// `{ guest, states, rendered, emitted, outcomes }`.
    /// A guest with no host of its own has no clock of its own: its work runs on the asking step's stamp (EXEC-CONC-7).
    pub(super) fn guest_now(&self, hosted: bool) -> Option<f64> {
        if hosted {
            return None;
        }
        *self.scratch().dispatch_now.read()
    }

    /// Unkeyed guest work the asking turn parks on (EXEC-CONC-2): `work` only posts, and answers once what it posted
    /// lands, with no thread waiting on it.
    pub(super) fn guest_work(&self, op: &'static str, args: &[Value], work: crate::resumable::GuestWorkLaterFn) -> Result<Value, AgentPortFailure> {
        self.step_io()
            .guest_work_at(op, crate::resumable::GuestWorkOnce::later(work), args.to_vec(), None, None)
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure {
                error: refused.message,
                errors: refused.errors,
            })
    }

    /// The kernel the guest `handle` runs on; `None` once it has ended.
    pub fn guest_kernel(&self, handle: &str) -> Option<Arc<RuntimeKernel>> {
        self.kernel().guests.read().get(handle).map(|guest| Arc::clone(&guest.kernel))
    }

    /// The process a guest opened by the running step belongs to: the viewer session's, else the keyed row's, else the program.
    pub(super) fn guest_owner(&self) -> super::dispatch_scope::ProcessId {
        use super::dispatch_scope::{table_key, ProcessId};
        let session = self.thread_session();
        if session.is_some() {
            return table_key(session.as_deref()).map_or(ProcessId::Program, |key| ProcessId::from(&key));
        }
        let site = self.scratch().step_site.read().clone();
        let frame = self.scratch().step_frame.read().clone();
        match (site, frame) {
            (Some((trait_name, _)), Some(row)) => match self.row_process(&trait_name, &row) {
                Some(row_key @ ProcessId::Row(..)) => row_key,
                _ => ProcessId::Program,
            },
            _ => ProcessId::Program,
        }
    }

    /// `program/close guest`: end the guest; `{ closed: true }`.
    pub(in crate::kernel) fn close_guest(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let handle = args
            .first()
            .ok_or_else(|| failure("program/close: name the guest to close"))?;
        let opened = self.guest(handle, "program/close")?;
        if let Value::String(name) = handle {
            self.kernel().session_lives.unlink_guest(&opened.owner, name.as_str());
            let closed = self.kernel().guests.write().remove(name.as_str());
            if let Some(closed) = &closed {
                #[cfg(feature = "wire-drivers")]
                let host = self.kernel().tls.host_handle();
                #[cfg(not(feature = "wire-drivers"))]
                let host = None;
                end_guest_process(name.as_str(), closed, host);
            }
            drop(closed);
        }
        self.kernel().settle_memory();
        let mut answer = ValueMap::default();
        answer.insert("closed".into(), Value::Bool(true));
        Ok(Value::object(answer))
    }

    /// `program/self { mounted: true, guest }`: the guest's mounted orbital, answered by the guest's own kernel from the
    /// page its route mount opened (EXEC-DIST-15).
    pub(in crate::kernel) fn mounted_of_guest(&self, handle: &Value) -> Result<Value, AgentPortFailure> {
        let guest = self.guest(handle, "program/self")?.kernel;
        self.guest_work(
            "program/self",
            std::slice::from_ref(handle),
            Box::new(move |done| {
                let done = owed(done);
                in_guest(&guest, move |turn| done(turn.mounted_tree().map_err(|refused| guest_failed(AgentPortFailure::plain(refused)))));
            }),
        )
    }

    /// `program/self { guest }`: the program the guest was opened from, as its kernel registered it, so an opener reads
    /// it by handle instead of holding a copy.
    pub(in crate::kernel) fn program_of_guest(&self, handle: &Value) -> Result<Value, AgentPortFailure> {
        let held = self.guest(handle, "program/self")?.kernel.program();
        let mut programs = held.schemas.iter();
        match (programs.next(), programs.next()) {
            (Some((key, program)), None) => held
                .program_value(key, program)
                .map_err(|e| AgentPortFailure::plain(format!("program/self: the guest's program does not serialize: {e}"))),
            _ => Err(AgentPortFailure::plain(format!("program/self: the guest holds {} programs, not one", held.schemas.len()))),
        }
    }
}

#[cfg(test)]
impl GuestSession {
    /// A session over `kernel` and its rows `source`, answered under `grants`, with no arenas handed over.
    pub(crate) fn fresh(
        kernel: Arc<RuntimeKernel>,
        source: Arc<InMemoryEntityCache>,
        grants: Option<OsGrants>,
    ) -> Self {
        Self::new(GuestSessionParts {
            kernel,
            source: Some(source),
            host: None,
            grants,
            opener_session: None,
            owner: super::dispatch_scope::ProcessId::Program,
            split: false,
            own_stream_only: false,
            lazy: Arc::new(GuestLazy::new(
                LazyFrom::None,
                GuestPrepare {
                    mock: false,
                    apply_grants: false,
                    keep_declared: false,
                    live: false,
                    opener_held: None,
                    opener_egress: None,
                    granted: None,
                    withhold: Vec::new(),
                },
            )),
            arenas: Vec::new(),
            route: GuestRoute::default(),
            log_tags: None,
            client: None,
        })
    }
}
