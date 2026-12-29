//! One unit of a run: a seed's holds and ticks, a step, the cascade and the repaint.

use super::*;
use crate::kernel::cascade::SteppedEvent;
use crate::kernel::dispatch_scope::Holder;
use crate::kernel::keyed_rows::RowDrop;
use crate::kernel::resumable::Reads;
use crate::kernel::PostedSeed;
use crate::kernel::hop::{DeclaredByRef, DeclaredKind, HopFacts, HopKind, HopOutcome, HopProcess, HopReason};

/// Which calls to another owner park the run instead of waiting for the reply.
#[derive(Clone, Copy)]
pub(super) struct RunMode {
    /// A call to another owner a unit makes ends the unit, parked, instead of waiting for the reply (P5-4).
    pub(super) parks: bool,
}

/// What the units of one seed share and add to.
struct RunState<'a> {
    memory: &'a mut DispatchMemory,
    outcomes: &'a mut DispatchOutcomes,
}

/// The event `delivery` was made for: the one its `emit` sent and a `listens` line names, not the one it triggers.
fn emitted_event(delivery: &Value) -> Option<&str> {
    delivery.get("event").and_then(Value::as_str)
}

/// The declaration that put `item` on the worklist: the trait's own emit, else the listener's `listens`.
fn hop_edge(item: &CascadeItem) -> DeclaredByRef<'_> {
    let Some(event) = emitted_event(&item.delivery) else {
        return DeclaredByRef::default();
    };
    let kind = if item.own { DeclaredKind::Emit } else { DeclaredKind::Listens };
    DeclaredByRef { kind, trait_name: Some(&item.trait_name), event: Some(event), ..Default::default() }
}

/// A delivery leaving for another owner: the row its key named, and who hears a refusal.
struct Outbound {
    item: CascadeItem,
    at: Option<Box<(String, String)>>,
    emitter: Option<String>,
}

impl RuntimeKernel {

    /// Replace the front tick plan that runs over every row by one plan per row of its trait's entity.
    pub(super) fn expand_tick_rows(&self, by: &crate::kernel::Turn<'_>, plans: &mut VecDeque<SeedPlan>, io: &crate::resumable::IoPort) -> Result<(), Fault> {
        let Some(front) = plans.front() else {
            return Ok(());
        };
        let entity_type = self.tick_entity_type(&front.trait_name);
        let listed = io.list(&entity_type);
        if io.suspended() {
            return Err(Fault::Suspended);
        }
        let rows = listed.map_err(KernelError::Internal)?;
        let Some(plan) = plans.pop_front() else {
            return Ok(());
        };
        let held = plan
            .tick
            .as_ref()
            .map_or(crate::process_result::RUNTIME_SINGLETON, |tick| &*tick.state_entity)
            .to_string();
        let rows = self.tick_rows(&plan.trait_name, &held, &rows).map_err(KernelError::Internal)?;
        let tick_name = plan.tick.as_ref().map(|tick| tick.name.to_string()).unwrap_or_default();
        let due = plan.tick.as_ref().is_some_and(|tick| tick.due);
        let kept: std::collections::HashSet<String> = by
            .send_tick_rows(&plan.trait_name, &tick_name, None, rows.iter().filter_map(|row| Some((row.state_entity.clone(), row.entity_id.clone()?))).collect(), due)
            .into_iter()
            .map(|(_, row)| row)
            .collect();
        let rows: Vec<_> = rows.into_iter().filter(|row| row.entity_id.as_ref().is_none_or(|id| kept.contains(id))).collect();
        for row in rows.into_iter().rev() {
            plans.push_front(SeedPlan {
                trait_name: plan.trait_name.clone(),
                event_name: plan.event_name.clone(),
                payload: plan.payload.clone(),
                delivery: plan.delivery.clone(),
                log: plan.log.clone(),
                lifecycle_targets: plan.lifecycle_targets.clone(),
                tick: plan.tick.clone().map(|tick| TickSeed {
                    all_rows: false,
                    state_entity: row.state_entity.into(),
                    ..tick
                }),
                entity_id: row.entity_id,
                program: plan.program,
            });
        }
        Ok(())
    }

    /// The `ROW_INIT` delivery a keyed row gets once it is created, ahead of the delivery that created it.
    fn row_init(trait_name: &str, row: String) -> CascadeItem {
        CascadeItem {
            trait_name: trait_name.to_string(),
            event: keyed_rows::ROW_INIT_EVENT.to_string(),
            payload: null_payload(),
            delivery: null_payload(),
            source_payload: null_payload(),
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: None,
            row: Some(row),
            on_one_state: false,
            asker: None,
            asker_row: None,
            own: false,
            seeded: None,
            mapping_failed: None,
        }
    }

    /// The trait whose emit made `item`, named by its delivery record's source: who hears its refusal.
    fn delivery_emitter(item: &CascadeItem) -> Option<String> {
        item.delivery.get_path("source.trait").as_deref().and_then(Value::as_str).map(str::to_string)
    }

    /// The drops `reply` owes, taken from it: every row its step left to judge that neither the step nor its caller has a
    /// delivery queued for. The caller waits for this reply, so its worklist is what it was when it called.
    fn drops_of_called(called: &CalledStage, reply: &mut UnitReply, queued_next: Option<&CascadeItem>) -> VecDeque<RowDrop> {
        let row_of = |item: &CascadeItem| item.row.clone().unwrap_or_else(|| called.sender_row.clone());
        let mut queued: Vec<(String, String)> = queued_next.map(|item| (item.trait_name.clone(), row_of(item))).into_iter().collect();
        let owed = match reply {
            UnitReply::Initialised { init, then } => {
                return match then {
                    InitThen::Queued(item) => match &mut **init {
                        Ok(init) => Self::drops_of_called(called, init, Some(item)),
                        Err(_) => VecDeque::new(),
                    },
                    InitThen::Stepped(delivery) => match &mut **delivery {
                        Ok(delivery) => Self::drops_of_called(called, delivery, None),
                        Err(_) => VecDeque::new(),
                    },
                };
            }
            UnitReply::Refused(_) | UnitReply::Cut { .. } => return VecDeque::new(),
            UnitReply::Blocked { quiet, settled, refused } => {
                queued.extend(refused.iter().map(|item| (item.trait_name.clone(), row_of(item))));
                let quiet = quiet.take();
                Self::row_drops_of(quiet.as_ref().map(|(t, r)| (t.as_str(), r.as_str())), std::mem::take(settled), &called.sender_row)
            }
            UnitReply::Stepped(stepped) => {
                stepped.judged = true;
                if !stepped.keyed && stepped.settled.is_empty() {
                    return VecDeque::new();
                }
                let on_its_row = stepped.keyed || stepped.queued_row;
                queued.extend(stepped.own.iter().map(|item| (item.trait_name.clone(), if on_its_row { stepped.row.clone() } else { row_of(item) })));
                queued.extend(stepped.fanned.iter().chain(&stepped.released).map(|item| (item.trait_name.clone(), row_of(item))));
                let quiet = stepped.keyed.then_some((stepped.trait_name.as_str(), stepped.row.as_str()));
                Self::row_drops_of(quiet, std::mem::take(&mut stepped.settled), &called.sender_row)
            }
        };
        let waits = |drop: &RowDrop| queued.iter().chain(&called.queued).any(|(trait_name, row)| *trait_name == drop.trait_name && *row == drop.row);
        owed.into_iter().filter(|drop| !waits(drop)).collect()
    }

    /// What a call's reply gives the unit that popped the delivery: the sender's memory comes back with it.
    fn called_reply(replied: Result<CalledReply, Fault>, memory: &mut DispatchMemory, io: &IoPort) -> (Result<UnitReply, UnitFailed>, Vec<String>) {
        match replied {
            Ok(CalledReply { reply, memory: lent, removed, reads }) => {
                *memory = lent;
                if let Some(reads) = reads {
                    io.take_back_reads(reads);
                }
                (reply, removed)
            }
            Err(fault) => (Err(UnitFailed { fault, requeue: None }), Vec::new()),
        }
    }

    /// Step the one unit `unit` another owner called this kernel for (a row kernel's row, or the program's own state),
    /// on this kernel, its asks answered by `runner` in the caller's host scope, and answer `call` with what
    /// it did.
    pub(crate) fn run_called_unit(self: &Arc<Self>, message: &crate::kernel::Turn<'_>, turn: &crate::kernel::Turn<'_>, unit: CalledUnit, call: super::owners::OwnerCall, runner: &Arc<dyn super::owners::OwnerRunner>) {
        let CalledUnit { unit, creates, chain_steps, chain_memory, queued, sender_row, context, token, reads } = unit;
        let lent = reads.is_some();
        let identity = context.identity().cloned().unwrap_or_else(|| turn.starting_identity(context.asker().or(context.session_held())));
        let (now, program, seam, host) = (context.now().unwrap_or_else(|| turn.stamp_now()), context.program_step(), context.seam(), context.host().cloned());
        let replied: Arc<orbital_core_base::sync::Mutex<CalledOut>> = Arc::default();
        let UnitStep { item, row, keyed, queued_row, view, at_cap, delivered, room } = unit;
        // The unit is its caller's work: its run is built inside the caller's operation.
        let entered = context.op().map(|op| turn.enter_op(op));
        let mut run = turn.run_of(Vec::new());
        drop(entered);
        run.root_in(context.as_run(true, identity));
        run.locale = context.locale().cloned();
        message.hop_unit(&run, &item);
        let span = tracing::trace_span!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "called", trait_name = %item.trait_name, event = %item.event, row = %row);
        run.seed = Some(SeedRun {
            eid: row.clone(),
            event_name: item.event.clone(),
            payload: Arc::clone(&item.payload),
            now,
            seed_scopes: Vec::new(),
            seed_delivery: Arc::clone(&item.delivery),
            memory: DispatchMemory::default(),
            stage: Stage::Called(Box::new(CalledStage {
                item: Some(item),
                row,
                keyed,
                queued_row,
                view,
                at_cap,
                delivered,
                room,
                creates,
                chain_steps,
                chain_memory,
                queued,
                sender_row,
                then: None,
                init: None,
                kept: None,
                drops: VecDeque::new(),
                replied: Arc::clone(&replied),
                seam,
                lent,
            })),
            tick: None,
            program,
            authority: program,
            for_asker: None,
            heard: false,
            span,
        });
        let called = super::owners::CalledAnswer { call, replied };
        // The unit is driven on this kernel's turns and its caller answered when its run ends: one that waits on a store
        // call parks there, holding its instance (P-058 L2).
        match turn.admit_entry().map_err(DispatchError::from).and_then(|()| turn.drive_entry(DispatchContinuation { reads: reads.unwrap_or_default(), ..Self::continuation_of(run) })) {
            Err(error) => called.finish(Err(error)),
            Ok(progress) => {
                self.drive_called(message, runner, progress, host.as_ref(), called, token)
            }
        }
    }

    /// The instance the step a run suspended in stands on, `(trait, row)`, whatever message the run is: held by its park on
    /// a store call, so no call moves what the step's replay reads (EXEC-CONC-13).
    pub(super) fn suspended_instance(run: &DispatchRun) -> Option<(String, String)> {
        let seed = run.seed.as_ref()?;
        let next = |cascade: &Cascade| {
            let item = cascade.queue.front().filter(|item| cascade.called.is_none() && cascade.drops.is_empty() && item.listen_key.is_none())?;
            Some((item.trait_name.clone(), item.state_id(item.row.as_deref().unwrap_or(&seed.eid)).to_string()))
        };
        match &seed.stage {
            Stage::Called(_) => Self::called_instance(run),
            Stage::Scopes { idx, drops, .. } => seed.seed_scopes.get(*idx).filter(|_| drops.is_empty()).map(|scope| (scope.clone(), seed.eid.clone())),
            Stage::Released(cascade) | Stage::Main(cascade) => next(cascade),
            Stage::Made(made) => next(&made.cascade),
            Stage::MakeRows | Stage::Calling(_) => None,
        }
    }

    /// The instance a called unit's run steps, `(trait, row)`, while its run is that unit's.
    pub(super) fn called_instance(run: &DispatchRun) -> Option<(String, String)> {
        match run.seed.as_ref().map(|seed| &seed.stage) {
            Some(Stage::Called(called)) => match called.item.as_ref().or(called.then.as_ref()) {
                Some(item) => Some((item.trait_name.clone(), item.state_id(&called.row).to_string())),
                None => called.drops.front().map(|drop| (drop.trait_name.clone(), drop.row.clone())),
            },
            _ => None,
        }
    }

    /// Whether the delivery a called unit created its row for steps right after the row's `ROW_INIT`, in the same call:
    /// only when nothing its caller does between the two pops can reach it. `init` put nothing at the front of the
    /// worklist and staged no reorder (the delivery is the next popped), settled no row's ask, the row is no answered
    /// store ask's frame (its quiet check finds the delivery queued and keeps it), and the dispatch stays under its caps.
    fn steps_on_after_init(&self, called: &CalledStage, init: &SteppedUnit) -> bool {
        called.room && init.own.is_empty() && init.directives.is_empty() && init.settled.is_empty() && !self.is_retired_store_ask(&called.row)
    }

    /// Whether a `listens` of `trait_name` that triggers `event` names the posted `delivery`.
    fn a_listen_names(&self, trait_name: &str, event: &str, delivery: &Value) -> bool {
        DeliveryRecord::from_value(delivery).is_some_and(|record| {
            self.program().listeners.any_matching(&record.event, &record.source, |l| l.trait_name == trait_name && l.triggers == event)
        })
    }

    /// Whether the unexecuted `item` is a message from another trait to an instance with no transition for its event in
    /// its state: it waits for the instance's next state change (EXEC-QUEUE-12). A guard that blocked an arm, a
    /// completion, a lifecycle event and a trait's own emit to itself are not.
    fn is_postponed_delivery(&self, item: &CascadeItem, result: &ProcessEventResult) -> bool {
        result.guards.is_empty() && Self::postponable(item)
    }

    /// Whether `item` waits for a state change when its state has no arm for it.
    fn postponable(item: &CascadeItem) -> bool {
        !item.completion
            && item.repaint.is_none()
            && item.event != keyed_rows::ROW_INIT_EVENT
            && !orbital_core_base::events::is_bus_excluded_event(&item.event)
            && Self::delivery_emitter(item).is_some_and(|emitter| emitter != item.trait_name)
    }

    /// The instance ended: its postponed deliveries go with it.
    pub(crate) fn forget_postponed(&self, session: Option<&str>, trait_name: &str, row: &str) {
        if let Some(holder) = self.postponed_record_of(trait_name, row, session) {
            self.records.forget_postponed(holder.at(row), &(trait_name.to_string(), row.to_string()));
        }
    }

    /// Which process record holds the postponed deliveries of `trait_name`'s instance `row`: a scheduled row's own.
    fn postponed_record_of(&self, trait_name: &str, row: &str, session: Option<&str>) -> Option<Holder> {
        if self.a_scheduled_row(trait_name, row) {
            return Some(Holder::Row(self.row_owner(trait_name)));
        }
        table_key(self.record_session(trait_name, row, session)).map(Holder::Session)
    }

    /// `messagesPostponed` and `messagesPostponedDropped`: the deliveries ever postponed and the oldest dropped at the bound.
    pub(crate) fn postponed_tables(&self) -> Vec<(&'static str, usize)> {
        let count = |n: &std::sync::atomic::AtomicU64| usize::try_from(n.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX);
        vec![("messagesPostponed", count(&self.postponed.postponed)), ("messagesPostponedDropped", count(&self.postponed.dropped))]
    }

}

