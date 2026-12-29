//! The cascade: a step's follow-ups, listener targets, repaints, and the sources stamped on emits.

use super::*;
use super::hop::{DeclaredByRef, DeclaredKind, HopFacts, HopKind, HopOutcome, HopReason};
use orbital_core_base::identity::{EventId, OrbitalId, TraitId};

/// One event `trait_name` sends from `source`; `facts` are the step's when a step emitted it.
#[derive(Clone, Copy)]
pub(super) struct Emitted<'a> {
    pub(super) trait_name: &'a str,
    pub(super) source: &'a BusEventSource,
    pub(super) event: &'a str,
    pub(super) payload: &'a Value,
    pub(super) facts: Option<&'a envelope::ListenFacts<'a>>,
}

/// One processed step, as [`RuntimeKernel::step_followups`] reads it.
pub(super) struct SteppedEvent<'a> {
    pub(super) trait_name: &'a str,
    pub(super) event: &'a str,
    pub(super) payload: &'a Value,
    pub(super) result: Option<&'a ProcessEventResult>,
    pub(super) direct_scopes: &'a [String],
    pub(super) fans_out: bool,
    pub(super) viewer: Option<&'a Value>,
}

impl RuntimeKernel {

    /// The embedded children `result`, a step of `def`, composes.
    pub(super) fn composed_children(&self, def: &TraitDefinition, result: &ProcessEventResult) -> Vec<String> {
        let authored: Vec<&SExpression> = result.effect_runs.iter().map(|run| &run.effect).collect();
        super::callsite_capture::embedded_by_effects(def, &authored)
    }

    /// The re-renders a step's composition calls for: each capture child of `trait_name` that the fired
    /// arm's effects compose, to be re-fired under the step's payload, on either role.
    pub(super) fn first_repaints(
        &self,
        trait_name: &str,
        result: &ProcessEventResult,
        visited: Arc<orbital_core_base::sync::Mutex<HashSet<String>>>,
    ) -> Vec<CascadeItem> {
        let Some(children) = self.program().capture_children.get(trait_name).cloned() else {
            return Vec::new();
        };
        let Some(def) = self.program().trait_definitions.get(trait_name).cloned() else {
            return Vec::new();
        };
        let composed = self.composed_children(&def, result);
        let payload = match result.payload.as_ref() {
            Value::Null => Value::object(ValueMap::default()),
            other => other.clone(),
        };
        let rows = result.event.as_deref().and_then(|event| self.composed_rows(&def, event));
        children
            .into_iter()
            .filter(|child| composed.contains(child))
            .map(|child| {
                Self::repaint_item(
                    child,
                    RepaintJob {
                        composed_with: super::dispatch_scope::Composed { payload: payload.clone(), rows: rows.clone() },
                        keep_composed: false,
                        visited: Arc::clone(&visited),
                    },
                )
            })
            .collect()
    }

    /// Put the repaints among `items` on the dispatch's one repaint set (G-CROSS-662).
    pub(super) fn share_repaints(memory: &crate::dispatch_memory::DispatchMemory, items: &mut [CascadeItem]) {
        let set = memory.repaint_set();
        for job in items.iter_mut().filter_map(|item| item.repaint.as_mut()) {
            job.visited = Arc::clone(&set);
        }
    }

    pub(super) fn repaint_item(child: String, job: RepaintJob) -> CascadeItem {
        CascadeItem {
            trait_name: child,
            event: String::new(),
            payload: null_payload(),
            delivery: null_payload(),
            source_payload: null_payload(),
            listen_guard: None,
            fans_out: false,
            repaint: Some(job),
            on_one_state: false,
            completion: false,
            listen_key: None,
            row: None,
            asker: None,
            asker_row: None,
            own: false,
            seeded: None,
            mapping_failed: None,
        }
    }

    /// Whether an orbital the client program leaves out listens for `event` from `source` (`_metadata.serverListens`,
    /// matched by the delivery's own source rule): only the host can deliver it, so the emitting step is server work.
    pub(super) fn heard_off_client(&self, event: &str, source: &BusEventSource) -> bool {
        self.program().server_listen_index.get(event).is_some_and(|rows| {
            rows.iter().any(|(declared, orbital)| {
                orbital_core_base::listen_match::matches_listen_source(declared.as_ref(), orbital, source)
            })
        })
    }

    /// Whether this executed step of `trait_name` emitted an event only the host can deliver ([`Self::heard_off_client`]):
    /// its own server work, told apart from another step of the same trait.
    pub(super) fn step_emits_off_client(&self, trait_name: &str, result: &ProcessEventResult) -> bool {
        result.executed && {
            let source = self.emit_source_on(trait_name, &result.entity_id);
            result.effect_results.iter().any(|er| {
                matches!(&er.effect, Effect::Emit { event, .. } if self.heard_off_client(event, &source))
            })
        }
    }

    /// Whether this executed step of `trait_name` owes the host work of its own: a delegated effect, or an emit only the
    /// host hears (EXEC-DIST-2). A `[client]` listener that owes it is posted as its own leg wherever its emitter ran (EXEC-DIST-10).
    pub(super) fn step_owes_host(&self, trait_name: &str, result: &ProcessEventResult) -> bool {
        result.executed
            && (result.effect_results.iter().any(|r| matches!(r.outcome, EffectOutcome::Delegated(_)))
                || self.step_emits_off_client(trait_name, result))
    }

    /// Whether `trait_name` has an arm for `event` from any state.
    pub(super) fn trait_declares(&self, trait_name: &str, event: &str) -> bool {
        self.program().trait_definitions.get(trait_name).is_some_and(|d| d.state_machine.transitions.iter().any(|tr| tr.event == event))
    }

    /// Whether `trait_name` has an arm for `event` from `state`.
    pub(super) fn trait_handles(&self, trait_name: &str, state: &str, event: &str) -> bool {
        self.program()
            .trait_definitions
            .get(trait_name)
            .is_some_and(|d| {
                d.state_machine
                    .transitions
                    .iter()
                    .any(|tr| tr.event == event && tr.from.matches(state))
            })
    }

    /// The orbital that declares `trait_name`.
    pub fn orbital_of_trait(&self, trait_name: &str) -> Option<String> {
        self.with_orbital_of_trait(trait_name, |orbital| orbital.map(str::to_string))
    }

    /// `f` over [`Self::orbital_of_trait`], borrowed from the kept envelope.
    pub(super) fn with_orbital_of_trait<R>(&self, trait_name: &str, f: impl FnOnce(Option<&str>) -> R) -> R {
        let program = self.program();
        if let Some(source) = program.facts.emit_sources.get(trait_name).and_then(|slot| slot.get()) {
            return f(source.orbital.as_deref());
        }
        f(self.emit_source(trait_name).orbital.as_deref())
    }

    /// Record which payload fields each of `trait_def`'s emit contracts declares as a sealed type, once at load.
    pub(super) fn register_sealed_emit_fields(next: &mut super::program_snapshot::ProgramSnapshot, trait_def: &TraitDefinition) {
        let mut by_event: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for contract in trait_def.emits.iter().flat_map(|emits| emits.iter()) {
            let sealed: Vec<(String, String)> = contract
                .payload_schema
                .iter()
                .flatten()
                .filter(|field| orbital_core_base::sealed::is_sealed_type(&field.field_type))
                .map(|field| (field.name.clone(), field.field_type.clone()))
                .collect();
            if !sealed.is_empty() {
                by_event.insert(contract.event.clone(), sealed);
            }
        }
        let table = Arc::make_mut(&mut next.sealed_emit_fields);
        if by_event.is_empty() {
            table.remove(&trait_def.name);
        } else {
            table.insert(trait_def.name.clone(), by_event);
        }
    }

