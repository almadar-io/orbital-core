//! Entry points: starting, continuing and resuming a dispatch, and the run each one builds.

use super::*;

/// Each run's peak window, open from its start to its end, by kernel and dispatch (P-049): held beside the run so the
/// run itself does not grow.
static DISPATCH_PEAKS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<(usize, u64), (orbital_core_base::alloc_meter::PeakWindow, std::thread::ThreadId)>>> =
    std::sync::LazyLock::new(Default::default);

/// Whether runs open a peak window: under a counting allocator, and in this crate's own tests.
fn peaks_tracked() -> bool {
    cfg!(test) || orbital_core_base::alloc_meter::installed()
}

/// A run's open peak window in [`DISPATCH_PEAKS`], keyed by the kernel that built the run: removed when the run is
/// dropped, however and on whichever kernel it ends.
#[derive(Debug)]
pub(crate) struct DispatchPeak((usize, u64));

impl DispatchPeak {
    pub(crate) fn key(&self) -> (usize, u64) {
        self.0
    }
}

impl Drop for DispatchPeak {
    fn drop(&mut self) {
        DISPATCH_PEAKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.0);
    }
}

/// The dispatches that crashed on each kernel, by kernel id (owner 2026-12-01).
static DISPATCHES_CRASHED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<u64, usize>>> = std::sync::LazyLock::new(Default::default);

thread_local! {
    static CONTAINING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The dispatch whose unit a panic unwound through on this thread, for its containment to report.
    static CRASHED: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// This thread runs a contained dispatch until the guard drops: a dispatch it starts meanwhile is nested in that one.
struct Containing(bool);

impl Containing {
    fn enter() -> Self {
        Containing(CONTAINING.with(|held| held.replace(true)))
    }
}

impl Drop for Containing {
    fn drop(&mut self) {
        let outer = self.0;
        CONTAINING.with(|held| held.set(outer));
    }
}

/// Held by the outermost entry of a thread on a kernel: a panic unwinding through it puts back what a step sets and unsets
/// with no guard of its own.
pub(crate) struct RestoreOnCrash<'a>(Option<&'a RuntimeKernel>);

impl Drop for RestoreOnCrash<'_> {
    fn drop(&mut self) {
        if let Some(kernel) = self.0.filter(|_| unwinding()) {
            kernel.restore_after_crash();
        }
    }
}

/// A host's answer to `dispatch` unwound with a panic: the dispatch it was answering is the one a containment reports.
pub(crate) fn note_answer_unwound(dispatch: u64) {
    if unwinding() {
        CRASHED.with(|crashed| crashed.set(Some(dispatch)));
    }
}

#[allow(clippy::let_and_return)]
fn unwinding() -> bool {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    let unwinding = std::thread::panicking();
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    let unwinding = false;
    unwinding
}

