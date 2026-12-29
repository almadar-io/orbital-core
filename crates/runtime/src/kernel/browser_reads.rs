//! The fields of each frame the browser reads (EXEC-DIST-8) and what a client may send (G-CROSS-959), from the
//! program's one client origin table (`orbital_core_base::client_origin`), built once per registration.
//! `client_view` narrows a delta's ops to the reads; `client_refusal` is the client gate.

use super::*;
use crate::effects::frame_delta::{FrameDelta, FrameOp};
use orbital_core_base::client_origin::{client_origin, ClientOrigin};
use orbital_core_base::runs_on::Residence;

pub use orbital_core_base::client_origin::BrowserFields;

/// What the browser can use of a program, built once per registration: the fields it reads of each frame key, and
/// the events some effect's pattern prop names (`client_view` keeps such an emit).
pub(super) struct BrowserFacts {
    pub(super) reads: HashMap<String, BrowserFields>,
    /// The fields of each frame key a step the browser runs writes (EXEC-DIST-11).
    pub(super) writes: HashMap<String, BrowserFields>,
    pub(super) pattern_events: HashSet<String>,
    /// The payload fields the steps a `(trait, triggers)` listener delivers to read (EXEC-DIST-8, G-CROSS-470).
    pub(super) payload_reads: HashMap<(String, String), BrowserFields>,
    /// Why a client may send each (trait, event) it may send (G-CROSS-959).
    pub(super) origin: ClientOrigin,
    /// The steps and ticks that save rows (EXEC-CONC-8).
    pub(super) saves: orbital_core_base::client_origin::Saves,
    /// The traits with a declared step or tick whose leg runs over browser-stored rows (EXEC-DIST-6).
    store_traits: Result<HashSet<String>, String>,
}

impl RuntimeKernel {
    /// What the browser can use of the program, built on first use after a registration.
    pub(super) fn browser_facts(&self) -> Arc<BrowserFacts> {
        let program = self.program();
        Arc::clone(program.facts.browser_reads.get_or_init(|| Arc::new(self.build_browser_facts(&program))))
    }

    fn build_browser_facts(&self, program: &super::program_snapshot::ProgramSnapshot) -> BrowserFacts {
        let origin = self.client_origin_table(program);
        let mut reads: HashMap<String, BrowserFields> = HashMap::new();
        for (trait_name, fields) in &origin.reads {
            reads.entry(self.trait_frame_key(trait_name)).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(fields);
            reads.entry(trait_name.clone()).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(fields);
        }
        let mut writes: HashMap<String, BrowserFields> = HashMap::new();
        for (trait_name, fields) in &origin.writes {
            writes.entry(self.trait_frame_key(trait_name)).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(fields);
            writes.entry(trait_name.clone()).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(fields);
        }
        let payload_reads = payload_reads_of(program.trait_definitions.values());
        let store_traits = store_traits_of(program);
        let traits: Vec<&TraitDefinition> = program.trait_definitions.values().map(|def| def.as_ref()).collect();
        let residence = Residence::of_entities(program.entity_definitions.values()).with_operator_sites(Arc::clone(&program.operator_sites));
        let saves = orbital_core_base::client_origin::Saves::of(&traits, &residence, super::lazy::pending_listens(program));
        BrowserFacts { reads, writes, pattern_events: origin.pattern_events.clone(), payload_reads, origin, saves, store_traits }
    }

    /// Whether `event` on `trait_name` needs a server, itself or by a step its emits reach (EXEC-DIST-6). A trait this
    /// kernel does not hold may.
    pub(super) fn needs_server(&self, trait_name: &str, event: &str) -> bool {
        let program = self.program();
        if !program.trait_definitions.contains_key(trait_name) {
            return true;
        }
        let steps = program.facts.server_steps.get_or_init(|| {
            let traits: Vec<&TraitDefinition> = program.trait_definitions.values().map(|def| def.as_ref()).collect();
            let residence = Residence::of_entities(program.entity_definitions.values()).with_operator_sites(Arc::clone(&program.operator_sites));
            orbital_core_base::client_origin::steps_needing_server(&traits, &residence, super::lazy::unheld_host_listens(&program))
        });
        steps.get(trait_name).is_some_and(|events| events.contains(event))
    }

    /// A trait this client holds mounted that posts legs to the kernel keeping the browser's rows, if any.
    pub(crate) fn mounted_store_trait(&self) -> Result<Option<String>, String> {
        let facts = self.browser_facts();
        let mounted = facts.store_traits.as_ref().map_err(Clone::clone)?.iter().filter(|name| self.trait_mounted(name)).min();
        Ok(mounted.cloned())
    }

    /// The program's client origin table, over the registered traits, the traits a route page places and the
    /// declared external inputs.
    fn client_origin_table(&self, registered: &super::program_snapshot::ProgramSnapshot) -> ClientOrigin {
        let defs: Vec<Arc<TraitDefinition>> = registered.trait_definitions.values().cloned().collect();
        let traits: Vec<&TraitDefinition> = defs.iter().map(|def| def.as_ref()).collect();
        let residence = Residence::of_entities(registered.entity_definitions.values()).with_operator_sites(Arc::clone(&registered.operator_sites));
        let inputs = registered.external_inputs().into_iter().map(|input| (input.trait_name, input.event));
        client_origin(&traits, &residence, &registered.route_page_traits(Self::lazy_routed_traits_of(registered)), inputs)
    }

