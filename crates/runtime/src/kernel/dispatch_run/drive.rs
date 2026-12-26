//! Driving a run, and the seeds a store driver answers.

use super::*;
use crate::kernel::owners::ChildWait;
use crate::kernel::dispatch_run::{OwnAnswer, OwnAt, OwnLeg, OwnNext, OwnStart};
use crate::kernel::viewer_dispatch::DispatchStart;

/// What a posted entry's work enters before it runs: the program it was posted to and its poster's dispatch stamp.
pub(in crate::kernel) struct EntryPrologue {
    program: Arc<RuntimeKernel>,
    asked_at: Option<f64>,
}

impl EntryPrologue {
    pub(in crate::kernel) fn enter<R>(self, turn: &crate::kernel::Turn<'_>, work: impl for<'t> FnOnce(&crate::kernel::Turn<'t>) -> R) -> R {
        let entered = turn.on(&self.program);
        let _stamp = self.asked_at.map(|now| entered.hold_stamp(now));
        work(&entered)
    }
}

enum OwnDriven {
    Replay,
    Park(Vec<PendingRequest>),
    Ended,
}

/// A host's entry as [`crate::kernel::Turn::post_entry`] left it: sent to the program's mailbox, or refused because
/// nothing could answer it while its poster waits (EXEC-CONC-14).
pub(in crate::kernel) enum Entry {
    Sent { reply: crate::kernel::viewer_dispatch::ViewerReply, program: Arc<RuntimeKernel>, here: bool },
    Refused(KernelError),
}

impl RuntimeKernel {
    pub(in crate::kernel) fn kernel_error(error: DispatchError) -> KernelError {
        error.into_kernel()
    }



    fn runs_children(c: &DispatchContinuation) -> bool {
        c.store.is_none() && !c.children.is_empty()
    }


    /// A child kept, finished, until its earlier siblings have given their outcomes: no child run is isolated else.
    fn finished_child(c: &DispatchContinuation) -> bool {
        c.run.isolated && c.store.is_none() && c.children.is_empty()
    }

    /// Whether driving `c` now goes on: the store call or the call to another owner it is parked on has its reply; a run
    /// of children (EXEC-CONC-1a) goes on once any child does; a finished child never does.
    pub(crate) fn parked_reply_ready(c: &DispatchContinuation) -> bool {
        if Self::finished_child(c) {
            return false;
        }
        if Self::runs_children(c) {
            return c.children.iter().any(Self::parked_reply_ready);
        }
        c.reply_ready() && c.parked_on_owner_call().is_none_or(|slot| slot.ready())
    }

    /// Whether `c` is a run of children every one of which is parked, on its store call, its call to another owner or
    /// its own children, whether or not the reply has landed (P-058 L7); a child that yielded is not parked.
    pub(crate) fn parked_on_children(c: &DispatchContinuation) -> bool {
        Self::runs_children(c) && c.children.iter().all(Self::child_parked)
    }

    fn child_parked(c: &DispatchContinuation) -> bool {
        if Self::finished_child(c) {
            return true;
        }
        if Self::runs_children(c) {
            return Self::parked_on_children(c);
        }
        c.parked_on_call().is_some() || c.parked_on_owner_call().is_some()
    }

    /// The replies the children of `c` are parked on, landed or not, when every one is ([`Self::parked_on_children`]);
    /// none otherwise.
    pub(crate) fn child_waits(c: &DispatchContinuation) -> Vec<ChildWait> {
        let mut waits = Vec::new();
        if Self::parked_on_children(c) {
            Self::collect_child_waits(c, &mut waits);
        }
        waits
    }

    fn collect_child_waits(c: &DispatchContinuation, waits: &mut Vec<ChildWait>) {
        if Self::runs_children(c) {
            for child in &c.children {
                Self::collect_child_waits(child, waits);
            }
            return;
        }
        if let Some(call) = c.parked_on_call() {
            waits.push(ChildWait::Store(call.clone()));
        }
        if let Some(slot) = c.parked_on_owner_call() {
            waits.push(ChildWait::Owner(Arc::clone(slot)));
        }
    }

    /// Run `wake` once, when the first of `waits` has its reply: registered once on each.
    pub(crate) fn when_a_child_ready(waits: &[ChildWait], wake: crate::kernel::store_park::Wake) {
        let shared = Arc::new(orbital_core_base::sync::Mutex::new(Some(wake)));
        for wait in waits {
            let once = Arc::clone(&shared);
            let wake: crate::kernel::store_park::Wake = Box::new(move || {
                let wake = once.lock().take();
                if let Some(wake) = wake {
                    wake();
                }
            });
            match wait {
                ChildWait::Store(call) => call.when_ready(wake),
                ChildWait::Owner(slot) => slot.when_ready(wake),
            }
        }
    }

    /// Every registered seed not yet landed, each under a fresh ask key: a run writes them before its first step,
    /// even while another run's leg for one awaits the host (seeds are creates; `duplicate-id` is their no-op).
    /// A failed ensure stays registered, so the next run asks it again (EXEC-STORE-6): its entity's row asks answer the recorded failure until an ensure lands.
    pub(crate) fn pending_store_seeds(&self) -> std::collections::VecDeque<(String, StoreAsk)> {
        let mut retries = self.ensure_retries.lock();
        self.store_seeds
            .lock()
            .iter()
            .filter(|ask| match &ask.ensure {
                Some(ensure) if self.io.has_index_failure(&ensure.entity_type) => retries.insert(ask.key.clone()),
                _ => true,
            })
            .map(|ask| {
                (
                    ask.key.clone(),
                    StoreAsk {
                        key: self.io.next_store_key(),
                        ..ask.clone()
                    },
                )
            })
            .collect()
    }

    /// Whether the run of `first_trait` is a store driver's own work (EXEC-STORE-4).
    fn steps_store_driver(&self, first_trait: Option<&str>) -> bool {
        first_trait.is_some_and(|t| self.with_orbital_of_trait(t, |orbital| orbital.is_some_and(|orbital| self.io.is_store_driver(orbital))))
    }

    /// The ensures still registered for an entity `asks` touches: a program loaded after this run took its seeds binds
    /// it, and EXEC-STORE-6 sends the ensure before the entity's first row ask.
    fn ensures_due(&self, asks: &[StoreAsk]) -> std::collections::VecDeque<(String, StoreAsk)> {
        let touches = |request: &IoRequest, entity: &str| match request {
            IoRequest::ReadRow { entity_type, .. }
            | IoRequest::ListRows { entity_type, .. }
            | IoRequest::QueryRows { entity_type, .. } => *entity_type == *entity,
            IoRequest::WriteRows { batch, .. } => batch.ops.iter().any(|op| op.entity_type() == entity),
            _ => false,
        };
        self.store_seeds
            .lock()
            .iter()
            .filter(|seed| seed.ensure.as_ref().is_some_and(|ensure| {
                !self.io.has_index_failure(&ensure.entity_type) && asks.iter().any(|ask| touches(&ask.request, &ensure.entity_type))
            }))
            .map(|seed| (seed.key.clone(), StoreAsk { key: self.io.next_store_key(), ..seed.clone() }))
            .collect()
    }

