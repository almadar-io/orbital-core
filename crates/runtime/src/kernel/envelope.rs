//! Cross-unit delivery of an `emit` (EXEC-QUEUE-9, `docs/Almadar_Sandbox.md` Contracts 1). With a `unit` and a
//! `deployment`, an `emit` whose declared listener is placed in another unit leaves the local worklist as an
//! [`IoRequest::Deliver`] ask; a refusal comes back to the emitter as `DELIVERY_REJECTED`. The inbound side judges
//! an [`Envelope`] and runs it as a fresh dispatch carrying its hop and causal id.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::listener::ListenerInfo;
use crate::resumable::DeliverAsk;
use orbital_core_base::envelope::{
    envelope_id, Accepted, DeliverRefusal, DeliverRefusalKind, DeliveryRefused, Envelope,
    EnvelopeVerdict, InstanceRef, DELIVERY_REJECTED, HOP_CAP,
};
use orbital_core_base::schema::sexpr::SObject;

/// The envelope a dispatch runs under: its sequence number, the inbound envelope it is the handling of (none for
/// an external event) and how many deliveries earlier units of the dispatch committed.
#[derive(Debug, Default)]
pub(crate) struct Origin {
    pub(super) seq: u64,
    pub(super) inbound: Option<Inbound>,
    pub(super) emits: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct Inbound {
    pub(super) causal_id: String,
    pub(super) hop: u32,
}

#[derive(Default)]
pub(crate) struct Deliveries {
    seen: HashMap<String, SenderWindow>,
}

/// How many of one sender's dispatches the receiver remembers envelope ids for.
pub(crate) const ENVELOPE_WINDOW: usize = 1024;

/// What a receiver remembers of one sender: the ids it accepted for its most recent dispatches, and the newest
/// dispatch sequence it let go of. An envelope from a dispatch at or below that floor is refused as a duplicate.
#[derive(Default)]
pub(crate) struct SenderWindow {
    floor: Option<u64>,
    ids: std::collections::BTreeMap<u64, HashSet<String>>,
}

impl SenderWindow {
    fn admit(&mut self, seq: u64, id: &str) -> bool {
        if self.floor.is_some_and(|floor| seq <= floor) {
            return false;
        }
        if !self.ids.entry(seq).or_default().insert(id.to_string()) {
            return false;
        }
        while self.ids.len() > ENVELOPE_WINDOW {
            let Some((oldest, _)) = self.ids.pop_first() else { break };
            self.floor = Some(oldest);
        }
        true
    }

    fn len(&self) -> usize {
        self.ids.values().map(HashSet::len).sum()
    }

    fn release(&mut self, seq: u64, id: &str) {
        if let Some(ids) = self.ids.get_mut(&seq) {
            ids.remove(id);
            if ids.is_empty() {
                self.ids.remove(&seq);
            }
        }
    }
}

/// An admitted envelope whose dispatch failed: its id is forgotten, so the sender's retry is admitted, not `Duplicate`.
#[derive(Clone)]
pub(crate) struct AdmittedId {
    deliveries: Arc<RwLock<Deliveries>>,
    sender: String,
    seq: u64,
    id: String,
}

impl AdmittedId {
    pub(crate) fn new(deliveries: Arc<RwLock<Deliveries>>, sender: &str, seq: u64, id: &str) -> Self {
        Self { deliveries, sender: sender.to_string(), seq, id: id.to_string() }
    }

    pub(crate) fn release(&self) {
        if let Some(window) = self.deliveries.write().seen.get_mut(&self.sender) {
            window.release(self.seq, &self.id);
        }
    }
}

impl Deliveries {
    pub(crate) fn seen_count(&self) -> usize {
        self.seen.values().map(SenderWindow::len).sum()
    }
}

/// An inbound envelope that was admitted: the traits to deliver it to, and the origin its dispatch carries.
pub(super) struct Admitted {
    pub(super) targets: Vec<String>,
    pub(super) inbound: Inbound,
}

/// What a listen's `with` mapping reads besides the payload: the viewer and the entity of the step that emitted.
pub(super) struct ListenFacts<'a> {
    pub(super) user: &'a Value,
    pub(super) emitted_by: &'a ProcessEventResult,
}