    /// What a host may see of `payload`, an emit of `event` from `trait_name`: a field its contract declares as a
    /// sealed type becomes `{ sealed: <type> }`, its claims never leaving the kernel (EXEC-IDENTITY-2). Decided from
    /// the declared type table, not from the value.
    pub fn redact_sealed_payload(&self, trait_name: &str, event: &str, payload: &mut Option<Value>) {
        let table = self.program().sealed_emit_fields.clone();
        let Some(sealed) = table.get(trait_name).and_then(|events| events.get(event)) else {
            return;
        };
        let Some(Value::Object(fields)) = payload else {
            return;
        };
        let mut redacted = (**fields).clone();
        for (field, type_name) in sealed {
            if redacted.contains_key(field.as_str()) {
                let mut stub = ValueMap::default();
                stub.insert("sealed".into(), Value::string(type_name.clone()));
                redacted.insert(field.clone().into(), Value::object(stub));
            }
        }
        *payload = Some(Value::object(redacted));
    }

    /// Complete the source of each event `response` carries with the emitter's identity: orbital, the ids
    /// the schema carries, and the id of the emit contract. A client matches a `listens` source on these.
    pub fn stamp_emitted_sources(&self, response: &mut EventResponse) {
        for emitted in &mut response.emitted_events {
            let Some(source) = emitted.source.as_mut() else {
                continue;
            };
            let Some(trait_name) = source.r#trait.clone() else {
                continue;
            };
            let identity = self.emit_source(&trait_name);
            self.redact_sealed_payload(&trait_name, &emitted.event, &mut emitted.payload);
            source.orbital = identity.orbital;
            source.orbital_id = identity.orbital_id;
            source.trait_id = identity.trait_id;
            source.event_id = self.emit_event_id(&trait_name, &emitted.event);
        }
    }

    /// The id of `trait_name`'s emit contract for `event`, when the schema carries one.
    pub(super) fn emit_event_id(&self, trait_name: &str, event: &str) -> Option<EventId> {
        self.program()
            .trait_definitions
            .get(trait_name)
            .and_then(|def| def.emits.as_ref())
            .and_then(|emits| emits.iter().find(|e| e.event == event))
            .and_then(|contract| contract.event_id.as_deref())
            .map(|id| EventId::try_from(id).expect("schema ids are checked at load"))
    }

    /// The envelope this trait stamps on its emits: `{ orbital, trait }` plus the ids the schema carries.
    pub(super) fn emit_source(&self, trait_name: &str) -> BusEventSource {
        let program = self.program();
        let build = || Self::build_emit_source(&program, trait_name);
        match program.facts.emit_sources.get(trait_name) {
            Some(slot) => slot.get_or_init(build).clone(),
            None => build(),
        }
    }

    fn build_emit_source(registered: &super::program_snapshot::ProgramSnapshot, trait_name: &str) -> BusEventSource {
        let mut source = BusEventSource::from_trait(trait_name);
        let schemas = &registered.schemas;
        let homes = &registered.trait_homes;
        let Some((schema, index)) = homes.get(trait_name) else {
            return source;
        };
        if let Some(orbital) = schemas.get(schema).and_then(|s| s.orbitals.get(*index)) {
            source.orbital = Some(orbital.name.clone());
            source.orbital_id = orbital.id.as_deref().map(|id| OrbitalId::try_from(id).expect("schema ids are checked at load"));
            let found = orbital
                .traits
                .iter()
                .find(|r| r.trait_name() == Some(trait_name));
            if let Some(TraitReference::Inline(def)) = found {
                source.trait_id = def.id.as_deref().map(|id| TraitId::try_from(id).expect("schema ids are checked at load"));
                source.declared_emits = def.emits.clone();
            }
        }
        source
    }

    /// INIT seeds for the traits listed on the pages of every registered program, in program
    /// then page then trait order, each trait once. `keep` selects the pages.
    /// On a host, the listeners a browser runs itself are left to it (EXEC-ENDPOINT-3a): a `[client]` trait a route
    /// page places or a route page trait embeds. A `[client]` trait on no route (a `boot` or `stdio` endpoint) has no browser, so the host runs it.
    /// On a browser kernel it is the reverse (EXEC-DIST-1, P-071): the browser steps only `[client]` traits, and a delivery
    /// to a server trait goes to the host as a leg ([`Self::finish_client_dispatch`]'s unheard deliveries).
    pub(super) fn without_browser_listeners(&self, listeners: Vec<crate::listener::ListenerInfo>) -> Vec<crate::listener::ListenerInfo> {
        if self.runs_client_traits() {
            return listeners;
        }
        let left = self.left_to_other_half(listeners.iter().map(|l| l.trait_name.as_str()));
        if left.is_empty() {
            return listeners;
        }
        listeners.into_iter().filter(|l| !left.contains(&l.trait_name)).collect()
    }

    /// Of `names`, the traits this kernel does not step itself because they belong to the other half (EXEC-ENDPOINT-3a,
    /// EXEC-DIST-1): on a browser kernel the non-`[client]` ones, on a host the `[client]` ones a route page places.
    pub(super) fn left_to_other_half<'a>(&self, names: impl Iterator<Item = &'a str>) -> HashSet<String> {
        if self.runs_client_traits() {
            return HashSet::new();
        }
        let program = self.program();
        if self.effect_executor.environment().is_client() {
            return names.filter(|name| !self.is_client_only_in(&program, name)).map(str::to_string).collect();
        }
        self.host_leaves(&program, names)
    }

    /// Of `names`, the `[client]` traits a route page places or a route page trait embeds: a host serving a browser leaves them to it.
    fn host_leaves<'a>(&self, program: &super::program_snapshot::ProgramSnapshot, names: impl Iterator<Item = &'a str>) -> HashSet<String> {
        let mut client_only: HashSet<String> = names.filter(|name| self.is_client_only_in(program, name)).map(str::to_string).collect();
        if !client_only.is_empty() {
            let routed = self.route_page_traits();
            client_only.retain(|name| routed.contains(name));
        }
        client_only
    }

    /// The `[client]` traits a browser runs (EXEC-ENDPOINT-3a): the ones a route page places or a route page trait
    /// embeds. A host leaves every delivery to them to the browser ([`Self::without_browser_listeners`]).
    pub(crate) fn browser_run_traits(&self) -> HashSet<String> {
        if self.runs_client_traits() {
            return HashSet::new();
        }
        self.host_browser_traits()
    }

    /// The program's fact behind both, whatever this kernel's own role (`kernel/index` `browser`): what a host serving a
    /// browser leaves to it.
    pub(crate) fn host_browser_traits(&self) -> HashSet<String> {
        let program = self.program();
        self.host_leaves(&program, program.trait_definitions.keys().map(String::as_str))
    }

    /// Whether a route page places `trait_name` as a trait a browser runs: [`Self::host_browser_traits`] for one trait,
    /// read from the placement built once per program.
    pub(crate) fn browser_placed(&self, trait_name: &str) -> bool {
        self.page_placement().browser_run.contains(trait_name)
    }

    /// Whether a browser runs `name` in `program`.
    pub(super) fn is_client_only_in(&self, program: &super::program_snapshot::ProgramSnapshot, name: &str) -> bool {
        self.declared_mode_in(program, name) == Some(DispatchMode::HybridClientOnly)
    }

    /// The browser-run traits route pages place, and each route page's placed traits, built on first use from the
    /// program's snapshot; a registration publishes a snapshot with none (EXEC-QUEUE-15).
    fn page_placement(&self) -> Arc<PagePlacement> {
        let program = self.program();
        Arc::clone(program.facts.page_placement.get_or_init(|| Arc::new(self.build_page_placement(&program))))
    }

    /// [`Self::browser_placed`] as a set, over a snapshot not published yet.
    pub(super) fn browser_placed_in(&self, program: &super::program_snapshot::ProgramSnapshot) -> HashSet<String> {
        self.build_page_placement(program).browser_run
    }

    fn build_page_placement(&self, program: &super::program_snapshot::ProgramSnapshot) -> PagePlacement {
        let by_page: HashMap<String, HashSet<String>> =
            Self::placed_by_route_page_of(program).into_iter().map(|(page, placed)| (page, placed.into_iter().collect())).collect();
        let placed: HashSet<String> = by_page.values().flatten().cloned().collect();
        // Over this snapshot alone: a fork shares what is kept here.
        let browser_run = placed.iter().filter(|name| self.is_client_only_in(program, name)).cloned().collect();
        PagePlacement { browser_run, by_page }
    }
}

