//! A guest's clock and tick passes.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::kernel::session_grant::Act;

/// Milliseconds on the kernel clock, for comparing a viewer's last tick with now; never zero, which marks no tick yet.
#[cfg(not(target_arch = "wasm32"))]
fn guest_ticks_now_ms() -> u64 {
    orbital_core_base::time_util::monotonic_ns() / 1_000_000 + 1
}

#[cfg(target_arch = "wasm32")]
fn guest_ticks_now_ms() -> u64 {
    u64::try_from(orbital_core_base::time_util::now_millis()).unwrap_or(0) + 1
}

impl RuntimeKernel {
    /// `program/live { kind: "guest", guest }` for the host's stream: what the hosted guest `handle`'s own ticks and
    /// completions already ran on the scheduler since the last pass, drained and painted. Steps nothing itself.
    pub fn guest_live_pass(&self, handle: &str) -> Result<GuestTicks, String> {
        self.program_turn().guest_tick_pass(handle)
    }

    /// Where the outcomes of this kernel's due ticks go when no waiter hears them (set at guest open).
    pub(crate) fn set_due_sink(&self, sink: Option<DueSink>) {
        self.settings.due_sink.set(sink);
    }

    pub(crate) fn due_sink(&self) -> Option<DueSink> {
        self.settings.due_sink.get()
    }
}

impl crate::kernel::Turn<'_> {
    /// Admits this turn's session to follow the hosted guest `handle` with `program/live` (EXEC-CONC-7); a host polls
    /// [`RuntimeKernel::guest_live_pass`] only for a handle admitted here.
    pub fn follow_guest(&self, handle: &str) -> Result<(), String> {
        let session = self.guest(&Value::string(handle.to_string()), "program/live").map_err(|refused| refused.error)?;
        session.kernel.followed_by_opener();
        Ok(())
    }

    /// Every hop of the guest `handle`'s kernel since its open (`program/live { kind: "trace", guest }`): refused unless
    /// this turn's session opened it (EXEC-CONC-7), it was opened with `trace`, and no other reader holds its hops.
    pub fn guest_trace_source(&self, handle: &str) -> Result<GuestHops, String> {
        let session = self.guest(&Value::string(handle.to_string()), "program/live").map_err(|refused| refused.error)?;
        let Some(slot) = session.hops else {
            return Err(format!("program/live: guest '{handle}' was not opened with `trace: {{ capacity, everyMs }}`"));
        };
        let Some(held) = slot.lock().take() else {
            return Err(format!("program/live: guest '{handle}' already has a reader of its hops"));
        };
        Ok(GuestHops { slot, held: Some(held) })
    }
}

/// A guest's hop queue between readers: made at open, lent to one reader at a time.
pub(super) type GuestHopSlot = Arc<orbital_core_base::sync::Mutex<Option<crate::kernel::HopSubscription>>>;

pub(super) fn open_guest_hops(guest: &RuntimeKernel, capacity: core::num::NonZeroUsize) -> GuestHopSlot {
    let wake = || {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        crate::os_host::stream_pump::wake_streams();
    };
    Arc::new(orbital_core_base::sync::Mutex::new(Some(guest.hop_feed().subscribe(capacity, Box::new(wake)))))
}

/// The opener's hold on a guest's hops; dropping it returns them to the guest, which keeps gathering.
pub struct GuestHops {
    slot: GuestHopSlot,
    held: Option<crate::kernel::HopSubscription>,
}

impl GuestHops {
    /// Everything pending, hops in `seq` order; `None` when there is nothing.
    pub fn take_all(&self) -> Option<crate::kernel::HopBatch> {
        self.held.as_ref().and_then(crate::kernel::HopSubscription::take_all)
    }
}

impl Drop for GuestHops {
    fn drop(&mut self) {
        *self.slot.lock() = self.held.take();
    }
}

/// Whether a viewer's stream has ticked the guest within [`VIEWER_TICKS_FOR_MS`].
/// When the opener last read a guest it paints, and what the guest's ticks moved since.
pub(super) type GuestOutbox = (Arc<std::sync::atomic::AtomicU64>, Arc<orbital_core_base::sync::Mutex<super::resumable::DispatchOutcomes>>);