impl crate::kernel::Turn<'_> {
    /// One unit of the run: begin the next seed, or advance the seed in flight by one delivery.
    /// `io`: the port as the step this unit runs in sees it; the context the unit steps in carries its ledger.
    pub(super) fn unit(&self, run: &mut DispatchRun, mode: RunMode, io: &crate::resumable::IoPort) -> Result<Flow, Fault> {
        let DispatchRun {
            plans,
            preamble,
            seed,
            outcomes,
            locale,
            origin,
            program_deliveries,
            asker_deliveries,
            program,
            continues_program_step,
            delivered_in,
            isolated,
            tick_hopped,
            contained,
            context,
            ..
        } = run;
        let Some(in_flight) = seed.as_mut() else {
            if plans
                .front()
                .is_some_and(|plan| plan.tick.as_ref().is_some_and(|tick| tick.all_rows))
            {
                self.kernel().expand_tick_rows(self, plans, io)?;
                return Ok(Flow::More);
            }
            return match plans.pop_front() {
                Some(plan) => {
                    // EXEC-DIST-9: a committed step of a boot-only trait taken from a viewer's session steps its one
                    // program-wide instance, as a native delivery to it does.
                    let placed = *isolated && !*program && context.session().is_some() && self.kernel().program_side(&plan.trait_name, plan.entity_id.as_deref().unwrap_or(crate::process_result::RUNTIME_SINGLETON));
                    let traced = plan.tick.is_none() && self.kernel().settings.trace_switch.wanted();
                    let step_seed = traced.then(|| (plan.trait_name.clone(), plan.entity_id.clone()));
                    // A tick firing's hop is written by the process that steps it, once, at its first row.
                    if let Some(tick) = plan.tick.as_ref().filter(|_| !*tick_hopped) {
                        *tick_hopped = true;
                        self.tick_hop(&plan.trait_name, &tick.name);
                    }
                    let mut begun = self.begin_seed(plan)?;
                    if let Some((trait_name, entity_id)) = step_seed {
                        self.record_trace_step(origin.seq, trait_name, entity_id, &begun);
                    }
                    if *isolated {
                        begun.seed_scopes.truncate(1);
                    }
                    let asked_by_program = std::mem::take(continues_program_step);
                    begun.program |= placed || std::mem::take(delivered_in) || asked_by_program;
                    begun.authority |= asked_by_program;
                    if let Some(deliveries) = preamble.take().map(|preamble| preamble.deliveries) {
                        begun.stage = match begun.stage {
                            Stage::Released(mut released) => {
                                for item in deliveries.into_iter().rev() {
                                    released.queue.push_front(item);
                                }
                                Stage::Released(released)
                            }
                            _ => Stage::Released(Cascade::new(deliveries)),
                        };
                    }
                    *seed = Some(begun);
                    Ok(Flow::More)
                }
                None => match preamble.take() {
                    Some(preamble) => {
                        let Preamble { row, deliveries } = *preamble;
                        *seed = Some(self.begin_announce(row, deliveries));
                        Ok(Flow::More)
                    }
                    None if !program_deliveries.is_empty() => {
                        let mut begun = self.begin_program_deliveries(std::mem::take(program_deliveries));
                        begun.authority = std::mem::take(continues_program_step);
                        *seed = Some(begun);
                        Ok(Flow::More)
                    }
                    None if asker_deliveries.as_ref().is_some_and(|held| !held.groups.is_empty()) => {
                        let Some((asker, items)) = asker_deliveries.as_mut().and_then(|held| held.groups.pop_front()) else {
                            return Ok(Flow::Done);
                        };
                        // EXEC-DIST-9: a reply for a viewer whose session ended is dropped, never stepped from rebuilt defaults.
                        if self.kernel().session_ended(&asker) {
                            debug!(asker = %asker, items = items.len(), owner = ?self.owner_index(), "asker-group:session-ended");
                            return Ok(Flow::More);
                        }
                        debug!(asker = %asker, items = items.len(), owner = ?self.owner_index(), "asker-group:begun");
                        let mut begun = self.begin_announce(None, items);
                        begun.for_asker = Some(asker);
                        *seed = Some(begun);
                        Ok(Flow::More)
                    }
                    None => {
                        let left = self.scratch().asker_inbox.read().len();
                        if left > 0 {
                            debug!(left, owner = ?self.owner_index(), "asker-inbox:left-at-done");
                        }
                        Ok(Flow::Done)
                    }
                },
            };
        };
        let _stamp = self.hold_stamp(in_flight.now);
        let _locale = self.hold_locale(locale.as_deref());
        let committed_from = origin.emits;
        let _crash = self.answer_unwound(origin.seq);
        self.hold_origin(origin);
        let _deliver = in_flight.span.clone().entered();
        let program_scope = in_flight.program || *program;
        let for_asker = in_flight.for_asker.clone();
        let session = match &for_asker {
            Some(viewer) => Some(Arc::clone(viewer)),
            None if program_scope => None,
            None => context.session_held().cloned(),
        };
        let viewerless_tick = crate::kernel::Turn::viewerless_tick(in_flight.tick.is_some(), session.as_ref());
        let asker = if in_flight.program { context.viewer() } else { context.asker().cloned() };
        let unit_asker = if program_scope || viewerless_tick { asker } else { context.asker().cloned() };
        let scope = UnitScope { context: Arc::new(self.unit_context(session, unit_asker, context.identity().cloned(), in_flight.authority || *program || viewerless_tick || context.program_step(), *program || viewerless_tick).in_step(io.step_handle().cloned()).serving(context.host().cloned()).asking_from_row(context.asker().and(context.asker_row().cloned())).of_chain(context.lineage().cloned())) };
        let _unit = self.enter_unit(Arc::clone(&scope.context));
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.schedule_point("unit-begin");
        let contained = contained.as_deref();
        let stepped = self.step_seed(in_flight, outcomes, *isolated, contained, mode, &scope);
        // A dry step keeps nothing it staged.
        let kept = stepped.is_ok() && contained.is_none_or(|step| step.held.is_none());
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.schedule_point("unit-end");
        program_deliveries.extend(std::mem::take(&mut *self.scratch().program_inbox.write()));
        let drained = std::mem::take(&mut *self.scratch().asker_inbox.write());
        if !drained.is_empty() {
            debug!(drained = drained.len(), owner = ?self.owner_index(), stepped_ok = stepped.is_ok(), "asker-inbox:drained");
        }
        for (asker, item) in drained {
            asker_deliveries.get_or_insert_with(|| Box::new(AskerDeliveries { groups: VecDeque::new() })).push(asker, item);
        }
        self.settle_identity(kept);
        self.settle_theme(kept);
        self.settle_locale(kept);
        self.settle_mem(kept);
        self.settle_gpu(kept);
        self.settle_kernel_step();
        self.release_origin(origin, committed_from, stepped.is_ok());
        match stepped? {
            Flow::More => Ok(Flow::More),
            Flow::Done => {
                *seed = None;
                Ok(Flow::More)
            }
        }
    }

    /// The dispatch's one `now`: the outer stamp when one is held, else the clock.
    pub(in crate::kernel) fn hold_stamp(&self, now: f64) -> DispatchStamp {
        let scratch = self.scratch();
        let mut slot = scratch.dispatch_now.write();
        match *slot {
            Some(held) => DispatchStamp { scratch: None, now: held },
            None => {
                *slot = Some(now);
                drop(slot);
                DispatchStamp { scratch: Some(scratch), now }
            }
        }
    }

    /// The run's viewer locale, held for one unit unless the caller already holds one.
    pub(super) fn hold_locale(&self, locale: Option<&str>) -> Option<LocaleGuard> {
        let scratch = self.scratch();
        let mut slot = scratch.dispatch_locale.write();
        match (locale, slot.is_none()) {
            (Some(locale), true) => {
                *slot = Some(locale.to_string());
                drop(slot);
                Some(LocaleGuard { scratch })
            }
            _ => None,
        }
    }

    /// The deliveries a viewer's dispatch made to the server's traits, stepped as one seed in the program session.
    fn begin_program_deliveries(&self, deliveries: VecDeque<CascadeItem>) -> SeedRun {
        let mut run = self.begin_announce(None, deliveries);
        run.program = true;
        run
    }

    /// A run of `$MOUNT` deliveries alone, with no seed of its own to step after them.
    fn begin_announce(&self, row: Option<String>, deliveries: VecDeque<CascadeItem>) -> SeedRun {
        let now = self.scratch().dispatch_now.read().unwrap_or_else(|| self.kernel().clock_now());
        let event_name = crate::effects::response::LifecycleEvent::Mount.as_str().to_string();
        let span = tracing::trace_span!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "deliver", event = %event_name);
        SeedRun {
            eid: row.unwrap_or_else(|| crate::process_result::RUNTIME_SINGLETON.to_string()),
            seed_delivery: Arc::new(delivery_record_value(&event_name, &Value::Null, &BusEventSource::default())),
            event_name,
            payload: Arc::new(Value::Null),
            now,
            seed_scopes: Vec::new(),
            memory: DispatchMemory::default(),
            stage: Stage::Released(Cascade::new(deliveries)),
            tick: None,
            program: false,
            authority: false,
            for_asker: None,
            heard: false,
            span,
        }
    }

    pub(super) fn begin_seed(&self, plan: SeedPlan) -> Result<SeedRun, KernelError> {
        let now = self.scratch().dispatch_now.read().unwrap_or_else(|| self.kernel().clock_now());
        let SeedPlan {
            trait_name,
            entity_id,
            event_name,
            payload,
            delivery,
            log,
            lifecycle_targets,
            tick,
            program,
        } = plan;
        let eid = entity_id.unwrap_or_else(|| crate::process_result::RUNTIME_SINGLETON.to_string());
        // A server leg carries the client's mount (`_awaitingInit`, never a
        // payload binding): deliveries held for a trait the client has since
        // initialized go out first, ahead of this request's seed.
        let (payload, awaiting) = take_awaiting_sidecar(payload)?;
        let released = match awaiting {
            Some(awaiting) => {
                let targets: Vec<&str> = lifecycle_targets.iter().map(String::as_str).collect();
                self.sync_mount(awaiting, &targets)
            }
            None => Vec::new(),
        };

        // Seed bubble (§158): the JS runtime fans a UI-originated emit to
        // every scope on the embed chain, innermost first (`TraitScopeProvider`
        // R-EMBEDDED-EMIT-BUBBLE) — a host with no transition for the event is
        // a tolerated no-op, same as `TraitNotFound` below, but it still serves
        // as a listener source. Only the SEED event bubbles this way; anything
        // this loop queues afterwards (cascaded listens/emits) keeps the
        // single-scope semantics `useEventBus.ts` reserves for machine-
        // originated emits. A trait with no ancestors runs this loop exactly
        // once, byte-identical to the pre-bubble single-scope dispatch.
        // EXEC-SEED-3: a lifecycle seed is a mount, not a UI event; it runs on the trait it names only (G-CROSS-716).
        let mut memory = DispatchMemory::default();
        if let Some(log) = &log {
            let keyed = self.kernel().is_keyed_row(&trait_name, &eid);
            memory.seed(&keyed_rows::memory_scope(&trait_name, &eid, keyed), log);
        }
        let mut seed_scopes = vec![trait_name];
        if tick.is_none() && crate::effects::response::LifecycleEvent::parse(&event_name).is_none() {
            let program = self.program();
            let ancestors = program.embed_index.ancestors(&seed_scopes[0]);
            seed_scopes.extend(ancestors.iter().cloned());
        }
        // A tick records no delivery and reads no view of one.
        let seed_delivery = match (&tick, &delivery) {
            (Some(_), _) => crate::process_result::null_payload(),
            (None, Some(d)) => Arc::new(d.value()),
            (None, None) => Arc::new(delivery_record_value(&event_name, &payload, &BusEventSource::default())),
        };
        let stage = if released.is_empty() {
            Stage::MakeRows
        } else {
            Stage::Released(Cascade::new(released.into()))
        };
        let span = tracing::trace_span!(
            target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
            "deliver",
            event = %event_name,
            entity = %eid,
        );
        Ok(SeedRun {
            eid,
            event_name,
            payload: if payload.is_null() { crate::process_result::null_payload() } else { Arc::new(payload) },
            now,
            seed_scopes,
            seed_delivery,
            memory,
            stage,
            tick,
            program,
            authority: program,
            for_asker: None,
            heard: false,
            span,
        })
    }

    /// Whether a posted message a browser-run emitter sent steps `trait_name`: the `when` of the listen that heard it, which
    /// the browser leaves to the owner of the listener's state (EXEC-QUEUE-3, EXEC-DIST-17). A listener the browser runs was
    /// judged there; a request no listen names is no delivery.
    /// `None` when the posted `when` refuses. Else what the server's mapping, by the first listen that admits, makes of
    /// what was sent: the one result its payload check and its step both use.
    fn judge_posted(&self, trait_name: &str, row: &str, event: &str, delivery: &Value, view: &crate::kernel::DispatchView) -> Result<Option<Posted>, Fault> {
        let Some(record) = DeliveryRecord::from_value(delivery) else { return Ok(Some(Posted::Unheard)) };
        let heard = self.posted_listens(trait_name, event, &record);
        if heard.is_empty() {
            return Ok(Some(Posted::Unheard));
        }
        let sent = record.payload.clone().unwrap_or(Value::Null);
        let mut admitted = None;
        for listen in &heard {
            let Some(guard) = listen.guard.as_deref() else {
                admitted = Some(listen);
                break;
            };
            let viewer = self.arm_user_value(None, None)?;
            let Some(from) = self.current_state_of(trait_name, Some(row)) else { return Ok(None) };
            let _steps = self.enter_unit_steps(trait_name, event, row);
            let at = crate::kernel::ListenGuard { guard, trait_name, row, source_payload: &sent, from: &from, now: self.stamp_now(), user: &viewer, view };
            let passes = self.listen_guard_passes(at);
            // A guard whose row or viewer still waits for its store has judged nothing.
            if self.step_io().suspended() {
                return Err(Fault::Suspended);
            }
            if passes? {
                admitted = Some(listen);
                break;
            }
        }
        let Some(listen) = admitted else { return Ok(None) };
        if !heard.iter().any(|l| l.payload_mapping.is_some()) {
            return Ok(Some(Posted::AsSent));
        }
        let ctx = self.listen_mapping_context(&sent, None);
        let mut mapped = match self.mapped_for_listener(&ctx, trait_name, listen.payload_mapping.as_deref(), &sent) {
            Ok(mapped) => mapped,
            Err(failed) => return Ok(Some(Posted::Unmapped(Arc::new(failed)))),
        };
        self.kernel().require_payload([(trait_name, event)], &mut mapped).map_err(Fault::Kernel)?;
        Ok(Some(Posted::Mapped(Arc::new(mapped))))
    }

    /// Whether `trait_name` in `state` has a transition on `event`.
    fn has_arm(&self, trait_name: &str, state: &str, event: &str) -> bool {
        self.program().trait_definitions.get(trait_name).is_some_and(|definition| {
            orbital_core_eval::state_machine::core::StateMachineCore::find_transitions_from_state(&definition.state_machine, state)
                .iter()
                .any(|arm| arm.event == event)
        })
    }

    /// Whether a delivery whose `with` failed, reaching a row not made yet, is refused without making it. One the row's
    /// first state would postpone waits instead (EXEC-QUEUE-14).
    fn refuses_unmade(&self, trait_name: &str, event: &str, postponable: bool) -> bool {
        !(postponable && self.kernel().get_initial_state(trait_name).is_some_and(|initial| !self.has_arm(trait_name, &initial, event)))
    }

    /// The refusal of a delivery whose listen's `with` failed (EXEC-QUEUE-3): queued for its emitter's listeners. With
    /// none, or for a `DELIVERY_REJECTED` delivery itself, the dispatch fails naming the field.
    fn refuse_mapping(&self, item: &CascadeItem, failed: &crate::kernel::envelope::MappingFailed, out: &mut Vec<CascadeItem>) -> Result<(), KernelError> {
        if let crate::kernel::envelope::MappingFailed::Payload(refusal) = failed {
            return Err(KernelError::PayloadInvalid(refusal.clone()));
        }
        let reason = failed.reason();
        tracing::warn!(trait_name = %item.trait_name, event = %item.event, %reason, "delivery:mapping-failed");
        let rejected_itself = emitted_event(&item.delivery) == Some(orbital_core_base::envelope::DELIVERY_REJECTED);
        let emitter = RuntimeKernel::delivery_emitter(item).filter(|_| !rejected_itself);
        let kind = orbital_core_base::envelope::DeliverRefusalKind::MappingFailed;
        self.refuse_delivery_of(kind, &item.trait_name, &item.event, emitter.as_deref(), &reason, out).map(|_| ())
    }

    /// Whether a seed of `event` to `trait_name` at `row` makes that keyed row when it is absent (EXEC-STEP-1a).
    fn seed_names_row(&self, trait_name: &str, row: &str, event: &str) -> bool {
        event != keyed_rows::ROW_INIT_EVENT
            && crate::effects::response::LifecycleEvent::parse(event).is_none()
            && self.kernel().is_keyed_row(trait_name, row)
    }

    /// A sent or called seed at its owner: `None` when its posted `when` refuses it, else whether its row is to be made.
    /// A sent or called seed at its owner: `None` when its posted `when` refuses it, else whether its row is to be made
    /// and what the owner made of its payload.
    fn seed_at_owner(&self, item: &CascadeItem, first: bool, row: &str, view: &crate::kernel::DispatchView) -> Result<Option<(bool, Posted)>, Fault> {
        let mut posted = Posted::AsSent;
        if first {
            let Some(judged) = self.judge_posted(&item.trait_name, row, &item.event, &item.delivery, view)? else {
                return Ok(None);
            };
            posted = judged;
        }
        // A held instance has its row: its store is not asked, which may be waiting on this very process.
        let absent = self.seed_names_row(&item.trait_name, row, &item.event)
            && self.keyed_instance_missing(&item.trait_name, row)
            && self.keyed_row_absent(&item.trait_name, row)?;
        let unmade = matches!(posted, Posted::Unmapped(_)) && self.refuses_unmade(&item.trait_name, &item.event, RuntimeKernel::postponable(item));
        Ok(Some((absent && !unmade, posted)))
    }

    pub(super) fn step_seed(
        &self,
        seed: &mut SeedRun,
        outcomes: &mut DispatchOutcomes,
        isolated: bool,
        contained: Option<&super::Contained>,
        mode: RunMode,
        scope: &UnitScope,
    ) -> Result<Flow, Fault> {
        let isolated = &isolated;
        let SeedRun {
            eid,
            event_name,
            payload,
            seed_scopes,
            seed_delivery,
            memory,
            stage,
            tick,
            heard,
            ..
        } = seed;
        let unit_scope = scope;
        loop {
            break match stage {
                Stage::Released(cascade) => {
                    if !self.cascade_unit(eid, cascade, RunState { memory: &mut *memory, outcomes: &mut *outcomes }, mode, scope)? {
                        *stage = Stage::MakeRows;
                    }
                    Ok(Flow::More)
                }
                // A seed addressed to a keyed row its scope holds no instance of yet makes the row first, as a delivery does:
                // its id is the key, and its ROW_INIT steps before the seed (EXEC-STEP-1a).
                Stage::MakeRows => {
                    let mut inits = VecDeque::new();
                    let mut asked = false;
                    if tick.is_none() && contained.is_none() {
                        for scope in seed_scopes.iter() {
                            // The store is asked first, so a replayed pass asks what the first pass asked. A held instance
                            // is not made again, as a delivery does not make it (EXEC-STEP-1a).
                            if !self.seed_names_row(scope, eid, event_name) {
                                continue;
                            }
                            // Another owner's row is made by the message that steps it.
                            if !*isolated {
                                let session = unit_scope.session().map(|session| &**session);
                                if !matches!(self.unit_owner_in(scope, Some(eid), mode.parks, session).map_err(Fault::from)?, super::owners::UnitOwner::Here) {
                                    continue;
                                }
                            }
                            asked = true;
                            if self.keyed_row_absent(scope, eid)? && self.keyed_instance_missing(scope, eid) {
                                // A posted delivery refused for its mapping makes no row (EXEC-QUEUE-3).
                                if *scope == seed_scopes[0] && !*heard {
                                    let view = memory.view(&keyed_rows::memory_scope(scope, eid, true), seed_delivery);
                                    match self.judge_posted(scope, eid, event_name, seed_delivery, &view)? {
                                        Some(Posted::Unmapped(_)) if self.refuses_unmade(scope, event_name, true) => break,
                                        _ => {}
                                    }
                                }
                                self.create_keyed_row(scope, eid)?;
                                inits.push_back(RuntimeKernel::row_init(scope, eid.to_string()));
                            }
                        }
                    }
                    if inits.is_empty() {
                        *stage = Stage::scopes(None);
                        // The reads above are this unit's journal, which a replay starting at the next stage never asks.
                        if asked {
                            return Ok(Flow::More);
                        }
                        continue;
                    }
                    *stage = Stage::Made(Box::new(super::MadeStage { cascade: Cascade::new(inits), owed: VecDeque::new() }));
                    Ok(Flow::More)
                }
                Stage::Made(made) => {
                    let super::MadeStage { cascade, owed } = &mut **made;
                    let more = self.cascade_unit(eid, cascade, RunState { memory: &mut *memory, outcomes: &mut *outcomes }, mode, scope);
                    owed.extend(cascade.drops.drain(..));
                    if !more? {
                        let owed = std::mem::take(owed);
                        *stage = Stage::scopes((!owed.is_empty()).then(|| Box::new(super::OwedDrops(owed))));
                    }
                    Ok(Flow::More)
                }
                Stage::Scopes { idx, own, fanned, drops, directives, owed } => {
                    if let Some(drop) = drops.front() {
                        self.drop_own_row(&[own.as_slice(), fanned.as_slice()], &VecDeque::new(), drop)?;
                        drops.pop_front();
                        return Ok(Flow::More);
                    }
                    let Some(scope) = seed_scopes.get(*idx) else {
                        let queue: VecDeque<CascadeItem> = std::mem::take(own)
                            .into_iter()
                            .chain(std::mem::take(fanned))
                            .collect();
                        let mut queue = queue;
                        self.kernel().reorder_queue(&mut queue, std::mem::take(directives));
                        let mut main = Cascade::new(queue);
                        if let Some(owed) = owed.take() {
                            main.drops.extend(owed.0);
                        }
                        *stage = Stage::Main(main);
                        return Ok(Flow::More);
                    };
                    // EXEC-DIST-9, EXEC-CONC-11: a seed of an instance another process owns is that process's message, never a
                    // step of its state in place.
                    if tick.is_none() && contained.is_none() && !*isolated {
                        let session = unit_scope.session();
                        let owner = self.unit_owner_in(scope, Some(eid), mode.parks, session.map(|session| &**session)).map_err(Fault::from)?;
                        if !matches!(owner, super::owners::UnitOwner::Here) {
                            let keyed = self.kernel().is_keyed_row(scope, eid);
                            let view = memory.view(&keyed_rows::memory_scope(scope, eid, keyed), seed_delivery);
                            let asker = unit_scope.asker().or(session).cloned();
                            // The message carries the session whose record holds the instance, as the owner reads it.
                            let held = session.filter(|held| self.kernel().record_session(scope, eid, Some(held)).is_some()).cloned();
                            let sender = UnitScope { context: unit_scope.context.stepping_as(held, asker.clone(), self.thread_detached()) };
                            let item = CascadeItem {
                                trait_name: scope.clone(),
                                event: event_name.clone(),
                                payload: Arc::clone(payload),
                                delivery: Arc::clone(seed_delivery),
                                source_payload: Arc::clone(payload),
                                listen_guard: None,
                                fans_out: true,
                                on_one_state: false,
                                repaint: None,
                                completion: false,
                                listen_key: None,
                                row: Some(eid.clone()),
                                asker_row: asker.is_some().then(|| Arc::from(eid.as_str())),
                                asker,
                                own: false,
                                seeded: Some(PostedSeed::sent(*idx == 0)),
                                mapping_failed: None,
                            };
                            match owner {
                                super::owners::UnitOwner::Send(pool, to) => {
                                    let mut refused = Cascade::new(VecDeque::new());
                                    self.send_unit(&pool, to, Outbound { item, at: None, emitter: None }, &mut refused, &RunState { memory: &mut *memory, outcomes: &mut *outcomes }, &sender);
                                    *idx += 1;
                                    return Ok(Flow::More);
                                }
                                super::owners::UnitOwner::Call(pool, to) => {
                                    let unit = UnitStep { item, row: eid.clone(), keyed, queued_row: false, view, at_cap: None, delivered: memory.delivered(), room: true };
                                    let queued = self.keyed_rows_queued(own.iter().chain(fanned.iter()), eid);
                                    let call = self.send_unit_call(&pool, to, unit, false, RunChain { memory: &mut *memory, steps: 0, queued, sender_row: eid }, &sender);
                                    let rest = Stage::Scopes {
                                        idx: *idx + 1,
                                        own: std::mem::take(own),
                                        fanned: std::mem::take(fanned),
                                        drops: VecDeque::new(),
                                        directives: std::mem::take(directives),
                                        owed: owed.take(),
                                    };
                                    *stage = Stage::Calling(Box::new(super::CallingSeed { call: Some(call), rest }));
                                    return Err(Fault::Suspended);
                                }
                                super::owners::UnitOwner::Here => {}
                            }
                        }
                    }
                    // The instance's row is asked for ahead of the step, so a turn parks here before the step begins.
                    self.ask_step_row(scope, eid);
                    if self.step_io().suspended() {
                        return Err(Fault::Suspended);
                    }
                    let remembered = keyed_rows::memory_scope(scope, eid, self.kernel().is_keyed_row(scope, eid));
                    let view = memory.view(&remembered, seed_delivery);
                    if *idx == 0 && !*heard && tick.is_none() && contained.is_none() {
                        match self.judge_posted(scope, eid, event_name, seed_delivery, &view)? {
                            None => {
                                debug!(trait_name = %scope, event = %event_name, "request:listen-guard-blocked");
                                *idx = seed_scopes.len();
                                return Ok(Flow::More);
                            }
                            Some(Posted::Unheard) => {}
                            // Judged once for the run, so in a unit of its own: a replay of the step never asks what the
                            // judgement read (EXEC-QUEUE-11).
                            Some(Posted::AsSent) => {
                                *heard = true;
                                return Ok(Flow::More);
                            }
                            Some(Posted::Mapped(mapped)) => {
                                *payload = mapped;
                                *heard = true;
                                return Ok(Flow::More);
                            }
                            // It runs as the delivery it is, so it waits or is refused as any other (EXEC-QUEUE-14).
                            Some(Posted::Unmapped(failed)) => {
                                let item = CascadeItem {
                                    trait_name: scope.clone(),
                                    event: event_name.clone(),
                                    payload: Arc::clone(payload),
                                    delivery: Arc::clone(seed_delivery),
                                    source_payload: Arc::clone(payload),
                                    listen_guard: None,
                                    // A delivery that will be refused fans nothing out.
                                    fans_out: false,
                                    on_one_state: false,
                                    repaint: None,
                                    completion: false,
                                    listen_key: None,
                                    row: Some(eid.clone()),
                                    asker: None,
                                    asker_row: None,
                                    own: false,
                                    // Its posted `when` is judged again when a postponed one is released (EXEC-QUEUE-3).
                                    seeded: Some(PostedSeed::sent(*idx == 0)),
                                    mapping_failed: Some(failed),
                                };
                                let mut main = Cascade::new(VecDeque::from([item]));
                                if let Some(owed) = owed.take() {
                                    main.drops.extend(owed.0);
                                }
                                *stage = Stage::Main(main);
                                return Ok(Flow::More);
                            }
                        }
                    }
                    *heard = true;
                    self.note_step(scope, memory.delivered(), own.iter().chain(fanned.iter()));
                    if contained.is_some_and(|step| step.guards_only) {
                        self.scratch().guards_only.store(true, core::sync::atomic::Ordering::Relaxed);
                    }
                    let ran = match tick {
                        Some(tick) => {
                            self.process_tick_in_dispatch(scope, eid, &tick.state_entity, &tick.name, tick.judged)
                        }
                        None => self.process_event_in_dispatch(
                            scope,
                            Some(eid),
                            event_name,
                            Arc::clone(payload),
                            match contained {
                                Some(step) => step.view.as_ref(),
                                None => Some(&view),
                            },
                            false,
                        ),
                    };
                    if contained.is_some_and(|step| step.guards_only) {
                        self.scratch().guards_only.store(false, core::sync::atomic::Ordering::Relaxed);
                    }
                    let mut result = match ran {
                        Ok(r) => Some(r),
                        Err(Fault::Kernel(KernelError::TraitNotFound(_))) => None,
                        Err(fault) => return Err(fault),
                    };
                    // A host-less step answers a rejected emit as data, in its answer's `rejected`; a caller that cascades
                    // the tick's emits itself checks them there, with the tick's own writes already on their way.
                    let caller_cascades = tick.as_ref().is_some_and(|tick| tick.caller_cascades);
                    if let Some(refusal) = self.kernel().emit_rejection(scope, result.as_ref()).filter(|_| contained.is_none() && !caller_cascades) {
                        self.kernel().refusals.note(crate::kernel::refusals::RefusalKind::EmitPayload);
                        return Err(Fault::Kernel(KernelError::PayloadInvalid(refusal)));
                    }
                    self.kernel().canonical_emits(scope, result.as_mut());
                    if result.is_some() && !*isolated {
                        fanned.extend(self.release_mount_after(scope, eid, event_name));
                    }
                    if result.as_ref().is_some_and(|r| r.executed && r.previous_state != r.new_state) && !*isolated {
                        fanned.extend(self.release_postponed(scope, eid));
                    }
                    let emitting_viewer = match result.as_ref() {
                        Some(r) if self.reads_emitting_viewer(scope, event_name, r) => Some(self.arm_user_value(None, None)?),
                        _ => None,
                    };
                    // EXEC-QUEUE-14: a posted `listens` delivery waits as any other delivery does. EXEC-DIST-17: a host
                    // holds none for a trait the browser runs.
                    let unhandled = result.as_ref().filter(|r| !r.executed && tick.is_none() && contained.is_none() && !*isolated);
                    let holds_here = |_: &&ProcessEventResult| {
                        (self.kernel().effect_executor.environment().is_client() || !self.kernel().browser_placed(scope))
                            && self.kernel().a_listen_names(scope, event_name, seed_delivery)
                    };
                    if let Some(r) = unhandled.filter(holds_here) {
                        let asker = unit_scope.asker().or_else(|| unit_scope.session()).cloned();
                        let waiting = CascadeItem {
                            trait_name: scope.clone(),
                            event: event_name.clone(),
                            payload: Arc::clone(payload),
                            delivery: Arc::clone(seed_delivery),
                            source_payload: Arc::clone(payload),
                            listen_guard: None,
                            on_one_state: false,
                            // Its listeners are fanned below, on arrival.
                            fans_out: false,
                            repaint: None,
                            completion: false,
                            listen_key: None,
                            row: Some(eid.clone()),
                            asker_row: asker.is_some().then(|| Arc::from(eid.as_str())),
                            asker,
                            own: false,
                            // The posted `when` is judged again when it is processed (EXEC-QUEUE-3).
                            seeded: Some(PostedSeed::sent(*idx == 0)),
                            mapping_failed: None,
                        };
                        if self.kernel().is_postponed_delivery(&waiting, r) {
                            debug!(trait_name = %scope, row = %eid, event = %event_name, state = %r.previous_state, owner = ?self.owner_index(), "delivery:postponed");
                            let mut held = memory.clone();
                            held.count_delivery();
                            held.record_delivery(&remembered, seed_delivery, view.clone());
                            self.postpone_message(waiting, 0, held);
                        }
                    }
                    let followups = match caller_cascades {
                        true => super::StepFollowups::default(),
                        false => self.step_followups(SteppedEvent {
                            trait_name: scope,
                            event: event_name,
                            payload,
                            result: result.as_ref(),
                            direct_scopes: seed_scopes,
                            fans_out: tick.is_none(),
                            viewer: emitting_viewer.as_ref(),
                        }),
                    };
                    let directed = self.take_queue_directives();
                    if *isolated {
                        self.scratch().isolated_directives.write().extend(directed);
                    } else {
                        let mut repaints = followups.own;
                        RuntimeKernel::share_repaints(memory, &mut repaints);
                        own.extend(repaints);
                        fanned.extend(followups.fanned);
                        directives.extend(directed);
                    }
                    let mut result = result;
                    if let (Some(result), None) = (result.as_mut(), contained) {
                        result.consumed_emits = followups.consumed_emits;
                    }
                    if let (Some(result), None) = (&result, tick.as_ref()) {
                        memory.record_delivery(&remembered, seed_delivery, view);
                        if result.executed {
                            memory.record_transition(&remembered, &result.previous_state, &result.new_state);
                        }
                    }
                    if let Some(result) = result {
                        if contained.is_none() {
                            self.note_stepped(scope, &result);
                        }
                        self.tell_row_watchers(scope, event_name, payload, &result);
                        outcomes.push((scope.clone(), if contained.is_some() { result } else { result.released() }));
                    }
                    let quiet = (tick.is_none() && !*isolated && self.kernel().is_keyed_row(scope, eid)).then_some((scope.as_str(), eid.as_str()));
                    *drops = if *isolated { VecDeque::new() } else { self.row_drops_after(quiet, eid) };
                    *idx += 1;
                    Ok(Flow::More)
                }
                Stage::Main(cascade) => {
                    if self.cascade_unit(eid, cascade, RunState { memory: &mut *memory, outcomes: &mut *outcomes }, mode, scope)? {
                        Ok(Flow::More)
                    } else {
                        Ok(Flow::Done)
                    }
                }
                Stage::Called(called) => self.step_called(called),
                Stage::Calling(calling) => {
                    let Some(pending) = calling.call.take() else {
                        return Err(Fault::Kernel(KernelError::Internal("a called seed was applied twice".into())));
                    };
                    if !pending.slot().ready() {
                        calling.call = Some(pending);
                        return Err(Fault::Suspended);
                    }
                    let (mut reply, removed) = RuntimeKernel::called_reply(pending.landed(), memory, &self.step_io());
                    self.tell_removed_rows(removed);
                    self.take_in_render_mail();
                    let mut rest = std::mem::replace(&mut calling.rest, Stage::MakeRows);
                    if let Stage::Scopes { own, fanned, drops, directives, .. } = &mut rest {
                        // The directives order the whole seed's queue, not the callee's share of it.
                        if let Ok(UnitReply::Stepped(stepped)) = &mut reply {
                            directives.append(&mut stepped.directives);
                        }
                        let mut applied = Cascade::new(VecDeque::new());
                        self.apply_unit(eid, &mut applied, memory, outcomes, reply)?;
                        for item in applied.queue {
                            // A seed scope already got this event as its own seed (`collect_listener_targets_in`).
                            if !item.own && item.repaint.is_none() && item.event == *event_name && seed_scopes.contains(&item.trait_name) {
                                continue;
                            }
                            if item.own || item.repaint.is_some() {
                                own.push(item);
                            } else {
                                fanned.push(item);
                            }
                        }
                        drops.extend(applied.drops);
                    }
                    *stage = rest;
                    Ok(Flow::More)
                }
            };
        }
    }

    /// A fold's deliveries as one run that parks like any other (EXEC-CONC-9a); a fold is ordered, so it is not split.
    pub(in crate::kernel) fn start_fold_deliveries(&self, deliveries: VecDeque<CascadeItem>) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.admit_entry()?;
        let mut run = self.run_of(Vec::new());
        run.seed = Some(self.begin_announce(None, deliveries));
        self.drive_entry(RuntimeKernel::continuation_of(run))
    }

    /// Re-render one embedded child under the payload its composer gave it. The child's lifecycle arm runs
    /// only when it stays in its state and renders; otherwise the walk goes through it to its own capture
    /// children, which keep the payload they were last composed with. JS twin:
    /// `OrbitalServerRuntime.rerenderCallsiteCaptureChildren`.
    pub(super) fn repaint_unit(
        &self,
        eid: &str,
        cascade: &mut Cascade,
        item: CascadeItem,
        job: RepaintJob,
        outcomes: &mut DispatchOutcomes,
    ) -> Result<(), Fault> {
        let child = item.trait_name.clone();
        if job.visited.lock().contains(&child) {
            return Ok(());
        }
        let composed_with = if job.keep_composed {
            self.composed_of(&child, eid)
                .unwrap_or_else(|| job.composed_with.clone())
        } else {
            job.composed_with.clone()
        };
        let def = self.program().trait_definitions.get(&child).cloned();
        let lifecycle = match def.as_ref() {
            Some(def) => {
                let state = self
                    .current_state_of(&child, Some(eid))
                    .ok_or_else(|| KernelError::Internal(format!("registered trait {child} has no initial state")))?;
                crate::callsite_capture::repaint_lifecycle_event(def, &state)
            }
            None => None,
        };
        let result = match lifecycle {
            Some(event) => match self.process_event_composed(crate::kernel::dispatch::ComposedStep {
                trait_name: &child,
                entity_id: Some(eid),
                state_id: None,
                event_name: event,
                payload: Arc::new(Value::object(ValueMap::default())),
                view: None,
                follow_on: false,
                callsite: Some(&composed_with),
            }) {
                Ok(result) if result.executed => Some(result),
                Ok(_) => None,
                Err(Fault::Suspended) => {
                    cascade.queue.push_front(item);
                    return Err(Fault::Suspended);
                }
                Err(Fault::Kernel(KernelError::TraitNotFound(_))) => None,
                Err(fault) => return Err(fault),
            },
            None => None,
        };
        job.visited.lock().insert(child.clone());
        let (keep_composed, composed_by) = match (&result, &def) {
            (Some(result), Some(def)) => {
                self.set_composed(&child, eid, Some(composed_with.clone()));
                (job.keep_composed, Some(self.kernel().composed_children(def, result)))
            }
            _ => (true, None),
        };
        let grandchildren = self
            .kernel()
            .program()
            .capture_children
            .get(&child)
            .cloned()
            .unwrap_or_default();
        for name in grandchildren.into_iter().rev().filter(|name| {
            composed_by
                .as_ref()
                .is_none_or(|composed| composed.contains(name))
        }) {
            cascade.queue.push_front(RuntimeKernel::repaint_item(
                name,
                RepaintJob {
                    composed_with: composed_with.clone(),
                    keep_composed,
                    visited: Arc::clone(&job.visited),
                },
            ));
        }
        if let Some(result) = result {
            self.tell_row_watchers(&child, &item.event, &item.payload, &result);
            outcomes.push((child, result.released()));
        }
        Ok(())
    }

    /// The call-site repaints `result`, a step of `trait_name`, calls for, run as the cascade runs them: at the front
    /// of the worklist right after the step, each child's walk before the next child (EXEC-RENDER-8). A repaint only
    /// renders, so it queues nothing else.
    pub(in crate::kernel) fn repaint_walk(&self, eid: &str, trait_name: &str, result: &ProcessEventResult) -> Result<DispatchOutcomes, Fault> {
        let mut cascade = Cascade::new(self.kernel().first_repaints(trait_name, result, Arc::new(orbital_core_base::sync::Mutex::new(HashSet::new()))).into());
        let mut outcomes = Vec::new();
        while let Some(item) = cascade.queue.pop_front() {
            let Some(job) = item.repaint.clone() else { continue };
            self.repaint_unit(eid, &mut cascade, item, job, &mut outcomes)?;
        }
        Ok(outcomes)
    }

    /// Deliver the next item of the worklist. `Ok(true)` when the worklist has more, `Ok(false)` once
    /// it is drained or cut at the cap. A delivery that needs I/O the journal lacks is put back at the
    /// front of the worklist and the unit returns `Fault::Suspended` with nothing committed. A delivery that is a call to
    /// another owner is sent, kept in the worklist as its pending call, and the unit returns `Fault::Suspended` with
    /// nothing committed; the next unit applies the call's reply first (P5-4). No unit waits for a reply (EXEC-CONC-9a).
    fn cascade_unit(
        &self,
        eid: &str,
        cascade: &mut Cascade,
        RunState { memory, outcomes }: RunState<'_>,
        mode: RunMode,
        scope: &UnitScope,
    ) -> Result<bool, Fault> {
        if let Some(pending) = cascade.called.take() {
            if !pending.slot().ready() {
                cascade.called = Some(pending);
                return Err(Fault::Suspended);
            }
            let (reply, removed) = RuntimeKernel::called_reply((*pending).landed(), memory, &self.step_io());
            self.tell_removed_rows(removed);
            self.take_in_render_mail();
            return self.apply_unit(eid, cascade, memory, outcomes, reply);
        }
        if let Some(drop) = cascade.drops.front() {
            self.drop_own_row(&[], &cascade.queue, drop)?;
            cascade.drops.pop_front();
            return Ok(true);
        }
        let Some(mut item) = cascade.queue.pop_front() else {
            return Ok(false);
        };
        if !item.own && scope.session().is_some() && self.kernel().program_wide(&item.trait_name) {
            debug!(trait_name = %item.trait_name, event = %item.event, "fanout:program-session");
            if item.asker.is_none() {
                item.asker = scope.session().cloned();
                item.asker_row = Some(Arc::from(eid));
            }
            self.scratch().program_inbox.write().push_back(item);
            return Ok(true);
        }
        // EXEC-DIST-9 (owner ruling 2026-11-25): the program-session step worked for a viewer, so a delivery to a trait
        // with one instance per session steps that viewer's instance. A delivery a viewer's keyed row queued works for that
        // viewer whoever started the step (owner ruling 2026-12-04).
        if scope.session().is_none() && self.kernel().browser_runs(&item.trait_name) {
            if let Some(asker) = item.asker.clone().or_else(|| scope.asker().cloned()) {
                debug!(trait_name = %item.trait_name, event = %item.event, asker = %asker, "fanout:asker-session");
                if item.row.as_deref().is_none_or(|row| row == crate::process_result::RUNTIME_SINGLETON) && item.listen_key.is_none() {
                    let ran_in = item.asker_row.clone().or_else(|| scope.asker_row().cloned());
                    item.row = ran_in.filter(|row| self.kernel().asker_holds(&asker, &item.trait_name, row)).map(|row| row.to_string());
                }
                self.scratch().asker_inbox.write().push_back((asker, item));
                return Ok(true);
            }
            debug!(trait_name = %item.trait_name, event = %item.event, owner = ?self.owner_index(), "fanout:no-asker");
        }
        // EXEC-CONC-11: a delivery to a process this one is not is a message to that process, sent in step order; one a
        // viewer waits on is a call to it. Nothing steps another process's state in place.
        let mut call = None;
        let mut creates = false;
        if item.listen_key.is_none() && item.repaint.is_none() {
            // An item with no row of its own steps the run's row, as the cascade below reads it (EXEC-STEP-1a).
            match self.unit_owner_in(&item.trait_name, Some(item.state_id(item.row.as_deref().unwrap_or(eid))), mode.parks, scope.session().map(|session| &**session)).map_err(Fault::from)? {
                super::owners::UnitOwner::Send(pool, owner) => {
                    tracing::trace!(trait_name = %item.trait_name, row = %item.row.as_deref().unwrap_or(eid), event = %item.event, to = ?owner, from = ?self.owner_index(), "owner:send");
                    // The receiver's run has no row of its own: a row tick's arm takes its row along.
                    if item.on_one_state && item.row.is_none() {
                        item.row = Some(eid.to_string());
                    }
                    let emitter = RuntimeKernel::delivery_emitter(&item);
                    self.send_unit(&pool, owner, Outbound { item, at: None, emitter }, cascade, &RunState { memory, outcomes }, scope);
                    return Ok(true);
                }
                super::owners::UnitOwner::Here => {}
                super::owners::UnitOwner::Call(pool, to) => call = Some((pool, to)),
            }
        }
        if let (Some(PostedSeed { first, placed: false }), None) = (item.seeded, &call) {
            let row = item.row.clone().unwrap_or_else(|| eid.to_string());
            let keyed = self.kernel().is_keyed_row(&item.trait_name, &row);
            let view = memory.view(&keyed_rows::memory_scope(&item.trait_name, &row, keyed), &item.delivery);
            let makes = match self.seed_at_owner(&item, first, &row, &view) {
                Ok(Some((makes, posted))) => {
                    posted.apply(&mut item);
                    makes
                }
                Ok(None) => return Ok(true),
                Err(fault) => {
                    cascade.queue.push_front(item);
                    return Err(fault);
                }
            };
            if makes {
                if let Err(fault) = self.create_keyed_row(&item.trait_name, &row) {
                    cascade.queue.push_front(item);
                    return Err(fault);
                }
            }
            item.seeded = item.seeded.map(PostedSeed::placed);
            let init = makes.then(|| RuntimeKernel::row_init(&item.trait_name, row));
            cascade.queue.push_front(item);
            if let Some(init) = init {
                cascade.queue.push_front(init);
            }
            return Ok(true);
        }
        cascade.settle_pass();
        if let Some(job) = item.repaint.clone() {
            let from = outcomes.len();
            self.repaint_unit(eid, cascade, item, job, outcomes)?;
            for (child, result) in &outcomes[from..] {
                self.note_stepped(child, result);
            }
            return Ok(true);
        }
        // A store driver's work is stepped by the store seam, not a mount (EXEC-STORE-4): none of it waits for an INIT.
        if !self.on_seam() && self.mount_holds(&item) {
            debug!(trait_name = %item.trait_name, event = %item.event, "fanout:held-until-init");
            match self.hold_for_mount(item) {
                None => return Ok(true),
                Some(ready) => item = ready,
            }
        }
        if let Some(listen_key) = item.listen_key.clone() {
            // Only a key that names `@user` reads the session identity; reading it may wait on the store, and then the
            // delivery goes back on the queue like a row that is still being created.
            let reads_user = listen_key.expr.any_string(|s| s == "@user" || s.starts_with("@user."));
            let user = if reads_user {
                match self.arm_user_value(None, None) {
                    Ok(user) => user,
                    Err(fault) => {
                        cascade.queue.push_front(item);
                        return Err(fault);
                    }
                }
            } else {
                orbital_core_base::value::Value::Null
            };
            let key_unit = (item.trait_name.clone(), item.event.clone());
            let key_steps = self.enter_unit_steps(&key_unit.0, &key_unit.1, eid);
            match self.resolve_listen_key(&listen_key, &item.trait_name, &item.source_payload, user) {
                Err(reason) => {
                    if let Some(guard) = &item.listen_guard {
                        let viewer = match self.arm_user_value(None, None) {
                            Ok(viewer) => viewer,
                            Err(fault) => {
                                cascade.queue.push_front(item);
                                return Err(fault);
                            }
                        };
                        let Some(initial) = self.kernel().get_initial_state(&item.trait_name) else {
                            return Err(Fault::Kernel(KernelError::Internal(format!("trait {} has no initial state", item.trait_name))));
                        };
                        let passes = self.listen_guard_passes(crate::kernel::ListenGuard {
                            guard,
                            trait_name: &item.trait_name,
                            row: item.row.as_deref().unwrap_or(eid),
                            source_payload: &item.source_payload,
                            from: &initial,
                            now: self.stamp_now(),
                            user: &viewer,
                            view: &crate::kernel::DispatchView::default(),
                        });
                        if self.step_io().suspended() {
                            cascade.queue.push_front(item);
                            return Err(Fault::Suspended);
                        }
                        match passes {
                            Err(error) => {
                                cascade.queue.push_front(item);
                                return Err(error.into());
                            }
                            Ok(false) => {
                                debug!(trait_name = %item.trait_name, event = %item.event, "fanout:listen-guard-blocked-before-key");
                                self.hop_guard_refused(&item);
                                return Ok(true);
                            }
                            Ok(true) => {}
                        }
                    }
                    let mut refused = Vec::new();
                    self.refuse_key(&item, &listen_key, &reason, &mut refused)?;
                    cascade.queue.extend(refused);
                    return Ok(true);
                }
                Ok(row) => {
                    drop(key_steps);
                    let here = match self.unit_owner_in(&item.trait_name, Some(&row), mode.parks, scope.session().map(|session| &**session)).map_err(Fault::from)? {
                        super::owners::UnitOwner::Send(pool, owner) => {
                            tracing::trace!(trait_name = %item.trait_name, row = %row, event = %item.event, to = ?owner, from = ?self.owner_index(), "owner:send");
                            let at = Box::new((item.trait_name.clone(), row));
                            let outbound = Outbound { item, at: Some(at), emitter: Some(listen_key.emitter.clone()) };
                            self.send_unit(&pool, owner, outbound, cascade, &RunState { memory, outcomes }, scope);
                            return Ok(true);
                        }
                        super::owners::UnitOwner::Here => {
                            tracing::trace!(trait_name = %item.trait_name, row = %row, event = %item.event, on = ?self.owner_index(), "owner:here");
                            true
                        }
                        super::owners::UnitOwner::Call(pool, to) => {
                            call = Some((pool, to));
                            // The row's owner creates a missing row in the called unit, under its own turn.
                            creates = true;
                            false
                        }
                    };
                    let unmade = item.mapping_failed.is_some() && self.refuses_unmade(&item.trait_name, &item.event, RuntimeKernel::postponable(&item));
                    let missing = here && !unmade && self.keyed_instance_missing(&item.trait_name, &row);
                    if missing {
                        let mut refused = Vec::new();
                        let made = {
                            let _asker = item.asker.clone().filter(|_| scope.session().is_none() && self.thread_asker().is_none()).map(|asker| self.enter_asker(Some(asker)));
                            self.create_row_for_delivery(&item.trait_name, &row, &item.event, &listen_key.emitter, &mut refused)
                        };
                        match made {
                            Err(fault) => {
                                cascade.queue.push_front(item);
                                return Err(fault);
                            }
                            Ok(false) => {
                                cascade.queue.extend(refused);
                                return Ok(true);
                            }
                            Ok(true) => {}
                        }
                    }
                    // A called unit keeps the emitter: its `@create` refusal is queued for that emitter's listeners.
                    if call.is_none() {
                        item.listen_key = None;
                    }
                    item.row = Some(row.clone());
                    if missing {
                        let init = RuntimeKernel::row_init(&item.trait_name, row);
                        cascade.queue.push_front(item);
                        cascade.queue.push_front(init);
                        return Ok(true);
                    }
                }
            }
        }
        // A queued singleton row is an unkeyed edge from a keyed row's emit (EXEC-STEP-1a), never a keyed row.
        // The trait's one state is no keyed row, so no quiet check drops the row the tick ran on.
        let keyed = !item.on_one_state && match item.row.as_deref() {
            Some(row) => row != crate::process_result::RUNTIME_SINGLETON,
            None => self.kernel().is_keyed_row(&item.trait_name, eid),
        };
        let queued_row = item.row.is_some();
        let row = item.row.clone().unwrap_or_else(|| eid.to_string());
        let view = memory.view(&keyed_rows::memory_scope(&item.trait_name, &row, keyed), &item.delivery);
        let cap = if memory.delivered() >= CROSS_TRAIT_DISPATCH_CAP { CROSS_TRAIT_DISPATCH_CAP } else { CROSS_TRAIT_CASCADE_CAP };
        let at_cap = (cascade.steps >= CROSS_TRAIT_CASCADE_CAP || memory.delivered() >= CROSS_TRAIT_DISPATCH_CAP).then_some(cap);
        let room = cascade.steps + 1 < CROSS_TRAIT_CASCADE_CAP && memory.delivered() + 1 < CROSS_TRAIT_DISPATCH_CAP;
        let unit = UnitStep { item, row, keyed, queued_row, view, at_cap, delivered: memory.delivered(), room };
        let reply = match call {
            None => self.step_unit(unit, &cascade.queue, Chain { steps: cascade.steps, memory, init: None }),
            Some((pool, to)) => {
                let queued = self.keyed_rows_queued(cascade.queue.iter(), eid);
                cascade.called = Some(Box::new(self.send_unit_call(&pool, to, unit, creates, RunChain { memory, steps: cascade.steps, queued, sender_row: eid }, scope)));
                return Err(Fault::Suspended);
            }
        };
        self.apply_unit(eid, cascade, memory, outcomes, reply)
    }

    /// Send `unit` to its owner, row kernel `to` or the program's kernel, as a call (EXEC-CONC-13, steps 4c and 4d). The
    /// sender's memory goes with it and comes back with the reply; the callee steps in the session, asker, program
    /// step, stamp, locale and host scope this thread steps in now.
    fn send_unit_call(&self, pool: &Arc<super::owners::OwnerPool>, to: super::process::ProcessId, unit: UnitStep, creates: bool, chain: RunChain<'_>, scope: &UnitScope) -> super::owners::PendingCall {
        let runner = self.kernel().host_runner();
        let token = runner.as_ref().map(|runner| runner.new_token());
        let context = self.carrier_for_item(&scope.context, unit.item.asker.as_ref(), unit.item.asker_row.as_ref());
        // Two traits of one session share what their dispatch has read; any other process reads for itself.
        let own_session = to.of_session().is_some_and(|session| self.running_in_pool().is_some_and(|running| running.of_session() == Some(session)));
        let reads = own_session.then(|| self.step_io().lent_reads());
        let called = CalledUnit { unit, creates, chain_steps: chain.steps, chain_memory: chain.memory.lend(), queued: chain.queued, sender_row: chain.sender_row.to_string(), context, token, reads };
        let item = &called.unit.item;
        if self.hop_clock().is_some() {
            self.hop(HopKind::Called, HopFacts {
                process: Some(HopProcess::of(&to)),
                trait_name: Some(&item.trait_name),
                event: Some(&item.event),
                declared_by: hop_edge(item),
                ..Default::default()
            });
        }
        self.send_call(pool, to, called)
    }

    /// Send `item` to its owner as a call nobody waits on (EXEC-CONC-11): the sender's context and loop counters go
    /// with it, and the sender's run goes on. A full mailbox refuses it, and the sender's `emitter` hears it as a
    /// `DELIVERY_REJECTED` `mailbox-full` through its declared listens (EXEC-QUEUE-9); one with no emitter is counted and
    /// logged by the pool only.
    fn send_unit(
        &self,
        pool: &Arc<super::owners::OwnerPool>,
        to: super::process::ProcessId,
        outbound: Outbound,
        cascade: &mut Cascade,
        run: &RunState<'_>,
        scope: &UnitScope,
    ) {
        let Outbound { item, at, emitter } = outbound;
        let (trait_name, event) = (item.trait_name.clone(), item.event.clone());
        let began = self.hop_clock();
        // What the hop names is worked out only while hops are read.
        let traced = began.map(|_| (hop_edge(&item).kind, HopProcess::of(&to)));
        let delivery = traced.is_some().then(|| Arc::clone(&item.delivery));
        let context = self.carrier_for_item(&scope.context, item.asker.as_ref(), item.asker_row.as_ref());
        let ticket = context.lineage().map(|lineage| lineage.ticket());
        let sent = super::owners::SentUnit {
            item,
            at,
            steps: cascade.steps,
            memory: run.memory.clone(),
            context,
            ticket,
            posted: false,
        };
        let refused = pool.mail_or_reason(to, super::owners::OwnerMessage::Deliver(Box::new(sent))).err();
        let mailed = refused.is_none();
        if let Some((declared, target)) = traced {
            self.hop(HopKind::Sent, HopFacts {
                process: Some(target),
                trait_name: Some(&trait_name),
                event: Some(&event),
                t_in_ns: began,
                t_out_ns: self.hop_clock(),
                outcome: if mailed { HopOutcome::Ok } else { HopOutcome::Refused },
                reason: refused,
                declared_by: DeclaredByRef { kind: declared, trait_name: Some(&trait_name), event: delivery.as_deref().and_then(emitted_event), ..Default::default() },
                ..Default::default()
            });
        }
        if mailed {
            return;
        }
        let Some(emitter) = emitter else { return };
        let refused = self.refusal_of(&trait_name, &event, orbital_core_base::envelope::DeliverRefusalKind::MailboxFull);
        let mut heard = Vec::new();
        self.queue_refusal(&self.kernel().emit_source(&emitter), &emitter, &refused, &mut heard);
        cascade.queue.extend(heard);
    }

    /// A loaded listener its `listens` guard left out.
    fn hop_guard_refused(&self, item: &CascadeItem) {
        if self.hop_clock().is_none() {
            return;
        }
        let listened = emitted_event(&item.delivery);
        self.hop(HopKind::ListenerSkipped, HopFacts {
            trait_name: Some(&item.trait_name),
            event: listened,
            outcome: HopOutcome::Declined,
            reason: Some(HopReason::ListenGuardRefused),
            declared_by: DeclaredByRef { kind: DeclaredKind::Guard, trait_name: Some(&item.trait_name), event: listened, ..Default::default() },
            ..Default::default()
        });
    }

    /// The first hop of `run`, a run another process's unit started here. It is written from the run itself: no unit
    /// of it is in flight yet, so the turn names neither its operation nor its number. Neither `SentUnit` nor
    /// `CalledUnit` carries the sender's run number, so `parent` is unset.
    fn hop_unit(&self, run: &DispatchRun, item: &CascadeItem) {
        let feed = self.kernel().hop_feed();
        if !feed.on() {
            return;
        }
        let process = match self.acting() {
            Some(process) => HopProcess::of(&process),
            None => match run.context.session() {
                Some(session) => HopProcess::session(session),
                None => HopProcess::of(&super::process::ProcessId::Program),
            },
        };
        let facts = HopFacts { trait_name: Some(&item.trait_name), event: Some(&item.event), declared_by: hop_edge(item), ..Default::default() };
        feed.push(facts.record(HopKind::Unit, run.op(), Some(run.origin.seq), process));
    }

    /// The seed a delivery another owner sent this kernel runs as: the sender's stamp, viewer, asker, identity, locale,
    /// host, step and seam, its path memory and loop counters, so the sent chain is the sender's dispatch (EXEC-SEED-1,
    /// EXEC-FIELD-3, EXEC-QUEUE-4). `run` takes the sender's context and locale.
    pub(super) fn begin_sent(&self, sent: super::owners::SentUnit, run: &mut DispatchRun) -> SeedRun {
        let super::owners::SentUnit { item, at: _, steps, memory, context, ticket: _, posted: _ } = sent;
        let identity = context.identity().cloned().unwrap_or_else(|| self.starting_identity(context.asker().or(context.session_held())));
        run.root_in(context.as_run(false, identity));
        run.locale = context.locale().cloned();
        self.hop_unit(run, &item);
        SeedRun {
            now: context.now().unwrap_or_else(|| self.stamp_now()),
            memory,
            stage: Stage::Released(Cascade { steps, ..Cascade::new(VecDeque::from([item])) }),
            program: context.program_step(),
            authority: context.program_step(),
            ..self.begin_announce(None, VecDeque::new())
        }
    }

    /// The called unit's steps, each a unit of its own: create its row first when the call created none and it is
    /// missing, then step the row's `ROW_INIT` and the delivery in this one call (EXEC-SEED-2), else step it as
    /// [`RuntimeKernel::step_unit`] does. What it did is kept for the reply; only a step that waits on the host stops the pass.
    fn step_called(&self, called: &mut CalledStage) -> Result<Flow, Fault> {
        // A caller on the store seam (a program session's step) is stepped as it would have stepped the unit in place.
        let _seam = called.seam.then(|| self.enter_store_seam());
        if called.kept.is_some() {
            return self.drop_called_rows(called);
        }
        let Some(mut item) = called.item.take() else { return Ok(Flow::Done) };
        let seeded = item.seeded;
        let unjudged = seeded.filter(|seed| !seed.placed);
        let makes = match unjudged {
            Some(PostedSeed { first, .. }) => match self.seed_at_owner(&item, first, &called.row, &called.view) {
                Ok(Some((makes, posted))) => {
                    posted.apply(&mut item);
                    makes
                }
                Ok(None) => {
                    called.reply(self, Ok(UnitReply::Refused(Vec::new())), Vec::new());
                    return Ok(Flow::Done);
                }
                Err(Fault::Suspended) => {
                    called.item = Some(item);
                    return Err(Fault::Suspended);
                }
                Err(fault) => {
                    called.reply(self, Err(UnitFailed { fault, requeue: None }), Vec::new());
                    return Ok(Flow::Done);
                }
            },
            None => {
                let unmade = item.mapping_failed.is_some() && self.refuses_unmade(&item.trait_name, &item.event, RuntimeKernel::postponable(&item));
                called.creates && !unmade && self.keyed_instance_missing(&item.trait_name, &called.row)
            }
        };
        item.seeded = item.seeded.map(PostedSeed::placed);
        if makes {
            let mut refused = Vec::new();
            let made = match &item.listen_key {
                Some(key) => self.create_row_for_delivery(&item.trait_name, &called.row, &item.event, &key.emitter, &mut refused),
                None => self.create_keyed_row(&item.trait_name, &called.row).map(|()| true),
            };
            return match made {
                Err(Fault::Suspended) => {
                    item.seeded = seeded;
                    called.item = Some(item);
                    Err(Fault::Suspended)
                }
                Err(fault) => {
                    called.reply(self, Err(UnitFailed { fault, requeue: Some(Box::new(item)) }), Vec::new());
                    Ok(Flow::Done)
                }
                Ok(false) => {
                    called.reply(self, Ok(UnitReply::Refused(refused)), Vec::new());
                    Ok(Flow::Done)
                }
                Ok(true) => {
                    let init = RuntimeKernel::row_init(&item.trait_name, called.row.clone());
                    called.view.event = Arc::clone(&init.delivery);
                    called.creates = false;
                    called.item = Some(init);
                    called.then = Some(item);
                    Ok(Flow::More)
                }
            };
        }
        // The judgement's reads are their own unit, which a replay of the step never asks.
        if unjudged.is_some() {
            called.item = Some(item);
            return Ok(Flow::More);
        }
        let unit = UnitStep {
            item,
            row: called.row.clone(),
            keyed: called.keyed,
            queued_row: called.queued_row,
            view: called.view.clone(),
            at_cap: called.at_cap,
            delivered: called.delivered,
            room: false,
        };
        let init = match called.init.as_deref() {
            Some(Ok(UnitReply::Stepped(init))) => Some(&**init),
            _ => None,
        };
        let chain = Chain { steps: called.chain_steps, memory: &called.chain_memory, init };
        let reply = match self.step_unit(unit, &VecDeque::new(), chain) {
            Err(UnitFailed { fault: Fault::Suspended, requeue }) => {
                called.item = requeue.map(|item| *item);
                return Err(Fault::Suspended);
            }
            reply => reply,
        };
        let Some(then) = called.then.take() else {
            let reply = match called.init.take() {
                Some(init) => Ok(UnitReply::Initialised { init, then: InitThen::Stepped(Box::new(reply)) }),
                None => reply,
            };
            return self.end_called(called, reply);
        };
        match reply {
            Ok(UnitReply::Stepped(init)) if self.kernel().steps_on_after_init(called, &init) => {
                let mut view = DispatchView {
                    event: Arc::clone(&then.delivery),
                    prev_events: called.view.prev_events.clone(),
                    prev_states: called.view.prev_states.clone(),
                };
                if let (Some(result), Some((delivery, _))) = (&init.result, &init.memory) {
                    view.prev_events.push(Arc::clone(delivery));
                    if result.executed && result.previous_state != result.new_state {
                        view.prev_states.push(result.previous_state.clone());
                    }
                }
                called.view = view;
                called.delivered += 1;
                called.item = Some(then);
                called.init = Some(Box::new(Ok(UnitReply::Stepped(init))));
                Ok(Flow::More)
            }
            init => {
                self.end_called(called, Ok(UnitReply::Initialised { init: Box::new(init), then: InitThen::Queued(Box::new(then)) }))
            }
        }
    }

    /// End a called unit: with no row left to judge its reply is given at once, else once its drops have run.
    fn end_called(&self, called: &mut CalledStage, mut reply: Result<UnitReply, UnitFailed>) -> Result<Flow, Fault> {
        if let Ok(stepped) = &mut reply {
            called.drops = RuntimeKernel::drops_of_called(called, stepped, None);
        }
        if called.drops.is_empty() {
            called.reply(self, reply, Vec::new());
            return Ok(Flow::Done);
        }
        called.kept = Some(reply);
        Ok(Flow::More)
    }

    /// The rows a called unit's step left to judge, dropped in their own process's turn, one ask at a time.
    fn drop_called_rows(&self, called: &mut CalledStage) -> Result<Flow, Fault> {
        if let Some(drop) = called.drops.front() {
            match self.run_row_drop(&[], &VecDeque::new(), drop) {
                Err(Fault::Suspended) => return Err(Fault::Suspended),
                Err(fault) => {
                    called.drops.clear();
                    called.kept = None;
                    let removed = self.take_dropped_frames();
                    called.reply(self, Err(UnitFailed { fault, requeue: None }), removed);
                    return Ok(Flow::Done);
                }
                Ok(()) => {
                    called.drops.pop_front();
                }
            }
            return Ok(Flow::More);
        }
        if let Some(reply) = called.kept.take() {
            let removed = self.take_dropped_frames();
            called.reply(self, reply, removed);
        }
        Ok(Flow::Done)
    }

    /// The keyed rows `queue` still holds deliveries for; one that names no row steps `default_row`.
    fn keyed_rows_queued<'q>(&self, queue: impl Iterator<Item = &'q CascadeItem>, default_row: &str) -> Vec<(String, String)> {
        queue
            .map(|item| (item.trait_name.as_str(), item.row.as_deref().unwrap_or(default_row)))
            .filter(|(trait_name, row)| self.kernel().is_keyed_row(trait_name, row))
            .map(|(trait_name, row)| (trait_name.to_string(), row.to_string()))
            .collect()
    }

    /// Step one popped delivery on its owner's state: everything of the unit that reads or writes that state, its
    /// postponed deliveries included, and nothing of the dispatch's own worklist or memory, which
    /// [`RuntimeKernel::apply_unit`] updates from the reply.
    fn step_unit(&self, unit: UnitStep, pending: &VecDeque<CascadeItem>, chain: Chain<'_>) -> Result<UnitReply, UnitFailed> {
        let UnitStep { item, row, keyed, queued_row, view, at_cap, delivered, room: _ } = unit;
        let eid = row.as_str();
        // `None` is a source that only emits and is no registered trait: it steps nothing.
        let state_id = item.on_one_state.then_some(crate::process_result::RUNTIME_SINGLETON);
        let from = self.current_state_of(&item.trait_name, Some(state_id.unwrap_or(eid)));
        // The instance's row is asked for ahead of the step, so a turn parks here before the step begins.
        self.ask_step_row(&item.trait_name, eid);
        if self.step_io().suspended() {
            return Err(UnitFailed { fault: Fault::Suspended, requeue: Some(Box::new(item)) });
        }
        // A program-session step works for the viewer its own chain carries (EXEC-DIST-9).
        let works_for = if self.thread_session().is_none() {
            item.asker.clone().or_else(|| self.thread_asker())
        } else {
            None
        };
        let _works_for = works_for.as_ref().filter(|_| self.thread_asker().is_none()).map(|asker| self.enter_asker(Some(Arc::clone(asker))));
        let works_row = item.asker_row.clone().or_else(|| self.thread_asker_row());
        let _works_row = works_for.as_ref().filter(|_| item.asker_row.is_some() || self.thread_asker_row().is_none()).map(|_| self.enter_asker_row(works_row.clone()));
        if let Some(guard) = &item.listen_guard {
            let viewer = match self.arm_user_value(None, None) {
                Ok(viewer) => viewer,
                Err(fault) => return Err(UnitFailed { fault, requeue: Some(Box::new(item)) }),
            };
            let passes = {
                let _steps = self.enter_unit_steps(&item.trait_name, &item.event, eid);
                from.as_deref().map_or(Ok(false), |from| self.listen_guard_passes(crate::kernel::ListenGuard {
                    guard,
                    trait_name: &item.trait_name,
                    row: eid,
                    source_payload: &item.source_payload,
                    from,
                    now: self.stamp_now(),
                    user: &viewer,
                    view: &view,
                }))
            };
            match passes {
                Err(error) => return Err(UnitFailed { fault: error.into(), requeue: Some(Box::new(item)) }),
                Ok(false) => {
                    debug!(trait_name = %item.trait_name, event = %item.event, "fanout:listen-guard-blocked");
                    // With no state the guard was never judged.
                    if from.is_some() {
                        self.hop_guard_refused(&item);
                    }
                    let unmade = item.mapping_failed.is_some() && self.keyed_instance_missing(&item.trait_name, &row);
                    let quiet = (keyed && !unmade).then(|| (item.trait_name.clone(), row.clone()));
                    return Ok(UnitReply::Blocked { quiet, settled: self.take_settled_rows(), refused: Vec::new() });
                }
                Ok(true) => {}
            }
        }
        // EXEC-QUEUE-3: a failed `with` refuses the delivery its `when` admitted. One its state has no arm for waits
        // first and is judged when released (EXEC-QUEUE-14).
        if let Some(failed) = item.mapping_failed.clone() {
            let waits = RuntimeKernel::postponable(&item) && from.as_deref().is_some_and(|from| !self.has_arm(&item.trait_name, from, &item.event));
            if !waits {
                let mut refused = Vec::new();
                if let Err(error) = self.refuse_mapping(&item, &failed, &mut refused) {
                    return Err(UnitFailed { fault: error.into(), requeue: None });
                }
                for sent in refused.iter_mut().filter(|sent| sent.asker.is_none()) {
                    sent.asker = works_for.clone();
                    sent.asker_row = works_row.clone();
                }
                let quiet = (keyed && !self.keyed_instance_missing(&item.trait_name, &row)).then(|| (item.trait_name.clone(), row.clone()));
                return Ok(UnitReply::Blocked { quiet, settled: self.take_settled_rows(), refused });
            }
        }
        // EXEC-STEP-1a: a `$MOUNT .. per` delivery its `when` let through names the row this viewer's page has open.
        let from_mount = matches!(&*item.delivery, orbital_core_base::value::Value::Object(record)
            if record.get("event").and_then(|event| event.as_str()) == Some(crate::effects::response::LifecycleEvent::Mount.as_str()));
        if from_mount && self.kernel().program().listeners.mounts_by_key(&item.trait_name, &item.event) {
            if let Some(viewer) = self.asking_session() {
                self.kernel().note_open(&viewer, &item.trait_name, &row);
            }
        }
        if let Some(cap) = at_cap {
            let cut = crate::process_result::CascadeCut {
                cap,
                trait_name: item.trait_name,
                event: item.event,
            };
            return Ok(UnitReply::Cut { cut });
        }
        self.scratch().queue_directives.write().clear();
        self.note_step(&item.trait_name, delivered, pending.iter());
        // A source trait may not exist as a processable trait (e.g. a render-only
        // layout that only emits) — skip its own processing but still fan out.
        let mut result = match self.process_event_composed(crate::kernel::dispatch::ComposedStep {
            trait_name: &item.trait_name,
            entity_id: Some(eid),
            state_id,
            event_name: &item.event,
            payload: Arc::clone(&item.payload),
            view: Some(&view),
            follow_on: true,
            callsite: None,
        }) {
            Ok(r) => Some(r),
            Err(Fault::Kernel(KernelError::TraitNotFound(_))) => {
                debug!(trait_name = %item.trait_name, event = %item.event, owner = ?self.owner_index(), "delivery:trait-not-found");
                None
            }
            Err(Fault::Suspended) => return Err(UnitFailed { fault: Fault::Suspended, requeue: Some(Box::new(item)) }),
            Err(fault) => return Err(UnitFailed { fault, requeue: None }),
        };
        if let Some(r) = result.as_ref().filter(|r| r.executed && self.thread_session().is_some()) {
            debug!(trait_name = %item.trait_name, event = %item.event, to = %r.new_state, owner = ?self.owner_index(), "delivery:stepped-in-session");
        }
        if let Some(r) = result.as_ref().filter(|r| r.executed && self.thread_session().is_none()) {
            debug!(trait_name = %item.trait_name, event = %item.event, to = %r.new_state, item_asker = ?item.asker, thread_asker = ?self.thread_asker(), owner = ?self.owner_index(), "delivery:stepped-in-program");
        }
        if let Some(refusal) = self.kernel().emit_rejection(&item.trait_name, result.as_ref()) {
            self.kernel().refusals.note(crate::kernel::refusals::RefusalKind::EmitPayload);
            return Err(UnitFailed { fault: Fault::Kernel(KernelError::PayloadInvalid(refusal)), requeue: None });
        }
        self.kernel().canonical_emits(&item.trait_name, result.as_mut());
        let mut postpones = false;
        if let Some(r) = result.as_ref().filter(|r| !r.executed) {
            if self.kernel().is_postponed_delivery(&item, r) {
                debug!(trait_name = %item.trait_name, row = %eid, event = %item.event, state = %r.previous_state, owner = ?self.owner_index(), "delivery:postponed");
                postpones = true;
            } else {
                debug!(trait_name = %item.trait_name, row = %eid, event = %item.event, state = %r.previous_state, owner = ?self.owner_index(), "delivery:no-transition");
            }
        }
        let emitting_viewer = match result.as_ref() {
            Some(r) if self.reads_emitting_viewer(&item.trait_name, &item.event, r) => match self.arm_user_value(None, None) {
                Ok(viewer) => Some(viewer),
                Err(fault) => return Err(UnitFailed { fault, requeue: Some(Box::new(item)) }),
            },
            _ => None,
        };
        // Decided and stored in the owner's one turn, past the last point the unit can suspend: no state change of the
        // instance, whose release this is too, comes between.
        if postpones {
            let mut memory = chain.memory.clone();
            let mut steps = chain.steps;
            if let Some(init) = chain.init {
                memory.count_delivery();
                if let (Some(result), Some((delivery, view))) = (&init.result, &init.memory) {
                    let remembered = keyed_rows::memory_scope(&init.trait_name, &init.row, init.keyed);
                    memory.record_delivery(&remembered, delivery, view.clone());
                    if result.executed {
                        memory.record_transition(&remembered, &result.previous_state, &result.new_state);
                    }
                }
                if !init.own.is_empty() || !init.fanned.is_empty() || !init.released.is_empty() {
                    steps += 1;
                }
            }
            memory.count_delivery();
            memory.record_delivery(&keyed_rows::memory_scope(&item.trait_name, &row, keyed), &item.delivery, view.clone());
            self.postpone_message(CascadeItem { listen_key: None, row: Some(row.clone()), ..item.clone() }, steps, memory);
        }
        let released = match result.as_ref() {
            Some(r) if r.executed && r.previous_state != r.new_state => self.release_postponed(&item.trait_name, state_id.unwrap_or(&row)),
            _ => Vec::new(),
        };
        let CascadeItem {
            trait_name,
            event,
            payload,
            delivery,
            fans_out,
            ..
        } = item;

        // Fan out from the trait that just handled this event (source = `trait_name`): the dispatched
        // event itself (unless it is a listener's private trigger), plus any events it emitted.
        let StepFollowups {
            own,
            fanned,
            consumed_emits,
        } = self.step_followups(SteppedEvent { trait_name: &trait_name, event: &event, payload: &payload, result: result.as_ref(), direct_scopes: &[], fans_out, viewer: emitting_viewer.as_ref() });
        let mut result = result;
        if let Some(result) = result.as_mut() {
            result.consumed_emits = consumed_emits;
        }
        if let Some(result) = &result {
            self.note_stepped(&trait_name, result);
            self.tell_row_watchers(&trait_name, &event, &payload, result);
        }
        let memory = result.is_some().then_some((delivery, view));
        Ok(UnitReply::Stepped(Box::new(SteppedUnit {
            trait_name,
            event,
            row,
            keyed,
            queued_row,
            result,
            own,
            fanned,
            directives: self.take_queue_directives(),
            settled: self.take_settled_rows(),
            judged: false,
            memory,
            released,
            works_for,
            works_row,
        })))
    }

    /// Keep `item` for its instance until its next state change, as a message of who sent it: its chain stays open while it
    /// waits (EXEC-INBOUND-1). At the bound the oldest goes, counted, and its sender is told. Only the owner's turn that
    /// judged it calls this.
    fn postpone_message(&self, item: CascadeItem, steps: usize, memory: DispatchMemory) {
        let instance = (item.trait_name.clone(), item.state_id(item.row.as_deref().unwrap_or_default()).to_string());
        let Some(holder) = self.postponed_key(&instance.0, &instance.1) else { return };
        let row = instance.1.clone();
        let item = CascadeItem { seeded: item.seeded.map(PostedSeed::held), ..item };
        let context = self.carrier_for_item(&self.envelope(), item.asker.as_ref(), item.asker_row.as_ref());
        let ticket = context.lineage().and_then(|lineage| lineage.postponed_ticket());
        let sent = super::owners::SentUnit {
            at: Some(Box::new(instance.clone())),
            item,
            steps,
            memory,
            context,
            ticket,
            posted: false,
        };
        let dropped = self.kernel().records.postpone(holder.at(&row), instance, Box::new(sent));
        let mail = &self.kernel().postponed;
        mail.postponed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(dropped) = dropped {
            mail.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.refuse_dropped(*dropped);
        }
    }

    /// Tell the sender of a delivery dropped at the bound: `DELIVERY_REJECTED` `mailbox-full` to the emitter's declared
    /// listeners, mailed as the sender's own run (EXEC-QUEUE-14). A dropped `DELIVERY_REJECTED` is not refused again.
    fn refuse_dropped(&self, dropped: super::owners::SentUnit) {
        let super::owners::SentUnit { item, context, steps, memory, .. } = dropped;
        let Some(emitter) = RuntimeKernel::delivery_emitter(&item) else { return };
        if emitted_event(&item.delivery) == Some(orbital_core_base::envelope::DELIVERY_REJECTED) {
            return;
        }
        let Some(sender) = crate::kernel::dispatch_scope::table_key(context.session()) else { return };
        let refused = self.refusal_of(&item.trait_name, &item.event, orbital_core_base::envelope::DeliverRefusalKind::MailboxFull);
        let (now, _) = self.stamp();
        let context = context.released_at(now);
        let mut heard = Vec::new();
        {
            let _sender = self.enter_context(&context);
            self.queue_refusal(&self.kernel().emit_source(&emitter), &emitter, &refused, &mut heard);
        }
        if heard.is_empty() {
            tracing::warn!(trait_name = %item.trait_name, event = %item.event, emitter = %emitter, "delivery:dropped-at-the-bound, no trait listens for its refusal");
        }
        let pool = self.kernel().owner_pool();
        for item in heard {
            let context = Arc::new(context.released_at(now));
            let ticket = context.lineage().map(|lineage| lineage.ticket());
            let sent = super::owners::SentUnit { item, at: None, steps, memory: memory.clone(), context, ticket, posted: false };
            pool.mail(super::process::ProcessId::from(&sender), super::owners::OwnerMessage::Deliver(Box::new(sent)));
        }
    }

    /// Where `trait_name`'s instance `row`, as this turn steps it, keeps its postponed deliveries: with its record.
    fn postponed_key(&self, trait_name: &str, row: &str) -> Option<Holder> {
        self.kernel().postponed_record_of(trait_name, row, self.thread_session().as_deref())
    }

    /// The deliveries postponed for `trait_name`'s instance `row`, now that it changed state: each is mailed to its process
    /// as its sender's own run, ahead of ordinary mail and in arrival order, so it steps as its sender and what it answers
    /// reaches the request that sent it (EXEC-QUEUE-14, EXEC-INBOUND-1). Returned are those the running request
    /// itself sent and, in a run of no request, those of no request that step as it does, up to the first that does not: they
    /// replay inline.
    pub(in crate::kernel) fn release_postponed(&self, trait_name: &str, row: &str) -> Vec<CascadeItem> {
        let Some(holder) = self.postponed_key(trait_name, row) else { return Vec::new() };
        let released = self.kernel().records.take_postponed(holder.at(row),&(trait_name.to_string(), row.to_string()));
        if released.is_empty() {
            return Vec::new();
        }
        let chain = self.thread_lineage().and_then(|lineage| lineage.request_lineage());
        let running = self.thread_context();
        let mut others = false;
        let (here, apart): (Vec<_>, Vec<_>) = released.into_iter().partition(|sent| {
            let same_request = match (sent.context.lineage().and_then(|lineage| lineage.request_lineage()), &chain) {
                (None, None) => Some(false),
                (Some(of_sender), Some(of_run)) if Arc::ptr_eq(&of_sender, of_run) => Some(true),
                _ => None,
            };
            let inline = sent.context.session() == running.session()
                && same_request.is_some_and(|of_the_request| of_the_request || (!others && sent.context.steps_as(&running)));
            others |= !inline;
            inline
        });
        if !apart.is_empty() {
            let (pool, to, (now, _)) = (self.kernel().owner_pool(), holder.process(row), self.stamp());
            // Each goes first, the last one first: the earliest arrival ends up ahead, one held a second time included.
            for mut sent in apart.into_iter().rev() {
                sent.context = Arc::new(sent.context.released_at(now));
                pool.send_released(to.clone(), super::owners::OwnerMessage::Deliver(sent));
            }
        }
        here.into_iter().map(|sent| sent.item).collect()
    }

    /// Whether `trait_name`'s instance `row`, as this turn steps it, holds postponed deliveries: it is no quiet row.
    pub(in crate::kernel) fn postponed_holds(&self, trait_name: &str, row: &str) -> bool {
        self.postponed_key(trait_name, row).is_some_and(|holder| self.kernel().records.postponed_holds(holder.at(row),&(trait_name.to_string(), row.to_string())))
    }

    /// Apply what stepping one delivery produced to the dispatch that popped it, in the order the step's effects on
    /// the worklist are defined (EXEC-QUEUE-1/2/4/5): its outcome, its path memory, the deliveries it released, its own
    /// cascade to the front and its fan-out to the back, the directives it staged, then the drops it owes.
    fn apply_unit(
        &self,
        outer_eid: &str,
        cascade: &mut Cascade,
        memory: &mut DispatchMemory,
        outcomes: &mut Vec<(String, ProcessEventResult)>,
        reply: Result<UnitReply, UnitFailed>,
    ) -> Result<bool, Fault> {
        let stepped = match reply {
            Err(UnitFailed { fault, requeue }) => {
                if let Some(item) = requeue {
                    cascade.queue.push_front(*item);
                }
                return Err(fault);
            }
            // The worklist as the two pops of the row's `ROW_INIT` and of the delivery would have left it.
            Ok(UnitReply::Initialised { init, then }) => {
                return match then {
                    InitThen::Queued(item) => {
                        cascade.queue.push_front(*item);
                        cascade.settle_pass();
                        self.apply_unit(outer_eid, cascade, memory, outcomes, *init)
                    }
                    InitThen::Stepped(delivery) => {
                        cascade.wide = true;
                        self.apply_unit(outer_eid, cascade, memory, outcomes, *init)?;
                        cascade.drops.clear();
                        cascade.settle_pass();
                        self.apply_unit(outer_eid, cascade, memory, outcomes, *delivery)
                    }
                };
            }
            Ok(UnitReply::Refused(items)) => {
                cascade.queue.extend(items);
                return Ok(true);
            }
            Ok(UnitReply::Blocked { quiet, settled, refused }) => {
                cascade.queue.extend(refused);
                cascade.drops = RuntimeKernel::row_drops_of(quiet.as_ref().map(|(t, r)| (t.as_str(), r.as_str())), settled, outer_eid);
                return Ok(true);
            }
            Ok(UnitReply::Cut { cut }) => {
                let mut dropped: Vec<String> = Vec::new();
                for name in std::iter::once(cut.trait_name.clone()).chain(
                    std::mem::take(&mut cascade.queue)
                        .into_iter()
                        .map(|i| i.trait_name),
                ) {
                    if !dropped.contains(&name) {
                        dropped.push(name);
                    }
                }
                tracing::error!(
                    target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                    cap = cut.cap,
                    trait_name = %cut.trait_name,
                    event = %cut.event,
                    dropped = ?dropped,
                    "cascade:truncated",
                );
                if let Some((_, last)) = outcomes.last_mut() {
                    last.cascade_dropped = dropped;
                    last.cascade_cut = Some(cut);
                }
                return Ok(false);
            }
            Ok(UnitReply::Stepped(stepped)) => *stepped,
        };
        let SteppedUnit { trait_name: t, event: ev, row, keyed, queued_row, result, own, fanned, directives, settled, judged, memory: delivered, released: woken, works_for, works_row } = stepped;
        memory.count_delivery();
        if let (Some(result), Some((delivery, view))) = (&result, delivered) {
            let remembered = keyed_rows::memory_scope(&t, &row, keyed);
            memory.record_delivery(&remembered, &delivery, view);
            if result.executed {
                memory.record_transition(&remembered, &result.previous_state, &result.new_state);
            }
        }
        let mut extends = !own.is_empty() || !fanned.is_empty();
        if let Some(result) = result {
            let mut released = self.release_mount_after(&t, &row, &ev);
            released.extend(woken);
            extends |= !released.is_empty();
            cascade.queue.extend(released);
            outcomes.push((t.clone(), result.released()));
        }
        // EXEC-QUEUE-4: the settle-pass cap bounds the steps that extend the cascade; a leaf step enqueues nothing.
        if extends {
            cascade.steps += 1;
        }
        let mut own = own;
        RuntimeKernel::share_repaints(memory, &mut own);
        for mut item in own.into_iter().rev() {
            // A same-trait cascade stays on the row that made it (EXEC-STEP-1a), a queued singleton row included.
            if keyed || queued_row {
                item.row = Some(row.clone());
            }
            if item.asker.is_none() {
                item.asker = works_for.clone();
                item.asker_row = works_row.clone();
            }
            cascade.queue.push_front(item);
        }
        cascade.queue.extend(fanned.into_iter().map(|mut item| {
            if item.asker.is_none() {
                item.asker = works_for.clone();
                item.asker_row = works_row.clone();
            }
            item
        }));
        self.kernel().reorder_queue(&mut cascade.queue, directives);
        cascade.drops = RuntimeKernel::row_drops_of((keyed && !judged).then_some((t.as_str(), row.as_str())), settled, outer_eid);
        Ok(true)
    }
}