    /// The leg of `ask`, whose driver's first pass is handed to the ask's frame mailbox, or run here on a kernel no host
    /// serves ([`RuntimeKernel::send_driver_pass`]).
    pub(crate) fn store_leg(&self, ask: StoreAsk, driver: DispatchContinuation, seed: Option<String>, call: crate::kernel::store_park::StoreCall, context: Arc<crate::kernel::viewer_scope::RunContext>, origin: crate::kernel::process::Origin) -> StoreLeg {
        // A driver's pass is the program's own work, whoever asked (P-058 L5): it never carries its asker's detachment.
        driver.run.context.carry_detached();
        self.store_calls.join_origin(call.key(), &origin);
        self.send_driver_pass_in_turn(crate::kernel::store_park::DriverPass { driver, call: call.clone(), context, origin }, &ask.request);
        StoreLeg { ask, driver: None, seed, call, round: None }
    }


    pub(crate) fn seed_landed(&self, ask: &StoreAsk, answer: &IoAnswer, origin: &str) {
        self.ensure_retries.lock().remove(origin);
        if let Some(ensure) = &ask.ensure {
            match answer {
                IoAnswer::Wrote(Err(message)) => {
                    tracing::warn!(driver = %ask.driver, entity = %ensure.entity_type, %message, "kernel: store indexes not ensured");
                    self.io.set_index_failure(
                        &ensure.entity_type,
                        Some(format!(
                            "store driver {} could not ensure the indexes of {}: {message}",
                            ask.driver, ensure.entity_type
                        )),
                    );
                }
                _ => self.io.set_index_failure(&ensure.entity_type, None),
            }
        } else {
            Self::report_seed(ask, answer);
        }
        let failed_ensure = ask.ensure.is_some() && matches!(answer, IoAnswer::Wrote(Err(_)));
        if !failed_ensure {
            self.store_seeds
                .lock()
                .retain(|registered| registered.key != origin);
        }
    }


    /// A seed row the driver did not create is logged; a row already present (`duplicate-id`) is the seed's no-op.
    pub(super) fn report_seed(ask: &StoreAsk, answer: &IoAnswer) {
        match answer {
            IoAnswer::Wrote(Ok(outcomes)) => {
                for outcome in outcomes {
                    if !matches!(
                        outcome,
                        RowWriteOutcome::Created { .. } | RowWriteOutcome::DuplicateId
                    ) {
                        tracing::warn!(driver = %ask.driver, key = %ask.key, ?outcome, "kernel: store seed row not created");
                    }
                }
            }
            other => {
                tracing::warn!(driver = %ask.driver, key = %ask.key, answer = ?other, "kernel: store seed failed")
            }
        }
    }

    pub(crate) fn store_failed(ask: &StoreAsk, message: String) -> IoAnswer {
        crate::store_driver::failed_answer(&ask.request, message).unwrap_or_else(|| {
            IoAnswer::Wrote(Err(format!("store driver {}: not a row ask", ask.driver)))
        })
    }