    /// `{ entries, credentialRefusals, patternListeners }`. `patternListeners` is `[{ event, trait }]` sorted: each
    /// trait whose rendered pattern subscribes to an event by a literal prop (EXEC-QUEUE-7), the table delivery looks up.
    /// The first two are each `[{ trait, event, origin }]` sorted by trait and event: every (trait,
    /// event) a client may send and why, and every credentialed step a client would reach and the kernel refuses
    /// (G-CROSS-959). The lint index reads it (`program/read { origin }`), so `orb validate` reads the gate's own table.
    pub fn client_origin_fact(&self) -> Value {
        let facts = self.browser_facts();
        let rows = |list: Vec<(&str, &str, orbital_core_base::client_origin::Origin)>| -> Value {
            Value::array(
                list.into_iter()
                    .map(|(trait_name, event, origin)| {
                        Value::object(ValueMap::from_iter([
                            ("trait".into(), Value::string(trait_name)),
                            ("event".into(), Value::string(event)),
                            ("origin".into(), Value::string(origin.as_str())),
                        ]))
                    })
                    .collect::<Vec<Value>>(),
            )
        };
        let mut listeners: Vec<(&str, &str)> =
            facts.origin.pattern_listeners.iter().flat_map(|(event, names)| names.iter().map(move |name| (event.as_str(), name.as_str()))).collect();
        listeners.sort_unstable();
        let listeners: Vec<Value> = listeners
            .into_iter()
            .map(|(event, name)| Value::object(ValueMap::from_iter([("event".into(), Value::string(event)), ("trait".into(), Value::string(name))])))
            .collect();
        Value::object(ValueMap::from_iter([
            ("entries".into(), rows(facts.origin.entries())),
            ("credentialRefusals".into(), rows(facts.origin.credential_refusals())),
            ("patternListeners".into(), Value::array(listeners)),
        ]))
    }

    /// Whether a client may send `event` to `trait_name`: a step the browser can run (EXEC-DIST-8) or a declared
    /// external input (G-CROSS-959).
    pub(super) fn client_can_send(&self, trait_name: &str, event: &str) -> bool {
        self.browser_facts().origin.can_send(trait_name, event)
    }

    /// The refusal of a client's request for `event` to `trait_name`, or none when a client may send it (G-CROSS-959).
    /// One check for the client channel and for a `program/step` request played as a client.
    pub(crate) fn client_refusal(&self, trait_name: &str, event: &str) -> Option<EventResponse> {
        (!self.client_can_send(trait_name, event)).then(|| EventResponse::not_client_sendable(trait_name, event))
    }

    /// `delta` narrowed to what the browser reads (EXEC-DIST-8), but a stateless host's unversioned delta, which is the
    /// state its browser carries back.
    pub(super) fn browser_frames(&self, delta: &mut FrameDelta) {
        if delta.session.is_none() && !self.settings.stateful.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let facts = self.browser_facts();
        let keep = |frame: &str, fields: &mut ValueMap| {
            let key = frame.split('\u{1e}').next().unwrap_or(frame);
            if let Some(read) = facts.reads.get(key) {
                if tracing::enabled!(target: "almadar:trace:delivery", tracing::Level::TRACE) {
                    for field in fields.keys().filter(|field| !read.keeps(field.as_str())) {
                        tracing::trace!(target: "almadar:trace:delivery", trait_name = key, field = field.as_str(), receiver = "browser", reason = "field-not-read-by-browser", "frame field dropped");
                    }
                }
                fields.retain(|field, _| read.keeps(field.as_str()));
            }
        };
        for op in &mut delta.ops {
            match op {
                FrameOp::Put { frame, fields } => keep(frame, fields),
                FrameOp::Set { frames } => frames.iter_mut().for_each(|(frame, fields)| keep(frame, fields)),
                FrameOp::Del { .. } | FrameOp::Clear | FrameOp::State { .. } => {}
            }
        }
        delta.ops.retain(|op| !matches!(op, FrameOp::Set { frames } if frames.iter().all(|(_, f)| f.is_empty())));
        for op in &mut delta.ops {
            if let FrameOp::Set { frames } = op {
                frames.retain(|(_, fields)| !fields.is_empty());
            }
        }
    }
}

/// The `@payload` fields `expr` reads; a bare `@payload` (or any use other than `@payload.field`) is the whole payload.
fn read_payload(expr: &SExpression, named: &mut HashSet<String>, whole: &mut bool) {
    match expr {
        SExpression::String(text) => {
            let bytes = text.as_bytes();
            let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            for (at, _) in text.match_indices("@payload") {
                if at > 0 && ident(bytes[at - 1]) {
                    continue;
                }
                let rest = &bytes[at + "@payload".len()..];
                match rest.first() {
                    Some(b) if ident(*b) => {}
                    Some(b'.') if rest.get(1).is_some_and(|b| ident(*b)) => {
                        let len = rest[1..].iter().take_while(|b| ident(**b)).count();
                        named.insert(String::from_utf8_lossy(&rest[1..1 + len]).into_owned());
                    }
                    _ => *whole = true,
                }
            }
        }
        SExpression::Array(items) => items.iter().for_each(|item| read_payload(item, named, whole)),
        SExpression::Object(fields) => fields.values().for_each(|value| read_payload(value, named, whole)),
        _ => {}
    }
}

