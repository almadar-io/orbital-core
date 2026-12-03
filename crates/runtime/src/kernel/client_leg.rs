//! The client role: server legs and their residence, seeds, awaiting traits, and folding the server's response.

use super::*;

/// What a mount runs ([`RuntimeKernel::prepare_mount`]): the seeds whose lifecycle event runs here, and the carried rows
/// of the restored traits, which the mount's frames carry back as they were.
#[derive(Debug, Clone, Default)]
pub struct MountPlan {
    pub unseeded: Vec<crate::effects::MountSeed>,
    pub restored_rows: ValueMap,
}

/// A client dispatch begun by [`RuntimeKernel::begin_client_dispatch`]: what its cascade and its leg start from.
pub(crate) struct ClientDispatchBegun {
    trait_name: String,
    eid: String,
    entity_id: Option<String>,
    event: String,
    payload: Value,
    client_id: Option<String>,
    mode: DispatchMode,
    snapshot: Option<TraitSnapshot>,
    seed_row: Value,
}

impl RuntimeKernel {
    pub fn dispatch_with_server_leg(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatch, KernelError> {
        self.turn_here().dispatch_with_server_leg(orbital, trait_name, entity_id, event, payload, client_id)
    }

    fn dispatch_with_server_leg_uncontained(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatch, KernelError> {
        self.turn_here().dispatch_with_server_leg_uncontained(orbital, trait_name, entity_id, event, payload, client_id)
    }

    pub(crate) fn run_client_dispatch_through(&self, begun: &ClientDispatchBegun, kernel_trait: &str) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().run_client_dispatch_through(begun, kernel_trait)
    }

    pub(crate) fn begin_client_dispatch(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatchBegun, KernelError> {
        self.turn_here().begin_client_dispatch(orbital, trait_name, entity_id, event, payload, client_id)
    }

    pub(crate) fn run_client_dispatch(&self, begun: &ClientDispatchBegun) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().run_client_dispatch(begun)
    }

    pub(crate) fn finish_begun_client_dispatch(&self, begun: ClientDispatchBegun, outcomes: &[(String, ProcessEventResult)]) -> ClientDispatch {
        self.turn_here().finish_begun_client_dispatch(begun, outcomes)
    }

    pub fn announce_with_server_leg(
        &self,
        route: &str,
        crumb: Option<&str>,
        client_id: Option<&str>,
    ) -> Result<Option<ClientDispatch>, KernelError> {
        self.turn_here().announce_with_server_leg(route, crumb, client_id)
    }

    pub(super) fn finish_client_dispatch(&self, seed: LegSeed<'_>) -> ClientDispatch {
        self.turn_here().finish_client_dispatch(seed)
    }

    /// The server-backed traits of the client's mount still awaiting their lifecycle event, as the
    /// `_awaitingInit` a leg carries: a client-only trait's INIT never posts, so the host would hold its
    /// deliveries forever (twin of `withMountedSet`, `almadar-runtime/src/evaluation/client-role.ts`).
    pub fn awaiting_init_value(&self) -> Value {
        let defs = self.registry.trait_definitions.read();
        let mut names: Vec<String> = self
            .mount_awaiting()
            .into_iter()
            .filter(|name| {
                defs.get(name.as_str()).is_none_or(|def| {
                    !matches!(self.dispatch_mode_of(def), DispatchMode::HybridClientOnly)
                })
            })
            .collect();
        names.sort();
        Value::Array(names.into_iter().map(Value::string).collect())
    }

    /// The legs posted, since the process started, only because the host owns the state of the trait they reach: the
    /// browser's own run predicted they needed no server (G-CROSS-862, G-CROSS-851).
    pub fn owner_decided_legs(&self) -> usize {
        OWNER_DECIDED_LEGS.load(core::sync::atomic::Ordering::Relaxed)
    }

    fn host_owns(&self, trait_name: &str) -> bool {
        self.trait_dispatch_mode(trait_name) == Some(DispatchMode::PersistedAwaited)
    }

    /// Whether `result` is a step of a server-run trait that a browser-run trait's emit delivered: the host owns its state,
    /// so the host decides it, whatever the browser's copy did.
    fn owner_decides_step(&self, trait_name: &str, result: &ProcessEventResult) -> bool {
        result.executed
            && self.host_owns(trait_name)
            && delivery_emitter(result).is_some_and(|emitter| {
                emitter != trait_name && self.trait_dispatch_mode(&emitter) == Some(DispatchMode::HybridClientOnly)
            })
    }

    fn unheard_deliveries(
        &self,
        trait_name: &str,
        result: &ProcessEventResult,
        outcomes: &[(String, ProcessEventResult)],
    ) -> Vec<UnheardDelivery> {
        self.turn_here().unheard_deliveries(trait_name, result, outcomes)
    }

    fn unheard_leg(
        &self,
        emitter: &str,
        unheard: UnheardDelivery,
        entity_id: Option<&str>,
        client_id: Option<&str>,
    ) -> EventRequest {
        self.turn_here().unheard_leg(emitter, unheard, entity_id, client_id)
    }

    pub fn fold_follow_on_legs(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        client_id: Option<&str>,
        pushed: bool,
        host_left: &[String],
    ) -> Result<Vec<EventRequest>, KernelError> {
        self.turn_here().fold_follow_on_legs(outcomes, client_id, pushed, host_left)
    }

    fn fold_follow_on_legs_in_turn(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        client_id: Option<&str>,
        pushed: bool,
        host_left: &[String],
    ) -> Result<Vec<EventRequest>, KernelError> {
        self.turn_here().fold_follow_on_legs_in_turn(outcomes, client_id, pushed, host_left)
    }

    /// Whether every effect is a data effect on a browser-stored entity (the host's store holds the data).
    /// Where a leg whose own work is the delegated `effects` runs, and whether they mix browser-stored rows with server
    /// work (refused): in the browser only when they reach browser-stored rows alone; a leg with none is posted because
    /// the host decides, and runs where that state is (EXEC-DIST-6, -17).
    pub(super) fn leg_residence<'e>(&self, effects: impl IntoIterator<Item = &'e Effect>) -> (LegResidence, bool) {
        let residence = orbital_core_base::runs_on::Residence::of_entities(
            self.registry.entity_definitions.read().values(),
        );
        let touch = effects
            .into_iter()
            .fold(orbital_core_base::runs_on::LegTouch::NONE, |acc, e| {
                acc.then(orbital_core_base::runs_on::LegTouch::of_effect(
                    e, &residence,
                ))
            });
        let at = if touch.browser_rows && !touch.server_work {
            LegResidence::Browser
        } else {
            LegResidence::Server
        };
        (at, touch.is_mixed())
    }

    pub(super) fn all_browser_data(&self, effects: &[Effect]) -> bool {
        let residence = orbital_core_base::runs_on::Residence::of_entities(
            self.registry.entity_definitions.read().values(),
        );
        effects.iter().all(|e| browser_data_effect(e, &residence))
    }

    /// Each non-local trait a dispatch's local run executed, by its first firing (the web
    /// client kernel's `awaitingEntries`).
    pub(super) fn awaiting_of(
        &self,
        outcomes: &[(String, ProcessEventResult)],
    ) -> Vec<AwaitingTrait> {
        let defs = self.registry.trait_definitions.read();
        let mut out: Vec<AwaitingTrait> = Vec::new();
        for (name, result) in outcomes {
            let Some(event) = result.event.as_ref().filter(|_| result.executed) else {
                continue;
            };
            if out.iter().any(|a| &a.trait_name == name) {
                continue;
            }
            let local = defs.get(name).is_some_and(|def| {
                matches!(self.dispatch_mode_of(def), DispatchMode::HybridClientOnly)
            });
            if local {
                continue;
            }
            out.push(AwaitingTrait {
                trait_name: name.clone(),
                event: event.clone(),
                from: result.previous_state.clone(),
            });
        }
        out
    }

    /// Downcast the configured [`EffectDelegate`] to the concrete
    /// [`ServerLegCollector`] every client-role kernel is configured with
    /// (`KernelConfig.delegate`) and take everything it collected since the
    /// last drain. Empty when no delegate is configured (e.g. a Server-env
    /// kernel, or a Client-env kernel under test with no delegate wired).
    /// Whether an arm of `trait_name` for `event` guards on the viewer (`@user`).
    pub(super) fn guards_read_viewer(&self, trait_name: &str, event: &str) -> bool {
        self.registry
            .trait_definitions
            .read()
            .get(trait_name)
            .is_some_and(|def| {
                def.state_machine.transitions.iter().any(|t| {
                    t.event == event
                        && t.guard.as_ref().is_some_and(|g| {
                            g.any_string(|s| s == "@user" || s.starts_with("@user."))
                        })
                })
            })
    }

    pub(super) fn drain_server_leg_collector(&self) -> (Vec<Effect>, BTreeSet<String>) {
        self.server_leg_collector()
            .map(ServerLegCollector::drain_attributed)
            .unwrap_or_default()
    }

    pub(super) fn server_leg_collector(&self) -> Option<&ServerLegCollector> {
        self.effect_executor
            .delegate()
            .and_then(|d| d.as_any())
            .and_then(|a| a.downcast_ref::<ServerLegCollector>())
    }

    pub fn apply_server_response(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().apply_server_response(response, already_delivered)
    }

    pub fn apply_server_response_with(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
        flight: FoldFlight,
    ) -> Result<(Vec<(String, ProcessEventResult)>, FramesApplied), KernelError> {
        self.turn_here().apply_server_response_with(response, already_delivered, flight)
    }

    pub fn deliver_emit_to_listeners(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().deliver_emit_to_listeners(emitted)
    }

    pub fn deliver_origin_emit_to_listeners(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().deliver_origin_emit_to_listeners(emitted)
    }

    fn deliver_to_listeners(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
        emitter_ran: bool,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.turn_here().deliver_to_listeners(emitted, emitter_ran)
    }

    pub fn prepare_mount(
        &self,
        restored: &std::collections::BTreeSet<String>,
        seeds: &[crate::effects::MountSeed],
        traits: Option<&[TraitFrom]>,
        entity_by_trait: Option<&ValueMap>,
        entity_id: Option<&str>,
    ) -> MountPlan {
        self.turn_here().prepare_mount(restored, seeds, traits, entity_by_trait, entity_id)
    }

    pub fn seed_carried_request(&self, request: &EventRequest) -> Option<String> {
        self.turn_here().seed_carried_request(request)
    }

