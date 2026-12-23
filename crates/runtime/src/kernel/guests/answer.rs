//! What a guest answers: rows, paints, costs.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::effects::response::EmittedEvent;
use crate::kernel::row_gate::Receiver;

/// Each outcome of a guest answer with its owner as the kernel decides it ([`RuntimeKernel::outcome_owners_in`]): its
/// crossing, and with `named` the session it stepped in and its owner id.
pub(super) fn stamp_owners(answer: &mut Value, owners: &[super::owners::OutcomeOwner], sessions: &[Option<Arc<str>>], named: bool) {
    let Value::Object(fields) = answer else { return };
    let Some(moved) = fields.get_mut("outcomes").and_then(Value::as_list_mut).and_then(|list| list.as_boxed_mut()) else { return };
    for ((record, owner), session) in moved.iter_mut().zip(owners).zip(sessions) {
        let Value::Object(record) = record else { continue };
        record.insert("crossing".into(), Value::Bool(owner.crossing));
        if !named {
            continue;
        }
        if let Some(session) = session {
            record.insert("session".into(), Value::string(session.to_string()));
        }
        record.insert("ownerId".into(), Value::string(owner.id.clone()));
    }
}

pub(super) fn serialized<T: serde::Serialize + ?Sized>(what: &str, value: &T) -> Result<Value, AgentPortFailure> {
    orbital_core_base::value_serialize::to_value(value).map_err(|e| failure(format!("{what} does not serialize: {e}")))
}

/// The orbital declaring each trait that painted in `outcomes`: a paint names its orbital, so a host scopes the paint's
/// controls to the trait that drew them, as it scopes its own.
pub(in crate::kernel) fn painter_orbitals(
    kernel: &RuntimeKernel,
    outcomes: &[(String, ProcessEventResult)],
) -> std::collections::HashMap<String, String> {
    EventResponse::from_process_results(outcomes, "", "")
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|paint| {
            kernel
                .orbital_of_trait(&paint.trait_name)
                .map(|orbital| (paint.trait_name.clone(), orbital))
        })
        .collect()
}

/// What a guest's run answers: each trait's state, what it painted (with its trait's orbital), what it emitted and every
/// trait it moved.
/// The paints (`{ slot, trait, orbital, embedded, content }`) and navigations (`{ trait, path }`) a response's client
/// effects carry, as a guest answer reports them.
pub(in crate::kernel) fn paints_of(
    response: &EventResponse,
    orbitals: &std::collections::HashMap<String, String>,
    embedded: &std::collections::HashSet<String>,
) -> (Vec<Value>, Vec<Value>) {
    let rendered: Vec<Value> = response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|paint| match &paint.effect {
            ClientEffect::RenderUi { slot, config } => Some(Value::record([
                ("slot", Value::string(slot.to_string())),
                ("trait", Value::string(paint.trait_name.clone())),
                (
                    "orbital",
                    orbitals
                        .get(&paint.trait_name)
                        .map_or(Value::Null, |o| Value::string(o.clone())),
                ),
                (
                    "embedded",
                    Value::Bool(embedded.contains(&paint.trait_name)),
                ),
                ("content", config.clone().unwrap_or(Value::Null)),
            ])),
            _ => None,
        })
        .collect();
    let navigations: Vec<Value> = response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|step| match &step.effect {
            ClientEffect::Navigate { path, .. } => Some(Value::record([
                ("trait", Value::string(step.trait_name.clone())),
                ("path", Value::string(path.clone())),
            ])),
            _ => None,
        })
        .collect();
    (rendered, navigations)
}

/// A guest step's answer, its rows checked against their declarations as a client checks the rows of a served response
/// (G-ORBITAL-CORE-134): one program, one verdict on both paths.
pub(super) fn guest_answer(
    kernel: &RuntimeKernel,
    orbitals: &std::collections::HashMap<String, String>,
    embedded: &std::collections::HashSet<String>,
    stepped: Stepped<'_>,
    context: AnswerContext<'_>,
) -> Result<Value, AgentPortFailure> {
    let response = EventResponse::from_process_results(stepped.outcomes, stepped.seed_trait, stepped.event);
    if let Some(misfit) = kernel.response_rows_misfit(&response) {
        return Err(failure(format!("the guest's step answers a row that does not fit its declaration: {misfit}")));
    }
    guest_answer_unchecked(kernel, orbitals, embedded, stepped, context)
}