    /// `Wrote(Ok)` when the driver confirmed the ensure, else `Wrote(Err)` with its message.
    pub(super) fn ensure_reply(ask: &StoreAsk, outcomes: &DispatchOutcomes) -> IoAnswer {
        use crate::store_driver::*;
        let reply = outcomes
            .iter()
            .flat_map(|(_, r)| r.effect_results.iter())
            .find_map(|er| match &er.effect {
                Effect::Emit { event, payload }
                    if [ROWS_INDEXES_ENSURED, STORE_FAILED].contains(&event.as_str())
                        && reply_key(payload) == Some(ask.key.as_str()) =>
                {
                    Some((event.as_str(), payload))
                }
                _ => None,
            });
        match reply {
            Some((ROWS_INDEXES_ENSURED, _)) => IoAnswer::Wrote(Ok(Vec::new())),
            Some((_, payload)) => IoAnswer::Wrote(Err(payload
                .as_object()
                .and_then(|o| o.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("the driver failed without a message")
                .to_string())),
            None => IoAnswer::Wrote(Err(format!("the driver sent no reply for ask {}", ask.key))),
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// The kernel a host's entry is sent to: this one when it is behind the `Arc` of [`RuntimeKernel::shared`] and no host
    /// drives it.
    pub(crate) fn entry_program(&self) -> Option<Arc<RuntimeKernel>> {
        self.here_program()
    }

    /// Send a host's entry for [`crate::kernel::scheduler::host_wait::HostEntry`] to wait on: the program it went to
    /// and its reply.
    pub(in crate::kernel) fn send_entry_to(
        &self,
        target: Option<(&str, &str)>,
        make: impl FnOnce(EntryPrologue) -> DispatchStart,
    ) -> Result<(Arc<RuntimeKernel>, crate::kernel::viewer_dispatch::ViewerReply), KernelError> {
        // The posted entry serves the tab its posting turn's host scope serves.
        let client = self.thread_context().host().and_then(|host| host.client()).map(|client| client.to_string());
        match self.post_entry_to(client, target, make) {
            Entry::Sent { reply, program, .. } => Ok((program, reply)),
            Entry::Refused(error) => Err(error),
        }
    }

    /// Send the dispatch `start` begins to the program's mailbox as a host's entry does, without waiting for it: the
    /// sent reply, or the refusal of an entry nothing could answer.
    pub(in crate::kernel) fn post_entry(
        &self,
        name: crate::kernel::viewer_dispatch::DispatchName,
        start: impl for<'t> FnOnce(&crate::kernel::Turn<'t>) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static,
    ) -> Entry {
        self.post_entry_to(None, None, |prologue| DispatchStart::new(name, move |turn| prologue.enter(turn, start)))
    }

    /// Post asker-turn work as a new entry of this kernel, a message of `session`'s process when one is named
    /// (EXEC-DIST-9), answering `done` when it ends.
    pub(in crate::kernel) fn post_own(&self, session: Option<String>, name: crate::kernel::viewer_dispatch::DispatchName, start: OwnStart, done: crate::kernel::guest_hosting::GuestLegDone) {
        self.post_own_at(session, None, name, start, done)
    }

    /// [`Self::post_own`], addressed to the instance `target` names, so a scheduled row's work is that row's message.
    pub(in crate::kernel) fn post_own_at(&self, session: Option<String>, target: Option<(&str, &str)>, name: crate::kernel::viewer_dispatch::DispatchName, start: OwnStart, done: crate::kernel::guest_hosting::GuestLegDone) {
        let done = crate::kernel::guests::owed(done);
        let entry = move |turn: &crate::kernel::Turn<'_>| -> Result<Progress<DispatchOutcomes>, DispatchError> {
            let mut continuation = RuntimeKernel::continuation_of(turn.run_of(Vec::new()));
            continuation.seeds = Some(Default::default());
            continuation.own = Some(Box::new(OwnLeg { answer_to: OwnAnswer::Posted(done), at: OwnAt::Start(start) }));
            turn.drive_entry(continuation)
        };
        // The send reads its mailbox from the posting turn's session, not from the dispatch.
        let _session = session.as_deref().map(|name| self.enter_session(name));
        // A refused entry drops `done`, which answers.
        let posted = self.post_entry_to(session, target, |prologue| DispatchStart::new(name, move |turn| prologue.enter(turn, entry)));
        if let Entry::Sent { reply, .. } = posted {
            reply.when_ready(|_| ());
        }
    }

    /// Run the leg of `c` until it waits, answers its ask or ends the posted work.
    fn drive_own_leg(&self, c: &mut DispatchContinuation) -> Result<OwnDriven, DispatchError> {
        let Some(leg) = c.own.take() else { return Ok(OwnDriven::Replay) };
        let OwnLeg { answer_to, mut at } = *leg;
        loop {
            let next = match at {
                OwnAt::Start(start) => {
                    let _own = self.own_run();
                    start(self)
                }
                OwnAt::Waiting(resume, Some(outcome)) => {
                    let _own = self.own_run();
                    resume(self, outcome)
                }
                OwnAt::Waiting(resume, None) => {
                    c.own = Some(Box::new(OwnLeg { answer_to, at: OwnAt::Waiting(resume, None) }));
                    return Ok(OwnDriven::Park(Vec::new()));
                }
                OwnAt::Running(run, tail) => {
                    let driven = {
                        let _now = match run.run.contained {
                            Some(_) => self.kernel().answer_contained_now_in(Arc::clone(run.run.run_scratch())),
                            None => self.kernel().answer_kernel_now_in(self.scratch()),
                        };
                        self.drive_resumable(*run)
                    };
                    match driven {
                        Err(error) => tail(self, Err(error)),
                        Ok(Progress::Done(outcomes)) => tail(self, Ok(outcomes)),
                        Ok(Progress::Await { mut continuation, requests }) => {
                            let hostless = continuation.run.contained.is_some();
                            // A contained step's `os/` ask is never later work: it is refused here, and guest work asked
                            // beside it is refused with it, since a batch is answered whole.
                            let refused_os = requests.iter().find_map(|p| match &p.request {
                                IoRequest::Os { op, .. } if hostless && p.request.is_later_work() => Some(*op),
                                _ => None,
                            });
                            let later = refused_os.is_none() && requests.iter().any(|p| p.request.is_later_work());
                            if !requests.is_empty() && !later {
                                let held: core::cell::RefCell<Option<Box<crate::kernel::keyed_parks::KeyedHold>>> = Default::default();
                                let answer = |request: &IoRequest| {
                                    if !hostless {
                                        return self.kernel().io.answer_here(request);
                                    }
                                    if let (Some(op), IoRequest::Guest { .. } | IoRequest::GuestWork { .. }) = (refused_os, request) {
                                        let message = format!("this step's asks are refused together: {}", orbital_core_base::os::OsError::no_os_host(op).message);
                                        return IoAnswer::Substrate(Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, message)));
                                    }
                                    // A dry step keeps nothing, so no completion of it may step the guest later.
                                    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                                    if continuation.run.contained.as_ref().is_some_and(|step| step.held.is_none()) {
                                        if let Some((deferred, hold)) = self.start_hostless_keyed(request, &continuation.run.context, continuation.run.dispatch_id()) {
                                            if let Some(hold) = hold {
                                                let mut held = held.borrow_mut();
                                                match held.as_mut() {
                                                    Some(holding) => holding.absorb(*hold),
                                                    None => *held = Some(hold),
                                                }
                                            }
                                            return deferred;
                                        }
                                    }
                                    self.kernel().answer_hostless(request)
                                };
                                let replies = requests.iter().map(|p| IoReply { id: p.id, answer: answer(&p.request) }).collect();
                                if let Some(hold) = held.into_inner() {
                                    match continuation.keyed.as_mut() {
                                        Some(holding) => holding.absorb(*hold),
                                        None => continuation.keyed = Some(hold),
                                    }
                                }
                                accept_into(&mut continuation, replies, &|request, answer| self.kernel().checked_answer(request, answer))?;
                                at = OwnAt::Running(Box::new(continuation), tail);
                                continue;
                            }
                            c.own = Some(Box::new(OwnLeg { answer_to, at: OwnAt::Running(Box::new(continuation), tail) }));
                            if !requests.is_empty() {
                                c.pending = requests.clone();
                            }
                            return Ok(OwnDriven::Park(requests));
                        }
                    }
                }
            };
            at = match next {
                OwnNext::Run(run, tail) => OwnAt::Running(run, tail),
                OwnNext::Wait(work, resume) => {
                    let ask = IoRequest::GuestWork { op: "kernel/submit", work, key: None, site: None, reply: None };
                    c.pending = number_requests(&mut c.next_id, vec![ask]);
                    c.own = Some(Box::new(OwnLeg { answer_to, at: OwnAt::Waiting(resume, None) }));
                    return Ok(OwnDriven::Park(c.pending.clone()));
                }
                OwnNext::Done(answer) => match answer_to {
                    OwnAnswer::Ask(request) => {
                        c.journal.push(Exchange::new(request, IoAnswer::Substrate(answer)));
                        return Ok(OwnDriven::Replay);
                    }
                    OwnAnswer::Posted(done) => {
                        done(answer);
                        return Ok(OwnDriven::Ended);
                    }
                },
            };
        }
    }

    fn post_entry_to(
        &self,
        client: Option<String>,
        target: Option<(&str, &str)>,
        make: impl FnOnce(EntryPrologue) -> DispatchStart,
    ) -> Entry {
        let (program, here) = match self.entry_program() {
            Some(program) => (program, true),
            None => match self.host_served_program() {
                Some(program) => (program, false),
                None => return Entry::Refused(crate::kernel::Turn::refused_post()),
            },
        };
        let sent = make(EntryPrologue { program: Arc::clone(&program), asked_at: *self.scratch().dispatch_now.read() });
        let dispatch = crate::kernel::viewer_dispatch::ViewerDispatch::new(client, None, sent);
        let dispatch = match target {
            Some((trait_name, row)) => dispatch.addressed_to(trait_name, row),
            None => dispatch,
        };
        match self.on(&program).send_guest_dispatch(dispatch, false) {
            Ok(reply) => Entry::Sent { reply, program, here },
            Err(_) => Entry::Refused(crate::kernel::Turn::refused_post()),
        }
    }