impl crate::kernel::Turn<'_> {
    /// The context a listen's `with` mapping is evaluated in: the emitted payload, the dispatch's instant and, when a
    /// step emitted it, that step's `@user` and `@entity`; the language and its texts are the dispatch's, as in a step.
    pub(super) fn listen_mapping_context(&self, source_payload: &Value, facts: Option<&ListenFacts<'_>>) -> BindingContext {
        self.mapping_context(source_payload, facts.map(|facts| (facts.user, facts.emitted_by.entity_data.to_value())))
    }

    /// [`Self::listen_mapping_context`] over the emitter's `@user` and `@entity`.
    pub(super) fn mapping_context(&self, source_payload: &Value, emitter: Option<(&Value, Value)>) -> BindingContext {
        let builder = BindingContextBuilder::new().payload(source_payload.clone()).now(self.entry_ms() as f64);
        let mut ctx = match emitter {
            Some((user, entity)) => builder.user(user.clone()).entity(entity).build(),
            None => builder.build(),
        };
        self.apply_viewer_i18n(&mut ctx);
        self.meter(&mut ctx);
        ctx
    }
}

/// Why a listen's delivery is refused when its step would run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MappingFailed {
    /// A field of its `with` did not evaluate.
    Field { field: String, error: String },
    /// What the server mapped of a posted delivery breaks the trigger's declaration.
    Payload(String),
}

impl MappingFailed {
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Field { field, error } => format!("`with` field `{field}` failed: {error}"),
            Self::Payload(refusal) => refusal.clone(),
        }
    }
}

/// `source_payload` through a listener's `with` mapping: the payload the listener's trigger is delivered with, or the
/// first field that failed (EXEC-QUEUE-3).
pub(crate) fn mapped_listen_payload(
    evaluator: &Evaluator,
    ctx: &BindingContext,
    mapping: Option<&SObject>,
    source_payload: &Value,
) -> Result<Value, MappingFailed> {
    let Some(mapping) = mapping else {
        return Ok(source_payload.clone());
    };
    let mut mapped = ValueMap::default();
    for (key, expr) in mapping {
        let value = evaluator
            .evaluate(expr, ctx)
            .map_err(|error| MappingFailed::Field { field: key.to_string(), error: error.to_string() })?;
        mapped.insert(key.to_string().into(), value);
    }
    Ok(Value::object(mapped))
}

impl crate::kernel::Turn<'_> {
    /// [`mapped_listen_payload`] for the listener `trait_name`: `base` with `@config` bound to the listener's.
    pub(super) fn mapped_for_listener(
        &self,
        base: &BindingContext,
        trait_name: &str,
        mapping: Option<&SObject>,
        source_payload: &Value,
    ) -> Result<Value, MappingFailed> {
        if mapping.is_none() {
            return Ok(source_payload.clone());
        }
        let mut ctx = base.clone();
        if let Some(definition) = self.program().trait_definitions.get(trait_name).cloned() {
            let config = self.step_config(&definition, &ctx.user, None);
            ctx.set_config(config);
        }
        mapped_listen_payload(&Evaluator::new(), &ctx, mapping, source_payload)
    }

    /// The listens of `trait_name`'s input `event` the server itself judges for a posted delivery: those that hear what a
    /// browser-run emitter sent (EXEC-QUEUE-3, EXEC-DIST-17). Empty for every other delivery.
    pub(super) fn posted_listens(&self, trait_name: &str, event: &str, record: &DeliveryRecord) -> Vec<ListenerInfo> {
        if self.kernel().effect_executor.environment().is_client() || self.kernel().browser_placed(trait_name) {
            return Vec::new();
        }
        let Some(emitter) = record.source.r#trait.as_deref() else { return Vec::new() };
        if self.kernel().trait_dispatch_mode(emitter) != Some(DispatchMode::HybridClientOnly) {
            return Vec::new();
        }
        let mut heard = self.program().listeners.matching(&record.event, &record.source);
        heard.retain(|l| l.trait_name == trait_name && l.triggers == event);
        heard
    }

    /// Whether a listen the server judges a posted delivery by has a `with`: the owner then checks the payload that
    /// mapping makes, after the listen's `when`, and the door checks none.
    pub(super) fn posted_maps(&self, trait_name: &str, event: &str, record: &DeliveryRecord) -> bool {
        self.posted_listens(trait_name, event, record).iter().any(|l| l.payload_mapping.is_some())
    }

    /// The verdict of an envelope whose payload does not satisfy what `targets` declare for its event.
    pub(super) fn envelope_payload_refusal(&self, envelope: &Envelope, targets: &[String]) -> Option<EnvelopeVerdict> {
        let refusal = self.kernel().payload_rejection(targets.iter().map(|t| (t.as_str(), envelope.event.as_str())), &envelope.payload)?;
        tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, id = %envelope.id, %refusal, "envelope:payload-invalid");
        self.kernel().refusals.note(super::refusals::RefusalKind::EntryPayload);
        Some(EnvelopeVerdict::Rejected(DeliverRefusal { kind: DeliverRefusalKind::PayloadInvalid, id: envelope.id.clone() }))
    }
}

