//! A row-set reference resolved through a host-answered store (EXEC-RENDER-3): the same `@read`-checked
//! resolve as [`RuntimeKernel::resolve_rows`], run as a resumable step so each read it makes is a request the
//! host answers. The step replays with the recorded answers, as a dispatch does.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::resumable::{
    accept_into, accept_replies, number_requests, DispatchError, DispatchOutcomes, Exchange, IoAnswer, IoReply, IoRequest, Progress,
    ResolveContinuation, ResolveProgress, StoreLeg,
};

impl RuntimeKernel {
    fn resolve_rows_in(&self, reference: &RowSetRef, io: &crate::resumable::IoPort) -> Result<RowPage, String> {
        self.turn_here().resolve_rows_in(reference, io)
    }

    pub fn start_resolve_rows(
        &self,
        reference: &RowSetRef,
        session: Option<&str>,
    ) -> Result<ResolveProgress, DispatchError> {
        self.turn_here().start_resolve_rows(reference, session)
    }

    pub fn resume_resolve_rows(
        &self,
        continuation: ResolveContinuation,
        replies: Vec<IoReply>,
    ) -> Result<ResolveProgress, DispatchError> {
        self.turn_here().resume_resolve_rows(continuation, replies)
    }

    fn drive_resolve(&self, c: ResolveContinuation) -> Result<ResolveProgress, DispatchError> {
        self.turn_here().drive_resolve(c)
    }

    fn resolve_answered(&self, c: &mut ResolveContinuation, ask: crate::resumable::StoreAsk, seed: Option<String>, reply: super::store_park::CallReply) {
        self.turn_here().resolve_answered(c, ask, seed, reply)
    }
}

impl crate::kernel::Turn<'_> {
    /// [`Self::resolve_rows`] with the reads it makes asked for the step `io` views: the store's handler asks through `io`.
    fn resolve_rows_in(&self, reference: &RowSetRef, io: &crate::resumable::IoPort) -> Result<RowPage, String> {
        let viewer = self.session_viewer().map_err(|e| e.to_string())?;
        let mut ctx = BindingContext::new();
        ctx.set_user(viewer);
        match io.step_handle().and_then(|step| self.rows.stepped(step)) {
            Some(rows) => rows.resolve_rows(reference, &ctx),
            None => self.rows.resolve_rows(reference, &ctx),
        }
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
        })
    }

    /// Go on with a resolve that returned [`ResolveProgress::Await`], given an answer to each of its requests.
    pub fn resume_resolve_rows(
        &self,
        mut continuation: ResolveContinuation,
        replies: Vec<IoReply>,
    ) -> Result<ResolveProgress, DispatchError> {
        let check = |request: &IoRequest, answer: IoAnswer| self.checked_answer(request, answer);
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
            let seeds = c.seeds.get_or_insert_with(|| self.pending_store_seeds());
            if c.store.is_none() {
                if let Some((origin, ask)) = seeds.pop_front() {
                    c.store = self.seed_leg_for(origin, ask);
                    continue;
                }
            }
            let Some(leg) = c.store.take() else { break };
            let StoreLeg { ask, driver, seed, call, frame } = *leg;
            let Some(driver) = driver else {
                // The driver's pass runs on its frame's worker; a resolve holds no thread: it parks until the reply lands.
                if !call.ready() {
                    c.store = Some(Box::new(StoreLeg { ask, driver: None, seed, call, frame }));
                    return Ok(ResolveProgress::Await { continuation: c, requests: Vec::new() });
                }
                let reply = call.reply().unwrap_or_else(|| Ok(DispatchOutcomes::default()));
                if let Some(error) = super::store_park::driver_failure(&reply) {
                    self.end_store_frame(call.key());
                    return Err(error);
                }
                self.resolve_answered(&mut c, ask, seed, reply);
                continue;
            };
            let driven = match self.contain_dispatch(|| self.drive_resumable(driver)) {
                Ok(driven) => driven,
                Err(error) => {
                    self.store_calls.land(call.key(), &DispatchOutcomes::default());
                    self.end_store_frame(call.key());
                    return Err(error);
                }
            };
            match driven {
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
                        frame,
                    }));
                    return Ok(ResolveProgress::Await {
                        continuation: c,
                        requests,
                    });
                }
                Progress::Done(outcomes) => {
                    let reply = if super::store_park::carries_reply(call.key(), &outcomes) {
                        self.store_calls.land(call.key(), &outcomes);
                        Ok(outcomes)
                    } else {
                        self.store_calls.park(&call);
                        drop(frame);
                        c.store = Some(Box::new(StoreLeg { ask, driver: None, seed, call, frame: None }));
                        continue;
                    };
                    self.resolve_answered(&mut c, ask, seed, reply);
                }
            }
        }
        let journal = std::mem::take(&mut c.journal);
        let (result, end) = self.io.run_step(journal, |io| self.resolve_rows_in(&c.reference, io));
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
                    let call = self.store_calls.own(&ask);
                    Some(Box::new(self.store_leg(ask, driver, None, call)))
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
        result
            .map(ResolveProgress::Done)
            .map_err(|e| DispatchError::Kernel(KernelError::Internal(e)))
    }

    /// The driver's reply to a resolve's store ask, journaled as the asking step's answer or checked as a seed's.
    fn resolve_answered(&self, c: &mut ResolveContinuation, ask: crate::resumable::StoreAsk, seed: Option<String>, reply: super::store_park::CallReply) {
        let answer = match reply {
            Ok(outcomes) => self.store_reply(&ask, &outcomes),
            Err(ended) => self.store_ended(&ask, ended.to_string()),
        };
        match seed {
            Some(origin) => self.seed_landed(&ask, &answer, &origin),
            None => c.journal.push(Exchange::new(ask.request, answer)),
        }
    }
}