fn guest_answer_unchecked(
    kernel: &RuntimeKernel,
    orbitals: &std::collections::HashMap<String, String>,
    embedded: &std::collections::HashSet<String>,
    stepped: Stepped<'_>,
    context: AnswerContext<'_>,
) -> Result<Value, AgentPortFailure> {
    let Stepped { outcomes, seed_trait, event, ran_as } = stepped;
    let AnswerContext { guest, page, access, rerenders } = context;
    let mut response = EventResponse::from_process_results(outcomes, seed_trait, event);
    kernel.stamp_emitted_sources(&mut response);
    judge_emitted(kernel, outcomes, ran_as, &mut response.emitted_events)?;
    response.fold_rerenders(rerenders);
    let (rendered, navigations) = paints_of(&response, orbitals, embedded);
    let host_asks = host_ask_rows(&response);
    let emitted = emitted_rows(&response);
    let moved = outcome_rows(kernel, outcomes);
    let mut states = ValueMap::default();
    for (name, state) in &response.states {
        states.insert(name.as_str().into(), Value::string(state.clone()));
    }
    let mut answer = ValueMap::from_iter([
        ("states".into(), Value::object(states)),
        ("rendered".into(), Value::array(rendered)),
        ("emitted".into(), Value::array(emitted)),
        ("outcomes".into(), Value::array(moved)),
    ]);
    if !navigations.is_empty() {
        answer.insert("navigations".into(), Value::array(navigations));
    }
    if !host_asks.is_empty() {
        answer.insert("hostAsks".into(), Value::array(host_asks));
    }
    if let Some(guest) = guest {
        answer.insert("guest".into(), Value::string(guest.to_string()));
    }
    if let Some((page, route)) = page {
        answer.insert(
            "page".into(),
            Value::array(
                page.iter()
                    .cloned()
                    .map(Value::string)
                    .collect::<Vec<Value>>(),
            ),
        );
        if let Some(route) = route {
            answer.insert("route".into(), Value::string(route.to_string()));
        }
    }
    if let Some(rejections) = response.rejections.as_ref().filter(|r| !r.is_empty()) {
        answer.insert("rejections".into(), serialized("the step's rejections", rejections)?);
    }
    if let Some(access) = access {
        answer.insert("access".into(), serialized("the page's access verdict", access)?);
    }
    Ok(Value::object(answer))
}

/// Removes from each emitted payload the rows whoever its step ran as may not read. The event stays for the identity
/// that caused it; to any other it passes the entity-level gate ([`RuntimeKernel::item_admitted`]).
fn judge_emitted(
    kernel: &RuntimeKernel,
    outcomes: &[(String, ProcessEventResult)],
    ran_as: RanAs<'_>,
    emitted: &mut Vec<EmittedEvent>,
) -> Result<(), AgentPortFailure> {
    let strip = |events: &mut Vec<EmittedEvent>, receiver: Receiver, entered: Option<&crate::kernel::HostViewer>, held: Option<&Arc<crate::kernel::identity_session::RunIdentity>>, session: Option<&str>| -> Result<(), AgentPortFailure> {
        if events.is_empty() {
            return Ok(());
        }
        let user = kernel.step_user(entered, held, session).map_err(|e| failure(e.to_string()))?;
        let mut at = 0;
        while let Some(item) = events.get_mut(at) {
            // An item whose source does not resolve is the fault every door raises (R19).
            if !kernel
                .item_admitted(item.source.as_ref(), &item.event, item.payload.as_ref(), receiver)
                .map_err(|fault| failure(fault.to_string()))?
            {
                events.remove(at);
                continue;
            }
            kernel
                .strip_payload(item.source.as_ref(), &item.event, &mut item.payload, crate::entity_access::Judge { user: &user, program: false })
                .map_err(|fault| failure(fault.to_string()))?;
            at += 1;
        }
        Ok(())
    };
    match ran_as {
        RanAs::Session { entered, held, session } => strip(emitted, Receiver::Causing, entered, held, session),
        RanAs::Each(sessions) => {
            let mut rest = std::mem::take(emitted).into_iter();
            for (outcome, session) in outcomes.iter().zip(sessions) {
                let made = EventResponse::from_process_results(std::slice::from_ref(outcome), "", "").emitted_events.len();
                let mut own: Vec<EmittedEvent> = rest.by_ref().take(made).collect();
                // A tick no session asked for is no receiver's own.
                let receiver = if outcome.1.ran_as.is_none() { Receiver::Other } else { Receiver::Causing };
                strip(&mut own, receiver, None, None, session.as_deref())?;
                emitted.append(&mut own);
            }
            emitted.extend(rest);
            Ok(())
        }
    }
}