/// One popped delivery as its step needs it: the row it steps, whether that row is keyed or was queued with the
/// delivery, the dispatch memory's view of it, and the cap the dispatch has reached, if any.
struct UnitStep {
    item: CascadeItem,
    row: String,
    keyed: bool,
    queued_row: bool,
    view: DispatchView,
    at_cap: Option<usize>,
    delivered: usize,
    /// The dispatch stays under its caps for one more delivery after this one, whatever this one queues.
    room: bool,
}

/// The popping dispatch's chain as a step reads it to store a delivery it postpones: its step count and path memory, and
/// the `ROW_INIT` stepped ahead in the same call, which the dispatch has not applied yet.
struct Chain<'a> {
    steps: usize,
    memory: &'a DispatchMemory,
    init: Option<&'a SteppedUnit>,
}

/// What a popping dispatch lends a called unit.
struct RunChain<'a> {
    memory: &'a mut DispatchMemory,
    steps: usize,
    queued: Vec<(String, String)>,
    sender_row: &'a str,
}

/// What stepping one delivery produced, for the dispatch that popped it ([`RuntimeKernel::apply_unit`]).
enum UnitReply {
    /// The called unit's row was refused at `@create`: the refusal for the emitter's listeners.
    Refused(Vec<CascadeItem>),
    /// The listener's `when` guard did not pass, or its `with` failed: the row's quiet check, if keyed, the rows whose
    /// asks settled, and the refusal for the emitter's listeners.
    Blocked { quiet: Option<(String, String)>, settled: Vec<(String, String)>, refused: Vec<CascadeItem> },
    /// The called unit created its row and stepped the row's `ROW_INIT` (`init`) ahead of the delivery (EXEC-SEED-2).
    Initialised { init: Box<Result<UnitReply, UnitFailed>>, then: InitThen },
    /// The dispatch reached its cap at this delivery.
    Cut { cut: crate::process_result::CascadeCut },
    Stepped(Box<SteppedUnit>),
}

