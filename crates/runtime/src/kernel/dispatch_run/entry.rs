//! Entry points: starting, continuing and resuming a dispatch, and the run each one builds.

use super::*;

/// Each run's peak window, open from its start to its end, by kernel and dispatch (P-049): held beside the run so the
/// run itself does not grow.
static DISPATCH_PEAKS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<(usize, u64), (orbital_core_base::alloc_meter::PeakWindow, std::thread::ThreadId)>>> =
    std::sync::LazyLock::new(Default::default);

impl RuntimeKernel {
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
        self.dispatch_entered(
            None, trait_name, entity_id, event_name, payload, delivery, log,
        )
    }

    /// [`Self::dispatch`] on behalf of the dispatch holding `turn` (EXEC-CONC-0): it re-enters that dispatch while
    /// it runs and is refused while it is parked on an ask.
    pub fn dispatch_in_turn(
        &self,
        turn: super::LaneTurn,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.dispatch_entered(
            Some(turn),
            trait_name,
            entity_id,
            event_name,
            payload,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_entered(
        &self,
        turn: Option<super::LaneTurn>,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
        delivery: Option<&DeliveryRecord>,
        log: Option<&DispatchLog>,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        if let (None, Some(owner)) = (turn, self.session_owner()) {
            return owner.dispatch_entered(None, trait_name, entity_id, event_name, payload, delivery, log);
        }
        let _lane = self.lane.enter(turn)?;
        self.require_payload([(trait_name, event_name)], &payload)?;
        let run = self.run_of_dispatch(trait_name, entity_id, event_name, payload, delivery, log);
        self.run_straight_through(run)
    }

    /// A dispatch the program answers for and no viewer asked: an inbound hook's delivery. Its steps are program-session
    /// steps (EXEC-FIELD-3): they read the anonymous viewer, read rows unscoped and may make `server` writes.
    pub(crate) fn dispatch_program(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        let _lane = self.lane.enter(None)?;
        self.require_payload([(trait_name, event_name)], &payload)?;
        let mut run = self.run_of_dispatch(trait_name, None, event_name, payload, None, None);
        run.program = true;
        self.run_straight_through(run)
    }

    /// [`Self::dispatch_program`] as a resumable dispatch.
    pub(crate) fn start_dispatch_program(
        &self,
        trait_name: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let lane = self.lane.enter(None)?;
        self.require_payload([(trait_name, event_name)], &payload)?;
        let mut run = self.run_of_dispatch(trait_name, None, event_name, payload, None, None);
        run.program = true;
        self.drive_entry(lane, Self::continuation_of(run))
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
        if let Some(owner) = self.session_owner() {
            return owner.dispatch_each(traits, entity_id, event_name, payload);
        }
        let _lane = self.lane.enter(None)?;
        self.require_payload(traits.iter().map(|t| (t.as_str(), event_name)), &payload)?;
        let run = self.run_of_each(traits, entity_id, event_name, payload, None, None);
        self.run_straight_through(run)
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
            return owner.start_dispatch_each(traits, entity_id, event_name, payload, delivery, log).map(|progress| Self::owned_by(progress, &owner));
        }
        let lane = self.lane.enter(None)?;
        self.require_payload(traits.iter().map(|t| (t.as_str(), event_name)), &payload)?;
        let run = self.run_of_each(traits, entity_id, event_name, payload, delivery, log);
        self.drive_entry(lane, Self::continuation_of(run))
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
            return owner.dispatch_mount(seeds, entity_id, payload);
        }
        self.dispatch_route_mount(None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_mount`] for a batch that opens `route`: the traits that listen for `$MOUNT` are delivered it, with the
    /// page's `{ page, route, traits, entities }`, and settle before the first seed runs (EXEC-SEED-7).
    /// A route mount's payload with the params of the route it opens: a leg's payload may lack them (a browser posts
    /// the mount with a carried leg's), and every seed of a route mount runs with them (EXEC-ENDPOINT-3); a key the
    /// payload carries wins.
    fn with_route_params(&self, route: Option<&str>, payload: Value) -> Value {
        match (route.map(|route| self.route_mount_payload(route)), payload) {
            (Some(Value::Object(params)), Value::Object(mut own)) => {
                for (key, value) in params.iter() {
                    if !own.contains_key(key) {
                        own.insert(key.clone(), value.clone());
                    }
                }
                Value::Object(own)
            }
            (Some(params @ Value::Object(_)), Value::Null) => params,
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
        if let Some(owner) = self.session_owner() {
            return owner.dispatch_route_mount(route, seeds, entity_id, payload);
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
        if let Some(owner) = self.session_owner() {
            return owner.dispatch_route_mount_crumbed(route, crumb, seeds, entity_id, payload);
        }
        let payload = self.with_route_params(route, payload);
        let _lane = self.lane.enter(None)?;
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
            let mut run = self.run_of_mount(&[], entity_id, Value::Null);
            run.preamble = Some(Box::new(Preamble {
                row: entity_id.map(str::to_string),
                deliveries: announced,
            }));
            outcomes.extend(self.run_straight_through(run)?);
        }
        self.declare_boot_mount(route, seeds, &payload);
        outcomes.extend(self.run_straight_through(self.run_of_mount(seeds, entity_id, payload))?);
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
        let browser_run = self.browser_run_traits();
        let deliveries: VecDeque<CascadeItem> = self
            .route_mount_deliveries(route, crumb)?
            .into_iter()
            .filter(|d| browser_run.contains(&d.trait_name))
            .collect();
        let Some(first) = deliveries.front().map(|d| d.trait_name.clone()) else {
            return Ok(None);
        };
        let _lane = self.lane.enter(None)?;
        let _announcing = Announcing::enter(&self.mount);
        let mut run = self.run_of_mount(&[], None, Value::Null);
        run.preamble = Some(Box::new(Preamble {
            row: None,
            deliveries,
        }));
        Ok(Some((first, self.run_straight_through(run)?)))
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
        if let Some(owner) = self.session_owner() {
            return owner.start_dispatch(trait_name, entity_id, event_name, payload, delivery, log).map(|progress| Self::owned_by(progress, &owner));
        }
        let lane = self.lane.enter(None)?;
        self.require_payload([(trait_name, event_name)], &payload)?;
        let run = self.run_of_dispatch(trait_name, entity_id, event_name, payload, delivery, log);
        self.drive_entry(lane, Self::continuation_of(run))
    }

    /// [`Self::start_dispatch`] for a keyed ask's completion: routed to a program-wide (`boot`) trait it is the program's own
    /// step, as the delivery that asked for it was, while `@user` stays whoever asked (EXEC-FIELD-3).
    pub(crate) fn start_completion_dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event_name: &str,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = self.session_owner() {
            return owner.start_completion_dispatch(trait_name, entity_id, event_name, payload).map(|progress| Self::owned_by(progress, &owner));
        }
        let lane = self.lane.enter(None)?;
        self.require_payload([(trait_name, event_name)], &payload)?;
        let mut run = self.run_of_dispatch(trait_name, entity_id, event_name, payload, None, None);
        if !self.effect_executor.environment().is_client() && self.program_wide(trait_name) {
            for plan in run.plans.iter_mut() {
                plan.program = true;
            }
        }
        self.drive_entry(lane, Self::continuation_of(run))
    }

    /// [`Self::dispatch_mount`] as a resumable dispatch.
    pub fn start_dispatch_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = self.session_owner() {
            return owner.start_dispatch_mount(seeds, entity_id, payload).map(|progress| Self::owned_by(progress, &owner));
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
            return owner.start_dispatch_route_mount(route, seeds, entity_id, payload).map(|progress| Self::owned_by(progress, &owner));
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
            return owner.start_dispatch_route_mount_crumbed(route, crumb, seeds, entity_id, payload).map(|progress| Self::owned_by(progress, &owner));
        }
        let payload = self.with_route_params(route, payload);
        let lane = self.lane.enter(None)?;
        self.require_payload(
            seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())),
            &payload,
        )?;
        let run = self.run_of_route_mount(route, crumb, seeds, entity_id, payload)?;
        self.drive_entry(lane, Self::continuation_of(run))
    }

    /// EXEC-SEED-7 for a host that settles deferred asks on threads of its own: the `$MOUNT` deliveries run as a
    /// dispatch of their own, the kernel waits until every ask they deferred, and every ask those asks' completions
    /// and dispatches deferred, has settled, and only then the seeds run. `drive` runs one started dispatch to its end.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn run_route_mount<E>(
        &self,
        route: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
        mut drive: impl FnMut(
            Result<Progress<DispatchOutcomes>, DispatchError>,
        ) -> Result<DispatchOutcomes, E>,
    ) -> Result<DispatchOutcomes, E> {
        let payload = self.with_route_params(route, payload);
        let announced = match self.require_payload(
            seeds.iter().map(|s| (s.r#trait.as_str(), s.event.as_str())),
            &payload,
        ) {
            Err(error) => return drive(Err(error.into())),
            Ok(()) => match route
                .map(|route| self.route_mount_deliveries(route, None))
                .transpose()
            {
                Err(error) => return drive(Err(error.into())),
                Ok(deliveries) => deliveries.unwrap_or_default(),
            },
        };
        if announced.is_empty() {
            return drive(self.start_dispatch_mount(seeds, entity_id, payload));
        }
        let lineage = std::sync::Arc::new(super::mount_barrier::MountLineage::default());
        let mut outcomes = {
            let _announcing = Announcing::enter(&self.mount);
            let _lineage = super::mount_barrier::enter_lineage(Some(lineage.clone()));
            let announced = drive(self.start_dispatch_announce(announced, entity_id))?;
            lineage.wait_settled();
            announced
        };
        outcomes.extend(drive(self.start_dispatch_mount(seeds, entity_id, payload))?);
        Ok(outcomes)
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn start_dispatch_announce(
        &self,
        deliveries: VecDeque<CascadeItem>,
        entity_id: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let lane = self.lane.enter(None)?;
        let mut run = self.run_of_mount(&[], entity_id, Value::Null);
        run.preamble = Some(Box::new(Preamble {
            row: entity_id.map(str::to_string),
            deliveries,
        }));
        self.drive_entry(lane, Self::continuation_of(run))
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
        mut continuation: DispatchContinuation,
        replies: Vec<IoReply>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(owner) = continuation.owner.clone().filter(|owner| !std::ptr::eq(Arc::as_ptr(owner), self)) {
            return owner.resume(continuation, replies).map(|progress| Self::owned_by(progress, &owner));
        }
        let _held_in = continuation.session.clone().map(|session| self.enter_session(&session));
        let lane = match continuation.lane.take() {
            Some(hold) => hold.resume(),
            None => self.lane.enter(None)?,
        };
        accept_into(&mut continuation, replies, &|request, answer| {
            self.checked_answer(request, answer)
        })?;
        self.drive_entry(lane, continuation)
    }

    /// Drive a dispatch entered on `lane`: a dispatch parked on an ask keeps the lane until it commits.
    pub(super) fn drive_entry(
        &self,
        mut lane: super::lane::LaneGuard,
        mut continuation: DispatchContinuation,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let driven = loop {
            match self.drive_resumable(continuation)? {
                Progress::Await {
                    continuation: parked,
                    requests,
                } if requests.is_empty() && parked.parked_on_reply().is_some() => {
                    // An in-place nested dispatch cannot give up its holder's lane: it lends it to its ask's driver work.
                    if lane.is_outermost() {
                        let wait = parked.parked_on_reply().cloned();
                        drop(lane);
                        if let Some(wait) = wait {
                            wait.wait();
                        }
                        lane = self.lane.enter(None)?;
                    } else if let Some(wait) = parked.parked_on_reply() {
                        wait.wait_lent(&lane);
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
                if Self::parked_on_keyed_calls_only(&continuation, &requests) {
                    let keys = requests
                        .iter()
                        .filter_map(|pending| match &pending.request {
                            IoRequest::CallService { key, .. } => key.clone(),
                            _ => None,
                        })
                        .collect();
                    continuation.keyed = Some(Box::new(self.keyed_parks.hold(keys)));
                    drop(lane);
                } else {
                    continuation.keyed = None;
                    let event = continuation.run.parked_event();
                    continuation.lane = lane.park(event);
                }
                Ok(Progress::Await {
                    continuation,
                    requests,
                })
            }
            done => Ok(done),
        }
    }

    /// A dispatch parked only on keyed, routed `call-service` asks has reached the declared async boundary: it
    /// commits and frees the lane, and its answer is handled as a dispatch queued behind the lane (EXEC-CONC-0). Any
    /// unkeyed ask, or a store leg in flight, keeps the lane until the dispatch commits (EXEC-CONC-1).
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
            lane: None,
            keyed: None,
            children: Default::default(),
            child_waited: false,
            owner: None,
            session: None,
        }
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
            self.program_wide(trait_name) && self.listen_row_of_request(trait_name, &event_name, &payload).as_deref() == Some(row)
        };
        if entity_id.is_none_or(|row| row == crate::process_result::RUNTIME_SINGLETON || names_its_listen_row(row)) && delivery.is_none() {
            if let Some(item) = self.program_request_delivery(trait_name, &event_name, &payload) {
                let mut run = self.run_of(Vec::new());
                run.program_deliveries = VecDeque::from([item]);
                return run;
            }
        }
        let program_acting = self.program_acting(trait_name);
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
        let lane = self.lane.enter(None)?;
        self.ensure_trait_loaded(trait_name)?;
        let defs = self.registry.trait_definitions.read();
        let declared = defs.get(trait_name).ok_or_else(|| {
            DispatchError::Kernel(KernelError::TraitNotFound(trait_name.to_string()))
        })?;
        let Some(deadline) = declared.ticks.iter().flatten().find(|tick| tick.name == tick_name).map(|tick| tick.is_deadline()) else {
            return Err(DispatchError::Kernel(KernelError::Internal(format!(
                "tick '{tick_name}' not found on '{trait_name}'"
            ))));
        };
        drop(defs);
        // EXEC-TICK-9: a deadline tick over the trait's rows steps only the rows whose instant has come, never every row,
        // each in the session its state lives in; a row a scheduler owns fires there (EXEC-CONC-10).
        if !(deadline && entity_id.is_none()) {
            let run = self.run_of(vec![Self::tick_plan(trait_name, entity_id, tick_name)]);
            return self.drive_entry(lane, Self::continuation_of(run));
        }
        let (session, due) = self.take_due_rows(trait_name, tick_name);
        let Some(session) = session else {
            let plans = self.send_tick_rows(trait_name, tick_name, due).iter().map(|(state_entity, row)| self.due_tick_plan(trait_name, state_entity, row, tick_name, true)).collect();
            let run = self.run_of(plans);
            return self.drive_entry(lane, Self::continuation_of(run));
        };
        if self.session_ended(&session) {
            return Ok(Progress::Done(DispatchOutcomes::default()));
        }
        if let Some(owner) = self.viewer_owner(&session) {
            drop(lane);
            return owner.start_tick_rows_in(trait_name, tick_name, &due, Some(session)).map(|progress| Self::owned_by(progress, &owner));
        }
        drop(lane);
        self.start_tick_rows_in(trait_name, tick_name, &due, Some(session))
    }

    /// Run the deliveries another owner sent this one along crossing edges (EXEC-CONC-10), in the order it sent them,
    /// in the program session, as a dispatch of their own.
    pub(crate) fn start_crossing(&self, items: VecDeque<CascadeItem>) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let lane = self.lane.enter(None)?;
        let mut run = self.run_of(Vec::new());
        run.program_deliveries = items;
        self.drive_entry(lane, Self::continuation_of(run))
    }

    /// Fire `tick_name` on the rows of `trait_name` another kernel handed this one, each `(state entity, row)`.
    pub(crate) fn start_tick_rows(&self, trait_name: &str, tick_name: &str, rows: &[(String, String)]) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_tick_rows_in(trait_name, tick_name, rows, None)
    }

    /// Fire `tick_name` on `rows` inside `session` (the program session for none), and carry the session to a resume.
    fn start_tick_rows_in(&self, trait_name: &str, tick_name: &str, rows: &[(String, String)], session: Option<Arc<str>>) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let _held_in = session.as_deref().map(|session| self.enter_session(session));
        let lane = self.lane.enter(None)?;
        self.ensure_trait_loaded(trait_name)?;
        let plans = rows.iter().map(|(state_entity, row)| self.due_tick_plan(trait_name, state_entity, row, tick_name, session.is_none())).collect();
        let mut continuation = Self::continuation_of(self.run_of(plans));
        continuation.session = session;
        self.drive_entry(lane, continuation)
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
    /// have stepped it (EXEC-TICK-5), its state held under `state_entity`. A program-session row fires working for the
    /// viewer its arming step worked for (EXEC-FIELD-3).
    fn due_tick_plan(&self, trait_name: &str, state_entity: &str, row: &str, tick_name: &str, program: bool) -> SeedPlan {
        let mut plan = Self::tick_plan(trait_name, Some(state_entity), tick_name);
        plan.entity_id = (!row.is_empty() && row != crate::process_result::RUNTIME_SINGLETON).then(|| row.to_string());
        if let (true, Some(seed)) = (program, plan.tick.as_mut()) {
            seed.asker = self.deadline_fires_for(trait_name, state_entity, row);
        }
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
                asker: None,
            }),
            program: false,
        }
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
        let lane = self.lane.enter(None)?;
        self.ensure_trait_loaded(trait_name)?;
        let mut run = match tick {
            Some(tick) => self.run_of(vec![self.step_tick_plan(trait_name, row, tick)]),
            None => self.run_of_dispatch(trait_name, row, event_name, payload, None, None),
        };
        run.isolated = true;
        self.drive_entry(lane, Self::continuation_of(run))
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
        if self.client_run.read().is_none() {
            return Err("kernel/step \"self\" runs only inside a client dispatch the program's .lolo kernel runs".to_string());
        }
        let _lane = self.lane.enter(None).map_err(|e| e.to_string())?;
        self.ensure_trait_loaded(trait_name).map_err(|e| e.to_string())?;
        let mut run = match tick {
            Some(tick) => self.run_of(vec![self.step_tick_plan(trait_name, row, tick)]),
            None => self.run_of_dispatch(trait_name, row, event_name, payload, None, None),
        };
        run.isolated = true;
        let outcomes = self.run_straight_through(run).map_err(|e| e.to_string())?;
        if let Some(ran) = self.client_run.write().as_mut() {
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
        tracing::debug!(target: "almadar:runtime:request-row", traits = ?traits, event = %event_name, entity_id = ?entity_id, delivered = delivery.is_some(), "request:dispatch-each");
        let unnamed = entity_id.is_none_or(|row| row == crate::process_result::RUNTIME_SINGLETON);
        if let ([trait_name], true, None) = (traits, unnamed, delivery) {
            if let Some(item) = self.program_request_delivery(trait_name, event_name, &payload) {
                let mut run = self.run_of(Vec::new());
                run.program_deliveries = VecDeque::from([item]);
                return run;
            }
        }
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
                program: self.program_acting(&seed.r#trait),
            });
        }
        self.run_of(plans)
    }

    /// EXEC-FIELD-1: the signed-out program session's own dispatch or mount of one of its `boot` traits (a host start,
    /// EXEC-ENDPOINT-3) is the program acting; a viewer session's, a signed-in program session's, or a program-session
    /// step a viewer asked for (a completion, EXEC-DIST-9) stays a viewer step (EXEC-FIELD-3).
    fn program_acting(&self, trait_name: &str) -> bool {
        !self.effect_executor.environment().is_client()
            && self.thread_session().is_none()
            && self.thread_asker().is_none()
            && self.session_identity().is_none()
            && self.program_wide(trait_name)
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
        let run = DispatchRun {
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
            locale: self.step.dispatch_locale.read().clone(),
            origin: self.next_dispatch_origin(),
            provisional: None,
            program_deliveries: VecDeque::new(),
            asker_deliveries: None,
            program: false,
            isolated: false,
            span,
        };
        if orbital_core_base::alloc_meter::installed() {
            DISPATCH_PEAKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert((self as *const Self as usize, run.dispatch_id()), (orbital_core_base::alloc_meter::PeakWindow::open(), std::thread::current().id()));
        }
        run
    }

    /// A cost scope for a dispatch an enabled observer wants measured (EXEC-COST-1, EXEC-DIST-14).
    pub(super) fn observed_cost_scope(&self) -> Option<crate::kernel::CostScope> {
        let observer = self.dispatch_observer.read().clone()?;
        ((observer.enabled)() && (observer.cost)()).then(crate::kernel::CostScope::enter)
    }

    /// A seed beginning, as the `program/step` request that replays it, when an enabled observer asks for steps.
    pub(super) fn record_trace_step(&self, dispatch_id: u64, trait_name: String, entity_id: Option<String>, begun: &SeedRun) {
        let Some(observer) = self.dispatch_observer.read().clone() else {
            return;
        };
        if !((observer.enabled)() && (observer.steps)()) {
            return;
        }
        // An unregistered trait's seed steps nothing (EXEC-SEED-4), so it has no step to replay.
        let Some(orbital) = self.orbital_of_trait(&trait_name) else {
            return;
        };
        let from = self.current_state_name(&trait_name, Some(&begun.eid));
        let request = crate::program_machine::PlayRequest {
            orbital,
            trait_name,
            from,
            event: begun.event_name.clone(),
            payload: (*begun.payload).clone(),
            seeds: crate::program_machine::StepSeeds { now: Some(begun.now), ..Default::default() },
        };
        let entity_id = entity_id.filter(|id| id != crate::process_result::RUNTIME_SINGLETON);
        self.trace_steps.lock().entry(dispatch_id).or_default().push(crate::dispatch_trace::TraceStep { entity_id, request });
    }

    pub(super) fn observe_dispatch(&self, run: &DispatchRun, error: Option<String>) {
        let recorded_steps = self.trace_steps.lock().remove(&run.origin.seq);
        self.end_dispatch_mem(run.dispatch_id());
        let opened = orbital_core_base::alloc_meter::installed()
            .then(|| DISPATCH_PEAKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&(self as *const Self as usize, run.dispatch_id())))
            .flatten();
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
                let state_key = self.state_key(Some(&result.state_entity_id));
                let observed_state = self
                    .state_manager
                    .read()
                    .get_state(name, state_key.as_deref())
                    .map(|state| state.current_state.clone());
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
            steps: (observer.steps)().then(|| recorded_steps.unwrap_or_default()),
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