/// The host-run listens a client program leaves out, by event.
pub(super) fn server_listen_index_of(listens: &[orbital_core_base::schema::types::ServerListen]) -> ServerListenIndex {
    let mut index = ServerListenIndex::new();
    for server in listens {
        let (pattern, declared) = match &server.listen.source {
            Some(declared) => (server.listen.event.to_string(), Some(declared.clone())),
            None => orbital_core_base::schema::types::split_event_address(&server.listen.event),
        };
        index.entry(pattern).or_default().push((declared, server.orbital.clone()));
    }
    index
}

impl crate::kernel::Turn<'_> {
    /// Whether what follows `result` reads its `@user`: an executed step's emits, or a listener's `with` mapping.
    pub(super) fn reads_emitting_viewer(&self, trait_name: &str, event: &str, result: &ProcessEventResult) -> bool {
        result.executed || {
            let source = self.kernel().emit_source_on(trait_name, &result.entity_id);
            self.program().listeners.any_matching(event, &source, |listener| listener.payload_mapping.is_some())
        }
    }

    /// EXEC-QUEUE-15: a browser-run trait a route page places hears a listen only while that page is the turn's session's
    /// page. A server-run trait is held to no page on any kernel: the server serves every page, and the browser only relays it.
    pub(super) fn on_open_page(&self, event: &str, listeners: Vec<crate::listener::ListenerInfo>) -> Vec<crate::listener::ListenerInfo> {
        if event == crate::effects::response::LifecycleEvent::Mount.as_str() || event == orbital_core_base::bus_event::UNMOUNT_EVENT {
            return listeners;
        }
        let Some(page) = self.session_page() else {
            return listeners;
        };
        let placement = self.kernel().page_placement();
        let Some(open) = placement.by_page.get(&*page) else {
            return listeners;
        };
        listeners.into_iter().filter(|l| !placement.browser_run.contains(&l.trait_name) || open.contains(&l.trait_name)).collect()
    }

    /// A listener of `event` left out of its fan-out; `declared_by` is completed with the listener and the event.
    fn hop_skipped(&self, listener: &str, event: &str, declared_by: DeclaredByRef<'_>, reason: HopReason) {
        self.hop(HopKind::ListenerSkipped, HopFacts {
            trait_name: Some(listener),
            event: Some(event),
            outcome: if reason == HopReason::ListenGuardRefused { HopOutcome::Declined } else { HopOutcome::Withheld },
            reason: Some(reason),
            declared_by: DeclaredByRef { trait_name: Some(listener), event: Some(event), ..declared_by },
            ..Default::default()
        });
    }

    /// [`Self::hop_skipped`] for each of `before`'s listeners that a filter dropped from `kept`; `before` is `None` while
    /// hops are off.
    fn hop_left_out(&self, before: Option<Vec<String>>, kept: &[crate::listener::ListenerInfo], event: &str, declared_by: DeclaredByRef<'_>, reason: HopReason) {
        for name in before.into_iter().flatten().filter(|name| !kept.iter().any(|l| l.trait_name == *name)) {
            self.hop_skipped(&name, event, declared_by, reason);
        }
    }

    /// Find every listener reacting to `event` from `source_trait`, evaluate each guard +
    /// payload mapping against `source_payload`, and push `(listener_trait, triggers, payload)`
    /// targets for the cascade queue.
    /// What a processed step queues next: the trait's own emits it handles from its new
    /// state (the same-trait cascade, Runtime Spec 5.3, which runs before any fan-out)
    /// and every listener target of the dispatched event and of each emit.
    pub(super) fn step_followups(&self, step: SteppedEvent<'_>) -> StepFollowups {
        let SteppedEvent { trait_name, event, payload, result, direct_scopes, fans_out, viewer } = step;
        let facts = result.zip(viewer).map(|(emitted_by, user)| envelope::ListenFacts { user, emitted_by });
        let source = self.kernel().emit_source_on(trait_name, result.map_or(RUNTIME_SINGLETON, |r| r.entity_id.as_str()));
        let mut own: Vec<CascadeItem> = Vec::new();
        let mut fanned = Vec::new();
        let mut consumed_emits = Vec::new();
        if fans_out {
            self.collect_listener_targets_in(
                Emitted { trait_name, source: &source, event, payload, facts: facts.as_ref() },
                direct_scopes,
                &mut fanned,
            );
            if !fanned.is_empty() {
                let listeners = u32::try_from(fanned.len()).ok();
                let declared_by = DeclaredByRef { kind: DeclaredKind::Emit, trait_name: Some(trait_name), event: Some(event), ..Default::default() };
                self.hop(HopKind::Fanout, HopFacts { trait_name: Some(trait_name), event: Some(event), listeners, declared_by, ..Default::default() });
            }
        }
        for (index, er) in result
            .map_or(&[][..], |r| &r.effect_results[..])
            .iter()
            .enumerate()
        {
            if er.is_failed() {
                continue;
            }
            if let Effect::Emit {
                event: emitted,
                payload: ep,
            } = &er.effect
            {
                let handled = result.is_some_and(|r| {
                    r.executed && self.kernel().trait_handles(trait_name, &r.new_state, emitted)
                });
                if result.is_some_and(|r| r.executed) && self.kernel().heard_off_client(emitted, &source) {
                    if let Some(collector) = self.kernel().server_leg_collector() {
                        collector.delegate_as(trait_name, &er.effect);
                    }
                }
                let (own_before, fanned_before) = (own.len(), fanned.len());
                let began = self.hop_clock();
                self.emit_followup(
                    Emitted { trait_name, source: &source, event: emitted, payload: ep, facts: facts.as_ref() },
                    handled,
                    er.completion,
                    &mut own,
                    &mut fanned,
                );
                self.hop(HopKind::Fanout, HopFacts {
                    trait_name: Some(trait_name),
                    event: Some(emitted),
                    t_in_ns: began,
                    listeners: u32::try_from(fanned.len() - fanned_before).ok(),
                    declared_by: DeclaredByRef { kind: DeclaredKind::Emit, trait_name: Some(trait_name), event: Some(emitted), ..Default::default() },
                    ..Default::default()
                });
                if own.len() > own_before || fanned.len() > fanned_before {
                    consumed_emits.push(index);
                }
            }
        }
        if let Some(result) = result {
            self.refusal_followups(trait_name, &source, result, &mut fanned);
        }
        // EXEC-STEP-1a: a step on a keyed row or on the singleton hands its edges with no `per` the singleton frame;
        // only a step on a persistent row passes that row on.
        let step_row = result.map_or(RUNTIME_SINGLETON, |r| r.entity_id.as_str());
        if source.instance_key.is_some() || step_row == RUNTIME_SINGLETON {
            for item in fanned.iter_mut().filter(|i| i.listen_key.is_none() && i.row.is_none()) {
                item.row = Some(RUNTIME_SINGLETON.to_string());
            }
        }
        // EXEC-TICK-2, -5: a step whose state and row are two ids hands both to its own arm.
        if result.is_some_and(|r| r.state_entity_id == RUNTIME_SINGLETON && r.entity_id != RUNTIME_SINGLETON) {
            for item in &mut own {
                item.on_one_state = true;
            }
        }
        if let Some(result) = result.filter(|r| r.executed) {
            let mut repaints = self.kernel().first_repaints(trait_name, result, Arc::default());
            repaints.append(&mut own);
            own = repaints;
        }
        StepFollowups {
            own,
            fanned,
            consumed_emits,
        }
    }

    /// What one `emit` queues: the emitter's own arm for it (when `handled`) and every listener target; a step's
    /// `facts` feed its listeners' `with` mappings.
    pub(super) fn emit_followup(
        &self,
        emit: Emitted<'_>,
        handled: bool,
        completion: bool,
        own: &mut Vec<CascadeItem>,
        fanned: &mut Vec<CascadeItem>,
    ) {
        let Emitted { trait_name, source, event: emitted, payload, .. } = emit;
        if handled {
            let shared = Arc::new(payload.clone());
            own.push(CascadeItem {
                trait_name: trait_name.to_string(),
                event: emitted.to_string(),
                payload: Arc::clone(&shared),
                delivery: Arc::new(delivery_record_value(emitted, payload, source)),
                source_payload: shared,
                listen_guard: None,
                fans_out: false,
                repaint: None,
                completion,
                listen_key: None,
                row: None,
                asker: None,
                asker_row: None,
                own: true,
                on_one_state: false,
                seeded: None,
                mapping_failed: None,
            });
        }
        let fanned_before = fanned.len();
        self.collect_listener_targets_in(emit, &[], fanned);
        for item in &mut fanned[fanned_before..] {
            item.completion = completion;
        }
    }

    pub(super) fn collect_listener_targets(
        &self,
        source: &BusEventSource,
        source_trait: &str,
        event: &str,
        source_payload: &Value,
        direct_scopes: &[String],
        out: &mut Vec<CascadeItem>,
    ) {
        let emit = Emitted { trait_name: source_trait, source, event, payload: source_payload, facts: None };
        self.collect_listener_targets_in(emit, direct_scopes, out);
    }

    /// [`Self::collect_listener_targets`] for an event a step emitted: a `with` mapping reads that step's `@user` and `@entity`.
    pub(super) fn collect_listener_targets_in(
        &self,
        emit: Emitted<'_>,
        direct_scopes: &[String],
        out: &mut Vec<CascadeItem>,
    ) {
        let Emitted { trait_name: source_trait, source, event, payload: source_payload, facts } = emit;
        let traced = self.kernel().hop_feed().on();
        let named = |listeners: &[crate::listener::ListenerInfo]| traced.then(|| listeners.iter().map(|l| l.trait_name.clone()).collect::<Vec<_>>());
        let listeners = self.program().listeners.matching(event, source);
        let before = named(&listeners);
        let listeners = self.kernel().local_only(listeners);
        self.hop_left_out(before, &listeners, event, DeclaredByRef::default(), HopReason::ListenerInOtherUnit);
        let before = named(&listeners);
        let listeners = self.kernel().without_browser_listeners(listeners);
        // A client kernel leaves a trait out by its dispatch mode, a host by the route page that places it.
        let kind = if self.kernel().effect_executor.environment().is_client() { DeclaredKind::None } else { DeclaredKind::PagePlacement };
        self.hop_left_out(before, &listeners, event, DeclaredByRef { kind, ..Default::default() }, HopReason::LeftToOtherHalf);
        let before = named(&listeners);
        let listeners = self.on_open_page(event, listeners);
        if before.as_ref().is_some_and(|before| before.len() > listeners.len()) {
            let page = self.session_page();
            let placed = DeclaredByRef { kind: DeclaredKind::PagePlacement, page: page.as_deref(), ..Default::default() };
            self.hop_left_out(before, &listeners, event, placed, HopReason::PageDoesNotMountListener);
        }
        let islands = self.islands();
        let listeners: Vec<_> = listeners
            .into_iter()
            .filter(|listener| {
                let admitted = self.kernel().pending_listener_guard_admits(listener, source_payload, &self.steps(), islands.as_ref());
                if !admitted {
                    let guard = DeclaredByRef { kind: DeclaredKind::Guard, ..Default::default() };
                    self.hop_skipped(&listener.trait_name, event, guard, HopReason::ListenGuardRefused);
                }
                admitted
            })
            .collect();
        if !self.kernel().host_reads_lazy_files() {
            if let Err(error) = self.kernel().ensure_owners_loaded(|name| listeners.iter().any(|listener| listener.trait_name == name)) {
                tracing::error!(event, %error, "a lazy listener's part was not loaded");
            }
        }
        let listeners: Vec<_> = listeners
            .into_iter()
            .filter(|listener| match self.load_trait(&listener.trait_name) {
                Ok(()) => true,
                Err(_) if self.kernel().host_reads_lazy_files() => {
                    tracing::debug!(trait_name = %listener.trait_name, "lazy listener skipped: its host reads the page's file when it opens, and none opened");
                    self.hop_skipped(&listener.trait_name, event, DeclaredByRef::default(), HopReason::LazyFileNotOpened);
                    false
                }
                Err(error) => {
                    tracing::error!(trait_name = %listener.trait_name, %error, "lazy listener not loaded; its delivery fails");
                    true
                }
            })
            .collect();
        if listeners.is_empty() {
            return;
        }
        let shared = Arc::new(source_payload.clone());
        let ctx = listeners
            .iter()
            .any(|l| l.payload_mapping.is_some())
            .then(|| self.listen_mapping_context(source_payload, facts));
        let delivery = Arc::new(delivery_record_value(event, source_payload, source));
        for l in listeners {
            // `direct_scopes` already received this very event as a seed scope on the embed
            // chain; a same-name route back to one of them is that delivery again.
            if l.triggers == event && direct_scopes.contains(&l.trait_name) {
                continue;
            }
            let (mapped, mapping_failed) = match (&l.payload_mapping, &ctx) {
                (Some(_), Some(ctx)) => match self.mapped_for_listener(ctx, &l.trait_name, l.payload_mapping.as_deref(), source_payload) {
                    Ok(mapped) => (Arc::new(mapped), None),
                    Err(failed) => (Arc::clone(&shared), Some(Arc::new(failed))),
                },
                _ => (Arc::clone(&shared), None),
            };
            debug!(
                source_trait = %source_trait, event = %event,
                listener_trait = %l.trait_name, triggers = %l.triggers,
                "listener fan-out",
            );
            out.push(CascadeItem {
                trait_name: l.trait_name,
                event: l.triggers,
                payload: mapped,
                delivery: Arc::clone(&delivery),
                source_payload: Arc::clone(&shared),
                listen_guard: l.guard,
                fans_out: false,
                repaint: None,
                completion: false,
                row: (l.key.is_none() && source.instance_key.is_some()).then(|| RUNTIME_SINGLETON.to_string()),
                on_one_state: false,
                listen_key: l.key.map(|expr| ListenKey { expr, emitter: source_trait.to_string() }),
                asker: None,
                asker_row: None,
                own: false,
                seeded: None,
                mapping_failed,
            });
        }
    }
}