/// A listening envelope with no payload, as one whose `with` failed is sent: checked once its listen is judged.
pub(super) fn listen_unmapped(envelope: &Envelope) -> bool {
    envelope.listen.is_some() && envelope.payload.is_null()
}

impl RuntimeKernel {
    pub(super) fn register_placement(next: &mut super::program_snapshot::ProgramSnapshot, schema: &OrbitalSchema) {
        let Some(deployment) = &schema.deployment else {
            return;
        };
        let placement = Arc::make_mut(&mut next.placement);
        for (unit, orbitals) in deployment {
            for orbital in orbitals {
                placement.insert(orbital.clone(), unit.clone());
            }
        }
    }

    /// Whether `orbital` is placed in a unit other than this kernel's. False without a configured unit or a
    /// placement of `orbital`: a program with no `deployment` keeps every delivery local.
    pub(super) fn is_remote(&self, orbital: &str) -> bool {
        let Some(unit) = self.config.unit.as_deref() else {
            return false;
        };
        self.program().placement.get(orbital).is_some_and(|placed| placed != unit)
    }

    /// `listeners` without those placed in another unit: those are reached by an envelope, never by the worklist.
    pub(super) fn local_only(&self, listeners: Vec<ListenerInfo>) -> Vec<ListenerInfo> {
        if self.config.unit.is_none() {
            return listeners;
        }
        listeners
            .into_iter()
            .filter(|listener| !self.is_remote(&listener.orbital))
            .collect()
    }

    /// A new operation, numbered by this kernel.
    pub(crate) fn mint_op(&self) -> super::viewer_scope::OpId {
        super::viewer_scope::OpId::of(self.settings.next_op()).in_kernel(self.kernel_number())
    }

    /// The operation of work that begins one: numbered only while someone reads this kernel's hops, so with no reader a
    /// root costs one load and its work carries none.
    pub(crate) fn root_op(&self) -> Option<super::viewer_scope::OpId> {
        self.settings.trace_switch.hops_on().then(|| self.mint_op())
    }

    pub(super) fn next_dispatch_origin(&self) -> Origin {
        Origin {
            seq: self.dispatch_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
            inbound: None,
            emits: 0,
        }
    }

    fn orbital_traits(&self, orbital: &str) -> Option<Vec<String>> {
        self.program().schemas.values().find_map(|schema| {
            schema.orbitals.iter().find(|o| o.name == orbital).map(|o| {
                o.traits
                    .iter()
                    .filter_map(|reference| reference.trait_name().map(str::to_string))
                    .collect()
            })
        })
    }

}

impl crate::kernel::KernelError {
    /// The key refusal this error carries, as `{ code, trait, event }`: the reason and where the delivery was going, apart
    /// from its envelope id, which numbers the dispatch it was refused in and so differs between kernels.
    pub(crate) fn key_issue(&self) -> Option<Value> {
        let crate::kernel::KernelError::KeyRefused { refused, .. } = self else { return None };
        let mut issue = ValueMap::default();
        issue.insert("code".into(), Value::string(refused.reason.as_str().to_string()));
        issue.insert("trait".into(), Value::string(refused.to.trait_name.clone().unwrap_or_default()));
        issue.insert("event".into(), Value::string(refused.event.clone()));
        Some(Value::object(issue))
    }
}

