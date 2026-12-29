//! Entry points: starting, continuing and resuming a dispatch, and the run each one builds.

use super::*;
use crate::kernel::viewer_dispatch::DispatchName;

/// Whether runs open a peak window: while allocation metering is on.
fn peaks_tracked() -> bool {
    orbital_core_base::alloc_meter::metering()
}

/// A run's open peak window, closed with the run's end and counted on its kernel while open (P-049).
#[derive(Debug)]
pub(crate) struct DispatchPeak {
    window: orbital_core_base::alloc_meter::PeakWindow,
    closed: std::sync::atomic::AtomicBool,
    open: Arc<std::sync::atomic::AtomicUsize>,
}

impl DispatchPeak {
    fn open(open: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        open.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { window: orbital_core_base::alloc_meter::PeakWindow::open(), closed: std::sync::atomic::AtomicBool::new(false), open: Arc::clone(open) }
    }

    /// The bytes the run peaked above its start; `None` once read.
    pub(crate) fn close(&self) -> Option<u64> {
        (!self.closed.swap(true, std::sync::atomic::Ordering::Relaxed)).then(|| self.window.close()).flatten()
    }
}

impl Drop for DispatchPeak {
    fn drop(&mut self) {
        self.open.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Held by the outermost entry of a thread on a kernel: a panic unwinding through it puts back what a step sets and unsets
/// with no guard of its own.
pub(crate) struct RestoreOnCrash<'a, 'k>(Option<&'a crate::kernel::Turn<'k>>);

impl Drop for RestoreOnCrash<'_, '_> {
    fn drop(&mut self) {
        if let Some(turn) = self.0.filter(|_| unwinding()) {
            turn.restore_after_crash();
        }
    }
}

#[allow(clippy::let_and_return)]
pub(crate) fn unwinding() -> bool {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    let unwinding = std::thread::panicking();
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    let unwinding = false;
    unwinding
}

/// The first listener a `$MOUNT` announce served, with its outcomes.
type AnnouncedMount = (String, DispatchOutcomes);

/// Due tick rows of one session, each `(state entity, row)`.
type SessionRows = (Option<Arc<str>>, Vec<(String, String)>);

/// What a delivered dispatch records of its sender.
#[derive(Default)]
pub(crate) struct Traced<'a> {
    pub(crate) delivery: Option<&'a DeliveryRecord>,
    pub(crate) log: Option<&'a DispatchLog>,
}

impl crate::kernel::Turn<'_> {
    /// Run a dispatch a host entered on its own thread, a panic in it contained (owner 2026-12-01, "contain per
    /// dispatch"): it answers `crashed` and the kernel serves the next one. A dispatch nested in one this turn runs, or
    /// run by a scheduler thread as a mailbox message, is contained by what encloses it.
    pub(crate) fn contain_dispatch<T, E: From<crate::kernel::call::Down>>(&self, run: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        if self.contained() || self.mailbox().is_some() || crate::kernel::scheduler::on_scheduler_thread() {
            return run();
        }
        let _outermost = self.contain();
        self.take_crash();
        match crate::kernel::owners::contained(run) {
            Ok(ran) => ran,
            Err(cause) => Err(self.kernel().dispatch_crashed(&cause, self.take_crash()).into()),
        }
    }
}

impl RuntimeKernel {
    /// The peak windows open for this kernel's dispatches.
    pub(crate) fn dispatch_peaks_count(&self) -> usize {
        self.dispatch_peaks.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Count a dispatch that panicked on this kernel and report it to the dispatch observer: the one crash record, made by
    /// whichever containment caught it.
    pub(in crate::kernel) fn dispatch_crashed(&self, cause: &str, crashed: Option<u64>) -> crate::kernel::call::Down {
        self.dispatches_crashed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, cause = %cause, "crashed: a dispatch panicked; it is dropped and the kernel serves the next one");
        let error = crate::kernel::call::Down::Crashed(format!("the dispatch panicked and was dropped: {cause}"));
        let observer = self.settings.dispatch_observer.get();
        if let Some(dispatch_id) = crashed.filter(|_| self.settings.trace_switch.read().1) {
            self.take_trace_steps(dispatch_id);
        }
        if let (Some(dispatch_id), Some(observer)) = (crashed, observer) {
            let record = crate::dispatch_trace::DispatchTraceRecord { dispatch_id, seeds: Vec::new(), outcomes: Vec::new(), steps: None, error: Some(error.to_string()) };
            if let Err(again) = crate::kernel::owners::contained(|| if (observer.enabled)() { (observer.completed)(record) }) {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, cause = %again, "crashed: the dispatch observer panicked on a crashed dispatch's record");
            }
        }
        error
    }

    fn take_trace_steps(&self, dispatch_id: u64) -> Option<Vec<crate::dispatch_trace::TraceStep>> {
        let taken = self.trace_steps.lock().remove(&dispatch_id);
        if taken.is_some() {
            self.settings.trace_switch.release();
        }
        taken
    }

    /// The dispatches that crashed on the program's kernels.
    pub(crate) fn dispatches_crashed(&self) -> usize {
        self.dispatches_crashed.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `payload` with each of `params` it does not carry itself: the one merge every route-param read goes through.
    pub(crate) fn merge_route_params(params: Value, payload: Value) -> Value {
        match (params, payload) {
            (Value::Object(params), Value::Object(mut own)) => {
                for (key, value) in params.iter() {
                    if !own.contains_key(key) {
                        own.insert(key.clone(), value.clone());
                    }
                }
                Value::Object(own)
            }
            (params @ Value::Object(_), Value::Null) => params,
            (_, payload) => payload,
        }
    }

    /// EXEC-SEED-7, posted by a host for the tab `client_id` in the route mount `lineage` as `to` names (P-058 step 11 W9):
    /// the `$MOUNT` deliveries run as a dispatch of their own in a lineage of their own, and once every ask they
    /// deferred, and every ask those asks' completions and dispatches deferred, has settled, the seeds run as the next
    /// dispatch, sent to the same mailbox as the same viewer. Nothing waits in between: the settle wakes the seeds. The
    /// host waits on the one reply, the deliveries' outcomes then the seeds'. A mount nothing was sent for carries its
    /// refusal. `by` is the poster's turn: the session or asking run the mount is
    /// for (P-058 step 11 B3).
    #[cfg(feature = "std")]
    pub fn post_route_mount(
        self: &Arc<Self>,
        by: &crate::kernel::Turn<'_>,
        mount: crate::kernel::viewer_dispatch::RouteMount,
        client_id: Option<String>,
        lineage: Option<Arc<super::mount_barrier::MountLineage>>,
        to: crate::kernel::viewer_dispatch::PostTo,
    ) -> crate::kernel::viewer_dispatch::ViewerReply {
        use crate::kernel::viewer_dispatch::{DispatchStart, ViewerDispatch, ViewerReply};
        let crate::kernel::viewer_dispatch::RouteMount { route, crumb, seeds, owed, entity_id, payload, locale, viewer } = mount;
        // The one door of a visitor's mount (EXEC-FIELD-3), worn by the start so a resent one keeps it.
        let as_asked = |start: DispatchStart| match viewer.clone() {
            Some(viewer) => start.around(move |turn, run| {
                let _as_viewer = turn.enter_host_viewer(&viewer);
                run(turn)
            }),
            None => start,
        };
        let mut payload = by.mount_payload(route.as_deref(), &seeds, payload);
        if let Err(error) = self.require_payload(seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())), &mut payload) {
            return ViewerReply::answered(Err(error.into()));
        }
        if let Err(error) = require_awaiting_sidecar(&payload) {
            return ViewerReply::answered(Err(error.into()));
        }
        let announced = match route.as_deref().map(|route| by.route_mount_deliveries(route, crumb.as_deref())).transpose() {
            Err(error) => return ViewerReply::answered(Err(error.into())),
            Ok(deliveries) => deliveries.unwrap_or_default(),
        };
        let seeding: DispatchStart = {
            let row = entity_id.clone();
            let routed = route.is_some();
            let name = match route.clone() {
                Some(route) => DispatchName::Mount { route },
                None => DispatchName::Seeds,
            };
            as_asked(DispatchStart::new(name, move |turn| match routed {
                true => turn.start_dispatch_routed_seeds(&seeds, &owed, row.as_deref(), payload),
                false => turn.start_dispatch_route_mount_owed(None, None, &seeds, &owed, row.as_deref(), payload),
            }))
        };
        let post = |start: DispatchStart, lineage: Option<Arc<super::mount_barrier::MountLineage>>| {
            by.post_dispatch(ViewerDispatch::new(client_id.clone(), lineage, start).in_locale(locale.as_deref()), to)
        };
        let Some(route_name) = route.clone() else {
            return post(seeding, lineage);
        };
        if announced.is_empty() {
            return post(seeding, lineage);
        }
        let announce_lineage = Arc::new(super::mount_barrier::MountLineage::announcing(lineage.clone()));
        let announcing_start: DispatchStart = {
            let row = entity_id;
            as_asked(DispatchStart::new(DispatchName::Announce { route: route_name }, move |turn| turn.start_dispatch_announce(announced, row.as_deref())))
        };
        // The opening is over when its seeds are, not when it is announced: its mark is taken before the announcement can end.
        let keeps = by.thread_session().or_else(|| by.thread_asker()).and_then(|viewer| self.owners.opening_of(&crate::kernel::process::ProcessId::viewer(&viewer)));
        let announce = post(announcing_start, Some(Arc::clone(&announce_lineage)));
        match announce.resend.clone() {
            Some(resend) => {
                let window = super::mount_barrier::AnnounceWindow::of(&announce_lineage);
                let pool = Arc::clone(&self.owners);
                let kernel = Arc::downgrade(self);
                let (outer, mut waiting) = pool.viewer_dispatches_reply_to();
                waiting.resend = Some(resend.clone());
                waiting.origin = by.origin();
                let origin = waiting.origin.clone();
                let op = by.thread_op();
                let keeps = keeps.filter(|_| matches!(resend.to, crate::kernel::process::ProcessId::Session(_)));
                announce.when_ready(move |announced| {
                    let announced = match announced {
                        Err(error) => return outer.send(Err(error)),
                        Ok(announced) => announced,
                    };
                    let session = match &resend.to { crate::kernel::process::ProcessId::Session(id) | crate::kernel::process::ProcessId::Part(id, _) => Some(id.clone()), _ => None };
                    announce_lineage.post_when_settled(kernel, session, op, Box::new(move |_| {
                        drop(window);
                        let mut dispatch = ViewerDispatch::new(client_id, lineage, seeding).in_locale(locale.as_deref());
                        dispatch.origin = origin;
                        dispatch._keeps = keeps;
                        pool.resend(&resend, dispatch).when_ready(move |seeded| {
                            outer.send(seeded.map(|seeded| announced.into_iter().chain(seeded).collect()));
                        });
                    }));
                });
                waiting
            }
            None => announce,
        }
    }

    pub fn resume(
        &self,
        continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_of(&continuation.run.context).resume(continuation, replies)
    }

    /// [`Self::resume`] as the work of `by`'s mailbox message and host answer.
    pub(crate) fn resume_as(
        &self,
        by: &crate::kernel::Turn<'_>,
        continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        by.carrying(self.turn_of(&continuation.run.context)).resume(continuation, replies)
    }

    /// The run of `parked` that made the store ask it waits on: itself, or the first child that did.
    fn asking_run(parked: &DispatchContinuation) -> &DispatchContinuation {
        let mut asking = parked;
        while asking.store.is_none() {
            match asking.children.front() {
                Some(child) => asking = child,
                None => break,
            }
        }
        asking
    }

    /// The edge a dispatch nested in place on the program's kernel would wait on: the asking step and the store call.
    fn nested_store_crossing(parked: &DispatchContinuation, key: &str) -> crate::kernel::owners::NestedCrossing {
        let asking = Self::asking_run(parked);
        let (trait_name, row) = match (asking.run.provisional.as_deref().and_then(super::ParkedCommit::commit), &asking.run.seed, asking.run.plans.front()) {
            (Some(step), ..) => (step.trait_name.clone(), Some(step.entity_id.clone())),
            (None, Some(seed), _) => (seed.seed_scopes.first().cloned().unwrap_or_default(), Some(seed.eid.clone())),
            (None, None, Some(plan)) => (plan.trait_name.clone(), plan.entity_id.clone()),
            (None, None, None) => (String::new(), None),
        };
        let driver = asking.store.as_ref().map_or("", |leg| leg.ask.driver.as_str());
        crate::kernel::owners::NestedCrossing { trait_name, row, to: format!("store driver {driver} (ask {key})"), from: "program".to_string() }
    }

    /// A dispatch parked only on keyed, routed `call-service` asks has reached the declared async boundary: it
    /// commits, and its answer is handled as a message to its process (EXEC-CONC-0). Any other unkeyed ask holds only the
    /// process (EXEC-CONC-1).
    pub(super) fn parked_on_keyed_calls_only(
        continuation: &DispatchContinuation,
        requests: &[PendingRequest],
    ) -> bool {
        continuation.store.is_none()
            && !requests.is_empty()
            && requests.iter().all(|pending| match &pending.request {
                IoRequest::CallService {
                    key: Some(_),
                    site: Some(site),
                    ..
                } => {
                    let routes = &site.emit;
                    routes.success.is_some()
                        || routes.failure.is_some()
                        || routes.cancelled.is_some()
                        || routes.on_message.is_some()
                }
                _ => false,
            })
    }

    pub(super) fn continuation_of(run: DispatchRun) -> DispatchContinuation {
        DispatchContinuation {
            run,
            journal: Vec::new(),
            pending: Vec::new(),
            next_id: 0,
            reads: Default::default(),
            store: None,
            own: None,
            seeds: None,
            running: false,
            asks_open: false,
            held: None,
            host_hold: None,
            keyed: None,
            children: Default::default(),
            #[cfg(feature = "wire-drivers")]
            socket: None,
        }
    }

    /// One step's firing of `tick_name` on `row` (the singleton for none): its state on the row for a keyed trait and
    /// on the singleton otherwise, as the row it covers in a tick's run (EXEC-TICK-5, [`RuntimeKernel::tick_rows`]).
    fn step_tick_plan(&self, trait_name: &str, row: Option<&str>, tick_name: &str) -> SeedPlan {
        let mut plan = Self::tick_plan(trait_name, Some(row.unwrap_or(crate::process_result::RUNTIME_SINGLETON)), tick_name, false);
        if let (false, Some(seed)) = (self.program().listeners.is_keyed(trait_name), plan.tick.as_mut()) {
            seed.state_entity = crate::process_result::RUNTIME_SINGLETON.into();
        }
        plan
    }

    /// The firing of a deadline tick on one row it took off the table: the row as the tick's run over every row would
    /// have stepped it (EXEC-TICK-5), its state held under `state_entity`.
    fn due_tick_plan(trait_name: &str, state_entity: &str, row: &str, tick_name: &str) -> SeedPlan {
        let mut plan = Self::tick_plan(trait_name, Some(state_entity), tick_name, false);
        plan.entity_id = (!row.is_empty() && row != crate::process_result::RUNTIME_SINGLETON).then(|| row.to_string());
        plan
    }

    fn tick_plan(trait_name: &str, entity_id: Option<&str>, tick_name: &str, due: bool) -> SeedPlan {
        SeedPlan {
            trait_name: trait_name.to_string(),
            entity_id: entity_id.map(str::to_string),
            event_name: orbital_core_base::bus_event::tick_event_key(tick_name),
            payload: Value::Null,
            delivery: None,
            log: None,
            lifecycle_targets: Vec::new(),
            tick: Some(TickSeed {
                name: tick_name.into(),
                state_entity: entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON).into(),
                all_rows: entity_id.is_none(),
                due,
                judged: false,
                caller_cascades: false,
            }),
            program: false,
        }
    }

}

