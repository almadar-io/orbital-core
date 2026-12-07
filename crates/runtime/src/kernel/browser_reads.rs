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
    pub(super) pattern_events: HashSet<String>,
    /// Why a client may send each (trait, event) it may send (G-CROSS-959).
    pub(super) origin: ClientOrigin,
}

impl RuntimeKernel {
    /// What the browser can use of the program, built on first use after a registration.
    pub(super) fn browser_facts(&self) -> Arc<BrowserFacts> {
        let program = self.program();
        if let Some(facts) = program.browser_reads.read().as_ref() {
            return Arc::clone(facts);
        }
        let origin = self.client_origin_table(&program);
        let mut reads: HashMap<String, BrowserFields> = HashMap::new();
        for (trait_name, fields) in &origin.reads {
            reads.entry(self.trait_frame_key(trait_name)).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(fields);
            reads.entry(trait_name.clone()).or_insert_with(|| BrowserFields::Named(HashSet::new())).union(fields);
        }
        let facts = Arc::new(BrowserFacts { reads, pattern_events: origin.pattern_events.clone(), origin });
        *program.browser_reads.write() = Some(Arc::clone(&facts));
        facts
    }

    /// The program's client origin table, over the registered traits, the traits a route page places and the
    /// declared external inputs.
    fn client_origin_table(&self, registered: &super::program_snapshot::ProgramSnapshot) -> ClientOrigin {
        let defs: Vec<Arc<TraitDefinition>> = registered.trait_definitions.values().cloned().collect();
        let traits: Vec<&TraitDefinition> = defs.iter().map(|def| def.as_ref()).collect();
        let residence = Residence::of_entities(registered.entity_definitions.values());
        let inputs = registered.external_inputs().into_iter().map(|input| (input.trait_name, input.event));
        client_origin(&traits, &residence, &registered.route_page_traits(self.lazy_routed_traits()), inputs)
    }

    /// `{ entries, credentialRefusals }`, each `[{ trait, event, origin }]` sorted by trait and event: every (trait,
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
        Value::object(ValueMap::from_iter([
            ("entries".into(), rows(facts.origin.entries())),
            ("credentialRefusals".into(), rows(facts.origin.credential_refusals())),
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