/// The browser-run traits route pages place, and each route page's placed traits (EXEC-QUEUE-15).
pub(crate) struct PagePlacement {
    browser_run: HashSet<String>,
    by_page: HashMap<String, HashSet<String>>,
}

/// The host-run listens a client program leaves out, by event: each one's declared source and orbital (EXEC-DIST-2).
pub(crate) type ServerListenIndex = HashMap<String, Vec<(Option<orbital_core_base::schema::types::ListenSource>, String)>>;

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod hop_tests {
    use core::num::NonZeroUsize;
    use std::sync::Arc;

    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::hop::{DeclaredKind, HopKind, HopOutcome, HopReason, HopSubscription, TraceHop};
    use crate::effects::response::{EventRequest, LifecycleEvent};
    use crate::effects::MountSeed;
    use crate::kernel::request::{Opened, RequestCaller};
    use crate::kernel::viewer_dispatch::Notice;
    use crate::kernel::RuntimeKernel;
    use crate::resumable::{IoAnswer, IoReply, IoRequest};
    use crate::{LazyProgram, LazySource};

    fn subscribe(kernel: &RuntimeKernel, wake: Box<dyn Fn() + Send + Sync>) -> HopSubscription {
        kernel.hop_feed().subscribe(NonZeroUsize::new(256).unwrap(), wake)
    }

    fn go_request() -> EventRequest {
        EventRequest {
            event: "GO".to_string(),
            target_trait: Some("Desk".to_string()),
            payload: Some(from_json_value(&json!({ "key": "k1" })).unwrap()),
            ..Default::default()
        }
    }

    #[test]
    fn a_request_through_the_door_writes_one_door_hop_with_its_event_and_times() {
        let kernel = served_rows();
        let subscription = subscribe(&kernel, Box::new(|| {}));
        let Ok(Opened::Run(run)) = kernel.program_turn().open_request("Work", &go_request(), RequestCaller::default()) else { panic!("a targeted request runs") };
        {
            let turn = kernel.program_turn();
            let _op = run.op().map(|op| turn.enter_op(op));
            turn.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap()).unwrap();
        }
        let hops = subscription.take_all().expect("hops").hops;
        // Everything here runs inside the request's operation, the other process's work included.
        assert!(hops.iter().all(|hop| hop.reason != Some(HopReason::Unrooted)), "{hops:?}");
        let doors: Vec<&TraceHop> = hops.iter().filter(|hop| hop.kind == HopKind::Door).collect();
        let [door] = doors[..] else { panic!("{hops:?}") };
        assert_eq!(run.op(), door.op, "{door:?}");
        assert_eq!(door.outcome, HopOutcome::Ok);
        assert_eq!(door.reason, None);
        assert_eq!(door.event.as_deref(), Some("GO"));
        assert_eq!(door.trait_name.as_deref(), Some("Desk"));
        assert!(door.t_out_ns >= Some(door.t_in_ns), "{door:?}");
        let step = hops.iter().find(|hop| hop.kind == HopKind::Step && hop.trait_name.as_deref() == Some("Desk")).expect("the request's step");
        assert!(door.op.is_some(), "{door:?}");
        assert_eq!(step.op, door.op, "{hops:?}");
    }

    /// EXEC-TRACE-2: a request not admitted is a `refused` hop.
    #[test]
    fn a_refused_request_writes_a_refused_door_hop() {
        let kernel = served_rows();
        let subscription = subscribe(&kernel, Box::new(|| {}));
        let Err(failure) = kernel.program_turn().open_request("Nope", &go_request(), RequestCaller::default()) else { panic!("an unknown orbital opens nothing") };
        let hops = subscription.take_all().expect("hops").hops;
        let [door] = &hops[..] else { panic!("{hops:?}") };
        assert_eq!(door.kind, HopKind::Door);
        assert_eq!(door.outcome, HopOutcome::Refused);
        assert_eq!(door.reason, Some(HopReason::RequestRefused));
        assert_eq!(door.name.as_deref(), Some(failure.code));
    }

    /// EXEC-TRACE-2: a request answered refused at the door names its code and the declared trait, never its event.
    #[test]
    fn a_request_refused_by_answer_names_its_code_and_declared_trait() {
        let kernel = served_rows();
        let subscription = subscribe(&kernel, Box::new(|| {}));
        let door = |request: &EventRequest, caller: RequestCaller| {
            let Ok(Opened::Answered(answer)) = kernel.program_turn().open_request("Work", request, caller) else { panic!("the door answers") };
            assert!(!answer.success);
            let hops = subscription.take_all().expect("hops").hops;
            let [door] = &hops[..] else { panic!("{hops:?}") };
            door.clone()
        };

        let internal = EventRequest { event: "WORK".to_string(), target_trait: Some("Line".to_string()), ..Default::default() };
        let barred = door(&internal, RequestCaller { wire: true, ..Default::default() });
        assert_eq!(barred.name.as_deref(), Some("not-client-sendable"));
        assert_eq!(barred.trait_name.as_deref(), Some("Line"));
        assert_eq!(barred.event, None);
        assert_eq!(barred.declared_by.kind, DeclaredKind::None);

        let undeclared = EventRequest { event: "WORK".to_string(), target_trait: Some("Typed by a client".to_string()), ..Default::default() };
        assert_eq!(door(&undeclared, RequestCaller { wire: true, ..Default::default() }).trait_name, None);

        let mut sidecar = go_request();
        sidecar.payload = Some(from_json_value(&json!({ "_awaitingInit": 3 })).unwrap());
        assert_eq!(door(&sidecar, RequestCaller::default()).name.as_deref(), Some("AWAITING_SIDECAR"));
    }

    /// EXEC-TRACE-1: with no reader no operation is numbered; an unrooted dispatch begins its own.
    #[test]
    fn with_no_subscriber_a_message_is_not_timed() {
        let kernel = rows_kernel(true);
        let dispatch = || {
            kernel.detached_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap()).unwrap();
            kernel.settle_host_work();
        };
        dispatch();
        let subscription = subscribe(&kernel, Box::new(|| {}));
        assert!(subscription.take_all().is_none(), "the unwatched run left hops behind");
        dispatch();
        let hops = subscription.take_all().expect("hops").hops;
        // A host calling the kernel directly roots nothing: the run begins its own operation and its first hop says so,
        // once. It is the kernel's first operation, so the unwatched run numbered none.
        let first = hops.first().expect("the watched run's hops");
        assert_eq!((first.kind, first.reason), (HopKind::Door, Some(HopReason::Unrooted)), "{hops:?}");
        assert_eq!(first.op, Some(crate::kernel::viewer_scope::OpId::of(1)), "{hops:?}");
        assert_eq!(hops.iter().filter(|hop| hop.kind == HopKind::Door).count(), 1, "{hops:?}");
        assert!(hops.iter().any(|hop| hop.kind == HopKind::Sent && hop.op == first.op), "{hops:?}");
    }

    #[test]
    fn a_turn_parked_on_a_host_ask_writes_an_ask_hop_and_an_answer_hop_timed_from_the_park() {
        let kernel = RuntimeKernel::host_asking_kernel();
        let subscription = subscribe(&kernel, Box::new(|| {}));
        let token = kernel.host_token().expect("a host-answered kernel has a runner");
        let reply = kernel.post_hit(Some(token));
        let mut answered = false;
        for _ in 0..8 {
            let (tell, told) = std::sync::mpsc::channel();
            kernel
                .notify_posted(token, reply.landing(), Box::new(move |notice| {
                    let _ = tell.send(notice);
                }))
                .expect("a host-answered kernel is watched");
            kernel.settle_host_work();
            let Ok(Notice::Asking(asked)) = told.try_recv() else { break };
            let replies = kernel
                .posted_requests(asked)
                .iter()
                .map(|pending| IoReply {
                    id: pending.id,
                    answer: match &pending.request {
                        IoRequest::CallService { .. } => {
                            answered = true;
                            IoAnswer::Service(Ok(orbital_core_base::value::Value::Null))
                        }
                        other => crate::resumable::BlockingHost { source: &InMemoryEntityCache::new(), service: None, substrate: None }.answer(other),
                    },
                })
                .collect();
            assert!(kernel.answer_posted(asked, replies), "no turn was parked under {asked}");
        }
        assert!(answered, "control: the service was asked");
        let hops = subscription.take_all().expect("hops").hops;
        let ask = hops.iter().find(|hop| hop.kind == HopKind::Ask).expect("the ask hop");
        assert_eq!(ask.outcome, HopOutcome::Parked);
        let answer = hops.iter().find(|hop| hop.kind == HopKind::Answer && hop.t_in_ns == ask.t_in_ns).expect("the answer, timed from the park");
        assert_eq!(answer.outcome, HopOutcome::Ok);
        assert!(answer.t_out_ns >= Some(answer.t_in_ns), "{answer:?}");
        let step = hops.iter().find(|hop| hop.kind == HopKind::Step && hop.trait_name.as_deref() == Some("View")).expect("the request's step");
        assert!(ask.op.is_some(), "{ask:?}");
        assert!(ask.op == step.op && answer.op == step.op, "{hops:?}");
        // Control: a service call names its effect line's trait. The turn may park first on asks no effect line made
        // (a row read), so the call's own park is the one looked at.
        let asked = hops.iter().find(|hop| hop.kind == HopKind::Ask && hop.declared_by.kind == DeclaredKind::Effect);
        let asked = asked.unwrap_or_else(|| panic!("no ask hop names an effect line: {hops:?}"));
        let told = hops.iter().find(|hop| hop.kind == HopKind::Answer && hop.t_in_ns == asked.t_in_ns).expect("the call's answer");
        for hop in [asked, told] {
            assert_eq!(hop.declared_by.kind, DeclaredKind::Effect, "{hop:?}");
            assert_eq!(hop.declared_by.trait_name.as_deref(), Some("Line"), "{hop:?}");
            assert_eq!(hop.declared_by.event, None, "{hop:?}");
        }
    }

    /// EXEC-TRACE-3: an ask with a call site is declared by that site's trait, not the event.
    #[test]
    fn an_os_ask_with_a_call_site_names_its_trait_on_the_ask_and_answer_hops() {
        let kernel = RuntimeKernel::host_asking_kernel_running(json!(["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }]));
        let subscription = subscribe(&kernel, Box::new(|| {}));
        let token = kernel.host_token().expect("a host-answered kernel has a runner");
        let reply = kernel.post_hit(Some(token));
        let mut sited = false;
        for _ in 0..8 {
            let (tell, told) = std::sync::mpsc::channel();
            kernel
                .notify_posted(token, reply.landing(), Box::new(move |notice| {
                    let _ = tell.send(notice);
                }))
                .expect("a host-answered kernel is watched");
            kernel.settle_host_work();
            let Ok(Notice::Asking(asked)) = told.try_recv() else { break };
            let replies = kernel
                .posted_requests(asked)
                .iter()
                .map(|pending| {
                    sited |= matches!(&pending.request, IoRequest::Os { site: Some(_), .. });
                    IoReply { id: pending.id, answer: crate::resumable::BlockingHost { source: &InMemoryEntityCache::new(), service: None, substrate: None }.answer(&pending.request) }
                })
                .collect();
            assert!(kernel.answer_posted(asked, replies), "no turn was parked under {asked}");
        }
        assert!(sited, "control: the os ask carries a call site");
        let hops = subscription.take_all().expect("hops").hops;
        // The turn may park first on asks no effect line made (a row read): the os ask's own park names the line.
        let ask = hops.iter().find(|hop| hop.kind == HopKind::Ask && hop.declared_by.kind == DeclaredKind::Effect);
        let ask = ask.unwrap_or_else(|| panic!("no ask hop names an effect line: {hops:?}"));
        let answer = hops.iter().find(|hop| hop.kind == HopKind::Answer && hop.t_in_ns == ask.t_in_ns).expect("the answer, timed from the park");
        for hop in [ask, answer] {
            assert_eq!(hop.declared_by.kind, DeclaredKind::Effect, "{hop:?}");
            assert_eq!(hop.declared_by.trait_name.as_deref(), Some("Line"), "{hop:?}");
            assert_eq!(hop.declared_by.event, None, "{hop:?}");
        }
    }

    /// `Desk` sends `WORK` to the keyed row `Line`, a program-wide row another process runs.
    fn served_rows() -> Arc<RuntimeKernel> {
        rows_kernel(false)
    }

    /// [`served_rows`]; `here`, its mailboxes are drained on the calling thread.
    fn rows_kernel(here: bool) -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Job",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
                { "name": "Line", "linkedEntity": "Job",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WORK" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config_on(here));
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let sink = crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            native,
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        );
        let sink = Arc::new(sink);
        handles.completions.set_sink(sink.clone());
        std::mem::forget(sink);
        std::mem::forget(handles);
        kernel
    }

    #[test]
    fn hops_of_an_emit_heard_in_another_process_share_one_operation() {
        let kernel = served_rows();
        let (tell, told) = std::sync::mpsc::channel();
        let subscription = subscribe(&kernel, Box::new(move || {
            let _ = tell.send(());
        }));
        let payload = from_json_value(&json!({ "key": "k1" })).unwrap();
        kernel.detached_turn().dispatch("Desk", None, "GO", payload).unwrap();
        let mut hops: Vec<TraceHop> = Vec::new();
        let of_line = |hop: &TraceHop, kind: HopKind| hop.kind == kind && hop.trait_name.as_deref() == Some("Line");
        while !hops.iter().any(|hop| of_line(hop, HopKind::Step)) {
            told.recv_timeout(std::time::Duration::from_secs(5)).expect("the receiver's step hop");
            hops.extend(subscription.take_all().into_iter().flat_map(|batch| batch.hops));
        }
        let fanout = hops.iter().find(|hop| hop.kind == HopKind::Fanout && hop.event.as_deref() == Some("WORK")).expect("fanout");
        assert_eq!(fanout.declared_by.kind, DeclaredKind::Emit);
        let sent = hops.iter().find(|hop| of_line(hop, HopKind::Sent)).expect("sent");
        assert_eq!(sent.declared_by.kind, DeclaredKind::Listens);
        let unit = hops.iter().find(|hop| of_line(hop, HopKind::Unit)).expect("the receiver's unit");
        let step = hops.iter().find(|hop| of_line(hop, HopKind::Step)).expect("the receiver's step");
        assert!(fanout.op.is_some(), "{fanout:?}");
        assert!([sent, unit, step].iter().all(|hop| hop.op == fanout.op), "{hops:?}");
        let sender = hops.iter().find(|hop| hop.kind == HopKind::Step && hop.trait_name.as_deref() == Some("Desk")).expect("the sender's step");
        assert!([unit, step].iter().all(|hop| hop.process.kind != sender.process.kind), "{hops:?}");
    }

    #[test]
    fn a_message_to_another_process_writes_a_mailbox_hop_between_the_send_and_its_step() {
        let kernel = served_rows();
        let (tell, told) = std::sync::mpsc::channel();
        let subscription = subscribe(&kernel, Box::new(move || {
            let _ = tell.send(());
        }));
        let payload = from_json_value(&json!({ "key": "k1" })).unwrap();
        kernel.detached_turn().dispatch("Desk", None, "GO", payload).unwrap();
        let mut hops: Vec<TraceHop> = Vec::new();
        let line_step = |hop: &TraceHop| hop.kind == HopKind::Step && hop.trait_name.as_deref() == Some("Line");
        while !hops.iter().any(line_step) {
            told.recv_timeout(std::time::Duration::from_secs(5)).expect("the receiver's step hop");
            hops.extend(subscription.take_all().into_iter().flat_map(|batch| batch.hops));
        }
        let step = hops.iter().find(|hop| line_step(hop)).expect("the receiver's step");
        let waited = hops
            .iter()
            .find(|hop| hop.kind == HopKind::Mailbox && hop.process.kind == step.process.kind && hop.op == step.op)
            .expect("the receiver's mailbox hop");
        assert!(step.op.is_some(), "{step:?}");
        assert!(waited.t_out_ns >= Some(waited.t_in_ns), "{waited:?}");
        assert!(waited.seq < step.seq, "{hops:?}");
        assert_eq!((waited.declared_by.kind, waited.declared_by.trait_name.as_deref()), (DeclaredKind::PerKey, Some("Line")), "{waited:?}");
    }

    struct Unread;

    impl LazySource for Unread {
        fn read(&self, file: &str) -> Result<LazyProgram, String> {
            Err(format!("{file}: not read by this test"))
        }
    }

    #[test]
    fn a_loaded_listener_its_guard_refuses_is_a_refused_hop_beside_the_counted_fanout() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let schema = from_json_value(&json!({ "name": "guarded", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Emitter", "emits": [{ "event": "PING" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", {}]] }] } },
                { "name": "Hear",
                  "listens": [{ "event": "PING", "triggers": "HEARD", "guard": ["=", "@payload.ok", true], "source": { "kind": "any" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "HEARD" }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }, { "ref": "Hear" }] }] }] }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let subscription = subscribe(&kernel, Box::new(|| {}));
        kernel.program_turn().dispatch("Emitter", None, "GO", from_json_value(&json!({})).unwrap()).unwrap();
        let hops = subscription.take_all().expect("hops").hops;
        let fanout = hops.iter().find(|hop| hop.kind == HopKind::Fanout && hop.event.as_deref() == Some("PING")).expect("fanout");
        assert_eq!(fanout.listeners, Some(1));
        let skipped = hops.iter().find(|hop| hop.kind == HopKind::ListenerSkipped).expect("skipped");
        assert_eq!(skipped.trait_name.as_deref(), Some("Hear"));
        assert_eq!(skipped.outcome, HopOutcome::Declined);
        assert_eq!(skipped.reason, Some(HopReason::ListenGuardRefused));
        assert_eq!(skipped.declared_by.kind, DeclaredKind::Guard);
        assert_eq!((skipped.event.as_deref(), skipped.declared_by.event.as_deref()), (Some("PING"), Some("PING")));
    }

    /// EXEC-TRACE-2: a `listens` guard saying no is `declined`.
    #[test]
    fn a_listener_its_guard_leaves_out_is_a_skipped_hop_naming_the_guard() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.set_lazy_source(Arc::new(Unread));
        let listens = json!([{ "event": "PING", "triggers": "HEARD", "guard": ["=", "@payload.ok", true], "source": { "kind": "any" } }]);
        let schema = from_json_value(&json!({ "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Emitter",
                    "emits": [{ "event": "PING" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", {}]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }] }],
            "lazyPages": [{ "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb",
                "traits": [{ "name": "Hear", "dispatchMode": "persistedAwaited", "listens": listens, "embeds": [] }] }] }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let subscription = subscribe(&kernel, Box::new(|| {}));
        kernel.program_turn().dispatch("Emitter", None, "GO", from_json_value(&json!({})).unwrap()).unwrap();
        let hops = subscription.take_all().expect("hops").hops;
        let skipped = hops.iter().find(|hop| hop.kind == HopKind::ListenerSkipped).expect("skipped");
        assert_eq!(skipped.trait_name.as_deref(), Some("Hear"));
        assert_eq!((skipped.outcome, skipped.reason), (HopOutcome::Declined, Some(HopReason::ListenGuardRefused)));
        assert_eq!(skipped.declared_by.kind, DeclaredKind::Guard);
        assert_eq!((skipped.event.as_deref(), skipped.declared_by.event.as_deref()), (Some("PING"), Some("PING")));
    }

    /// Route pages in order: `Open` (no access line, Board), `Members` (authenticated, Vault and Board), `Public`
    /// (public, Sign), `Item` (`/items/:id`, Item), `Pairs` and `Twins` (parameterised, both Pair); a boot page places
    /// Clock. Board's FLIP and Vault's UNSEAL are external inputs. The client session `tab` is already set up, signed
    /// out.
    fn paged_kernel() -> Arc<RuntimeKernel> {
        let rendered = |name: &str, event: &str| {
            json!({ "name": name, "linkedEntity": "Rec", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": event, "input": matches!(name, "Board" | "Vault") }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "button", "label": name, "action": event }]] },
                    { "from": "idle", "to": "idle", "event": event }] } })
        };
        let clock = json!({ "name": "Clock", "linkedEntity": "Rec", "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }, { "from": "idle", "to": "idle", "event": "TICK" }] } });
        let schema = from_json_value(&json!({ "name": "Paged", "typeContractVersion": 1, "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [rendered("Board", "FLIP"), rendered("Vault", "UNSEAL"), rendered("Sign", "WAVE"), rendered("Item", "PICK"), rendered("Pair", "SWAP"), clock],
            "pages": [
                { "name": "Open", "path": "/open", "traits": [{ "ref": "Board" }] },
                { "name": "Members", "path": "/members", "access": "authenticated", "traits": [{ "ref": "Vault" }, { "ref": "Board" }] },
                { "name": "Public", "path": "/public", "access": "public", "traits": [{ "ref": "Sign" }] },
                { "name": "Item", "path": "/items/:id", "traits": [{ "ref": "Item" }] },
                { "name": "Pairs", "path": "/pairs/:id", "traits": [{ "ref": "Pair" }] },
                { "name": "Twins", "path": "/twins/:id", "traits": [{ "ref": "Pair" }] },
                { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Clock" }] }
            ] }] }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(schema).unwrap();
        let setup = EventRequest { client_id: Some("tab".to_string()), mount: Some(Vec::new()), ..Default::default() };
        // On the program's own door: the client channel refuses an empty batch with no route before admitting it.
        let opened = kernel.program_turn().open_request("Shop", &setup, RequestCaller::default());
        assert!(matches!(opened, Ok(Opened::Run(_))), "an empty mount sets the session up");
        kernel
    }

    fn wire() -> RequestCaller {
        RequestCaller { wire: true, ..Default::default() }
    }

    fn client_event(trait_name: Option<&str>, event: &str) -> EventRequest {
        EventRequest { event: event.to_string(), target_trait: trait_name.map(str::to_string), client_id: Some("tab".to_string()), ..Default::default() }
    }

    fn client_mount(trait_name: &str, route: Option<&str>) -> EventRequest {
        EventRequest {
            mount: Some(vec![MountSeed { r#trait: trait_name.to_string(), event: LifecycleEvent::Init }]),
            route: route.map(str::to_string),
            ..client_event(None, "INIT")
        }
    }

    /// The one Door hop `request` writes, and whether the door let it run.
    fn door_of(kernel: &RuntimeKernel, request: &EventRequest, caller: RequestCaller) -> (bool, TraceHop) {
        let subscription = subscribe(kernel, Box::new(|| {}));
        let ran = matches!(kernel.program_turn().open_request("Shop", request, caller), Ok(Opened::Run(_)));
        let hops = subscription.take_all().expect("hops").hops;
        let mut doors = hops.into_iter().filter(|hop| hop.kind == HopKind::Door);
        let door = doors.next().expect("a door hop");
        assert!(doors.next().is_none(), "one door hop for one request");
        (ran, door)
    }

    /// The hop's outcome, and what declared it: kind, page, trait and event.
    fn assert_door(door: &TraceHop, outcome: HopOutcome, kind: DeclaredKind, page: Option<&str>, trait_name: Option<&str>, event: Option<&str>) {
        assert_eq!(door.outcome, outcome, "{door:?}");
        assert_eq!(door.reason, (outcome == HopOutcome::Refused).then_some(HopReason::RequestRefused), "{door:?}");
        assert_eq!(door.declared_by.kind, kind, "{door:?}");
        assert_eq!(door.declared_by.page.as_deref(), page, "{door:?}");
        assert_eq!((door.trait_name.as_deref(), door.declared_by.trait_name.as_deref()), (trait_name, trait_name), "{door:?}");
        // A hop that cites no declaration still names its declared event, with nothing on its `declared_by`.
        let cited = event.filter(|_| kind != DeclaredKind::None);
        assert_eq!((door.event.as_deref(), door.declared_by.event.as_deref()), (event, cited), "{door:?}");
    }

    /// EXEC-TRACE-3: a door hop names the declaring page line.
    #[test]
    fn a_targeted_event_names_the_page_that_admitted_it() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_event(Some("Board"), "FLIP"), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::PagePlacement, Some("Open"), Some("Board"), Some("FLIP"));
        let (ran, door) = door_of(&kernel, &client_event(Some("Sign"), "WAVE"), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::PageAccess, Some("Public"), Some("Sign"), Some("WAVE"));
    }

    #[test]
    fn a_refused_event_names_the_page_that_barred_it() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_event(Some("Vault"), "UNSEAL"), wire());
        assert!(!ran, "{door:?}");
        assert_door(&door, HopOutcome::Refused, DeclaredKind::PageAccess, Some("Members"), Some("Vault"), None);
    }

    #[test]
    fn a_refused_start_names_the_page_that_barred_it() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_mount("Vault", None), wire());
        assert!(!ran, "{door:?}");
        assert_door(&door, HopOutcome::Refused, DeclaredKind::PageAccess, Some("Members"), Some("Vault"), None);
    }

    #[test]
    fn a_mount_names_the_page_at_its_route() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_mount("Board", Some("/open")), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::PagePlacement, Some("Open"), None, Some("INIT"));
    }

    #[test]
    fn a_mount_several_pages_could_open_names_none() {
        let kernel = paged_kernel();
        kernel.host_turn(Some("tab")).bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        let (ran, door) = door_of(&kernel, &client_mount("Board", None), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::None, None, None, Some("INIT"));
    }

    #[test]
    fn a_mount_at_a_parameterised_route_names_the_only_page_that_could_open_it() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_mount("Item", Some("/items/42")), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::PagePlacement, Some("Item"), None, Some("INIT"));
        // So does a route that is another page's path: only one page binds the seed.
        let (ran, door) = door_of(&kernel, &client_mount("Sign", Some("/open")), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::PageAccess, Some("Public"), None, Some("INIT"));
    }

    #[test]
    fn a_mount_at_a_parameterised_route_several_pages_could_open_names_none() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_mount("Pair", Some("/pairs/42")), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::None, None, None, Some("INIT"));
    }

    #[test]
    fn a_mount_of_no_seeds_names_no_page() {
        let kernel = paged_kernel();
        let request = EventRequest { mount: Some(Vec::new()), route: Some("/open".to_string()), ..client_event(None, "") };
        let (ran, door) = door_of(&kernel, &request, wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::None, None, None, None);
    }

    #[test]
    fn a_client_input_names_the_page_that_admitted_or_barred_it() {
        let kernel = paged_kernel();
        let caller = || RequestCaller { input: true, wire: true, ..Default::default() };
        let (ran, door) = door_of(&kernel, &client_event(Some("Board"), "FLIP"), caller());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::PagePlacement, Some("Open"), Some("Board"), Some("FLIP"));
        let (ran, door) = door_of(&kernel, &client_event(Some("Vault"), "UNSEAL"), caller());
        assert!(!ran, "{door:?}");
        assert_door(&door, HopOutcome::Refused, DeclaredKind::PageAccess, Some("Members"), Some("Vault"), None);
    }

    #[test]
    fn a_refused_event_left_to_its_handlers_names_the_barring_page() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_event(None, "UNSEAL"), wire());
        assert!(!ran, "{door:?}");
        assert_door(&door, HopOutcome::Refused, DeclaredKind::PageAccess, Some("Members"), Some("Vault"), None);
    }

    #[test]
    fn a_mount_only_one_page_can_open_names_it() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_mount("Sign", None), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::PageAccess, Some("Public"), None, Some("INIT"));
    }

    #[test]
    fn control_a_boot_trait_names_no_page() {
        let kernel = paged_kernel();
        let request = EventRequest { event: "TICK".to_string(), target_trait: Some("Clock".to_string()), ..Default::default() };
        let (ran, door) = door_of(&kernel, &request, RequestCaller::default());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::Transition, None, Some("Clock"), Some("TICK"));
    }

    #[test]
    fn control_an_event_naming_no_trait_names_no_page() {
        let kernel = paged_kernel();
        let (ran, door) = door_of(&kernel, &client_event(None, "FLIP"), wire());
        assert!(ran, "{door:?}");
        assert_door(&door, HopOutcome::Ok, DeclaredKind::None, None, None, Some("FLIP"));
    }

    #[test]
    fn control_with_nobody_reading_hops_the_door_decides_the_same() {
        let requests = [
            client_event(Some("Board"), "FLIP"),
            client_event(Some("Sign"), "WAVE"),
            client_event(Some("Vault"), "UNSEAL"),
            client_mount("Vault", None),
            client_mount("Board", Some("/open")),
            client_mount("Sign", None),
            client_event(None, "FLIP"),
        ];
        let answers = |watched: bool| {
            let kernel = paged_kernel();
            let _subscription = watched.then(|| subscribe(&kernel, Box::new(|| {})));
            requests
                .iter()
                .map(|request| match kernel.program_turn().open_request("Shop", request, wire()) {
                    Ok(Opened::Run(_)) => "run",
                    Ok(Opened::Answered(answer)) if answer.success => "answered",
                    Ok(Opened::Answered(_)) => "refused",
                    Err(failure) => failure.code,
                })
                .collect::<Vec<_>>()
        };
        let unwatched = answers(false);
        assert_eq!(unwatched, ["run", "run", "refused", "refused", "run", "run", "run"]);
        assert_eq!(answers(true), unwatched);
    }
}