fn store_traits_of(program: &super::program_snapshot::ProgramSnapshot) -> Result<HashSet<String>, String> {
    let residence = Residence::of_entities(program.entity_definitions.values()).with_operator_sites(Arc::clone(&program.operator_sites));
    let mut found = HashSet::new();
    for (name, def) in program.trait_definitions.iter() {
        let steps = def.state_machine.transitions.iter().flat_map(|step| step.effects.iter().flatten());
        for effect in steps.chain(def.ticks.iter().flatten().flat_map(|tick| &tick.effects)) {
            let touches = orbital_core_base::runs_on::expr_leg_touches(effect, &residence).map_err(|e| format!("{name}: {e}"))?;
            if touches.iter().any(|touch| touch.browser_rows) {
                found.insert(name.clone());
                break;
            }
        }
    }
    Ok(found)
}

/// Per `(listening trait, triggered event)`: what a delivery's payload is read for. A listener's own guard, `per` key and
/// payload mapping read the emit's payload; with a mapping the step sees the mapped payload, else the step's guard,
/// effects and ensures (a server-site effect's included: the superset never drops a read) read it.
fn payload_reads_of<'d>(defs: impl Iterator<Item = &'d Arc<TraitDefinition>>) -> HashMap<(String, String), BrowserFields> {
    let mut out: HashMap<(String, String), BrowserFields> = HashMap::new();
    for def in defs {
        for listen in def.listens.iter().flatten() {
            let triggers = listen.triggers.as_ref().map_or_else(|| orbital_core_base::schema::types::split_event_address(&listen.event).0, |t| t.to_string());
            let (mut named, mut whole) = (HashSet::new(), false);
            listen.guard.iter().chain(listen.key.iter()).for_each(|e| read_payload(e, &mut named, &mut whole));
            match &listen.payload_mapping {
                Some(mapping) => mapping.values().for_each(|e| read_payload(e, &mut named, &mut whole)),
                None => {
                    for transition in def.state_machine.transitions.iter().filter(|t| t.event == triggers) {
                        transition.guard.iter().for_each(|e| read_payload(e, &mut named, &mut whole));
                        transition.effects.iter().flatten().for_each(|e| read_payload(e, &mut named, &mut whole));
                        transition.ensures.iter().flatten().for_each(|e| read_payload(e, &mut named, &mut whole));
                    }
                }
            }
            // The listener's declared payload is validated on delivery, so its fields stay even when no step reads them.
            for declared in def.state_machine.events.iter().flatten().filter(|declared| declared.key == triggers) {
                declared.payload_schema.iter().flat_map(|fields| fields.iter()).for_each(|field| {
                    named.insert(field.name.clone());
                });
            }
            let reads = if whole { BrowserFields::All } else { BrowserFields::Named(named) };
            out.entry((def.name.clone(), triggers)).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(&reads);
        }
    }
    out
}

impl RuntimeKernel {
    /// The payload fields the browser reads of `emitted`, or `None` when it reads the whole payload: an emit the browser
    /// uses for any reason but a client-run listener (a client emitter, a persist success, a pattern prop, an external
    /// contract) is whole; else the union of what each browser-run listener's delivery reads (EXEC-DIST-8).
    pub(super) fn browser_payload_reads(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Option<HashSet<String>> {
        let source = emitted.source.as_ref()?;
        let emitter = source.r#trait.as_deref()?;
        if source.persist_success == Some(true) {
            return None;
        }
        let facts = self.browser_facts();
        if facts.pattern_events.contains(&emitted.event) {
            return None;
        }
        let defs = self.program().trait_definitions.clone();
        let emitter_def = defs.get(emitter)?;
        if self.dispatch_mode_of(emitter_def) != DispatchMode::PersistedAwaited {
            return None;
        }
        let external = emitter_def.emits.as_ref().is_some_and(|contracts| {
            contracts.iter().any(|c| {
                c.event == emitted.event
                    && matches!(c.scope, Some(orbital_core_base::schema::types::EventScope::External))
            })
        });
        if external {
            return None;
        }
        let mut keep: HashSet<String> = HashSet::new();
        for listener in self.program().listeners.matching(&emitted.event, source) {
            let browser_run = defs.get(&listener.trait_name).is_some_and(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
                && !self.program_wide(&listener.trait_name);
            if !browser_run {
                continue;
            }
            match facts.payload_reads.get(&(listener.trait_name.clone(), listener.triggers.clone()))? {
                BrowserFields::All => return None,
                BrowserFields::Named(names) => keep.extend(names.iter().cloned()),
            }
        }
        Some(keep)
    }
}