/// The delivery after its row's `ROW_INIT`: stepped in the same call ([`RuntimeKernel::steps_on_after_init`]), or put
/// back at the front of the caller's worklist.
enum InitThen {
    Stepped(Box<Result<UnitReply, UnitFailed>>),
    Queued(Box<CascadeItem>),
}

/// A delivery that stepped: its outcome and follow-ups, the queue directives it staged, the rows whose asks
/// it settled, and the delivery and view its path memory records.
struct SteppedUnit {
    trait_name: String,
    event: String,
    row: String,
    keyed: bool,
    queued_row: bool,
    result: Option<ProcessEventResult>,
    own: Vec<CascadeItem>,
    fanned: Vec<CascadeItem>,
    directives: Vec<(String, bool)>,
    settled: Vec<(String, String)>,
    /// The rows this step left quiet were judged, and dropped, by their own process: the call's caller owes no drop.
    judged: bool,
    memory: Option<(Arc<Value>, DispatchView)>,
    /// The deliveries of this chain the instance's state change took back from its postponed ones.
    released: Vec<CascadeItem>,
    /// The viewer the step worked for: the asker its follow-ups carry (EXEC-DIST-9).
    works_for: Option<Arc<str>>,
    /// The row that viewer's own step ran in, carried with the asker (EXEC-DIST-9).
    works_row: Option<Arc<str>>,
}

