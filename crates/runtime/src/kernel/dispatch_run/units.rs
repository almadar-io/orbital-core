//! One unit of a run: a seed's holds and ticks, a step, the cascade and the repaint.

use super::*;

impl RuntimeKernel {
    /// One unit of the run: begin the next seed, or advance the seed in flight by one delivery.
    pub(super) fn unit(&self, run: &mut DispatchRun) -> Result<Flow, Fault> {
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
            isolated,
            ..
        } = run;
        let Some(in_flight) = seed.as_mut() else {
            if plans
                .front()
                .is_some_and(|plan| plan.tick.as_ref().is_some_and(|tick| tick.all_rows))
            {
                self.expand_tick_rows(plans)?;
                return Ok(Flow::More);
            }
            return match plans.pop_front() {
                Some(plan) => {
                    // EXEC-DIST-9: a committed step of a boot-only trait taken from a viewer's session steps its one
                    // program-wide instance, as a native delivery to it does.
                    let program_step = *isolated && self.thread_session().is_some() && self.program_wide(&plan.trait_name);
                    let step_seed = plan.tick.is_none().then(|| (plan.trait_name.clone(), plan.entity_id.clone()));
                    let mut begun = self.begin_seed(plan);
                    if let Some((trait_name, entity_id)) = step_seed {
                        self.record_trace_step(origin.seq, trait_name, entity_id, &begun);
                    }
                    if *isolated {
                        begun.seed_scopes.truncate(1);
                    }
                    begun.program |= program_step;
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
                        *seed = Some(self.begin_program_deliveries(std::mem::take(program_deliveries)));
                        Ok(Flow::More)
                    }
                    None if asker_deliveries.as_ref().is_some_and(|held| !held.groups.is_empty()) => {
                        let Some((asker, items)) = asker_deliveries.as_mut().and_then(|held| held.groups.pop_front()) else {
                            return Ok(Flow::Done);
                        };
                        // EXEC-DIST-9: a reply for a viewer whose session ended is dropped, never stepped from rebuilt defaults.
                        if self.session_ended(&asker) {
                            debug!(asker = %asker, items = items.len(), owner = ?self.owner_index, "asker-group:session-ended");
                            return Ok(Flow::More);
                        }
                        debug!(asker = %asker, items = items.len(), owner = ?self.owner_index, "asker-group:begun");
                        let mut begun = self.begin_announce(None, items);
                        begun.for_asker = Some(asker);
                        *seed = Some(begun);
                        Ok(Flow::More)
                    }
                    None => {
                        let left = self.step.asker_inbox.read().len();
                        if left > 0 {
                            debug!(left, owner = ?self.owner_index, "asker-inbox:left-at-done");
                        }
                        Ok(Flow::Done)
                    }
                },
            };
        };
        let _stamp = self.hold_stamp(in_flight.now);
        let _locale = self.hold_locale(locale.as_deref());
        let committed_from = origin.emits;
        self.hold_origin(origin);
        let _deliver = in_flight.span.clone().entered();
        let viewerless_tick = in_flight.tick.is_some() && self.thread_session().is_none();
        // A program-session deadline row a viewer's step armed fires working for that viewer (EXEC-FIELD-3).
        let tick_asker = in_flight.tick.as_ref().and_then(|tick| tick.asker.clone()).filter(|_| viewerless_tick);
        let asker = if in_flight.program { self.asking_session() } else { tick_asker.clone() };
        let _program = (in_flight.program || *program).then(|| self.enter_program_session());
        let _asker = (in_flight.program || *program || viewerless_tick).then(|| self.enter_asker(asker));
        let _seam = (*program || (viewerless_tick && tick_asker.is_none())).then(|| self.enter_store_seam());
        let _program_step = (in_flight.program || *program || viewerless_tick).then(crate::effects::executor::ProgramStepScope::enter);
        let _for_asker = in_flight.for_asker.as_ref().map(|asker| self.enter_session(asker));
        let stepped = self.step_seed(in_flight, outcomes, *isolated);
        program_deliveries.extend(std::mem::take(&mut *self.step.program_inbox.write()));
        let drained = std::mem::take(&mut *self.step.asker_inbox.write());
        if !drained.is_empty() {
            debug!(drained = drained.len(), owner = ?self.owner_index, stepped_ok = stepped.is_ok(), "asker-inbox:drained");
        }
        for (asker, item) in drained {
            asker_deliveries.get_or_insert_with(|| Box::new(AskerDeliveries { groups: VecDeque::new() })).push(asker, item);
        }
        self.settle_identity(stepped.is_ok());
        self.settle_theme(stepped.is_ok());
        self.settle_locale(stepped.is_ok());
        self.settle_mem(stepped.is_ok());
        self.settle_gpu(stepped.is_ok());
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
        let mut slot = self.step.dispatch_now.write();
        match *slot {
            Some(held) => DispatchStamp {
                slot: None,
                now: held,
            },
            None => {
                *slot = Some(now);
                DispatchStamp {
                    slot: Some(Arc::clone(&self.step.dispatch_now)),
                    now,
                }
            }
        }
    }

    /// The run's viewer locale, held for one unit unless the caller already holds one.
    pub(super) fn hold_locale(&self, locale: Option<&str>) -> Option<LocaleGuard> {
        let mut slot = self.step.dispatch_locale.write();
        match (locale, slot.is_none()) {
            (Some(locale), true) => {
                *slot = Some(locale.to_string());
                Some(LocaleGuard {
                    slot: Arc::clone(&self.step.dispatch_locale),
                })
            }
            _ => None,
        }
    }

    /// Replace the front tick plan that runs over every row by one plan per row of its trait's entity.
    pub(super) fn expand_tick_rows(&self, plans: &mut VecDeque<SeedPlan>) -> Result<(), Fault> {
        let Some(front) = plans.front() else {
            return Ok(());
        };
        let entity_type = self.tick_entity_type(&front.trait_name);
        let listed = self.entity_source.list(&entity_type);
        if self.io.suspended() {
            return Err(Fault::Suspended);
        }
        let rows = listed.map_err(KernelError::Internal)?;
        let Some(plan) = plans.pop_front() else {
            return Ok(());
        };
        let held = plan
            .tick
            .as_ref()
            .map_or(crate::process_result::RUNTIME_SINGLETON, |tick| tick.state_entity.as_str())
            .to_string();
        let rows = self.tick_rows(&plan.trait_name, &held, &rows);
        let tick_name = plan.tick.as_ref().map(|tick| tick.name.clone()).unwrap_or_default();
        let kept: std::collections::HashSet<String> = self
            .send_tick_rows(&plan.trait_name, &tick_name, rows.iter().filter_map(|row| Some((row.state_entity.clone(), row.entity_id.clone()?))).collect())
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
                    state_entity: row.state_entity,
                    ..tick
                }),
                entity_id: row.entity_id,
                program: plan.program,
            });
        }
        Ok(())
    }

    /// The deliveries a viewer's dispatch made to the server's traits, stepped as one seed in the program session.
    fn begin_program_deliveries(&self, deliveries: VecDeque<CascadeItem>) -> SeedRun {
        let mut run = self.begin_announce(None, deliveries);
        run.program = true;
        run
    }

    /// A run of `$MOUNT` deliveries alone, with no seed of its own to step after them.
    fn begin_announce(&self, row: Option<String>, deliveries: VecDeque<CascadeItem>) -> SeedRun {
        let now = self.step.dispatch_now.read().unwrap_or_else(|| self.clock_now());
        let event_name = crate::effects::response::LifecycleEvent::Mount.as_str().to_string();
        let span = tracing::trace_span!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "deliver", event = %event_name);
        SeedRun {
            eid: row.unwrap_or_else(|| crate::process_result::RUNTIME_SINGLETON.to_string()),
            seed_delivery: Arc::new(delivery_record_value(&event_name, &Value::Null, &BusEventSource::default())),
            event_name,
            payload: Arc::new(Value::Null),
            now,
            seed_scopes: Vec::new(),
            visited: DispatchVisits::default(),
            memory: DispatchMemory::default(),
            stage: Stage::Released(Cascade::new(deliveries)),
            tick: None,
            program: false,
            for_asker: None,
            span,
        }
    }

    pub(super) fn begin_seed(&self, plan: SeedPlan) -> SeedRun {
        let now = self.step.dispatch_now.read().unwrap_or_else(|| self.clock_now());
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
        let (payload, awaiting) = take_awaiting_sidecar(payload);
        let released = match awaiting {
            Some(awaiting) => {
                let targets: Vec<&str> = lifecycle_targets.iter().map(String::as_str).collect();
                self.mount.write().sync(awaiting, &targets)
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
        let mut seed_scopes = vec![trait_name.clone()];
        if tick.is_none() && crate::effects::response::LifecycleEvent::parse(&event_name).is_none() {
            seed_scopes.extend(
                self.registry.embed_index
                    .read()
                    .ancestors(&trait_name)
                    .iter()
                    .cloned(),
            );
        }
        let mut memory = DispatchMemory::default();
        if let Some(log) = &log {
            let keyed = self.is_keyed_row(&trait_name, &eid);
            memory.seed(&keyed_rows::memory_scope(&trait_name, &eid, keyed), log);
        }
        let seed_delivery = Arc::new(match &delivery {
            Some(d) => d.value(),
            None => delivery_record_value(&event_name, &payload, &BusEventSource::default()),
        });
        let stage = if released.is_empty() {
            Stage::Scopes {
                idx: 0,
                own: Vec::new(),
                fanned: Vec::new(),
                drops: VecDeque::new(),
                directives: Vec::new(),
            }
        } else {
            Stage::Released(Cascade::new(released.into()))
        };
        let span = tracing::trace_span!(
            target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
            "deliver",
            event = %event_name,
            entity = %eid,
        );
        SeedRun {
            eid,
            event_name,
            payload: Arc::new(payload),
            now,
            seed_scopes,
            seed_delivery,
            visited: DispatchVisits::default(),
            memory,
            stage,
            tick,
            program,
            for_asker: None,
            span,
        }
    }

    pub(super) fn step_seed(
        &self,
        seed: &mut SeedRun,
        outcomes: &mut DispatchOutcomes,
        isolated: bool,
    ) -> Result<Flow, Fault> {
        let isolated = &isolated;
        let SeedRun {
            eid,
            event_name,
            payload,
            seed_scopes,
            seed_delivery,
            visited,
            memory,
            stage,
            tick,
            ..
        } = seed;
        match stage {
            Stage::Released(cascade) => {
                if !self.cascade_unit(eid, cascade, visited, memory, outcomes)? {
                    *stage = Stage::Scopes {
                        idx: 0,
                        own: Vec::new(),
                        fanned: Vec::new(),
                        drops: VecDeque::new(),
                        directives: Vec::new(),
                    };
                }
                Ok(Flow::More)
            }
            Stage::Scopes { idx, own, fanned, drops, directives } => {
                if let Some(drop) = drops.front() {
                    self.run_row_drop(&[own.as_slice(), fanned.as_slice()], &VecDeque::new(), drop)?;
                    drops.pop_front();
                    return Ok(Flow::More);
                }
                let Some(scope) = seed_scopes.get(*idx) else {
                    let queue: VecDeque<CascadeItem> = std::mem::take(own)
                        .into_iter()
                        .chain(std::mem::take(fanned))
                        .collect();
                    let mut queue = queue;
                    self.reorder_queue(&mut queue, std::mem::take(directives));
                    *stage = Stage::Main(Cascade::new(queue));
                    return Ok(Flow::More);
                };
                // EXEC-STEP-1a: a seed naming a keyed row that does not exist yet makes it and runs its INIT first, as a
                // listen delivery to that row would.
                // Decided from the store's recorded answer only: a replayed pass holds state the first pass had not.
                if *idx == 0
                    && tick.is_none()
                    && crate::effects::response::LifecycleEvent::parse(event_name).is_none()
                    && self.is_keyed_row(scope, eid)
                    && self.keyed_row_absent(scope, eid)?
                {
                    self.create_keyed_row(scope, eid)?;
                    let init = CascadeItem {
                        trait_name: scope.clone(),
                        event: keyed_rows::ROW_INIT_EVENT.to_string(),
                        payload: null_payload(),
                        payload_digest: None,
                        delivery: null_payload(),
                        source_payload: null_payload(),
                        listen_guard: None,
                        fans_out: false,
                        repaint: None,
                        completion: false,
                        listen_key: None,
                        row: Some(eid.clone()),
                        asker: None,
                        own: false,
                    };
                    *stage = Stage::Released(Cascade::new(VecDeque::from([init])));
                    return Ok(Flow::More);
                }
                let from = self.current_state_name(scope, Some(eid));
                let frame = self.step_frame(scope, eid);
                if self.io.suspended() {
                    return Err(Fault::Suspended);
                }
                let visit = visited.visit(scope, event_name, &from, payload, &VisitFrame::of(&frame));
                if visited.seen(&visit) {
                    debug!(trait_name = %scope, event = %event_name, from = %from, "seed:visited-skip");
                    *idx += 1;
                    return Ok(Flow::More);
                }
                let remembered = keyed_rows::memory_scope(scope, eid, self.is_keyed_row(scope, eid));
                let view = memory.view(&remembered, seed_delivery);
                self.note_step(scope, memory.delivered(), own.iter().chain(fanned.iter()));
                let ran = match tick {
                    Some(tick) => {
                        self.process_tick_in_dispatch(scope, eid, &tick.state_entity, &tick.name)
                    }
                    None => self.process_event_in_dispatch(
                        scope,
                        Some(eid),
                        event_name,
                        Arc::clone(payload),
                        Some(&view),
                        false,
                    ),
                };
                let result = match ran {
                    Ok(r) => Some(r),
                    Err(Fault::Kernel(KernelError::TraitNotFound(_))) => None,
                    Err(fault) => return Err(fault),
                };
                if let Some(r) = result.as_ref().filter(|r| r.executed && self.thread_session().is_none()) {
                    self.note_deadline_step(scope, &r.state_entity_id, &r.entity_id);
                }
                if let Some(refusal) = self.emit_rejection(scope, result.as_ref()) {
                    return Err(Fault::Kernel(KernelError::PayloadInvalid(refusal)));
                }
                visited.record(visit);
                if result.is_some() && !*isolated {
                    fanned.extend(self.mount.write().release_after(scope, event_name));
                }
                let followups = self.step_followups(
                    scope,
                    event_name,
                    payload,
                    result.as_ref(),
                    seed_scopes,
                    tick.is_none(),
                );
                let directed = self.take_queue_directives();
                if *isolated {
                    self.step.isolated_directives.write().extend(directed);
                } else {
                    own.extend(followups.own);
                    fanned.extend(followups.fanned);
                    directives.extend(directed);
                }
                let mut result = result;
                if let Some(result) = result.as_mut() {
                    result.consumed_emits = followups.consumed_emits;
                }
                if let (Some(result), None) = (&result, tick.as_ref()) {
                    memory.record_delivery(&remembered, seed_delivery, view);
                    if result.executed {
                        memory.record_transition(&remembered, &result.previous_state, &result.new_state);
                    }
                }
                if let Some(result) = result {
                    outcomes.push((scope.clone(), result.released()));
                }
                let quiet = (tick.is_none() && !*isolated && self.is_keyed_row(scope, eid)).then_some((scope.as_str(), eid.as_str()));
                *drops = if *isolated { VecDeque::new() } else { self.row_drops_after(quiet, eid) };
                *idx += 1;
                Ok(Flow::More)
            }
            Stage::Main(cascade) => {
                if self.cascade_unit(eid, cascade, visited, memory, outcomes)? {
                    Ok(Flow::More)
                } else {
                    Ok(Flow::Done)
                }
            }
        }
    }

    /// Shared BFS body: drain `queue`, processing each `(trait, event, payload)`
    /// through `process_event` and fanning out its own emits + declared listeners.
    /// The single owner of cross-trait cascade fan-out — `dispatch` (seeded from the
    /// target trait's own bubble scopes) and `apply_server_response` (seeded from
    /// un-delivered server-emitted events) both build on this, so there is ONE BFS,
    /// not two independently-maintained copies that could drift apart.
    pub(in crate::kernel) fn run_cascade(
        &self,
        eid: &str,
        queue: VecDeque<CascadeItem>,
        visited: &mut DispatchVisits,
        memory: &mut DispatchMemory,
        outcomes: &mut Vec<(String, ProcessEventResult)>,
    ) -> Result<(), KernelError> {
        let mut cascade = Cascade::new(queue);
        loop {
            match self.cascade_unit(
                eid,
                &mut cascade,
                visited,
                memory,
                outcomes,
            ) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(fault) => return Err(fault.into_kernel()),
            }
        }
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
            self.composed_callsite
                .read()
                .get(&child)
                .cloned()
                .unwrap_or_else(|| job.composed_with.clone())
        } else {
            job.composed_with.clone()
        };
        let def = self.registry.trait_definitions.read().get(&child).cloned();
        let lifecycle = def.as_ref().and_then(|def| {
            crate::callsite_capture::repaint_lifecycle_event(
                def,
                &self.current_state_name(&child, Some(eid)),
            )
        });
        let result = match lifecycle {
            Some(event) => match self.process_event_composed(
                &child,
                Some(eid),
                event,
                Arc::new(Value::object(ValueMap::default())),
                None,
                false,
                Some(&composed_with),
            ) {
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
                self.composed_callsite
                    .write()
                    .insert(child.clone().into(), composed_with.clone());
                let authored: Vec<&SExpression> =
                    result.effect_runs.iter().map(|run| &run.effect).collect();
                (
                    job.keep_composed,
                    Some(crate::callsite_capture::embedded_by_effects(def, &authored)),
                )
            }
            _ => (true, None),
        };
        let grandchildren = self
            .capture_children
            .read()
            .get(&child)
            .cloned()
            .unwrap_or_default();
        for name in grandchildren.into_iter().rev().filter(|name| {
            composed_by
                .as_ref()
                .is_none_or(|composed| composed.contains(name))
        }) {
            cascade.queue.push_front(Self::repaint_item(
                name,
                RepaintJob {
                    composed_with: composed_with.clone(),
                    keep_composed,
                    visited: Arc::clone(&job.visited),
                },
            ));
        }
        if let Some(result) = result {
            outcomes.push((child, result.released()));
        }
        Ok(())
    }

    /// Deliver the next item of the worklist. `Ok(true)` when the worklist has more, `Ok(false)` once
    /// it is drained or cut at the cap. A delivery that needs I/O the journal lacks is put back at the
    /// front of the worklist and the unit returns `Fault::Suspended` with nothing committed.
    pub(super) fn cascade_unit(
        &self,
        eid: &str,
        cascade: &mut Cascade,
        visited: &mut DispatchVisits,
        memory: &mut DispatchMemory,
        outcomes: &mut Vec<(String, ProcessEventResult)>,
    ) -> Result<bool, Fault> {
        if let Some(drop) = cascade.drops.front() {
            self.run_row_drop(&[], &cascade.queue, drop)?;
            cascade.drops.pop_front();
            return Ok(true);
        }
        let Some(mut item) = cascade.queue.pop_front() else {
            return Ok(false);
        };
        if !item.own && self.thread_session().is_some() && self.registry.boot_traits.read().contains(&item.trait_name) {
            debug!(trait_name = %item.trait_name, event = %item.event, "fanout:program-session");
            if item.asker.is_none() {
                item.asker = self.thread_session();
            }
            self.step.program_inbox.write().push_back(item);
            return Ok(true);
        }
        // EXEC-DIST-9 (owner ruling 2026-11-25): the program-session step worked for a viewer, so a delivery to a trait
        // with one instance per session steps that viewer's instance. A delivery a viewer's keyed row queued works for that
        // viewer whoever started the step (owner ruling 2026-12-04).
        if self.thread_session().is_none() && self.browser_runs(&item.trait_name) {
            if let Some(asker) = item.asker.clone().or_else(|| self.thread_asker()) {
                debug!(trait_name = %item.trait_name, event = %item.event, asker = %asker, "fanout:asker-session");
                self.step.asker_inbox.write().push_back((asker, item));
                return Ok(true);
            }
            debug!(trait_name = %item.trait_name, event = %item.event, owner = ?self.owner_index, "fanout:no-asker");
        }
        // EXEC-CONC-10: a delivery to an owner this kernel is not is a message to that owner, sent in step order; one a
        // viewer waits on steps here, holding that owner's turn for the unit so no other kernel steps the row meanwhile.
        let mut _owner_turn = None;
        if item.listen_key.is_none() && item.repaint.is_none() {
            // An item with no row of its own steps the run's row, as the cascade below reads it (EXEC-STEP-1a).
            match self.unit_owner(&item.trait_name, Some(item.row.as_deref().unwrap_or(eid))).map_err(Fault::from)? {
                super::owners::UnitOwner::Send(pool, owner) => {
                    tracing::trace!(trait_name = %item.trait_name, row = %item.row.as_deref().unwrap_or(eid), event = %item.event, to = ?owner, from = ?self.owner_index, "owner:send");
                    pool.send(owner, super::owners::OwnerMessage::Deliver(VecDeque::from([item])));
                    return Ok(true);
                }
                super::owners::UnitOwner::Here(turn) => _owner_turn = turn,
            }
        }
        cascade.settle_pass();
        if let Some(job) = item.repaint.clone() {
            self.repaint_unit(eid, cascade, item, job, outcomes)?;
            return Ok(true);
        }
        // A store driver's work is stepped by the store seam, not a mount (EXEC-STORE-4): none of it waits for an INIT.
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let store_seam = crate::kernel::mount_barrier::thread_lineage().is_some_and(|lineage| lineage.store_ask().is_some());
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let store_seam = false;
        if !store_seam {
            let mut mount = self.mount.write();
            if mount.holds(&item) {
                debug!(trait_name = %item.trait_name, event = %item.event, "fanout:held-until-init");
                mount.hold(item);
                return Ok(true);
            }
        }
        if let Some(listen_key) = item.listen_key.clone() {
            // Only a key that names `@user` reads the session identity; reading it may wait on the store, and then the
            // delivery goes back on the queue like a row that is still being created.
            let reads_user = listen_key.expr.any_string(|s| s == "@user" || s.starts_with("@user."));
            let user = if reads_user {
                match self.session_user() {
                    Ok(user) => user,
                    Err(fault) => {
                        cascade.queue.push_front(item);
                        return Err(fault);
                    }
                }
            } else {
                orbital_core_base::value::Value::Null
            };
            match self.resolve_listen_key(&listen_key, &item.source_payload, user) {
                Err(reason) => {
                    if let Some(guard) = &item.listen_guard {
                        let config = match self.listener_config(&item.trait_name) {
                            Ok(config) => config,
                            Err(fault) => {
                                cascade.queue.push_front(item);
                                return Err(fault);
                            }
                        };
                        let initial = self.get_initial_state(&item.trait_name).unwrap_or_default();
                        if !listen_guard_passes(guard, &item.source_payload, &initial, config, &crate::kernel::DispatchView::default()) {
                            debug!(trait_name = %item.trait_name, event = %item.event, "fanout:listen-guard-blocked-before-key");
                            return Ok(true);
                        }
                    }
                    let mut refused = Vec::new();
                    self.refuse_key(&item, &listen_key, &reason, &mut refused)?;
                    cascade.queue.extend(refused);
                    return Ok(true);
                }
                Ok(row) => {
                    match self.unit_owner(&item.trait_name, Some(&row)).map_err(Fault::from)? {
                        super::owners::UnitOwner::Send(pool, owner) => {
                            tracing::trace!(trait_name = %item.trait_name, row = %row, event = %item.event, to = ?owner, from = ?self.owner_index, "owner:send");
                            pool.send(owner, super::owners::OwnerMessage::Deliver(VecDeque::from([item])));
                            return Ok(true);
                        }
                        super::owners::UnitOwner::Here(turn) => {
                            tracing::trace!(trait_name = %item.trait_name, row = %row, event = %item.event, on = ?self.owner_index, "owner:here");
                            _owner_turn = turn
                        }
                    }
                    let missing = self.keyed_instance_missing(&item.trait_name, &row);
                    if missing {
                        if let Err(fault) = self.create_keyed_row(&item.trait_name, &row) {
                            cascade.queue.push_front(item);
                            return Err(fault);
                        }
                        if self.thread_session().is_none() {
                            if let Some(asker) = item.asker.clone().or_else(|| self.thread_asker()) {
                                self.remember_row_asker(&item.trait_name, &row, asker);
                            }
                        }
                    }
                    item.listen_key = None;
                    item.row = Some(row.clone());
                    if missing {
                        let init = CascadeItem {
                            trait_name: item.trait_name.clone(),
                            event: keyed_rows::ROW_INIT_EVENT.to_string(),
                            payload: null_payload(),
                            payload_digest: None,
                            delivery: null_payload(),
                            source_payload: null_payload(),
                            listen_guard: None,
                            fans_out: false,
                            repaint: None,
                            completion: false,
                            listen_key: None,
                            row: Some(row),
                            asker: None,
                            own: false,
                        };
                        cascade.queue.push_front(item);
                        cascade.queue.push_front(init);
                        return Ok(true);
                    }
                }
            }
        }
        let outer_eid = eid;
        let queued_row = item.row.clone();
        // A queued singleton row is an unkeyed edge from a keyed row's emit (EXEC-STEP-1a), never a keyed row.
        let keyed = match item.row.as_deref() {
            Some(row) => row != crate::process_result::RUNTIME_SINGLETON,
            None => self.is_keyed_row(&item.trait_name, eid),
        };
        let eid = queued_row.as_deref().unwrap_or(eid);
        let from = self.current_state_name(&item.trait_name, Some(eid));
        let frame = self.step_frame(&item.trait_name, eid);
        if self.io.suspended() {
            cascade.queue.push_front(item);
            return Err(Fault::Suspended);
        }
        let visit = (!item.completion)
            .then(|| visited.visit_digested(&item.trait_name, &item.event, &from, item.payload_digest(), &VisitFrame::of(&frame)));
        if visit.as_ref().is_some_and(|v| visited.seen(v)) {
            tracing::debug!(trait_name = %item.trait_name, event = %item.event, from = %from, "EXEC-QUEUE-4: delivery skipped, an identical (trait, event, from-state, payload, frame) was already processed in this dispatch");
            if let Some((_, last)) = outcomes.last_mut() {
                last.collapsed.push(crate::process_result::CollapsedVisit {
                    trait_name: item.trait_name.clone(),
                    event: item.event.clone(),
                    payload: std::sync::Arc::clone(&item.payload),
                });
            }
            return Ok(true);
        }
        let view = memory.view(&keyed_rows::memory_scope(&item.trait_name, eid, keyed), &item.delivery);
        if let Some(guard) = &item.listen_guard {
            let config = match self.listener_config(&item.trait_name) {
                Ok(config) => config,
                Err(fault) => {
                    cascade.queue.push_front(item);
                    return Err(fault);
                }
            };
            if !listen_guard_passes(
                guard,
                &item.source_payload,
                &from,
                config,
                &view,
            ) {
                debug!(trait_name = %item.trait_name, event = %item.event, "fanout:listen-guard-blocked");
                let quiet = keyed.then_some((item.trait_name.as_str(), eid));
                cascade.drops = self.row_drops_after(quiet, outer_eid);
                return Ok(true);
            }
        }
        let cap = if memory.delivered() >= CROSS_TRAIT_DISPATCH_CAP { CROSS_TRAIT_DISPATCH_CAP } else { CROSS_TRAIT_CASCADE_CAP };
        if cascade.steps >= CROSS_TRAIT_CASCADE_CAP || memory.delivered() >= CROSS_TRAIT_DISPATCH_CAP {
            let at_cap = match visit {
                Some(v) => v,
                None => visited.visit_digested(&item.trait_name, &item.event, &from, item.payload_digest(), &VisitFrame::of(&frame)),
            };
            visited.record(at_cap);
            let cut = crate::process_result::CascadeCut {
                cap,
                trait_name: item.trait_name.clone(),
                event: item.event.clone(),
            };
            let mut dropped: Vec<String> = Vec::new();
            for name in std::iter::once(item.trait_name).chain(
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
                cap,
                dropped = ?dropped,
                "cascade:truncated",
            );
            if let Some((_, last)) = outcomes.last_mut() {
                last.cascade_dropped = dropped;
                last.cascade_cut = Some(cut);
            }
            return Ok(false);
        }
        self.step.queue_directives.write().clear();
        self.note_step(&item.trait_name, memory.delivered(), cascade.queue.iter());
        // A step of a keyed row a viewer's request opened works for that viewer, whoever started it (EXEC-DIST-9).
        let works_for = if self.thread_session().is_none() {
            item.asker.clone().or_else(|| keyed.then(|| self.row_asker(&item.trait_name, eid)).flatten()).or_else(|| self.thread_asker())
        } else {
            None
        };
        let _works_for = works_for.as_ref().filter(|_| self.thread_asker().is_none()).map(|asker| self.enter_asker(Some(Arc::clone(asker))));
        // A source trait may not exist as a processable trait (e.g. a render-only
        // layout that only emits) — skip its own processing but still fan out.
        let result = match self.process_event_in_dispatch(
            &item.trait_name,
            Some(eid),
            &item.event,
            Arc::clone(&item.payload),
            Some(&view),
            true,
        ) {
            Ok(r) => Some(r),
            Err(Fault::Kernel(KernelError::TraitNotFound(_))) => {
                debug!(trait_name = %item.trait_name, event = %item.event, owner = ?self.owner_index, "delivery:trait-not-found");
                None
            }
            Err(Fault::Suspended) => {
                cascade.queue.push_front(item);
                return Err(Fault::Suspended);
            }
            Err(fault) => {
                debug!(trait_name = %item.trait_name, event = %item.event, owner = ?self.owner_index, "delivery:faulted");
                return Err(fault);
            }
        };
        if let Some(r) = result.as_ref().filter(|r| r.executed && self.thread_session().is_some()) {
            debug!(trait_name = %item.trait_name, event = %item.event, to = %r.new_state, owner = ?self.owner_index, "delivery:stepped-in-session");
        }
        if let Some(r) = result.as_ref().filter(|r| r.executed && self.thread_session().is_none()) {
            debug!(trait_name = %item.trait_name, event = %item.event, to = %r.new_state, item_asker = ?item.asker, thread_asker = ?self.thread_asker(), owner = ?self.owner_index, "delivery:stepped-in-program");
            self.note_deadline_step(&item.trait_name, &r.state_entity_id, &r.entity_id);
        }
        if let Some(refusal) = self.emit_rejection(&item.trait_name, result.as_ref()) {
            return Err(Fault::Kernel(KernelError::PayloadInvalid(refusal)));
        }
        if let Some(r) = result.as_ref().filter(|r| !r.executed) {
            debug!(trait_name = %item.trait_name, row = %eid, event = %item.event, state = %r.previous_state, owner = ?self.owner_index, "delivery:no-transition");
        }
        memory.count_delivery();
        if let Some(v) = visit {
            visited.record(v);
        }
        let CascadeItem {
            trait_name: t,
            event: ev,
            payload: pl,
            delivery,
            fans_out,
            ..
        } = item;

        // Fan out from the trait that just handled this event (source = `t`): the dispatched
        // event itself (unless it is a listener's private trigger), plus any events it emitted.
        let StepFollowups {
            own,
            fanned,
            consumed_emits,
        } = self.step_followups(&t, &ev, &pl, result.as_ref(), &[], fans_out);
        let mut result = result;
        if let Some(result) = result.as_mut() {
            result.consumed_emits = consumed_emits;
        }
        if let Some(result) = &result {
            let remembered = keyed_rows::memory_scope(&t, eid, keyed);
            memory.record_delivery(&remembered, &delivery, view);
            if result.executed {
                memory.record_transition(&remembered, &result.previous_state, &result.new_state);
            }
        }
        let mut extends = !own.is_empty() || !fanned.is_empty();
        if let Some(result) = result {
            let released = self.mount.write().release_after(&t, &ev);
            extends |= !released.is_empty();
            cascade.queue.extend(released);
            outcomes.push((t.clone(), result.released()));
        }
        // EXEC-QUEUE-4: the settle-pass cap bounds the steps that extend the cascade; a leaf step enqueues nothing.
        if extends {
            cascade.steps += 1;
        }
        for mut item in own.into_iter().rev() {
            // A same-trait cascade stays on the row that made it (EXEC-STEP-1a), a queued singleton row included.
            if keyed || queued_row.is_some() {
                item.row = Some(eid.to_string());
            }
            if item.asker.is_none() {
                item.asker = works_for.clone();
            }
            cascade.queue.push_front(item);
        }
        cascade.queue.extend(fanned.into_iter().map(|mut item| {
            if item.asker.is_none() {
                item.asker = works_for.clone();
            }
            item
        }));
        self.apply_queue_directives(&mut cascade.queue);
        cascade.drops = self.row_drops_after(keyed.then_some((t.as_str(), eid)), outer_eid);
        Ok(true)
    }
}