    pub fn seed_leg(
        &self,
        traits: &[TraitFrom],
        entity_by_trait: Option<&ValueMap>,
        entity_id: Option<&str>,
    ) {
        self.turn_here().seed_leg(traits, entity_by_trait, entity_id)
    }

    /// A stateful host's browser holds only the fields it reads of a frame (EXEC-DIST-8), so of a carried row only those
    /// fold; the fields the host holds alone stay as the session left them. `None` folds the whole row (a stateless host,
    /// whose browser carries all of the state, or a trait the table does not narrow).
    fn browser_held(&self, trait_name: &str, row: &Value) -> Option<Value> {
        if !self.stateful.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let facts = self.browser_facts();
        let read = facts.reads.get(trait_name)?;
        let fields = row.as_object()?;
        Some(Value::Object(
            fields
                .iter()
                .filter(|(field, _)| read.keeps(field.as_str()))
                .map(|(field, value)| (field.clone(), value.clone()))
                .collect(),
        ))
    }

    /// Commit a replayed step's transition from the state it left, in one write, unless another dispatch moved the
    /// trait off the state the step entered (EXEC-QUEUE-11: the moved state stands). Readers never see `from`.
    pub(crate) fn commit_replayed(&self, commit: ProvisionalCommit, new_state: &str, at_millis: i64) {
        let Some(process) = commit.process.as_ref() else { return };
        self.records.write_existing(process.key_ref(), |record| {
            if let Some(held) = record.states.get_state_mut(&commit.trait_name, Some(commit.entity_id.as_str())) {
                if held.current_state == commit.to {
                    *held = commit.from.clone();
                    held.transition_to(new_state, at_millis);
                }
            }
        });
    }

    /// Put a trait whose replayed step ended without its transition back to the state the step left, unless another
    /// dispatch moved it meanwhile.
    pub(crate) fn return_unmoved(&self, commit: &ProvisionalCommit) {
        super::dispatch_run::unmove(&self.records, commit);
    }

    /// The browser's view of `response` (EXEC-DIST-8): the one projection a response takes on its way to a browser. An
    /// emit stays when the browser can use it: a client-run trait (client or optimistic) listens to it, its emitter is
    /// client-run, its contract is `external`, it carries a persist success, or a pattern prop of some `render-ui`
    /// names it. An emit only server traits hear is dropped. A render of a `client` trait is dropped: the browser runs
    /// that trait and paints it itself (EXEC-DIST-4), so a host's paint of it is stale. In-process consumers keep the
    /// full response; call this after [`stamp_emitted_sources`](Self::stamp_emitted_sources).
    pub fn client_view(&self, mut response: EventResponse) -> EventResponse {
        if let Some(delta) = response.frames.as_mut() {
            self.browser_frames(delta);
        }
        self.browser_rows(&mut response);
        if let Some(effects) = response.client_effects_by_trait.as_mut() {
            let defs = self.registry.trait_definitions.read();
            effects.retain(|e| {
                defs.get(&e.trait_name)
                    .is_none_or(|d| self.dispatch_mode_of(d) != DispatchMode::HybridClientOnly)
            });
        }
        if response.emitted_events.is_empty() {
            return response;
        }
        let mut facts: Option<Arc<super::browser_reads::BrowserFacts>> = None;
        let emitted = std::mem::take(&mut response.emitted_events);
        response.emitted_events = emitted
            .into_iter()
            .filter(|e| match self.browser_hears(e) {
                Some(heard) => heard,
                None => facts
                    .get_or_insert_with(|| self.browser_facts())
                    .pattern_events
                    .contains(&e.event),
            })
            .collect();
        response
    }