/// A unit that stopped short, and the delivery to put back at the front of the worklist when it is to run again.
struct UnitFailed {
    fault: Fault,
    requeue: Option<Box<CascadeItem>>,
}

/// One unit of a viewer's dispatch sent to the owner of the row it steps (EXEC-CONC-11, step 4c): the popped delivery
/// as the sender resolved it, and who and when the sender steps for.
pub(crate) struct CalledUnit {
    unit: UnitStep,
    creates: bool,
    chain_steps: usize,
    chain_memory: DispatchMemory,
    /// The keyed rows the sender still has deliveries queued for: none of them is dropped after this step.
    queued: Vec<(String, String)>,
    /// The row a delivery that names none steps in the sender's dispatch.
    sender_row: String,
    /// What the sender steps in: its viewer, host scope, step, seam, identity (EXEC-FIELD-3: the callee steps as its
    /// caller), stamp and locale (P-058 L6).
    context: Arc<viewer_scope::RunContext>,
    /// The call, when the host answers the callee's asks through the caller's flight.
    token: Option<u64>,
    /// What the dispatch has read so far, when the callee is a trait of the sender's own session.
    reads: Option<Reads>,
}

impl CalledUnit {
    pub(crate) fn token(&self) -> Option<u64> {
        self.token
    }