/// Run before a payload's `_awaitingInit` is split off, so a malformed one is never read as an empty mount.
pub(super) fn require_awaiting_sidecar(payload: &Value) -> Result<(), KernelError> {
    match crate::kernel::awaiting_sidecar_refusal(payload) {
        Some(refusal) => Err(KernelError::PayloadInvalid(refusal.to_string())),
        None => Ok(()),
    }
}

impl crate::kernel::Turn<'_> {
    /// A cost scope for a dispatch an enabled observer wants measured (EXEC-COST-1, EXEC-DIST-14).
    pub(super) fn observed_cost_scope(&self) -> Option<crate::kernel::CostScope> {
        if !self.kernel().settings.trace_switch.wanted() {
            return None;
        }
        let observer = self.kernel().settings.dispatch_observer.get()?;
        ((observer.enabled)() && (observer.cost)()).then(|| self.cost_scope())
    }

    pub(crate) fn restore_on_crash(&self) -> RestoreOnCrash<'_, '_> {
        RestoreOnCrash((!self.nested_here()).then_some(self))
    }

    /// Put back what the step a panic unwound through set and never unset: its call site, its staged identity, theme,
    /// `mem/*`, gpu and worklist changes are dropped as an uncommitted step's are, the deliveries it held for later are
    /// dropped, and a provisional transition it had not reached goes back to the state it left.
    fn restore_after_crash(&self) {
        self.kernel().io.set_call_site(None);
        *self.scratch().step_site.write() = None;
        *self.scratch().step_frame.write() = None;
        self.scratch().render_scopes.write().clear();
        *self.scratch().drawing.write() = None;
        self.scratch().program_inbox.write().clear();
        self.scratch().asker_inbox.write().clear();
        self.scratch().isolated_directives.write().clear();
        if let Some(dispatch) = self.held_dispatch() {
            self.kernel().end_dispatch_mem(dispatch);
            self.note_crash(dispatch);
        }
        *self.scratch().held_origin.write() = None;
        self.settle_identity(false);
        self.settle_theme(false);
        self.settle_locale(false);
        self.settle_mem(false);
        self.settle_gpu(false);
        self.settle_kernel_step();
        let unreached = self.scratch().suspended_commit.write().take();
        if let Some(commit) = unreached {
            self.kernel().return_unmoved(&commit);
        }
    }

    /// Dispatch an event with full cross-trait listener fan-out, mirroring the canonical
    /// runtime's EventBus. The target trait processes the event; then every trait whose
    /// `listens` matches `(event, source-trait)` processes its triggered event, and any
    /// `emit` effect fans out the same way. Returns one outcome per processed trait, in
    /// dispatch order, so the caller merges their effects into a single response. Every delivery runs; the step
    /// caps bound cycles (EXEC-QUEUE-4).
    ///
    /// This is the single dispatch entry point the client bridge and server route call —
    /// `process_event` is the single-trait primitive it builds on. Without this, a user
    /// event sent to one trait (e.g. a "New Item" button's `CREATE`) never reaches the
    /// modal trait that *listens* for it, so nothing happens (RS-G20).
    pub(crate) fn dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.dispatch_continuing(trait_name, entity_id, event_name, payload, None, None)
    }

    /// [`Self::dispatch`] for a request that continues a client-begun dispatch: `delivery` is the
    /// target's `@event` and `log` its `@prevEvents`/`@prevStates` so far (`EventRequest.delivery`
    /// / `.dispatch_log`). `None` for both is a direct dispatch.
    pub(crate) fn dispatch_continuing(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.dispatch_entered(trait_name, entity_id, event_name, payload, delivery, log)
    }

    pub(super) fn dispatch_entered(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.contain_dispatch(move || self.dispatch_entered_uncontained(trait_name, entity_id, event_name, payload, delivery, log))
    }

    fn dispatch_entered_uncontained(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        let target = entity_id.map(|row| (trait_name, row));
        let (trait_name, entity_id, event_name) = (trait_name.to_string(), entity_id.map(str::to_string), event_name.to_string());
        let (delivery, log) = (delivery.cloned(), log.cloned());
        self.host_entry()?.event(target, trait_name, event_name, move |kernel, trait_name, event_name| kernel.start_dispatch(&trait_name, entity_id.as_deref(), &event_name, payload, delivery.as_ref(), log.as_ref()))
    }

    #[cfg(test)]
    pub(crate) fn dispatch_program(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.contain_dispatch(move || self.dispatch_program_uncontained(trait_name, event_name, payload))
    }

    #[cfg(test)]
    fn dispatch_program_uncontained(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        let (trait_name, event_name) = (trait_name.to_string(), event_name.to_string());
        self.host_entry()?.event(None, trait_name, event_name, move |kernel, trait_name, event_name| kernel.start_dispatch_program(&trait_name, &event_name, payload))
    }

    /// An inbound delivery's dispatch: it holds the program's authority only when this turn is a program step
    /// (EXEC-FIELD-3).
    pub(crate) fn start_dispatch_program(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_dispatch(trait_name, None, event_name, payload, None, None)
    }

    /// The traits of `candidates` whose held state has an arm for `event`, in the order given: who a
    /// request that names no trait is delivered to. JS twin: `evaluateOrbitalEvent`'s discovery
    /// (`canHandleEvent`).
    pub fn discover_handlers(
        &self,
        candidates: &[String],
        entity_id: Option<&str>,
        event_name: &str,
    ) -> Vec<String> {
        let eid = entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
        let viewer = self.thread_session();
        candidates
            .iter()
            .filter(|t| {
                // A viewer's turn does not read the program's state: a program-wide trait with an arm for the event is
                // sent it, and its owner judges the state.
                if viewer.is_some() && self.kernel().program_side(t, eid) {
                    return self.kernel().trait_declares(t, event_name);
                }
                self.current_state_of(t, Some(eid)).is_some_and(|state| self.kernel().trait_handles(t, &state, event_name))
            })
            .cloned()
            .collect()
    }

    /// The held state of each of `traits` (its initial one while untouched); an unknown trait has no entry.
    pub fn held_states(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
    ) -> HashMap<String, String> {
        let eid = entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
        traits
            .iter()
            .filter_map(|t| Some((t.clone(), self.current_state_of(t, Some(eid))?)))
            .collect()
    }

    /// [`Self::dispatch`] to each of `traits` as its own seed, in order, with the shared `payload`.
    pub(crate) fn dispatch_each(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.contain_dispatch(move || self.dispatch_each_uncontained(traits, entity_id, event_name, payload))
    }

    fn dispatch_each_uncontained(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        let (traits, entity_id, event_name) = (traits.to_vec(), entity_id.map(str::to_string), event_name.to_string());
        let name = DispatchName::Each { event: event_name.clone() };
        self.host_entry()?.run(name, move |kernel| kernel.start_dispatch_each(&traits, entity_id.as_deref(), &event_name, payload, None, None))
    }

    /// [`Self::dispatch_each`] as a resumable dispatch.
    pub(crate) fn start_dispatch_each(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        mut payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        require_awaiting_sidecar(&payload)?;
        self.kernel().require_payload(traits.iter().map(|t| (t.as_str(), event_name)), &mut payload)?;
        self.kernel().require_sent(delivery)?;
        let run = self.run_of_each(traits, entity_id, event_name, payload, delivery, log)?;
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    #[cfg(test)]
    /// A mount batch (`EventRequest.mount`): each seed runs its own lifecycle event, in
    /// order, with the shared `payload`. The client's mount (`_awaitingInit`) is synced
    /// once against every seed, so no seed's held delivery leaves before its own step.
    /// A seed naming no registered trait is skipped. JS twin: `evaluateOrbitalEvent`'s
    /// `request.mount` branch.
    pub(crate) fn dispatch_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.dispatch_route_mount(None, seeds, entity_id, payload)
    }

    #[cfg(test)]
    /// [`Self::dispatch_mount`] for a batch that opens `route`: the traits that listen for `$MOUNT` are delivered it, with the
    /// page's `{ page, route, traits, entities }`, and settle before the first seed runs (EXEC-SEED-7).
    pub(crate) fn dispatch_route_mount(
        &self,
        route: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.dispatch_route_mount_crumbed(route, None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_route_mount`] for a route a `(navigate path payload { crumb })` opened: `$MOUNT` carries `crumb`.
    pub(crate) fn dispatch_route_mount_crumbed(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.contain_dispatch(move || self.dispatch_route_mount_uncontained(route, crumb, seeds, entity_id, payload))
    }

    fn dispatch_route_mount_uncontained(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        require_awaiting_sidecar(&payload)?;
        let mut payload = self.mount_payload(route, seeds, payload);
        self.kernel().require_payload(
            seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())),
            &mut payload,
        )?;
        let announced = match route {
            Some(route) => self.route_mount_deliveries(route, crumb)?,
            None => VecDeque::new(),
        };
        let mut outcomes = Vec::new();
        let _op = if self.thread_op().is_none() { self.kernel().root_op().map(|op| self.enter_op(op)) } else { None };
        if let Some(route) = route {
            if !announced.is_empty() {
                let lineage = Arc::new(super::mount_barrier::MountLineage::announcing(self.thread_lineage()));
                let _window = super::mount_barrier::AnnounceWindow::of(&lineage);
                let row = entity_id.map(str::to_string);
                outcomes.extend(self.host_entry()?.run(DispatchName::Announce { route: route.to_string() }, move |kernel| {
                    let _mount = kernel.in_lineage(Some(lineage));
                    kernel.start_dispatch_announce(announced, row.as_deref())
                })?);
            }
        }
        self.declare_boot_mount(route, seeds, &payload);
        let (seeds, row) = (seeds.to_vec(), entity_id.map(str::to_string));
        let name = match route {
            Some(route) => DispatchName::Mount { route: route.to_string() },
            None => DispatchName::Seeds,
        };
        outcomes.extend(self.host_entry()?.run(name, move |kernel| {
            kernel.admit_entry()?;
            kernel.drive_entry(RuntimeKernel::continuation_of(kernel.run_of_mount(&seeds, &HashSet::new(), row.as_deref(), payload)?))
        })?);
        Ok(outcomes)
    }

    /// The `$MOUNT` a browser kernel delivers itself when it opens `route` (EXEC-SEED-7): only to the `[client]` route
    /// traits a browser runs, the listeners a host leaves to it ([`Self::without_browser_listeners`]); every other
    /// listener's is the host's, from the route the first posted leg names. The first listener served and the outcomes,
    /// or `None` when no browser-run trait listens.
    pub(crate) fn announce_browser_run_mount(
        &self,
        route: &str,
        crumb: Option<&str>,
    ) -> Result<Option<AnnouncedMount>, KernelError> {
        self.contain_dispatch(move || self.announce_browser_run_mount_uncontained(route, crumb))
    }

    fn announce_browser_run_mount_uncontained(
        &self,
        route: &str,
        crumb: Option<&str>,
    ) -> Result<Option<AnnouncedMount>, KernelError> {
        let browser_run = self.kernel().browser_run_traits();
        let deliveries: VecDeque<CascadeItem> = self
            .route_mount_deliveries(route, crumb)?
            .into_iter()
            .filter(|d| browser_run.contains(&d.trait_name))
            .collect();
        let Some(first) = deliveries.front().map(|d| d.trait_name.clone()) else {
            return Ok(None);
        };
        let lineage = Arc::new(super::mount_barrier::MountLineage::announcing(self.thread_lineage()));
        let _window = super::mount_barrier::AnnounceWindow::of(&lineage);
        Ok(Some((first, self.host_entry()?.run(DispatchName::Announce { route: route.to_string() }, move |kernel| {
            let _mount = kernel.in_lineage(Some(lineage));
            kernel.start_dispatch_announce(deliveries, None)
        })?)))
    }

    /// [`Self::dispatch_continuing`] as a resumable dispatch: it runs until it needs I/O it has no
    /// answer for and returns [`Progress::Await`] with the requests, or [`Progress::Done`] with the outcomes.
    pub(crate) fn start_dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_dispatch_as(trait_name, entity_id, event_name, payload, Traced { delivery, log }, false)
    }

    /// [`Self::start_dispatch`] for the completion of a keyed ask: `program_step` is whether the step that made the ask
    /// was the program's, and the completion then runs as one (EXEC-FIELD-3). So does a dispatch a program step makes in
    /// the program session.
    pub(crate) fn start_dispatch_as(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        mut payload: Value,
        traced: Traced<'_>,
        program_step: bool,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let Traced { delivery, log } = traced;
        self.admit_entry()?;
        let hold = self.hold_host_run(trait_name, entity_id)?;
        self.kernel().ensure_trait_loaded(trait_name)?;
        if !delivery.is_some_and(|record| self.posted_maps(trait_name, event_name, record)) {
            self.kernel().require_payload([(trait_name, event_name)], &mut payload)?;
        }
        self.kernel().require_sent(delivery)?;
        // EXEC-DIST-9: every delivery into a program-wide trait steps its one instance; placement grants no authority.
        let delivered_in = self.kernel().program_side(trait_name, entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON));
        let mut run = self.run_of_dispatch(trait_name, entity_id, event_name, payload, delivery, log);
        run.continues_program_step |= program_step || (self.program_step() && self.thread_session().is_none());
        run.delivered_in = delivered_in;
        let mut continuation = RuntimeKernel::continuation_of(run);
        continuation.host_hold = hold.map(Box::new);
        self.drive_entry(continuation)
    }

    /// [`Self::dispatch_mount`] as a resumable dispatch.
    #[cfg(test)]
    pub(crate) fn start_dispatch_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_dispatch_route_mount_crumbed(None, None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_route_mount`] as a resumable dispatch, for a route a `(navigate path payload { crumb })` opened: `$MOUNT` carries `crumb`.
    pub(crate) fn start_dispatch_route_mount_crumbed(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_dispatch_route_mount_owed(route, crumb, seeds, &HashSet::new(), entity_id, payload)
    }

    /// [`Self::start_dispatch_route_mount_crumbed`] where `owed` names the browser-run seeds the browser posted to this
    /// host because their step owes it (EXEC-DIST-2): those run here, every other browser-run seed is left to the browser.
    pub(crate) fn start_dispatch_route_mount_owed(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        owed: &HashSet<String>,
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let mut payload = self.mount_payload(route, seeds, payload);
        self.admit_entry()?;
        self.kernel().require_payload(
            seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())),
            &mut payload,
        )?;
        let run = self.run_of_route_mount(route, crumb, seeds, owed, entity_id, payload)?;
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    /// The seeds of a route mount whose `$MOUNT` was already announced: a route mount declares no boot mount, so the
    /// instances its listeners wrote stay (EXEC-SEED-7), as [`Self::dispatch_route_mount_crumbed`] keeps them.
    pub(in crate::kernel) fn start_dispatch_routed_seeds(
        &self,
        seeds: &[MountSeed],
        owed: &HashSet<String>,
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let mut payload = self.mount_payload(None, seeds, payload);
        self.admit_entry()?;
        self.kernel().require_payload(seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())), &mut payload)?;
        let run = self.run_of_mount(seeds, owed, entity_id, payload)?;
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    pub(in crate::kernel) fn start_dispatch_announce(
        &self,
        deliveries: VecDeque<CascadeItem>,
        entity_id: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        let mut run = self.run_of_mount(&[], &HashSet::new(), entity_id, Value::Null)?;
        run.preamble = Some(Box::new(Preamble {
            row: entity_id.map(str::to_string),
            deliveries,
        }));
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    fn run_of_route_mount(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        owed: &HashSet<String>,
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<DispatchRun, KernelError> {
        self.declare_boot_mount(route, seeds, &payload);
        let mut run = self.run_of_mount(seeds, owed, entity_id, payload)?;
        if let Some(route) = route {
            let deliveries = self.route_mount_deliveries(route, crumb)?;
            if !deliveries.is_empty() {
                run.preamble = Some(Box::new(Preamble {
                    row: entity_id.map(str::to_string),
                    deliveries,
                }));
            }
        }
        Ok(run)
    }

    /// Go on with a dispatch that returned [`Progress::Await`], given an answer to each of its requests.
    pub(crate) fn resume(
        &self,
        continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let framed = continuation.run.isolated.then(|| continuation.dispatch_id());
        let driven = self.contain_dispatch(move || self.resume_uncontained(continuation, replies));
        self.end_framed_run(framed, &driven);
        driven
    }

    /// A dry isolated run that ended, however it ended, puts back what its trait held, in the message that ended it.
    fn end_framed_run(&self, framed: Option<u64>, driven: &Result<Progress<DispatchOutcomes>, DispatchError>) {
        if matches!(driven, Ok(Progress::Await { .. })) {
            return;
        }
        let restore = framed.and_then(|dispatch| self.kernel().introspect.step_restores.lock().remove(&dispatch));
        if let Some(restore) = restore {
            self.restore_isolated_step(restore);
        }
        let end = framed.and_then(|dispatch| self.kernel().introspect.step_ends.lock().remove(&dispatch));
        if let Some(end) = end {
            end(self, match driven {
                Ok(Progress::Done(outcomes)) => Ok(outcomes.clone()),
                Ok(Progress::Await { .. }) => return,
                Err(error) => Err(error.to_string()),
            });
        }
    }

    fn resume_uncontained(
        &self,
        mut continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(asks) = continuation.run.context.take_asks() {
            asks.resumed();
        }
        self.admit_entry()?;
        continuation.asks_open = false;
        drop(continuation.held.take());
        accept_into(&mut continuation, replies, &|request, answer| {
            self.kernel().checked_answer(request, answer)
        })?;
        self.drive_entry(continuation)
    }

    /// Drive a dispatch: one parked on a host ask holds only its own process, whose other messages wait for it; a
    /// yielded one is its process's next message.
    pub(super) fn drive_entry(
        &self,
        continuation: DispatchContinuation,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let framed = continuation.run.isolated.then(|| continuation.dispatch_id());
        let driven = self.contain_dispatch(move || self.drive_entry_uncontained(continuation));
        self.end_framed_run(framed, &driven);
        driven
    }

    fn drive_entry_uncontained(
        &self,
        mut continuation: DispatchContinuation,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let _restore = self.restore_on_crash();
        let outermost = !self.nested_here();
        continuation.running = false;
        let driven = loop {
            match self.drive_resumable(continuation)? {
                // A viewer's dispatch run as its session's message that sent a unit to another owner ends its turn and
                // gives the thread back; the session keeps its turn, as for a store call (P5-4). A reply already landed
                // goes on and applies it; a drive that cannot park waits for it in the scheduler.
                Progress::Await { continuation: mut parked, requests } if requests.is_empty() && parked.parked_on_owner_call().is_some() => {
                    let waits = parked.parked_on_owner_call().is_some_and(|slot| !slot.ready());
                    if waits && outermost && self.parks_here() {
                        let session = self.hold_parked_turn(parked.run.context.session(), RuntimeKernel::called_instance(&parked.run), None);
                        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                        self.schedule_point("reply-wait");
                        parked.held = session.map(Box::new);
                        return Ok(Progress::Await { continuation: parked, requests: Vec::new() });
                    }
                    let slot = parked.parked_on_owner_call().filter(|_| waits).map(Arc::clone);
                    if let Some(slot) = slot {
                        // A turn that may not park here hands its await up: only a host's thread outside any turn waits.
                        if crate::kernel::scheduler::in_turn() {
                            break Progress::Await { continuation: parked, requests: Vec::new() };
                        }
                        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                        self.schedule_point("reply-wait");
                        let _wait = self.kernel().owner_pool().wait_holding(&parked, None, &self.origin());
                        if let Err(error) = self.wait_as_host(&[crate::kernel::owners::ChildWait::Owner(slot)]) {
                            self.observe_dispatch(&parked.run, Some(error.to_string()));
                            return Err(DispatchError::Kernel(error));
                        }
                    }
                    continuation = parked;
                }
                // A run whose children (EXEC-CONC-1a) are all parked, each on its store call or its call to another owner,
                // parks on all of them with one wake, or its outermost drive waits in place for the first reply (P-058 L7).
                Progress::Await { continuation: mut parked, requests }
                    if requests.is_empty() && outermost && RuntimeKernel::parked_on_children(&parked) =>
                {
                    let waits = RuntimeKernel::child_waits(&parked);
                    if !RuntimeKernel::parked_reply_ready(&parked) {
                        let parks = self.parks_here();
                        if !parks && crate::kernel::scheduler::in_turn() {
                            break Progress::Await { continuation: parked, requests: Vec::new() };
                        }
                        let session = if parks {
                            self.hold_parked_turn(parked.run.context.session(), RuntimeKernel::called_instance(&parked.run), None)
                        } else {
                            self.hold_session_turn(parked.run.context.session())
                        };
                        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                        self.schedule_point("reply-wait");
                        if parks {
                            parked.held = session.map(Box::new);
                            return Ok(Progress::Await { continuation: parked, requests: Vec::new() });
                        }
                        let _wait = self.kernel().owner_pool().wait_holding(&parked, session.as_ref(), &self.origin());
                        if let Err(error) = self.wait_as_host(&waits) {
                            self.observe_dispatch(&parked.run, Some(error.to_string()));
                            return Err(DispatchError::Kernel(error));
                        }
                        drop(session);
                    }
                    continuation = parked;
                }
                Progress::Await {
                    continuation: mut parked,
                    requests,
                } if requests.is_empty() && parked.parked_on_call().is_some() => {
                    // A reply already in is taken where the outermost drive stands: nothing is lent or given up (P-058 L1).
                    let call = parked.parked_on_call().cloned().filter(|call| !(call.ready() && outermost));
                    if let Some(call) = call {
                        if outermost {
                            let parks = !call.ready() && self.parks_here();
                            if !parks && !call.ready() && crate::kernel::scheduler::in_turn() {
                                break Progress::Await { continuation: parked, requests: Vec::new() };
                            }
                            // The session keeps its turn while it waits (owner 2026-11-30, Q1).
                            let session = if parks {
                                self.hold_parked_turn(parked.run.context.session(), RuntimeKernel::suspended_instance(&parked.run), Some(&call))
                            } else {
                                self.hold_session_turn(parked.run.context.session())
                            };
                            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                            self.schedule_point("reply-wait");
                            // A viewer's dispatch run as its session's message ends its turn here and gives the thread back
                            // (P5-4): its rest goes to the front of the mailbox once the call's reply lands.
                            if parks {
                                parked.held = session.map(Box::new);
                                return Ok(Progress::Await { continuation: parked, requests: Vec::new() });
                            }
                            let _wait = self.kernel().owner_pool().wait_holding(&parked, session.as_ref(), &self.origin());
                            if let Err(error) = self.wait_as_host(&[crate::kernel::owners::ChildWait::Store(call.clone())]) {
                                call.give_up();
                                self.observe_dispatch(&parked.run, Some(error.to_string()));
                                return Err(DispatchError::Kernel(error));
                            }
                        } else {
                            // A nested crossing holds the thread the reply needs, whatever kernel it runs on (owner 2026-12-02).
                            let edge = RuntimeKernel::nested_store_crossing(&parked, call.key());
                            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, "owner:nested-crossing-refused");
                            call.give_up();
                            self.observe_dispatch(&parked.run, Some(edge.to_string()));
                            return Err(DispatchError::Kernel(KernelError::NestedCrossing(edge)));
                        }
                    }
                    continuation = parked;
                }
                driven => break driven,
            }
        };
        match driven {
            Progress::Await {
                mut continuation,
                requests,
            } => {
                if RuntimeKernel::parked_on_keyed_calls_only(&continuation, &requests) {
                    let keys = requests
                        .iter()
                        .filter_map(|pending| match &pending.request {
                            IoRequest::CallService { key: Some(key), site, .. } => Some((self.kernel().completion_receiver_for(site.as_ref(), None, &continuation.run.context), key.clone())),
                            _ => None,
                        })
                        .collect();
                    continuation.keyed = Some(Box::new(self.kernel().hold_keys(keys)));
                    drop(continuation.host_hold.take());
                } else {
                    continuation.keyed = None;
                    if requests.is_empty() {
                        continuation.running = true;
                    } else if outermost {
                        continuation.asks_open = true;
                        continuation.held = self.hold_parked_owner(continuation.run.context.session()).map(Box::new);
                    }
                }
                // The host answers these asks outside this drive: each keyed one is held as made by this run (EXEC-FIELD-3).
                if let Some(asks) = continuation.run.context.take_asks() {
                    asks.resumed();
                }
                let viewerless_tick = crate::kernel::Turn::viewerless_tick(continuation.run.seed.as_ref().is_some_and(|seed| seed.tick.is_some()), continuation.run.context.session_held());
                let seam = continuation.run.program || viewerless_tick;
                let program_step = seam || continuation.run.seed.as_ref().is_some_and(|seed| seed.authority);
                let asks = self.hold_ask_context(&continuation.run.context, program_step, seam, &requests);
                continuation.run.context.hold_asks(asks);
                Ok(Progress::Await {
                    continuation,
                    requests,
                })
            }
            done => Ok(done),
        }
    }

    /// Whether a step is a tick no session owns: a program-wide trait's tick, which is the program's.
    pub(in crate::kernel) fn viewerless_tick(tick: bool, session: Option<&std::sync::Arc<str>>) -> bool {
        tick && session.is_none()
    }

    /// Whether a mount of `trait_name` from this thread is the kernel's own boot mount: the program acting.
    pub(in crate::kernel) fn program_session_step(&self, trait_name: &str) -> bool {
        // EXEC-FIELD-1: the signed-out program session's own mount of one of its `boot` traits. A mount run for a viewer
        // (signed in or not) or by a signed-in program session stays a viewer step.
        !self.kernel().effect_executor.environment().is_client()
            && self.thread_session().is_none()
            && self.kernel().program_wide(trait_name)
            && self.unasked_program_session()
    }

    pub(super) fn run_of_dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> DispatchRun {
        let (event_name, payload) =
            match self.guest_control_delivery(trait_name, entity_id, event_name, &payload) {
                Some(delivered) => delivered,
                None => (event_name.to_string(), payload),
            };
        let lifecycle_targets = orbital_core_base::events::is_bus_excluded_event(&event_name)
            .then(|| trait_name.to_string())
            .into_iter()
            .collect();
        tracing::debug!(target: "almadar:runtime:request-row", trait_name, event = %event_name, entity_id = ?entity_id, delivered = delivery.is_some(), "request:dispatch");
        // A request naming the row its input's own `per` listen names is that listen's delivery too (EXEC-DIST-9).
        let names_its_listen_row = |row: &str| {
            self.kernel().program_side(trait_name, row) && self.listen_row_of_request(trait_name, &event_name, &payload).as_deref() == Some(row)
        };
        if entity_id.is_none_or(|row| row == crate::process_result::RUNTIME_SINGLETON || (delivery.is_none() && names_its_listen_row(row))) {
            let items = match delivery {
                Some(record) => self.posted_keyed_deliveries(trait_name, &event_name, record),
                None => self.program_request_delivery(trait_name, &event_name, &payload).map(|item| vec![item]),
            };
            if let Some(items) = items {
                let mut run = self.run_of(Vec::new());
                run.program_deliveries = VecDeque::from(items);
                return run;
            }
        }
        self.run_of(vec![SeedPlan {
            trait_name: trait_name.to_string(),
            entity_id: entity_id.map(str::to_string),
            event_name,
            payload,
            delivery: delivery.cloned(),
            log: log.cloned(),
            lifecycle_targets,
            tick: None,
            program: false,
        }])
    }

    /// One firing of `tick_name` on `trait_name` as a resumable dispatch. With no `entity_id` it runs over
    /// every row of the trait's entity (the kernel asks the host to list them); the trait's state is held
    /// under `entity_id`, else the singleton. JS twin: `OrbitalServerRuntime.executeTick`.
    pub(crate) fn start_dispatch_tick(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.contain_dispatch(move || self.start_dispatch_tick_uncontained(trait_name, entity_id, tick_name, false))
    }

    /// One firing on the instance `entity_id`, its emits left to the caller ([`TickSeed::caller_cascades`]).
    pub(crate) fn start_tick_step(&self, trait_name: &str, entity_id: &str, tick_name: &str) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.contain_dispatch(move || self.start_tick(trait_name, Some(entity_id), tick_name, false, true))
    }

    /// The write leg of a firing another kernel judged ([`RuntimeKernel::judged_where_fired`]): its effects run on the
    /// instance and row it carried.
    pub(crate) fn start_judged_tick(&self, trait_name: &str, entity_id: &str, tick_name: &str) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.contain_dispatch(move || {
            self.admit_entry()?;
            self.load_trait(trait_name)?;
            let mut plan = RuntimeKernel::tick_plan(trait_name, Some(entity_id), tick_name, false);
            if let Some(tick) = plan.tick.as_mut() {
                tick.judged = true;
            }
            let _op = if self.thread_op().is_none() { self.kernel().root_op().map(|op| self.enter_op(op)) } else { None };
            self.drive_entry(RuntimeKernel::continuation_of(self.run_of(vec![plan])))
        })
    }

    /// The firing of a due tick its message runs (P-058 L4): the rows it sends other processes are chains of that firing.
    pub(crate) fn start_due_tick(&self, trait_name: &str, tick_name: &str) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.contain_dispatch(move || self.start_dispatch_tick_uncontained(trait_name, None, tick_name, true))
    }

    fn start_dispatch_tick_uncontained(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
        firing: bool,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_tick(trait_name, entity_id, tick_name, firing, false)
    }

    fn start_tick(&self, trait_name: &str, entity_id: Option<&str>, tick_name: &str, firing: bool, caller_cascades: bool) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        if self.kernel().is_armed_tick(tick_name) {
            return self.start_armed_events(trait_name, tick_name, firing);
        }
        let _op = if self.thread_op().is_none() { self.kernel().root_op().map(|op| self.enter_op(op)) } else { None };
        self.load_trait(trait_name)?;
        let defs = self.program().trait_definitions.clone();
        let declared = defs.get(trait_name).ok_or_else(|| {
            DispatchError::Kernel(KernelError::TraitNotFound(trait_name.to_string()))
        })?;
        let Some(deadline) = declared.ticks.iter().flatten().find(|tick| tick.name == tick_name).map(|tick| tick.is_deadline()) else {
            return Err(DispatchError::Kernel(KernelError::TickNotFound { trait_name: trait_name.to_string(), tick: tick_name.to_string() }));
        };
        drop(defs);
        let due = self.kernel().take_due_rows(trait_name, tick_name, self.kernel().clock_now(), entity_id);
        // EXEC-TICK-9: a deadline tick over the trait's rows steps only the rows whose instant has come, never every row,
        // each in the session that armed it; a row a scheduler owns fires there (EXEC-CONC-10).
        if !(deadline && entity_id.is_none()) {
            let sessions = match (entity_id, self.thread_session()) {
                (None, None) => self.kernel().tick_sessions(trait_name),
                _ => None,
            };
            let plan = || RuntimeKernel::tick_plan(trait_name, entity_id, tick_name, firing);
            let Some(sessions) = sessions else {
                let mut plan = plan();
                if let Some(tick) = plan.tick.as_mut() {
                    tick.caller_cascades = caller_cascades;
                }
                let run = self.run_of(vec![plan]);
                return self.drive_entry(RuntimeKernel::continuation_of(run));
            };
            // A viewer's beat is a message to its own process (no rows: every row); only the program's own steps here.
            let mut program = false;
            for session in &sessions {
                match session.viewer_arc() {
                    Some(viewer) => {
                        self.send_tick_rows(trait_name, tick_name, Some(Arc::clone(viewer)), Vec::new(), firing);
                    }
                    None => program = true,
                }
            }
            let run = if program {
                let _owner = self.enter_program_session();
                self.run_of(vec![plan()])
            } else {
                self.run_of(Vec::new())
            };
            return self.drive_entry(RuntimeKernel::continuation_of(run));
        }
        let mut by_session: Vec<SessionRows> = Vec::new();
        for (session, state_entity, row) in due {
            match by_session.iter_mut().find(|(held, _)| *held == session) {
                Some((_, rows)) => rows.push((state_entity, row)),
                None => by_session.push((session, vec![(state_entity, row)])),
            }
        }
        let mut runs: Vec<DispatchRun> = Vec::new();
        for (session, rows) in by_session {
            let kept = self.send_tick_rows(trait_name, tick_name, session.clone(), rows, firing);
            if kept.is_empty() {
                continue;
            }
            let _owner = match &session {
                Some(session) => self.enter_session(session),
                None => self.enter_program_session(),
            };
            runs.push(self.run_of(kept.iter().map(|(state_entity, row)| RuntimeKernel::due_tick_plan(trait_name, state_entity, row, tick_name)).collect()));
        }
        if runs.len() == 1 {
            let run = runs.remove(0);
            return self.drive_entry(RuntimeKernel::continuation_of(run));
        }
        let mut continuation = RuntimeKernel::continuation_of(self.run_of(Vec::new()));
        continuation.children.extend(runs.into_iter().map(RuntimeKernel::continuation_of));
        self.drive_entry(continuation)
    }

    /// The armed events (`clock/submit` `arm`) of `tick_name` that are due, each delivered as an ordinary dispatch of its
    /// event to `trait_name` in the session that armed it; they left the table as they were taken, so each fires once.
    fn start_armed_events(&self, trait_name: &str, tick_name: &str, firing: bool) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let events = self.take_armed_events(trait_name, tick_name)?;
        self.run_armed_events(trait_name, events, firing)
    }

    /// Take the due armed events of `tick_name` off the table: the one take both a server's run and a browser's firing use.
    pub(in crate::kernel) fn take_armed_events(&self, trait_name: &str, tick_name: &str) -> Result<Vec<(Option<Arc<str>>, String)>, DispatchError> {
        let (events, failed) = self.kernel().take_due_events(trait_name, tick_name, self.kernel().clock_now());
        for message in &failed {
            self.kernel().note_take_failed(trait_name, tick_name, message);
        }
        if events.is_empty() && !failed.is_empty() {
            return Err(DispatchError::Kernel(KernelError::Internal(failed.join("; "))));
        }
        Ok(events)
    }

    /// Deliver armed events already taken off the table ([`RuntimeKernel::take_due_ticks`]), each in the session that armed it.
    pub(crate) fn start_taken_events(&self, trait_name: &str, events: Vec<(Option<Arc<str>>, String)>) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        self.contain_dispatch(move || self.run_armed_events(trait_name, events, false))
    }

    pub(super) fn run_armed_events(&self, trait_name: &str, events: Vec<(Option<Arc<str>>, String)>, firing: bool) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.load_trait(trait_name)?;
        let mail = self.thread_session().is_none() && self.kernel().tick_sessions(trait_name).is_some();
        let mut runs: Vec<DispatchRun> = Vec::new();
        for (session, event) in events {
            if let Some(viewer) = session.as_ref().filter(|_| mail) {
                self.mail_armed_event(trait_name, viewer, event, firing);
                continue;
            }
            let _owner = match &session {
                Some(session) => self.enter_session(session),
                None => self.enter_program_session(),
            };
            // Each session's event run in place begins its own operation, unless the caller already carries one.
            let _op = if self.thread_op().is_none() { self.kernel().root_op().map(|op| self.enter_op(op)) } else { None };
            runs.push(self.run_of_dispatch(trait_name, None, &event, Value::object(orbital_core_base::value::ValueMap::default()), None, None));
        }
        if runs.len() == 1 {
            let run = runs.remove(0);
            return self.drive_entry(RuntimeKernel::continuation_of(run));
        }
        // The run that only holds the events' runs is a firing's own work, not unrooted work.
        let entered = if self.thread_op().is_none() { self.kernel().root_op().map(|op| self.enter_op(op)) } else { None };
        let mut continuation = RuntimeKernel::continuation_of(self.run_of(Vec::new()));
        drop(entered);
        continuation.children.extend(runs.into_iter().map(RuntimeKernel::continuation_of));
        self.drive_entry(continuation)
    }

    /// Run the delivery another owner sent this one along a crossing edge (EXEC-CONC-11), as its sender's dispatch goes on:
    /// in the sender's context, from its stamp and loop counters, a cascade of its own from there.
    pub(crate) fn start_crossing(&self, sent: super::owners::SentUnit) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        // The delivery is its sender's work: its run is built inside the sender's operation.
        let entered = sent.context.op().map(|op| self.enter_op(op));
        let mut run = self.run_of(Vec::new());
        drop(entered);
        run.seed = Some(self.begin_sent(sent, &mut run));
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    /// Fire `tick_name` on the rows of `trait_name` another kernel handed this one, each `(state entity, row)`; with
    /// none named, on every row, as a session's own beat.
    pub(crate) fn start_tick_rows(&self, trait_name: &str, tick_name: &str, rows: &[(String, String)]) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        // A free that landed between the sender's check and this turn ended the session: its tick steps nothing (EXEC-DIST-9).
        if self.thread_session().is_some_and(|session| self.kernel().session_ended(&session)) {
            return Ok(Progress::Done(Vec::new()));
        }
        self.load_trait(trait_name)?;
        if self.kernel().is_armed_tick(tick_name) {
            return self.run_mailed_armed(trait_name, rows);
        }
        let plans = if rows.is_empty() {
            vec![RuntimeKernel::tick_plan(trait_name, None, tick_name, false)]
        } else {
            rows.iter().map(|(state_entity, row)| RuntimeKernel::due_tick_plan(trait_name, state_entity, row, tick_name)).collect()
        };
        let run = self.run_of(plans);
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    /// One step of `trait_name` on `row`, and no cascade: `event` with `payload`, or the tick `tick`. Its own effects run,
    /// each ask parking and resuming as any dispatch's; nothing it emits, releases or drops is delivered. What a guest's
    /// host runs for `kernel/step` (EXEC-METAL-7). With `frame`, this turn first sets the trait up as it says.
    pub(crate) fn start_isolated_step(
        &self,
        trait_name: &str,
        row: Option<&str>,
        event_name: &str,
        payload: Value,
        tick: Option<&str>,
        mut frame: Option<super::guest_hosting::IsolatedFrame>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let mut tail = None;
        let continuation = match frame.as_mut().and_then(|frame| frame.admit.take()) {
            Some(admit) => {
                self.admit_entry()?;
                let Some(admitted) = admit(self) else { return Ok(Progress::Done(Default::default())) };
                match self.isolated_continuation(trait_name, admitted.row.as_deref(), event_name, admitted.payload, tick, Some(admitted.frame)) {
                    Ok(continuation) => {
                        tail = Some((admitted.end, admitted.registered));
                        continuation
                    }
                    Err(error) => {
                        (admitted.end)(self, Err(error.to_string()));
                        return Err(error);
                    }
                }
            }
            None => self.isolated_continuation(trait_name, row, event_name, payload, tick, frame)?,
        };
        if let Some((end, registered)) = tail {
            let dispatch = continuation.dispatch_id();
            let ran_in = Arc::clone(continuation.run.run_scratch());
            let end: super::guest_hosting::StepEnd = Box::new(move |turn: &crate::kernel::Turn<'_>, ran: Result<DispatchOutcomes, String>| {
                turn.take_step_directives(&ran_in);
                end(turn, ran);
            });
            self.kernel().introspect.step_ends.lock().insert(dispatch, end);
            *registered.lock() = Some(dispatch);
        }
        self.drive_entry(continuation)
    }

    /// The run of [`Self::start_isolated_step`], not yet driven.
    pub(crate) fn isolated_continuation(
        &self,
        trait_name: &str,
        row: Option<&str>,
        event_name: &str,
        payload: Value,
        tick: Option<&str>,
        frame: Option<super::guest_hosting::IsolatedFrame>,
    ) -> Result<DispatchContinuation, DispatchError> {
        self.admit_entry()?;
        self.load_trait(trait_name)?;
        let restore = match frame {
            Some(frame) => self.frame_isolated_step(trait_name, row, frame, false).map_err(|fault| DispatchError::Kernel(fault.into_kernel()))?,
            None => None,
        };
        let mut run = match tick {
            Some(tick) => self.run_of(vec![self.kernel().step_tick_plan(trait_name, row, tick)]),
            None => self.run_of_dispatch(trait_name, row, event_name, payload, None, None),
        };
        run.isolated = true;
        run.continues_program_step |= self.program_step() && self.thread_session().is_none();
        let continuation = RuntimeKernel::continuation_of(run);
        if let Some(restore) = restore {
            self.kernel().introspect.step_restores.lock().insert(continuation.dispatch_id(), restore);
        }
        Ok(continuation)
    }

    /// The run of a `kernel/step` on a guest with no host, its trait already framed: the named trait and row alone,
    /// never rerouted to another session.
    pub(crate) fn contained_continuation(
        &self,
        trait_name: &str,
        row: Option<&str>,
        event_name: &str,
        payload: Value,
        tick: Option<&str>,
        contained: super::Contained,
    ) -> Result<DispatchContinuation, DispatchError> {
        self.admit_entry()?;
        self.load_trait(trait_name)?;
        let plan = match tick {
            Some(tick) => {
                let mut plan = self.kernel().step_tick_plan(trait_name, row, tick);
                if let Some(seed) = plan.tick.as_mut() {
                    seed.state_entity = row.unwrap_or(crate::process_result::RUNTIME_SINGLETON).into();
                }
                plan
            }
            None => SeedPlan {
                trait_name: trait_name.to_string(),
                entity_id: row.map(str::to_string),
                event_name: event_name.to_string(),
                payload,
                delivery: None,
                log: None,
                lifecycle_targets: Vec::new(),
                tick: None,
                program: self.program_step(),
            },
        };
        let mut run = self.run_of(vec![plan]);
        run.isolated = true;
        run.contained = Some(Box::new(contained));
        let mut continuation = RuntimeKernel::continuation_of(run);
        // A step writes no boot seeds: it is not a dispatch of the guest's (EXEC-STORE-4).
        continuation.seeds = Some(Default::default());
        Ok(continuation)
    }

    pub(super) fn run_of_each(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<DispatchRun, KernelError> {
        tracing::debug!(target: "almadar:runtime:request-row", traits = ?traits, event = %event_name, entity_id = ?entity_id, delivered = delivery.is_some(), "request:dispatch-each");
        let unnamed = entity_id.is_none_or(|row| row == crate::process_result::RUNTIME_SINGLETON);
        if let ([trait_name], true) = (traits, unnamed) {
            let items = match delivery {
                Some(record) => self.posted_keyed_deliveries(trait_name, event_name, record),
                None => self.program_request_delivery(trait_name, event_name, &payload).map(|item| vec![item]),
            };
            if let Some(items) = items {
                let mut run = self.run_of(Vec::new());
                run.program_deliveries = VecDeque::from(items);
                return Ok(run);
            }
        }
        let lifecycle_targets: Vec<String> =
            if orbital_core_base::events::is_bus_excluded_event(event_name) {
                traits.to_vec()
            } else {
                Vec::new()
            };
        let (payload, awaiting) = take_awaiting_sidecar(payload)?;
        let plans = traits
            .iter()
            .enumerate()
            .map(|(i, trait_name)| SeedPlan {
                trait_name: trait_name.clone(),
                entity_id: entity_id.map(str::to_string),
                event_name: event_name.to_string(),
                payload: match (&awaiting, i) {
                    (Some(list), 0) => with_awaiting_sidecar(payload.clone(), list),
                    _ => payload.clone(),
                },
                delivery: delivery.cloned(),
                log: log.cloned(),
                lifecycle_targets: lifecycle_targets.clone(),
                tick: None,
                program: false,
            })
            .collect();
        Ok(self.run_of(plans))
    }

    /// A host's boot mount (a server or process kernel, no route, no client mount riding the payload) declares its own seeds, so an earlier seed's
    /// emit waits for a later seed's lifecycle step (EXEC-SEED-2); a client's mount declares itself through its
    /// `_awaitingInit` sidecar.
    fn declare_boot_mount(&self, route: Option<&str>, seeds: &[MountSeed], payload: &Value) {
        if route.is_none()
            && payload.get_path("_awaitingInit").is_none()
            && !self.kernel().effect_executor.environment().is_client()
        {
            self.mount_traits(seeds.iter().map(|s| s.r#trait.clone()));
        }
    }

    pub(super) fn run_of_mount(
        &self,
        seeds: &[MountSeed],
        owed: &HashSet<String>,
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<DispatchRun, KernelError> {
        let targets: Vec<String> = seeds.iter().map(|s| s.r#trait.clone()).collect();
        let (payload, awaiting) = take_awaiting_sidecar(payload)?;
        // EXEC-ENDPOINT-3a: a host leaves a browser-run trait's mount to the browser, as it leaves its deliveries, except a
        // seed the browser posted because its step owes this host (EXEC-DIST-2).
        let mut first = true;
        let mut plans = Vec::new();
        for seed in &self.kernel().answered_mount_seeds(seeds, owed) {
            // Only the first seed carries the client's mount, synced against all seeds.
            let seed_payload = match (&awaiting, first) {
                (Some(list), true) => with_awaiting_sidecar(payload.clone(), list),
                _ => payload.clone(),
            };
            first = false;
            plans.push(SeedPlan {
                trait_name: seed.r#trait.clone(),
                entity_id: entity_id.map(str::to_string),
                event_name: seed.event.as_str().to_string(),
                payload: seed_payload,
                delivery: None,
                log: None,
                lifecycle_targets: targets.clone(),
                tick: None,
                // EXEC-FIELD-1: a mount of a `boot` trait in the signed-out program session (a host start) is the program acting.
                program: self.program_session_step(&seed.r#trait),
            });
        }
        Ok(self.run_of(plans))
    }

    pub(super) fn run_of(&self, plans: Vec<SeedPlan>) -> DispatchRun {
        let span = match plans.first() {
            Some(first) => tracing::debug_span!(
                target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                "dispatch",
                event = %first.event_name,
                target_trait = %first.trait_name,
                targets = plans.len(),
            ),
            None => {
                tracing::debug_span!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "dispatch", targets = 0)
            }
        };
        let origin = self.kernel().next_dispatch_origin();
        let mut context = self.starting_context();
        // A run nothing rooted begins its own operation while hops are read, and says so: its first hop is the flag.
        if context.op().is_none() {
            if let Some(op) = self.kernel().root_op() {
                context = context.with_op(Some(op));
                let facts = super::hop::HopFacts { reason: Some(super::hop::HopReason::Unrooted), ..Default::default() };
                let process = match (self.acting(), self.thread_session()) {
                    (Some(process), _) => super::hop::HopProcess::of(&process),
                    (None, Some(session)) => super::hop::HopProcess::session(&session),
                    (None, None) => super::hop::HopProcess::of(&super::process::ProcessId::Program),
                };
                self.kernel().hop_of(super::hop::HopKind::Door, Some(op), process, facts);
            }
        }
        let seeds = || plans.iter().map(|p| crate::dispatch_trace::TraceSeed { trait_name: p.trait_name.clone(), entity_id: p.entity_id.clone(), event: p.event_name.clone() }).collect();
        let mut run = DispatchRun {
            trace_seeds: (self.kernel().settings.trace_switch.wanted() || (peaks_tracked() && tracing::enabled!(target: "almadar:runtime:mem", tracing::Level::DEBUG))).then(seeds),
            plans: plans.into(),
            preamble: None,
            seed: None,
            outcomes: Vec::new(),
            locale: context.locale().cloned(),
            origin,
            provisional: None,
            program_deliveries: VecDeque::new(),
            asker_deliveries: None,
            program: false,
            continues_program_step: false,
            delivered_in: false,
            isolated: false,
            tick_hopped: false,
            contained: None,
            span,
            context: Box::default(),
        };
        run.root_in(context);
        if peaks_tracked() {
            run.context.hold_peak(DispatchPeak::open(&self.kernel().dispatch_peaks));
        }
        run
    }

    /// A dispatch's end: recorded to the host's observer first, then its replies released, so whoever a reply wakes
    /// finds the dispatch that made it in the record.
    pub(super) fn observe_dispatch(&self, run: &DispatchRun, error: Option<String>) {
        self.record_dispatch(run, error);
        self.note_arming(run);
        self.kernel().offer_replies(&run.outcomes, run.context.lineage());
    }

    /// Each trait the dispatch moved into a state a `[background]` tick of its waits on: the tick's firings join the
    /// dispatch's delivery chain (EXEC-INBOUND-1).
    fn note_arming(&self, run: &DispatchRun) {
        let program = self.program();
        for (trait_name, outcome) in &run.outcomes {
            if !outcome.executed {
                continue;
            }
            let Some(def) = program.trait_definitions.get(trait_name) else { continue };
            let ticks: Vec<String> = def
                .ticks
                .iter()
                .flatten()
                .filter(|tick| tick.background && tick.applies_to.as_deref().unwrap_or_default().contains(&outcome.new_state))
                .map(|tick| tick.name.to_string())
                .collect();
            if !ticks.is_empty() {
                self.kernel().note_ticks_armed(trait_name, &ticks, run.context.lineage());
            }
        }
    }

    /// A seed beginning, as the `program/step` request that replays it, when an enabled observer asks for steps.
    pub(super) fn record_trace_step(&self, dispatch_id: u64, trait_name: String, entity_id: Option<String>, begun: &SeedRun) {
        if !self.kernel().settings.trace_switch.wanted() {
            return;
        }
        let Some(observer) = self.kernel().settings.dispatch_observer.get() else {
            return;
        };
        if !((observer.enabled)() && (observer.steps)()) {
            return;
        }
        // An unregistered trait's seed steps nothing (EXEC-SEED-4), so it has no step to replay.
        let (Some(orbital), Some(from)) = (self.kernel().orbital_of_trait(&trait_name), self.current_state_of(&trait_name, Some(&begun.eid))) else {
            return;
        };
        let request = crate::program_machine::PlayRequest {
            orbital,
            trait_name,
            from,
            play: crate::program_machine::Play::Event { event: begun.event_name.clone() },
            payload: (*begun.payload).clone(),
            seeds: crate::program_machine::StepSeeds { now: Some(begun.now), ..Default::default() },
        };
        let entity_id = entity_id.filter(|id| id != crate::process_result::RUNTIME_SINGLETON);
        let mut steps = self.kernel().trace_steps.lock();
        let held = steps.entry(dispatch_id).or_insert_with(|| {
            self.kernel().settings.trace_switch.hold();
            Vec::new()
        });
        held.push(crate::dispatch_trace::TraceStep { entity_id, request });
    }

    fn record_dispatch(&self, run: &DispatchRun, error: Option<String>) {
        let (wanted, holding) = self.kernel().settings.trace_switch.read();
        let recorded_steps = if holding { self.kernel().take_trace_steps(run.origin.seq) } else { None };
        self.kernel().end_dispatch_mem(run.dispatch_id());
        if let Some(peak_bytes) = run.context.peak().and_then(DispatchPeak::close) {
            let seed = run.trace_seeds.as_ref().and_then(|seeds| seeds.first());
            tracing::debug!(
                target: "almadar:runtime:mem",
                trait_name = seed.map_or("", |s| s.trait_name.as_str()),
                event = seed.map_or("", |s| s.event.as_str()),
                peak_bytes,
                "dispatch peak"
            );
        }
        // A run that began before anyone asked for the trace is not part of it.
        let Some(seeds) = run.trace_seeds.as_ref().filter(|_| wanted && !run.context.is_called()) else { return };
        let Some(observer) = self.kernel().settings.dispatch_observer.get() else {
            return;
        };
        if !(observer.enabled)() {
            return;
        }
        let program = self.program();
        let outcomes = run
            .outcomes
            .iter()
            .map(|(name, result)| {
                let observed_state = self.with_held_state(name, &result.state_entity_id, |state| state.current_state.clone());
                let mut trace = crate::dispatch_trace::transition_of(name, result, observed_state);
                let source = self.kernel().emit_source(name);
                trace.trait_id = source.trait_id.map(String::from);
                trace.orbital_id = source.orbital_id.map(String::from);
                if let Some(def) = program.trait_definitions.get(name) {
                    trace.definition_fingerprint = Some(program.facts.fingerprint(name, def));
                    if let Some(metadata) = def.source_declaration.as_ref() {
                        trace.source_trait_id = Some(metadata.trait_id.clone());
                        trace.source_declaration_fingerprint = Some(metadata.fingerprint.clone());
                    }
                }
                trace
            })
            .collect();
        (observer.completed)(crate::dispatch_trace::DispatchTraceRecord {
            dispatch_id: run.origin.seq,
            seeds: seeds.clone(),
            outcomes,
            error,
            steps: (observer.steps)().then(|| recorded_steps.unwrap_or_default()),
        });
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod dispatch_context_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::resumable::{BlockingHost, HostAnswered, IoAnswer, IoReply, IoRequest, PendingRequest};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    type Store = Arc<dyn EntitySource>;

    #[test]
    fn a_peak_window_is_counted_on_its_own_counter_read_once_and_only_on_the_thread_it_measured() {
        let open = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(DispatchPeak::open(&open));
        assert_eq!(open.load(std::sync::atomic::Ordering::Relaxed), 1);
        let read = Arc::clone(&peak);
        let elsewhere = std::thread::spawn(move || read.close().is_some()).join().unwrap();
        assert!(!elsewhere, "a run ended on another thread measured that thread's allocator: no peak");
        assert!(peak.close().is_none(), "the run ended once: its window is spent");
        drop(peak);
        assert_eq!(open.load(std::sync::atomic::Ordering::Relaxed), 0);
        let here = DispatchPeak::open(&open);
        assert_eq!((here.close().is_some(), here.close().is_some()), (true, false), "control: read once on its own thread");
    }

    #[test]
    fn control_two_counters_do_not_see_each_others_windows() {
        let (one, two) = (Arc::new(std::sync::atomic::AtomicUsize::new(0)), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let _held = DispatchPeak::open(&one);
        assert_eq!((one.load(std::sync::atomic::Ordering::Relaxed), two.load(std::sync::atomic::Ordering::Relaxed)), (1, 0));
    }

    #[test]
    fn w14_work_carrying_a_mounts_announcing_lineage_is_announcing() {
        let (program, _) = asking_page();
        let turn = program.program_turn();
        let _mount = turn.in_lineage(Some(Arc::new(crate::kernel::mount_barrier::MountLineage::announcing(None))));
        assert!(turn.mount_announcing(), "the announce's own work would be held for its mount");
    }

    #[test]
    fn w14_control_work_outside_the_announce_is_not_announcing() {
        let (program, _) = asking_page();
        let turn = program.program_turn();
        assert!(!turn.mount_announcing());
        let _request = turn.in_lineage(Some(Arc::new(crate::kernel::mount_barrier::MountLineage::default())));
        assert!(!turn.mount_announcing(), "an ordinary request lineage is not a mount's announce");
    }

    #[test]
    fn w14_work_that_outlives_the_announce_is_not_announcing() {
        let (program, _) = asking_page();
        let lineage = Arc::new(crate::kernel::mount_barrier::MountLineage::announcing(None));
        let window = crate::kernel::mount_barrier::AnnounceWindow::of(&lineage);
        let turn = program.program_turn();
        let _mount = turn.in_lineage(Some(lineage));
        assert!(turn.mount_announcing(), "control: announcing while the window is held");
        drop(window);
        assert!(!turn.mount_announcing(), "late work of the announce would never be held for its mount");
    }

    /// A page trait whose `GO` asks its host (an unkeyed call the step parks on) and then moves to `asked`.
    fn asking_page() -> (Arc<RuntimeKernel>, Store) {
        let schema = from_json_value(&json!({ "name": "pages", "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Page", "linkedEntity": "View",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }], "transitions": [
                    { "from": "idle", "to": "asked", "event": "GO", "effects": [["call-service", "svc", "work", {}]] }] } }],
            "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }] }] }] }))
        .unwrap();
        let config = crate::config::KernelConfig {
            service_handler: Some(Arc::new(HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..crate::support::config()
        };
        let store = Arc::new(InMemoryEntityCache::new()) as Store;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    fn page_state(kernel: &RuntimeKernel, session: &str) -> String {
        let turn = kernel.host_turn(Some(session));
        turn.get_state("Page", None).map(|state| state.current_state).unwrap_or_default()
    }

    type Parked = (crate::resumable::DispatchContinuation, Vec<PendingRequest>);

    /// `GO` started in `ana`'s session and parked on its first ask.
    fn parked_go(kernel: &RuntimeKernel) -> Parked {
        let turn = kernel.host_turn(Some("ana"));
        match turn.start_dispatch("Page", None, "GO", Value::Null, None, None).unwrap() {
            Progress::Await { continuation, requests } => (continuation, requests),
            Progress::Done(_) => panic!("GO parks on its ask"),
        }
    }

    /// Answer the parked dispatch's asks from the calling thread until it ends.
    fn finish(kernel: &RuntimeKernel, store: &Store, parked: Parked) {
        finished(kernel, store, parked);
    }

    /// [`finish`], answering what the dispatch's steps did.
    fn finished(kernel: &RuntimeKernel, store: &Store, parked: Parked) -> DispatchOutcomes {
        finished_noting(kernel, store, parked, &mut Vec::new())
    }

    /// [`finished`], noting for every step the run takes whether its own context carries it detached: a run is detached
    /// by what it carries, whichever thread drives it.
    fn finished_noting(kernel: &RuntimeKernel, store: &Store, (mut continuation, mut requests): Parked, detached: &mut Vec<bool>) -> DispatchOutcomes {
        loop {
            detached.push(continuation.run.context.is_detached());
            let replies = requests
                .iter()
                .map(|pending| IoReply {
                    id: pending.id,
                    answer: match &pending.request {
                        IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                        other => BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
                    },
                })
                .collect();
            match kernel.resume(continuation, replies).expect("resumed") {
                Progress::Done(outcomes) => return outcomes,
                Progress::Await { continuation: next, requests: more } => {
                    continuation = next;
                    requests = more;
                }
            }
        }
    }

    #[test]
    fn a_dispatch_resumed_on_another_thread_still_steps_its_own_session() {
        let (kernel, store) = asking_page();
        let parked = parked_go(&kernel);
        let resuming = Arc::clone(&kernel);
        std::thread::spawn(move || finish(&resuming, &store, parked)).join().unwrap();
        assert_eq!(page_state(&kernel, "ana"), "asked", "the resumed step ran in another session than the one that started it");
    }

    #[test]
    fn control_a_dispatch_resumed_inside_its_session_steps_that_session() {
        let (kernel, store) = asking_page();
        let parked = parked_go(&kernel);
        {
            let _turn = kernel.host_turn(Some("ana"));
            finish(&kernel, &store, parked);
        }
        assert_eq!(page_state(&kernel, "ana"), "asked");
    }

    /// A session trait whose `pulse` tick, in any state, sets `@entity.n`.
    fn beat() -> (Arc<RuntimeKernel>, Store) {
        let schema = from_json_value(&json!({ "name": "beats", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [{ "name": "Beat", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }], "transitions": [
                    { "from": "idle", "to": "asking", "event": "ASK" }] },
                "ticks": [{ "name": "pulse", "interval": 100, "runsInBackground": true, "effects": [["set", "@entity.n", 1]] }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Store;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config());
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    /// Start `pulse` on the singleton from inside `session`, as an owner's tick message does, and drive it to its end.
    fn pulse_in(kernel: &RuntimeKernel, store: &Store, session: &str) -> DispatchOutcomes {
        let turn = kernel.host_turn(Some(session));
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        let progress = turn.start_tick_rows("Beat", "pulse", &[(singleton.clone(), singleton)]).unwrap();
        let answer = |request: &IoRequest| BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(request);
        crate::resumable::drive_blocking(kernel, progress, &answer).unwrap()
    }

    fn beat_in(kernel: &RuntimeKernel, session: &str) -> (Option<String>, Option<f64>) {
        let turn = kernel.host_turn(Some(session));
        let state = turn.get_state("Beat", None).map(|state| state.current_state);
        let n = turn.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").as_deref().and_then(Value::as_number);
        (state, n)
    }

    fn ask_in(kernel: &RuntimeKernel, session: &str) {
        let turn = kernel.host_turn(Some(session));
        turn.dispatch("Beat", None, "ASK", Value::Null).unwrap();
    }

    /// EXEC-DIST-9: a tick that takes its turn after its session ended (the free landed between the owner's check and
    /// the turn) steps nothing and recreates no state.
    #[test]
    fn a_tick_that_takes_its_turn_in_an_ended_session_recreates_nothing() {
        let (kernel, store) = beat();
        ask_in(&kernel, "ana");
        kernel.free_session("ana");
        let outcomes = pulse_in(&kernel, &store, "ana");
        assert!(outcomes.is_empty(), "the tick stepped an ended session");
        assert_eq!(beat_in(&kernel, "ana"), (None, None), "the tick re-created the ended session's state");
    }

    #[test]
    fn control_a_tick_in_a_live_session_steps_it() {
        let (kernel, store) = beat();
        ask_in(&kernel, "ben");
        let outcomes = pulse_in(&kernel, &store, "ben");
        assert!(!outcomes.is_empty(), "the tick never stepped");
        assert_eq!(beat_in(&kernel, "ben"), (Some("asking".to_string()), Some(1.0)));
    }

    /// [`beat`] whose `pulse` asks its host before it sets `n`, so the run parks and is resumed by a driver of its own.
    fn parking_beat() -> (Arc<RuntimeKernel>, Store) {
        let schema = from_json_value(&json!({ "name": "beats", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [{ "name": "Beat", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                "ticks": [{ "name": "pulse", "interval": 100, "runsInBackground": true, "effects": [["call-service", "svc", "work", {}], ["set", "@entity.n", 1]] }] }] }] }))
        .unwrap();
        let config = crate::config::KernelConfig { service_handler: Some(Arc::new(HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..crate::support::config() };
        let store = Arc::new(InMemoryEntityCache::new()) as Store;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    /// `pulse` started in the program session, parked on its ask.
    fn parked_pulse(kernel: &RuntimeKernel) -> Parked {
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        match kernel.program_turn().start_tick_rows("Beat", "pulse", &[(singleton.clone(), singleton)]).unwrap() {
            Progress::Await { continuation, requests } => (continuation, requests),
            Progress::Done(_) => panic!("pulse parks on its ask"),
        }
    }

    fn program_beat_n(kernel: &RuntimeKernel) -> Option<f64> {
        kernel.program_turn().step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").as_deref().and_then(Value::as_number)
    }

    /// A viewerless tick and the seed it begins step the unit's own context, whichever session the thread that drives
    /// them has entered: on the driver that resumes where the run was started, and on one that resumes on another thread.
    #[test]
    fn a_viewerless_tick_and_a_seed_begin_read_the_units_context_on_both_drivers() {
        let (kernel, store) = parking_beat();
        let parked = parked_pulse(&kernel);
        finish(&kernel, &store, parked);
        assert_eq!(program_beat_n(&kernel), Some(1.0), "control: the tick did not step the program session");

        let (kernel, store) = parking_beat();
        let parked = parked_pulse(&kernel);
        {
            let _foreign = kernel.host_turn(Some("mallory"));
            finish(&kernel, &store, parked);
        }
        assert_eq!(program_beat_n(&kernel), Some(1.0), "the tick resumed under another session did not step the program session");
        assert_eq!(beat_in(&kernel, "mallory"), (None, None), "the tick resumed under another session stepped that session");

        let (kernel, store) = parking_beat();
        let parked = parked_pulse(&kernel);
        let resuming = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let _foreign = resuming.host_turn(Some("mallory"));
            finish(&resuming, &store, parked);
        })
        .join()
        .unwrap();
        assert_eq!(program_beat_n(&kernel), Some(1.0), "the tick resumed on another thread did not step the program session");
        assert_eq!(beat_in(&kernel, "mallory"), (None, None), "the tick resumed on another thread stepped that session");
    }

    /// A dispatch's run is detached by the context it carries, whatever thread resumes it.
    #[test]
    fn a_detached_dispatch_resumed_on_another_thread_is_still_detached() {
        let (kernel, store) = asking_page();
        let parked = match kernel.host_turn(Some("ana")).detached().start_dispatch("Page", None, "GO", Value::Null, None, None).unwrap() {
            Progress::Await { continuation, requests } => (continuation, requests),
            Progress::Done(_) => panic!("GO parks on its ask"),
        };
        let resuming = Arc::clone(&kernel);
        let noted = std::thread::spawn(move || {
            let mut noted = Vec::new();
            finished_noting(&resuming, &store, parked, &mut noted);
            noted
        })
        .join()
        .unwrap();
        assert!(!noted.is_empty() && noted.iter().all(|detached| *detached), "the resumed run waited on deliveries a detached run only sends: {noted:?}");
    }

    #[test]
    fn a_detached_units_context_reads_detached_while_another_unit_on_the_turn_does_not() {
        use crate::kernel::viewer_scope::RunContext;
        let (kernel, _) = asking_page();
        let turn = kernel.program_turn();
        assert!(!turn.thread_detached());
        let detached = Arc::new(RunContext::default()).stepping_as(None, None, true);
        let plain = Arc::new(RunContext::default()).stepping_as(None, None, false);
        {
            let _sent = turn.enter_context(&detached);
            assert!(turn.thread_detached());
            assert!(!kernel.program_turn().thread_detached(), "a second turn born while this one is detached read its detachment");
            let _called = turn.enter_context(&plain);
            assert!(!turn.thread_detached(), "a unit whose context is not detached read the turn's detachment");
        }
        assert!(!turn.thread_detached());
    }

    #[test]
    fn control_a_dispatch_resumed_beside_a_detached_turn_is_not_detached() {
        let (kernel, store) = asking_page();
        let parked = parked_go(&kernel);
        let resuming = Arc::clone(&kernel);
        let noted = std::thread::spawn(move || {
            let turn = resuming.program_turn();
            let _detached = turn.enter_detached();
            let mut noted = Vec::new();
            finished_noting(&resuming, &store, parked, &mut noted);
            noted
        })
        .join()
        .unwrap();
        assert!(!noted.is_empty() && noted.iter().all(|detached| !*detached), "{noted:?}");
    }

    /// `Page`'s `GO` reads `@user.id`, `@locale` and `@currentTheme` before and after an ask it parks on, then `Echo`
    /// reads them in a later step of the same dispatch; `LOOK` reads them in a dispatch of its own.
    fn presenting_page() -> (Arc<RuntimeKernel>, Store) {
        let reads = |when: &str| {
            json!([["set", format!("@entity.{when}User"), "@user.id"], ["set", format!("@entity.{when}Locale"), "@locale"], ["set", format!("@entity.{when}Theme"), "@currentTheme"]])
        };
        let fields: Vec<serde_json::Value> = std::iter::once(json!({ "name": "id", "type": "string" }))
            .chain(["before", "after", "later", "seen"].iter().flat_map(|when| {
                ["User", "Locale", "Theme"].map(|what| json!({ "name": format!("{when}{what}"), "type": "string" }))
            }))
            .collect();
        let mut go: Vec<serde_json::Value> = reads("before").as_array().unwrap().clone();
        go.push(json!(["call-service", "svc", "work", {}]));
        go.extend(reads("after").as_array().unwrap().iter().cloned());
        go.push(json!(["emit", "NEXT", {}]));
        let schema = from_json_value(&json!({ "name": "presenting", "typeContractVersion": 1, "locales": ["en", "ar"], "orbitals": [{
            "name": "Home",
            "entity": { "name": "View", "persistence": "runtime", "fields": fields },
            "traits": [
                { "name": "Page", "linkedEntity": "View", "emits": [{ "event": "NEXT", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }], "transitions": [
                      { "from": "idle", "to": "asked", "event": "GO", "effects": go },
                      { "from": "asked", "to": "asked", "event": "LOOK", "effects": reads("seen") }] } },
                { "name": "Echo", "linkedEntity": "View",
                  "listens": [{ "event": "NEXT", "triggers": "NEXT", "source": { "kind": "orbital", "orbital": "Home", "trait": "Page" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "NEXT", "effects": reads("later") }] } }],
            "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }, { "ref": "Echo" }] }] }] }))
        .unwrap();
        let config = crate::config::KernelConfig {
            service_handler: Some(Arc::new(HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..crate::support::config()
        };
        let store = Arc::new(InMemoryEntityCache::new()) as Store;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    /// `ana` is signed in as `user` and bound to `locale` and `theme`, as committed `identity/sign-in`, `locale/set` and
    /// `theme/set` steps of another of her dispatches leave her session.
    fn bind_ana(kernel: &RuntimeKernel, user: &str, locale: &str, theme: &str) {
        let turn = kernel.host_turn(Some("ana"));
        turn.bind_test_identity(from_json_value(&json!({ "id": user })).unwrap());
        kernel.records.set_locale(&orbital_core_base::session_key::SessionKey::viewer("ana").unwrap(), Some(Arc::from(locale)));
        kernel.records.set_theme(&orbital_core_base::session_key::SessionKey::viewer("ana").unwrap(), Some(Arc::from(theme)));
    }

    /// `GO` started in `ana`'s session and parked on its call, its store reads answered on the way.
    fn parked_go_at_its_call(kernel: &RuntimeKernel, store: &Store) -> Parked {
        let (mut continuation, mut requests) = parked_go(kernel);
        while !requests.iter().any(|pending| matches!(pending.request, IoRequest::CallService { .. })) {
            let replies = requests
                .iter()
                .map(|pending| IoReply { id: pending.id, answer: BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(&pending.request) })
                .collect();
            match kernel.resume(continuation, replies).expect("resumed") {
                Progress::Await { continuation: next, requests: more } => {
                    continuation = next;
                    requests = more;
                }
                Progress::Done(_) => panic!("GO ended before its call"),
            }
        }
        (continuation, requests)
    }

    /// What the last executed step of `trait_name` read into `{when}User`, `{when}Locale` and `{when}Theme`.
    fn read_as(outcomes: &DispatchOutcomes, trait_name: &str, when: &str) -> [Option<String>; 3] {
        let entity = outcomes
            .iter()
            .rev()
            .find(|(name, result)| name == trait_name && result.executed)
            .and_then(|(_, result)| serde_json::to_value(result.entity_data.to_value()).ok());
        ["User", "Locale", "Theme"].map(|what| entity.as_ref().and_then(|e| e.get(format!("{when}{what}"))?.as_str().map(str::to_string)))
    }

    fn look(kernel: &RuntimeKernel) -> [Option<String>; 3] {
        let turn = kernel.host_turn(Some("ana"));
        read_as(&turn.dispatch("Page", None, "LOOK", Value::Null).unwrap(), "Page", "seen")
    }

    fn reading(user: &str, locale: &str, theme: &str) -> [Option<String>; 3] {
        [Some(user.to_string()), Some(locale.to_string()), Some(theme.to_string())]
    }

    /// EXEC-SEED-1 with EXEC-FIELD-3: a dispatch reads one viewer locale, stamped when it starts, in every step, as it
    /// reads one `@user`; a `locale/set` and a sign-in its session committed meanwhile reach only later dispatches.
    #[test]
    fn a_dispatch_resumed_after_its_session_set_a_new_locale_reads_the_locale_it_started_with() {
        let (kernel, store) = presenting_page();
        bind_ana(&kernel, "u1", "en", "clay-light");
        let parked = parked_go_at_its_call(&kernel, &store);
        bind_ana(&kernel, "u2", "ar", "clay-light");
        let outcomes = finished(&kernel, &store, parked);
        assert_eq!(look(&kernel), reading("u2", "ar", "clay-light"), "control: a dispatch started after the change reads it");
        for (trait_name, when) in [("Page", "before"), ("Page", "after"), ("Echo", "later")] {
            let [user, locale, _] = read_as(&outcomes, trait_name, when);
            assert_eq!(user.as_deref(), Some("u1"), "control: {trait_name}'s {when} step read the session's new identity");
            assert_eq!(locale.as_deref(), Some("en"), "{trait_name}'s {when} step read the locale the session set after the dispatch started");
        }
    }

    /// No rule says when a dispatch reads `@currentTheme`; pinned as one theme for the dispatch's whole life, as its
    /// `@user` (EXEC-FIELD-3) and its locale (EXEC-SEED-1) are, so a parked dispatch never paints in two themes.
    #[test]
    fn a_dispatch_resumed_after_its_session_set_a_new_theme_reads_the_theme_it_started_with() {
        let (kernel, store) = presenting_page();
        bind_ana(&kernel, "u1", "en", "clay-light");
        let parked = parked_go_at_its_call(&kernel, &store);
        bind_ana(&kernel, "u2", "en", "clay-dark");
        let outcomes = finished(&kernel, &store, parked);
        assert_eq!(look(&kernel), reading("u2", "en", "clay-dark"), "control: a dispatch started after the change reads it");
        for (trait_name, when) in [("Page", "before"), ("Page", "after"), ("Echo", "later")] {
            let [user, _, theme] = read_as(&outcomes, trait_name, when);
            assert_eq!(user.as_deref(), Some("u1"), "control: {trait_name}'s {when} step read the session's new identity");
            assert_eq!(theme.as_deref(), Some("clay-light"), "{trait_name}'s {when} step read the theme the session set after the dispatch started");
        }
    }

    #[test]
    fn control_a_dispatch_resumed_with_no_presentation_change_reads_one_user_locale_and_theme() {
        let (kernel, store) = presenting_page();
        bind_ana(&kernel, "u1", "en", "clay-light");
        let parked = parked_go_at_its_call(&kernel, &store);
        let outcomes = finished(&kernel, &store, parked);
        for (trait_name, when) in [("Page", "before"), ("Page", "after"), ("Echo", "later")] {
            assert_eq!(read_as(&outcomes, trait_name, when), reading("u1", "en", "clay-light"), "{trait_name} {when}");
        }
        assert_eq!(look(&kernel), reading("u1", "en", "clay-light"));
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod dispatch_peak_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::viewer_dispatch::{DispatchStart, PostTo, ViewerDispatch};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    /// `Desk` in a viewer's page fetches the store-bound `Ticket` t1; the `Rows` driver answers `ROW_READ` in its own step.
    fn kernel(config: crate::config::KernelConfig) -> (Arc<RuntimeKernel>, Arc<dyn EntitySource>) {
        let schema = from_json_value(&json!({ "name": "peaks", "typeContractVersion": 1, "orbitals": [
            { "name": "Tickets",
              "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
                  "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                  "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
              "traits": [], "pages": [] },
            { "name": "Work",
              "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Desk", "linkedEntity": "Job",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN" } }]] },
                      { "from": "idle", "to": "seen", "event": "SEEN" }] } }],
              "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }] },
            { "name": "Rows",
              "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                      "transitions": [{ "from": "ready", "to": "ready", "event": "ROW_READ",
                          "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]] }] } }],
              "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
        ] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    fn served() -> (Arc<RuntimeKernel>, Arc<crate::os_host::completion::KernelCompletionSink>, Arc<dyn crate::os_host::completion::CompletionAnswerer>) {
        let (kernel, store) = kernel(crate::support::threads_config());
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let answer: Arc<dyn crate::os_host::completion::CompletionAnswerer> = native;
        let sink = Arc::new(crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            Arc::clone(&answer),
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        std::mem::forget(handles);
        (kernel, sink, answer)
    }

    fn open_peaks(kernel: &RuntimeKernel) -> usize {
        kernel.dispatch_peaks_count()
    }

    fn desk_state(kernel: &RuntimeKernel, session: &str) -> String {
        let turn = kernel.host_turn(Some(session));
        turn.get_state("Desk", None).map(|state| state.current_state).unwrap_or_default()
    }

    // P-049: a viewer's store ask on a served kernel runs its driver's pass on the frame's worker, on another kernel than
    // the one that built the pass; every peak window the ask opened is closed once it has ended.
    #[test]
    fn a_viewers_store_ask_on_a_served_kernel_leaves_no_peak_window_open() {
        let (kernel, _sink, _answer) = served();
        {
            let turn = kernel.host_turn(Some("tab-a"));
            let start = DispatchStart::new(DispatchName::Event { trait_name: "Desk".into(), event: "LOOK".into() }, |turn| turn.start_dispatch("Desk", None, "LOOK", Value::Null, None, None));
            turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while (kernel.store_call_mailbox_count() > 0 || open_peaks(&kernel) > 0) && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(desk_state(&kernel, "tab-a"), "seen", "the driver's reply reached the asker");
        assert_eq!(open_peaks(&kernel), 0, "a dispatch's peak window was left open");
    }

    // Control: with no owners served the driver's pass runs nested on the asking kernel, and closes its window there.
    #[test]
    fn control_a_store_ask_on_an_unserved_kernel_leaves_no_peak_window_open() {
        let (kernel, _store) = kernel(crate::support::config());
        let turn = kernel.host_turn(Some("tab-a"));
        turn.dispatch("Desk", None, "LOOK", Value::Null).unwrap();
        assert_eq!(turn.get_state("Desk", None).map(|state| state.current_state).as_deref(), Some("seen"));
        assert_eq!(open_peaks(&kernel), 0);
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod awaiting_sidecar_tests {
    use super::*;
    use crate::effects::response::{LifecycleEvent, MountSeed};
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    /// `Seeder`'s `INIT` sends `Body` a delivery that is held while the client still awaits `Body`'s own `INIT`.
    fn held() -> Arc<RuntimeKernel> {
        let init = |name: &str, effects: serde_json::Value| json!({ "name": name, "linkedEntity": "World",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": effects }] } });
        let schema = from_json_value(&json!({ "name": "held", "typeContractVersion": 1, "orbitals": [{
            "name": "Level",
            "entity": { "name": "World", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                init("Seeder", json!([["emit", "SEED", {}]])),
                init("Other", json!([])),
                { "name": "Body", "linkedEntity": "World",
                  "listens": [{ "event": "SEED", "triggers": "SET", "source": { "kind": "trait", "trait": "Seeder" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "seeded" }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "INIT" },
                      { "from": "idle", "to": "seeded", "event": "SET" }] } }
            ] }] }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(schema).unwrap();
        kernel.program_turn().mount_traits(["Body"]);
        kernel.program_turn().dispatch("Seeder", None, "INIT", Value::Null).unwrap();
        assert_eq!(body(&kernel), "idle");
        kernel
    }

    fn body(kernel: &RuntimeKernel) -> String {
        kernel.program_turn().get_state("Body", None).map_or_else(|| "idle".to_string(), |state| state.current_state)
    }

    fn other() -> [MountSeed; 1] {
        [MountSeed { r#trait: "Other".to_string(), event: LifecycleEvent::Init }]
    }

    fn awaiting(sidecar: serde_json::Value) -> Value {
        from_json_value(&json!({ "_awaitingInit": sidecar })).unwrap()
    }

    fn refused<T: std::fmt::Debug>(result: Result<T, KernelError>) {
        assert!(matches!(&result, Err(KernelError::PayloadInvalid(message)) if message.contains("_awaitingInit")), "{result:?}");
    }

    #[test]
    fn an_unknown_trait_has_no_held_state_and_handles_nothing() {
        let kernel = held();
        let names = ["Nope".to_string()];
        assert!(kernel.program_turn().held_states(&names, None).is_empty());
        assert!(kernel.program_turn().discover_handlers(&names, None, "INIT").is_empty());
    }

    #[test]
    fn control_a_registered_trait_has_a_held_state_and_handles_its_event() {
        let kernel = held();
        let names = ["Body".to_string()];
        assert_eq!(kernel.program_turn().held_states(&names, None).get("Body").map(String::as_str), Some("idle"));
        assert_eq!(kernel.program_turn().discover_handlers(&names, None, "INIT"), names);
    }

    #[test]
    fn a_mount_whose_awaiting_sidecar_is_malformed_is_refused_and_releases_no_held_delivery() {
        let kernel = held();
        for sidecar in [json!("Body"), json!(["Body", 1])] {
            refused(kernel.program_turn().dispatch_mount(&other(), None, awaiting(sidecar.clone())));
            refused(kernel.program_turn().dispatch_each(&["Other".to_string()], None, "INIT", awaiting(sidecar)));
            assert_eq!(body(&kernel), "idle");
        }
    }

    #[test]
    fn control_a_mount_with_a_list_of_trait_names_releases_the_held_delivery() {
        let kernel = held();
        kernel.program_turn().dispatch_mount(&other(), None, awaiting(json!([]))).unwrap();
        assert_eq!(body(&kernel), "seeded");
    }
}
