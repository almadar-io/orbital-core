//! What a host posts into the pool.

use super::*;

/// The viewer a host's program dispatches are booked under ([`RuntimeKernel::send_program_dispatch`]): no session is
/// named by an empty id, so they wait only on each other.
const PROGRAM_DISPATCHES: &str = "";

/// The slot a session's end answers on, and the callee the end's message carries.
fn end_session_call(session: &str) -> (Arc<super::call::CallSlot<()>>, super::call::Callee<()>) {
    let slot = Arc::new(super::call::CallSlot::new(format!("end of session {session}"), None));
    let callee = super::call::Callee::new(Arc::clone(&slot), format!("session {session}'s end never ran: its owner ended first"), format!("session {session}'s end crashed"));
    (slot, callee)
}

/// The process a host's run for `session` belongs to: the session's, else the program's.
fn host_process(session: Option<&str>) -> ProcessId {
    session.map_or(ProcessId::Program, ProcessId::viewer)
}

/// A host start's hold on a free process from the instant it was found free until its dispatch holds the process itself.
pub struct StartClaim {
    pool: Arc<OwnerPool>,
    process: ProcessId,
}

impl Drop for StartClaim {
    fn drop(&mut self) {
        {
            self.pool.procs.with(&self.process, |proc| proc.starting = proc.starting.saturating_sub(1));
            self.pool.rest(&self.process);
        }
        // Only this process's own host runs wait on its start (`runnable_at`): no other mailbox is woken.
        self.pool.wake_process(&self.process);
    }
}

/// A host call in progress on this thread ([`RuntimeKernel::host_drain`]). The rule: when the last call leaves a
/// calling-thread queue, runnable work is either told to the host's hook or, with no hook, has been run by that call.
/// No door returns the next wake, so a hook is also told when the call leaves with an earlier one.
#[must_use = "the call is in progress only while this is held"]
pub(crate) struct HostDrain<'k> {
    kernel: &'k RuntimeKernel,
    watch: Option<super::super::deadlines::WakeWatch>,
    runner: Option<Arc<dyn OwnerRunner>>,
    /// The registration is the entering thread's.
    _thread: core::marker::PhantomData<*const ()>,
}

impl Drop for HostDrain<'_> {
    fn drop(&mut self) {
        if self.kernel.sooner_untold() {
            self.kernel.wake_moved();
        }
        if let Some(queue) = self.runner.as_ref().and_then(|runner| runner.lane()) {
            if queue.watches_wake() && self.watch.as_ref().is_some_and(|was| self.kernel.wake_earlier_than(was)) {
                queue.owe_host();
            }
            queue.end_call();
        }
    }
}

/// How a host start found its process.
pub enum HostSlot {
    /// The process was busy: the start's work is posted behind what holds it.
    Posted,
    /// The process was free: the host starts the request while the claim is held.
    Free(StartClaim),
}