    pub(crate) fn op(&self) -> Option<viewer_scope::OpId> {
        self.context.op()
    }

    pub(crate) fn trait_name(&self) -> &str {
        &self.unit.item.trait_name
    }

    pub(crate) fn event(&self) -> &str {
        &self.unit.item.event
    }

    pub(crate) fn row(&self) -> &str {
        &self.unit.row
    }

    /// The session whose step sent this call: its state is the one the call writes.
    pub(crate) fn session(&self) -> Option<&str> {
        self.context.session()
    }
}

/// A called unit's answer in the making.
#[derive(Default)]
pub(crate) struct CalledOut {
    pub(crate) reply: Option<CalledReply>,
}

/// What a called unit did, and the sender's memory, which went with it.
pub(crate) struct CalledReply {
    reply: Result<UnitReply, UnitFailed>,
    memory: DispatchMemory,
    /// The frames of the rows the callee dropped, for the caller's session to tell its client (EXEC-DIST-7).
    removed: Vec<String>,
    /// The lent reads, as the callee left them.
    reads: Option<Reads>,
}

impl CalledOut {
    /// What the call is answered with once the run has ended, `failed` when it ended in a kernel error.
    pub(crate) fn answer(&mut self, failed: Option<KernelError>) -> Result<CalledReply, KernelError> {
        match (failed, self.reply.take()) {
            (None, Some(reply)) => Ok(reply),
            (None, None) => Err(KernelError::Internal("the called unit ended without a reply".to_string())),
            (Some(error), _) => Err(error),
        }
    }
}

