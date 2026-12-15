//! The cascade: a step's follow-ups, listener targets, repaints, and the sources stamped on emits.

use super::*;

impl RuntimeKernel {
    /// Find every listener reacting to `event` from `source_trait`, evaluate each guard +
    /// payload mapping against `source_payload`, and push `(listener_trait, triggers, payload)`
    /// targets for the cascade queue.
    /// What a processed step queues next: the trait's own emits it handles from its new
    /// state (the same-trait cascade, Runtime Spec 5.3, which runs before any fan-out)
    /// and every listener target of the dispatched event and of each emit.
    pub(super) fn step_followups(
        &self,
        trait_name: &str,
        event: &str,
        payload: &Value,
        result: Option<&ProcessEventResult>,
        direct_scopes: &[String],
        fans_out: bool,
    ) -> StepFollowups {
        let source = self.emit_source_on(
            trait_name,
            result.map_or(RUNTIME_SINGLETON, |r| r.entity_id.as_str()),
        );
        let mut own: Vec<CascadeItem> = Vec::new();
        let mut fanned = Vec::new();
        let mut consumed_emits = Vec::new();
        if fans_out {
            self.collect_listener_targets(
                &source,
                trait_name,
                event,
                payload,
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
                    r.executed && self.trait_handles(trait_name, &r.new_state, emitted)
                });
                if result.is_some_and(|r| r.executed) && self.heard_off_client(emitted, &source) {
                    if let Some(collector) = self.server_leg_collector() {
                        collector.delegate_as(trait_name, &er.effect);
                    }
                }
                let (own_before, fanned_before) = (own.len(), fanned.len());
                self.emit_followup(
                    trait_name,
                    &source,
                    handled,
                    er.completion,
                    emitted,
                    ep,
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
            for item in fanned
                .iter_mut()
                .filter(|i| i.listen_key.is_none() && i.row.is_none())
            {
                item.row = Some(RUNTIME_SINGLETON.to_string());
            }
        }
        if let Some(result) = result.filter(|r| r.executed) {
            let mut repaints = self.first_repaints(trait_name, result);
            repaints.append(&mut own);
            own = repaints;
        }
        StepFollowups {
            own,
            fanned,
            consumed_emits,
        }
    }