fn host_ask_rows(response: &EventResponse) -> Vec<Value> {
    response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|step| match &step.effect {
            ClientEffect::HostAsk {
                op,
                args,
                completion,
            } => Some(Value::record([
                ("trait", Value::string(step.trait_name.clone())),
                ("op", Value::string(op.clone())),
                (
                    "ask",
                    Value::string(orbital_core_base::host_ask::write(
                        op,
                        args,
                        completion.as_ref(),
                    )),
                ),
            ])),
            _ => None,
        })
        .collect()
}

fn emitted_rows(response: &EventResponse) -> Vec<Value> {
    response
        .emitted_events
        .iter()
        .map(|e| {
            let mut fields = ValueMap::from_iter([
                ("event".into(), Value::string(e.event.clone())),
                ("payload".into(), e.payload.clone().unwrap_or(Value::Null)),
            ]);
            if e.external == Some(true) {
                fields.insert("external".into(), Value::Bool(true));
            }
            Value::object(fields)
        })
        .collect()
}

fn outcome_rows(kernel: &RuntimeKernel, outcomes: &[(String, ProcessEventResult)]) -> Vec<Value> {
    let owners = kernel.outcome_owners(outcomes);
    outcomes
        .iter()
        .zip(owners.iter())
        .map(|((trait_name, result), step)| {
            let mut fields = ValueMap::from_iter([
                ("trait".into(), Value::string(trait_name.clone())),
                (
                    "event".into(),
                    result
                        .event
                        .clone()
                        .map(Value::string)
                        .unwrap_or(Value::Null),
                ),
                ("from".into(), Value::string(result.previous_state.clone())),
                ("to".into(), Value::string(result.new_state.clone())),
                ("fired".into(), Value::Bool(result.executed)),
                ("owner".into(), Value::string(step.owner.as_str())),
                ("crossing".into(), Value::Bool(step.crossing)),
            ]);
            if let Some(cost) = result.cost {
                fields.insert("cost".into(), cost_record(&cost, &result.notices));
            }
            Value::object(fields)
        })
        .collect()
}

impl GuestSession {
    /// The traits the guest's page embeds, as its answers report them (`embedded` on each paint).
    pub(in crate::kernel) fn embedded_traits(&self) -> std::collections::HashSet<String> {
        self.route.read().embedded.clone()
    }
}

/// A step's cost as a guest answer carries it (EXEC-COST-1).
fn cost_record(cost: &orbital_core_base::cost::StepCost, notices: &[String]) -> Value {
    let mut fields = ValueMap::default();
    fields.insert("startNs".into(), Value::Number(cost.start_ns as f64));
    fields.insert("ns".into(), Value::Number(cost.ns as f64));
    if let Some(allocs) = cost.allocs {
        fields.insert("allocs".into(), Value::Number(allocs as f64));
    }
    if let Some(bytes) = cost.alloc_bytes {
        fields.insert("allocBytes".into(), Value::Number(bytes as f64));
    }
    if !notices.is_empty() {
        fields.insert("notices".into(), Value::array(notices.iter().cloned().map(Value::string).collect::<Vec<Value>>()));
    }
    Value::object(fields)
}