    /// Run units until the dispatch is done or one needs an answer the journal lacks.
    pub(crate) fn drive_resumable(
        &self,
        mut c: DispatchContinuation,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let _dispatch = c.run.span.clone().entered();
        let _context = self.enter_context(&c.run.context);
        let _cost = self.observed_cost_scope();
        let parks = self.calls_park_here();
        loop {
            // A store ask the program seed made is answered in the program session too (EXEC-DIST-9).
            let seed_program = c.run.seed.as_ref().is_some_and(|seed| seed.program);
            let asker = if seed_program { c.run.context.viewer() } else { c.run.context.asker().cloned() };
            let _program = (c.run.program || seed_program).then(|| self.enter_program_session());
            let _asker = (c.run.program || seed_program).then(|| self.enter_asker(asker));
            let _seam = c.run.program.then(|| self.enter_store_seam());
            let _program_step = (c.run.program || c.run.seed.as_ref().is_some_and(|seed| seed.authority))
                .then(|| self.enter_program_step(true));
            // A store ask the asker's seed made is answered in that viewer's session (EXEC-DIST-9).
            let _for_asker = c.run.seed.as_ref().and_then(|seed| seed.for_asker.as_ref()).map(|asker| self.enter_session(asker));
            if c.own.is_some() {
                match self.drive_own_leg(&mut c) {
                    Ok(OwnDriven::Replay) => continue,
                    Ok(OwnDriven::Park(requests)) => return Ok(Progress::Await { continuation: c, requests }),
                    Ok(OwnDriven::Ended) => return Ok(Progress::Done(Vec::new())),
                    Err(error) => {
                        self.observe_dispatch(&c.run, Some(error.to_string()));
                        return Err(error);
                    }
                }
            }
            #[cfg(feature = "wire-drivers")]
            if let Some(leg) = c.socket.take() {
                match self.kernel().drive_socket_leg(leg) {
                    crate::kernel::tls_sockets::LegStep::Ask(leg, request) => {
                        let asks: crate::resumable::Asks = vec![request];
                        c.pending = number_requests(&mut c.next_id, asks);
                        c.socket = Some(leg);
                        let requests = c.pending.clone();
                        return Ok(Progress::Await { continuation: c, requests });
                    }
                    crate::kernel::tls_sockets::LegStep::Done(exchange) => c.journal.push(exchange),
                }
            }
            // A store driver's own work writes no seeds: an ensure's I/O would send another ensure (EXEC-STORE-4).
            let driver_work = c.seeds.is_none() && self.kernel().steps_store_driver(c.run.first_trait());
            let seeds = c.seeds.get_or_insert_with(|| if driver_work { Default::default() } else { self.kernel().pending_store_seeds() });
            // EXEC-FIELD-3: a viewer's row nothing holds is read before the run's first step, and before it splits into
            // runs of their own, which take it from this one. A store driver's run is the store seam and reads none.
            let row_due = !c.run.program && self.viewer_row_due();
            if c.store.is_none() {
                if let Some((origin, ask)) = seeds.pop_front() {
                    c.store = self.seed_leg_for(origin, ask);
                    continue;
                }
                if !row_due && c.children.is_empty() {
                    if let Err(error) = self.start_keyed_children(&mut c) {
                        self.observe_dispatch(&c.run, Some(error.to_string()));
                        return Err(error);
                    }
                }
                if !c.children.is_empty() {
                    let Some(ready) = c.children.iter().position(RuntimeKernel::parked_reply_ready) else {
                        return Ok(Progress::Await { continuation: c, requests: Vec::new() });
                    };
                    let next = c.children.remove(ready).expect("a child at the ready index");
                    let id = next.dispatch_id();
                    let driven = self.drive_resumable(next);
                    match driven {
                        Err(error) => {
                            self.observe_dispatch(&c.run, Some(error.to_string()));
                            return Err(error);
                        }
                        Ok(Progress::Done(outcomes)) => self.finish_child(&mut c, id, outcomes),
                        Ok(Progress::Await { continuation, requests }) if requests.is_empty() && RuntimeKernel::child_parked(&continuation) => {
                            let at = c.children.iter().position(RuntimeKernel::finished_child).unwrap_or(c.children.len());
                            c.children.insert(at, continuation);
                        }
                        Ok(Progress::Await { continuation, requests }) => {
                            c.pending = requests.clone();
                            c.children.push_front(continuation);
                            return Ok(Progress::Await { continuation: c, requests });
                        }
                    }
                    continue;
                }
            }
            if let Some(leg) = c.store.take() {
                let StoreLeg { ask, driver, seed, call, round } = *leg;
                let reply = match driver {
                    None => match call.reply() {
                        Some(reply) => {
                            if let Some(error) = crate::kernel::store_park::driver_failure(&reply) {
                                self.end_store_call(call.key());
                                self.observe_dispatch(&c.run, Some(error.to_string()));
                                return Err(error);
                            }
                            reply
                        }
                        None => {
                            c.store = Some(Box::new(StoreLeg { ask, driver: None, seed, call, round }));
                            return Ok(Progress::Await { continuation: c, requests: Vec::new() });
                        }
                    },
                    Some(driver) => match self.drive_resumable(driver) {
                        Err(error) => {
                            self.kernel().store_calls.land(call.key(), &DispatchOutcomes::default());
                            self.end_store_call(call.key());
                            self.observe_dispatch(&c.run, Some(error.to_string()));
                            return Err(error);
                        }
                        Ok(Progress::Await { continuation, requests }) => {
                            c.pending = requests.clone();
                            c.store = Some(Box::new(StoreLeg { ask, driver: Some(continuation), seed, call, round }));
                            return Ok(Progress::Await { continuation: c, requests });
                        }
                        Ok(Progress::Done(outcomes)) => {
                            let replied = super::store_park::carries_reply(call.key(), &outcomes);
                            tracing::debug!(ask = %ask.key, replied, "store-call: driver run done");
                            if replied {
                                self.kernel().store_calls.land(call.key(), &outcomes);
                                Ok(Arc::new(outcomes))
                            } else {
                                self.kernel().store_calls.park(&call);
                                match call.reply() {
                                    Some(reply) => reply,
                                    None => {
                                        c.store = Some(Box::new(StoreLeg { ask, driver: None, seed, call, round }));
                                        return Ok(Progress::Await { continuation: c, requests: Vec::new() });
                                    }
                                }
                            }
                        }
                    },
                };
                let answered = StoreAsk { key: call.key().to_string(), ..ask.clone() };
                let answer = self.store_answered(&answered, reply);
                if let Some(origin) = seed {
                    self.kernel().seed_landed(&ask, &answer, &origin);
                    continue;
                }
                c.journal.push(Exchange::new(ask.request, answer).answered_ahead(round.is_some()));
                if let Some(mut rest) = round {
                    if let Some(mut next) = rest.pop_front() {
                        next.round = Some(rest);
                        c.store = Some(Box::new(next));
                        continue;
                    }
                }
            }
            // The step committed its transition when it suspended: the replay takes the state it left from this slot
            // while the table keeps the state it entered (EXEC-QUEUE-11, G-ORBITAL-CORE-256).
            let outer_commit = std::mem::replace(&mut *self.scratch().suspended_commit.write(), c.run.provisional.take().and_then(|p| p.reach()));
            let journal = std::mem::take(&mut c.journal);
            let asker = crate::resumable::Asker::new(self.asking_session()).in_context(self.thread_context());
            let (result, mut end) =
                self.kernel().io
                    .run_step_as(journal, std::mem::take(&mut c.reads), asker, |io| {
                        crate::kernel::scheduler::host_wait::atomic_unit(|| {
                            if row_due {
                                self.read_viewer_row(io).map(|()| Flow::More)
                            } else {
                                self.unit(&mut c.run, super::units::RunMode { parks }, io)
                            }
                        })
                    });
            let committed = std::mem::replace(&mut *self.scratch().suspended_commit.write(), outer_commit);
            let suspended = !end.pending.is_empty() || !end.store_asks.is_empty();
            match committed {
                Some(commit) if suspended => c.run.provisional = Some(Box::new(self.kernel().park_commit(commit))),
                Some(unreached) => self.kernel().return_unmoved(&unreached),
                None => {}
            }
            c.reads = end.reads;
            if let Some(diverged) = end.diverged {
                self.observe_dispatch(&c.run, Some(diverged.to_string()));
                return Err(DispatchError::Resume(diverged));
            }
            if !suspended {
                c.journal = std::mem::take(&mut end.journal);
                c.journal.clear();
            }
            if suspended {
                if result.is_ok() {
                    let error = DispatchError::Kernel(KernelError::Internal(
                        "a dispatch step committed while it awaited host I/O".to_string(),
                    ));
                    self.observe_dispatch(&c.run, Some(error.to_string()));
                    return Err(error);
                }
                c.journal = end.journal;
                if !end.store_asks.is_empty() {
                    let due = self.kernel().ensures_due(&end.store_asks);
                    if !due.is_empty() && !self.kernel().steps_store_driver(c.run.first_trait()) {
                        c.seeds.get_or_insert_with(Default::default).extend(due);
                        continue;
                    }
                    let several = end.store_asks.len() > 1;
                    let mut legs = std::collections::VecDeque::with_capacity(end.store_asks.len());
                    for ask in end.store_asks {
                        if let Some(held) = c.run.contained.as_ref().and_then(|step| step.held.as_ref()) {
                            let traits = self.hold_driver_traits(&ask.driver).map_err(DispatchError::Kernel)?;
                            held.lock().extend(traits);
                        }
                        let origin = self.origin();
                        let call = self.kernel().store_calls.call_for(&ask, &origin, self.running_process(), |frame| self.kernel().owner_pool().join_closes_cycle(frame, &origin));
                        if call.follows() {
                            legs.push_back(StoreLeg { ask, driver: None, seed: None, call, round: None });
                            continue;
                        }
                        match self.store_driver_run(&ask) {
                            Ok(driver) => legs.push_back(self.kernel().store_leg(ask, driver, None, call, self.envelope(), origin)),
                            Err(message) => {
                                self.kernel().store_calls.land(call.key(), &DispatchOutcomes::default());
                                let answer = RuntimeKernel::store_failed(&ask, message);
                                c.journal.push(Exchange::new(ask.request, answer).answered_ahead(several));
                            }
                        }
                    }
                    c.store = legs.pop_front().map(|mut head| {
                        head.round = several.then_some(std::mem::take(&mut legs));
                        Box::new(head)
                    });
                    continue;
                }
                let mut pending = end.pending;
                #[cfg(feature = "wire-drivers")]
                if let Some(leg) = self.kernel().socket_leg(&mut pending, end.socket_call) {
                    c.socket = Some(Box::new(leg));
                    continue;
                }
                if let [IoRequest::GuestWork { work, key: None, .. }] = pending.as_slice() {
                    if let Some(start) = work.take_own() {
                        c.own = pending.pop().map(|request| Box::new(OwnLeg { answer_to: OwnAnswer::Ask(request), at: OwnAt::Start(start) }));
                        continue;
                    }
                }
                c.pending = number_requests(&mut c.next_id, pending);
                tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, asks = c.pending.len(), "parked on host asks");
                let requests = c.pending.clone();
                return Ok(Progress::Await {
                    continuation: c,
                    requests,
                });
            }
            match result {
                // A scheduler turn that spent its budget ends at this unit boundary; the dispatch goes on as its owner's
                // next turn, its worklist and memory in the continuation (P5-1b).
                Ok(Flow::More) if !row_due && crate::kernel::scheduler::spend_unit() => {
                    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                    self.schedule_note("turn-yield");
                    return Ok(Progress::Await { continuation: c, requests: Vec::new() });
                }
                Ok(Flow::More) => {}
                // The unit sent its delivery to another owner and parks until the reply, which its next unit applies (P5-4).
                Err(Fault::Suspended) if c.run.parked_owner_call().is_some() => {
                    return Ok(Progress::Await { continuation: c, requests: Vec::new() });
                }
                Ok(Flow::Done) => {
                    self.observe_dispatch(&c.run, None);
                    // A host-less step's deadlines are read where its answer is built, and only when it is kept.
                    if c.run.contained.is_none() {
                        self.rearm_deadlines(&c.run.outcomes);
                    }
                    self.kernel().store_calls.offer(&c.run.outcomes);
                    return Ok(Progress::Done(std::mem::take(&mut c.run.outcomes)));
                }
                Err(fault) => {
                    let error = fault.into_dispatch();
                    self.observe_dispatch(&c.run, Some(error.to_string()));
                    return Err(error);
                }
            }
        }
    }

    /// EXEC-CONC-1a: a route mount's `$MOUNT` deliveries to two or more traits become one run per trait, in delivery
    /// order, settled before the mount's own seeds begin (EXEC-SEED-7).
    fn start_mount_children(&self, c: &mut DispatchContinuation) {
        let run = &mut c.run;
        if run.seed.is_some() || run.provisional.is_some() {
            return;
        }
        let Some(preamble) = run.preamble.as_ref() else { return };
        let mut traits: Vec<&str> = preamble.deliveries.iter().map(|item| item.trait_name.as_str()).collect();
        traits.sort_unstable();
        traits.dedup();
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, traits = traits.len(), deliveries = preamble.deliveries.len(), "mount children");
        if traits.len() < 2 {
            return;
        }
        let Preamble { row, deliveries } = *run.preamble.take().expect("a preamble");
        let mut groups: Vec<(String, VecDeque<CascadeItem>)> = Vec::new();
        for item in deliveries {
            match groups.iter_mut().find(|(t, _)| *t == item.trait_name) {
                Some((_, items)) => items.push_back(item),
                None => groups.push((item.trait_name.clone(), VecDeque::from([item]))),
            }
        }
        let locale = run.locale.clone();
        for (_, deliveries) in groups {
            let mut child_run = self.run_of(Vec::new());
            child_run.locale = locale.clone();
            child_run.preamble = Some(Box::new(Preamble { row: row.clone(), deliveries }));
            c.children.push_back(RuntimeKernel::continuation_of(child_run));
        }
    }

    /// EXEC-CONC-1a: a mount's seeds on two or more traits (and no `$MOUNT` deliveries before them) become one run per
    /// trait, in seed order; a tick plan keeps the run whole.
    fn start_seed_children(&self, c: &mut DispatchContinuation) {
        let run = &mut c.run;
        if run.seed.is_some() || run.provisional.is_some() || run.preamble.is_some() || run.plans.len() < 2 {
            return;
        }
        if run.plans.iter().any(|plan| plan.tick.is_some()) {
            return;
        }
        let mut traits: Vec<&str> = run.plans.iter().map(|plan| plan.trait_name.as_str()).collect();
        traits.sort_unstable();
        traits.dedup();
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, traits = traits.len(), seeds = run.plans.len(), "seed children");
        if traits.len() < 2 {
            return;
        }
        let mut groups: Vec<(String, Vec<SeedPlan>)> = Vec::new();
        for plan in std::mem::take(&mut run.plans) {
            match groups.iter_mut().find(|(t, _)| *t == plan.trait_name) {
                Some((_, plans)) => plans.push(plan),
                None => groups.push((plan.trait_name.clone(), vec![plan])),
            }
        }
        let locale = run.locale.clone();
        for (_, plans) in groups {
            let mut child_run = self.run_of(plans);
            child_run.locale = locale.clone();
            c.children.push_back(RuntimeKernel::continuation_of(child_run));
        }
    }

    /// EXEC-CONC-1a: once a viewer run has only its program deliveries left, the deliveries to two or more distinct keyed
    /// rows each become a run of their own, grouped by row in delivery order. Each is driven until its first wait, so
    /// their store reads are in flight together, and they finish in that order before the rest steps. A row key that
    /// cannot be resolved here leaves the deliveries in the one run. A program-scope seed's worklist splits the same way
    /// ([`Self::start_cascade_children`]).
    fn start_keyed_children(&self, c: &mut DispatchContinuation) -> Result<(), DispatchError> {
        self.start_mount_children(c);
        if c.children.is_empty() {
            self.start_seed_children(c);
        }
        if !c.children.is_empty() {
            return Ok(());
        }
        if c.run.seed.is_some() {
            self.start_cascade_children(c);
            return Ok(());
        }
        let run = &mut c.run;
        if !run.plans.is_empty() || run.preamble.is_some() || run.provisional.is_some() {
            return Ok(());
        }
        match self.keyed_row_groups(std::mem::take(&mut run.program_deliveries)) {
            Err(items) => run.program_deliveries = items,
            Ok((groups, rest)) => {
                run.program_deliveries = rest;
                let authority = run.program;
                self.push_row_children(c, groups, authority);
            }
        }
        Ok(())
    }

    /// EXEC-CONC-1a for a program-scope seed (owner 2026-12-14): when the worklist of a seed stepping in the program
    /// session holds deliveries to two or more distinct keyed rows, each row's deliveries become a child run, and the
    /// rest of the worklist steps after the children end. A tick seed, a seed for one viewer and a worklist waiting on
    /// a call keep their worklist whole.
    fn start_cascade_children(&self, c: &mut DispatchContinuation) {
        let program = c.run.program;
        let Some(seed) = c.run.seed.as_mut() else {
            return;
        };
        if !(seed.program || program) || seed.tick.is_some() || seed.for_asker.is_some() {
            return;
        }
        let authority = program || seed.authority || c.run.context.program_step();
        let cascade = match &mut seed.stage {
            Stage::Released(cascade) | Stage::Main(cascade) if cascade.called.is_none() => cascade,
            _ => return,
        };
        let groups = match self.keyed_row_groups(std::mem::take(&mut cascade.queue)) {
            Err(items) => {
                cascade.queue = items;
                return;
            }
            Ok((groups, rest)) => {
                cascade.queue = rest;
                groups
            }
        };
        self.push_row_children(c, groups, authority);
    }

    /// `items` grouped by the distinct keyed row of a `boot` trait each delivery steps, in delivery order, and the
    /// deliveries that step no such row; `items` back whole when fewer than two rows are reached or a key does not
    /// resolve here.
    #[allow(clippy::type_complexity)]
    fn keyed_row_groups(&self, items: VecDeque<CascadeItem>) -> Result<(Vec<VecDeque<CascadeItem>>, VecDeque<CascadeItem>), VecDeque<CascadeItem>> {
        if items.iter().filter(|item| item.listen_key.is_some()).take(2).count() < 2 {
            return Err(items);
        }
        let mut rows: Vec<Option<(String, String)>> = Vec::with_capacity(items.len());
        for item in items.iter() {
            let row = match item.listen_key.as_ref().filter(|_| self.kernel().program_wide(&item.trait_name)) {
                None => None,
                Some(key) => {
                    let reads_user = key.expr.any_string(|s| s == "@user" || s.starts_with("@user."));
                    let user = if reads_user {
                        match self.arm_user_value(None, None) {
                            Ok(user) => user,
                            Err(_) => {
                                tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %item.trait_name, "keyed children: the session user is not held, one run");
                                rows.clear();
                                break;
                            }
                        }
                    } else {
                        Value::Null
                    };
                    match self.resolve_listen_key(key, &item.trait_name, &item.source_payload, user) {
                        Ok(row) => Some(row),
                        Err(reason) => {
                            tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %item.trait_name, %reason, "keyed children: a row key did not resolve, one run");
                            rows.clear();
                            break;
                        }
                    }
                }
            };
            rows.push(row.map(|row| (item.trait_name.clone(), row)));
        }
        if rows.len() != items.len() {
            return Err(items);
        }
        let mut distinct: Vec<&(String, String)> = rows.iter().flatten().collect();
        distinct.sort();
        distinct.dedup();
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, rows = distinct.len(), deliveries = rows.len(), "keyed children");
        if distinct.len() < 2 {
            return Err(items);
        }
        let mut groups: Vec<((String, String), VecDeque<CascadeItem>)> = Vec::new();
        let mut rest = VecDeque::new();
        for (item, row) in items.into_iter().zip(rows) {
            match row {
                None => rest.push_back(item),
                Some(id) => match groups.iter_mut().find(|(g, _)| *g == id) {
                    Some((_, grouped)) => grouped.push_back(item),
                    None => groups.push((id, VecDeque::from([item]))),
                },
            }
        }
        Ok((groups.into_iter().map(|(_, grouped)| grouped).collect(), rest))
    }

    /// One child run per row group, in order, stepping its deliveries in the program session (EXEC-CONC-1a).
    fn push_row_children(&self, c: &mut DispatchContinuation, groups: Vec<VecDeque<CascadeItem>>, authority: bool) {
        let locale = c.run.locale.clone();
        for items in groups {
            let mut child_run = self.run_of(Vec::new());
            child_run.locale = locale.clone();
            child_run.program_deliveries = items;
            child_run.continues_program_step = authority;
            c.children.push_back(RuntimeKernel::continuation_of(child_run));
        }
    }

    /// A child that ended gives its run its outcomes in the children's declared order, never in the order their replies
    /// landed: a child's dispatch id is taken as it is made, so the order of the ids is the order the children were
    /// declared in. One that ends before an earlier sibling is kept, finished, behind the live ones until that sibling
    /// has given its own (P-058 L7).
    fn finish_child(&self, c: &mut DispatchContinuation, id: u64, outcomes: DispatchOutcomes) {
        if c.children.iter().any(|sibling| sibling.dispatch_id() < id) {
            let held = DispatchRun {
                trace_seeds: None,
                plans: VecDeque::new(),
                preamble: None,
                seed: None,
                outcomes,
                locale: None,
                origin: Origin { seq: id, ..Origin::default() },
                provisional: None,
                program_deliveries: VecDeque::new(),
                asker_deliveries: None,
                program: false,
                continues_program_step: false,
                delivered_in: false,
                isolated: true,
                tick_hopped: false,
                contained: None,
                span: tracing::Span::none(),
                context: Box::new(self.starting_context().with_op(c.run.op())),
            };
            c.children.push_back(RuntimeKernel::continuation_of(held));
            return;
        }
        c.run.outcomes.extend(outcomes);
        while let Some(at) = c.children.iter().enumerate().min_by_key(|(_, child)| child.dispatch_id()).map(|(at, _)| at).filter(|at| RuntimeKernel::finished_child(&c.children[*at])) {
            if let Some(mut held) = c.children.remove(at) {
                c.run.outcomes.extend(std::mem::take(&mut held.run.outcomes));
            }
        }
    }

    /// The first pass of a store ask's driver, run as its frame's message on the row kernel the frame's key chose, under
    /// that kernel: driven to its end with the host's answers, then the call lands with the driver's reply, parks
    /// on the work it booked, or fails.
    pub(crate) fn run_driver_pass(&self, message: &crate::kernel::Turn<'_>, pass: crate::kernel::store_park::DriverPass, runner: &std::sync::Arc<dyn crate::kernel::owners::OwnerRunner>) {
        let crate::kernel::store_park::DriverPass { driver, call, .. } = pass;
        match self.admit_entry().map_err(DispatchError::from).and_then(|()| self.drive_entry(driver)) {
            Err(error) => self.finish_driver_pass(&call, Err(error)),
            Ok(progress) => self.kernel().drive_store_pass(message, runner, progress, call),
        }
    }

    /// A store ask's driver pass ended: the call lands with the driver's reply, parks on the work it booked, or fails.
    pub(crate) fn finish_driver_pass(&self, call: &crate::kernel::store_park::StoreCall, driven: Result<DispatchOutcomes, DispatchError>) {
        match driven {
            Err(error) => {
                tracing::debug!(ask = %call.key(), error = %error, "store-call: driver run failed");
                self.fail_driver_pass(call, crate::kernel::call::Down::Crashed(error.to_string()));
            }
            Ok(outcomes) => {
                let replied = super::store_park::carries_reply(call.key(), &outcomes);
                tracing::debug!(ask = %call.key(), replied, "store-call: driver run done");
                if replied {
                    self.kernel().store_calls.land(call.key(), &outcomes);
                } else {
                    self.kernel().store_calls.park(call);
                }
            }
        }
    }

    /// A store ask's driver pass ended for `down` (it failed, crashed or was refused): the asker's dispatch fails with
    /// it, its call ends and its frame ends.
    pub(crate) fn fail_driver_pass(&self, call: &crate::kernel::store_park::StoreCall, down: crate::kernel::call::Down) {
        self.kernel().store_calls.fail_call(call.key(), &down);
        self.end_store_call(call.key());
    }

    /// A run with nothing to step, for a test that needs a driver pass it never drives.
    #[cfg(test)]
    pub(crate) fn idle_continuation(&self) -> DispatchContinuation {
        RuntimeKernel::continuation_of(self.run_of(Vec::new()))
    }

    pub(crate) fn seed_leg_for(&self, origin: String, ask: StoreAsk) -> Option<Box<StoreLeg>> {
        // Another run's leg landed it while this run was on the seeds before it.
        if !self.kernel().store_seeds.lock().iter().any(|registered| registered.key == origin) {
            return None;
        }
        let call = self.kernel().store_calls.own(&ask, self.running_process());
        if call.follows() {
            self.kernel().store_calls.join_origin(call.key(), &self.origin());
            return Some(Box::new(StoreLeg { ask, driver: None, seed: Some(origin), call, round: None }));
        }
        match self.store_driver_run(&ask) {
            Ok(driver) => {
                Some(Box::new(self.kernel().store_leg(ask, driver, Some(origin), call, self.envelope(), self.origin())))
            }
            Err(message) => {
                tracing::warn!(driver = %ask.driver, %message, "kernel: store seed not sent");
                self.kernel().store_calls.land(call.key(), &DispatchOutcomes::default());
                self.kernel().ensure_retries.lock().remove(&origin);
                if let Some(ensure) = &ask.ensure {
                    self.kernel().io.set_index_failure(
                        &ensure.entity_type,
                        Some(format!("store driver {} could not ensure the indexes of {}: {message}", ask.driver, ensure.entity_type)),
                    );
                } else {
                    self.kernel().store_seeds.lock().retain(|registered| registered.key != origin);
                }
                None
            }
        }
    }

    /// The driver orbital's dispatch of the verb `ask` maps to, in a frame of its own keyed by the ask.
    pub(crate) fn store_driver_run(&self, ask: &StoreAsk) -> Result<DispatchContinuation, String> {
        let verb = match &ask.ensure {
            Some(ensure) => crate::store_driver::ensure_verb(
                &ensure.entity_type,
                &ensure.indexes,
                &ensure.fields,
                &ask.key,
                self.kernel().io.collection_of(&ensure.entity_type),
            ),
            None => crate::store_driver::verb_for(&ask.request, &ask.key, &|entity| self.kernel().io.collection_of(entity), &|entity| self.kernel().io.index_paths_of(entity)).ok_or_else(|| {
                format!(
                    "store driver {}: {:?} is not a row ask a driver answers",
                    ask.driver, ask.request
                )
            })?,
        };
        let registered = self.program();
        let candidates: Vec<String> = {
            let schemas = &registered.schemas;
            registered.trait_homes
                .iter()
                .filter(|(_, (schema, at))| {
                    schemas
                        .get(schema)
                        .and_then(|s| s.orbitals.get(*at))
                        .is_some_and(|o| o.name == ask.driver)
                })
                .map(|(name, _)| name.clone())
                .collect()
        };
        let handlers = self.discover_handlers(&candidates, Some(&ask.key), verb.event);
        let [target] = handlers.as_slice() else {
            return Err(format!(
                "store driver {} must have exactly one trait handling {}, has {:?}",
                ask.driver, verb.event, handlers
            ));
        };
        let mut driver = RuntimeKernel::continuation_of(self.run_of_dispatch(
            target,
            Some(&ask.key),
            verb.event,
            verb.payload,
            None,
            None,
        ));
        driver.seeds = Some(Default::default());
        driver.run.program = true;
        *driver.run.context = self.store_driver_context(&driver.run.context);
        self.kernel().open_store_call(&ask.key, target);
        Ok(driver)
    }

    /// The answer the driver's keyed reply gives `ask`: a driver that sent none, or a malformed one, failed it.
    pub(crate) fn store_reply(&self, ask: &StoreAsk, outcomes: &DispatchOutcomes) -> IoAnswer {
        use crate::store_driver::*;
        self.end_store_call(&ask.key);
        if ask.ensure.is_some() {
            return RuntimeKernel::ensure_reply(ask, outcomes);
        }
        const REPLIES: [&str; 7] = [
            ROW_FOUND,
            ROWS_LISTED,
            ROWS_PAGE,
            ROWS_IDS,
            ROWS_WRITTEN,
            STORE_UNSUPPORTED,
            STORE_FAILED,
        ];
        let reply = outcomes
            .iter()
            .flat_map(|(_, r)| r.effect_results.iter())
            .find_map(|er| match &er.effect {
                Effect::Emit { event, payload }
                    if REPLIES.contains(&event.as_str())
                        && reply_key(payload) == Some(ask.key.as_str()) =>
                {
                    Some((event.as_str(), payload))
                }
                _ => None,
            });
        let failed = |message: String| RuntimeKernel::store_failed(ask, message);
        match reply {
            Some((event, payload)) => match answer_for(&ask.request, event, payload) {
                Ok(answer) => self.kernel().checked_answer(&ask.request, answer),
                Err(e) => failed(format!("store driver {}: {e}", ask.driver)),
            },
            None => failed(format!(
                "store driver {} sent no reply for ask {}",
                ask.driver, ask.key
            )),
        }
    }

    /// The answer to `ask` from its driver's landed `reply`: the keyed reply, or the failure of a driver that ended first.
    pub(crate) fn store_answered(&self, ask: &StoreAsk, reply: Result<Arc<DispatchOutcomes>, impl std::fmt::Display>) -> IoAnswer {
        match reply {
            Ok(outcomes) => self.store_reply(ask, &outcomes),
            Err(ended) => self.store_ended(ask, ended.to_string()),
        }
    }

    /// The answer to `ask` whose driver ended before it replied: its frame ends as an answered ask's does.
    pub(crate) fn store_ended(&self, ask: &StoreAsk, ended: String) -> IoAnswer {
        self.end_store_call(&ask.key);
        RuntimeKernel::store_failed(ask, ended)
    }

    /// The frame of store ask `key` ends: no step reads it as the ask's any more, and what it held goes (EXEC-STORE-4).
    pub(crate) fn end_store_call(&self, key: &str) {
        self.exit_store_call(key);
    }
}

