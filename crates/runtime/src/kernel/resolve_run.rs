//! A row-set reference resolved through a host-answered store (EXEC-RENDER-3): the same `@read`-checked
//! resolve as [`RuntimeKernel::resolve_rows`], run as a resumable step so each read it makes is a request the
//! host answers. The step replays with the recorded answers, as a dispatch does.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::effects::response::EventResponse;
use crate::kernel::request::RequestCaller;
use crate::resumable::{
    accept_into, accept_replies, number_requests, DispatchError, DispatchOutcomes, Exchange, IoAnswer, IoReply, IoRequest, Progress,
    Judgement, ReadInstead, ResolveContinuation, ResolveProgress, ServiceRead, StoreLeg,
};

/// A judgement made by `pass` and told to `done`.
struct Judging<T, P, D: FnOnce(Result<T, KernelError>)> {
    pass: P,
    made: Option<T>,
    done: Option<D>,
}

impl<T, P, D> Judgement for Judging<T, P, D>
where
    T: Send,
    P: FnMut(&RuntimeKernel, &BindingContext) -> Result<T, KernelError> + Send,
    D: FnOnce(Result<T, KernelError>) + Send,
{
    fn pass(&mut self, kernel: &RuntimeKernel, step: &BindingContext) -> Result<(), KernelError> {
        self.made = Some((self.pass)(kernel, step)?);
        Ok(())
    }

    fn end(&mut self, judged: Result<(), KernelError>) {
        if let Some(done) = self.done.take() {
            done(judged.and_then(|()| self.made.take().ok_or_else(unjudged)));
        }
    }
}

impl<T, P, D: FnOnce(Result<T, KernelError>)> Drop for Judging<T, P, D> {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            done(Err(unjudged()));
        }
    }
}

static JUDGEMENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn unjudged() -> KernelError {
    KernelError::Internal("@Read failed: the rows could not be judged: a membership read ended with no answer".to_string())
}

impl RuntimeKernel {
    /// Goes on with a judgement: its host asks go to the host, its store call's reply posts the rest of it. One that
    /// can do neither is dropped, which ends it refused.
    pub(crate) fn judgement_went(&self, progress: Result<ResolveProgress, DispatchError>) {
        let refused = |why: &str| tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, why, "rows leaving the kernel could not be judged; they are not sent");
        let (continuation, requests) = match progress {
            Ok(ResolveProgress::Done(_)) => return,
            Ok(ResolveProgress::Await { continuation, requests }) => (continuation, requests),
            Err(error) => return refused(&error.to_string()),
        };
        if !requests.is_empty() {
            return match self.judging_sink() {
                Some(told) => told(continuation, requests),
                None => self.answer_judgement(continuation, requests),
            };
        }
        let own = self.self_ref.read().clone();
        let (Some(call), Some(own)) = (continuation.awaited_call(), own) else {
            return refused("it waits on nothing the kernel can wake it for");
        };
        call.when_ready(Box::new(move || {
            let Some(kernel) = own.upgrade() else { return };
            kernel.post_judging(continuation, Vec::new());
        }));
    }

    /// Goes on with a judgement in a process of its own: it only reads, so no work of the program or of a session holds
    /// it up (EXEC-CONC-2).
    fn post_judging(&self, continuation: ResolveContinuation, replies: Vec<IoReply>) {
        let judging = JUDGEMENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let process = super::process::ProcessId::StoreCall(format!("judging:{judging}").into());
        self.post_process_run(process, Box::new(move |turn| turn.resume_judgement(continuation, replies)));
    }

    /// A judgement's host asks where the runner answers its kernel's own: as the program's work, on the I/O pool, whose
    /// jobs never wait (a membership read is a row read, and a job of the waiting lane may wait on this judgement). With
    /// no runner, or no thread for it, the judgement is dropped, which ends it refused.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn answer_judgement(&self, continuation: ResolveContinuation, requests: Vec<crate::resumable::PendingRequest>) {
        let refused = |why: &str| tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, why, "rows leaving the kernel could not be judged; they are not sent");
        let own = self.self_ref.read().clone();
        let (Some(runner), Some(own)) = (self.owner_pool().runner(), own) else {
            return refused("no host takes a judgement's asks");
        };
        let scope = runner.scope(super::process_drive::AskScopeOf::Program);
        let answered = move || {
            let Some(kernel) = own.upgrade() else { return };
            let ask = super::process_drive::Answering::outside();
            let replies = crate::resumable::answer_batch(&requests, &|request| scope.answer(&kernel, &ask, request));
            kernel.post_judging(continuation, replies);
        };
        if let Err(error) = crate::os_host::workers::Workers::shared().submit(answered) {
            refused(&error.to_string());
        }
    }

    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    fn answer_judgement(&self, _: ResolveContinuation, _: Vec<crate::resumable::PendingRequest>) {
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, why = "no host takes a judgement's asks", "rows leaving the kernel could not be judged; they are not sent");
    }
}