fn viewer_watching(viewer_ticked_ms: &std::sync::atomic::AtomicU64) -> bool {
    let last = viewer_ticked_ms.load(Ordering::Relaxed);
    last != 0 && guest_ticks_now_ms().saturating_sub(last) < VIEWER_TICKS_FOR_MS
}

/// A hosted guest's kernel keeps its own clock (G-CROSS-708, EXEC-CONC-7): at each instant its next declared tick
/// is due, the kernel finds the due ticks and hands them to the guest's host ([`super::guest_hosting::GuestHost::due`]).
/// What they move goes to the guest's own streams, as any host's does; a guest its opener paints keeps it in `outbox`
/// for the opener's next pass, and drops it unwatched. The clock stops when the guest closes or is no longer open.
pub(super) fn keep_guest_clock(
    guest: &Arc<RuntimeKernel>,
    guests: std::sync::Weak<GuestTable>,
    handle: String,
    host: &Arc<dyn super::guest_hosting::GuestHost>,
    outbox: Option<GuestOutbox>,
) {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    {
        guest.set_due_sink(outbox.map(|(viewer_ticked_ms, outbox)| -> DueSink {
            Arc::new(move |outcomes: &super::resumable::DispatchOutcomes| {
                if viewer_watching(&viewer_ticked_ms) {
                    outbox.lock().extend(outcomes.iter().cloned());
                    crate::os_host::stream_pump::wake_streams();
                } else {
                    tracing::trace!(target: "almadar:trace:delivery", outcomes = outcomes.len(), receiver = "guest-viewer", reason = "no-viewer-watching", "due tick outcomes dropped");
                }
            })
        }));
        let kernel = Arc::downgrade(guest);
        let host = Arc::downgrade(host);
        guest.keep_guest_clock(Arc::new(move |due| {
            let open = guests.upgrade().is_some_and(|open| open.read().contains_key(&handle));
            match (open, host.upgrade()) {
                (true, Some(host)) => host.due(due),
                _ => {
                    if let Some(kernel) = kernel.upgrade() {
                        kernel.stop_clock();
                    }
                }
            }
        }));
    }
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    drop((guest, guests, handle, host, outbox));
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
impl RuntimeKernel {
    /// The earliest wake of any hosted guest's clock: the program's one host wake folds it into its own (no target
    /// threads, so no kept clock).
    pub fn guests_next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.guests.read().values().filter(|g| g.host.is_some()).filter_map(|g| g.kernel.next_wake_in_ms(now_ms)).min()
    }

    /// The guests' due ticks at one program wake: each hosted guest's tick pass runs, and what it moved waits in the
    /// guest's outbox for its viewer's next pass.
    pub fn guests_wake(&self) {
        let sessions: Vec<GuestSession> = self.guests.read().values().filter(|g| g.host.is_some()).cloned().collect();
        for session in sessions {
            let Some(host) = &session.host else { continue };
            match host.tick_pass() {
                Ok(moved) if viewer_watching(&session.viewer_ticked_ms) => session.outbox.lock().extend(moved),
                Ok(moved) => tracing::trace!(target: "almadar:trace:delivery", outcomes = moved.len(), receiver = "guest-viewer", reason = "no-viewer-watching", "tick pass outcomes dropped"),
                Err(error) => tracing::error!("guest tick pass failed: {error}"),
            }
        }
    }
}

impl TickPass {
    fn step(self, op: Option<crate::kernel::OpId>, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        let done = owed(done);
        in_guest(&guest, move |turn| self.advance(turn, op, done));
    }