#[cfg(test)]
mod ensure_retry_tests {
    use crate::resumable::{EnsureIndexes, IoAnswer, IoRequest, StoreAsk};

    fn kernel() -> std::sync::Arc<crate::kernel::RuntimeKernel> {
        crate::kernel::RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            std::sync::Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::config::KernelConfig::default(),
        )
    }

    fn ensure(key: &str) -> StoreAsk {
        StoreAsk {
            driver: "Rows".into(),
            key: key.into(),
            request: IoRequest::ListRows { entity_type: "Ticket".into(), collection: "Ticket".into(), limit: None },
            ensure: Some(EnsureIndexes { entity_type: "Ticket".into(), indexes: Vec::new(), fields: Vec::new() }),
        }
    }

    #[test]
    fn a_failed_ensure_is_asked_again_only_once_its_retry_in_flight_lands() {
        let kernel = kernel();
        kernel.store_seeds.lock().push_back(ensure("seed-1"));
        assert_eq!(kernel.pending_store_seeds().len(), 1, "control: an ensure that has not failed goes with every run");
        assert_eq!(kernel.pending_store_seeds().len(), 1, "control: an ensure that has not failed goes with every run");
        kernel.io.set_index_failure("Ticket", Some("cannot connect".into()));
        let retry = kernel.pending_store_seeds();
        assert_eq!(retry.len(), 1, "the next run asks a failed ensure again");
        assert!(kernel.pending_store_seeds().is_empty(), "a second run while that retry is in flight does not ask it again");
        let (origin, ask) = retry.into_iter().next().expect("retry");
        kernel.seed_landed(&ask, &IoAnswer::Wrote(Err("cannot connect".into())), &origin);
        assert_eq!(kernel.pending_store_seeds().len(), 1, "once the retry lands, the next run asks it again (EXEC-STORE-6)");
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod run_entry_tests {
    use std::sync::Arc;

    /// A kernel a native host serves, as a shipped host does: its owners run on scheduler threads, not its caller's.
    fn kernel() -> (Arc<crate::kernel::RuntimeKernel>, Arc<crate::os_host::OsHandles>) {
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        let kernel = crate::kernel::RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store.clone(), Default::default());
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let answer: Arc<dyn crate::os_host::completion::CompletionAnswerer> = native;
        let sink = Arc::new(crate::os_host::completion::KernelCompletionSink::new(kernel.clone(), answer, Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {})));
        handles.completions.set_sink(sink);
        let _ = kernel.start_owners();
        (kernel, handles)
    }

    #[test]
    fn an_entry_whose_body_fails_gives_that_error_back() {
        let (kernel, _handles) = kernel();
        let failed = || crate::kernel::KernelError::Internal("no value".to_string());
        let fold = crate::kernel::viewer_dispatch::DispatchName::Kernel(crate::kernel::viewer_dispatch::KernelEntry::Fold);
        let here = kernel.program_turn().host_entry().expect("outside a turn").value(fold, move |_| Err::<u32, _>(failed()));
        assert!(here.expect_err("the body failed").to_string().contains("no value"));
    }

    #[test]
    fn control_an_entry_run_in_place_gives_its_value_back() {
        let fold = crate::kernel::viewer_dispatch::DispatchName::Kernel(crate::kernel::viewer_dispatch::KernelEntry::Fold);
        assert_eq!(kernel().0.program_turn().host_entry().expect("outside a turn").value(fold, |_| Ok(7u32)).expect("the entry ran"), 7);
    }
}