impl RuntimeKernel {
    /// Hand `run`, a host's answer to a keyed ask, to `owner`'s mailbox, so it runs after the message that owner has in
    /// hand and in arrival order with its others; the answer to an ask a store driver's `frame` made goes to that frame's
    /// mailbox (EXEC-STORE-4), behind the pass that asked.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn mail_completion(&self, owner: ProcessId, run: OwnerCompletion) {
        self.owner_pool().mail(owner, OwnerMessage::Completion(run));
    }

    /// Send `session`'s end to its scheduler's mailbox (EXEC-DIST-9), past the bound: an end is never refused. `false`
    /// once the host that served the kernel stopped: it ends where it is.
    pub(crate) fn send_end_session(&self, session: &str) -> bool {
        self.mail_end_session(session, None, None)
    }

    /// Send `session`'s end without waiting or draining for it: the slot says when it has run. `None` once the host that
    /// served the kernel stopped.
    pub(crate) fn post_end_session(&self, session: &str, op: Option<crate::kernel::OpId>) -> Option<Arc<super::call::CallSlot<()>>> {
        let (slot, callee) = end_session_call(session);
        self.mail_end_session(session, Some(callee), op).then_some(slot)
    }

    /// `op` is the operation of the step that asked for the end; an end no step asked for begins one.
    pub(super) fn mail_end_session(&self, session: &str, ended: Option<super::call::Callee<()>>, op: Option<crate::kernel::OpId>) -> bool {
        let pool = self.owner_pool();
        // A dispatch of the session parked on a call is dropped now, as a message to an ended owner is (P5-4).
        if ended.is_none() {
            pool.abandon_parked_of(session);
            pool.abandon_host_parks_run_for(session);
        }
        if pool.runner().is_none() {
            return false;
        }
        let to = Some(pool.session_scheduler(session));
        let context = Arc::new(super::viewer_dispatch::RunContext::at_boundary(Some(Arc::from(session))).with_op(op.or_else(|| self.root_op())));
        pool.send_past_bound(to, OwnerMessage::EndSession { session: session.to_string(), ended, if_quiet: false, context });
        true
    }

    /// Ask `session`'s own turn to look whether it is quiet (EXEC-DIST-9). `false` when it has no mailbox or no host runs
    /// one: the caller looks itself.
    pub(crate) fn send_quiet_check(&self, session: &str) -> bool {
        let pool = self.owner_pool();
        if pool.runner().is_none() {
            return false;
        }
        match pool.procs.ask_quiet(session) {
            None => false,
            Some(false) => true,
            Some(true) => {
                let to = Some(pool.session_scheduler(session));
                let context = Arc::new(super::viewer_dispatch::RunContext::at_boundary(Some(Arc::from(session))));
                pool.send_past_bound(to, OwnerMessage::EndSession { session: session.to_string(), ended: None, if_quiet: true, context });
                true
            }
        }
    }

    /// A host dropped the parked dispatch of `session` whose process hold kept the session's end queued: on the calling-thread
    /// scheduler the end runs only when a thread drains, so the host drains it now. Nothing is dropped or waited for beyond
    /// the end already asked for.
    pub fn run_session_end(&self, session: &str) {
        super::scheduler::drain_if_outside_turn(self.owner_pool(), || self.queued_session_ends(session).is_empty() && !self.session_lives.end_asked(session) && !self.owners.procs.quiet_asked(session));
    }

    /// Whether a host's raw run for `session`'s process (the program's for `None`) must wait: a host run holds the process,
    /// or earlier host work waits in its mailbox (EXEC-CONC-2).
    pub fn host_run_waits(&self, session: Option<&str>) -> bool {
        self.owner_pool().procs.with(&host_process(session), |proc| proc.host_start_waits()).unwrap_or(false)
    }

    /// Post `work`, a host's raw run for `session`'s process, to its mailbox: it runs once no host run holds the process,
    /// a resume ahead of the starts waiting there (EXEC-CONC-2).
    pub fn post_host_run(&self, session: Option<&str>, resume: bool, work: HostWork) {
        let kind = if resume { MessageKind::Resume } else { MessageKind::HostRun };
        self.post_host_message(host_process(session), resume, kind, work);
    }

    /// [`Self::post_host_run`] for any process: a row's and a store call's runs carry the program session's context.
    pub(crate) fn post_process_run(&self, process: ProcessId, work: HostWork) {
        self.post_host_message(process, false, MessageKind::HostRun, work);
    }

    /// Post `work`, a judgement of `process`'s record ([`MessageKind::Judgement`]).
    pub(crate) fn post_judgement(&self, process: ProcessId, work: HostWork) {
        self.post_host_message(process, false, MessageKind::Judgement, work);
    }

    /// Post `work`, the end of what a dropped dispatch left in `process`'s record, from whatever thread dropped it: ahead
    /// of its mail, unrecorded.
    pub(crate) fn post_resume(&self, process: ProcessId, work: HostWork) {
        let _door = self.host_drain();
        self.post_host_message(process, true, MessageKind::Resume, work);
    }

    fn post_host_message(&self, process: ProcessId, resume: bool, kind: MessageKind, work: HostWork) {
        let pool = self.owner_pool();
        let session = match &process {
            ProcessId::Session(viewer) | ProcessId::Part(viewer, _) => Some(Arc::clone(viewer)),
            _ => None,
        };
        let context = Arc::new(super::viewer_dispatch::RunContext::at_boundary(session));
        match pool.deposit(&process, OwnerMessage::HostRun { work, context, kind, origin: Origin::root() }, if resume { Deposit::Front } else { Deposit::PastBound }) {
            Ok(true) => pool.start(process),
            Ok(false) => {}
            Err(turned) => {
                let (message, why) = *turned;
                pool.turn_away(&process, message, why);
            }
        }
    }

    /// Post `answer` to `session`'s process. With no runner left to run it, it is dropped here, which answers it ended.
    pub(crate) fn post_answer(&self, session: Option<&str>, mut answer: super::viewer_dispatch::AnswerContinuation) {
        let pool = self.owner_pool();
        if pool.runner().is_none() {
            return drop(answer);
        }
        if let Some(asker) = answer.for_ask.as_ref().and_then(|ask| pool.asker_origin(ask)) {
            answer.origin.join(&asker);
        }
        let process = host_process(session);
        let context = Arc::new(super::viewer_dispatch::RunContext::at_boundary(session.map(Arc::from)));
        match pool.deposit(&process, OwnerMessage::Answer { answer: Box::new(answer), context }, Deposit::Front) {
            Ok(true) => pool.start(process),
            Ok(false) => {}
            Err(turned) => {
                let (message, why) = *turned;
                pool.turn_away(&process, message, why);
            }
        }
    }

    /// The one step a host's start takes into `session`'s process: when it holds a dispatch or a host run waits in its
    /// mailbox, the work `prepare` builds is posted behind them and `Ok(true)` answers; when it is free nothing is built
    /// and `Ok(false)` answers, the host starts the request itself as a message of the mailbox. A refusal of `prepare`
    /// posts nothing.
    pub fn host_run_or_post<E>(&self, session: Option<&str>, prepare: impl FnOnce() -> Result<HostWork, E>) -> Result<HostSlot, E> {
        let pool = self.owner_pool();
        let process = host_process(session);
        {
            let free = pool.procs.with_or_new(&process, |proc| {
                let free = !proc.host_start_waits();
                if free {
                    proc.starting += 1;
                }
                free
            });
            if free {
                return Ok(HostSlot::Free(StartClaim { pool: Arc::clone(pool), process }));
            }
        }
        let work = prepare()?;
        self.post_host_message(process, false, MessageKind::QueuedStart, work);
        Ok(HostSlot::Posted)
    }

    /// Register the host call this thread is in, held from before it posts until it has drained.
    pub(crate) fn host_drain(&self) -> HostDrain<'_> {
        self.owner_pool().host.taken();
        let runner = self.owner_pool().runner();
        let mut watch = None;
        if let Some(queue) = runner.as_ref().and_then(|runner| runner.lane()) {
            queue.enter();
            watch = queue.watches_wake().then(|| self.wake_watch());
        }
        HostDrain { kernel: self, watch, runner, _thread: core::marker::PhantomData }
    }

    /// Run the host work that is runnable now on this thread, when no scheduler thread serves this kernel's mailboxes. It
    /// waits for no ask's answer: a caller that owns a reply waits on that reply.
    pub fn settle_host_work(&self) {
        let pool = self.owner_pool();
        if !pool.threads() {
            let _ = pool.with_here_queue(|queue| queue.settle());
        }
    }

    /// Call `told` whenever the host has something to run or take: work queued that no draining thread will run, or, on
    /// scheduler threads, a turn that ran. It is called on whatever thread that happened on, inside a turn too: it only
    /// wakes the host.
    pub(crate) fn on_landed(&self, told: Arc<dyn Fn() + Send + Sync>) {
        let pool = self.owner_pool();
        pool.host.set(told);
        let _ = pool.with_here_queue(|queue| queue.tell_also(&pool.host));
    }

    /// Something waits for the host to take that no host call has told it of ([`Self::on_landed`]'s wake carries it).
    pub(crate) fn owe_host(&self) {
        let pool = self.owner_pool();
        if pool.threads() {
            return pool.host.tell_until_taken();
        }
        let _ = pool.with_here_queue(|queue| queue.owe_host());
    }

    pub(crate) fn host_told(&self) {
        let _ = self.owner_pool().with_here_queue(|queue| queue.host_told());
    }
}