impl RuntimeKernel {
    /// The peak windows open for this kernel's dispatches.
    pub(crate) fn dispatch_peaks_count(&self) -> usize {
        let me = self as *const Self as usize;
        DISPATCH_PEAKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).keys().filter(|(kernel, _)| *kernel == me).count()
    }

    /// Run a dispatch a host entered on its own thread, a panic in it contained (owner 2026-12-01, "contain per
    /// dispatch"): it answers `crashed` and the kernel serves the next one. A dispatch nested in one this thread runs, or
    /// run by a scheduler thread as a mailbox message, is contained by what encloses it.
    pub(crate) fn contain_dispatch<T, E: From<crate::kernel::call::Down>>(&self, run: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        if CONTAINING.with(std::cell::Cell::get) || crate::kernel::scheduler::on_scheduler_thread() {
            return run();
        }
        let _outermost = Containing::enter();
        CRASHED.with(|crashed| crashed.set(None));
        match crate::kernel::owners::contained(run) {
            Ok(ran) => ran,
            Err(cause) => Err(self.dispatch_crashed(&cause).into()),
        }
    }

    fn dispatch_crashed(&self, cause: &str) -> crate::kernel::call::Down {
        *DISPATCHES_CRASHED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(self.id).or_default() += 1;
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, cause = %cause, "crashed: a dispatch panicked; it is dropped and the kernel serves the next one");
        let error = crate::kernel::call::Down::Crashed(format!("the dispatch panicked and was dropped: {cause}"));
        let observer = self.dispatch_observer.read().clone();
        if let (Some(dispatch_id), Some(observer)) = (CRASHED.with(std::cell::Cell::take), observer) {
            let record = crate::dispatch_trace::DispatchTraceRecord { dispatch_id, seeds: Vec::new(), outcomes: Vec::new(), error: Some(error.to_string()) };
            if let Err(again) = crate::kernel::owners::contained(|| if (observer.enabled)() { (observer.completed)(record) }) {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, cause = %again, "crashed: the dispatch observer panicked on a crashed dispatch's record");
            }
        }
        error
    }

    /// The dispatches that crashed on the program's kernels.
    pub(crate) fn dispatches_crashed(&self) -> usize {
        let crashed = DISPATCHES_CRASHED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.program_kernels().iter().map(|kernel| crashed.get(&kernel.id).copied().unwrap_or(0)).sum()
    }

    pub(crate) fn restore_on_crash(&self) -> RestoreOnCrash<'_> {
        RestoreOnCrash((!self.nested_here()).then_some(self))
    }

    fn restore_after_crash(&self) {
        self.turn_here().restore_after_crash()
    }

    pub fn dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch(trait_name, entity_id, event_name, payload)
    }

    pub fn dispatch_continuing(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_continuing(trait_name, entity_id, event_name, payload, delivery, log)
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
        self.turn_here().dispatch_entered(trait_name, entity_id, event_name, payload, delivery, log)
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
        self.turn_here().dispatch_entered_uncontained(trait_name, entity_id, event_name, payload, delivery, log)
    }

    pub(crate) fn dispatch_program(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_program(trait_name, event_name, payload)
    }

    fn dispatch_program_uncontained(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_program_uncontained(trait_name, event_name, payload)
    }

    pub(crate) fn start_dispatch_program(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_program(trait_name, event_name, payload)
    }

    pub fn discover_handlers(
        &self,
        candidates: &[String],
        entity_id: Option<&str>,
        event_name: &str,
    ) -> Vec<String> {
        self.turn_here().discover_handlers(candidates, entity_id, event_name)
    }

    pub fn held_states(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
    ) -> HashMap<String, String> {
        self.turn_here().held_states(traits, entity_id)
    }

    pub fn dispatch_each(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_each(traits, entity_id, event_name, payload)
    }

    fn dispatch_each_uncontained(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_each_uncontained(traits, entity_id, event_name, payload)
    }

    pub fn start_dispatch_each(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_each(traits, entity_id, event_name, payload, delivery, log)
    }

    pub fn dispatch_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_mount(seeds, entity_id, payload)
    }

    /// A route mount's payload with the params of the route it opens: a leg's payload may lack them (a browser posts
    /// the mount with a carried leg's), and every seed of a route mount runs with them (EXEC-ENDPOINT-3); a key the
    /// payload carries wins.
    pub(crate) fn with_route_params(&self, route: Option<&str>, payload: Value) -> Value {
        Self::merge_route_params(route.map_or(Value::Null, |route| self.route_mount_payload(route)), payload)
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

    pub fn dispatch_route_mount(
        &self,
        route: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_route_mount(route, seeds, entity_id, payload)
    }

    pub fn dispatch_route_mount_crumbed(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_route_mount_crumbed(route, crumb, seeds, entity_id, payload)
    }

    fn dispatch_route_mount_uncontained(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().dispatch_route_mount_uncontained(route, crumb, seeds, entity_id, payload)
    }

    pub(crate) fn announce_browser_run_mount(
        &self,
        route: &str,
        crumb: Option<&str>,
    ) -> Result<Option<(String, Vec<(String, ProcessEventResult)>)>, KernelError> {
        self.turn_here().announce_browser_run_mount(route, crumb)
    }

    fn announce_browser_run_mount_uncontained(
        &self,
        route: &str,
        crumb: Option<&str>,
    ) -> Result<Option<(String, Vec<(String, ProcessEventResult)>)>, KernelError> {
        self.turn_here().announce_browser_run_mount_uncontained(route, crumb)
    }

    pub fn start_dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch(trait_name, entity_id, event_name, payload, delivery, log)
    }

    pub(crate) fn start_dispatch_as(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
        program_step: bool,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_as(trait_name, entity_id, event_name, payload, delivery, log, program_step)
    }

    pub fn start_dispatch_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_mount(seeds, entity_id, payload)
    }

    pub fn start_dispatch_route_mount(
        &self,
        route: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_route_mount(route, seeds, entity_id, payload)
    }

    pub fn start_dispatch_route_mount_crumbed(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_route_mount_crumbed(route, crumb, seeds, entity_id, payload)
    }

    /// EXEC-SEED-7 for a host that settles deferred asks on threads of its own: the `$MOUNT` deliveries run as a
    /// dispatch of their own, the kernel waits until every ask they deferred, and every ask those asks' completions
    /// and dispatches deferred, has settled, and only then the seeds run. `drive` starts one dispatch and runs it to its
    /// end, begun in the lineage it is given (`None`: the one the caller runs in), so the host's scope for it is open
    /// before the dispatch steps. Each start owns what it reads, so the host may run it on another thread (P5-3).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn run_route_mount<E>(
        self: &Arc<Self>,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
        mut drive: impl for<'s> FnMut(
            crate::kernel::viewer_dispatch::DispatchStart,
            Option<&'s std::sync::Arc<super::mount_barrier::MountLineage>>,
        ) -> Result<DispatchOutcomes, E>,
    ) -> Result<DispatchOutcomes, E> {
        let payload = self.with_route_params(route, payload);
        let announced = match self.require_payload(
            seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())),
            &payload,
        ) {
            Err(error) => return drive(Box::new(move |_| -> Result<Progress<DispatchOutcomes>, DispatchError> { Err(error.into()) }), None),
            Ok(()) => match route
                .map(|route| self.route_mount_deliveries(route, crumb))
                .transpose()
            {
                Err(error) => return drive(Box::new(move |_| -> Result<Progress<DispatchOutcomes>, DispatchError> { Err(error.into()) }), None),
                Ok(deliveries) => deliveries.unwrap_or_default(),
            },
        };
        let (seeds, entity_id) = (seeds.to_vec(), entity_id.map(str::to_string));
        if announced.is_empty() {
            let kernel = Arc::clone(self);
            return drive(Box::new(move |_| kernel.start_dispatch_mount(&seeds, entity_id.as_deref(), payload)), None);
        }
        let lineage = std::sync::Arc::new(super::mount_barrier::MountLineage::default());
        let mut outcomes = {
            let _announcing = Announcing::enter(&self.mount);
            let (kernel, row) = (Arc::clone(self), entity_id.clone());
            let announced = drive(Box::new(move |_| kernel.start_dispatch_announce(announced, row.as_deref())), Some(&lineage))?;
            lineage.wait_settled();
            announced
        };
        let kernel = Arc::clone(self);
        outcomes.extend(drive(Box::new(move |_| kernel.start_dispatch_mount(&seeds, entity_id.as_deref(), payload)), None)?);
        Ok(outcomes)
    }

    pub(in crate::kernel) fn start_dispatch_announce(
        &self,
        deliveries: VecDeque<CascadeItem>,
        entity_id: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_announce(deliveries, entity_id)
    }

    fn run_of_route_mount(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<DispatchRun, KernelError> {
        self.turn_here().run_of_route_mount(route, crumb, seeds, entity_id, payload)
    }

    pub fn resume(
        &self,
        continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_of(&continuation.run.context).resume(continuation, replies)
    }

    fn resume_uncontained(
        &self,
        continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().resume_uncontained(continuation, replies)
    }

    pub(super) fn drive_entry(
        &self,
        continuation: DispatchContinuation,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().drive_entry(continuation)
    }

    fn drive_entry_uncontained(
        &self,
        continuation: DispatchContinuation,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().drive_entry_uncontained(continuation)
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

    fn end_asking_frame(&self, parked: &DispatchContinuation) {
        self.turn_here().end_asking_frame(parked)
    }

    /// The edge a dispatch nested in place on the program's kernel would wait on: the asking step and the store call.
    fn nested_store_crossing(parked: &DispatchContinuation, key: &str) -> crate::kernel::owners::NestedCrossing {
        let asking = Self::asking_run(parked);
        let (trait_name, row) = match (asking.run.provisional.as_deref().and_then(super::ParkedCommit::commit), asking.run.trace_seeds.first()) {
            (Some(step), _) => (step.trait_name.clone(), Some(step.entity_id.clone())),
            (None, Some(seed)) => (seed.trait_name.clone(), seed.entity_id.clone()),
            (None, None) => (String::new(), None),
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
            seeds: None,
            running: false,
            asks_open: false,
            held: None,
            host_hold: None,
            keyed: None,
            children: Default::default(),
            owner: None,
            #[cfg(feature = "wire-drivers")]
            socket: None,
        }
    }

    pub(in crate::kernel) fn program_session_step(&self, trait_name: &str) -> (bool, bool) {
        self.turn_here().program_session_step(trait_name)
    }

    /// EXEC-FIELD-2: a step of a trait only the server's own request endpoints mount is the program acting, in whatever
    /// session it runs; a `boot` trait keeps EXEC-FIELD-3.
    pub(in crate::kernel) fn endpoint_step(&self, trait_name: &str) -> bool {
        !self.effect_executor.environment().is_client()
            && !self.program_wide(trait_name)
            && self.registry.server_endpoint_traits.read().contains(trait_name)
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
        self.turn_here().run_of_dispatch(trait_name, entity_id, event_name, payload, delivery, log)
    }

    pub fn start_dispatch_tick(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_tick(trait_name, entity_id, tick_name)
    }

    fn start_dispatch_tick_uncontained(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_dispatch_tick_uncontained(trait_name, entity_id, tick_name)
    }

    pub(crate) fn start_crossing(&self, sent: super::owners::SentUnit) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_crossing(sent)
    }

    pub(crate) fn start_tick_rows(&self, trait_name: &str, tick_name: &str, rows: &[(String, String)]) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_tick_rows(trait_name, tick_name, rows)
    }

    /// One step's firing of `tick_name` on `row` (the singleton for none): its state on the row for a keyed trait and
    /// on the singleton otherwise, as the row it covers in a tick's run (EXEC-TICK-5, [`RuntimeKernel::tick_rows`]).
    fn step_tick_plan(&self, trait_name: &str, row: Option<&str>, tick_name: &str) -> SeedPlan {
        let mut plan = Self::tick_plan(trait_name, Some(row.unwrap_or(crate::process_result::RUNTIME_SINGLETON)), tick_name);
        if let (false, Some(seed)) = (self.listener_manager.is_keyed(trait_name), plan.tick.as_mut()) {
            seed.state_entity = crate::process_result::RUNTIME_SINGLETON.to_string();
        }
        plan
    }

    /// The firing of a deadline tick on one row it took off the table: the row as the tick's run over every row would
    /// have stepped it (EXEC-TICK-5), its state held under `state_entity`.
    fn due_tick_plan(trait_name: &str, state_entity: &str, row: &str, tick_name: &str) -> SeedPlan {
        let mut plan = Self::tick_plan(trait_name, Some(state_entity), tick_name);
        plan.entity_id = (!row.is_empty() && row != crate::process_result::RUNTIME_SINGLETON).then(|| row.to_string());
        plan
    }

    fn tick_plan(trait_name: &str, entity_id: Option<&str>, tick_name: &str) -> SeedPlan {
        SeedPlan {
            trait_name: trait_name.to_string(),
            entity_id: entity_id.map(str::to_string),
            event_name: orbital_core_base::bus_event::tick_event_key(tick_name),
            payload: Value::Null,
            delivery: None,
            log: None,
            lifecycle_targets: Vec::new(),
            tick: Some(TickSeed {
                name: tick_name.to_string(),
                state_entity: entity_id
                    .unwrap_or(crate::process_result::RUNTIME_SINGLETON)
                    .to_string(),
                all_rows: entity_id.is_none(),
            }),
            program: false,
        }
    }

    pub fn start_isolated_step(
        &self,
        trait_name: &str,
        row: Option<&str>,
        event_name: &str,
        payload: Value,
        tick: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.turn_here().start_isolated_step(trait_name, row, event_name, payload, tick)
    }

    pub(crate) fn step_self_run(
        &self,
        trait_name: &str,
        row: Option<&str>,
        event_name: &str,
        payload: Value,
        tick: Option<&str>,
    ) -> Result<DispatchOutcomes, String> {
        self.turn_here().step_self_run(trait_name, row, event_name, payload, tick)
    }

    pub(super) fn run_of_each(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> DispatchRun {
        self.turn_here().run_of_each(traits, entity_id, event_name, payload, delivery, log)
    }

    fn declare_boot_mount(&self, route: Option<&str>, seeds: &[MountSeed], payload: &Value) {
        self.turn_here().declare_boot_mount(route, seeds, payload)
    }

    pub(super) fn run_of_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> DispatchRun {
        self.turn_here().run_of_mount(seeds, entity_id, payload)
    }

    pub(super) fn run_of(&self, plans: Vec<SeedPlan>) -> DispatchRun {
        self.turn_here().run_of(plans)
    }

    /// A cost scope for a dispatch an enabled observer wants measured (EXEC-COST-1, EXEC-DIST-14).
    pub(super) fn observed_cost_scope(&self) -> Option<crate::kernel::CostScope> {
        let observer = self.dispatch_observer.read().clone()?;
        ((observer.enabled)() && (observer.cost)()).then(crate::kernel::CostScope::enter)
    }

    pub(super) fn observe_dispatch(&self, run: &DispatchRun, error: Option<String>) {
        self.turn_here().observe_dispatch(run, error)
    }
}