    fn advance(mut self, turn: &crate::kernel::Turn<'_>, op: Option<crate::kernel::OpId>, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        let deadline_now = self.deadline_now;
        if self.names.is_none() {
            let names = guest.due_tick_names(self.now_ms, deadline_now, || crate::tick_clock::Calendar::at(deadline_now as i64), self.viewer.as_deref()).collect();
            self.names = Some(names);
        }
        let firing = loop {
            match self.due.pop_front() {
                Some(super::deadlines::DueTick::Interval { trait_name, tick, rows }) => {
                    let (start_trait, start_tick) = (trait_name.clone(), tick.clone());
                    let name = DispatchName::Tick { trait_name: start_trait.clone(), tick: start_tick.clone() };
                    let start = DispatchStart::new(name, move |turn| turn.start_dispatch_tick(&start_trait, None, &start_tick));
                    break Firing { trait_name, tick, session: self.viewer.clone(), start, rows: rows.into_iter().map(Value::string).collect() };
                }
                Some(super::deadlines::DueTick::Armed { trait_name, tick, events }) => {
                    let start_trait = trait_name.clone();
                    let name = DispatchName::Tick { trait_name: start_trait.clone(), tick: tick.clone() };
                    let start = DispatchStart::new(name, move |turn| turn.start_taken_events(&start_trait, events));
                    break Firing { trait_name, tick, session: None, start, rows: Vec::new() };
                }
                Some(super::deadlines::DueTick::Rows { trait_name, tick, session, rows }) => {
                    let reported = rows
                        .iter()
                        .map(|(_, row)| Value::string(if row == super::RUNTIME_SINGLETON { String::new() } else { row.clone() }))
                        .collect::<Vec<_>>();
                    let (start_trait, start_tick) = (trait_name.clone(), tick.clone());
                    let name = DispatchName::Tick { trait_name: start_trait.clone(), tick: start_tick.clone() };
                    let start = DispatchStart::new(name, move |turn| turn.start_tick_rows(&start_trait, &start_tick, &rows));
                    break Firing { trait_name, tick, session, start, rows: reported };
                }
                Some(super::deadlines::DueTick::Failed { trait_name, tick, message }) => guest.note_take_failed(&trait_name, &tick, &message),
                None => match self.names.as_mut().and_then(VecDeque::pop_front) {
                    Some(name) => self.due.extend(guest.take_due_tick(&name, deadline_now)),
                    None => return self.answer(done),
                },
            }
        };
        let Firing { trait_name, tick, session, start, rows } = firing;
        let posting = turn.carrying(guest.host_turn(session.as_deref()));
        let _stamp = self.now.map(|now| posting.hold_stamp(now));
        let _op = op.or_else(|| guest.root_op()).map(|op| posting.enter_op(op));
        let reply = post_to_guest(&posting, session.as_deref(), None, start, None, None);
        reply.when_ready(move |landed| {
            let guest = Arc::clone(&self.session.kernel);
            in_guest(&guest, move |turn| match ticked(landed, &trait_name, &tick) {
                Ok(moved) => {
                    self.starts.push(self.outcomes.len());
                    self.stepped_in.extend(std::iter::repeat_n(session.clone(), moved.len()));
                    self.outcomes.extend(moved);
                    self.ran.push(ran_row(trait_name, tick, rows, session.as_deref()));
                    self.advance(turn, op, done);
                }
                Err(refused) => done(Err(guest_failed(refused))),
            });
        });
    }

    fn answer(self, done: super::guest_hosting::GuestLegDone) {
        let guest = &self.session.kernel;
        let embedded = self.session.route.read().embedded.clone();
        let orbitals = painter_orbitals(guest, &self.outcomes);
        let seed_trait = self.outcomes.first().map(|(t, _)| t.clone()).unwrap_or_default();
        let drafted = draft_answer(guest, &orbitals, &embedded, Stepped { outcomes: &self.outcomes, seed_trait: &seed_trait, event: "", ran_as: RanAs::Each(&self.stepped_in) }, AnswerContext::default()).map(|mut drafted| {
            stamp_owners(&mut drafted.answer, &guest.outcome_owners_in(&self.outcomes, Some(&self.stepped_in), &self.starts), &self.stepped_in, self.viewer.is_some());
            if let Value::Object(fields) = &mut drafted.answer {
                fields.insert("ran".into(), Value::array(self.ran));
            }
            drafted
        });
        deliver_answer(guest, drafted, done);
    }
}