/// A called unit in its callee's run: stepped once, its replay included, its reply kept until the run has ended.
pub(super) struct CalledStage {
    item: Option<CascadeItem>,
    row: String,
    keyed: bool,
    queued_row: bool,
    view: DispatchView,
    at_cap: Option<usize>,
    delivered: usize,
    room: bool,
    creates: bool,
    chain_steps: usize,
    chain_memory: DispatchMemory,
    queued: Vec<(String, String)>,
    sender_row: String,
    /// The unit's reply, kept while the rows its step left quiet are dropped here.
    kept: Option<Result<UnitReply, UnitFailed>>,
    /// The drops the step owes, run by the rows' own process ahead of the reply (EXEC-STEP-1b).
    drops: VecDeque<RowDrop>,
    /// The delivery the call created its row for, stepped after the row's `ROW_INIT`.
    then: Option<CascadeItem>,
    /// The row's `ROW_INIT` reply, kept while the delivery steps.
    init: Option<Box<Result<UnitReply, UnitFailed>>>,
    replied: Arc<orbital_core_base::sync::Mutex<CalledOut>>,
    seam: bool,
    /// Whether the caller lent its reads, which the reply gives back.
    lent: bool,
}

impl CalledStage {
    fn reply(&mut self, turn: &crate::kernel::Turn<'_>, reply: Result<UnitReply, UnitFailed>, removed: Vec<String>) {
        let reads = self.lent.then(|| turn.step_io().lent_reads());
        self.replied.lock().reply = Some(CalledReply { reply, memory: self.chain_memory.lend(), removed, reads });
    }
}