impl crate::kernel::Turn<'_> {
    /// The sequence number of the dispatch whose unit is running, `None` outside one.
    pub(super) fn held_dispatch(&self) -> Option<u64> {
        self.scratch().held_origin.read().as_ref().map(|origin| origin.seq)
    }

    pub(super) fn hold_origin(&self, origin: &mut Origin) {
        *self.scratch().held_origin.write() = Some(std::mem::take(origin));
    }

    /// Give the held origin back to its run. A unit that did not commit hands back the delivery count it began with.
    pub(super) fn release_origin(&self, origin: &mut Origin, committed_from: u32, committed: bool) {
        let mut held = self.scratch().held_origin.write().take().unwrap_or_default();
        if !committed {
            held.emits = committed_from;
        }
        *origin = held;
    }

    /// The refusal of a delivery of `event` to `trait_name` for `reason`, numbered in the dispatch whose unit is running.
    pub(super) fn refusal_of(&self, trait_name: &str, event: &str, reason: DeliverRefusalKind) -> DeliveryRefused {
        let instance = self.kernel().config.unit.clone().unwrap_or_default();
        let (seq, ordinal) = {
            match self.scratch().held_origin.write().as_mut() {
                Some(held) => {
                    let at = (held.seq, held.emits);
                    held.emits += 1;
                    at
                }
                None => (0, 0),
            }
        };
        let causal_id = format!("{instance}#{seq}");
        DeliveryRefused {
            id: envelope_id(&instance, &causal_id, seq, ordinal),
            to: InstanceRef {
                instance,
                orbital: self.kernel().orbital_of_trait(trait_name).unwrap_or_default(),
                trait_name: Some(trait_name.to_string()),
            },
            event: event.to_string(),
            reason,
            causal_id,
        }
    }

    /// Queue the `DELIVERY_REJECTED` of `refused` for the declared listeners of `emitter`, whose emit `source` names.
    pub(super) fn queue_refusal(&self, source: &BusEventSource, emitter: &str, refused: &DeliveryRefused, out: &mut Vec<CascadeItem>) {
        self.collect_listener_targets(source, emitter, DELIVERY_REJECTED, &refused.payload(), &[], out);
    }

    /// Ask the host to deliver each `emit` of the step whose declared listener is placed in another unit, in
    /// result order then listener registration order. A refusal is recorded on the emit's result as a
    /// [`DeliveryRefused`]; the returned message is the step's failure when nothing the emitter's listens would
    /// hear the `DELIVERY_REJECTED`. `None` also when the step is suspended on an unanswered ask.
    /// A host-dispatched event's fan-out to listeners in other units: one envelope each, as [`Self::deliver_remote_emits`]
    /// sends an emit's; the refusal message when one refused and nothing listens for the rejection.
    pub(super) fn deliver_remote_seed(&self, trait_name: &str, event: &str, payload: &Value) -> Option<String> {
        let mut seed = [EffectResult::executed(Effect::Emit { event: event.to_string(), payload: payload.clone() })];
        self.deliver_remote_emits(trait_name, false, &mut seed)
    }

    /// A step that runs outside a dispatch unit has no origin to number an envelope with, so an emit whose declared
    /// listener is placed in another unit cannot be delivered: the step fails naming it, never dropping it silently (G-ORB-326).
    fn refuse_unoriginated_remote_emits(&self, trait_name: &str, results: &[EffectResult]) -> Option<String> {
        let source = self.kernel().emit_source(trait_name);
        let undelivered: Vec<&str> = results
            .iter()
            .filter_map(|result| match &result.effect {
                Effect::Emit { event, .. } => Some(event.as_str()),
                _ => None,
            })
            .filter(|event| {
                self.program().listeners.matching(event, &source).iter().any(|listener| self.kernel().is_remote(&listener.orbital))
            })
            .collect();
        (!undelivered.is_empty()).then(|| {
            format!(
                "emit of '{}' has a listener placed in another unit, but this step runs outside a dispatch unit and carries no delivery origin, so it was not delivered",
                undelivered.join("', '")
            )
        })
    }

    pub(super) fn deliver_remote_emits(
        &self,
        trait_name: &str,
        follow_on: bool,
        results: &mut [EffectResult],
    ) -> Option<String> {
        let unit = self.kernel().config.unit.as_deref()?;
        if self.program().placement.is_empty() {
            return None;
        }
        let origin = {
            let scratch = self.scratch();
            let held = scratch.held_origin.read();
            held.as_ref().map(|held| (held.seq, held.emits, held.inbound.clone()))
        };
        let Some((seq, base, inbound)) = origin else {
            return self.refuse_unoriginated_remote_emits(trait_name, results);
        };
        let source = self.kernel().emit_source(trait_name);
        let from_orbital = source.orbital.clone()?;
        let hop = inbound.as_ref().map_or(0, |inbound| inbound.hop) + 1;
        let mut causal_id = inbound.map(|inbound| inbound.causal_id);
        let mut ordinal = base;
        let mut refusals: Vec<(usize, DeliveryRefused)> = Vec::new();
        for (index, result) in results.iter().enumerate() {
            let Effect::Emit { event, payload } = &result.effect else {
                continue;
            };
            let remote: Vec<ListenerInfo> = self
                .kernel().program()
                .listeners
                .matching(event, &source)
                .into_iter()
                .filter(|listener| self.kernel().is_remote(&listener.orbital))
                .collect();
            if remote.is_empty() {
                continue;
            }
            let ctx = self.listen_mapping_context(payload, None);
            for listener in remote {
                let Some(to_unit) = self.program().placement.get(&listener.orbital).cloned()
                else {
                    continue;
                };
                let causal = causal_id
                    .get_or_insert_with(|| format!("{unit}#{seq}"))
                    .clone();
                let envelope = Envelope {
                    id: envelope_id(unit, &causal, seq, ordinal),
                    from: InstanceRef {
                        instance: unit.to_string(),
                        orbital: from_orbital.clone(),
                        trait_name: Some(trait_name.to_string()),
                    },
                    to: InstanceRef {
                        instance: to_unit,
                        orbital: listener.orbital.clone(),
                        trait_name: Some(listener.trait_name.clone()),
                    },
                    event: listener.triggers.clone(),
                    // A failed mapping sends no payload: the receiver refuses it once its `when` admits.
                    payload: self
                        .mapped_for_listener(&ctx, &listener.trait_name, listener.payload_mapping.as_deref(), payload)
                        .unwrap_or(Value::Null),
                    causal_id: causal,
                    hop,
                    seq,
                    listen: (listener.guard.is_some() || listener.payload_mapping.is_some())
                        .then(|| orbital_core_base::envelope::EnvelopeListen { event: event.clone(), payload: payload.clone() }),
                };
                ordinal += 1;
                let refusal = if hop > HOP_CAP {
                    Some(DeliverRefusal {
                        kind: DeliverRefusalKind::HopCap,
                        id: envelope.id.clone(),
                    })
                } else {
                    let site = CallSite {
                        orbital: Some(from_orbital.clone()),
                        trait_name: trait_name.to_string(),
                        follow_on,
                        entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(),
                        emit: CallRoutes::default(),
                    };
                    match self.step_io().deliver(&envelope, site) {
                        DeliverAsk::Suspended => return None,
                        DeliverAsk::Answered(Ok(Accepted)) => None,
                        DeliverAsk::Answered(Err(refusal)) => Some(refusal),
                    }
                };
                if let Some(refusal) = refusal {
                    refusals.push((
                        index,
                        DeliveryRefused {
                            id: refusal.id,
                            to: envelope.to,
                            event: envelope.event,
                            reason: refusal.kind,
                            causal_id: envelope.causal_id,
                        },
                    ));
                }
            }
        }
        if let Some(held) = self.scratch().held_origin.write().as_mut() {
            held.emits = ordinal;
        }
        if refusals.is_empty() {
            return None;
        }
        let heard = !self
            .kernel().local_only(self.program().listeners.matching(DELIVERY_REJECTED, &source))
            .is_empty();
        let failure = (!heard).then(|| {
            refusals
                .iter()
                .map(|(_, refused)| {
                    format!(
                        "delivery of '{}' to {}/{} refused ({}, envelope {}); no trait listens for {DELIVERY_REJECTED}",
                        refused.event,
                        refused.to.instance,
                        refused.to.orbital,
                        refused.reason.as_str(),
                        refused.id,
                    )
                })
                .collect::<Vec<_>>()
                .join("; ")
        });
        for (index, refused) in refusals {
            results[index].refused.push(refused);
        }
        failure
    }

    /// The `DELIVERY_REJECTED` each refused delivery of `result` queues for the emitter's declared listeners.
    pub(super) fn refusal_followups(
        &self,
        trait_name: &str,
        source: &BusEventSource,
        result: &ProcessEventResult,
        fanned: &mut Vec<CascadeItem>,
    ) {
        for emit in &result.effect_results {
            for refused in &emit.refused {
                self.queue_refusal(source, trait_name, refused, fanned);
            }
        }
    }

    /// Judge an inbound envelope: `hop-cap` past [`HOP_CAP`]; `unknown-instance` when its orbital (or trait) is not
    /// declared here or not placed in this kernel's unit; `Duplicate` for an id already accepted from the sender.
    /// An accepted id is journaled before the dispatch runs.
    pub(super) fn admit_envelope(&self, envelope: &Envelope) -> Result<Admitted, EnvelopeVerdict> {
        let refuse = |kind| {
            EnvelopeVerdict::Rejected(DeliverRefusal {
                kind,
                id: envelope.id.clone(),
            })
        };
        if envelope.hop > HOP_CAP {
            return Err(refuse(DeliverRefusalKind::HopCap));
        }
        let here = self
            .kernel().config
            .unit
            .as_deref()
            .is_none_or(|unit| unit == envelope.to.instance)
            && !self.kernel().is_remote(&envelope.to.orbital);
        let Some(traits) = self.kernel().orbital_traits(&envelope.to.orbital).filter(|_| here) else {
            return Err(refuse(DeliverRefusalKind::UnknownInstance));
        };
        let targets = match &envelope.to.trait_name {
            Some(target) if traits.contains(target) => vec![target.clone()],
            Some(_) => return Err(refuse(DeliverRefusalKind::UnknownInstance)),
            None => self.discover_handlers(&traits, None, &envelope.event),
        };
        if let Some(refusal) = super::awaiting_sidecar_refusal(&envelope.payload) {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, id = %envelope.id, refusal, "envelope:payload-invalid");
            self.kernel().refusals.note(super::refusals::RefusalKind::EntryPayload);
            return Err(refuse(DeliverRefusalKind::PayloadInvalid));
        }
        if !listen_unmapped(envelope) {
            if let Some(verdict) = self.envelope_payload_refusal(envelope, &targets) {
                return Err(verdict);
            }
        }
        let first = self
            .kernel().deliveries
            .write()
            .seen
            .entry(envelope.from.instance.clone())
            .or_default()
            .admit(envelope.seq, &envelope.id);
        if !first {
            return Err(EnvelopeVerdict::Duplicate);
        }
        Ok(Admitted {
            targets,
            inbound: Inbound {
                causal_id: envelope.causal_id.clone(),
                hop: envelope.hop,
            },
        })
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    #[test]
    fn a_senders_window_holds_a_bounded_number_of_dispatches_and_refuses_what_it_let_go_of() {
        let mut window = SenderWindow::default();
        for seq in 1..=(ENVELOPE_WINDOW as u64 + 10) {
            assert!(window.admit(seq, &format!("e{seq}")), "dispatch {seq} is new");
        }
        assert_eq!(window.len(), ENVELOPE_WINDOW, "the window keeps only its most recent dispatches");
        assert!(!window.admit(3, "e3"), "a dispatch the window let go of is a duplicate, not new");
        assert!(!window.admit(ENVELOPE_WINDOW as u64 + 10, &format!("e{}", ENVELOPE_WINDOW + 10)), "control: a remembered id is a duplicate");
        assert!(window.admit(ENVELOPE_WINDOW as u64 + 10, "other"), "control: a second envelope of a remembered dispatch is new");
    }

    // G-ORB-326: an envelope whose dispatch failed is forgotten, so the sender's retry is admitted.
    #[test]
    fn a_released_envelope_id_is_admitted_again_and_an_unreleased_one_stays_a_duplicate() {
        let deliveries: Arc<RwLock<Deliveries>> = Arc::default();
        let admit = |id: &str| deliveries.write().seen.entry("a".to_string()).or_default().admit(1, id);
        assert!(admit("e1") && admit("e2"));
        AdmittedId::new(Arc::clone(&deliveries), "a", 1, "e1").release();
        assert!(admit("e1"), "the released id is new again");
        assert!(!admit("e2"), "control: an id never released stays a duplicate");
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::config::KernelConfig;
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Receiver", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "RECEIVE" }]
                } }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn envelope(sidecar: serde_json::Value) -> Envelope {
        Envelope {
            id: "e1".into(),
            from: InstanceRef { instance: "api".into(), orbital: "Remote".into(), trait_name: None },
            to: InstanceRef { instance: "web".into(), orbital: "Main".into(), trait_name: Some("Receiver".into()) },
            event: "RECEIVE".into(),
            payload: orbital_core_base::json_value::from_json_value(&serde_json::json!({ "_awaitingInit": sidecar })).unwrap(),
            causal_id: "c".into(),
            hop: 1,
            seq: 0,
            listen: None,
        }
    }

    #[test]
    fn an_envelope_whose_awaiting_sidecar_is_malformed_is_rejected() {
        let kernel = kernel();
        let judged = kernel.program_turn().admit_envelope(&envelope(serde_json::json!("Receiver")));
        assert!(matches!(judged, Err(EnvelopeVerdict::Rejected(DeliverRefusal { kind: DeliverRefusalKind::PayloadInvalid, .. }))));
    }

    #[test]
    fn control_an_envelope_whose_awaiting_sidecar_lists_trait_names_is_admitted() {
        let kernel = kernel();
        assert!(kernel.program_turn().admit_envelope(&envelope(serde_json::json!(["Receiver"]))).is_ok());
    }
}