/// The outcomes of one tick firing on a guest with no host.
fn ticked(
    posted: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>,
    trait_name: &str,
    tick: &str,
) -> Result<crate::resumable::DispatchOutcomes, AgentPortFailure> {
    match posted {
        Ok(done) => Ok(done),
        Err(error) => Err(failure(format!("program/tick: tick {tick} of {trait_name}: {error}"))),
    }
}

/// One `ran` row of a guest tick pass: the tick, the rows it ran over and the session it ran in, when one.
pub(in crate::kernel) fn ran_row(trait_name: String, tick: String, rows: Vec<Value>, session: Option<&str>) -> Value {
    let mut row = ValueMap::from_iter([
        ("trait".to_string().into(), Value::string(trait_name)),
        ("tick".to_string().into(), Value::string(tick)),
        ("rows".to_string().into(), Value::array(rows)),
    ]);
    if let Some(session) = session {
        row.insert("session".into(), Value::string(session.to_string()));
    }
    Value::object(row)
}

impl Drop for PassQueued {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// What a tick pass painted, `Null` when nothing, and why a live item of it was withheld.
type PassDone = Box<dyn FnOnce(Result<Value, String>, Option<String>) + Send>;

/// One tick pass of a hosted guest, run in the guest's own turn.
fn paint_pass(session: &GuestSession, host: &dyn super::guest_hosting::GuestHost, handle: &str, asked_op: Option<crate::kernel::OpId>, done: PassDone) {
    let moved = match host.tick_pass() {
        Ok(moved) => moved,
        Err(error) => return done(Err(error), None),
    };
    let mut outcomes = std::mem::take(&mut *session.outbox.lock());
    outcomes.extend(moved);
    let dispatches = host.take_host_dispatches();
    let runs = host.take_parked_runs();
    if outcomes.is_empty() && dispatches.is_empty() && runs.is_empty() {
        return done(Ok(Value::Null), None);
    }
    let embedded = session.route.read().embedded.clone();
    let orbitals = painter_orbitals(&session.kernel, &outcomes);
    let seed_trait = outcomes.first().map(|(t, _)| t.clone()).unwrap_or_default();
    // A tick that changed a field an earlier paint reads repaints it: the guest stands in for the browser
    // (EXEC-ENDPOINT-3a), so its kernel resolves those paints (owner 2026-11-12, G-ORBITAL-CORE-148).
    let rerenders = {
        let turn = session.kernel.host_turn(session.opener_session.as_deref());
        let _op = asked_op.or_else(|| session.kernel.root_op()).map(|op| turn.enter_op(op));
        turn.rerender_stale()
    };
    let drafted = draft_answer(
        &session.kernel,
        &orbitals,
        &embedded,
        Stepped { outcomes: &outcomes, seed_trait: &seed_trait, event: "", ran_as: RanAs::Each(&vec![None; outcomes.len()]) },
        AnswerContext { guest: Some(handle), rerenders: &rerenders, ..Default::default() },
    );
    let drafted = match drafted {
        Ok(drafted) => drafted,
        Err(refused) => return done(Err(refused.error), None),
    };
    let (guest, minter) = (Arc::clone(&session.kernel), host.kernel());
    let viewer = session.viewer_client.lock().clone();
    drafted.judged(&session.kernel, move |answered| {
        let mut answer = match answered {
            Ok(answer) => answer,
            Err(refused) => return done(Err(refused.error), None),
        };
        judge_items(&guest, viewer, minter, dispatches, move |items, fault| {
            if let Value::Object(fields) = &mut answer {
                fields.insert("dispatches".into(), Value::Array(items.into()));
                if !runs.is_empty() {
                    fields.insert("runs".into(), Value::Array(runs.into()));
                }
            }
            // The opener reacts to an item; a pass that painted and emitted nothing (a paused clock accumulating) is no item.
            let empty = |field: &str| {
                answer
                    .get(field)
                    .and_then(Value::as_list)
                    .is_none_or(|items| items.is_empty())
            };
            let nothing = empty("rendered") && empty("emitted") && empty("hostAsks") && empty("dispatches") && empty("runs");
            done(Ok(if nothing { Value::Null } else { answer }), fault)
        });
    });
}

/// The guest host's live items as the guest's viewer may read them, in order, judged by the guest kernel, which owns
/// their rows; `minter` is the host's kernel, which built them. An item that cannot be judged stays behind and `fault`
/// says why.
fn judged_items(
    guest: &RuntimeKernel,
    viewer: Option<&str>,
    minter: &RuntimeKernel,
    items: &[Option<crate::effects::LiveBroadcastItem>],
    step: Option<&orbital_core_eval::evaluator::context::BindingContext>,
) -> (Vec<Value>, Option<String>) {
    let mut fault: Option<String> = None;
    let judged = items
        .iter()
        .filter_map(|item| {
            let Some(item) = item else { return Some(crate::effects::LiveBroadcastItem::host_resync()) };
            let judged = match viewer {
                Some(client) => guest.live_item_to_minted_by(item, client, minter, step),
                None => guest.anonymous_item(item.clone(), step),
            };
            match judged {
                Ok(item) => {
                    if item.is_none() {
                        tracing::trace!(target: "almadar:trace:delivery", receiver = "guest-viewer", client = ?viewer, reason = "filtered-for-guest-viewer", "live item dropped");
                    }
                    item.and_then(|item| item.host_item_value())
                }
                Err(error) => {
                    tracing::debug!(target: "almadar:trace:delivery", receiver = "guest-viewer", client = ?viewer, reason = "unjudgeable", "live item withheld");
                    fault.get_or_insert_with(|| format!("program/live: a guest's live item could not be judged: {error}"));
                    None
                }
            }
        })
        .collect();
    (judged, fault)
}

/// [`judged_items`], told once the store has answered every membership read.
fn judge_items(
    guest: &RuntimeKernel,
    viewer: Option<Arc<str>>,
    minter: Arc<RuntimeKernel>,
    items: Vec<Option<crate::effects::LiveBroadcastItem>>,
    done: impl FnOnce(Vec<Value>, Option<String>) + Send + 'static,
) {
    if items.is_empty() || !guest.reads_by_membership() {
        let (judged, fault) = judged_items(guest, viewer.as_deref(), &minter, &items, None);
        return done(judged, fault);
    }
    guest.program_turn().judge_then(
        move |guest: &RuntimeKernel, step: &orbital_core_eval::evaluator::context::BindingContext| Ok(judged_items(guest, viewer.as_deref(), &minter, &items, Some(step))),
        move |judged| match judged {
            Ok((judged, fault)) => done(judged, fault),
            Err(error) => done(Vec::new(), Some(format!("program/live: a guest's live items could not be judged: {error}"))),
        },
    );
}

impl crate::kernel::Turn<'_> {
    /// `program/live { kind: "guest", guest }`, polled by the host's stream: what an earlier pass of the hosted guest
    /// `handle` painted, and a new pass sent to the guest, which wakes the streams once it has something (EXEC-DIST-14,
    /// EXEC-CONC-7). A guest without a host of its own has no clock to tick on and is refused.
    pub(crate) fn guest_tick_pass(&self, handle: &str) -> Result<GuestTicks, String> {
        let Some(session) = self.kernel().guests.read().get(handle).cloned() else {
            tracing::debug!(target: "almadar:trace:delivery", guest = handle, reason = "guest-gone", "guest stream closed");
            return Ok(GuestTicks::Closed);
        };
        if session.own_stream_only {
            return Err(format!(
                "program/live: guest {handle} was opened with `client: false`, so its viewers follow its own stream (`clientId`) and it keeps nothing for `kind: \"guest\"`"
            ));
        }
        let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
        session.viewer_ticked_ms.store(guest_ticks_now_ms(), std::sync::atomic::Ordering::Relaxed);
        // A stream keeps its session alive, so the guest's own must end for a closed tab's session to be freed.
        if session
            .opener_session
            .as_deref()
            .is_some_and(|opener| self.kernel().session_lives.waits_to_end(opener))
        {
            tracing::debug!(target: "almadar:trace:delivery", guest = handle, reason = "opener-streams-dropped", "guest stream closed");
            return Ok(GuestTicks::Closed);
        }
        let Some(host) = &session.host else {
            return Err(format!(
                "program/live: guest {handle} runs in this kernel with no host of its own, so nothing ticks it"
            ));
        };
        let ready = session.painted.lock().pop_front();
        let polled = Arc::clone(&session.kernel);
        let _call = polled.host_drain();
        // A pass runs what is due when it starts, so one not yet started serves every later poll (EXEC-CONC-16).
        if !session.pass_queued.swap(true, Ordering::AcqRel) {
            let queued = PassQueued(Arc::clone(&session.pass_queued));
            let painted = Arc::clone(&session.painted);
            let done = owed(Box::new(move |answered| {
                let item = match answered {
                    Ok(Value::Null) => return,
                    Ok(answer) => Ok(answer),
                    Err(refused) => Err(refused.message),
                };
                painted.lock().push_back(item);
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                crate::os_host::stream_pump::wake_streams();
            }));
            let (guest, host, handle) = (Arc::clone(&session.kernel), Arc::clone(host), handle.to_string());
            let viewer = session.opener_session.clone();
            let asked_op = self.thread_op();
            in_owner(&guest, viewer.as_deref(), move |_| {
                // A pass whose rows wait for the store stays the queued one, so no later pass overtakes it.
                let held = session.kernel.reads_by_membership().then_some(queued);
                let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
                let painted = Arc::clone(&session.painted);
                let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let parked = Arc::clone(&returned);
                paint_pass(&session, host.as_ref(), &handle, asked_op, Box::new(move |answered, fault| {
                    drop(held);
                    done(answered.map_err(|refused| guest_failed(failure(refused))));
                    // A poll made while the pass was parked posted none, so a parked pass wakes the streams again.
                    let wake = parked.load(Ordering::Acquire) || fault.is_some();
                    if let Some(fault) = fault {
                        painted.lock().push_back(Err(fault));
                    }
                    if wake {
                        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                        crate::os_host::stream_pump::wake_streams();
                    }
                }));
                returned.store(true, Ordering::Release);
            });
        }
        // A host door ends by running what is runnable, a pass an earlier poll posted to a then held process included.
        polled.settle_host_work();
        match ready {
            Some(item) => item.map(GuestTicks::Painted),
            None => Ok(GuestTicks::Idle),
        }
    }