/// The context one unit steps in, fixed when the unit begins from the run's context: what the unit reads of it
/// afterwards never depends on the thread that runs it.
pub(in crate::kernel) struct UnitScope {
    context: Arc<viewer_scope::RunContext>,
}

impl UnitScope {
    fn session(&self) -> Option<&Arc<str>> {
        self.context.session_held()
    }

    fn asker(&self) -> Option<&Arc<str>> {
        self.context.asker()
    }

    fn asker_row(&self) -> Option<&Arc<str>> {
        self.context.asker_row()
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod awaiting_sidecar_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn kernel() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "seed", "typeContractVersion": 1, "orbitals": [{
            "name": "Level",
            "entity": { "name": "World", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Body", "linkedEntity": "World",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }], "transitions": [
                    { "from": "idle", "to": "seen", "event": "GO" }] } }] }] }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn go(kernel: &RuntimeKernel, sidecar: serde_json::Value) -> Result<(), KernelError> {
        let payload = from_json_value(&json!({ "_awaitingInit": sidecar })).unwrap();
        kernel.program_turn().dispatch("Body", None, "GO", payload).map(|_| ())
    }

    fn state(kernel: &RuntimeKernel) -> Option<String> {
        kernel.program_turn().get_state("Body", None).map(|state| state.current_state)
    }

    #[test]
    fn a_seed_payload_whose_awaiting_sidecar_is_malformed_fails_its_dispatch() {
        for sidecar in [json!("Body"), json!([1])] {
            let kernel = kernel();
            let failed = go(&kernel, sidecar);
            assert!(matches!(&failed, Err(KernelError::PayloadInvalid(message)) if message.contains("_awaitingInit")), "{failed:?}");
            assert_ne!(state(&kernel).as_deref(), Some("seen"));
        }
    }

    #[test]
    fn control_a_seed_payload_with_a_list_of_trait_names_steps() {
        let kernel = kernel();
        go(&kernel, json!([])).unwrap();
        assert_eq!(state(&kernel).as_deref(), Some("seen"));
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod fold_call_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    /// A served kernel where `Line` is a keyed row of its own owner, listening to `Desk`.
    fn keyed_rows() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Job",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                { "name": "Line", "linkedEntity": "Job",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WORK" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let sink = Arc::new(crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            native,
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        std::mem::forget(sink);
        std::mem::forget(handles);
        kernel
    }

    fn work() -> EmittedEvent {
        EmittedEvent {
            external: None,
            event: "WORK".into(),
            payload: Some(from_json_value(&json!({ "key": "k1" })).unwrap()),
            source: Some(BusEventSource { orbital: Some("Work".to_string()), ..BusEventSource::from_trait("Desk") }),
        }
    }

    #[test]
    fn a_folds_delivery_that_must_call_another_owner_waits_for_its_reply() {
        let kernel = keyed_rows();
        let outcomes = crate::kernel::page_delivery_tests::deliver_emit(&kernel.program_turn(), &work()).unwrap();
        assert!(outcomes.iter().any(|(name, result)| name == "Line" && result.executed), "{outcomes:?}");
    }

    #[test]
    fn control_a_folds_delivery_nobody_waits_on_is_sent() {
        let kernel = keyed_rows();
        crate::kernel::page_delivery_tests::deliver_emit(&kernel.program_turn().detached(), &work()).unwrap();
    }
}