    /// The fetched rows the browser can use: an entity's rows stay when a browser-run trait fetched them or is bound to
    /// that entity; the rows only server-run traits fetched are the host's, dropped from `data` and from their fetch
    /// results. Rows of an entity with no recorded fetcher stay.
    fn browser_rows(&self, response: &mut EventResponse) {
        if response.fetched_by.is_empty() {
            return;
        }
        let defs = self.registry.trait_definitions.read();
        let client_run = |name: &str| {
            defs.get(name)
                .is_some_and(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
        };
        let bound: HashSet<&str> = defs
            .values()
            .filter(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
            .filter_map(|d| d.linked_entity.as_deref())
            .collect();
        let held: HashSet<String> = response
            .fetched_by
            .iter()
            .filter(|(entity, fetchers)| {
                !bound.contains(entity.as_str()) && !fetchers.iter().any(|t| client_run(t))
            })
            .map(|(entity, _)| entity.clone())
            .collect();
        if held.is_empty() {
            return;
        }
        if let Some(data) = response.data.as_mut() {
            data.retain(|entity, _| !held.contains(entity));
            if data.is_empty() {
                response.data = None;
            }
        }
        for result in response.effect_results.iter_mut().flatten() {
            if result.effect == crate::effects::response::ServerEffectKind::Fetch
                && result
                    .entity_type
                    .as_ref()
                    .is_some_and(|entity| held.contains(entity))
            {
                result.data = None;
            }
        }
    }

    /// `Some(true)` when the browser hears `emitted` by a rule that needs no program scan, `None` when only a pattern
    /// prop could name it.
    pub(super) fn browser_hears(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
    ) -> Option<bool> {
        let Some(source) = emitted.source.as_ref() else {
            return Some(true);
        };
        if source.persist_success == Some(true) {
            return Some(true);
        }
        let Some(emitter) = source.r#trait.as_deref() else {
            return Some(true);
        };
        let defs = self.registry.trait_definitions.read();
        let client_run = |name: &str| {
            defs.get(name)
                .is_some_and(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
        };
        let browser_listener = |name: &str| client_run(name) && !self.program_wide(name);
        let external = defs
            .get(emitter)
            .and_then(|d| d.emits.as_ref())
            .is_some_and(|contracts| {
                contracts.iter().any(|c| {
                    c.event == emitted.event
                        && matches!(
                            c.scope,
                            Some(orbital_core_base::schema::types::EventScope::External)
                        )
                })
            });
        let listeners = self.listener_manager.matching(&emitted.event, source);
        let heard = client_run(emitter)
            || (external && listeners.is_empty())
            || listeners.iter().any(|l| browser_listener(&l.trait_name));
        heard.then_some(true)
    }

    /// The emits of `response` whose emitter is program-wide (mounted only on `boot`, EXEC-DIST-9) and that a client-run
    /// trait listens to: such work belongs to no client, so the host sends them to every browser, which delivers each
    /// to its own listeners. A boot-only trait never runs in a browser, so its listen is not one a browser hears
    /// (EXEC-DIST-8).
    pub fn program_wide_emits(
        &self,
        response: &EventResponse,
    ) -> Vec<orbital_core_base::bus_event::EmittedEvent> {
        let defs = self.registry.trait_definitions.read();
        let browser_run = |name: &str| {
            !self.program_wide(name)
                && defs
                    .get(name)
                    .is_some_and(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
        };
        response
            .emitted_events
            .iter()
            .filter(|emitted| {
                let Some(source) = emitted.source.as_ref() else {
                    return false;
                };
                source
                    .r#trait
                    .as_deref()
                    .is_some_and(|emitter| self.program_wide(emitter))
                    && self
                        .listener_manager
                        .matching(&emitted.event, source)
                        .iter()
                        .any(|l| browser_run(&l.trait_name))
            })
            .cloned()
            .collect()
    }

    /// Whether a browser runs `trait_name`: no browser runs a store driver orbital's trait (EXEC-STORE-4) or a boot-only
    /// program-wide one (EXEC-DIST-9), so a host never pushes their dispatches.
    /// A client-only trait steps only here and an optimistic one commits here first (EXEC-DIST-3): the host's report
    /// of either is the continuation of this client's state only when the host ran it from `now` (EXEC-DIST-4).
    fn committed_here(&self, trait_name: &str) -> bool {
        self.registry
            .trait_definitions
            .read()
            .get(trait_name)
            .is_some_and(|d| {
                matches!(
                    self.dispatch_mode_of(d),
                    DispatchMode::HybridClientOnly | DispatchMode::RuntimeOptimistic
                )
            })
    }

    fn host_ran_from<'r>(trait_name: &str, response: &'r EventResponse) -> Option<&'r str> {
        response
            .transitions
            .iter()
            .flatten()
            .find(|hop| hop.trait_name == trait_name)
            .map(|hop| hop.from.as_str())
    }

    /// The first of the host's steps of `trait_name`, counted among that trait's own, that it ran from `now`: its
    /// report continues from there. A leg carries the state before the client's own step, so a lifecycle step that
    /// moves the trait puts the host's first step before `now` and a later one at it (EXEC-DIST-4).
    fn host_reached(trait_name: &str, now: Option<&str>, response: &EventResponse) -> Option<usize> {
        let mut hops = response
            .transitions
            .iter()
            .flatten()
            .filter(|hop| hop.trait_name == trait_name);
        match now {
            None => hops.next().map(|_| 0),
            Some(now) => hops.position(|hop| hop.from == now),
        }
    }

    /// Whether the host's report of `trait_name` (its state, its paint) continues from `now`: a host answering from its
    /// own copy of every trait (the in-process browser store) reports traits it never ran, and repaints the render it
    /// holds for them against a carried row (EXEC-RENDER-1), which this kernel repaints itself from the folded frames.
    pub(crate) fn host_report_continues(
        &self,
        trait_name: &str,
        now: Option<&str>,
        response: &EventResponse,
    ) -> bool {
        if !self.committed_here(trait_name) {
            return true;
        }
        Self::host_reached(trait_name, now, response).is_some()
    }

    pub fn stale_host_paints(&self, response: &EventResponse) -> HashSet<usize> {
        self.turn_here().stale_host_paints(response)
    }

    /// The response a host sends the tab that asked for a deferred completion (EXEC-QUEUE-10, EXEC-DIST-9): `None` when no
    /// browser runs the completing trait or any trait the completion stepped; else the response, less the program-wide
    /// emits the host already sends to every browser on their own, so a browser hears each once.
    pub fn completion_push(&self, completing: &str, mut response: EventResponse) -> Option<EventResponse> {
        if self.browser_runs(completing) {
            return Some(response);
        }
        let stepped_for_browser = response.transitions.iter().flatten().any(|hop| self.browser_runs(&hop.trait_name));
        if !stepped_for_browser {
            return None;
        }
        let program_wide = self.program_wide_emits(&response);
        response.emitted_events.retain(|emitted| !program_wide.contains(emitted));
        Some(response)
    }

    pub fn browser_runs(&self, trait_name: &str) -> bool {
        !self.program_wide(trait_name)
            && !self
                .orbital_of_trait(trait_name)
                .is_some_and(|orbital| self.io.is_store_driver(&orbital))
    }

    /// The payload a deferred completion's push carries to the browser (EXEC-QUEUE-10): the payload when the completing
    /// trait runs on the client, `Null` (no payload) when it runs on the server.
    pub fn browser_completion_payload(&self, trait_name: &str, payload: &Value) -> Value {
        let server_run = self
            .registry
            .trait_definitions
            .read()
            .get(trait_name)
            .is_some_and(|d| self.dispatch_mode_of(d) == DispatchMode::PersistedAwaited);
        if server_run {
            Value::Null
        } else {
            payload.clone()
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// Dispatch through the SEED trait's declared [`DispatchMode`], collecting
    /// whatever server-only effects (`persist`/`fetch`/`call-service`) the
    /// `EffectExecutor` delegated instead of executing — the `RuntimeEnvironment::
    /// Client` path (`executor.rs` `do_persist`/`do_fetch`/`do_call_service`)
    /// routes those to `self.effect_executor`'s configured [`EffectDelegate`]
    /// (installed from `KernelConfig.delegate` at construction — see
    /// [`RuntimeKernel::new`]), which for every client role is the ONE
    /// [`ServerLegCollector`]. `dispatch_with_server_leg` drains it right after
    /// this call's `dispatch`, so effects from an unrelated concurrent dispatch
    /// on another thread must never land here — see the lock-order note on
    /// [`Self::snapshot_trait`]; this method takes no kernel lock itself besides
    /// what `dispatch`/`process_event` already take internally, so two threads
    /// calling `dispatch_with_server_leg` concurrently race on the SAME
    /// collector and may attribute each other's delegated effects to the wrong
    /// leg — acceptable for now (client-role kernels are driven from one
    /// thread; `kernel_concurrent_dispatch_and_apply_no_deadlock` only proves
    /// the LOCKS never deadlock under concurrency, not per-call attribution).
    ///
    /// `orbital` is carried through for tracing/attribution only (no field on
    /// the wire [`EventRequest`] needs it yet — multiple orbitals sharing one
    /// client kernel is future work).
    pub fn dispatch_with_server_leg(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatch, KernelError> {
        self.contain_dispatch(move || self.dispatch_with_server_leg_uncontained(orbital, trait_name, entity_id, event, payload, client_id))
    }

    fn dispatch_with_server_leg_uncontained(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatch, KernelError> {
        let begin = (orbital.to_string(), trait_name.to_string(), entity_id.map(str::to_string), event.to_string(), client_id.map(str::to_string));
        let begun = self.run_entry(move |kernel| kernel.begin_client_dispatch(&begin.0, &begin.1, begin.2.as_deref(), &begin.3, payload, begin.4.as_deref()))?;
        let through = self
            .dispatch_kernel
            .read()
            .as_ref()
            .filter(|kernel| kernel.trait_name != trait_name && !kernel.mount.iter().any(|name| name == trait_name))
            .map(|kernel| kernel.trait_name.clone());
        let outcomes = match through {
            Some(kernel_trait) => self.run_client_dispatch_through(&begun, &kernel_trait)?,
            None => self.run_client_dispatch(&begun)?,
        };
        self.run_entry(move |kernel| Ok(kernel.finish_begun_client_dispatch(begun, &outcomes)))
    }

    /// A begun client dispatch run by the program's `.lolo` kernel (`dispatchKernel`): KERNEL_DISPATCH to `kernel_trait`
    /// as a message of the program's mailbox, which steps this kernel's traits with `kernel/step "self"`. The dispatch's
    /// outcomes are those steps', never the `.lolo` kernel's own.
    pub(crate) fn run_client_dispatch_through(&self, begun: &ClientDispatchBegun, kernel_trait: &str) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        let mut request = ValueMap::default();
        request.insert("trait".into(), Value::string(begun.trait_name.as_str()));
        request.insert("event".into(), Value::string(begun.event.as_str()));
        request.insert("payload".into(), begun.payload.clone());
        *self.introspect.client_run.lock() = Some(Vec::new());
        let ran = self.dispatch(kernel_trait, None, "KERNEL_DISPATCH", Value::object(request));
        let outcomes = self.introspect.client_run.lock().take().unwrap_or_default();
        ran.map(|_| outcomes)
    }

    /// A client dispatch up to its cascade: the dispatch mode read, the optimistic snapshot taken before
    /// anything commits (DIST-3) and the pre-dispatch row its leg replays from (DIST-2).
    pub(crate) fn begin_client_dispatch(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatchBegun, KernelError> {
        self.admit_entry()?;
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON).to_string();
        let trait_def = self
            .registry
            .trait_definitions
            .read()
            .get(trait_name)
            .cloned()
            .ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))?;
        let mode = self.dispatch_mode_of(&trait_def);
        let snapshot = if matches!(mode, DispatchMode::RuntimeOptimistic) {
            Some(self.snapshot_trait(trait_name, Some(&eid)))
        } else {
            None
        };
        let seed_row = self.snapshot_trait(trait_name, Some(&eid)).entity;
        debug!(
            target: "almadar::kernel",
            orbital = %orbital, trait_name = %trait_name, event = %event, mode = ?mode,
            "dispatch_with_server_leg",
        );
        Ok(ClientDispatchBegun {
            trait_name: trait_name.to_string(),
            eid,
            entity_id: entity_id.map(str::to_string),
            event: event.to_string(),
            payload,
            client_id: client_id.map(str::to_string),
            mode,
            snapshot,
            seed_row,
        })
    }

    /// A begun client dispatch's cascade, run natively in its turn.
    pub(crate) fn run_client_dispatch(&self, begun: &ClientDispatchBegun) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.dispatch(&begun.trait_name, Some(&begun.eid), &begun.event, begun.payload.clone())
    }

    /// A begun client dispatch settled from the outcomes its cascade made: the response, its rerenders and its legs.
    pub(crate) fn finish_begun_client_dispatch(&self, begun: ClientDispatchBegun, outcomes: &[(String, ProcessEventResult)]) -> ClientDispatch {
        let mut response = self.response_for(outcomes, &begun.trait_name, &begun.event);
        response.fold_rerenders(&self.rerender_stale());
        let dispatched = self.finish_client_dispatch(LegSeed {
            trait_name: &begun.trait_name,
            event: &begun.event,
            payload: begun.payload,
            entity_id: begun.entity_id.as_deref(),
            client_id: begun.client_id.as_deref(),
            tick: None,
            mode: begun.mode,
            snapshot: begun.snapshot,
            seed_row: &begun.seed_row,
            outcomes,
            response,
        });
        dispatched
    }

    /// A browser kernel's own `$MOUNT` for `route` ([`Self::announce_browser_run_mount`]) as one client dispatch: the
    /// server work its listeners' cascades reach leaves as its legs, posted before the mount's (EXEC-SEED-7).
    pub fn announce_with_server_leg(
        &self,
        route: &str,
        crumb: Option<&str>,
        client_id: Option<&str>,
    ) -> Result<Option<ClientDispatch>, KernelError> {
        let Some((first, outcomes)) = self.announce_browser_run_mount(route, crumb)? else {
            return Ok(None);
        };
        let event = crate::effects::response::LifecycleEvent::Mount.as_str();
        let mut response = self.response_for(&outcomes, &first, event);
        response.fold_rerenders(&self.rerender_stale());
        Ok(Some(self.finish_client_dispatch(LegSeed {
            trait_name: &first,
            event,
            payload: Value::Null,
            entity_id: None,
            client_id,
            tick: None,
            mode: DispatchMode::HybridClientOnly,
            snapshot: None,
            seed_row: &Value::Null,
            outcomes: &outcomes,
            response,
        })))
    }

    /// Drain the delegated server effects the cascade collected and, for a client-role kernel,
    /// wrap them in the leg that replays `seed.event` on the server. The one body behind
    /// [`Self::dispatch_with_server_leg`] and [`Self::dispatch_tick`].
    pub(super) fn finish_client_dispatch(&self, seed: LegSeed<'_>) -> ClientDispatch {
        let LegSeed {
            trait_name,
            event,
            payload,
            entity_id: raw_entity_id,
            client_id,
            tick,
            mode,
            snapshot,
            seed_row,
            outcomes,
            response,
        } = seed;
        let (drained, mut delegating_traits) = self.drain_server_leg_collector();
        let mut response = response;
        // EXEC-DIST-6: one leg whose own work reaches browser-stored rows and server work refuses the dispatch.
        let mut mixed = false;
        let hybrid = matches!(mode, DispatchMode::HybridClientOnly);
        // EXEC-DIST-2b: only the host knows the viewer, so a step it does not leave to the browser that guards on `@user` is its to decide.
        let viewer_decided = !hybrid
            && self.effect_executor.environment().is_client()
            && self.guards_read_viewer(trait_name, event);
        if viewer_decided {
            delegating_traits.insert(trait_name.to_string());
        }
        let viewer_listeners: Vec<String> = if self.effect_executor.environment().is_client() {
            outcomes
                .iter()
                .filter(|(t, r)| {
                    t != trait_name
                        && r.executed
                        && r.event
                            .as_deref()
                            .is_some_and(|e| self.guards_read_viewer(t, e))
                        && !self
                            .registry
                            .trait_definitions
                            .read()
                            .get(t.as_str())
                            .is_some_and(|def| {
                                matches!(self.dispatch_mode_of(def), DispatchMode::HybridClientOnly)
                            })
                })
                .map(|(t, _)| t.clone())
                .collect()
        } else {
            Vec::new()
        };
        let viewer_decided = viewer_decided || !viewer_listeners.is_empty();
        delegating_traits.extend(viewer_listeners);
        // The browser holds no rows of a host-stored entity, so the options of a relation field are the host's to give:
        // a step of a trait the host reports that paints one is the host's to paint.
        let relation_painters: Vec<String> = if self.effect_executor.environment().is_client() {
            let defs = self.registry.entity_definitions.read();
            let residence = orbital_core_base::runs_on::Residence::of_entities(defs.values());
            outcomes
                .iter()
                .filter(|(t, r)| {
                    r.executed
                        && !self.committed_here(t)
                        && r.effect_results.iter().any(|result| match &result.effect {
                            Effect::RenderUi { content, .. } => super::relations::owes_relation_options(
                                &defs,
                                &r.linked_entity,
                                content,
                                &|entity| !residence.is_client(entity),
                            ),
                            _ => false,
                        })
                })
                .map(|(t, _)| t.clone())
                .collect()
        } else {
            Vec::new()
        };
        let viewer_decided = viewer_decided || !relation_painters.is_empty();
        delegating_traits.extend(relation_painters);
        // A local seed never needs the server for its OWN effects, but the
        // traits its cascade reached (a persistor, a refetching list) may.
        let downstream_needs_server = delegating_traits.iter().any(|t| t != trait_name);
        // A server-run trait's state is the host's: a delivery a browser-run step makes to it is the host's to decide.
        let owner_decides = self.effect_executor.environment().is_client()
            && outcomes
                .iter()
                .any(|(t, r)| self.owner_decides_step(t, r) || !self.unheard_deliveries(t, r, outcomes).is_empty());
        let mut owner_legs = 0usize;

        // The client's mount rides every leg so the host holds a seed
        // for a trait this client has not initialized yet.
        let awaiting = self.awaiting_init_value();
        let with_awaiting = |payload: Value| match payload {
            Value::Object(mut map) => {
                map.insert("_awaitingInit".into(), awaiting.clone());
                Some(Value::Object(map))
            }
            Value::Null => Some(Value::object(ValueMap::from_iter([(
                "_awaitingInit".into(),
                awaiting.clone(),
            )]))),
            other => Some(other),
        };
        let mut server_legs = if self.effect_executor.environment().is_client()
            && (!drained.is_empty() || viewer_decided || owner_decides)
        {
            let only_emits = drained.iter().all(|e| matches!(e, Effect::Emit { .. }));
            if hybrid && !downstream_needs_server && !self.all_browser_data(&drained) && !only_emits
            {
                // A `local` trait's OWN effects should be client-only by construction;
                // a server-only effect the seed itself delegated is a validator bug
                // (§7 declares `local` legal only where nothing needs the server), not
                // something to silently ship as a leg. Report and drop. Data in the
                // browser store is the exception: the host runs that leg against the store, and so is an emit only an
                // orbital the client program leaves out hears (EXEC-DIST-10).
                tracing::error!(
                    trait_name = %trait_name, event = %event, drained = drained.len(),
                    "HybridClientOnly trait delegated server-only effects — dropping the server leg",
                );
                mixed = self.leg_residence(&drained).1;
                Vec::new()
            } else {
                // A trait the browser stepped more than once is carried from its first step: the host replays the
                // cascade from the pre-dispatch state (EXEC-DIST-2), not from where a later step left it.
                let mut traits: Vec<TraitFrom> = Vec::new();
                for (t, r) in outcomes
                    .iter()
                    .filter(|(t, r)| r.executed || t == trait_name)
                {
                    if !traits.iter().any(|c| &c.r#trait == t) {
                        traits.push(TraitFrom {
                            r#trait: t.clone(),
                            from: r.previous_state.clone(),
                            event: r.event.clone(),
                        });
                    }
                }
                let traits = (!traits.is_empty()).then_some(traits);
                let client_only = |name: &str| {
                    self.registry
                        .trait_definitions
                        .read()
                        .get(name)
                        .is_some_and(|def| {
                            matches!(self.dispatch_mode_of(def), DispatchMode::HybridClientOnly)
                        })
                };
                // The steps the host runs in its cascade from `target` (EXEC-DIST-10).
                let rides_leg_of = |target: &str| -> HashSet<String> {
                    let mut rides: HashSet<String> = HashSet::from_iter([target.to_string()]);
                    for (name, ran) in outcomes.iter() {
                        if !ran.executed || client_only(name) {
                            continue;
                        }
                        let emitter = ran
                            .entry
                            .as_ref()
                            .and_then(|entry| DeliveryRecord::from_value(&entry.view.event))
                            .and_then(|d| d.source.r#trait);
                        if emitter.is_some_and(|e| rides.contains(&e)) {
                            rides.insert(name.clone());
                        }
                    }
                    rides
                };
                // The rows the steps riding `target`'s leg start from: the host runs them over what the browser holds.
                let rider_rows = |target: &str| -> ValueMap {
                    let rides = rides_leg_of(target);
                    let mut rows = ValueMap::new();
                    for (name, ran) in outcomes.iter().filter(|(name, ran)| {
                        name != target && ran.executed && rides.contains(name)
                    }) {
                        if rows.contains_key(name.as_str()) {
                            continue;
                        }
                        if let Some(entry) = ran
                            .entry
                            .as_ref()
                            .filter(|entry| !entry.entity_before.is_null())
                        {
                            rows.insert(name.clone().into(), entry.entity_before.to_value());
                        }
                    }
                    rows
                };
                let delivery_leg = |t: &String, r: &ProcessEventResult| -> Option<EventRequest> {
                    let entry = r.entry.as_ref().filter(|_| r.executed)?;
                    let delivered = r.event.clone()?;
                    let delivery = DeliveryRecord::from_value(&entry.view.event);
                    let emitter = delivery.as_ref().and_then(|d| d.source.r#trait.clone());
                    let rides = rides_leg_of(t);
                    Some(EventRequest {
                        event: delivered,
                        tick: tick.map(str::to_string),
                        payload: with_awaiting(Value::clone(&r.payload)),
                        entity_id: raw_entity_id.map(str::to_string),
                        target_trait: Some(t.clone()),
                        client_id: client_id.map(|s| s.to_string()),
                        source_trait: emitter,
                        // The target and the steps the host cascades from it replay there, from the state each
                        // starts in; every other carried trait is held where the client left it, or the host's
                        // state echo would revert it.
                        traits: traits.as_ref().map(|carried| {
                            carried
                                .iter()
                                .map(|c| {
                                    match outcomes.iter().find(|(name, _)| name == &c.r#trait) {
                                        Some((_, ran)) if !rides.contains(&c.r#trait) => TraitFrom {
                                            from: ran.new_state.clone(),
                                            ..c.clone()
                                        },
                                        _ => c.clone(),
                                    }
                                })
                                .collect()
                        }),
                        entity_by_trait: {
                            let mut rows = rider_rows(t);
                            if !entry.entity_before.is_null() {
                                rows.insert(t.clone().into(), entry.entity_before.to_value());
                            }
                            (!rows.is_empty()).then_some(rows)
                        },
                        dispatch_log: dispatch_log_of(self.kernel(), t, entry),
                        delivery,
                        ..Default::default()
                    })
                };
                // The seed replays from its pre-dispatch row and the host cascades the rest itself.
                // A never-written shared frame replays from the view the step read (its defaults), as the
                // stateful leg carries it, so the host's echo of those defaults is not taken for a write.
                let seed_replay = || {
                    let replayed_from = if seed_row.is_null() && self.reads_shared_frame(trait_name)
                    {
                        outcomes
                            .iter()
                            .find(|(t, r)| t == trait_name && r.executed)
                            .and_then(|(_, r)| r.entry.as_ref())
                            .map(|entry| entry.entity_before.to_value())
                            .unwrap_or(Value::Null)
                    } else {
                        seed_row.clone()
                    };
                    let mut rows = rider_rows(trait_name);
                    if !replayed_from.is_null() {
                        rows.insert(trait_name.into(), replayed_from);
                    }
                    let entity_by_trait = (!rows.is_empty()).then_some(rows);
                    EventRequest {
                        event: event.to_string(),
                        tick: tick.map(str::to_string),
                        payload: with_awaiting(payload.clone()),
                        entity_id: raw_entity_id.map(str::to_string),
                        target_trait: Some(trait_name.to_string()),
                        client_id: client_id.map(|s| s.to_string()),
                        source_trait: Some(trait_name.to_string()),
                        traits: traits.clone(),
                        entity_by_trait,
                        ..Default::default()
                    }
                };
                // A delivery the browser did not step carries the browser's copy of its target; the steps the browser
                // ran are carried where it left them.
                let unheard_leg = |t: &str, unheard: UnheardDelivery| -> EventRequest {
                    let mut leg = self.unheard_leg(t, unheard, raw_entity_id, client_id);
                    let target = leg.target_trait.clone();
                    let mut carried: Vec<TraitFrom> = traits
                        .iter()
                        .flatten()
                        .filter(|c| Some(&c.r#trait) != target.as_ref())
                        .map(|c| match outcomes.iter().find(|(name, _)| name == &c.r#trait) {
                            Some((_, ran)) => TraitFrom {
                                from: ran.new_state.clone(),
                                ..c.clone()
                            },
                            None => c.clone(),
                        })
                        .collect();
                    carried.extend(leg.traits.take().into_iter().flatten());
                    leg.traits = (!carried.is_empty()).then_some(carried);
                    leg.tick = tick.map(str::to_string);
                    leg.payload = with_awaiting(leg.payload.take().unwrap_or(Value::Null));
                    leg
                };
                let delegated_by = |name: &str| {
                    outcomes
                        .iter()
                        .filter(|(t, r)| r.executed && t == name)
                        .flat_map(|(_, r)| r.effect_results.iter())
                        .filter(|ran| matches!(ran.outcome, EffectOutcome::Delegated(_)))
                        .map(|ran| &ran.effect)
                        .collect::<Vec<&Effect>>()
                };
                // EXEC-DIST-6, -17: a seed whose own work is browser-stored rows replays against the browser store, which
                // decides no host-owned state, so a host-owned step its emit delivered leaves as its own leg.
                let seed_leg_in_browser = self.leg_residence(delegated_by(trait_name)).0 == LegResidence::Browser;
                let mut legs = if delegating_traits.contains(trait_name) {
                    let mut legs = vec![seed_replay()];
                    // A delivery held for the seed's INIT (EXEC-SEED-2) from a client-only trait is no part of the
                    // host's cascade from this replay: the host never runs that emitter (EXEC-DIST-10). Nor does it run a
                    // client-only listener, so that listener's own server work leaves as its own leg (EXEC-DIST-2).
                    for (t, r) in outcomes.iter().filter(|(t, r)| {
                        let emitter = delivery_emitter(r);
                        (delegating_traits.contains(t)
                            || (self.owner_decides_step(t, r) && (emitter.as_deref() != Some(trait_name) || seed_leg_in_browser)))
                            && r.executed
                            && emitter.is_some_and(|emitter| {
                                emitter != *t
                                    && if client_only(t) {
                                        self.step_owes_host(t, r)
                                    } else {
                                        client_only(&emitter)
                                    }
                            })
                    }) {
                        if let Some(leg) = delivery_leg(t, r) {
                            owner_legs += usize::from(!delegating_traits.contains(t));
                            legs.push(leg);
                        }
                    }
                    for (t, r) in outcomes.iter().filter(|(t, _)| t != trait_name) {
                        if legs.iter().any(|leg| leg.target_trait.as_deref() == Some(t.as_str())) {
                            continue;
                        }
                        for unheard in self.unheard_deliveries(t, r, outcomes) {
                            let leg = unheard_leg(t, unheard);
                            if !legs.iter().any(|posted| same_hop(posted, &leg)) {
                                owner_legs += 1;
                                legs.push(leg);
                            }
                        }
                    }
                    legs
                } else {
                    // The seed's own effects need no server. A server trait the client ran, the seed included, is
                    // posted when it, or a trait its own emits reach later in the cascade, needs the server: the host
                    // then runs the cascade from it (EXEC-DIST-10). A stateful host is carried no states (EXEC-DIST-2),
                    // so a seed posted only through its listener's leg would never move on the host.
                    let steps: Vec<(&String, &ProcessEventResult, Option<String>)> = outcomes
                        .iter()
                        .filter(|(_, r)| r.executed && r.entry.is_some())
                        .map(|(t, r)| {
                            let emitter = r
                                .entry
                                .as_ref()
                                .and_then(|entry| DeliveryRecord::from_value(&entry.view.event))
                                .and_then(|d| d.source.r#trait);
                            (t, r, emitter)
                        })
                        .collect();
                    let chain: Vec<(&str, Option<&str>)> = steps
                        .iter()
                        .map(|(t, _, emitter)| (t.as_str(), emitter.as_deref()))
                        .collect();
                    let unheard_at: Vec<Vec<UnheardDelivery>> =
                        steps.iter().map(|(t, r, _)| self.unheard_deliveries(t, r, outcomes)).collect();
                    let owner_at: Vec<bool> =
                        steps.iter().map(|(t, r, _)| self.owner_decides_step(t, r)).collect();
                    let reached_before = |from: usize| {
                        chain_needs_server(&chain, from, |j| delegating_traits.contains(chain[j].0))
                    };
                    let reaches_server = |from: usize| {
                        chain_needs_server(&chain, from, |j| {
                            delegating_traits.contains(chain[j].0) || owner_at[j] || !unheard_at[j].is_empty()
                        })
                    };
                    let mut covered: HashSet<&str> = HashSet::new();
                    let mut legs = Vec::new();
                    // A seed with no arm still acts as its listeners' source (EXEC-SEED-3): when that cascade reaches the
                    // server, the host replays the seed and routes it to every listener; posting only the first
                    // listener's step would leave the others unreached (G-ORB-676).
                    let seed_ran = steps.iter().any(|(t, _, emitter)| *t == trait_name && emitter.is_none());
                    if !seed_ran
                        && !client_only(trait_name)
                        && steps.iter().enumerate().any(|(i, (_, _, emitter))| {
                            emitter.as_deref() == Some(trait_name) && reaches_server(i)
                        })
                    {
                        covered.insert(trait_name);
                        legs.push(seed_replay());
                    }
                    for (i, (t, r, emitter)) in steps.iter().enumerate() {
                        let emitter_covered =
                            emitter.as_deref().is_some_and(|e| covered.contains(e));
                        if emitter_covered && !client_only(t) {
                            covered.insert(t.as_str());
                            continue;
                        }
                        // A client-only step is posted only for its own server work (a delegated effect, or an emit
                        // only a server-only orbital hears, EXEC-DIST-2); the host runs no copy of it, even from a
                        // covered emitter's leg (EXEC-DIST-10).
                        let own_server_work = self.step_owes_host(t, r);
                        if emitter.is_none()
                            && *t == trait_name
                            && !client_only(t)
                            && reaches_server(i)
                        {
                            covered.insert(t.as_str());
                            owner_legs += usize::from(!reached_before(i));
                            legs.push(seed_replay());
                            continue;
                        }
                        if emitter.is_none()
                            || (client_only(t) && !own_server_work)
                            || !reaches_server(i)
                        {
                            continue;
                        }
                        covered.insert(t.as_str());
                        if let Some(leg) = delivery_leg(t, r) {
                            owner_legs += usize::from(!reached_before(i));
                            legs.push(leg);
                        }
                    }
                    for (i, (t, _, _)) in steps.iter().enumerate() {
                        if covered.contains(t.as_str()) {
                            continue;
                        }
                        for unheard in unheard_at[i].iter().cloned() {
                            let leg = unheard_leg(t, unheard);
                            if !legs.iter().any(|posted| same_hop(posted, &leg)) {
                                owner_legs += 1;
                                legs.push(leg);
                            }
                        }
                    }
                    legs
                };
                // EXEC-DIST-6: each leg runs where its own work is: its target's delegated effects and those of the steps
                // the host cascades from it that post no leg of their own.
                let posted: Vec<String> = legs.iter().filter_map(|leg| leg.target_trait.clone()).collect();
                for leg in &mut legs {
                    let target = leg.target_trait.clone().unwrap_or_else(|| trait_name.to_string());
                    let work: Vec<&Effect> = rides_leg_of(&target)
                        .into_iter()
                        .filter(|t| *t == target || !posted.contains(t))
                        .flat_map(|t| delegated_by(&t))
                        .collect();
                    let (at, mixes) = self.leg_residence(work);
                    leg.residence = Some(at);
                    mixed |= mixes;
                }
                legs
            }
        } else {
            Vec::new()
        };
        if mixed {
            response.success = false;
            response.error = Some(format!(
                "residence: one dispatch of {trait_name} on {event} reaches browser-stored data and server data; split it with an emit and a listen"
            ));
            server_legs.clear();
        }
        if !server_legs.is_empty() {
            OWNER_DECIDED_LEGS.fetch_add(owner_legs, core::sync::atomic::Ordering::Relaxed);
        }

        // The host holds the circuit state but not a client-side write into a `[shared]` frame: the leg carries the
        // frame the host replays the event from (G-CROSS-260).
        let shared_frame = self
            .reads_shared_frame(trait_name)
            .then(|| {
                outcomes
                    .iter()
                    .find(|(t, r)| t == trait_name && r.executed)
                    .and_then(|(_, r)| r.entry.as_ref())
                    .map(|entry| entry.entity_before.to_value())
                    .filter(|row| !row.is_null())
            })
            .flatten();
        let stateful_leg =
            (server_legs.is_empty() && !hybrid && self.effect_executor.environment().is_client())
                .then(|| StatefulLeg {
                    leg: EventRequest {
                        event: event.to_string(),
                        payload: with_awaiting(payload.clone()),
                        entity_id: raw_entity_id.map(str::to_string),
                        target_trait: Some(trait_name.to_string()),
                        client_id: client_id.map(str::to_string),
                        source_trait: Some(trait_name.to_string()),
                        entity_by_trait: shared_frame
                            .map(|row| ValueMap::from_iter([(trait_name.into(), row)])),
                        ..Default::default()
                    },
                    awaiting: if tick.is_some() {
                        Vec::new()
                    } else {
                        self.awaiting_of(outcomes)
                    },
                });
        let awaiting = if tick.is_some() || server_legs.is_empty() {
            Vec::new()
        } else {
            self.awaiting_of(outcomes)
        };
        ClientDispatch {
            response,
            server_legs,
            outcomes: outcomes.to_vec(),
            seed: (trait_name.to_string(), event.to_string()),
            mode,
            snapshot,
            awaiting,
            stateful_leg,
        }
    }

    /// The deliveries the browser-run step `result` of `trait_name` emitted to server-run traits that the browser did not
    /// step (its copy had no arm, or a guard read it): the host owns their state, so they are the host's to decide.
    /// A keyed edge and a delivery held for its listener's lifecycle step (EXEC-SEED-2) stay the browser's.
    fn unheard_deliveries(
        &self,
        trait_name: &str,
        result: &ProcessEventResult,
        outcomes: &[(String, ProcessEventResult)],
    ) -> Vec<UnheardDelivery> {
        if !result.executed || self.trait_dispatch_mode(trait_name) != Some(DispatchMode::HybridClientOnly) {
            return Vec::new();
        }
        let source = self.emit_source_on(trait_name, &result.entity_id);
        let mut unheard: Vec<UnheardDelivery> = Vec::new();
        for effect in result.effect_results.iter().filter(|effect| !effect.is_failed()) {
            let Effect::Emit { event, payload } = &effect.effect else {
                continue;
            };
            for listener in self.local_only(self.listener_manager.matching(event, &source)) {
                let stepped = outcomes.iter().any(|(name, ran)| {
                    *name == listener.trait_name
                        && ran.executed
                        && ran.event.as_deref() == Some(listener.triggers.as_str())
                        && delivery_emitter(ran).as_deref() == Some(trait_name)
                });
                let held = self.mount_awaits(&listener.trait_name);
                let repeated = unheard.iter().any(|seen| {
                    seen.listener.trait_name == listener.trait_name && seen.listener.triggers == listener.triggers
                });
                if listener.key.is_none() && self.host_owns(&listener.trait_name) && !stepped && !held && !repeated {
                    unheard.push(UnheardDelivery {
                        listener,
                        event: event.clone(),
                        payload: payload.clone(),
                        source: source.clone(),
                    });
                }
            }
        }
        unheard
    }

    /// The leg that hands `unheard`, emitted by `emitter`, to the host: its mapped payload, and the browser's copy of
    /// the target, which a host that holds the state ignores.
    fn unheard_leg(
        &self,
        emitter: &str,
        unheard: UnheardDelivery,
        entity_id: Option<&str>,
        client_id: Option<&str>,
    ) -> EventRequest {
        let UnheardDelivery { listener, event, payload, source } = unheard;
        let mapped = match listener.payload_mapping.as_deref() {
            Some(mapping) => envelope::mapped_listen_payload(
                &Evaluator::new(),
                &BindingContextBuilder::new().payload(payload.clone()).now(self.entry_ms() as f64).build(),
                Some(mapping),
                &payload,
            ),
            None => payload.clone(),
        };
        let held = self.snapshot_trait(&listener.trait_name, entity_id);
        EventRequest {
            event: listener.triggers.clone(),
            payload: (!mapped.is_null()).then_some(mapped),
            entity_id: entity_id.map(str::to_string),
            target_trait: Some(listener.trait_name.clone()),
            client_id: client_id.map(str::to_string),
            source_trait: Some(emitter.to_string()),
            traits: (!held.state.is_empty()).then(|| {
                vec![TraitFrom {
                    r#trait: listener.trait_name.clone(),
                    from: held.state.clone(),
                    event: Some(listener.triggers.clone()),
                }]
            }),
            entity_by_trait: (!held.entity.is_null())
                .then(|| ValueMap::from_iter([(listener.trait_name.clone().into(), held.entity.clone())])),
            delivery: DeliveryRecord::from_value(&delivery_record_value(&event, &payload, &source)),
            ..Default::default()
        }
    }

    /// The legs a fold's own arms owe the host, one per trait whose arm delegated an effect: a trait
    /// continuing its own unconsumed emit, one whose delegated data lives in the browser store, or a
    /// listener whose emitter ran in this fold and posts no leg (EXEC-DIST-10). Any other listener's server
    /// work is the host's own cascade (it ran the emitter, or the emitter's own leg fans out there), so it is
    /// dropped. Drains the collector, so the fold's effects never ride a later dispatch.
    /// `pushed`: the outcomes are the listeners of an emit pushed to this client as a live message. The host did not
    /// run them in this client's session (that is why the message was pushed), so a listener of that emit posts the
    /// server work its step reaches.
    pub fn fold_follow_on_legs(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        client_id: Option<&str>,
        pushed: bool,
        host_left: &[String],
    ) -> Result<Vec<EventRequest>, KernelError> {
        let (outcomes, client_id, host_left) = (outcomes.to_vec(), client_id.map(str::to_string), host_left.to_vec());
        self.run_entry(move |kernel| kernel.fold_follow_on_legs_in_turn(&outcomes, client_id.as_deref(), pushed, &host_left))
    }

    fn fold_follow_on_legs_in_turn(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        client_id: Option<&str>,
        pushed: bool,
        host_left: &[String],
    ) -> Result<Vec<EventRequest>, KernelError> {
        self.admit_entry()?;
        let _ = self.drain_server_leg_collector();
        let residence = orbital_core_base::runs_on::Residence::of_entities(
            self.registry.entity_definitions.read().values(),
        );
        let delegates = |result: &ProcessEventResult| {
            result.executed
                && result
                    .effect_results
                    .iter()
                    .any(|r| matches!(r.outcome, EffectOutcome::Delegated(_)))
        };
        let ran_client_side: HashSet<&str> = outcomes
            .iter()
            .filter(|(_, result)| result.executed && !delegates(result))
            .map(|(trait_name, _)| trait_name.as_str())
            .collect();
        let steps: Vec<(
            &String,
            &ProcessEventResult,
            &DeliveryEntry,
            Option<DeliveryRecord>,
        )> = outcomes
            .iter()
            .filter_map(|(trait_name, result)| {
                let entry = result.entry.as_ref().filter(|_| result.executed)?;
                Some((
                    trait_name,
                    result,
                    entry,
                    DeliveryRecord::from_value(&entry.view.event),
                ))
            })
            .collect();
        let chain: Vec<(&str, Option<&str>)> = steps
            .iter()
            .map(|(t, _, _, delivery)| {
                (
                    t.as_str(),
                    delivery.as_ref().and_then(|d| d.source.r#trait.as_deref()),
                )
            })
            .collect();
        let client_only = |name: &str| {
            self.registry
                .trait_definitions
                .read()
                .get(name)
                .is_some_and(|def| {
                    matches!(self.dispatch_mode_of(def), DispatchMode::HybridClientOnly)
                })
        };
        let unheard_at: Vec<Vec<UnheardDelivery>> =
            steps.iter().map(|(t, r, _, _)| self.unheard_deliveries(t, r, outcomes)).collect();
        let owner_at: Vec<bool> = steps.iter().map(|(t, r, _, _)| self.owner_decides_step(t, r)).collect();
        let mut owner_legs = 0usize;
        // A server trait a client-run step reaches is the leg when it or a step its emits reach later needs the server;
        // the steps of its cascade are the host's from it, never legs of their own (EXEC-DIST-10).
        let mut covered: HashSet<&str> = HashSet::new();
        let mut legs = Vec::new();
        for (i, (trait_name, result, entry, delivery)) in steps.iter().enumerate() {
            let delegated: Vec<&Effect> = result
                .effect_results
                .iter()
                .filter(|r| matches!(r.outcome, EffectOutcome::Delegated(_)))
                .map(|r| &r.effect)
                .collect();
            let emitter = chain[i].1;
            let browser_data = !delegated.is_empty()
                && delegated.iter().all(|e| browser_data_effect(e, &residence));
            let posts = if browser_data {
                true
            } else if emitter.is_some_and(|e| covered.contains(e)) && !client_only(trait_name) {
                covered.insert(trait_name.as_str());
                false
            } else if emitter == Some(trait_name.as_str()) {
                self.step_owes_host(trait_name, result)
            } else if emitter.is_some_and(|e| ran_client_side.contains(e)) {
                let before = self.step_owes_host(trait_name, result)
                    || (!client_only(trait_name)
                        && chain_needs_server(&chain, i, |j| self.step_owes_host(steps[j].0, steps[j].1)));
                let owned = !client_only(trait_name)
                    && chain_needs_server(&chain, i, |j| owner_at[j] || !unheard_at[j].is_empty());
                owner_legs += usize::from(!before && owned);
                before || owned
            } else if client_only(trait_name) {
                // The host leaves a browser-run listener to the browser (EXEC-ENDPOINT-3a): its server work is the browser's to post.
                self.step_owes_host(trait_name, result)
            } else if (pushed || host_left.iter().any(|t| t == *trait_name))
                && !emitter.is_some_and(|e| chain.iter().any(|(t, _)| *t == e))
            {
                // The host keeps its own copy of a trait that commits here first: the step is posted so that copy follows.
                self.committed_here(trait_name) || self.step_owes_host(trait_name, result)
            } else {
                false
            };
            let Some(event) = result.event.clone().filter(|_| posts) else {
                continue;
            };
            covered.insert(trait_name.as_str());
            legs.push(EventRequest {
                event: event.clone(),
                payload: (!result.payload.is_null()).then(|| Value::clone(&result.payload)),
                target_trait: Some(trait_name.to_string()),
                source_trait: Some(emitter.unwrap_or(trait_name).to_string()),
                client_id: client_id.map(str::to_string),
                traits: Some(vec![TraitFrom {
                    r#trait: trait_name.to_string(),
                    from: result.previous_state.clone(),
                    event: Some(event),
                }]),
                entity_by_trait: (!entry.entity_before.is_null()).then(|| {
                    ValueMap::from_iter([(
                        trait_name.to_string().into(),
                        entry.entity_before.to_value(),
                    )])
                }),
                delivery: delivery.clone(),
                dispatch_log: dispatch_log_of(self.kernel(), trait_name, entry),
                ..Default::default()
            });
        }
        for (i, (trait_name, _, _, _)) in steps.iter().enumerate() {
            if covered.contains(trait_name.as_str()) {
                continue;
            }
            for unheard in unheard_at[i].iter().cloned() {
                let leg = self.unheard_leg(trait_name, unheard, None, client_id);
                if !legs.iter().any(|posted| same_hop(posted, &leg)) {
                    owner_legs += 1;
                    legs.push(leg);
                }
            }
        }
        OWNER_DECIDED_LEGS.fetch_add(owner_legs, core::sync::atomic::Ordering::Relaxed);
        Ok(legs)
    }

    /// Fold a server [`EventResponse`] into this kernel: `data`/`entity_by_trait`
    /// merge into the entity source (server wins), `states{}` write through as a
    /// RECONCILE (no guard evaluation — the server already decided the
    /// transition fired), and every `emitted_events` entry NOT in
    /// `already_delivered` fans out through the SAME cascade [`Self::dispatch`]
    /// uses (`run_cascade`) — the Rust twin of `useTraitStateMachine.ts`'s
    /// `stampLocallyDeliveredEchoes`, so a live-push echo of an event this
    /// client already realized locally doesn't re-run it.
    ///
    /// An emit whose source trait has an arm for it from its reconciled state and
    /// that the host did not already run (`source.dispatched`) is delivered to that
    /// trait first; its listeners fan out from that delivery.
    ///
    /// `already_delivered` filters only those reported emits (EXEC-DIST-10): a step the fold runs is a new
    /// delivery even when its pair matches one the dispatch delivered, and the visit key bounds its cycles.
    pub fn apply_server_response(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.apply_server_response_with(response, already_delivered, FoldFlight::Every)
            .map(|(outcomes, _)| outcomes)
    }

    /// [`Self::apply_server_response`], also reporting what the response's frame delta did to this kernel's frames;
    /// `flight` is the flight it answers, whose predictions it closes (EXEC-DIST-7a).
    pub fn apply_server_response_with(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
        flight: FoldFlight,
    ) -> Result<(Vec<(String, ProcessEventResult)>, FramesApplied), KernelError> {
        let misfit = response
            .data
            .iter()
            .flatten()
            .find_map(|(entity_type, rows)| {
                let keyed: Vec<std::borrow::Cow<'_, Value>> = rows.iter().map(keyed_row).collect();
                self.rows_misfit(entity_type, keyed.iter().map(|row| row.as_ref()))
            });
        if let Some(misfit) = misfit {
            return Err(KernelError::InvalidResponse(misfit));
        }
        if let Some(data) = &response.data {
            for (entity_type, rows) in data {
                for row in rows {
                    let id = wire_row_id(row);
                    self.entity_source
                        .write(entity_type, &id, row)
                        .map_err(KernelError::Internal)?;
                }
                self.rows.note_write(entity_type);
            }
        }
        for written in response.effect_results.iter().flatten() {
            if written.effect == crate::effects::response::ServerEffectKind::Persist
                && written.success
            {
                match &written.entity_type {
                    Some(entity_type) => {
                        // The host's write replaces the browser's copy of rows it already holds, so a later local fetch is not stale.
                        let written_row = written.data.as_ref().and_then(|row| {
                            row.as_object()
                                .and_then(|o| o.get("id"))
                                .and_then(Value::as_str)
                                .map(|id| (id.to_string(), row))
                        });
                        if let Some((id, row)) = written_row {
                            let held = self
                                .entity_source
                                .find(entity_type, &id)
                                .map_err(KernelError::Internal)?
                                .is_some()
                                || !self
                                    .entity_source
                                    .list(entity_type)
                                    .map_err(KernelError::Internal)?
                                    .is_empty();
                            if held {
                                self.entity_source
                                    .write(entity_type, &id, row)
                                    .map_err(KernelError::Internal)?;
                            }
                        }
                        self.rows.note_write(entity_type)
                    }
                    None => {
                        for entity_type in written
                            .data
                            .as_ref()
                            .and_then(|summary| summary.get_path("operations"))
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|op| {
                                op.get_path("entityType")?.as_str().map(str::to_string)
                            })
                        {
                            self.rows.note_write(&entity_type);
                        }
                    }
                }
            }
        }

        // The host's paint of a slot is newer than the kernel's own render of it, unless the client stepped that trait past it.
        let stale = self.stale_host_paints(response);
        {
            let mut renders = self.renders.write();
            for (_, painted) in response
                .client_effects_by_trait
                .iter()
                .flatten()
                .enumerate()
                .filter(|(index, _)| !stale.contains(index))
            {
                if let orbital_core_base::client_effect::ClientEffect::RenderUi { slot, config } =
                    &painted.effect
                {
                    self.with_render_viewer(|viewer| renders.host_painted(viewer, &painted.trait_name, slot, config.as_ref()));
                }
            }
        }

        let client_only: HashSet<String> = {
            let defs: Vec<Arc<TraitDefinition>> = self
                .registry
                .trait_definitions
                .read()
                .values()
                .cloned()
                .collect();
            defs.iter()
                .filter(|d| self.dispatch_mode_of(d) == DispatchMode::HybridClientOnly)
                .map(|d| d.name.clone())
                .collect()
        };

        let frames_applied = {
            // A snapshot that lists no steps is the session's record as the host holds it (a frames-since answer).
            let record = response.frames.as_ref().is_some_and(|delta| delta.is_snapshot()) && response.transitions.is_none();
            let kept_here = |t: &str| {
                let now = self.with_held_state(t, RUNTIME_SINGLETON, |s| s.current_state.clone());
                client_only.contains(t)
                    || (!record && !self.host_report_continues(t, now.as_deref(), response))
            };
            self.apply_server_frames(response.frames.as_ref(), &kept_here, flight)?
        };

        // A host that numbers its record's epoch sends its own traits' states as `state` ops in version order
        // (EXEC-DIST-4); `states` then speaks only for the traits this client commits itself.
        let versioned = self.inbound_views.versioned();
        // A state adopted here is no prediction: it is acknowledged over every open one (EXEC-DIST-7a).
        let track = self.inbound_views.tracking();
        let mut adopted = super::view_record::client_fold::Moved::new();
        {
            let now_ms = self.entry_ms();
            for (trait_name, state_name) in &response.states {
                if versioned && !self.committed_here(trait_name) {
                    continue;
                }
                let frame_id = frames_applied.ids.get(&self.trait_frame_key(trait_name));
                let row = frame_id.map_or(RUNTIME_SINGLETON, String::as_str);
                let now = self.with_held_state(trait_name, row, |s| s.current_state.clone());
                if !self.host_report_continues(trait_name, now.as_deref(), response) {
                    continue;
                }
                // A step that owed the host nothing ran here; a host that did not run the trait reports its own copy.
                if now.is_some()
                    && response.transitions.is_some()
                    && RuntimeKernel::host_ran_from(trait_name, response).is_none()
                {
                    continue;
                }
                let _ = self.create_instance_then(trait_name, row, now_ms, |state| {
                    if track && state.current_state != *state_name {
                        adopted.insert(
                            super::view_record::state_instance(trait_name, row),
                            (state.current_state.clone(), state_name.clone()),
                        );
                    }
                    state.transition_to(state_name, now_ms);
                });
            }
        }
        if !adopted.is_empty() {
            self.note_moved(adopted);
        }

        let mut visited = DispatchVisits::default();
        let mut fanned: Vec<CascadeItem> = Vec::new();
        let mut host_left: Vec<String> = Vec::new();
        for ev in &response.emitted_events {
            let source = ev.source.clone().unwrap_or_default();
            let source_trait = source.r#trait.clone().unwrap_or_default();
            if already_delivered.contains(&(source_trait.clone(), ev.event.clone())) {
                continue;
            }
            let payload = ev.payload.clone().unwrap_or(Value::Null);
            let host_ran = source.dispatched == Some(true);
            if !host_ran
                && self.trait_handles(
                    &source_trait,
                    &self.current_state_name(&source_trait, Some(RUNTIME_SINGLETON)),
                    &ev.event,
                )
            {
                let payload = Arc::new(payload);
                fanned.push(CascadeItem {
                    trait_name: source_trait.clone(),
                    event: ev.event.clone(),
                    delivery: Arc::new(delivery_record_value(&ev.event, &payload, &source)),
                    source_payload: Arc::clone(&payload),
                    payload,
                    payload_digest: None,
                    listen_guard: None,
                    fans_out: true,
                    repaint: None,
                    completion: false,
                    listen_key: None,
                    row: None,
                });
                continue;
            }
            let before = fanned.len();
            self.collect_listener_targets(
                &source,
                &source_trait,
                &ev.event,
                &payload,
                &[],
                &mut fanned,
            );
            // The host's own fan-out already ran this emit's listeners (their rows and renders are in
            // this response); a client-only listener is the exception, its host run being dropped, and so is a listener
            // the client keeps its own copy of that the host's step list shows it did not run (its copy had no arm
            // for it); a response with no step list is no evidence against the stamp.
            if host_ran
                && self
                    .host_fans_out
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                let mut reached = fanned.split_off(before);
                reached.retain(|item| {
                    if client_only.contains(&item.trait_name) {
                        return true;
                    }
                    let unrun = self.committed_here(&item.trait_name)
                        && response.transitions.as_ref().is_some_and(|hops| {
                            !hops.iter().any(|hop| {
                                hop.trait_name == item.trait_name && hop.event == item.event
                            })
                        });
                    if unrun {
                        host_left.push(item.trait_name.clone());
                    }
                    unrun
                });
                fanned.extend(reached);
            }
        }

        let mut outcomes: Vec<(String, ProcessEventResult)> = Vec::new();
        // No single entity id is carried on the wire per emitted event (mirrors
        // `dispatch`'s own single-`eid`-per-call model) — cascaded processing uses
        // the same id-less convention `process_event` already falls back to.
        self.run_cascade(
            RUNTIME_SINGLETON,
            fanned.into(),
            &mut visited,
            &mut DispatchMemory::default(),
            &mut outcomes,
        )?;
        let mut frames_applied = frames_applied;
        frames_applied.host_left = host_left;
        Ok((outcomes, frames_applied))
    }

    /// Deliver an emit to its declared listeners only: guards and payload mapping run, the emitter's own arm does not,
    /// and neither `host_fans_out` nor the emit's `dispatched` stamp narrows who hears it (the push of another
    /// client's emit, which must run the listeners here and nothing else).
    pub fn deliver_emit_to_listeners(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.deliver_to_listeners(emitted, false)
    }

    /// [`Self::deliver_emit_to_listeners`] for the live message of this client's own running call: the emitter ran its own
    /// arm as that call's progress dispatch, so a same-name listener route back to it is that arm again (EXEC-DIST-8).
    pub fn deliver_origin_emit_to_listeners(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.deliver_to_listeners(emitted, true)
    }

    fn deliver_to_listeners(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
        emitter_ran: bool,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        let source = emitted.source.clone().unwrap_or_default();
        let source_trait = source.r#trait.clone().unwrap_or_default();
        let payload = emitted.payload.clone().unwrap_or(Value::Null);
        let ran: &[String] = if emitter_ran {
            std::slice::from_ref(&source_trait)
        } else {
            &[]
        };
        let mut fanned: Vec<CascadeItem> = Vec::new();
        self.collect_listener_targets(
            &source,
            &source_trait,
            &emitted.event,
            &payload,
            ran,
            &mut fanned,
        );
        let mut outcomes: Vec<(String, ProcessEventResult)> = Vec::new();
        self.run_cascade(
            RUNTIME_SINGLETON,
            fanned.into(),
            &mut DispatchVisits::default(),
            &mut DispatchMemory::default(),
            &mut outcomes,
        )?;
        Ok(outcomes)
    }

    /// A mount's plan (EXEC-DIST-9), the one decision every host runs a mount through: of the traits the request
    /// carries a copy of, only those whose state the ended session held (`restored`) are restored — seeded at their
    /// carried `from` state and row, their lifecycle event not run, unless the ended session left one waiting on a
    /// deferred ask: that one hears its lifecycle event from the restored state. Every other seed runs its lifecycle
    /// event from the trait's own state; a carried copy of it is the client's own step and is ignored.
    pub fn prepare_mount(
        &self,
        restored: &std::collections::BTreeSet<String>,
        seeds: &[crate::effects::MountSeed],
        traits: Option<&[TraitFrom]>,
        entity_by_trait: Option<&ValueMap>,
        entity_id: Option<&str>,
    ) -> MountPlan {
        let carried: HashSet<String> = traits
            .into_iter()
            .flatten()
            .map(|t| t.r#trait.clone())
            .chain(
                entity_by_trait
                    .into_iter()
                    .flat_map(|rows| rows.keys().map(|k| k.to_string())),
            )
            .filter(|name| {
                restored.contains(name) && seeds.iter().any(|seed| &seed.r#trait == name)
            })
            .collect();
        let restored_rows: ValueMap = entity_by_trait
            .iter()
            .flat_map(|rows| rows.iter())
            .filter(|(name, _)| carried.contains(name.as_str()))
            .map(|(name, row)| (name.clone(), row.clone()))
            .collect();
        if !carried.is_empty() {
            let restored_traits: Vec<TraitFrom> = traits
                .into_iter()
                .flatten()
                .filter(|t| carried.contains(&t.r#trait))
                .cloned()
                .collect();
            self.seed_leg(&restored_traits, Some(&restored_rows), entity_id);
        }
        // A browser-run seed's host copy is stale once the browser took its own steps, so its lifecycle event runs from
        // the state and row the mount carries, the browser's (EXEC-DIST-9).
        let browser_seeds: Vec<TraitFrom> = {
            let defs = self.registry.trait_definitions.read();
            traits
                .into_iter()
                .flatten()
                .filter(|t| {
                    !carried.contains(&t.r#trait)
                        && seeds.iter().any(|seed| seed.r#trait == t.r#trait)
                })
                .filter(|t| {
                    defs.get(&t.r#trait)
                        .is_some_and(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
                })
                .cloned()
                .collect()
        };
        if !browser_seeds.is_empty() {
            let rows: ValueMap = entity_by_trait
                .iter()
                .flat_map(|rows| rows.iter())
                .filter(|(name, _)| browser_seeds.iter().any(|t| t.r#trait == name.as_str()))
                .map(|(name, row)| (name.clone(), row.clone()))
                .collect();
            self.seed_leg(&browser_seeds, Some(&rows), entity_id);
        }
        // A browser-run trait that is no seed of this mount still runs here when a seed's cascade reaches it
        // (EXEC-DIST-10): the row its lifecycle step wrote in the browser is folded, or it runs over defaults.
        let riders: ValueMap = {
            let defs = self.registry.trait_definitions.read();
            entity_by_trait
                .iter()
                .flat_map(|rows| rows.iter())
                .filter(|(name, _)| {
                    !carried.contains(name.as_str())
                        && !seeds.iter().any(|seed| seed.r#trait == name.as_str())
                        && !browser_seeds.iter().any(|t| t.r#trait == name.as_str())
                        && defs.contains_key(name.as_str())
                })
                .map(|(name, row)| (name.clone(), row.clone()))
                .collect()
        };
        if !riders.is_empty() {
            self.seed_leg(&[], Some(&riders), entity_id);
        }
        // A restored trait still waiting on an ask the ended session deferred will never hear its answer: its stale
        // asks are dropped and it hears its lifecycle event from the restored state (owner 2026-11-12, G-CROSS-388).
        let bare_row = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let row = self.session_eid(bare_row);
        let session = self.session_key();
        let orphaned: HashSet<String> = carried
            .iter()
            .filter(|name| {
                let key = ((*name).clone(), row.clone());
                let left_waiting = self.session_lives.take_left_waiting(&key);
                session.as_ref().is_some_and(|session| self.records.take_deferred(session, name, bare_row)) || left_waiting
            })
            .cloned()
            .collect();
        MountPlan {
            unseeded: seeds
                .iter()
                .filter(|seed| !carried.contains(&seed.r#trait) || orphaned.contains(&seed.r#trait))
                .cloned()
                .collect(),
            restored_rows,
        }
    }

    /// The seeding every server-role host runs before a request that is no mount (EXEC-DIST-11), in one place: the
    /// entity id the request names, else the id of the row it carries for its target trait, with the carried states and
    /// rows seeded under it ([`Self::seed_leg`]). Answers that entity id.
    pub fn seed_carried_request(&self, request: &EventRequest) -> Option<String> {
        let carried_id = request.target_trait.as_ref().and_then(|target| {
            request
                .entity_by_trait
                .as_ref()?
                .get(target)?
                .get_path("id")?
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        });
        let entity_id = request.entity_id.clone().or(carried_id);
        let mounting = request
            .mount
            .as_ref()
            .is_some_and(|seeds| !seeds.is_empty());
        if let Some(seeds) = request.mount.as_ref().filter(|_| mounting && request.client_id.is_some()) {
            let page = request.route.as_deref().and_then(|route| self.page_circuit(None, Some(route)).ok()).filter(|circuit| circuit.page.is_some());
            let entering = match page {
                Some(circuit) => circuit.traits,
                None => seeds.iter().map(|seed| seed.r#trait.clone()).collect(),
            };
            self.start_from_initial(&entering);
        }
        if (request.traits.is_some() || request.entity_by_trait.is_some()) && !mounting {
            let carried = request.traits.as_deref().unwrap_or_default();
            // A leg carries one entry per step a trait took; its target replays from the entry of the replayed event.
            let replayed = request.target_trait.as_deref().and_then(|target| {
                carried.iter().find(|c| {
                    c.r#trait == target && c.event.as_deref() == Some(request.event.as_str())
                })
            });
            let traits: Vec<TraitFrom> = match replayed {
                Some(entry) => carried
                    .iter()
                    .filter(|c| c.r#trait != entry.r#trait)
                    .cloned()
                    .chain(core::iter::once(entry.clone()))
                    .collect(),
                None => carried.to_vec(),
            };
            self.seed_leg(
                &traits,
                request.entity_by_trait.as_ref(),
                entity_id.as_deref(),
            );
        }
        entity_id
    }

    /// Seed a delegated server leg with the client's circuit state: each carried trait is held at its
    /// `from` state, and each carried row is folded into its trait's frame (`@entity`), so the leg replays
    /// from where the client was. JS twin: `evaluateOrbitalEvent`'s `manager.seedState` + frame fold.
    pub fn seed_leg(
        &self,
        traits: &[TraitFrom],
        entity_by_trait: Option<&ValueMap>,
        entity_id: Option<&str>,
    ) {
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
        for carried in traits {
            if !self
                .registry
                .trait_definitions
                .read()
                .contains_key(&carried.r#trait)
            {
                continue;
            }
            let now_ms = self.entry_ms();
            let _ = self.create_instance_then(&carried.r#trait, eid, now_ms, |state| state.transition_to(&carried.from, now_ms));
        }
        for (trait_name, row) in entity_by_trait.into_iter().flatten() {
            let entity_type = match self
                .registry
                .trait_definitions
                .read()
                .get(trait_name.as_str())
            {
                Some(def) => def
                    .linked_entity
                    .clone()
                    .unwrap_or_else(|| trait_name.to_string()),
                None => continue,
            };
            if !row.as_object().is_some_and(|o| !o.is_empty()) {
                continue;
            }
            let carried_id = row
                .get_path("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
            // A persisted `[shared]` entity's frame is its one working instance: a detail row's id never addresses it.
            // A `[runtime]` row has no store behind it, so the client's copy is the row and always folds.
            let persisted_shared = self
                .registry
                .entity_definitions
                .read()
                .get(&entity_type)
                .is_some_and(|d| d.shared && d.persistence != Some(Persistence::Runtime));
            if persisted_shared && carried_id.is_some() {
                continue;
            }
            let slot = self.frame_slot(trait_name, &entity_type, eid);
            self.set_carried_row(slot, carried_id);
            let held = self.browser_held(trait_name, row);
            self.write_trait_frame(
                trait_name,
                &entity_type,
                eid,
                &SharedEntity::from_value_ref(held.as_ref().unwrap_or(row)),
            );
        }
    }

    /// The positions in `response.clientEffectsByTrait` of the host paints that do not continue from this client's
    /// state, read before the response folds: every paint of a trait whose report does not continue, and the paints of
    /// the steps the host ran before it reached the client's state. A paint names its step by `event` and `fromState`;
    /// one that names none belongs to the trait's first step.
    pub fn stale_host_paints(&self, response: &EventResponse) -> HashSet<usize> {
        let mut cursors: HashMap<&str, usize> = HashMap::new();
        let mut stale = HashSet::new();
        for (index, paint) in response.client_effects_by_trait.iter().flatten().enumerate() {
            let trait_name = paint.trait_name.as_str();
            if !self.committed_here(trait_name) {
                continue;
            }
            let now = self.with_held_state(trait_name, RUNTIME_SINGLETON, |s| s.current_state.clone());
            let Some(reached) = RuntimeKernel::host_reached(trait_name, now.as_deref(), response) else {
                stale.insert(index);
                continue;
            };
            let cursor = cursors.entry(trait_name).or_insert(0);
            if let (Some(event), Some(from)) = (paint.event.as_deref(), paint.from_state.as_deref()) {
                let step = response
                    .transitions
                    .iter()
                    .flatten()
                    .filter(|hop| hop.trait_name == trait_name)
                    .enumerate()
                    .skip(*cursor)
                    .find(|(_, hop)| hop.event == event && hop.from == from)
                    .map(|(at, _)| at);
                if let Some(at) = step {
                    *cursor = at;
                }
            }
            if *cursor < reached {
                stale.insert(index);
            }
        }
        stale
    }
}

static OWNER_DECIDED_LEGS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// A delivery a browser-run step emitted to a server-run trait that the browser did not step.
#[derive(Clone)]
struct UnheardDelivery {
    listener: crate::listener::ListenerInfo,
    event: String,
    payload: Value,
    source: BusEventSource,
}

/// The trait whose emit delivered the step `result` ran.
fn delivery_emitter(result: &ProcessEventResult) -> Option<String> {
    result
        .entry
        .as_ref()
        .and_then(|entry| DeliveryRecord::from_value(&entry.view.event))
        .and_then(|delivery| delivery.source.r#trait)
}

fn same_hop(posted: &EventRequest, leg: &EventRequest) -> bool {
    posted.target_trait == leg.target_trait && posted.event == leg.event && posted.source_trait == leg.source_trait
}

/// Whether the cascade from `chain[from]`, a `(trait, emitter)` step list in run order, reaches a step that `needs` the
/// server: the step itself, or one its emits reach later (EXEC-DIST-10). A client dispatch and a fold both ask it.
pub(crate) fn chain_needs_server(
    chain: &[(&str, Option<&str>)],
    from: usize,
    needs: impl Fn(usize) -> bool,
) -> bool {
    let mut reached: HashSet<&str> = HashSet::from([chain[from].0]);
    (from..chain.len()).any(|j| {
        let (t, emitter) = chain[j];
        let joined = reached.contains(t) || emitter.is_some_and(|e| reached.contains(e));
        if joined {
            reached.insert(t);
        }
        joined && needs(j)
    })
}

/// A row the server sent as it is stored: the wire leaves the runtime singleton's id implicit, so an id-less row is
/// checked with the id the fold gives it.
fn keyed_row(row: &Value) -> std::borrow::Cow<'_, Value> {
    match row {
        Value::Object(fields) if !fields.contains_key("id") => {
            let mut fields = fields.clone();
            fields.insert(
                orbital_core_base::static_key!("id"),
                Value::string(wire_row_id(row)),
            );
            std::borrow::Cow::Owned(Value::Object(fields))
        }
        _ => std::borrow::Cow::Borrowed(row),
    }
}

/// The kernel id of a row the server sent: the wire spells the runtime singleton `singleton`, and a row with no id is it.
fn wire_row_id(row: &Value) -> String {
    match row
        .as_object()
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
    {
        Some("singleton") | None => RUNTIME_SINGLETON.to_string(),
        Some(id) => id.to_string(),
    }
}