    /// `program/tick { guest }`: one tick pass of a guest with no host of its own, on the asking step's clock: each tick
    /// its clock finds due and its kernel runs ([`RuntimeKernel::tick_runs`]) runs over its rows as a host's tick does,
    /// its asks unprovided. The first pass only starts the clock, as a host's does. A hosted guest's ticks are
    /// its host's (`program/live { kind: "guest" }`), so it is refused. With `session` the pass runs in that client
    /// session (an interval tick of a session trait steps that session's instance); a deadline tick's due rows fire each
    /// in the session that armed it (EXEC-TICK-9), and each `ran` row names the session it ran in when it has one.
    pub(in crate::kernel) fn tick_guest(&self, args: &[Value], handle: &Value) -> Result<Value, AgentPortFailure> {
        let session = self.guest(handle, "program/tick")?;
        if session.host.is_some() {
            return Err(failure(
                "program/tick: a hosted guest is ticked by its host (program/live { kind: \"guest\" }); { guest } ticks a guest with no host of its own",
            ));
        }
        let viewer: Option<Arc<str>> = session_option(args.first(), "program/tick")?.map(Arc::from);
        self.may_name_at_guest_door("program/tick", viewer.as_deref(), Act::Act)?;
        let now_ms = (*self.scratch().dispatch_now.read()).unwrap_or_else(|| self.kernel().clock_now()).max(0.0) as u64;
        let pass = TickPass {
            viewer,
            now_ms,
            deadline_now: self.stamp_now(),
            now: self.guest_now(false),
            names: None,
            due: VecDeque::new(),
            ran: Vec::new(),
            outcomes: Vec::new(),
            stepped_in: Vec::new(),
            starts: Vec::new(),
            session,
        };
        let asked_op = self.thread_op();
        self.guest_work(
            "program/tick",
            args,
            Box::new(move |done| pass.step(asked_op, done)),
        )
    }
}