    /// The re-renders a step's composition calls for: each capture child of `trait_name` that the fired
    /// arm's effects compose, to be re-fired under the step's payload, on either role.
    pub(super) fn first_repaints(
        &self,
        trait_name: &str,
        result: &ProcessEventResult,
    ) -> Vec<CascadeItem> {
        let Some(children) = self.capture_children.read().get(trait_name).cloned() else {
            return Vec::new();
        };
        let Some(def) = self
            .registry
            .trait_definitions
            .read()
            .get(trait_name)
            .cloned()
        else {
            return Vec::new();
        };
        let authored: Vec<&SExpression> =
            result.effect_runs.iter().map(|run| &run.effect).collect();
        let composed = super::callsite_capture::embedded_by_effects(&def, &authored);
        let payload = match result.payload.as_ref() {
            Value::Null => Value::object(ValueMap::default()),
            other => other.clone(),
        };
        let visited = Arc::new(orbital_core_base::sync::Mutex::new(HashSet::new()));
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
            own: false,
        }
    }

    /// What one `emit` queues: the emitter's own arm for it (when `handled`, the same-trait
    /// cascade) and every listener target.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_followup(
        &self,
        trait_name: &str,
        source: &BusEventSource,
        handled: bool,
        completion: bool,
        emitted: &str,
        payload: &Value,
        own: &mut Vec<CascadeItem>,
        fanned: &mut Vec<CascadeItem>,
    ) {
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
                own: true,
            });
        }
        let fanned_before = fanned.len();
        self.collect_listener_targets(source, trait_name, emitted, payload, &[], fanned);
        for item in &mut fanned[fanned_before..] {
            item.completion = completion;
        }
    }

    /// The `@config` root a listener's guard reads: the listening trait's own resolved config defaults.
    pub(super) fn listener_config(&self, trait_name: &str) -> Result<Value, Fault> {
        let user = self.session_user()?;
        let def = self
            .registry
            .trait_definitions
            .read()
            .get(trait_name)
            .cloned();
        let Some(def) = def else {
            return Ok(Value::Null);
        };
        Ok(self.step_config(&def, &user))
    }

    /// Whether an orbital the client program leaves out listens for `event` from `source` (`_metadata.serverListens`,
    /// matched by the delivery's own source rule): only the host can deliver it, so the emitting step is server work.
    pub(super) fn heard_off_client(&self, event: &str, source: &BusEventSource) -> bool {
        self.server_listen_index().get(event).is_some_and(|rows| {
            rows.iter().any(|(declared, orbital)| {
                orbital_core_base::listen_match::matches_listen_source(
                    declared.as_ref(),
                    orbital,
                    source,
                )
            })
        })
    }

    fn server_listen_index(&self) -> Arc<ServerListenIndex> {
        if let Some(index) = self.registry.server_listen_index.read().as_ref() {
            return Arc::clone(index);
        }
        let mut held = self.registry.server_listen_index.write();
        if let Some(index) = held.as_ref() {
            return Arc::clone(index);
        }
        let mut index = ServerListenIndex::new();
        for server in self.registry.server_listens.read().iter() {
            let (pattern, declared) = match &server.listen.source {
                Some(declared) => (server.listen.event.clone(), Some(declared.clone())),
                None => orbital_core_base::schema::types::split_event_address(&server.listen.event),
            };
            index
                .entry(pattern)
                .or_default()
                .push((declared, server.orbital.clone()));
        }
        let index = Arc::new(index);
        *held = Some(Arc::clone(&index));
        index
    }

    /// Whether this executed step of `trait_name` emitted an event only the host can deliver ([`Self::heard_off_client`]):
    /// its own server work, told apart from another step of the same trait.
    pub(super) fn step_emits_off_client(
        &self,
        trait_name: &str,
        result: &ProcessEventResult,
    ) -> bool {
        result.executed
            && {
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
            && (result
                .effect_results
                .iter()
                .any(|r| matches!(r.outcome, EffectOutcome::Delegated(_)))
                || self.step_emits_off_client(trait_name, result))
    }

    /// Whether `trait_name` has an arm for `event` from `state`.
    pub(super) fn trait_handles(&self, trait_name: &str, state: &str, event: &str) -> bool {
        self.registry
            .trait_definitions
            .read()
            .get(trait_name)
            .is_some_and(|d| {
                d.state_machine
                    .transitions
                    .iter()
                    .any(|tr| tr.event == event && tr.from.matches(state))
            })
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
        let listeners = self.local_only(self.listener_manager.matching(event, source));
        let listeners = self.without_browser_listeners(listeners);
        let listeners = self.on_open_page(event, listeners);
        for listener in &listeners {
            if let Err(error) = self.ensure_trait_loaded(&listener.trait_name) {
                tracing::error!(trait_name = %listener.trait_name, %error, "lazy listener not loaded; its delivery fails");
            }
        }
        if listeners.is_empty() {
            return;
        }
        let evaluator = Evaluator::new();
        let shared = Arc::new(source_payload.clone());
        let ctx = listeners
            .iter()
            .any(|l| l.payload_mapping.is_some())
            .then(|| {
                BindingContextBuilder::new()
                    .payload(source_payload.clone())
                    .build()
            });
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
                    Arc::new(envelope::mapped_listen_payload(
                        &evaluator,
                        ctx,
                        l.payload_mapping.as_deref(),
                        source_payload,
                    )),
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
                row: (l.key.is_none() && source.instance_key.is_some())
                    .then(|| RUNTIME_SINGLETON.to_string()),
                listen_key: l.key.map(|expr| ListenKey {
                    expr,
                    emitter: source_trait.to_string(),
                }),
                asker: None,
                own: false,
            });
        }
    }

    /// The event names `value`'s pattern props name (registry kind `event`, `event-ref`, `event-listen`,
    /// `event-list`, `event-map`); `dynamic` is set when one names its event by an expression or a binding.
    pub(super) fn pattern_event_props(
        value: &serde_json::Value,
        out: &mut HashSet<String>,
        dynamic: &mut bool,
    ) {
        use orbital_core_base::language::pattern_props::PATTERN_EVENT_NAME_PROPS;
        let mut name = |named: Option<&serde_json::Value>, out: &mut HashSet<String>| match named {
            Some(serde_json::Value::String(event)) if !event.starts_with('@') => {
                out.insert(event.clone());
            }
            None | Some(serde_json::Value::Null) => {}
            Some(_) => *dynamic = true,
        };
        match value {
            serde_json::Value::Object(map) => {
                let props = map
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|pattern| PATTERN_EVENT_NAME_PROPS.get(pattern));
                for (prop, (kind, field)) in props.into_iter().flatten() {
                    let Some(named) = map.get(*prop) else {
                        continue;
                    };
                    match (*kind, named) {
                        ("event" | "event-ref" | "event-listen", named) => name(Some(named), out),
                        ("event-list", serde_json::Value::Array(items))
                            if items.first().is_some_and(serde_json::Value::is_string) =>
                        {
                            name(Some(named), out)
                        }
                        ("event-list", serde_json::Value::Array(items)) => {
                            items.iter().for_each(|item| name(item.get(*field), out))
                        }
                        ("event-map", serde_json::Value::Object(entries)) => {
                            entries.values().for_each(|entry| name(Some(entry), out))
                        }
                        _ => name(Some(named), out),
                    }
                }
                map.values()
                    .for_each(|v| Self::pattern_event_props(v, out, dynamic));
            }
            serde_json::Value::Array(items) => items
                .iter()
                .for_each(|v| Self::pattern_event_props(v, out, dynamic)),
            _ => {}
        }
    }

    /// The orbital that declares `trait_name`.
    pub fn orbital_of_trait(&self, trait_name: &str) -> Option<String> {
        self.emit_source(trait_name).orbital
    }

    /// Record which payload fields each of `trait_def`'s emit contracts declares as a sealed type, once at load.
    pub(super) fn register_sealed_emit_fields(&self, trait_def: &TraitDefinition) {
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
        let mut table_held = self.registry.sealed_emit_fields.write();
        let table = Arc::make_mut(&mut *table_held);
        if by_event.is_empty() {
            table.remove(&trait_def.name);
        } else {
            table.insert(trait_def.name.clone(), by_event);
        }
    }

    /// What a host may see of `payload`, an emit of `event` from `trait_name`: a field its contract declares as a
    /// sealed type becomes `{ sealed: <type> }`, its claims never leaving the kernel (EXEC-IDENTITY-2). Decided from
    /// the declared type table, not from the value.
    pub fn redact_sealed_payload(
        &self,
        trait_name: &str,
        event: &str,
        payload: &mut Option<Value>,
    ) {
        let table = self.registry.sealed_emit_fields.read();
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
            let crate::effects::live_push::StreamItemPayload::Event(emitted) = &mut item.payload
            else {
                continue;
            };
            if let Some(trait_name) = emitted
                .source
                .as_ref()
                .and_then(|source| source.r#trait.clone())
            {
                self.redact_sealed_payload(
                    &trait_name,
                    &emitted.event.clone(),
                    &mut emitted.payload,
                );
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
            source.event_id = self
                .registry
                .trait_definitions
                .read()
                .get(&trait_name)
                .and_then(|def| def.emits.as_ref())
                .and_then(|emits| emits.iter().find(|e| e.event == emitted.event))
                .and_then(|contract| contract.event_id.clone());
        }
    }

    /// The envelope this trait stamps on its emits: `{ orbital, trait }` plus the ids the schema carries.
    pub(super) fn emit_source(&self, trait_name: &str) -> BusEventSource {
        let mut source = BusEventSource::from_trait(trait_name);
        let schemas = self.registry.schemas.read();
        let homes = self.registry.trait_homes.read();
        let Some((schema, index)) = homes.get(trait_name) else {
            return source;
        };
        if let Some(orbital) = schemas.get(schema).and_then(|s| s.orbitals.get(*index)) {
            source.orbital = Some(orbital.name.clone());
            source.orbital_id = orbital.id.clone();
            let found = orbital
                .traits
                .iter()
                .find(|r| r.trait_name() == Some(trait_name));
            if let Some(TraitReference::Inline(def)) = found {
                source.trait_id = def.id.clone();
            }
        }
        source
    }

    /// INIT seeds for the traits listed on the pages of every registered program, in program
    /// then page then trait order, each trait once. `keep` selects the pages.
    /// On a host, the listeners a browser runs itself are left to it (EXEC-ENDPOINT-3a): a `[client]` trait a route
    /// page places or a route page trait embeds. A `[client]` trait on no route (a `boot` or `stdio` endpoint) has no browser, so the host runs it.
    pub(super) fn without_browser_listeners(
        &self,
        listeners: Vec<crate::listener::ListenerInfo>,
    ) -> Vec<crate::listener::ListenerInfo> {
        if self.effect_executor.environment().is_client() || self.runs_client_traits() {
            return listeners;
        }
        let client_only: HashSet<String> = {
            let defs = self.registry.trait_definitions.read();
            listeners
                .iter()
                .filter(|l| self.is_client_only_in(&defs, &l.trait_name))
                .map(|l| l.trait_name.clone())
                .collect()
        };
        if client_only.is_empty() {
            return listeners;
        }
        let routed = self.route_page_traits();
        listeners
            .into_iter()
            .filter(|l| !(client_only.contains(&l.trait_name) && routed.contains(&l.trait_name)))
            .collect()
    }

    /// The `[client]` traits a browser runs (EXEC-ENDPOINT-3a): the ones a route page places or a route page trait
    /// embeds. A host leaves every delivery to them to the browser ([`Self::without_browser_listeners`]).
    /// EXEC-QUEUE-14: a browser-run trait a route page places hears a listen only while that page is the session's page.
    /// A server-run trait is held to no page on any kernel: the server serves every page, and the browser only relays it.
    fn on_open_page(
        &self,
        event: &str,
        listeners: Vec<crate::listener::ListenerInfo>,
    ) -> Vec<crate::listener::ListenerInfo> {
        if event == crate::effects::response::LifecycleEvent::Mount.as_str()
            || event == orbital_core_base::bus_event::UNMOUNT_EVENT
        {
            return listeners;
        }
        let Some(page) = self.session_page() else {
            return listeners;
        };
        let placement = self.page_placement();
        let Some(open) = placement.by_page.get(&*page) else {
            return listeners;
        };
        listeners
            .into_iter()
            .filter(|l| {
                !placement.browser_run.contains(&l.trait_name) || open.contains(&l.trait_name)
            })
            .collect()
    }

    fn page_placement(&self) -> Arc<PagePlacement> {
        if let Some(placement) = self.registry.page_placement.read().as_ref() {
            return Arc::clone(placement);
        }
        let by_page: HashMap<String, HashSet<String>> = self
            .placed_by_route_page()
            .into_iter()
            .map(|(page, placed)| (page, placed.into_iter().collect()))
            .collect();
        let placed: HashSet<String> = by_page.values().flatten().cloned().collect();
        let browser_run = {
            let defs = self.registry.trait_definitions.read();
            placed
                .iter()
                .filter(|name| self.is_client_only_in(&defs, name))
                .cloned()
                .collect()
        };
        let placement = Arc::new(PagePlacement {
            browser_run,
            by_page,
        });
        *self.registry.page_placement.write() = Some(Arc::clone(&placement));
        placement
    }

    pub(crate) fn browser_run_traits(&self) -> HashSet<String> {
        if self.runs_client_traits() {
            return HashSet::new();
        }
        let routed = self.route_page_traits();
        let defs = self.registry.trait_definitions.read();
        routed
            .into_iter()
            .filter(|name| self.is_client_only_in(&defs, name))
            .collect()
    }

    fn is_client_only_in(&self, defs: &HashMap<String, Arc<TraitDefinition>>, name: &str) -> bool {
        let mode = match defs.get(name) {
            Some(d) => Some(self.dispatch_mode_of(d)),
            None => self.lazy_trait_mode(name),
        };
        mode == Some(DispatchMode::HybridClientOnly)
    }
}

/// The browser-run traits route pages place, and each route page's placed traits (EXEC-QUEUE-14).
pub(crate) struct PagePlacement {
    browser_run: HashSet<String>,
    by_page: HashMap<String, HashSet<String>>,
}

/// The host-run listens a client program leaves out, by event: each one's declared source and orbital (EXEC-DIST-2).
pub(crate) type ServerListenIndex = HashMap<
    String,
    Vec<(
        Option<orbital_core_base::schema::types::ListenSource>,
        String,
    )>,
>;