impl crate::kernel::Turn<'_> {
    /// The refusal the host that is answering `process`'s ask hears when it sends to that same process: its wait on
    /// the process would be its own answer's wait (EXEC-CALL-1). Any other sender queues in the process's mailbox.
    fn refuse_wait_on_answering(&self, pool: &Arc<OwnerPool>, process: &ProcessId) -> Option<super::viewer_dispatch::ViewerReply> {
        let ask = self.answered()?.ask();
        if !pool.procs.with(process, |proc| proc.answering.contains(&ask)).unwrap_or(false) {
            return None;
        }
        let (reply, waiting) = pool.viewer_dispatches.reply_to(&pool.program);
        let why = format!("process {process:?} waits on the host's answer to its ask: a host's wait on it would wait on its own answer");
        tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?process, "owner:host-wait-on-answering-process-refused");
        reply.send(Err(crate::resumable::DispatchError::Down(super::call::Down::Refused(why))));
        Some(waiting)
    }

    /// A host-driven run (a raw `start_dispatch`) takes its process's hold when it starts and keeps it, in its
    /// continuation, until the run ends or is dropped: a second raw start into the process is refused busy, and its
    /// mailbox runs nothing else meanwhile (EXEC-CONC-1, a process runs one message at a time). A mailbox turn and a nested
    /// run take none.
    pub(crate) fn hold_host_run(&self, trait_name: &str, entity_id: Option<&str>) -> Result<Option<SessionCallTurn>, KernelError> {
        if self.mailbox().is_some_and(|mailbox| !mailbox.kind.is_host_run()) || self.inside_unit() || self.nested_here() {
            return Ok(None);
        }
        let pool = self.kernel().owner_pool();
        let ask = super::process_drive::AskId::mint();
        let process = match self.owner_index() {
            None => ProcessId::Program,
            Some(index) if index < pool.sessions => match self.thread_session().or_else(|| self.thread_asker()) {
                Some(session) => self.kernel().viewer_process(Some((trait_name, entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON))), &session),
                None => return Ok(None),
            },
            Some(_) => match entity_id {
                Some(row) => pool.row_id(trait_name, row),
                None => return Ok(None),
            },
        };
        if self.mailbox().is_none() {
            super::scheduler::drain_if_outside_turn(pool, || !pool.procs.with(&process, |proc| proc.dropped_run_waits()).unwrap_or(false));
        }
        let busy = pool.procs.with_or_new(&process, |proc| {
            if proc.held > 0 || proc.dropped_run_waits() {
                return Some((proc.answering.clone(), proc.queue.len()));
            }
            proc.hold_up();
            proc.answering.push(ask.clone());
            None
        });
        if let Some((answering, queued)) = busy {
            #[cfg(feature = "std")]
            let origin = std::backtrace::Backtrace::force_capture().to_string();
            #[cfg(not(feature = "std"))]
            let origin = "";
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?process, trait_name, answering = ?answering, queued, origin = %origin, "owner:host-run-refused-busy");
            return Err(KernelError::ProcessBusy { process: format!("{process:?}") });
        }
        let on_queue = pool.runner().and_then(|runner| runner.lane().map(|queue| queue.held()));
        Ok(Some(SessionCallTurn { pool: Arc::clone(pool), process, instance: None, holder: Some((ask, on_queue)) }))
    }

    /// A viewer's dispatch begun off the scheduler threads (P-058 P5-3, owner 2026-11-30 night, R1): sent to the mailbox
    /// of the session kernel the viewer's dispatches run on, and run there by a scheduler thread in the viewer's session,
    /// asker and detachment and in the host's per-thread state; the caller waits on the reply, from inside another
    /// process's turn too (a message to the callee's process). Answered back, refused, for a thread
    /// with no viewer, and where nothing could answer it while the thread waits: inside a store call's work or a store
    /// driver's run, or a thread running a step on the viewer's own kernel or holding that process's turn.
    pub fn send_viewer_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        self.send_viewer_dispatch_in(dispatch)
    }

    fn send_viewer_dispatch_in(&self, mut dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        let Some(viewer) = self.thread_session().or_else(|| self.thread_asker()) else { return Err(dispatch) };
        let pool = self.kernel().owner_pool();
        let own = ProcessId::viewer(&viewer);
        // A program-wide instance is stepped by its owner, as the viewer the thread context names.
        let named = match dispatch.start.name() {
            super::viewer_dispatch::DispatchNameRef::Event { trait_name, .. } | super::viewer_dispatch::DispatchNameRef::Tick { trait_name, .. } => Some(trait_name),
            _ => None,
        };
        let row = dispatch.target.as_ref().map_or(crate::process_result::RUNTIME_SINGLETON, |(_, row)| row.as_str());
        let programs = named.is_some_and(|name| self.kernel().program_wide(name) && self.kernel().owner_of_instance(name, row, Some(&viewer)) == ProcessId::Program);
        let mut to = if programs { ProcessId::Program } else { self.kernel().viewer_process(named.map(|name| (name, row)), &viewer) };
        dispatch.for_ask = self.answers_a_parked_ask().or_else(|| self.answering_for(pool, &to));
        // An event sent after a page opening or a save is heard after it: it waits its turn in the session's own mailbox.
        // The message a host's request is opened in only opens it: what it sends is the viewer's.
        let inside = self.own_mailbox().is_some_and(|mailbox| mailbox.process == own && !mailbox.kind.is_host_run());
        let behind = dispatch.for_ask.is_none() && !inside && to != own && self.answering_for(pool, &own).is_none() && pool.procs.keeps_order(&own);
        if behind {
            to = own.clone();
        }
        let saves = !behind && dispatch.start.name().saves(&self.kernel().browser_facts().saves);
        dispatch.asked_by_host = dispatch.asked_by_host.or_else(|| self.parked_asker_host());
        if dispatch.for_ask.is_none() {
            if let Some(refused) = self.refuse_wait_on_answering(pool, &to) {
                return Ok(refused);
            }
        }
        if self.waits_on_itself(&own) || self.waits_on_itself(&to) {
            return Err(dispatch);
        }
        let thread = super::viewer_dispatch::ViewerThread::of_turn(self);
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, viewer = %viewer, to = %to.spelled(), "owner:viewer-dispatch");
        let how = self.deposit_for(pool, &to);
        dispatch.join_waited(&self.origin());
        dispatch._keeps = match to == own {
            true if behind || saves || dispatch.start.name().opens_a_page() => Some(pool.procs.in_turn(&own)),
            false if saves => Some(pool.saves_beside(&own)),
            _ => None,
        };
        Ok(pool.send_dispatch(&super::viewer_dispatch::Resend { to, viewer: viewer.to_string(), thread }, dispatch, how))
    }

    /// A dispatch a host's thread begins on the program's own state with no viewer (P-058 L8): an inbound delivery, a
    /// program-session dispatch, a mount the host runs for itself. Sent to the program's mailbox and run there by a
    /// scheduler thread in the program session and the host's per-thread state, so its crossings into keyed rows are
    /// calls that park; the caller waits on the reply. Program dispatches start in the order they arrive in the mailbox,
    /// one at a time: the next waits while one runs or is parked. Answered back to run where it is where
    /// [`Self::send_viewer_dispatch`] answers back, and for a thread with a viewer, whose dispatch is that one's.
    pub fn send_program_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, Box<super::viewer_dispatch::ViewerDispatch>> {
        self.send_program_dispatch_in(dispatch)
    }

    fn send_program_dispatch_in(&self, mut dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, Box<super::viewer_dispatch::ViewerDispatch>> {
        if self.thread_session().is_some() || self.thread_asker().is_some() {
            return Err(Box::new(dispatch));
        }
        let pool = self.kernel().owner_pool();
        if pool.inside_unit_of_a_scheduler(self) {
            return Err(Box::new(dispatch));
        }
        let thread = super::viewer_dispatch::ViewerThread::of_turn(self);
        // A dispatch addressed to a keyed row is that row's (P-058 L8b): its owner's message, ordered per instance, never
        // the program's.
        let row = dispatch.target.take().filter(|(trait_name, row)| row != crate::process_result::RUNTIME_SINGLETON && self.kernel().scheduled_rows(trait_name));
        let (to, viewer) = match &row {
            Some((trait_name, row)) => (pool.row_id(trait_name, row), format!("row {trait_name}#{row}")),
            None => (ProcessId::Program, PROGRAM_DISPATCHES.to_string()),
        };
        if self.waits_on_itself(&to) {
            dispatch.target = row;
            return Err(Box::new(dispatch));
        }
        // The continuation of a sessionless dispatch is the program's, so a program ask admits a row leg's too.
        dispatch.for_ask = self.answers_a_parked_ask().or_else(|| self.answering_for(pool, &to)).or_else(|| self.answering_for(pool, &ProcessId::Program));
        dispatch.asked_by_host = dispatch.asked_by_host.or_else(|| self.parked_asker_host());
        if row.is_none() && dispatch.for_ask.is_none() {
            if let Some(refused) = self.refuse_wait_on_answering(pool, &ProcessId::Program) {
                return Ok(refused);
            }
        }
        dispatch.target = row;
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, to = %to.spelled(), "owner:program-dispatch");
        let how = self.deposit_for(pool, &to);
        dispatch.join_waited(&self.origin());
        Ok(pool.send_dispatch(&super::viewer_dispatch::Resend { to, viewer, thread }, dispatch, how))
    }

    /// A dispatch or mount a guest's host begins on this, the guest's, program (P-058): sent as
    /// [`Self::send_viewer_dispatch`] sends it, else as [`Self::send_program_dispatch`], judged by this program's owners
    /// alone. A thread running another program's owner's turn (the guest's opener's) sends it and waits. A guest that `calls_back` into its opener (opened with `program: true`) from an opener's turn that
    /// is running, not parked on a host ask, is refused: the opener's turn would wait holding the process the guest's
    /// call back needs, and a synchronous frame cannot park.
    pub fn send_guest_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch, calls_back: bool) -> Result<super::viewer_dispatch::ViewerReply, Box<super::viewer_dispatch::ViewerDispatch>> {
        if self.guest_opener_turn(calls_back).is_none() {
            return Err(Box::new(dispatch));
        }
        self.send_viewer_dispatch_in(dispatch).or_else(|dispatch| self.send_program_dispatch_in(dispatch))
    }

    /// The one door a host begins a dispatch through (P-058 step 11 W9): sent to its owner as `to` names, from a turn of
    /// another process too, and the host only waits on the reply. A dispatch nothing could answer while its poster
    /// waits (the poster's own turn holds the process it is for, EXEC-CONC-1) is answered with that refusal, never run
    /// in place.
    pub fn post_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch, to: super::viewer_dispatch::PostTo) -> super::viewer_dispatch::ViewerReply {
        use super::viewer_dispatch::{PostTo, ViewerReply};
        let sent = match to {
            PostTo::Viewer => self.send_viewer_dispatch(dispatch).or_else(|dispatch| self.send_program_dispatch(dispatch)),
            PostTo::Program => self.send_program_dispatch(dispatch),
            PostTo::Guest { calls_back } => self.send_guest_dispatch(dispatch, calls_back),
        };
        sent.unwrap_or_else(|dispatch| {
            drop(dispatch);
            ViewerReply::answered(Err(Self::refused_post().into()))
        })
    }

    /// The refusal of a dispatch posted from a thread that waits on itself (EXEC-CONC-14).
    pub(in crate::kernel) fn refused_post() -> KernelError {
        KernelError::SelfWait("a dispatch was posted from a turn that holds the process it is for, or from a store call, or by a viewer's thread to the program, or by a guest's opener into a guest that calls back: nothing could answer it while its poster waits, and a synchronous frame cannot park (EXEC-CONC-14)".to_string())
    }

    /// Where this turn's post to `to` goes: a queued start's post to its own process is the rest of the message in hand.
    pub(super) fn deposit_for(&self, pool: &OwnerPool, to: &ProcessId) -> Deposit {
        match self.mailbox() {
            Some(mailbox) if mailbox.kind == MessageKind::QueuedStart && mailbox.pool == pool.id() && &mailbox.process == to => Deposit::Front,
            _ => Deposit::Bounded,
        }
    }

    /// Whether a dispatch for process `to` posted from this thread could never be answered while the thread waits for it:
    /// the thread works on the store seam, runs a step at `to`'s place, or runs `to`'s own message.
    pub(super) fn waits_on_itself(&self, to: &ProcessId) -> bool {
        let pool = self.kernel().owner_pool();
        // A unit on the seam this thread is running now (a store driver's run): not the seam a deferred asker's context
        // names, which is its identity (EXEC-IDENTITY-1).
        (self.on_seam() && self.inside_unit())
            || pool.inside_unit_of(self, pool.place_of(to))
            // A host-run message is a host's raw start that waited in the mailbox: what it posts is sent behind it, as a raw
            // start's is (EXEC-CONC-2).
            || self.mailbox().is_some_and(|mailbox| !mailbox.kind.is_host_run() && mailbox.pool == pool.id() && &mailbox.process == to)
    }

    /// The host answer this turn runs under, when it answers an ask `process` waits on: a parked turn's, or a raw run's its
    /// host holds here.
    pub(super) fn answering_for(&self, pool: &Arc<OwnerPool>, process: &ProcessId) -> Option<super::process_drive::AskId> {
        let ask = self.answered()?.ask();
        pool.procs.with(process, |proc| proc.answering.contains(&ask)).unwrap_or(false).then_some(ask)
    }

    /// The host answer this turn runs under, when it answers an ask of a turn parked on this pool (P-058 W19b): what it
    /// posts is sent, never run here, and the asking process admits it beside the parked turn.
    pub(super) fn answers_a_parked_ask(&self) -> Option<super::process_drive::AskId> {
        self.answered().filter(|answering| answering.parked() && answering.pool() == Some(self.kernel().owners.id())).map(super::process_drive::Answering::ask)
    }

    /// The host flight of the parked turn whose ask this turn answers.
    pub(super) fn parked_asker_host(&self) -> Option<u64> {
        self.answered().filter(|answering| answering.parked() && answering.pool() == Some(self.kernel().owners.id())).and_then(super::process_drive::Answering::host)
    }

    /// Whether this turn runs another program's owner's turn, or answers an ask of one parked: `None` for a guest that
    /// calls back from an opener's turn that is running, which would wait holding the process the guest's call back needs.
    /// A turn parked on a host ask holds nothing the guest's call back needs.
    pub(super) fn guest_opener_turn(&self, calls_back: bool) -> Option<bool> {
        let me = self.kernel().owners.id();
        let answering = self.answered().filter(|answering| answering.pool().is_some_and(|pool| pool != me));
        let in_opener = answering.is_some() || self.mailbox().is_some_and(|mailbox| mailbox.pool != me);
        let running = in_opener && !answering.is_some_and(|answering| answering.parked());
        if running && calls_back {
            return None;
        }
        Some(in_opener)
    }

    /// This kernel when [`Self::serve_here`] serves it and a host's entry may be sent to its mailbox.
    pub(in crate::kernel) fn here_program(&self) -> Option<Arc<RuntimeKernel>> {
        if self.owner_index().is_some() {
            return None;
        }
        let runner = self.kernel().owner_runner.read().clone()?;
        let here: Arc<dyn OwnerRunner> = self.kernel().here_runner.get()?;
        if !std::sync::Weak::ptr_eq(&runner, &Arc::downgrade(&here)) {
            return None;
        }
        self.kernel().self_ref.read().clone()?.upgrade()
    }

    /// This kernel when a host's own threads serve its owners ([`Self::serve_owners`]) and a host's entry may be sent to
    /// its Program mailbox, the reply waited on.
    pub(in crate::kernel) fn host_served_program(&self) -> Option<Arc<RuntimeKernel>> {
        if self.owner_index().is_some() || self.kernel().owner_runner.read().is_none() {
            return None;
        }
        self.kernel().self_ref.read().clone()?.upgrade()
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::Receiver;

    fn served() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), crate::support::config());
        let program = serde_json::json!({ "name": "door", "typeContractVersion": 1, "orbitals": [{
            "name": "Door",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Pulse", "linkedEntity": "Beat",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        kernel.serve_here();
        kernel
    }

    fn told(kernel: &RuntimeKernel) -> Arc<AtomicUsize> {
        let tells = Arc::new(AtomicUsize::new(0));
        let into = Arc::clone(&tells);
        kernel.on_landed(Arc::new(move || {
            into.fetch_add(1, Ordering::SeqCst);
        }));
        tells
    }

    fn enqueue(kernel: &RuntimeKernel) -> Receiver<()> {
        let (ran, done) = std::sync::mpsc::channel();
        kernel.post_host_run(None, false, Box::new(move |_| {
            let _ = ran.send(());
        }));
        done
    }

    #[test]
    fn a_door_that_enqueues_after_its_last_settle_leaves_nothing_runnable_untold() {
        let kernel = served();
        let tells = told(&kernel);
        let door = kernel.host_drain();
        kernel.settle_host_work();
        let done = enqueue(&kernel);
        assert_eq!(tells.load(Ordering::SeqCst), 0);
        drop(door);
        assert_eq!(tells.load(Ordering::SeqCst), 1);
        assert!(done.try_recv().is_err(), "a hooked host drains, not the leaving door");
    }

    #[test]
    fn a_hookless_hosts_door_drains_what_it_enqueued_before_it_returns() {
        let kernel = served();
        let door = kernel.host_drain();
        kernel.settle_host_work();
        let own = enqueue(&kernel);
        assert!(own.try_recv().is_err(), "a send only enqueues");
        drop(door);
        assert_eq!(own.try_recv(), Ok(()));
    }

    #[test]
    fn control_a_door_that_enqueued_nothing_tells_nobody() {
        let kernel = served();
        let tells = told(&kernel);
        drop(kernel.host_drain());
        assert_eq!(tells.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_earlier_wake_armed_off_the_host_thread_tells_the_host() {
        let kernel = served();
        let tells = told(&kernel);
        let at = kernel.clock_now() + 60_000.0;
        kernel.arm_event(None, "first", "Pulse", "GO", at).unwrap();
        assert_eq!(tells.load(Ordering::SeqCst), 1);
    }

    // No door returns the next wake, so one armed inside a host call is told as the call leaves.
    #[test]
    fn control_a_wake_armed_in_a_host_call_is_told_once_at_its_end_and_a_later_one_not_at_all() {
        let kernel = served();
        let tells = told(&kernel);
        let now = kernel.clock_now();
        {
            let _door = kernel.host_drain();
            kernel.arm_event(None, "first", "Pulse", "GO", now + 60_000.0).unwrap();
            assert_eq!(tells.load(Ordering::SeqCst), 0, "nothing is told while the call is in progress");
        }
        assert_eq!(tells.load(Ordering::SeqCst), 1);
        kernel.arm_event(None, "later", "Pulse", "GO", now + 120_000.0).unwrap();
        assert_eq!(tells.load(Ordering::SeqCst), 1, "a later instant moves no wake earlier");
    }
}
