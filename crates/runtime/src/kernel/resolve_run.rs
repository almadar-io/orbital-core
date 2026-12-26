//! A row-set reference resolved through a host-answered store (EXEC-RENDER-3): the same `@read`-checked
//! resolve as [`RuntimeKernel::resolve_rows`], run as a resumable step so each read it makes is a request the
//! host answers. The step replays with the recorded answers, as a dispatch does.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::resumable::{
    accept_into, accept_replies, number_requests, DispatchError, DispatchOutcomes, Exchange, IoAnswer, IoReply, IoRequest, Progress,
    ReadInstead, ResolveContinuation, ResolveProgress, ServiceRead, StoreLeg,
};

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

    /// Judge a live push as a resumable step: [`ResolveProgress::Done`] once its frame is filled or given up.
    pub(super) fn start_live_judgement(&self, job: super::JudgeWork) -> Result<ResolveProgress, DispatchError> {
        self.drive_resolve(ResolveContinuation {
            reference: RowSetRef { entity_type: String::new(), ids: Vec::new(), total: 0, query: RowQuery::default() },
            session: None,
            journal: Vec::new(),
            pending: Vec::new(),
            next_id: 0,
            store: None,
            seeds: Some(Default::default()),
            instead: Some(Box::new(ReadInstead::Push(job))),
        })
    }

    fn judge_live_in(&self, job: &super::JudgeWork, io: &crate::resumable::IoPort) -> Result<Option<crate::effects::LiveBroadcastItem>, KernelError> {
        let mut ctx = BindingContext::new();
        self.meter(&mut ctx);
        let ledger = io.step_handle().cloned().map(|step| Arc::new(step) as Arc<dyn orbital_core_eval::evaluator::context::StepLedgerRef>);
        ctx.set_step_role(orbital_core_eval::evaluator::context::StepRole { ledger, ..Default::default() });
        self.kernel().judge_live(job, &ctx)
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
        let mut judged = None;
        let (result, end) = self.kernel().io.run_step(journal, |io| match c.instead.as_deref() {
            Some(ReadInstead::Push(job)) => match self.judge_live_in(job, io) {
                Ok(item) => {
                    judged = item;
                    Ok(RowPage { total: 0, rows: Vec::new() })
                }
                Err(error) => Err(error.to_string()),
            },
            Some(ReadInstead::Service(read)) => self.read_service_rows_in(read, io),
            None => self.resolve_rows_in(&c.reference, io),
        });
        if let Some(diverged) = end.diverged {
            return Err(DispatchError::Resume(diverged));
        }
        if let Some(ask) = end.store_asks.into_iter().next() {
            if result.is_ok() {
                return Err(DispatchError::Kernel(KernelError::Internal(
                    "a resolve committed while it awaited its store driver".to_string(),
                )));
            }
            c.journal = end.journal;
            c.store = match self.store_driver_run(&ask) {
                Ok(driver) => {
                    let call = self.kernel().store_calls.own(&ask, self.running_process());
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
            if result.is_ok() {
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
        if let Some(ReadInstead::Push(job)) = c.instead.take().map(|instead| *instead) {
            let judged = result.map(|_| judged).map_err(KernelError::Internal);
            self.kernel().finish_live_judgement(job, judged);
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