impl crate::kernel::Turn<'_> {
    /// Put back what the step a panic unwound through set and never unset: its call site, its staged identity, theme,
    /// `mem/*`, gpu and worklist changes are dropped as an uncommitted step's are, the deliveries it held for later are
    /// dropped, and a provisional transition it had not reached goes back to the state it left.
    fn restore_after_crash(&self) {
        self.io.set_call_site(None);
        *self.scratch().step_site.write() = None;
        *self.scratch().step_frame.write() = None;
        self.scratch().render_scopes.write().clear();
        self.scratch().program_inbox.write().clear();
        self.scratch().asker_inbox.write().clear();
        self.scratch().isolated_directives.write().clear();
        if let Some(dispatch) = self.held_dispatch() {
            self.end_dispatch_mem(dispatch);
            CRASHED.with(|crashed| crashed.set(Some(dispatch)));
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
            self.return_unmoved(&commit);
        }
    }

    /// Dispatch an event with full cross-trait listener fan-out, mirroring the canonical
    /// runtime's EventBus. The target trait processes the event; then every trait whose
    /// `listens` matches `(event, source-trait)` processes its triggered event, and any
    /// `emit` effect fans out the same way. Returns one outcome per processed trait, in
    /// dispatch order, so the caller merges their effects into a single response. A
    /// `(trait, event, from, payload, frame)` visited-set bounds cycles (`DispatchVisits`).
    ///
    /// This is the single dispatch entry point the client bridge and server route call —
    /// `process_event` is the single-trait primitive it builds on. Without this, a user
    /// event sent to one trait (e.g. a "New Item" button's `CREATE`) never reaches the
    /// modal trait that *listens* for it, so nothing happens (RS-G20).
    pub fn dispatch(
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
    pub fn dispatch_continuing(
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
        if let Some(owner) = self.session_entry_owner() {
            return self.on(&owner).dispatch_entered(trait_name, entity_id, event_name, payload, delivery, log);
        }
        let (trait_name, entity_id, event_name) = (trait_name.to_string(), entity_id.map(str::to_string), event_name.to_string());
        let (delivery, log) = (delivery.cloned(), log.cloned());
        self.run_here(move |kernel| kernel.start_dispatch(&trait_name, entity_id.as_deref(), &event_name, payload, delivery.as_ref(), log.as_ref()))
    }

    /// A dispatch the program answers for and no viewer asked: an inbound hook's delivery. Its steps are program-session
    /// steps (EXEC-FIELD-3): they read the anonymous viewer, read rows unscoped and may make `server` writes.
    pub(crate) fn dispatch_program(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.contain_dispatch(move || self.dispatch_program_uncontained(trait_name, event_name, payload))
    }

    fn dispatch_program_uncontained(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        let (trait_name, event_name) = (trait_name.to_string(), event_name.to_string());
        self.run_here(move |kernel| kernel.start_dispatch_program(&trait_name, &event_name, payload))
    }

    /// [`Self::dispatch_program`] as a resumable dispatch.
    pub(crate) fn start_dispatch_program(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        let hold = self.hold_host_run(trait_name, None)?;
        self.require_payload([(trait_name, event_name)], &payload)?;
        let mut run = self.run_of_dispatch(trait_name, None, event_name, payload, None, None);
        run.program = true;
        let mut continuation = RuntimeKernel::continuation_of(run);
        continuation.host_hold = hold;
        self.drive_entry(continuation)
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
        candidates
            .iter()
            .filter(|t| self.trait_handles(t, &self.current_state_name(t, Some(eid)), event_name))
            .cloned()
            .collect()
    }

    /// The held state of each of `traits` (its initial one while untouched).
    pub fn held_states(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
    ) -> HashMap<String, String> {
        let eid = entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
        traits
            .iter()
            .map(|t| (t.clone(), self.current_state_name(t, Some(eid))))
            .collect()
    }

    /// [`Self::dispatch`] to each of `traits` as its own seed, in order, with the shared `payload`.
    pub fn dispatch_each(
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
        if let Some(owner) = self.session_entry_owner() {
            return self.on(&owner).dispatch_each(traits, entity_id, event_name, payload);
        }
        let (traits, entity_id, event_name) = (traits.to_vec(), entity_id.map(str::to_string), event_name.to_string());
        self.run_here(move |kernel| kernel.start_dispatch_each(&traits, entity_id.as_deref(), &event_name, payload, None, None))
    }

    /// [`Self::dispatch_each`] as a resumable dispatch.
    pub fn start_dispatch_each(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = self.session_owner() {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).start_dispatch_each(traits, entity_id, event_name, payload, delivery, log).map(|progress| RuntimeKernel::owned_by(progress, &owner));
        }
        self.admit_entry()?;
        self.require_payload(traits.iter().map(|t| (t.as_str(), event_name)), &payload)?;
        let run = self.run_of_each(traits, entity_id, event_name, payload, delivery, log);
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    /// A mount batch (`EventRequest.mount`): each seed runs its own lifecycle event, in
    /// order, with the shared `payload`. The client's mount (`_awaitingInit`) is synced
    /// once against every seed, so no seed's held delivery leaves before its own step.
    /// A seed naming no registered trait is skipped. JS twin: `evaluateOrbitalEvent`'s
    /// `request.mount` branch.
    pub fn dispatch_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        if let Some(owner) = self.session_owner() {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).dispatch_mount(seeds, entity_id, payload);
        }
        self.dispatch_route_mount(None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_mount`] for a batch that opens `route`: the traits that listen for `$MOUNT` are delivered it, with the
    /// page's `{ page, route, traits, entities }`, and settle before the first seed runs (EXEC-SEED-7).
    pub fn dispatch_route_mount(
        &self,
        route: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        if let Some(owner) = self.session_owner() {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).dispatch_route_mount(route, seeds, entity_id, payload);
        }
        self.dispatch_route_mount_crumbed(route, None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_route_mount`] for a route a `(navigate path payload { crumb })` opened: `$MOUNT` carries `crumb`.
    pub fn dispatch_route_mount_crumbed(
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
        if let Some(owner) = self.session_owner() {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).dispatch_route_mount_crumbed(route, crumb, seeds, entity_id, payload);
        }
        let payload = self.with_route_params(route, payload);
        self.require_payload(
            seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())),
            &payload,
        )?;
        let announced = match route {
            Some(route) => self.route_mount_deliveries(route, crumb)?,
            None => VecDeque::new(),
        };
        let mut outcomes = Vec::new();
        if !announced.is_empty() {
            let _announcing = Announcing::enter(&self.mount);
            let row = entity_id.map(str::to_string);
            outcomes.extend(self.run_here(move |kernel| kernel.start_dispatch_announce(announced, row.as_deref()))?);
        }
        self.declare_boot_mount(route, seeds, &payload);
        let (seeds, row) = (seeds.to_vec(), entity_id.map(str::to_string));
        outcomes.extend(self.run_here(move |kernel| {
            kernel.admit_entry()?;
            kernel.drive_entry(RuntimeKernel::continuation_of(kernel.run_of_mount(&seeds, row.as_deref(), payload)))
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
    ) -> Result<Option<(String, Vec<(String, ProcessEventResult)>)>, KernelError> {
        self.contain_dispatch(move || self.announce_browser_run_mount_uncontained(route, crumb))
    }

    fn announce_browser_run_mount_uncontained(
        &self,
        route: &str,
        crumb: Option<&str>,
    ) -> Result<Option<(String, Vec<(String, ProcessEventResult)>)>, KernelError> {
        let browser_run = self.browser_run_traits();
        let deliveries: VecDeque<CascadeItem> = self
            .route_mount_deliveries(route, crumb)?
            .into_iter()
            .filter(|d| browser_run.contains(&d.trait_name))
            .collect();
        let Some(first) = deliveries.front().map(|d| d.trait_name.clone()) else {
            return Ok(None);
        };
        let _announcing = Announcing::enter(&self.mount);
        Ok(Some((first, self.run_here(move |kernel| kernel.start_dispatch_announce(deliveries, None))?)))
    }

    /// [`Self::dispatch_continuing`] as a resumable dispatch: it runs until it needs I/O it has no
    /// answer for and returns [`Progress::Await`] with the requests, or [`Progress::Done`] with the outcomes.
    pub fn start_dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_dispatch_as(trait_name, entity_id, event_name, payload, delivery, log, false)
    }

    /// [`Self::start_dispatch`] for the completion of a keyed ask: `program_step` is whether the step that made the ask
    /// was the program's, and the completion then runs as one (EXEC-FIELD-3). A fresh dispatch never inherits it.
    pub(crate) fn start_dispatch_as(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
        program_step: bool,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = self.session_owner().or_else(|| self.row_dispatch_owner(trait_name, entity_id)) {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).start_dispatch_as(trait_name, entity_id, event_name, payload, delivery, log, program_step).map(|progress| RuntimeKernel::owned_by(progress, &owner));
        }
        self.admit_entry()?;
        let hold = self.hold_host_run(trait_name, entity_id)?;
        self.require_payload([(trait_name, event_name)], &payload)?;
        let mut run = self.run_of_dispatch(trait_name, entity_id, event_name, payload, delivery, log);
        run.continues_program_step |= program_step;
        let mut continuation = RuntimeKernel::continuation_of(run);
        continuation.host_hold = hold;
        self.drive_entry(continuation)
    }

    /// [`Self::dispatch_mount`] as a resumable dispatch.
    pub fn start_dispatch_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = self.session_owner() {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).start_dispatch_mount(seeds, entity_id, payload).map(|progress| RuntimeKernel::owned_by(progress, &owner));
        }
        self.start_dispatch_route_mount(None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_route_mount`] as a resumable dispatch.
    pub fn start_dispatch_route_mount(
        &self,
        route: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = self.session_owner() {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).start_dispatch_route_mount(route, seeds, entity_id, payload).map(|progress| RuntimeKernel::owned_by(progress, &owner));
        }
        self.start_dispatch_route_mount_crumbed(route, None, seeds, entity_id, payload)
    }

    /// [`Self::start_dispatch_route_mount`] for a route a `(navigate path payload { crumb })` opened: `$MOUNT` carries `crumb`.
    pub fn start_dispatch_route_mount_crumbed(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = self.session_owner() {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).start_dispatch_route_mount_crumbed(route, crumb, seeds, entity_id, payload).map(|progress| RuntimeKernel::owned_by(progress, &owner));
        }
        let payload = self.with_route_params(route, payload);
        self.admit_entry()?;
        self.require_payload(
            seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())),
            &payload,
        )?;
        let run = self.run_of_route_mount(route, crumb, seeds, entity_id, payload)?;
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    pub(in crate::kernel) fn start_dispatch_announce(
        &self,
        deliveries: VecDeque<CascadeItem>,
        entity_id: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = self.session_owner() {
            let _locale = self.carry_locale(&owner);
            return self.on(&owner).start_dispatch_announce(deliveries, entity_id).map(|progress| RuntimeKernel::owned_by(progress, &owner));
        }
        self.admit_entry()?;
        let mut run = self.run_of_mount(&[], entity_id, Value::Null);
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
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<DispatchRun, KernelError> {
        self.declare_boot_mount(route, seeds, &payload);
        let mut run = self.run_of_mount(seeds, entity_id, payload);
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
    pub fn resume(
        &self,
        continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.contain_dispatch(move || self.resume_uncontained(continuation, replies))
    }

    fn resume_uncontained(
        &self,
        mut continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = continuation.owner.clone().filter(|owner| !std::ptr::eq(Arc::as_ptr(owner), self.kernel())) {
            return self.on(&owner).resume(continuation, replies).map(|progress| RuntimeKernel::owned_by(progress, &owner));
        }
        if let Some(asks) = continuation.run.context.take_asks() {
            asks.resumed();
        }
        self.admit_entry()?;
        continuation.asks_open = false;
        drop(continuation.held.take());
        accept_into(&mut continuation, replies, &|request, answer| {
            self.checked_answer(request, answer)
        })?;
        self.drive_entry(continuation)
    }

    /// Drive a dispatch: one parked on a host ask holds only its own process, whose other messages wait for it; a
    /// yielded one is its process's next message.
    pub(super) fn drive_entry(
        &self,
        continuation: DispatchContinuation,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.contain_dispatch(move || self.drive_entry_uncontained(continuation))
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
                // gives the thread back; the session keeps its turn, as for a store call (P5-4). A reply already landed,
                // or a drive that cannot park, goes on and applies it.
                Progress::Await { continuation: parked, requests } if requests.is_empty() && parked.parked_on_owner_call().is_some() => {
                    let waits = parked.parked_on_owner_call().is_some_and(|slot| !slot.ready());
                    if waits && outermost && self.parks_here() {
                        let session = self.hold_parked_turn(parked.run.context.session(), RuntimeKernel::called_instance(&parked.run), None);
                        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                        self.schedule_point("reply-wait");
                        crate::kernel::owners::stash_parked_session_turn(session);
                        return Ok(Progress::Await { continuation: parked, requests: Vec::new() });
                    }
                    continuation = parked;
                }
                // A run whose children (EXEC-CONC-1a) are all parked, each on its store call or its call to another owner,
                // parks on all of them with one wake, or its outermost drive waits in place for the first reply (P-058 L7).
                Progress::Await { continuation: parked, requests }
                    if requests.is_empty() && outermost && self.owners.get().is_some() && RuntimeKernel::parked_on_children(&parked) =>
                {
                    let waits = RuntimeKernel::child_waits(&parked);
                    if !RuntimeKernel::parked_reply_ready(&parked) {
                        let parks = self.parks_here();
                        let session = if parks {
                            self.hold_parked_turn(parked.run.context.session(), RuntimeKernel::called_instance(&parked.run), None)
                        } else {
                            self.hold_session_turn(parked.run.context.session())
                        };
                        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                        self.schedule_point("reply-wait");
                        if parks {
                            crate::kernel::owners::stash_parked_session_turn(session);
                            return Ok(Progress::Await { continuation: parked, requests: Vec::new() });
                        }
                        if let Err(error) = self.wait_for_a_child(&waits) {
                            self.observe_dispatch(&parked.run, Some(error.to_string()));
                            return Err(DispatchError::Kernel(error));
                        }
                        drop(session);
                    }
                    continuation = parked;
                }
                Progress::Await {
                    continuation: parked,
                    requests,
                } if requests.is_empty() && parked.parked_on_call().is_some() => {
                    // A reply already in is taken where the outermost drive stands: nothing is lent or given up (P-058 L1).
                    let call = parked.parked_on_call().cloned().filter(|call| !(call.ready() && outermost));
                    if let Some(call) = call {
                        if outermost {
                            let parks = !call.ready() && self.parks_here();
                            // The session keeps its turn while it waits (owner 2026-11-30, Q1).
                            let session = if parks {
                                self.hold_parked_turn(parked.run.context.session(), RuntimeKernel::called_instance(&parked.run).or_else(|| RuntimeKernel::route_instance(&parked.run)), Some(call.key()))
                            } else {
                                self.hold_session_turn(parked.run.context.session())
                            };
                            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                            self.schedule_point("reply-wait");
                            // A viewer's dispatch run as its session's message ends its turn here and gives the thread back
                            // (P5-4): its rest goes to the front of the mailbox once the call's reply lands.
                            if parks {
                                crate::kernel::owners::stash_parked_session_turn(session);
                                return Ok(Progress::Await { continuation: parked, requests: Vec::new() });
                            }
                            let pool = self.owners.get().map(|pool| &**pool);
                            if let Err(error) = crate::kernel::owners::OwnerPool::wait_in_place(pool, "a dispatch's wait on a call", || call.ready(), || call.wait()) {
                                call.give_up();
                                self.end_asking_frame(&parked);
                                self.observe_dispatch(&parked.run, Some(error.to_string()));
                                return Err(DispatchError::Kernel(error));
                            }
                        } else {
                            // A nested crossing holds the thread the reply needs, whatever kernel it runs on (owner 2026-12-02).
                            let edge = RuntimeKernel::nested_store_crossing(&parked, call.key());
                            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, "owner:nested-crossing-refused");
                            call.give_up();
                            self.end_asking_frame(&parked);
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
                            IoRequest::CallService { key, .. } => key.clone(),
                            _ => None,
                        })
                        .collect();
                    continuation.keyed = Some(Box::new(self.keyed_parks.hold(keys)));
                    drop(continuation.host_hold.take());
                } else {
                    continuation.keyed = None;
                    if requests.is_empty() {
                        continuation.running = true;
                    } else if outermost {
                        continuation.asks_open = true;
                        continuation.held = self.hold_parked_owner(continuation.run.context.session());
                    }
                }
                // The host answers these asks outside this drive: each keyed one is held as made by this run (EXEC-FIELD-3).
                if let Some(asks) = continuation.run.context.take_asks() {
                    asks.resumed();
                }
                let viewerless_tick = continuation.run.seed.as_ref().is_some_and(|seed| seed.tick.is_some()) && continuation.run.context.session().is_none();
                let seam = continuation.run.program || viewerless_tick;
                let program_step = seam || continuation.run.seed.as_ref().is_some_and(|seed| seed.program);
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

    /// A dispatch that gives up its wait on a store call never reads the driver's answer: the ask's frame ends here as an
    /// answered ask's does ([`Self::store_reply`]), what the driver deferred going when that settles (EXEC-STORE-4).
    fn end_asking_frame(&self, parked: &DispatchContinuation) {
        if let Some(leg) = RuntimeKernel::asking_run(parked).store.as_ref() {
            self.end_store_frame(&leg.ask.key);
        }
    }

    /// Whether a dispatch to `trait_name` from this thread is the program acting, and whether it continues a
    /// program-session step an asker asked for.
    pub(in crate::kernel) fn program_session_step(&self, trait_name: &str) -> (bool, bool) {
        // EXEC-FIELD-1: the signed-out program session's own dispatch to one of its `boot` traits is the program acting.
        // A viewer session's dispatch, or a signed-in program session's own, stays a viewer step.
        let in_program_session = !self.effect_executor.environment().is_client() && self.thread_session().is_none() && self.program_wide(trait_name);
        let program_acting = in_program_session && self.thread_asker().is_none() && self.session_identity().is_none();
        // EXEC-FIELD-3: a dispatch to a `boot` trait in the program session for an asker is the continuation of a
        // program-session step that viewer asked for (the completion of a keyed ask the step made). It comes from the
        // host, never from a client, and steps as the step that asked did, for the same asker.
        let continues_program_step = in_program_session && self.thread_asker().is_some();
        (program_acting, continues_program_step)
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
        let (program_acting, continues_program_step) = self.program_session_step(trait_name);
        let mut run = self.run_of(vec![SeedPlan {
            trait_name: trait_name.to_string(),
            entity_id: entity_id.map(str::to_string),
            event_name,
            payload,
            delivery: delivery.cloned(),
            log: log.cloned(),
            lifecycle_targets,
            tick: None,
            program: false,
        }]);
        run.program |= program_acting;
        run.continues_program_step = continues_program_step;
        run
    }

    /// One firing of `tick_name` on `trait_name` as a resumable dispatch. With no `entity_id` it runs over
    /// every row of the trait's entity (the kernel asks the host to list them); the trait's state is held
    /// under `entity_id`, else the singleton. JS twin: `OrbitalServerRuntime.executeTick`.
    pub fn start_dispatch_tick(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.contain_dispatch(move || self.start_dispatch_tick_uncontained(trait_name, entity_id, tick_name))
    }

    fn start_dispatch_tick_uncontained(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        tick_name: &str,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        self.ensure_trait_loaded(trait_name)?;
        let defs = self.registry.trait_definitions.read();
        let declared = defs.get(trait_name).ok_or_else(|| {
            DispatchError::Kernel(KernelError::TraitNotFound(trait_name.to_string()))
        })?;
        let Some(deadline) = declared.ticks.iter().flatten().find(|tick| tick.name == tick_name).map(|tick| tick.is_deadline()) else {
            return Err(DispatchError::Kernel(KernelError::TickNotFound { trait_name: trait_name.to_string(), tick: tick_name.to_string() }));
        };
        drop(defs);
        let due = self.take_due_rows(trait_name, tick_name);
        // EXEC-TICK-9: a deadline tick over the trait's rows steps only the rows whose instant has come, never every row,
        // each in the session that armed it; a row a scheduler owns fires there (EXEC-CONC-10).
        if !(deadline && entity_id.is_none()) {
            let run = self.run_of(vec![RuntimeKernel::tick_plan(trait_name, entity_id, tick_name)]);
            return self.drive_entry(RuntimeKernel::continuation_of(run));
        }
        let mut by_session: Vec<(Option<Arc<str>>, Vec<(String, String)>)> = Vec::new();
        for (session, state_entity, row) in due {
            match by_session.iter_mut().find(|(held, _)| *held == session) {
                Some((_, rows)) => rows.push((state_entity, row)),
                None => by_session.push((session, vec![(state_entity, row)])),
            }
        }
        let mut runs: Vec<DispatchRun> = Vec::new();
        for (session, rows) in by_session {
            let kept = self.send_tick_rows(trait_name, tick_name, session.clone(), rows);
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

    /// Run the delivery another owner sent this one along a crossing edge (EXEC-CONC-11), as its sender's dispatch goes on:
    /// in the sender's context, from its stamp, visits and loop counters, a cascade of its own from there.
    pub(crate) fn start_crossing(&self, sent: super::owners::SentUnit) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        let mut run = self.run_of(Vec::new());
        run.seed = Some(self.begin_sent(sent, &mut run));
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    /// Fire `tick_name` on the rows of `trait_name` another kernel handed this one, each `(state entity, row)`.
    pub(crate) fn start_tick_rows(&self, trait_name: &str, tick_name: &str, rows: &[(String, String)]) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        // A free that landed between the sender's check and this turn ended the session: its tick steps nothing (EXEC-DIST-9).
        if self.thread_session().is_some_and(|session| self.session_ended(&session)) {
            return Ok(Progress::Done(Vec::new()));
        }
        self.ensure_trait_loaded(trait_name)?;
        let plans = rows.iter().map(|(state_entity, row)| RuntimeKernel::due_tick_plan(trait_name, state_entity, row, tick_name)).collect();
        let run = self.run_of(plans);
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    /// One step of `trait_name` on `row`, and no cascade: `event` with `payload`, or the tick `tick`. Its own effects run,
    /// each ask parking and resuming as any dispatch's; nothing it emits, releases or drops is delivered. What a guest's
    /// host runs for `kernel/step` (EXEC-METAL-7).
    pub fn start_isolated_step(
        &self,
        trait_name: &str,
        row: Option<&str>,
        event_name: &str,
        payload: Value,
        tick: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        self.ensure_trait_loaded(trait_name)?;
        let mut run = match tick {
            Some(tick) => self.run_of(vec![self.step_tick_plan(trait_name, row, tick)]),
            None => self.run_of_dispatch(trait_name, row, event_name, payload, None, None),
        };
        run.isolated = true;
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    /// A step of this kernel's own `trait_name` that its `.lolo` kernel takes (`kernel/step "self"`) inside the client
    /// dispatch it runs: one step and no cascade, committed, its outcome joining that dispatch's.
    pub(crate) fn step_self_run(
        &self,
        trait_name: &str,
        row: Option<&str>,
        event_name: &str,
        payload: Value,
        tick: Option<&str>,
    ) -> Result<DispatchOutcomes, String> {
        if self.introspect.client_run.lock().is_none() {
            return Err("kernel/step \"self\" runs only inside a client dispatch the program's .lolo kernel runs".to_string());
        }
        let (trait_name, row, event_name, tick) = (trait_name.to_string(), row.map(str::to_string), event_name.to_string(), tick.map(str::to_string));
        let outcomes = self
            .run_here(move |kernel| kernel.start_isolated_step(&trait_name, row.as_deref(), &event_name, payload, tick.as_deref()))
            .map_err(|e| e.to_string())?;
        if let Some(ran) = self.introspect.client_run.lock().as_mut() {
            ran.extend(outcomes.iter().cloned());
        }
        Ok(outcomes)
    }

    pub(super) fn run_of_each(
        &self,
        traits: &[String],
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> DispatchRun {
        let lifecycle_targets: Vec<String> =
            if orbital_core_base::events::is_bus_excluded_event(event_name) {
                traits.to_vec()
            } else {
                Vec::new()
            };
        let (payload, awaiting) = take_awaiting_sidecar(payload);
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
        self.run_of(plans)
    }

    /// A host's boot mount (a server or process kernel, no route, no client mount riding the payload) declares its own seeds, so an earlier seed's
    /// emit waits for a later seed's lifecycle step (EXEC-SEED-2); a client's mount declares itself through its
    /// `_awaitingInit` sidecar.
    fn declare_boot_mount(&self, route: Option<&str>, seeds: &[MountSeed], payload: &Value) {
        if route.is_none()
            && payload.get_path("_awaitingInit").is_none()
            && !self.effect_executor.environment().is_client()
        {
            self.mount_traits(seeds.iter().map(|s| s.r#trait.clone()));
        }
    }

    pub(super) fn run_of_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> DispatchRun {
        let targets: Vec<String> = seeds.iter().map(|s| s.r#trait.clone()).collect();
        let (payload, awaiting) = take_awaiting_sidecar(payload);
        let mut first = true;
        let mut plans = Vec::new();
        for seed in seeds {
            if !self
                .registry
                .trait_definitions
                .read()
                .contains_key(&seed.r#trait)
            {
                continue;
            }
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
                program: false,
            });
        }
        self.run_of(plans)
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
        let mut run = DispatchRun {
            trace_seeds: plans
                .iter()
                .map(|p| crate::dispatch_trace::TraceSeed {
                    trait_name: p.trait_name.clone(),
                    entity_id: p.entity_id.clone(),
                    event: p.event_name.clone(),
                })
                .collect(),
            plans: plans.into(),
            preamble: None,
            seed: None,
            outcomes: Vec::new(),
            locale: self.scratch().dispatch_locale.read().clone(),
            origin: self.next_dispatch_origin(),
            provisional: None,
            program_deliveries: VecDeque::new(),
            asker_deliveries: None,
            program: false,
            continues_program_step: false,
            isolated: false,
            span,
            context: self.starting_context(),
        };
        if peaks_tracked() {
            let key = (self.kernel() as *const RuntimeKernel as usize, run.dispatch_id());
            DISPATCH_PEAKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, (orbital_core_base::alloc_meter::PeakWindow::open(), std::thread::current().id()));
            run.context.hold_peak(DispatchPeak(key));
        }
        run
    }

    pub(super) fn observe_dispatch(&self, run: &DispatchRun, error: Option<String>) {
        self.end_dispatch_mem(run.dispatch_id());
        let opened = run.context.peak_key().and_then(|key| DISPATCH_PEAKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key));
        if let Some((window, opened_on)) = opened {
            if opened_on == std::thread::current().id() {
                let seed = run.trace_seeds.first();
                tracing::debug!(
                    target: "almadar:runtime:mem",
                    trait_name = seed.map_or("", |s| s.trait_name.as_str()),
                    event = seed.map_or("", |s| s.event.as_str()),
                    peak_bytes = window.close(),
                    "dispatch peak"
                );
            }
        }
        self.offer_replies(&run.outcomes);
        if run.context.is_called() {
            return;
        }
        let Some(observer) = self.dispatch_observer.read().clone() else {
            return;
        };
        if !(observer.enabled)() {
            return;
        }
        let defs = self.registry.trait_definitions.read();
        let outcomes = run
            .outcomes
            .iter()
            .map(|(name, result)| {
                let observed_state = self.with_held_state(name, &result.state_entity_id, |state| state.current_state.clone());
                let mut trace = crate::dispatch_trace::transition_of(name, result, observed_state);
                let source = self.emit_source(name);
                trace.trait_id = source.trait_id;
                trace.orbital_id = source.orbital_id;
                if let Some(def) = defs.get(name) {
                    trace.definition_fingerprint = Some(
                        orbital_core_base::schema::trait_execution_fingerprint(def)
                            .expect("registered trait definition serializes"),
                    );
                    if let Some(metadata) = def.source_declaration.as_ref() {
                        trace.source_trait_id = Some(metadata.trait_id.clone());
                        trace.source_declaration_fingerprint = Some(metadata.fingerprint.clone());
                    }
                }
                trace
            })
            .collect();
        drop(defs);
        (observer.completed)(crate::dispatch_trace::DispatchTraceRecord {
            dispatch_id: run.origin.seq,
            seeds: run.trace_seeds.clone(),
            outcomes,
            error,
        });
    }
}

/// The `$MOUNT` window of a route mount: EXEC-SEED-2 holds nothing until it ends, however the announce ends.
struct Announcing<'a>(&'a RwLock<MountLifecycle>);

impl<'a> Announcing<'a> {
    fn enter(mount: &'a RwLock<MountLifecycle>) -> Self {
        mount.write().announcing = true;
        Self(mount)
    }
}

impl Drop for Announcing<'_> {
    fn drop(&mut self) {
        self.0.write().announcing = false;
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
            ..Default::default()
        };
        let store = Arc::new(InMemoryEntityCache::new()) as Store;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    fn page_state(kernel: &RuntimeKernel, session: &str) -> String {
        let _session = kernel.enter_session(session);
        kernel.get_state("Page", None).map(|state| state.current_state).unwrap_or_default()
    }

    type Parked = (crate::resumable::DispatchContinuation, Vec<PendingRequest>);

    /// `GO` started in `ana`'s session and parked on its first ask.
    fn parked_go(kernel: &RuntimeKernel) -> Parked {
        let _session = kernel.enter_session("ana");
        match kernel.start_dispatch("Page", None, "GO", Value::Null, None, None).unwrap() {
            Progress::Await { continuation, requests } => (continuation, requests),
            Progress::Done(_) => panic!("GO parks on its ask"),
        }
    }

    /// Answer the parked dispatch's asks from the calling thread until it ends.
    fn finish(kernel: &RuntimeKernel, store: &Store, parked: Parked) {
        finished(kernel, store, parked);
    }

    /// [`finish`], answering what the dispatch's steps did.
    fn finished(kernel: &RuntimeKernel, store: &Store, (mut continuation, mut requests): Parked) -> DispatchOutcomes {
        loop {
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
            let _session = kernel.enter_session("ana");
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
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    /// Start `pulse` on the singleton from inside `session`, as an owner's tick message does, and drive it to its end.
    fn pulse_in(kernel: &RuntimeKernel, store: &Store, session: &str) -> DispatchOutcomes {
        let _session = kernel.enter_session(session);
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        let progress = kernel.start_tick_rows("Beat", "pulse", &[(singleton.clone(), singleton)]).unwrap();
        let answer = |request: &IoRequest| BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(request);
        crate::resumable::drive_blocking(kernel, progress, &answer).unwrap()
    }

    fn beat_in(kernel: &RuntimeKernel, session: &str) -> (Option<String>, Option<f64>) {
        let _session = kernel.enter_session(session);
        let state = kernel.get_state("Beat", None).map(|state| state.current_state);
        let n = kernel.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").and_then(Value::as_number);
        (state, n)
    }

    fn ask_in(kernel: &RuntimeKernel, session: &str) {
        let _session = kernel.enter_session(session);
        kernel.dispatch("Beat", None, "ASK", Value::Null).unwrap();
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
        let config = crate::config::KernelConfig { service_handler: Some(Arc::new(HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..Default::default() };
        let store = Arc::new(InMemoryEntityCache::new()) as Store;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    /// `pulse` started in the program session, parked on its ask.
    fn parked_pulse(kernel: &RuntimeKernel) -> Parked {
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        match kernel.start_tick_rows("Beat", "pulse", &[(singleton.clone(), singleton)]).unwrap() {
            Progress::Await { continuation, requests } => (continuation, requests),
            Progress::Done(_) => panic!("pulse parks on its ask"),
        }
    }

    fn program_beat_n(kernel: &RuntimeKernel) -> Option<f64> {
        kernel.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").and_then(Value::as_number)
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
            let _foreign = kernel.enter_session("mallory");
            finish(&kernel, &store, parked);
        }
        assert_eq!(program_beat_n(&kernel), Some(1.0), "the tick resumed under another session did not step the program session");
        assert_eq!(beat_in(&kernel, "mallory"), (None, None), "the tick resumed under another session stepped that session");

        let (kernel, store) = parking_beat();
        let parked = parked_pulse(&kernel);
        let resuming = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let _foreign = resuming.enter_session("mallory");
            finish(&resuming, &store, parked);
        })
        .join()
        .unwrap();
        assert_eq!(program_beat_n(&kernel), Some(1.0), "the tick resumed on another thread did not step the program session");
        assert_eq!(beat_in(&kernel, "mallory"), (None, None), "the tick resumed on another thread stepped that session");
    }

    type Seen = Arc<std::sync::Mutex<Vec<bool>>>;

    /// Whether each dispatch that ends is detached, read while it is still being driven.
    fn watch_drives(kernel: &Arc<RuntimeKernel>) -> Seen {
        let seen: Seen = Arc::default();
        let record = Arc::clone(&seen);
        let driven = Arc::downgrade(kernel);
        kernel.set_dispatch_observer(Some(Arc::new(crate::dispatch_trace::DispatchObserver {
            enabled: Box::new(|| true),
            cost: Box::new(|| false),
            completed: Box::new(move |_: crate::dispatch_trace::DispatchTraceRecord| {
                record.lock().unwrap().push(driven.upgrade().is_some_and(|kernel| kernel.thread_detached()));
            }),
        })));
        seen
    }

    fn driven_detached(seen: &Seen) -> Vec<bool> {
        seen.lock().unwrap().clone()
    }

    #[test]
    fn a_detached_dispatch_resumed_on_another_thread_is_still_detached() {
        let (kernel, store) = asking_page();
        let seen = watch_drives(&kernel);
        let parked = {
            let _detached = kernel.enter_detached();
            parked_go(&kernel)
        };
        let resuming = Arc::clone(&kernel);
        std::thread::spawn(move || finish(&resuming, &store, parked)).join().unwrap();
        assert_eq!(driven_detached(&seen), vec![true], "the resumed run waited on deliveries a detached run only sends");
    }

    #[test]
    fn a_detached_units_context_reads_detached_while_another_unit_on_the_thread_does_not() {
        use crate::kernel::viewer_scope::RunContext;
        let (kernel, _) = asking_page();
        assert!(!kernel.thread_detached());
        let detached = Arc::new(RunContext::default()).stepping_as(None, None, true);
        let plain = Arc::new(RunContext::default()).stepping_as(None, None, false);
        {
            let _sent = kernel.enter_context(&detached);
            assert!(kernel.thread_detached());
            let _called = kernel.enter_context(&plain);
            assert!(!kernel.thread_detached(), "a unit whose context is not detached read the thread's detachment");
        }
        assert!(!kernel.thread_detached());
    }

    #[test]
    fn control_a_dispatch_resumed_on_a_detached_thread_is_not_detached() {
        let (kernel, store) = asking_page();
        let seen = watch_drives(&kernel);
        let parked = parked_go(&kernel);
        let resuming = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let _detached = resuming.enter_detached();
            finish(&resuming, &store, parked)
        })
        .join()
        .unwrap();
        assert_eq!(driven_detached(&seen), vec![false]);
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
            ..Default::default()
        };
        let store = Arc::new(InMemoryEntityCache::new()) as Store;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    /// `ana` is signed in as `user` and bound to `locale` and `theme`, as committed `identity/sign-in`, `locale/set` and
    /// `theme/set` steps of another of her dispatches leave her session.
    fn bind_ana(kernel: &RuntimeKernel, user: &str, locale: &str, theme: &str) {
        let _session = kernel.enter_session("ana");
        kernel.bind_test_identity(from_json_value(&json!({ "id": user })).unwrap());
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
        let _session = kernel.enter_session("ana");
        read_as(&kernel.dispatch("Page", None, "LOOK", Value::Null).unwrap(), "Page", "seen")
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
    use crate::resumable::{drive_blocking, IoRequest};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    /// `Desk` in a viewer's page fetches the store-bound `Ticket` t1; the `Rows` driver answers `ROW_READ` in its own step.
    fn kernel() -> (Arc<RuntimeKernel>, Arc<dyn EntitySource>) {
        let schema = from_json_value(&json!({ "name": "peaks", "typeContractVersion": 1, "orbitals": [
            { "name": "Tickets",
              "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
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
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    fn served() -> (Arc<RuntimeKernel>, Arc<crate::os_host::completion::KernelCompletionSink>, Arc<crate::os_host::completion::CompletionAnswerer>) {
        let (kernel, store) = kernel();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
            Arc::new(|_: Option<&crate::resumable::CallSite>, _: Value| {}),
        ));
        let answer: Arc<crate::os_host::completion::CompletionAnswerer> = Arc::new(move |request: &IoRequest| native.answer(request));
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
        kernel.program_kernels().iter().map(|owner| owner.dispatch_peaks_count()).sum()
    }

    fn desk_state(kernel: &RuntimeKernel, session: &str) -> String {
        let _session = kernel.enter_session(session);
        kernel.get_state("Desk", None).map(|state| state.current_state).unwrap_or_default()
    }

    // P-049: a viewer's store ask on a served kernel runs its driver's pass on the frame's worker, on another kernel than
    // the one that built the pass; every peak window the ask opened is closed once it has ended.
    #[test]
    fn a_viewers_store_ask_on_a_served_kernel_leaves_no_peak_window_open() {
        let (kernel, sink, answer) = served();
        {
            let _session = kernel.enter_session("tab-a");
            let scope = sink.begin_dispatch_for(Some("tab-a"));
            let progress = kernel.start_dispatch("Desk", None, "LOOK", Value::Null, None, None).unwrap();
            drive_blocking(&kernel, progress, &|request: &IoRequest| scope.answer(&*answer, request)).unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while (kernel.frame_mailbox_count() > 0 || open_peaks(&kernel) > 0) && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(desk_state(&kernel, "tab-a"), "seen", "the driver's reply reached the asker");
        assert_eq!(open_peaks(&kernel), 0, "a dispatch's peak window was left open");
    }

    // Control: with no owners served the driver's pass runs nested on the asking kernel, and closes its window there.
    #[test]
    fn control_a_store_ask_on_an_unserved_kernel_leaves_no_peak_window_open() {
        let (kernel, store) = kernel();
        let _session = kernel.enter_session("tab-a");
        let progress = kernel.start_dispatch("Desk", None, "LOOK", Value::Null, None, None).unwrap();
        drive_blocking(&kernel, progress, &|request: &IoRequest| crate::resumable::BlockingHost { source: &*store, service: None, substrate: None }.answer(request)).unwrap();
        assert_eq!(kernel.get_state("Desk", None).map(|state| state.current_state).as_deref(), Some("seen"));
        assert_eq!(open_peaks(&kernel), 0);
    }
}
