//! The cascade: a step's follow-ups, listener targets, repaints, and the sources stamped on emits.

use super::*;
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
        children
            .into_iter()
            .filter(|child| composed.contains(child))
            .map(|child| {
                Self::repaint_item(
                    child,
                    RepaintJob {
                        composed_with: payload.clone(),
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
            payload_digest: None,
            delivery: null_payload(),
            source_payload: null_payload(),
            listen_guard: None,
            fans_out: false,
            repaint: Some(job),
            completion: false,
            listen_key: None,
            row: None,
            asker: None,
            asker_row: None,
            own: false,
        }
    }

    /// Whether an orbital the client program leaves out listens for `event` from `source` (`_metadata.serverListens`,
    /// matched by the delivery's own source rule): only the host can deliver it, so the emitting step is server work.
    pub(super) fn heard_off_client(&self, event: &str, source: &BusEventSource) -> bool {
        self.server_listen_index().get(event).is_some_and(|rows| {
            rows.iter().any(|(declared, orbital)| {
                orbital_core_base::listen_match::matches_listen_source(declared.as_ref(), orbital, source)
            })
        })
    }

    /// The program's `server_listens` by event, built on first use; a registration publishes a snapshot with none.
    fn server_listen_index(&self) -> Arc<ServerListenIndex> {
        let program = self.program();
        if let Some(index) = program.server_listen_index.read().as_ref() {
            return Arc::clone(index);
        }
        let mut held = program.server_listen_index.write();
        if let Some(index) = held.as_ref() {
            return Arc::clone(index);
        }
        let mut index = ServerListenIndex::new();
        for server in program.server_listens.iter() {
            let (pattern, declared) = match &server.listen.source {
                Some(declared) => (server.listen.event.to_string(), Some(declared.clone())),
                None => orbital_core_base::schema::types::split_event_address(&server.listen.event),
            };
            index.entry(pattern).or_default().push((declared, server.orbital.clone()));
        }
        let index = Arc::new(index);
        *held = Some(Arc::clone(&index));
        index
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
        self.emit_source(trait_name).orbital
    }

    /// The source of the declared emission of `event` that reaches `target` of `orbital`. `named` only says which of
    /// several such traits fired; it never picks the judge, the row gate judges by all of them ([`Self::heard_beside`]).
    pub(crate) fn relayed_emitter(&self, orbital: &str, target: &str, event: &str, named: Option<&str>) -> Option<BusEventSource> {
        if self.orbital_of_trait(target).as_deref() != Some(orbital) {
            return None;
        }
        let program = self.program();
        let mut emitters = program.trait_definitions.keys().filter(|name| self.hears(target, name, event));
        let first = emitters.next()?;
        let emitter = match emitters.next() {
            None => first,
            Some(_) => program.trait_definitions.keys().find(|name| Some(name.as_str()) == named && self.hears(target, name, event))?,
        };
        Some(self.emit_source(emitter))
    }

    /// Whether `emitter` declares `event` and it reaches `target`: by a `listens` of `target`, or `target`'s own arm.
    fn hears(&self, target: &str, emitter: &str, event: &str) -> bool {
        let program = self.program();
        let (Some(taker), Some(sender)) = (program.trait_definitions.get(target), program.trait_definitions.get(emitter)) else {
            return false;
        };
        if !sender.emits.iter().flat_map(|emits| emits.iter()).any(|contract| contract.event == event) {
            return false;
        }
        if target == emitter && taker.state_machine.transitions.iter().any(|t| t.event == event) {
            return true;
        }
        let Some(heard) = program.listeners.all().get(target) else { return false };
        let source = self.emit_source(emitter);
        heard.iter().any(|l| l.triggers == event && l.event_pattern == event && l.matches_source(&source))
    }

    /// Whether some trait hears `event` from both `stamped` and `other`, so a relayed post stamped `stamped` may be
    /// `other`'s emission.
    pub(super) fn heard_beside(&self, stamped: &str, other: &str, event: &str) -> bool {
        self.program().trait_definitions.keys().any(|target| self.hears(target, stamped, event) && self.hears(target, other, event))
    }

    /// The source of a firing of the declared or armed tick `tick` of `trait_name` in `orbital`.
    pub(crate) fn relayed_tick_source(&self, orbital: &str, trait_name: &str, tick: &str) -> Option<BusEventSource> {
        let declared = self.tick_of(trait_name, tick).is_some() || self.is_armed_tick(tick);
        (declared && self.orbital_of_trait(trait_name).as_deref() == Some(orbital)).then(|| self.emit_source(trait_name))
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

    /// [`Self::redact_sealed_payload`] for the events of a dispatch stream.
    pub fn redact_stream_items(&self, items: &mut [crate::effects::live_push::StreamItem]) {
        for item in items {
            let crate::effects::live_push::StreamItemPayload::Event(emitted) = &mut item.payload else {
                continue;
            };
            if let Some(trait_name) = emitted.source.as_ref().and_then(|source| source.r#trait.clone()) {
                self.redact_sealed_payload(&trait_name, &emitted.event, &mut emitted.payload);
            }
        }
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
        if let Some(source) = program.emit_sources.read().get(trait_name) {
            return source.clone();
        }
        let source = Self::build_emit_source(&program, trait_name);
        program.emit_sources.write().insert(trait_name.to_string(), source.clone());
        source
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
        let defs = self.program().trait_definitions.clone();
        if self.effect_executor.environment().is_client() {
            return names.filter(|name| !self.is_client_only_in(&defs, name)).map(str::to_string).collect();
        }
        self.host_leaves(&defs, names)
    }

    /// Of `names`, the `[client]` traits a route page places or a route page trait embeds: a host serving a browser leaves them to it.
    fn host_leaves<'a>(&self, defs: &HashMap<String, Arc<TraitDefinition>>, names: impl Iterator<Item = &'a str>) -> HashSet<String> {
        let mut client_only: HashSet<String> = names.filter(|name| self.is_client_only_in(defs, name)).map(str::to_string).collect();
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
        let defs = self.program().trait_definitions.clone();
        self.host_leaves(&defs, defs.keys().map(String::as_str))
    }

    fn is_client_only_in(&self, defs: &HashMap<String, Arc<TraitDefinition>>, name: &str) -> bool {
        let mode = match defs.get(name) {
            Some(d) => Some(self.dispatch_mode_of(d)),
            None => self.lazy_trait_mode(name),
        };
        mode == Some(DispatchMode::HybridClientOnly)
    }

    /// The browser-run traits route pages place, and each route page's placed traits, built on first use from the
    /// program's snapshot; a registration publishes a snapshot with none (EXEC-QUEUE-15).
    fn page_placement(&self) -> Arc<PagePlacement> {
        let program = self.program();
        if let Some(placement) = program.page_placement.read().as_ref() {
            return Arc::clone(placement);
        }
        let by_page: HashMap<String, HashSet<String>> =
            self.placed_by_route_page().into_iter().map(|(page, placed)| (page, placed.into_iter().collect())).collect();
        let placed: HashSet<String> = by_page.values().flatten().cloned().collect();
        let browser_run = {
            let defs = program.trait_definitions.clone();
            placed.iter().filter(|name| self.is_client_only_in(&defs, name)).cloned().collect()
        };
        let placement = Arc::new(PagePlacement { browser_run, by_page });
        *program.page_placement.write() = Some(Arc::clone(&placement));
        placement
    }
}

impl crate::kernel::Turn<'_> {
    /// EXEC-QUEUE-15: a browser-run trait a route page places hears a listen only while that page is the turn's session's
    /// page. A server-run trait is held to no page on any kernel: the server serves every page, and the browser only relays it.
    fn on_open_page(&self, event: &str, listeners: Vec<crate::listener::ListenerInfo>) -> Vec<crate::listener::ListenerInfo> {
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
                self.emit_followup(
                    Emitted { trait_name, source: &source, event: emitted, payload: ep, facts: facts.as_ref() },
                    handled,
                    er.completion,
                    &mut own,
                    &mut fanned,
                );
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
                payload_digest: None,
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
        let listeners = self.kernel().local_only(self.kernel().program().listeners.matching(event, source));
        let listeners = self.kernel().without_browser_listeners(listeners);
        let listeners = self.on_open_page(event, listeners);
        let islands = self.islands();
        let listeners: Vec<_> = listeners
            .into_iter()
            .filter(|listener| self.kernel().pending_listener_guard_admits(listener, source_payload, &self.steps(), islands.as_ref()))
            .filter(|listener| match self.kernel().ensure_trait_loaded(&listener.trait_name) {
                Ok(()) => true,
                Err(_) if self.kernel().host_reads_lazy_files() => {
                    tracing::debug!(trait_name = %listener.trait_name, "lazy listener skipped: its host reads the page's file when it opens, and none opened");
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
        let evaluator = Evaluator::new();
        let shared = Arc::new(source_payload.clone());
        let ctx = listeners
            .iter()
            .any(|l| l.payload_mapping.is_some())
            .then(|| self.listen_mapping_context(source_payload, facts));
        let delivery = Arc::new(delivery_record_value(event, source_payload, source));
        let shared_digest = Arc::new(std::sync::OnceLock::new());
        for l in listeners {
            // `direct_scopes` already received this very event as a seed scope on the embed
            // chain; a same-name route back to one of them is that delivery again.
            if l.triggers == event && direct_scopes.contains(&l.trait_name) {
                continue;
            }
            let (mapped, payload_digest) = match (&l.payload_mapping, &ctx) {
                (Some(_), Some(ctx)) => (
                    Arc::new(envelope::mapped_listen_payload(&evaluator, ctx, l.payload_mapping.as_deref(), source_payload)),
                    None,
                ),
                _ => (Arc::clone(&shared), Some(Arc::clone(&shared_digest))),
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
                payload_digest,
                delivery: Arc::clone(&delivery),
                source_payload: Arc::clone(&shared),
                listen_guard: l.guard,
                fans_out: false,
                repaint: None,
                completion: false,
                row: (l.key.is_none() && source.instance_key.is_some()).then(|| RUNTIME_SINGLETON.to_string()),
                listen_key: l.key.map(|expr| ListenKey { expr, emitter: source_trait.to_string() }),
                asker: None,
                asker_row: None,
                own: false,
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