impl crate::kernel::Turn<'_> {
    /// [`Self::resolve_rows`] with the reads it makes asked for the step `io` views: the store's handler asks through `io`.
    fn resolve_rows_in(&self, reference: &RowSetRef, io: &crate::resumable::IoPort) -> Result<RowPage, String> {
        let viewer = self.arm_user_value(None, None).map_err(|fault| fault.into_kernel().to_string())?;
        let mut ctx = BindingContext::new();
        self.meter(&mut ctx);
        ctx.set_user(viewer);
        match io.step_handle().and_then(|step| self.kernel().rows.stepped(step)) {
            Some(rows) => rows.resolve_rows(reference, &ctx),
            None => self.kernel().rows.resolve_rows(reference, &ctx),
        }
    }

    /// A service read's rows: listed through the step `io` (the ask names the entity's store) and narrowed by the one `@read` fold.
    fn read_service_rows_in(&self, read: &ServiceRead, io: &crate::resumable::IoPort) -> Result<RowPage, String> {
        let listed = match io.step_handle().and_then(|step| self.kernel().rows.stepped(step)) {
            Some(rows) => crate::effects::executor::PersistenceHandler::list(&*rows, &read.entity),
            None => crate::effects::executor::PersistenceHandler::list(&*self.kernel().rows, &read.entity),
        }?;
        let scoped = self.kernel().read_rows_through(io, &read.entity, &listed, read.viewer.as_ref(), Some(&self.steps()), self.islands().as_ref())?;
        let rows: Vec<Value> = orbital_core_base::json_value::from_json_value(&scoped).map_err(|e| format!("parse scoped rows: {e}"))?;
        Ok(RowPage { total: rows.len(), rows })
    }

    /// [`Self::resolve_rows`] as a resumable step, read in `session` (the program session when `None`): it returns [`ResolveProgress::Await`] at the first read the
    /// host has not answered, and [`ResolveProgress::Done`] with the page once every read is answered.
    pub fn start_resolve_rows(
        &self,
        reference: &RowSetRef,
        session: Option<&str>,
    ) -> Result<ResolveProgress, DispatchError> {
        self.drive_resolve(ResolveContinuation {
            reference: reference.clone(),
            session: session.map(Arc::from),
            journal: Vec::new(),
            pending: Vec::new(),
            next_id: 0,
            store: None,
            seeds: None,
            instead: None,
        })
    }

    /// Every row of `entity` as `viewer` (`None`: no viewer) reads it, asked of the store `entity` is bound to and narrowed by its
    /// declared `@read`: a resumable step, resumed with [`Self::resume_resolve_rows`].
    pub fn start_read_service_rows(
        &self,
        entity: &str,
        viewer: Option<&serde_json::Value>,
    ) -> Result<ResolveProgress, DispatchError> {
        self.drive_resolve(ResolveContinuation {
            reference: RowSetRef { entity_type: entity.to_string(), ids: Vec::new(), total: 0, query: RowQuery::default() },
            session: None,
            journal: Vec::new(),
            pending: Vec::new(),
            next_id: 0,
            store: None,
            seeds: None,
            instead: Some(Box::new(ReadInstead::Service(ServiceRead { entity: entity.to_string(), viewer: viewer.cloned() }))),
        })
    }

    /// The one door a finished request's answer leaves the kernel by, on every host: `told` gets what `caller` is told
    /// and, for `stream`, the run's entries, each row judged for its receiver (EXEC-FIELD-3). It is told before this
    /// returns, except in a program whose `@read` names `@held`: a membership may be asked of a store that answers
    /// later (EXEC-STORE-4).
    pub fn answer_then(
        &self,
        outcomes: DispatchOutcomes,
        response: EventResponse,
        client: Option<String>,
        caller: RequestCaller,
        stream: bool,
        told: impl FnOnce(Result<(EventResponse, Vec<crate::effects::StreamItem>), KernelError>) + Send + 'static,
    ) {
        let entries = move |kernel: &RuntimeKernel, outcomes: &DispatchOutcomes, response: &EventResponse, client: Option<&str>, step: Option<&BindingContext>| match stream {
            true => kernel.request_stream_items_in(outcomes, response, client, caller.wire, step),
            false => Vec::new(),
        };
        if !self.kernel().reads_by_membership() {
            let items = entries(self.kernel(), &outcomes, &response, client.as_deref(), None);
            return told(self.kernel().answer_in(response, client.as_deref(), caller, None).map(|view| (view, items)));
        }
        self.judge_then(
            move |kernel, step| {
                let client = client.as_deref();
                let view = kernel.answer_in(response.clone(), client, caller, Some(step))?;
                Ok((view, entries(kernel, &outcomes, &response, client, Some(step))))
            },
            told,
        );
    }

    /// Judges rows about to leave the kernel with `pass` and tells `done`, at once when every membership read is answered
    /// in place, else when the store has answered. `pass` is run again after each answer, so it only reads.
    pub(crate) fn judge_then<T: Send + 'static>(
        &self,
        pass: impl FnMut(&RuntimeKernel, &BindingContext) -> Result<T, KernelError> + Send + 'static,
        done: impl FnOnce(Result<T, KernelError>) + Send + 'static,
    ) {
        // A kernel that holds the rows itself answers the read here, as it does a step's.
        let _now = self.kernel().answer_kernel_now_in(self.scratch());
        let progress = self.drive_resolve(ResolveContinuation {
            reference: RowSetRef { entity_type: String::new(), ids: Vec::new(), total: 0, query: RowQuery::default() },
            session: None,
            journal: Vec::new(),
            pending: Vec::new(),
            next_id: 0,
            store: None,
            seeds: Some(Default::default()),
            instead: Some(Box::new(ReadInstead::Judge(Box::new(Judging { pass, made: None, done: Some(done) })))),
        });
        self.kernel().judgement_went(progress);
    }

    /// Goes on with a parked judgement ([`Self::judge_then`]), given an answer to each of its requests.
    pub(crate) fn resume_judgement(&self, continuation: ResolveContinuation, replies: Vec<IoReply>) {
        let _now = self.kernel().answer_kernel_now_in(self.scratch());
        let progress = self.resume_resolve_rows(continuation, replies);
        self.kernel().judgement_went(progress);
    }

    /// One pass of a judgement, its membership reads asked through `io`.
    fn judge_in(&self, judgement: &mut dyn Judgement, io: &crate::resumable::IoPort) -> Result<RowPage, String> {
        use orbital_core_eval::evaluator::context::{StepLedgerRef, StepRole};
        let mut ctx = BindingContext::new();
        self.meter(&mut ctx);
        let ledger = io.step_handle().cloned().map(|step| Arc::new(step) as Arc<dyn StepLedgerRef>);
        ctx.set_step_role(StepRole { ledger, ..Default::default() });
        judgement.pass(self.kernel(), &ctx).map(|()| RowPage { total: 0, rows: Vec::new() }).map_err(|error| error.to_string())
    }

    /// Go on with a resolve that returned [`ResolveProgress::Await`], given an answer to each of its requests.
    pub(crate) fn resume_resolve_rows(
        &self,
        mut continuation: ResolveContinuation,
        replies: Vec<IoReply>,
    ) -> Result<ResolveProgress, DispatchError> {
        let check = |request: &IoRequest, answer: IoAnswer| self.kernel().checked_answer(request, answer);
        match continuation.store.as_mut() {
            Some(leg) => {
                if let Some(driver) = leg.driver.as_mut() {
                    accept_into(driver, replies, &check)?;
                }
            }
            None => continuation
                .journal
                .extend(accept_replies(&continuation.pending, replies, &check)?),
        }
        continuation.pending.clear();
        self.drive_resolve(continuation)
    }

    fn drive_resolve(&self, mut c: ResolveContinuation) -> Result<ResolveProgress, DispatchError> {
        let _in_session = c.session.as_deref().map(|session| self.enter_session(session));
        loop {
            let seeds = c.seeds.get_or_insert_with(|| self.kernel().pending_store_seeds());
            if c.store.is_none() {
                if let Some((origin, ask)) = seeds.pop_front() {
                    c.store = self.seed_leg_for(origin, ask);
                    continue;
                }
            }
            let Some(leg) = c.store.take() else { break };
            let StoreLeg { ask, driver, seed, call, round } = *leg;
            let Some(driver) = driver else {
                // The driver's pass runs on its frame's worker; a resolve holds no thread: it parks until the reply lands.
                if !call.ready() {
                    c.store = Some(Box::new(StoreLeg { ask, driver: None, seed, call, round }));
                    return Ok(ResolveProgress::Await { continuation: c, requests: Vec::new() });
                }
                let reply = call.reply().unwrap_or_else(|| Ok(Arc::default()));
                if let Some(error) = super::store_park::driver_failure(&reply) {
                    self.end_store_call(call.key());
                    return Err(error);
                }
                self.resolve_answered(&mut c, ask, call.key(), seed, reply);
                continue;
            };
            let driven = match self.contain_dispatch(|| self.drive_resumable(driver)) {
                Ok(driven) => driven,
                Err(error) => {
                    self.kernel().store_calls.land(call.key(), &DispatchOutcomes::default());
                    self.end_store_call(call.key());
                    return Err(error);
                }
            };
            match driven {
                // No ask to hand out: a host thread waits for the driver's reply, else the caller would resume with nothing for ever.
                Progress::Await { continuation, requests } if requests.is_empty() && !super::scheduler::here::in_turn() => {
                    let mut waits = RuntimeKernel::child_waits(&continuation);
                    if let Some(call) = continuation.parked_on_call() {
                        waits.push(super::owners::ChildWait::Store(call.clone()));
                    }
                    if let Some(slot) = continuation.parked_on_owner_call() {
                        waits.push(super::owners::ChildWait::Owner(Arc::clone(slot)));
                    }
                    c.store = Some(Box::new(StoreLeg { ask, driver: Some(continuation), seed, call, round }));
                    if !waits.is_empty() {
                        self.wait_as_host(&waits)?;
                    }
                }
                Progress::Await {
                    continuation,
                    requests,
                } => {
                    c.pending = requests.clone();
                    c.store = Some(Box::new(StoreLeg {
                        ask,
                        driver: Some(continuation),
                        seed,
                        call,
                        round,
                    }));
                    return Ok(ResolveProgress::Await {
                        continuation: c,
                        requests,
                    });
                }
                Progress::Done(outcomes) => {
                    let reply = if super::store_park::carries_reply(call.key(), &outcomes) {
                        self.kernel().store_calls.land(call.key(), &outcomes);
                        Ok(Arc::new(outcomes))
                    } else {
                        self.kernel().store_calls.park(&call);
                        c.store = Some(Box::new(StoreLeg { ask, driver: None, seed, call, round }));
                        continue;
                    };
                    self.resolve_answered(&mut c, ask, call.key(), seed, reply);
                }
            }
        }
        let journal = std::mem::take(&mut c.journal);
        let mut instead = c.instead.take();
        let (result, end) = self.kernel().io.run_step(journal, |io| match instead.as_deref_mut() {
            Some(ReadInstead::Judge(judgement)) => self.judge_in(&mut **judgement, io),
            Some(ReadInstead::Service(read)) => self.read_service_rows_in(read, io),
            None => self.resolve_rows_in(&c.reference, io),
        });
        c.instead = instead;
        // A judgement reports each stream item's own fault inside its result, an unanswered read among them.
        let committed = result.is_ok() && !c.judges();
        if let Some(diverged) = end.diverged {
            return Err(DispatchError::Resume(diverged));
        }
        if let Some(ask) = end.store_asks.into_iter().next() {
            if committed {
                return Err(DispatchError::Kernel(KernelError::Internal(
                    "a resolve committed while it awaited its store driver".to_string(),
                )));
            }
            c.journal = end.journal;
            c.store = match self.store_driver_run(&ask) {
                Ok(driver) => {
                    let call = self.kernel().store_calls.own(&ask);
                    Some(Box::new(self.kernel().store_leg(ask, driver, None, call, self.envelope(), self.origin())))
                }
                Err(message) => {
                    let answer = RuntimeKernel::store_failed(&ask, message);
                    c.journal.push(Exchange::new(ask.request, answer));
                    None
                }
            };
            return self.drive_resolve(c);
        }
        if !end.pending.is_empty() {
            if committed {
                return Err(DispatchError::Kernel(KernelError::Internal(
                    "a resolve committed while it awaited host I/O".to_string(),
                )));
            }
            c.journal = end.journal;
            c.pending = number_requests(&mut c.next_id, end.pending);
            let requests = c.pending.clone();
            return Ok(ResolveProgress::Await {
                continuation: c,
                requests,
            });
        }
        if let Some(ReadInstead::Judge(judgement)) = c.instead.as_deref_mut() {
            judgement.end(result.map(drop).map_err(KernelError::Internal));
            return Ok(ResolveProgress::Done(RowPage { total: 0, rows: Vec::new() }));
        }
        result
            .map(ResolveProgress::Done)
            .map_err(|e| DispatchError::Kernel(KernelError::Internal(e)))
    }

    /// The driver's reply to a resolve's store ask, journaled as the asking step's answer or checked as a seed's. It names
    /// the `call` that carried the ask, which another run's ask opened when this one shares it.
    fn resolve_answered(&self, c: &mut ResolveContinuation, ask: crate::resumable::StoreAsk, call: &str, seed: Option<String>, reply: super::store_park::CallReply) {
        let answer = self.store_answered(&crate::resumable::StoreAsk { key: call.to_string(), ..ask.clone() }, reply);
        match seed {
            Some(origin) => self.kernel().seed_landed(&ask, &answer, &origin),
            None => c.journal.push(Exchange::new(ask.request, answer)),
        }
    }
}
