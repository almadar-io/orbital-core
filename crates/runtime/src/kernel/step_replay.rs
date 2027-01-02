//! Replaying authored steps on a kernel: each step seeds a trait (`from`, `entity`, `identity`), pins the clock (`now`),
//! dispatches one event and reports every outcome of the cascade it started. `orb execute --steps` and `program/step`
//! read this report; the host that owns the program text, its resolution and any live substrate supplies only the
//! dispatch.

use orbital_core_base::json_value::{from_json_str, from_json_value};
use std::prelude::v1::*;

use crate::config::DispatchClock;
use crate::kernel::viewer_dispatch::{DispatchName, DispatchStart};
use crate::kernel::{RuntimeKernel, TraitSnapshot};
use crate::process_result::{EffectRun, EffectRunStatus, ProcessEventResult};
use crate::program_machine::{
    played_effect, played_ensures, GuardVerdict, PlayRequest, PlayedEffect, PlayedEmit,
    PlayedEnsures, PlayedGuard, PlayedOutcome, PlayedResult, PlayedState, PlayedStep,
};
use crate::resumable::{
    BlockingHost, CallSite, DispatchOutcomes, IoAnswer, IoRequest, PortHost,
};
use orbital_core_base::client_effect::ClientEffect;
use orbital_core_base::host_ask::{route, RelayedAnswer, RelayedAsk};
use orbital_core_base::os::{OsError, OsErrorKind, OsOp};
use crate::secret_source::SecretSource;
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::effect_types::Effect;
use orbital_core_base::schema::types::{OrbitalSchema, TraitDefinition};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The clock a replay's dispatches read: the step's `now` while it runs, the wall clock otherwise.
#[derive(Clone, Default)]
pub struct StepClock(Arc<Mutex<Option<f64>>>);

impl StepClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// The kernel's `KernelConfig.clock`.
    pub fn dispatch_clock(&self) -> DispatchClock {
        let pin = Arc::clone(&self.0);
        Arc::new(move || {
            let pinned = *pin.lock();
            pinned.unwrap_or_else(|| {
                orbital_core_base::machine_facts::note_taken();
                orbital_core_base::time_util::now_millis_f64()
            })
        })
    }

    /// The program is loaded at the time its first step states.
    pub fn start(&self, steps: &[serde_json::Value]) {
        self.pin(steps.first().and_then(|step| step["now"].as_f64()));
    }

    fn pin(&self, now: Option<f64>) {
        *self.0.lock() = now;
    }
}

/// The credentials a replayed step holds: the step's `credentials` (name to value), answering the kernel's credential
/// asks while that step runs and nothing else. Never printed, never journaled.
#[derive(Default)]
pub struct StepCredentials(Mutex<BTreeMap<String, String>>);

impl StepCredentials {
    pub fn new() -> Self {
        Self::default()
    }

    fn hold(&self, held: BTreeMap<String, String>) {
        *self.0.lock() = held;
    }
}

impl SecretSource for StepCredentials {
    fn secret(&self, name: &str) -> Result<Option<String>, String> {
        Ok(self.0.lock().get(name).cloned())
    }
}

/// One scripted `os/` answer: its place in the step's `answers`, its operator, and the outcome until an ask takes it.
type ScriptedOs = (usize, OsOp, Option<Result<Value, OsError>>);

/// The host answers a replayed step scripts in its `answers` (G-CROSS-468): each is one ask's answer as a host gives
/// it. An `os/` answer is plain ids and all, so the kernel unwraps, mints, budgets and routes exactly as it does live; an
/// answer naming a client host ask (`runsOn: client`, G-STD-370) returns through the ask's declared completion as the web
/// host returns it (EXEC-DIST-13). An ask takes the first unused answer naming its operator; one no answer names stays
/// pending, as without answers. A deferring op's answer is delivered as its completion once the dispatch that asked has
/// ended, through [`RuntimeKernel::dispatch_route`]; a host ask's answer is delivered the same way.
#[derive(Default)]
pub struct StepAnswers {
    scripted: Mutex<Vec<ScriptedOs>>,
    host: Mutex<Vec<(usize, String, Option<RelayedAnswer>)>>,
    pending: Mutex<Vec<(usize, String, bool)>>,
    deferred: Mutex<Vec<(CallSite, String, Deferred)>>,
}

/// A deferred ask's outcome waiting for the dispatch that asked to end: a scripted os/* answer the kernel completes, or a
/// guest work's outcome settled as a live host's completion sink settles it.
enum Deferred {
    Landed(Landed),
    Started(crate::resumable::StartedWorks<Result<Value, crate::effects::executor::SubstrateFailure>>),
}

enum Landed {
    Complete(Result<Value, OsError>),
    Settle(Result<Value, Value>),
}

#[derive(Default)]
struct ScriptedAnswers {
    os: Vec<(usize, OsOp, Result<Value, OsError>)>,
    host: Vec<(usize, String, RelayedAnswer)>,
    pending: Vec<(usize, String)>,
}

impl StepAnswers {
    pub fn new() -> Self {
        Self::default()
    }

    fn hold(&self, scripted: ScriptedAnswers) {
        *self.scripted.lock() = scripted.os.into_iter().map(|(n, op, outcome)| (n, op, Some(outcome))).collect();
        *self.host.lock() = scripted.host.into_iter().map(|(n, op, outcome)| (n, op, Some(outcome))).collect();
        *self.pending.lock() = scripted.pending.into_iter().map(|(n, op)| (n, op, false)).collect();
        self.deferred.lock().clear();
    }

    fn take_pending(&self, op: &str) {
        if let Some(entry) = self.pending.lock().iter_mut().find(|(_, named, taken)| named == op && !taken) {
            entry.2 = true;
        }
    }

    fn take(&self, op: OsOp) -> Option<Result<Value, OsError>> {
        self.scripted.lock().iter_mut().find(|(_, named, outcome)| *named == op && outcome.is_some()).and_then(|(_, _, outcome)| outcome.take())
    }

    fn take_host(&self, op: &str) -> Option<RelayedAnswer> {
        self.host.lock().iter_mut().find(|(_, named, outcome)| named == op && outcome.is_some()).and_then(|(_, _, outcome)| outcome.take())
    }

    fn unused(&self) -> Vec<String> {
        let mut left: Vec<(usize, String)> = self
            .scripted
            .lock()
            .iter()
            .filter(|(_, _, outcome)| outcome.is_some())
            .map(|(n, op, _)| (*n, op.name().to_string()))
            .collect();
        left.extend(self.host.lock().iter().filter(|(_, _, outcome)| outcome.is_some()).map(|(n, op, _)| (*n, op.clone())));
        left.extend(self.pending.lock().iter().filter(|(_, _, taken)| !taken).map(|(n, op, _)| (*n, op.clone())));
        left.sort_by_key(|(n, _)| *n);
        left.into_iter().map(|(n, op)| format!("answers[{n}] ({op})")).collect()
    }

    fn take_deferred(&self) -> Vec<(CallSite, String, Deferred)> {
        std::mem::take(&mut *self.deferred.lock())
    }
}

fn scripted_answers(i: usize, answers: &serde_json::Value, live: bool, sites: &BTreeMap<String, orbital_core_base::runs_on::RunsOn>) -> Result<ScriptedAnswers, String> {
    let list = match answers {
        serde_json::Value::Null => return Ok(ScriptedAnswers::default()),
        serde_json::Value::Array(_) if live => return Err(format!("step {i}: `answers` apply to a replay with no live host only")),
        serde_json::Value::Array(list) => list,
        _ => return Err(format!("step {i}: `answers` must be a list of host answers")),
    };
    let mut scripted = ScriptedAnswers::default();
    for (n, answer) in list.iter().enumerate() {
        let at = format!("step {i}: answers[{n}]");
        let fields = answer.as_object().ok_or_else(|| format!("{at} must be an object"))?;
        if let Some(extra) = fields.keys().find(|k| !["operator", "ok", "error", "pending", "cancelled"].contains(&k.as_str())) {
            return Err(format!("{at}: unknown key `{extra}`"));
        }
        let name = fields.get("operator").and_then(serde_json::Value::as_str).ok_or_else(|| format!("{at}: `operator` must be an os operator or client host ask name"))?;
        let error_parts = |error: &serde_json::Value| {
            (
                error.get("kind").and_then(serde_json::Value::as_str).map(str::to_string),
                error.get("message").and_then(serde_json::Value::as_str).map(str::to_string),
            )
        };
        let pending = match fields.get("pending") {
            None => false,
            Some(serde_json::Value::Bool(true)) if !fields.contains_key("ok") && !fields.contains_key("error") => true,
            Some(_) => return Err(format!("{at}: `pending` must be true and stand without `ok` or `error`")),
        };
        let cancelled = match fields.get("cancelled") {
            None => false,
            Some(serde_json::Value::Bool(true)) if !pending && !fields.contains_key("ok") && !fields.contains_key("error") => true,
            Some(_) => return Err(format!("{at}: `cancelled` must be true and stand without `ok`, `error` or `pending`")),
        };
        if let Some(op) = OsOp::from_name(name) {
            if cancelled {
                return Err(format!("{at}: `cancelled` is only for a client host ask"));
            }
            if pending {
                return Err(format!("{at}: `pending` is only for a client host ask"));
            }
            let outcome = match (fields.get("ok"), fields.get("error")) {
                (Some(ok), None) => Ok(to_value(ok).map_err(|e| format!("{at}: {e}"))?),
                (None, Some(error)) => match error_parts(error) {
                    (Some(kind), Some(message)) => match OsErrorKind::from_name(&kind) {
                        Some(kind) => Err(OsError::new(kind, message)),
                        None => return Err(format!("{at}: `error` must be {{ kind: <an os error kind>, message: <string> }}")),
                    },
                    _ => return Err(format!("{at}: `error` must be {{ kind: <an os error kind>, message: <string> }}")),
                },
                _ => return Err(format!("{at}: give exactly one of `ok` or `error`")),
            };
            scripted.os.push((n, op, outcome));
        } else if orbital_core_base::runs_on::runs_on_known(name, sites) == Some(orbital_core_base::runs_on::RunsOn::Client) {
            if pending {
                scripted.pending.push((n, name.to_string()));
                continue;
            }
            if cancelled {
                scripted.host.push((n, name.to_string(), RelayedAnswer::Cancelled { cancelled: true }));
                continue;
            }
            let outcome = match (fields.get("ok"), fields.get("error")) {
                (Some(ok), None) => RelayedAnswer::Ok { ok: to_value(ok).map_err(|e| format!("{at}: {e}"))? },
                (None, Some(error)) => match error_parts(error) {
                    (Some(kind), Some(message)) => RelayedAnswer::Refused { error: message, kind },
                    _ => return Err(format!("{at}: `error` must be {{ kind: <string>, message: <string> }}")),
                },
                _ => return Err(format!("{at}: give exactly one of `ok` or `error`")),
            };
            scripted.host.push((n, name.to_string(), outcome));
        } else {
            return Err(format!("{at}: `{name}` is not an os operator or a client host ask"));
        }
    }
    Ok(scripted)
}

/// The client host asks a dispatch's effects made, as a viewer would relay them, in the order they ran.
fn host_asks(outcomes: &DispatchOutcomes) -> Vec<RelayedAsk> {
    outcomes
        .iter()
        .flat_map(|(trait_name, r)| {
            r.effect_results.iter().filter_map(move |er| {
                match ClientEffect::from_result_in(er, Some((trait_name.as_str(), crate::process_result::frame_row(&r.entity_id)))) {
                    Some(ClientEffect::HostAsk { op, args, completion }) if er.is_host_asked() && op != "cancel-call" => {
                        Some(RelayedAsk { op, args, completion })
                    }
                    _ => None,
                }
            })
        })
        .collect()
}

/// The inline trait definitions of a resolved program, by trait name.
pub fn trait_definitions(resolved: &OrbitalSchema) -> BTreeMap<String, Arc<TraitDefinition>> {
    resolved
        .orbitals
        .iter()
        .flat_map(|o| o.traits.iter())
        .filter_map(orbital_core_eval::link::linked)
        .map(|td| (td.name.clone(), td))
        .collect()
}

fn to_value(json: &serde_json::Value) -> Result<Value, String> {
    from_json_value(json)
        .map_err(|e| format!("Failed to convert JSON to evaluator value: {e}"))
}

/// One event a step's arm emitted.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepEmit {
    pub event: String,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload | null"))]
    pub payload: serde_json::Value,
}

/// One guarded arm tried while choosing the arm that fires.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepGuard {
    pub arm: usize,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue"))]
    pub guard: serde_json::Value,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One trait's outcome of a dispatched step: the transition, the emits, the arm that fired, every guard tried and how
/// each authored effect of the fired arm ran.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepOutcome {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub executed: bool,
    pub previous_state: String,
    pub new_state: String,
    pub emits: Vec<StepEmit>,
    pub fired_arm: Option<usize>,
    pub guards: Vec<StepGuard>,
    pub effects: Vec<PlayedEffect>,
    pub failure: Option<String>,
    pub orbital: String,
    pub event: String,
    pub ensures: Vec<PlayedEnsures>,
    /// The step's cost when the ask named `cost: true` (EXEC-COST-1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
    pub cost: Option<orbital_core_base::cost::StepCost>,
}

/// A keyed ask the host deferred and no event has ended: the operator and arguments as the kernel dispatched them,
/// its key and the trait whose step made it.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingAsk {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub operator: String,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "Array<JsonValue>"))]
    pub args: Vec<Value>,
    pub key: String,
}

/// One step of a replay: every outcome of the cascade its event started, and the states and rows after it.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepResult {
    pub outcomes: Vec<StepOutcome>,
    pub states: BTreeMap<String, String>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "{ [key in string]: JsonValue }"))]
    pub entities: serde_json::Map<String, serde_json::Value>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload | null"))]
    pub entity_after: serde_json::Value,
    /// The keyed asks this step recorded that are still open after it; an earlier step's open ask is that step's.
    pub pending_asks: Vec<PendingAsk>,
    /// What the kernel refused while it played the step, by refusal table (I8).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(optional, type = "{ [key in string]: number }"))]
    pub refused: BTreeMap<String, u32>,
}

/// What `orb execute --steps` prints for a replay that ran, and `program/step { report: "raw" }` answers.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepReport {
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "true"))]
    pub success: bool,
    pub steps: Vec<StepResult>,
    pub dispatch_modes: BTreeMap<String, DispatchMode>,
}

/// What `orb execute` prints for a replay that could not run: `{ success: false, error, trait, outcomes }`, where `trait`
/// is the trait of the step that failed (none outside any step) and `outcomes` are those completed before the failure.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepRefusal {
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "false"))]
    pub success: bool,
    pub error: String,
    #[serde(rename = "trait")]
    pub trait_name: Option<String>,
    pub outcomes: Vec<StepOutcome>,
}

impl StepRefusal {
    pub fn new(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: error.into(),
            trait_name: None,
            outcomes: Vec::new(),
        }
    }
}

/// One trait's outcome of a dispatched step, as the report keeps it.
pub fn outcome_report(
    trait_name: &str,
    orbital: String,
    event: &str,
    ensures: Vec<PlayedEnsures>,
    r: &ProcessEventResult,
) -> StepOutcome {
    let emits = r
        .effect_results
        .iter()
        .filter(|er| !er.is_failed())
        .filter_map(|er| match &er.effect {
            Effect::Emit { event, payload } => Some(StepEmit {
                event: event.to_string(),
                payload: serde_json::to_value(payload).unwrap_or(serde_json::Value::Null),
            }),
            _ => None,
        })
        .collect();
    let guards = r
        .guards
        .iter()
        .map(|g| StepGuard {
            arm: g.arm,
            guard: serde_json::to_value(&*g.guard.guard).unwrap_or(serde_json::Value::Null),
            passed: g.guard.passed,
            error: g.guard.error.clone(),
        })
        .collect();
    StepOutcome {
        trait_name: trait_name.to_string(),
        executed: r.executed,
        previous_state: r.previous_state.clone(),
        new_state: r.new_state.clone(),
        emits,
        fired_arm: r.fired_arm,
        guards,
        effects: r.effect_runs.iter().map(played_effect).collect(),
        failure: r.failure.clone(),
        orbital,
        event: event.to_string(),
        ensures,
        cost: r.cost,
    }
}

fn played_emits(outcome: &StepOutcome, timestamp: u64) -> Result<Vec<PlayedEmit>, StepRefusal> {
    outcome
        .emits
        .iter()
        .map(|e| {
            let payload =
                match &e.payload {
                    serde_json::Value::Null => None,
                    p => Some(from_json_value::<Value>(p).map_err(|err| {
                        StepRefusal::new(format!("emit {} payload: {err}", e.event))
                    })?),
                };
            Ok(PlayedEmit {
                event_type: e.event.clone(),
                payload,
                timestamp,
            })
        })
        .collect()
}

fn played_guard(g: &StepGuard) -> Result<PlayedGuard, StepRefusal> {
    Ok(PlayedGuard {
        arm: g.arm as u32,
        guard: from_json_value(&g.guard)
            .map_err(|e| StepRefusal::new(format!("guard of arm {}: {e}", g.arm)))?,
        passed: g.passed,
        trace: Vec::new(),
        error: g.error.clone(),
    })
}

/// Each request answered as asked with the circuit it ran: request `i` reads step `i` of `report`, and the outcome of its
/// own trait is the one reported. Refused when that trait did not run.
pub fn played_steps(
    requests: &[PlayRequest],
    report: &StepReport,
) -> Result<Vec<PlayedStep>, StepRefusal> {
    requests
        .iter()
        .enumerate()
        .map(|(i, request)| {
            let step = report.steps.get(i);
            let moved = step.map_or(&[][..], |s| s.outcomes.as_slice());
            let outcome = moved
                .iter()
                .find(|o| o.trait_name == request.trait_name)
                .ok_or_else(|| {
                    StepRefusal::new(format!("trait \"{}\" did not run", request.trait_name))
                })?;
            let timestamp = i as u64;
            let guards = outcome
                .guards
                .iter()
                .map(played_guard)
                .collect::<Result<Vec<_>, _>>()?;
            let guard = match outcome.fired_arm {
                Some(arm) if outcome.guards.iter().any(|g| g.arm == arm) => GuardVerdict::Pass,
                None if !outcome.guards.is_empty() => GuardVerdict::Fail,
                _ => GuardVerdict::Unguarded,
            };
            let outcomes = moved
                .iter()
                .map(|o| {
                    Ok(PlayedOutcome {
                        orbital: o.orbital.clone(),
                        trait_name: o.trait_name.clone(),
                        event: o.event.clone(),
                        from: o.previous_state.clone(),
                        to: o.new_state.clone(),
                        arm: o.fired_arm.map(|a| a as u32),
                        fired: o.executed,
                        effects: o.effects.clone(),
                        emitted: played_emits(o, timestamp)?,
                        cost: o.cost,
                    })
                })
                .collect::<Result<Vec<_>, StepRefusal>>()?;
            Ok(PlayedStep::new(
                request,
                PlayedResult {
                    trait_name: outcome.trait_name.clone(),
                    event: request.play.event_key(),
                    transition_fired: outcome.executed,
                    guard,
                    fired_arm: outcome.fired_arm.map(|a| a as u32),
                    state: PlayedState {
                        before: Some(outcome.previous_state.clone()),
                        after: Some(outcome.new_state.clone()),
                    },
                    effects: outcome.effects.clone(),
                    emitted: played_emits(outcome, timestamp)?,
                    guards,
                    ensures: outcome.ensures.clone(),
                    rendered: None,
                    failure: outcome.failure.clone(),
                    entity_after: step.map_or(serde_json::Value::Null, |s| s.entity_after.clone()),
                    pending_asks: step.map_or_else(Vec::new, |s| s.pending_asks.clone()),
                    outcomes,
                    refused: step.map_or_else(BTreeMap::new, |s| s.refused.clone()),
                    cost: outcome.cost,
                },
            ))
        })
        .collect()
}

/// The program JSON text with each step's `config` knob values written over its trait's declared defaults; `None` when
/// no step overrides a knob. The compiler folds `@config` into the program at resolve time, so an override is the
/// program's for the whole call: two steps giving one trait's knob different values are refused.
pub fn with_step_config(
    program_json: &str,
    steps: &[serde_json::Value],
) -> Result<Option<String>, String> {
    let mut knobs: BTreeMap<(String, String), serde_json::Value> = BTreeMap::new();
    for (i, step) in steps.iter().enumerate() {
        match &step["config"] {
            serde_json::Value::Null => {}
            serde_json::Value::Object(values) => {
                let trait_name = step["trait"].as_str().unwrap_or_default().to_string();
                for (knob, value) in values {
                    match knobs.insert((trait_name.clone(), knob.clone()), value.clone()) {
                        Some(earlier) if &earlier != value => {
                            return Err(format!(
                                "step {i}: config.{knob} of {trait_name} is {value}, but an earlier step set it to {earlier}; \
                                 one call takes one value per knob (the compiler folds @config at resolve time)"
                            ))
                        }
                        _ => {}
                    }
                }
            }
            _ => {
                return Err(format!(
                    "step {i}: `config` must be an object of knob values"
                ))
            }
        }
    }
    if knobs.is_empty() {
        return Ok(None);
    }
    let mut program: serde_json::Value = from_json_str(program_json)
        .map_err(|e| format!("step config: the program is not .orb JSON: {e}"))?;
    for ((trait_name, knob), value) in knobs {
        let declared = program["orbitals"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter_map(|o| o["traits"].as_array_mut())
            .flatten()
            .find(|t| t["name"] == trait_name.as_str() && t.get("stateMachine").is_some())
            .and_then(|t| t.get_mut("config"))
            .and_then(|c| c.get_mut(&knob))
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| format!("step config: {trait_name} declares no knob `{knob}`"))?;
        declared.insert("default".to_string(), value);
    }
    serde_json::to_string(&program)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// A replayed step's host answer: an os/* ask the step's `answers` script is answered from them (a deferring op's
/// answer waits for the dispatch to end and arrives as its completion); any other keyed os/* ask is left pending (its
/// answer event is a later step's to play, G-ORB-459); a `cancel-call` succeeds, since a replay leaves every keyed call
/// pending and withdrawing one leaves nothing to stop, as a live host answers a key with no call in flight; a credential
/// ask is answered from the step's `credentials`; a keyed guest work starts here, waited on by nobody while its asker is
/// parked, and its outcome arrives as its completion once the dispatch that asked has ended, as a live host settles it; every other ask is answered as a kernel with no host answers it.
pub fn step_answer(
    kernel: &RuntimeKernel,
    credentials: &StepCredentials,
    answers: &StepAnswers,
    request: &IoRequest,
) -> IoAnswer {
    if let IoRequest::Os { op, .. } = request {
        if let Some(outcome) = answers.take(*op) {
            return match request.completes_later() {
                Some((key, site, false)) => {
                    answers.deferred.lock().push((site.clone(), key.clone(), Deferred::Landed(Landed::Complete(outcome))));
                    IoAnswer::ServiceDeferred
                }
                _ => IoAnswer::Os(outcome.map(Into::into)),
            };
        }
    }
    if let IoRequest::GuestWork { work, key: Some(key), site: Some(site), .. } = request {
        // The work may post to the asking process, which this unanswered ask holds: it is served after the dispatch.
        let started = crate::resumable::GuestWorkOnce::start_all(std::slice::from_ref(work), |work, done| work.start(done));
        answers.deferred.lock().push((site.clone(), key.clone(), Deferred::Started(started)));
        return IoAnswer::ServiceDeferred;
    }
    match request {
        IoRequest::Os { key: Some(_), .. }
        | IoRequest::Guest { .. }
        | IoRequest::Substrate {
            key: Some(_),
            site: Some(_),
            ..
        } => IoAnswer::ServiceDeferred,
        IoRequest::CancelCall { .. } => IoAnswer::Cancelled(Ok(())),
        IoRequest::Secret { .. } => BlockingHost {
            source: kernel.entity_source().as_ref(),
            service: None,
            substrate: None,
        }
        .answer_with_ports(
            &PortHost {
                secrets: credentials,
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                os: None,
            },
            request,
        ),
        other => BlockingHost {
            source: kernel.entity_source().as_ref(),
            service: None,
            substrate: None,
        }
        .answer(other),
    }
}

/// What a step fires: a dispatched event, or a trait's tick as the tick driver runs it.
#[derive(Clone, Copy)]
pub enum StepFire<'a> {
    Event(&'a str),
    Tick(&'a str),
}

/// The step's firing posted as its process's message (EXEC-CONC-1), the scripted asks answered as each parks: an event on
/// `entity_id`, a tick over the trait's rows as the tick driver's [`RuntimeKernel`] entry runs it (no row, no payload).
fn post_fire(
    turn: &crate::kernel::Turn<'_>,
    session: Option<&str>,
    trait_name: &str,
    entity_id: Option<&str>,
    fire: StepFire<'_>,
    payload: Value,
    answer: &dyn Fn(&IoRequest) -> IoAnswer,
) -> Result<DispatchOutcomes, crate::resumable::DispatchError> {
    let start_trait = trait_name.to_string();
    let start = match fire {
        StepFire::Event(event) => {
            let (row, start_event) = (entity_id.map(str::to_string), event.to_string());
            let name = DispatchName::Event { trait_name: trait_name.to_string(), event: event.to_string() };
            DispatchStart::new(name, move |turn| turn.start_dispatch(&start_trait, row.as_deref(), &start_event, payload, None, None))
        }
        StepFire::Tick(tick) => {
            let start_tick = tick.to_string();
            let name = DispatchName::Tick { trait_name: trait_name.to_string(), tick: tick.to_string() };
            DispatchStart::new(name, move |turn| turn.start_dispatch_tick(&start_trait, None, &start_tick))
        }
    };
    let dispatch = crate::kernel::viewer_dispatch::ViewerDispatch::new(session.map(str::to_string), None, start);
    turn.post_answered(dispatch, answer)
}

/// The kernel a replay with no live host runs on, and what answers its asks.
pub struct ReplayParts<'a> {
    pub kernel: &'a RuntimeKernel,
    pub credentials: &'a StepCredentials,
    pub answers: &'a StepAnswers,
}

/// The dispatch of a replay with no live host: asks answered by [`step_answer`], then each scripted deferring answer and
/// each scripted client host answer delivered as its completion, in the order the asks were made, until none is left.
pub fn replay_dispatch(
    parts: &ReplayParts<'_>,
    trait_name: &str,
    fire: StepFire<'_>,
    payload: Value,
    session: Option<&str>,
    cost: bool,
) -> Result<DispatchOutcomes, String> {
    let &ReplayParts { kernel, credentials, answers } = parts;
    let turn = match session {
        Some(session) => kernel.host_turn(Some(session)),
        None => kernel.program_turn(),
    };
    let turn = if cost { turn.measured() } else { turn };
    // The context each deferred ask was made in, read while its dispatch still holds it: its completion steps in it.
    #[cfg(not(target_arch = "wasm32"))]
    let asked = std::cell::RefCell::new(BTreeMap::new());
    let answer = |request: &IoRequest| {
        #[cfg(not(target_arch = "wasm32"))]
        let held = answers.deferred.lock().len();
        let reply = step_answer(kernel, credentials, answers, request);
        #[cfg(not(target_arch = "wasm32"))]
        for (_, key, _) in answers.deferred.lock().iter().skip(held) {
            asked.borrow_mut().insert(key.clone(), turn.ask_context(key));
        }
        reply
    };
    let dispatched = post_fire(&turn, session, trait_name, None, fire, payload, &answer).map_err(|e| e.to_string())?;
    let mut completions = Vec::new();
    let mut asks = host_asks(&dispatched);
    let mut left_open = Vec::new();
    loop {
        // Every started work is served before the first completion is delivered, with no asker parked on it.
        let deferred: Vec<_> = answers
            .take_deferred()
            .into_iter()
            .flat_map(|(site, key, outcome)| {
                let settled: Vec<Landed> = match outcome {
                    Deferred::Started(started) => started
                        .serve(kernel, |diverged| Err(diverged.map_or_else(crate::resumable::GuestWorkOnce::unanswered, |e| crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, e.to_string()))))
                        .into_iter()
                        .map(|answered| Landed::Settle(answered.map_err(|failure| crate::agent_ports::failure_payload(&failure))))
                        .collect(),
                    Deferred::Landed(landed) => vec![landed],
                };
                settled.into_iter().map(move |outcome| (site.clone(), key.clone(), outcome))
            })
            .collect();
        let mut answered = Vec::new();
        for ask in std::mem::take(&mut asks) {
            match answers.take_host(&ask.op) {
                Some(outcome) => answered.push((ask, outcome)),
                None => left_open.push(ask.op),
            }
        }
        if deferred.is_empty() && answered.is_empty() {
            break;
        }
        for (site, key, outcome) in deferred {
            let routed = match outcome {
                Landed::Complete(outcome) => kernel.completion_route(&site, &key, outcome),
                Landed::Settle(outcome) => {
                    let failed = outcome.is_err();
                    crate::resumable::substrate_completion_event(&site, &key, outcome).map(|(event, payload)| (event, payload, failed))
                }
            };
            let Some((event, payload, failed)) = routed else { continue };
            #[cfg(not(target_arch = "wasm32"))]
            let context = asked.borrow().get(&key).cloned();
            #[cfg(not(target_arch = "wasm32"))]
            let _asking = context.as_deref().map(|context| turn.enter_context(context));
            let delivered = turn.dispatch_route(&site, &key, event, payload, failed, &answer);
            if let Ok(hops) = &delivered.result {
                asks.extend(host_asks(hops));
            }
            completions.push(StepCompletion {
                event: delivered.event,
                payload: delivered.payload,
                failed: delivered.failed,
                outcomes: delivered.result.map_err(|e| e.to_string()),
            });
        }
        for (ask, outcome) in answered {
            let (Some((event, payload)), Some(completion)) = (route(&ask, &outcome), ask.completion.as_ref()) else { continue };
            let hops = post_fire(&turn, session, &completion.trait_name, completion.entity_id.as_deref(), StepFire::Event(&event), payload.clone(), &answer);
            if let Ok(hops) = &hops {
                asks.extend(host_asks(hops));
            }
            completions.push(StepCompletion {
                event,
                payload,
                failed: matches!(outcome, RelayedAnswer::Refused { .. } | RelayedAnswer::Unprovided { .. }),
                outcomes: hops.map_err(|e| e.to_string()),
            });
        }
    }
    for op in &left_open {
        answers.take_pending(op);
    }
    with_completions(dispatched, completions)
}

/// One deferred ask's completion as a live host delivered it (EXEC-QUEUE-10): the route event it fired, its payload (the
/// ask's `key` among it), whether the ask failed (the `emit.failure` route), and the outcomes of the dispatch that ran it.
#[derive(Debug, Clone)]
pub struct StepCompletion {
    pub event: String,
    pub payload: Value,
    pub failed: bool,
    pub outcomes: Result<DispatchOutcomes, String>,
}

/// The step's dispatched outcomes followed by each delivered completion's hop, in delivery order. An effect whose keyed
/// ask failed and was delivered to its declared failure route reads `failed` and `routed`, as one answered in the
/// dispatch itself does (EXEC-STEP-7: a routed failure is a handled outcome).
pub fn with_completions(
    mut dispatched: DispatchOutcomes,
    completions: Vec<StepCompletion>,
) -> Result<DispatchOutcomes, String> {
    for completion in completions {
        let hops = completion
            .outcomes
            .map_err(|e| format!("the completion {} failed: {e}", completion.event))?;
        if completion.failed {
            let payload = serde_json::to_value(&completion.payload).unwrap_or(serde_json::Value::Null);
            let key = payload.get("key").cloned();
            let error = payload.get("error").and_then(|e| e.as_str().map(str::to_string));
            for run in dispatched.iter_mut().flat_map(|(_, r)| r.effect_runs.iter_mut()) {
                let _ = mark_failed_ask(run, key.as_ref(), error.as_deref());
            }
        }
        dispatched.extend(hops);
    }
    Ok(dispatched)
}

/// `run`'s executed ask keyed `key`, or the one nested in it however deep a compound puts it, read failed and routed;
/// a compound holding it reads failed and routed too ("failed when any effect it expanded to failed").
fn mark_failed_ask(run: &mut EffectRun, key: Option<&serde_json::Value>, error: Option<&str>) -> bool {
    let marked = match run.nested.as_mut() {
        Some(nested) => nested.iter_mut().fold(false, |any, inner| mark_failed_ask(inner, key, error) || any),
        None => run.status == EffectRunStatus::Executed && asks_with_key(&run.effect, key),
    };
    if marked {
        run.status = EffectRunStatus::Failed;
        run.error = error.map(str::to_string);
        run.routed = true;
    }
    marked
}

fn asks_with_key(effect: &orbital_core_base::schema::sexpr::SExpression, key: Option<&serde_json::Value>) -> bool {
    let Some(key) = key else { return false };
    serde_json::to_value(effect)
        .ok()
        .and_then(|e| e.as_array().cloned())
        .is_some_and(|parts| parts.iter().any(|part| part.get("key") == Some(key)))
}

/// The snapshot a request's seeds make of a trait's `current` one: its `from` state (empty when none is asked) and the
/// seed fields written over its row. `program/step` plays from it and the render probe replays from the same one.
pub fn seeded_snapshot(
    current: TraitSnapshot,
    from: Option<&str>,
    seed: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<TraitSnapshot, String> {
    let entity = match seed {
        None => current.entity,
        Some(fields) => {
            let mut row = match current.entity {
                Value::Object(row) => row,
                _ => Default::default(),
            };
            for (key, value) in fields {
                row.insert(key.clone().into(), to_value(value)?);
            }
            Value::Object(row)
        }
    };
    Ok(TraitSnapshot {
        state: from.map(str::to_string).unwrap_or_default(),
        entity,
    })
}

/// Writes a step's `held` (entity name to rows) into the replay's store: the rows of an entity the program only
/// expects, which the kernel's own `@held.<Entity>.<field>` derivation reads for the step's identity. Nothing here
/// evaluates a policy.
fn seed_held_rows(kernel: &RuntimeKernel, i: usize, held: &serde_json::Value) -> Result<(), String> {
    let entities = match held {
        serde_json::Value::Null => return Ok(()),
        serde_json::Value::Object(entities) => entities,
        _ => return Err(format!("step {i}: `held` must be an object of entity name to rows")),
    };
    for (entity, rows) in entities {
        let serde_json::Value::Array(rows) = rows else {
            return Err(format!("step {i}: `held.{entity}` must be a list of rows"));
        };
        for row in rows {
            let id = row["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| format!("step {i}: each `held.{entity}` row needs a string id"))?;
            kernel
                .entity_source()
                .write(entity, id, &to_value(row)?)
                .map_err(|e| format!("step {i}: `held.{entity}` row {id}: {e}"))?;
        }
    }
    Ok(())
}

/// A step played as a client (`client: true`) and refused as the client channel refuses it: `<code>: <message>`.
fn client_refusal_text(refused: crate::effects::response::EventResponse) -> String {
    let code = refused
        .rejections
        .iter()
        .flatten()
        .next()
        .and_then(|r| serde_json::to_value(r.code).ok())
        .and_then(|c| c.as_str().map(str::to_string))
        .unwrap_or_default();
    format!("{code}: {}", refused.error.unwrap_or_default())
}

/// Runs one step's firing: its trait, what it fires, its payload, `settleMs` and session.
pub type StepDispatch<'d> = dyn FnMut(&str, StepFire<'_>, Value, Option<f64>, Option<&str>) -> Result<DispatchOutcomes, String> + 'd;

/// What one [`play_steps`] call plays its steps with.
pub struct StepSetup<'a> {
    pub clock: &'a StepClock,
    pub credentials: &'a StepCredentials,
    pub answers: &'a StepAnswers,
    pub trait_defs: &'a BTreeMap<String, Arc<TraitDefinition>>,
    pub live: bool,
    pub keep_states: bool,
    pub record_entity_after: bool,
}

/// What every step of one [`play_steps`] call is played with.
struct Playing<'a> {
    kernel: &'a RuntimeKernel,
    setup: &'a StepSetup<'a>,
    known: &'a BTreeMap<String, (String, DispatchMode)>,
}

fn play_step(
    playing: &Playing<'_>,
    i: usize,
    step: &serde_json::Value,
    dispatch: &mut StepDispatch<'_>,
    partial: &mut Vec<StepOutcome>,
) -> Result<StepResult, String> {
    let &Playing { kernel, setup, known } = playing;
    let &StepSetup { clock, credentials, answers, trait_defs, live, keep_states, record_entity_after: _ } = setup;
    let field = |key: &str| {
        step[key]
            .as_str()
            .ok_or_else(|| format!("step {i}: `{key}` must be a string"))
    };
    let trait_name = field("trait")?;
    let tick_key;
    let (fire, event) = match (&step["event"], &step["tick"]) {
        (serde_json::Value::Null, serde_json::Value::Null) => return Err(format!("step {i}: a step names an `event` or a `tick`, and this one names neither")),
        (serde_json::Value::Null, _) => {
            let tick = field("tick")?;
            let declared = trait_defs.get(trait_name).is_some_and(|def| def.ticks.iter().flatten().any(|t| t.name.as_str() == tick));
            if !declared {
                return Err(format!("step {i}: the trait \"{trait_name}\" declares no tick \"{tick}\""));
            }
            tick_key = orbital_core_base::bus_event::tick_event_key(tick);
            (StepFire::Tick(tick), tick_key.as_str())
        }
        (_, serde_json::Value::Null) => {
            let event = field("event")?;
            (StepFire::Event(event), event)
        }
        _ => return Err(format!("step {i}: a step names an `event` or a `tick`, not both")),
    };
    if !known.contains_key(trait_name) && kernel.lazy_trait_mode(trait_name).is_none() {
        return Err(format!(
            "step {i}: the program has no trait \"{trait_name}\""
        ));
    }
    kernel.ensure_trait_loaded(trait_name).map_err(|e| format!("step {i}: {e}"))?;
    let seed = match &step["entity"] {
        serde_json::Value::Null => None,
        serde_json::Value::Object(fields) => Some(fields),
        _ => return Err(format!("step {i}: `entity` must be an object of fields")),
    };
    if !step["viewer"].is_null() {
        return Err(format!("step {i}: `viewer` is retired; a step names `identity`, the session's bound identity"));
    }
    let in_session = match &step["session"] {
        serde_json::Value::Null => false,
        serde_json::Value::String(session) => match orbital_core_base::session_key::SessionKey::viewer(session) {
            Ok(_) => true,
            Err(_) => return Err(format!("step {i}: `session` must be the non-empty id of the viewer session the step runs in, and not `{}`", orbital_core_base::session_key::PROGRAM_WIRE)),
        },
        _ => return Err(format!("step {i}: `session` must be the non-empty id of the viewer session the step runs in")),
    };
    // A live call naming no session is a signed-out visitor, held here so the step is read back where it ran.
    let visitor = if live && !in_session {
        let admitted = kernel.program_turn().admit_or_refuse(None, false, true).map_err(|failure| format!("step {i}: {}", failure.into_parts().0))?;
        let crate::kernel::RequestSession::Scratch(entry) = admitted else {
            return Err(format!("step {i}: a live call naming no session was admitted outside a scratch session"));
        };
        Some(entry)
    } else {
        None
    };
    let session = step["session"].as_str().or_else(|| visitor.as_ref().and_then(|entry| entry.scratch_id()));
    let turn = match session {
        Some(session) => kernel.host_turn(Some(session)),
        None => kernel.program_turn(),
    };
    // A program-wide trait's state is the program session's, whichever session the step runs in (EXEC-OWNER-1).
    let in_program = |t: &str| session.is_some() && kernel.program_wide(t);
    let program_state = in_program(trait_name);
    let identity =match &step["identity"] {
        serde_json::Value::Null => None,
        user @ serde_json::Value::Object(_) => Some(to_value(user)?),
        _ => return Err(format!("step {i}: `identity` must be an identity object or null")),
    };
    let settle_ms = match &step["settleMs"] {
        serde_json::Value::Null => None,
        serde_json::Value::Number(n) if live => n.as_f64(),
        serde_json::Value::Number(_) => {
            return Err(format!("step {i}: `settleMs` applies to a live call only"))
        }
        _ => {
            return Err(format!(
                "step {i}: `settleMs` must be a number of milliseconds"
            ))
        }
    };
    let held = match &step["credentials"] {
        serde_json::Value::Null => BTreeMap::new(),
        serde_json::Value::Object(_) if live => {
            return Err(format!(
                "step {i}: `credentials` apply to a replay with no live host only"
            ))
        }
        serde_json::Value::Object(named) => named
            .iter()
            .map(|(name, value)| {
                value
                    .as_str()
                    .map(|v| (name.clone(), v.to_string()))
                    .ok_or_else(|| format!("step {i}: `credentials.{name}` must be a string"))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?,
        _ => {
            return Err(format!(
                "step {i}: `credentials` must be an object of credential values"
            ))
        }
    };
    let as_client = match &step["client"] {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        _ => return Err(format!("step {i}: `client` must be true or false")),
    };
    let scripted = scripted_answers(i, &step["answers"], live, &kernel.program().operator_sites)?;
    seed_held_rows(kernel, i, &step["held"])?;
    let now = match &step["now"] {
        serde_json::Value::Null => None,
        serde_json::Value::Number(n) => n.as_f64(),
        _ => {
            return Err(format!(
                "step {i}: `now` must be a number (ms since the epoch)"
            ))
        }
    };
    // The starting state is entered, and everything until the next step happens, at the step's own time.
    clock.pin(now);
    if step["from"].is_string() || seed.is_some() {
        let _program = program_state.then(|| turn.enter_program_session());
        let snapshot = seeded_snapshot(turn.snapshot_trait(trait_name, None), step["from"].as_str(), seed)?;
        turn.restore_trait(trait_name, None, snapshot);
        if step["from"].is_string() {
            turn.seeded_past_lifecycle(trait_name);
        }
    }
    let payload = match &step["payload"] {
        serde_json::Value::Null => Value::Null,
        p => to_value(p)?,
    };
    let viewing = identity
        .map(|user| turn.hold_replay_identity(user))
        .transpose()
        .map_err(|e| format!("step {i}: {e}"))?;
    credentials.hold(held);
    kernel.effect_executor().set_asks_viewer(!scripted.host.is_empty() || !scripted.pending.is_empty());
    answers.hold(scripted);
    let asks_mark = kernel.deferred_asks_mark();
    let refusals_mark = kernel.refusals_mark();
    let refused = as_client.then(|| kernel.client_refusal(trait_name, event)).flatten().map(client_refusal_text);
    let outcomes = match refused {
        Some(refusal) => Err(refusal),
        None => dispatch(trait_name, fire, payload, settle_ms, session),
    };
    let unused = answers.unused();
    answers.hold(ScriptedAnswers::default());
    kernel.effect_executor().set_asks_viewer(false);
    credentials.hold(BTreeMap::new());
    drop(viewing);
    let outcomes = match outcomes {
        Ok(outcomes) => outcomes,
        Err(refusal) => {
            let _program = program_state.then(|| turn.enter_program_session());
            let snapshot = turn.snapshot_trait(trait_name, None);
            let orbital = kernel
                .orbital_of_trait(trait_name)
                .ok_or_else(|| format!("step {i}: the trait \"{trait_name}\" belongs to no orbital"))?;
            partial.push(StepOutcome {
                trait_name: trait_name.to_string(),
                executed: false,
                previous_state: snapshot.state.clone(),
                new_state: snapshot.state,
                emits: Vec::new(),
                fired_arm: None,
                guards: Vec::new(),
                effects: Vec::new(),
                failure: Some(refusal),
                orbital,
                event: event.to_string(),
                ensures: Vec::new(),
                cost: None,
            });
            return Ok(StepResult {
                outcomes: std::mem::take(partial),
                states: if keep_states { every_state(&turn, &in_program) } else { BTreeMap::new() },
                entities: serde_json::Map::new(),
                entity_after: serde_json::to_value(snapshot.entity).unwrap_or(serde_json::Value::Null),
                pending_asks: kernel.pending_asks_since(asks_mark),
                refused: kernel.refused_since(refusals_mark),
            });
        }
    };
    if !in_session && !kernel.program_wide(trait_name) {
        let crossed = outcomes.iter().map(|(t, _)| t.as_str()).find(|t| {
            kernel.program_wide(t) && trait_defs.get(*t).cloned().or_else(|| kernel.program().trait_definitions.get(*t).cloned()).is_none_or(|def| def.declared_step_owner().is_none())
        });
        if let Some(boot) = crossed {
            return Err(format!(
                "step {i}: its delivery crosses into the boot trait \"{boot}\", which the program session steps (EXEC-OWNER-1), and the step names no `session`; name a `session` on the step, or state `stepOwner` on the trait \"{boot}\""
            ));
        }
    }
    if !unused.is_empty() {
        return Err(format!("step {i}: no ask took {}", unused.join(", ")));
    }
    let entity_type = kernel
        .program()
        .trait_definitions
        .get(trait_name)
        .and_then(|d| d.linked_entity.clone())
        .unwrap_or_else(|| trait_name.to_string());
    // What `@entity` reads after the step (EXEC-STEP-1): declared defaults, then the row, then the frame.
    let entity_after = {
        let _program = program_state.then(|| turn.enter_program_session());
        serde_json::to_value(turn.read_trait_entity(trait_name, &entity_type, crate::process_result::RUNTIME_SINGLETON).to_value())
            .unwrap_or(serde_json::Value::Null)
    };
    let entities: serde_json::Map<String, serde_json::Value> = outcomes
        .iter()
        .filter(|(_, r)| keep_states && r.executed)
        .map(|(t, _)| {
            let _program = in_program(t).then(|| turn.enter_program_session());
            let row = turn.snapshot_trait(t, None).entity;
            (
                t.to_string(),
                serde_json::to_value(&row).unwrap_or(serde_json::Value::Null),
            )
        })
        .collect();
    for (t, r) in &outcomes {
        let orbital = kernel
            .orbital_of_trait(t)
            .ok_or_else(|| format!("step {i}: the trait \"{t}\" belongs to no orbital"))?;
        if let Some(failed) = r.effect_results.iter().find(|er| er.is_failed() && matches!(er.effect, Effect::RenderUi { .. })) {
            return Err(format!("step {i}: render of trait {t} failed: {}", failed.error.as_deref().unwrap_or_default()));
        }
        let event = r.event.as_deref().unwrap_or(event);
        let ensures = trait_defs
            .get(t.as_str())
            .cloned()
            .or_else(|| kernel.program().trait_definitions.get(t.as_str()).cloned())
            .map(|td| played_ensures(&td, event, r))
            .unwrap_or_default();
        partial.push(outcome_report(t, orbital, event, ensures, r));
    }
    if let Some(cut) = outcomes.iter().find_map(|(_, r)| r.cascade_cut.as_ref()) {
        return Err(format!("step {i}: {}", cut.message()));
    }
    let outcomes = std::mem::take(partial);
    let states = if keep_states { every_state(&turn, &in_program) } else { BTreeMap::new() };
    let pending_asks = kernel.pending_asks_since(asks_mark);
    Ok(StepResult {
        outcomes,
        states,
        entities,
        entity_after,
        pending_asks,
        refused: kernel.refused_since(refusals_mark),
    })
}

/// The state of every trait, as a step's `states` reports it.
fn every_state(turn: &crate::kernel::Turn<'_>, in_program: &dyn Fn(&str) -> bool) -> BTreeMap<String, String> {
    let states_here = || turn.trait_snapshot(None).into_iter().map(|(name, (state, _))| (name, state));
    let mut states: BTreeMap<String, String> = states_here().collect();
    if states.keys().any(|name| in_program(name)) {
        let _program = turn.enter_program_session();
        states.extend(states_here().filter(|(name, _)| in_program(name)));
    }
    states
}

/// Plays `steps` on `kernel`. With `keep_states` false a step's `states` and `entities` stay empty: a caller that reads
/// only the outcomes, `entity_after` and `pending_asks` does not hold every trait's state for every step. A step's `credentials` are held in `credentials` and its `answers` in `answers` while it runs. `live` is true when `dispatch` runs them on a live host (only then does a step take
/// `settleMs`, which `dispatch` receives); `record_entity_after` is true when a verifier or an `@ensures` judgement reads each transition's entity after its effects (EXEC-STEP-10), which a live run leaves off; `dispatch` returns the outcomes of the cascade one event started.
/// The report is a [`StepReport`].
pub fn play_steps(
    kernel: &RuntimeKernel,
    setup: &StepSetup<'_>,
    steps: &[serde_json::Value],
    dispatch: &mut StepDispatch<'_>,
) -> Result<StepReport, StepRefusal> {
    kernel.set_record_entity_after(setup.record_entity_after);
    let known = kernel.program_turn().trait_snapshot(None);
    let playing = Playing { kernel, setup, known: &known };
    let mut reports = Vec::with_capacity(steps.len());
    for (i, step) in steps.iter().enumerate() {
        let mut partial: Vec<StepOutcome> = Vec::new();
        let played = play_step(&playing, i, step, dispatch, &mut partial);
        match played {
            Ok(result) => reports.push(result),
            Err(error) => {
                let mut outcomes: Vec<StepOutcome> = reports
                    .iter()
                    .flat_map(|r| r.outcomes.iter().cloned())
                    .collect();
                outcomes.append(&mut partial);
                return Err(StepRefusal {
                    success: false,
                    error,
                    trait_name: step["trait"].as_str().map(str::to_string),
                    outcomes,
                });
            }
        }
    }
    let dispatch_modes = kernel
        .program_turn()
        .trait_snapshot(None)
        .into_iter()
        .map(|(name, (_, mode))| (name, mode))
        .collect();
    Ok(StepReport {
        success: true,
        steps: reports,
        dispatch_modes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KernelConfig;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    const MODES: &str = r#"{"name":"EditorApp","typeContractVersion":1,"orbitals":[{"name":"Editor","entity":{"name":"Doc","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"count","type":"number","default":0}]},"pages":[],"traits":[{"name":"Modes","linkedEntity":"Doc","stateMachine":{"states":[{"name":"NORMAL","isInitial":true},{"name":"INSERT"},{"name":"VISUAL"}],"transitions":[{"from":"NORMAL","to":"INSERT","event":"KEY","guard":["=","@payload.key","i"],"effects":[["set","@entity.count",["+","@entity.count",1]]]},{"from":"NORMAL","to":"VISUAL","event":"KEY","guard":["=","@payload.key","v"]}]}}]}]}"#;

    const KEYED: &str = r#"{"name":"KeyedApp","typeContractVersion":1,"orbitals":[{"name":"Keys","entity":{"name":"Job","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"len","type":"number","default":-1}]},"pages":[],"traits":[{"name":"Host","linkedEntity":"Job","config":{"password":{"type":"secret","default":"PW_NAME","description":"the password credential"}},"stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[{"from":"idle","to":"idle","event":"GO","effects":[["set","@entity.len",["default",["credential/byte-length","@config.password"],-1]]]}]}}]}]}"#;

    const ASKING: &str = r#"{"name":"AskApp","typeContractVersion":1,"orbitals":[{"name":"Asks","entity":{"name":"Call","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Caller","linkedEntity":"Call","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
        {"from":"idle","to":"idle","event":"GO","effects":[["let",[["path","/items"]],["if",true,["os/read-file",["str/concat","/data","@path"],{"key":"first","emit":{"success":"DONE","failure":"FAILED"}}]]]]},
        {"from":"idle","to":"idle","event":"GO_TWO","effects":[["os/read-file","/a",{"key":"a","emit":{"success":"DONE","failure":"FAILED"}}],["os/stat","/b",{"key":"b","emit":{"success":"DONE","failure":"FAILED"}}]]},
        {"from":"idle","to":"idle","event":"PLAIN","effects":[["set","@entity.id","x"]]},
        {"from":"idle","to":"idle","event":"DONE"}
    ]}}]}]}"#;

    fn play(steps: serde_json::Value) -> Result<serde_json::Value, String> {
        play_on(MODES, steps)
    }

    fn play_on(program: &str, steps: serde_json::Value) -> Result<serde_json::Value, String> {
        play_refusable(program, steps).map_err(|r| r.error)
    }

    fn play_refusable(
        program: &str,
        steps: serde_json::Value,
    ) -> Result<serde_json::Value, StepRefusal> {
        play_checked(program, steps, KernelConfig::new(crate::support::SCHEDULER).load_check)
    }

    /// [`play_refusable`] on a kernel whose check at load runs in `load_check` mode.
    fn play_checked(
        program: &str,
        steps: serde_json::Value,
        load_check: crate::config::LoadCheck,
    ) -> Result<serde_json::Value, StepRefusal> {
        let schema: OrbitalSchema = from_json_str(program).unwrap();
        let clock = StepClock::new();
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig {
                clock: Some(clock.dispatch_clock()),
                load_check,
                ..crate::support::config()
            },
        );
        let defs = trait_definitions(&schema);
        kernel.register_schema(schema).unwrap();
        let steps = steps.as_array().unwrap().clone();
        let credentials = StepCredentials::new();
        let answers = StepAnswers::new();
        play_steps(&kernel, &StepSetup { clock: &clock, credentials: &credentials, answers: &answers, trait_defs: &defs, live: false, keep_states: true, record_entity_after: true }, &steps,
            &mut |t, e, p, _, s| replay_dispatch(&ReplayParts { kernel: &kernel, credentials: &credentials, answers: &answers }, t, e, p, s, false),
        )
        .map(|report| serde_json::to_value(report).unwrap())
    }

    struct LateFile;

    impl crate::kernel::lazy::LazySource for LateFile {
        fn read(&self, _file: &str) -> Result<crate::kernel::lazy::LazyProgram, String> {
            let schema = from_json_str(
                r#"{"name":"Late","typeContractVersion":1,"orbitals":[{"name":"Late","entity":{"name":"Memo","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Hear","linkedEntity":"Memo","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"heard"}],"transitions":[{"from":"idle","to":"heard","event":"HEARD"}]}}]}]}"#,
            )
            .unwrap();
            Ok(crate::kernel::lazy::LazyProgram { schema })
        }
    }

    fn play_with_lazy(steps: serde_json::Value) -> Result<serde_json::Value, String> {
        let schema: OrbitalSchema = from_json_str(
            r#"{"name":"App","typeContractVersion":1,"orbitals":[{"name":"Main","entity":{"name":"Note","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Idle","linkedEntity":"Note","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[]}}]}],"lazyPages":[{"path":"/late","name":"LatePage","orbital":"Late","orbRef":"lazy/Late.orb","traits":[{"name":"Hear","dispatchMode":"persistedAwaited","listens":[],"embeds":[]}]}]}"#,
        )
        .unwrap();
        let clock = StepClock::new();
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig { clock: Some(clock.dispatch_clock()), ..crate::support::config() },
        );
        kernel.set_lazy_source(Arc::new(LateFile));
        let defs = trait_definitions(&schema);
        kernel.register_schema(schema).unwrap();
        let steps = steps.as_array().unwrap().clone();
        let credentials = StepCredentials::new();
        let answers = StepAnswers::new();
        play_steps(&kernel, &StepSetup { clock: &clock, credentials: &credentials, answers: &answers, trait_defs: &defs, live: false, keep_states: true, record_entity_after: true }, &steps,
            &mut |t, e, p, _, s| replay_dispatch(&ReplayParts { kernel: &kernel, credentials: &credentials, answers: &answers }, t, e, p, s, false),
        )
        .map(|report| serde_json::to_value(report).unwrap())
        .map_err(|r| r.error)
    }

    #[test]
    fn a_step_to_a_lazy_orbitals_trait_mounts_it_and_runs() {
        let report = play_with_lazy(serde_json::json!([{ "trait": "Hear", "event": "HEARD" }])).unwrap();
        assert_eq!(report["steps"][0]["outcomes"][0]["trait"], "Hear");
        let refused = play_with_lazy(serde_json::json!([{ "trait": "Nowhere", "event": "HEARD" }])).unwrap_err();
        assert!(refused.contains("the program has no trait \"Nowhere\""), "control: an unknown trait is still refused: {refused}");
    }

    const RENDERING: &str = r#"{"name":"RenderApp","typeContractVersion":1,"orbitals":[{"name":"Paint","entity":{"name":"Doc","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Painter","linkedEntity":"Doc","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
        {"from":"idle","to":"idle","event":"BAD","effects":[["render-ui","main",{"type":"stack","title":["str/concat","a",null]}]]},
        {"from":"idle","to":"idle","event":"GOOD","effects":[["render-ui","main",{"type":"stack","title":["str/concat","a","b"]}]]}
    ]}}]}]}"#;

    #[test]
    fn a_step_whose_render_errors_is_refused_with_the_error_text() {
        let refused = play_on(RENDERING, serde_json::json!([{ "trait": "Painter", "event": "BAD" }])).unwrap_err();
        assert!(refused.starts_with("step 0: render of trait Painter failed: "), "{refused}");
        assert!(refused.contains("null"), "the evaluation error text is carried: {refused}");
        assert!(play_on(RENDERING, serde_json::json!([{ "trait": "Painter", "event": "GOOD" }])).is_ok(), "control: a render that succeeds passes");
    }

    const LOGGING: &str = r#"{"name":"LogApp","typeContractVersion":1,"orbitals":[{"name":"Logs","entity":{"name":"Doc","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"n","type":"number","default":2}]},"pages":[],"traits":[{"name":"Logger","linkedEntity":"Doc","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
        {"from":"idle","to":"idle","event":"LITERAL","effects":[["log","plain line"]]},
        {"from":"idle","to":"idle","event":"COMPUTED","effects":[["log",["str/concat","n is ","@entity.n"]]]},
        {"from":"idle","to":"idle","event":"LEVELLED","effects":[["log",["str/concat","n is ","@entity.n"],"debug"]]},
        {"from":"idle","to":"idle","event":"BROKEN","effects":[["log",["str/concat","n is ",["+","a",1]]]]}
    ]}}]}]}"#;

    const LOUD_LOGGING: &str = r#"{"name":"LogApp","typeContractVersion":1,"orbitals":[{"name":"Logs","entity":{"name":"Doc","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Logger","linkedEntity":"Doc","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
        {"from":"idle","to":"idle","event":"LOUD","effects":[["log","text","loud"]]}
    ]}}]}]}"#;

    struct Lines(std::sync::Arc<std::sync::Mutex<Vec<(String, tracing::Level, String)>>>);

    impl tracing::Subscriber for Lines {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0.lock().unwrap().push((event.metadata().target().to_string(), *event.metadata().level(), message.0));
        }
    }

    fn logged(event: &str) -> (serde_json::Value, Vec<(String, tracing::Level, String)>) {
        logged_in(LOGGING, event, KernelConfig::new(crate::support::SCHEDULER).load_check)
    }

    fn logged_in(program: &str, event: &str, load_check: crate::config::LoadCheck) -> (serde_json::Value, Vec<(String, tracing::Level, String)>) {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let report = tracing::subscriber::with_default(Lines(lines.clone()), || {
            play_checked(program, serde_json::json!([{ "trait": "Logger", "event": event }]), load_check).map_err(|refusal| refusal.error).unwrap()
        });
        let program: Vec<_> = lines.lock().unwrap().iter().filter(|(target, ..)| target == "almadar:program").cloned().collect();
        (report["steps"][0]["outcomes"][0]["effects"][0].clone(), program)
    }

    const CHAIN: &str = r#"{"name":"ChainApp","typeContractVersion":1,"orbitals":[{"name":"Main","entity":{"name":"Item","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Fanner","linkedEntity":"Item","listens":[{"event":"STEP_NEXT","triggers":"STEP","source":{"kind":"trait","trait":"Fanner"}}],"stateMachine":{"states":[{"name":"searching","isInitial":true}],"transitions":[
        {"from":"searching","to":"searching","event":"STEP","effects":[["emit","STEP_NEXT",{"n":["+","@payload.n",1]}]]}
    ]}}]}]}"#;

    const BOUNDED_CHAIN: &str = r#"{"name":"ChainApp","typeContractVersion":1,"orbitals":[{"name":"Main","entity":{"name":"Item","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Fanner","linkedEntity":"Item","listens":[{"event":"STEP_NEXT","triggers":"STEP","source":{"kind":"trait","trait":"Fanner"}}],"stateMachine":{"states":[{"name":"searching","isInitial":true}],"transitions":[
        {"from":"searching","to":"searching","event":"STEP","guard":[">","@payload.remaining",0],"effects":[["emit","STEP_NEXT",{"remaining":["-","@payload.remaining",1]}]]}
    ]}}]}]}"#;

    const SERVED: &str = r#"{"name":"App","typeContractVersion":1,"orbitals":[
        {"name":"Ui","entity":{"name":"Invite","persistence":"persistent","collection":"invites","access_waivers":{"create_server":"created after the server checks it"},"read_policy":true,"update_policy":true,"delete_policy":true,"fields":[{"name":"id","type":"string"},{"name":"name","type":"string"}]},
         "traits":[{"name":"Viewer","linkedEntity":"Invite","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[{"from":"idle","to":"idle","event":"ASK","effects":[["emit","CLAIM",{}]]}]},"emits":[{"event":"CLAIM","scope":"external"}]}],
         "pages":[{"name":"Home","path":"/","traits":[{"ref":"Viewer"}]}]},
        {"name":"Jobs","entity":{"name":"Invite","persistence":"persistent","collection":"invites","access_waivers":{"create_server":"created after the server checks it"},"read_policy":true,"update_policy":true,"delete_policy":true,"fields":[{"name":"id","type":"string"},{"name":"name","type":"string"}]},
         "traits":[{"name":"Claimer","linkedEntity":"Invite","listens":[{"event":"CLAIM","triggers":"CLAIMED","source":{"kind":"orbital","orbital":"Ui","trait":"Viewer"}}],
           "stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[{"from":"idle","to":"idle","event":"CLAIMED","effects":[["persist","create","Invite",{"id":["str/concat","by-","@user.id"],"name":"x"}]]}]}}],
         "pages":[{"name":"Bg","path":"","protocol":"boot","traits":[{"ref":"Claimer"}]}]}]}"#;

    fn claimer_persist(report: &serde_json::Value) -> serde_json::Value {
        let outcomes = report["steps"][0]["outcomes"].as_array().cloned().unwrap_or_default();
        let claimer = outcomes.iter().find(|o| o["trait"] == "Claimer").cloned().unwrap_or(serde_json::Value::Null);
        claimer["effects"][0].clone()
    }

    fn session_the_step_is_posted_in(trait_name: &str, session: &str) -> Option<String> {
        let schema: OrbitalSchema = from_json_str(SERVED).unwrap();
        let clock = StepClock::new();
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig { clock: Some(clock.dispatch_clock()), ..crate::support::config() },
        );
        let defs = trait_definitions(&schema);
        kernel.register_schema(schema).unwrap();
        let (credentials, answers) = (StepCredentials::new(), StepAnswers::new());
        let posted = std::cell::RefCell::new(None);
        let steps = vec![serde_json::json!({ "trait": trait_name, "event": "ASK", "session": session })];
        let _ = play_steps(&kernel, &StepSetup { clock: &clock, credentials: &credentials, answers: &answers, trait_defs: &defs, live: false, keep_states: true, record_entity_after: true }, &steps, &mut |t, e, p, _, s| {
            *posted.borrow_mut() = Some(s.map(str::to_string));
            replay_dispatch(&ReplayParts { kernel: &kernel, credentials: &credentials, answers: &answers }, t, e, p, s, false)
        });
        posted.into_inner().flatten()
    }

    #[test]
    fn replay_runs_a_program_wide_trait_steps_own_scripted_dispatch_in_its_session() {
        assert_eq!(session_the_step_is_posted_in("Claimer", "s1").as_deref(), Some("s1"));
    }

    #[test]
    fn control_replay_runs_a_session_trait_step_in_its_session() {
        assert_eq!(session_the_step_is_posted_in("Viewer", "s1").as_deref(), Some("s1"));
    }

    #[test]
    fn a_step_naming_a_session_runs_as_a_served_request_and_its_boot_delivery_is_not_a_program_step() {
        let report = play_refusable(SERVED, serde_json::json!([
            { "trait": "Viewer", "event": "ASK", "session": "s1", "identity": { "id": "u1", "role": "member" } }
        ]))
        .unwrap();
        let persist = claimer_persist(&report);
        assert_eq!(persist["status"], "failed", "{report}");
        assert_eq!(persist["code"], "denied", "{report}");
    }

    #[test]
    fn control_a_boot_delivery_into_a_step_owner_program_trait_writes() {
        let stated = SERVED
            .replace(r#"{"name":"Claimer","linkedEntity":"Invite","#, r#"{"name":"Claimer","linkedEntity":"Invite","config":{"stepOwner":{"type":"string","default":"program"}},"#)
            .replace(r#"["str/concat","by-","@user.id"]"#, r#""by-program""#);
        let report = play_refusable(&stated, serde_json::json!([
            { "trait": "Viewer", "event": "ASK", "session": "s1", "identity": { "id": "u1", "role": "member" } }
        ]))
        .unwrap();
        assert_eq!(claimer_persist(&report)["status"], "executed", "{report}");
    }

    #[test]
    fn a_step_naming_no_session_whose_delivery_crosses_into_a_boot_trait_is_refused() {
        let refusal = play_refusable(SERVED, serde_json::json!([
            { "trait": "Viewer", "event": "ASK", "identity": { "id": "u1", "role": "member" } }
        ]))
        .unwrap_err();
        assert!(refusal.error.contains("step 0") && refusal.error.contains("\"Claimer\"") && refusal.error.contains("`session`") && refusal.error.contains("`stepOwner`"), "{}", refusal.error);
    }

    #[test]
    fn control_a_boot_trait_stating_step_owner_is_not_refused_without_a_session() {
        let stated = SERVED.replace(r#"{"name":"Claimer","linkedEntity":"Invite","#, r#"{"name":"Claimer","linkedEntity":"Invite","config":{"stepOwner":{"type":"string","default":"program"}},"#);
        assert!(play_refusable(&stated, serde_json::json!([{ "trait": "Viewer", "event": "ASK", "identity": { "id": "u1", "role": "member" } }])).is_ok());
    }

    #[test]
    fn control_a_step_touching_no_boot_trait_is_not_refused() {
        assert!(play_refusable(CLIENT_REACH, serde_json::json!([{ "trait": "Panel", "event": "GO" }])).is_ok());
    }

    /// A routed panel whose button sends GO, and a boot signer whose SIGN only the program's own cascade delivers.
    const CLIENT_REACH: &str = r#"{"name":"Reach","typeContractVersion":1,"orbitals":[
        {"name":"Ui","entity":{"name":"Obj","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"went","type":"string"}]},
         "traits":[
           {"name":"Panel","linkedEntity":"Obj","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
             {"from":"idle","to":"idle","event":"INIT","effects":[["render-ui","main",{"type":"button","label":"Go","action":"GO"}]]},
             {"from":"idle","to":"idle","event":"GO","effects":[["set","@entity.went","go"]]}]}},
           {"name":"Signer","linkedEntity":"Obj","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
             {"from":"idle","to":"idle","event":"SIGN","effects":[["set","@entity.went","signed"]]}]}}],
         "pages":[{"name":"Home","path":"/","traits":[{"ref":"Panel"}]},{"name":"Bg","path":"","protocol":"boot","traits":[{"ref":"Signer"}]}]}]}"#;

    const EXPECTED_MEMBERS: &str = r#"{"name":"Posts","typeContractVersion":1,"orbitals":[{"name":"Posting",
        "expects":[
          {"kind":"identity","name":"Person","shape":[{"name":"id","type":"string"}]},
          {"kind":"entity","name":"Member","shape":[{"name":"id","type":"string"},{"name":"team","type":"string"},{"name":"user","type":"relation","relation":{"entity":"Person","cardinality":"one"}}]}],
        "entity":{"name":"Post","persistence":"persistent","collection":"posts","create_policy":["array/includes","@held.Member.team",["object/get","@entity","team"]],
          "read_policy":true,"update_policy":true,"delete_policy":true,
          "fields":[{"name":"id","type":"string"},{"name":"team","type":"string"}]},
        "pages":[],"traits":[{"name":"Poster","linkedEntity":"Post","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
          {"from":"idle","to":"idle","event":"POST","effects":[["persist","create","Post",{"id":"p1","team":"red"}]]}]}}]}]}"#;

    fn post_as(held: serde_json::Value) -> serde_json::Value {
        let mut step = serde_json::json!({ "trait": "Poster", "event": "POST", "identity": { "id": "ann" } });
        if !held.is_null() {
            step["held"] = held;
        }
        play_on(EXPECTED_MEMBERS, serde_json::json!([step])).expect("the step plays")["steps"][0]["outcomes"][0]["effects"][0].clone()
    }

    #[test]
    fn a_step_seeding_held_rows_of_an_expected_entity_binds_held_for_its_identity() {
        let seeded = post_as(serde_json::json!({ "Member": [{ "id": "m1", "team": "red", "user": "ann" }] }));
        assert_ne!(seeded["status"], "failed", "{seeded}");
    }

    #[test]
    fn control_without_held_rows_the_held_policy_still_denies() {
        let unseeded = post_as(serde_json::Value::Null);
        assert_eq!(unseeded["status"], "failed", "{unseeded}");
    }

    #[test]
    fn control_held_rows_of_another_viewer_or_team_do_not_admit() {
        let other_viewer = post_as(serde_json::json!({ "Member": [{ "id": "m1", "team": "red", "user": "bob" }] }));
        assert_eq!(other_viewer["status"], "failed", "{other_viewer}");
        let other_team = post_as(serde_json::json!({ "Member": [{ "id": "m1", "team": "blue", "user": "ann" }] }));
        assert_eq!(other_team["status"], "failed", "{other_team}");
    }

    #[test]
    fn a_held_row_without_an_id_refuses_the_step() {
        let refused = play_on(EXPECTED_MEMBERS, serde_json::json!([
            { "trait": "Poster", "event": "POST", "identity": { "id": "ann" }, "held": { "Member": [{ "team": "red" }] } }
        ]));
        assert!(refused.unwrap_err().contains("needs a string id"));
    }

    fn first_outcome(report: &serde_json::Value) -> serde_json::Value {
        report["steps"][0]["outcomes"][0].clone()
    }

    const EMITS: &str = r#"{"name":"EmitApp","typeContractVersion":1,"orbitals":[{"name":"Emits","entity":{"name":"Row","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Sender","linkedEntity":"Row","emits":[{"event":"DONE","payloadSchema":[{"name":"n","type":"number"}]}],"stateMachine":{"states":[{"name":"idle","isInitial":true}],"events":[{"key":"MISFIT","name":"Misfit"},{"key":"FIT","name":"Fit"}],"transitions":[
        {"from":"idle","to":"idle","event":"MISFIT","effects":[["emit","DONE",{"n":"one"}]]},
        {"from":"idle","to":"idle","event":"FIT","effects":[["emit","DONE",{"n":1}]]}
    ]}}]}]}"#;

    // I8: a replayed step reports what the kernel refused while it played it, so the goldens runner can census it.
    #[test]
    fn refusal_census_a_replayed_step_reports_the_emit_payload_it_refused() {
        let report = play_on(EMITS, serde_json::json!([{ "trait": "Sender", "event": "MISFIT" }])).unwrap();
        assert_eq!(report["steps"][0]["refused"], serde_json::json!({ "refusedEmitPayloads": 1 }), "{report}");
    }

    #[test]
    fn refusal_census_control_a_replayed_step_that_refused_nothing_reports_no_refusal() {
        let report = play_on(EMITS, serde_json::json!([{ "trait": "Sender", "event": "FIT" }, { "trait": "Sender", "event": "MISFIT" }])).unwrap();
        assert!(report["steps"][0].get("refused").is_none(), "{report}");
        assert_eq!(report["steps"][1]["refused"], serde_json::json!({ "refusedEmitPayloads": 1 }), "only the step that refused: {report}");
    }

    #[test]
    fn a_step_played_as_a_client_is_refused_an_event_no_client_can_send() {
        let report = play_on(CLIENT_REACH, serde_json::json!([{ "trait": "Signer", "event": "SIGN", "client": true }])).unwrap();
        let outcome = first_outcome(&report);
        assert_eq!(outcome["executed"], false, "{report}");
        assert!(outcome["failure"].as_str().is_some_and(|f| f.starts_with("not-client-sendable: ")), "{report}");
    }

    #[test]
    fn control_a_step_played_as_a_client_plays_a_control_event() {
        let report = play_on(CLIENT_REACH, serde_json::json!([{ "trait": "Panel", "event": "GO", "client": true }])).unwrap();
        let outcome = first_outcome(&report);
        assert_eq!((outcome["executed"].clone(), outcome["failure"].clone()), (serde_json::json!(true), serde_json::Value::Null), "{report}");
    }

    #[test]
    fn control_the_internal_step_played_by_the_program_runs() {
        let report = play_on(CLIENT_REACH, serde_json::json!([{ "trait": "Signer", "event": "SIGN" }])).unwrap();
        assert_eq!(first_outcome(&report)["executed"], true, "{report}");
    }

    #[test]
    fn a_client_flag_that_is_not_a_boolean_refuses_the_step() {
        let refusal = play_refusable(CLIENT_REACH, serde_json::json!([{ "trait": "Panel", "event": "GO", "client": "yes" }])).unwrap_err();
        assert!(refusal.error.contains("`client` must be true or false"), "{}", refusal.error);
    }

    #[test]
    fn a_session_that_is_not_a_non_empty_string_refuses_the_step() {
        let refusal = play_refusable(SERVED, serde_json::json!([{ "trait": "Viewer", "event": "ASK", "session": "" }])).unwrap_err();
        assert!(refusal.error.contains("`session` must be"), "{}", refusal.error);
    }

    #[test]
    fn a_step_cut_at_the_cap_refuses_the_replay() {
        let refusal = play_refusable(CHAIN, serde_json::json!([
            { "trait": "Fanner", "event": "STEP", "payload": { "n": 0 } }
        ]))
        .unwrap_err();
        assert!(!refusal.success);
        assert!(refusal.error.contains("cascade-cap") && refusal.error.contains("2000"), "{}", refusal.error);
        assert!(!refusal.outcomes.is_empty());
    }

    #[test]
    fn control_a_step_under_the_cap_reports_success() {
        let report = play_refusable(BOUNDED_CHAIN, serde_json::json!([
            { "trait": "Fanner", "event": "STEP", "payload": { "remaining": 3 } }
        ]))
        .unwrap();
        assert_eq!(report["success"], serde_json::json!(true), "{report}");
    }

    #[test]
    fn a_log_effect_prints_its_evaluated_message_under_the_program_namespace_at_its_level() {
        let (effect, lines) = logged("LITERAL");
        assert_eq!(effect["status"], "executed");
        assert_eq!(lines, [("almadar:program".to_string(), tracing::Level::INFO, "plain line".to_string())]);
        let (effect, lines) = logged("COMPUTED");
        assert_eq!(effect["status"], "executed", "a computed message is a log, not a skipped effect: {effect}");
        assert_eq!(lines, [("almadar:program".to_string(), tracing::Level::INFO, "n is 2".to_string())]);
        let (_, lines) = logged("LEVELLED");
        assert_eq!(lines, [("almadar:program".to_string(), tracing::Level::DEBUG, "n is 2".to_string())]);
    }

    #[test]
    fn a_log_message_that_fails_to_evaluate_fails_the_effect_and_prints_nothing() {
        let (effect, lines) = logged("BROKEN");
        assert_eq!(effect["status"], "failed", "{effect}");
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn a_log_with_an_unknown_level_is_not_an_effect() {
        let codes: Vec<String> = crate::kernel::load_check::check(&from_json_str(LOUD_LOGGING).unwrap()).into_iter().map(|finding| finding.code).collect();
        assert_eq!(codes, [crate::kernel::load_check::EFFECT_UNPARSEABLE], "the default refuses it at load");
        // Report: a program that reached the kernel unchecked fails the log it cannot read, never skips it.
        let (effect, lines) = logged_in(LOUD_LOGGING, "LOUD", crate::config::LoadCheck::Report);
        assert_eq!(effect["status"], "failed", "{effect}");
        assert!(lines.is_empty());
    }

    const GPU: &str = r#"{"name":"GpuApp","typeContractVersion":1,"osGrants":{"gpu":[{"target":"device:1024","kinds":["open"]}]},"orbitals":[{"name":"Gpu","entity":{"name":"Job","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Host","linkedEntity":"Job","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"opening"},{"name":"opened"},{"name":"made"},{"name":"failed"}],"transitions":[
        {"from":"idle","to":"opening","event":"OPEN","effects":[["gpu/device-open",{},{"key":"dev","emit":{"success":"OPENED","failure":"FAILED"}}]]},
        {"from":"opening","to":"opened","event":"OPENED","effects":[["gpu/buffer-create","@payload.value.device",{"size":16,"usage":["storage"]},{"key":"buf","emit":{"success":"MADE","failure":"FAILED"}}]]},
        {"from":"opened","to":"made","event":"MADE"},
        {"from":"opening","to":"failed","event":"FAILED"},
        {"from":"opened","to":"failed","event":"FAILED"}
    ]}}]}]}"#;

    fn last_state(report: &serde_json::Value) -> serde_json::Value {
        report["steps"][0]["outcomes"].as_array().and_then(|o| o.last()).map(|o| o["newState"].clone()).unwrap_or_default()
    }

    fn open_answer() -> serde_json::Value {
        serde_json::json!({ "operator": "gpu/device-open", "ok": { "device": 1, "features": [], "limits": {} } })
    }

    fn buffer_answer() -> serde_json::Value {
        serde_json::json!({ "operator": "gpu/buffer-create", "ok": { "buffer": 7 } })
    }

    #[test]
    fn a_scripted_deferred_answer_is_completed_by_the_kernel_which_mints_the_handle_the_next_ask_uses() {
        let report = play_on(GPU, serde_json::json!([
            { "trait": "Host", "event": "OPEN", "answers": [open_answer(), buffer_answer()] }
        ]))
        .unwrap();
        let step = &report["steps"][0];
        assert_eq!(last_state(&report), "made", "the minted device took the buffer ask to MADE: {report}");
        let events: Vec<_> = step["outcomes"].as_array().unwrap().iter().map(|o| o["event"].clone()).collect();
        assert_eq!(events, [serde_json::json!("OPEN"), serde_json::json!("OPENED"), serde_json::json!("MADE")], "{report}");
        assert_eq!(step["pendingAsks"], serde_json::json!([]), "both asks ended: {report}");
    }

    #[test]
    fn control_a_device_fed_as_a_payload_is_a_forged_number_and_the_kernel_refuses_it() {
        let report = play_on(GPU, serde_json::json!([
            { "trait": "Host", "from": "opening", "event": "OPENED", "payload": { "value": { "device": 1 }, "key": "dev" }, "answers": [] }
        ]))
        .unwrap();
        assert_eq!(last_state(&report), "failed", "{report}");
    }

    #[test]
    fn a_scripted_error_answer_takes_the_failure_route() {
        let report = play_on(GPU, serde_json::json!([
            { "trait": "Host", "event": "OPEN", "answers": [{ "operator": "gpu/device-open", "error": { "kind": "denied", "message": "no adapter" } }] }
        ]))
        .unwrap();
        assert_eq!(last_state(&report), "failed", "{report}");
    }

    #[test]
    fn without_answers_a_keyed_ask_stays_pending() {
        let report = play_on(GPU, serde_json::json!([{ "trait": "Host", "event": "OPEN" }])).unwrap();
        let step = &report["steps"][0];
        assert_eq!(last_state(&report), "opening", "{report}");
        assert_eq!(step["pendingAsks"][0]["operator"], "gpu/device-open", "{report}");
    }

    #[test]
    fn an_answer_no_ask_takes_refuses_the_step() {
        let error = play_on(GPU, serde_json::json!([
            { "trait": "Host", "event": "OPEN", "answers": [open_answer(), buffer_answer(), { "operator": "gpu/submit", "ok": { "reads": [] } }] }
        ]))
        .unwrap_err();
        assert!(error.contains("no ask took answers[2] (gpu/submit)"), "{error}");
    }

    const CONSENT: &str = r#"{"name":"ConsentApp","typeContractVersion":1,"orbitals":[{"name":"Consents","entity":{"name":"Grant","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"seen","type":"string","default":""}]},"pages":[],"traits":[{"name":"Caller","linkedEntity":"Grant","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"granted"},{"name":"failed"}],"transitions":[
        {"from":"idle","to":"idle","event":"GO","effects":[["audio/clock",{"key":"c1","emit":{"success":"GRANTED","failure":"FAILED"}}]]},
        {"from":"idle","to":"idle","event":"GO_SUCCESS_ONLY","effects":[["audio/clock",{"key":"c2","emit":{"success":"GRANTED"}}]]},
        {"from":"idle","to":"granted","event":"GRANTED","effects":[["set","@entity.seen",["str/concat","@payload.code","-","@payload.key"]]]},
        {"from":"idle","to":"failed","event":"FAILED","effects":[["set","@entity.seen",["str/concat","@payload.kind","-","@payload.error","-","@payload.key"]]]}
    ]}}]}],"_metadata":{"operatorSites":{"audio/clock":"client"}}}"#;

    #[test]
    fn a_program_places_its_own_operators_and_a_run_of_another_program_on_the_same_thread_does_not_inherit_them() {
        let answers = serde_json::json!([{ "operator": "zz-unplaced/ask", "ok": { "code": "abc" } }]);
        let mine = BTreeMap::from([("zz-unplaced/ask".to_string(), orbital_core_base::runs_on::RunsOn::Client)]);
        let placed = scripted_answers(0, &answers, false, &mine).unwrap();
        assert_eq!(placed.host.len(), 1, "the program's own site table places its ask");
        let error = scripted_answers(0, &answers, false, &BTreeMap::new()).err().unwrap();
        assert!(error.contains("is not an os operator or a client host ask"), "control: another program's table does not carry it: {error}");
    }

    fn consent_step(event: &str, answer: serde_json::Value) -> Result<serde_json::Value, String> {
        play_on(CONSENT, serde_json::json!([{ "trait": "Caller", "event": event, "answers": [answer] }]))
    }

    #[test]
    fn a_host_ask_answer_fires_the_success_route_with_its_fields_and_the_key() {
        let report = consent_step("GO", serde_json::json!({ "operator": "audio/clock", "ok": { "code": "abc" } })).unwrap();
        assert_eq!(last_state(&report), "granted", "{report}");
        assert_eq!(report["steps"][0]["entityAfter"]["seen"], "abc-c1", "{report}");
    }

    #[test]
    fn a_host_ask_answer_with_an_error_fires_the_failure_route_with_its_kind() {
        let report = consent_step("GO", serde_json::json!({ "operator": "audio/clock", "error": { "kind": "unavailable", "message": "no popup" } })).unwrap();
        assert_eq!(last_state(&report), "failed", "{report}");
        assert_eq!(report["steps"][0]["entityAfter"]["seen"], "unavailable-no popup-c1", "{report}");
    }

    #[test]
    fn control_a_host_ask_with_no_answer_fails_unavailable_as_a_step_with_no_host() {
        let report = play_on(CONSENT, serde_json::json!([{ "trait": "Caller", "event": "GO", "answers": [] }])).unwrap();
        assert_eq!(last_state(&report), "failed", "{report}");
        assert!(report["steps"][0]["entityAfter"]["seen"].as_str().unwrap_or("").starts_with("unavailable-"), "{report}");
    }

    #[test]
    fn a_host_ask_answer_for_an_outcome_the_ask_declared_no_route_for_fires_nothing() {
        let report = consent_step("GO_SUCCESS_ONLY", serde_json::json!({ "operator": "audio/clock", "error": { "kind": "invalid", "message": "x" } })).unwrap();
        assert_eq!(last_state(&report), "idle", "{report}");
        assert!(report["steps"][0]["entityAfter"]["seen"].as_str().unwrap_or("").is_empty(), "no route fired: {report}");
    }

    #[test]
    fn a_host_ask_answer_no_ask_takes_refuses_the_step() {
        let error = consent_step("GO", serde_json::json!({ "operator": "audio/clock", "ok": { "code": "a" } }))
            .and_then(|_| {
                play_on(CONSENT, serde_json::json!([{ "trait": "Caller", "event": "GO", "answers": [
                    { "operator": "audio/clock", "ok": { "code": "a" } },
                    { "operator": "audio/clock", "ok": { "code": "b" } }
                ] }]))
            })
            .unwrap_err();
        assert!(error.contains("no ask took answers[1] (audio/clock)"), "{error}");
    }

    #[test]
    fn a_pending_host_ask_answer_leaves_the_ask_open_and_the_trait_waiting() {
        let report = consent_step("GO", serde_json::json!({ "operator": "audio/clock", "pending": true })).unwrap();
        assert_eq!(last_state(&report), "idle", "{report}");
        assert!(report["steps"][0]["entityAfter"]["seen"].as_str().unwrap_or("").is_empty(), "no route fired: {report}");
    }

    const CAMERA: &str = r#"{"name":"CameraApp","typeContractVersion":1,"orbitals":[{"name":"Cameras","entity":{"name":"Shot","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"seen","type":"string","default":""}]},"pages":[],"traits":[{"name":"Camera","linkedEntity":"Shot","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"capturing"},{"name":"failed"}],"transitions":[
        {"from":"idle","to":"capturing","event":"GO","effects":[["browser/camera-capture",{"facing":"user","emit":{"success":"TAKEN","failure":"FAILED","cancelled":"CLOSED"}}]]},
        {"from":"capturing","to":"idle","event":"TAKEN","effects":[]},
        {"from":"capturing","to":"idle","event":"CLOSED","effects":[]},
        {"from":"capturing","to":"failed","event":"FAILED","effects":[["set","@entity.seen",["str/concat","@payload.kind","-","@payload.error"]]]}
    ]}}]}],"_metadata":{"operatorSites":{"browser/camera-capture":"client"}}}"#;

    #[test]
    fn a_pending_camera_answer_leaves_the_photo_ask_open_and_the_trait_capturing() {
        let report = play_on(CAMERA, serde_json::json!([{ "trait": "Camera", "event": "GO", "answers": [{ "operator": "browser/camera-capture", "pending": true }] }])).unwrap();
        assert_eq!(report["steps"][0]["entityAfter"]["seen"], "", "no failure route fired: {report}");
        assert_eq!(last_state(&report), "capturing", "{report}");
    }

    #[test]
    fn control_a_camera_answer_with_an_error_fires_the_failure_route_with_its_kind() {
        let report = play_on(CAMERA, serde_json::json!([{ "trait": "Camera", "event": "GO", "answers": [{ "operator": "browser/camera-capture", "error": { "kind": "denied", "message": "no" } }] }])).unwrap();
        assert_eq!(report["steps"][0]["entityAfter"]["seen"], "denied-no", "{report}");
    }

    #[test]
    fn a_cancelled_camera_answer_fires_the_cancelled_route() {
        let report = play_on(CAMERA, serde_json::json!([{ "trait": "Camera", "event": "GO", "answers": [{ "operator": "browser/camera-capture", "cancelled": true }] }])).unwrap();
        assert_eq!(last_state(&report), "idle", "{report}");
    }

    #[test]
    fn control_a_pending_answer_no_ask_takes_refuses_the_step() {
        let two = serde_json::json!([{ "trait": "Caller", "event": "GO", "answers": [
            { "operator": "audio/clock", "pending": true },
            { "operator": "audio/clock", "pending": true }
        ] }]);
        let error = play_on(CONSENT, two).unwrap_err();
        assert!(error.contains("no ask took answers[1] (audio/clock)"), "{error}");
    }

    #[test]
    fn a_host_ask_answer_naming_an_operator_that_is_neither_os_nor_client_is_refused() {
        let error = consent_step("GO", serde_json::json!({ "operator": "str/concat", "ok": {} })).unwrap_err();
        assert!(error.contains("is not an os operator or a client host ask"), "{error}");
    }

    #[test]
    fn a_malformed_answer_refuses_the_step() {
        for (answer, says) in [
            (serde_json::json!({ "operator": "gpu/nope", "ok": {} }), "is not an os operator"),
            (serde_json::json!({ "operator": "gpu/device-open" }), "exactly one of `ok` or `error`"),
            (serde_json::json!({ "operator": "gpu/device-open", "ok": {}, "error": { "kind": "io", "message": "x" } }), "exactly one of `ok` or `error`"),
            (serde_json::json!({ "operator": "gpu/device-open", "error": { "kind": "nope", "message": "x" } }), "`error` must be"),
            (serde_json::json!({ "operator": "gpu/device-open", "ok": {}, "extra": 1 }), "unknown key `extra`"),
            (serde_json::json!({ "operator": "gpu/device-open", "pending": false }), "`pending` must be true"),
            (serde_json::json!({ "operator": "gpu/device-open", "pending": true, "ok": {} }), "`pending` must be true"),
            (serde_json::json!({ "operator": "gpu/device-open", "pending": true }), "`pending` is only for a client host ask"),
            (serde_json::json!({ "operator": "gpu/device-open", "cancelled": true }), "only for a client host ask"),
        ] {
            let error = play_on(GPU, serde_json::json!([{ "trait": "Host", "event": "OPEN", "answers": [answer] }])).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
    }

    #[test]
    fn a_step_holds_only_its_own_credentials_and_the_report_never_shows_the_value() {
        let go = |step: serde_json::Value| play_on(KEYED, serde_json::json!([step]));
        let held = go(serde_json::json!({ "trait": "Host", "event": "GO", "credentials": { "PW_NAME": "hunter2" } })).unwrap();
        assert_eq!(
            held["steps"][0]["entityAfter"]["len"],
            serde_json::json!(7),
            "{held}"
        );
        assert!(
            !held.to_string().contains("hunter2"),
            "the credential value stays out of the report: {held}"
        );
        for unheld in [
            serde_json::json!({ "trait": "Host", "event": "GO" }),
            serde_json::json!({ "trait": "Host", "event": "GO", "credentials": { "OTHER": "hunter2" } }),
        ] {
            let report = go(unheld).unwrap();
            assert_eq!(
                report["steps"][0]["entityAfter"]["len"],
                serde_json::json!(-1),
                "control: not held is -1: {report}"
            );
        }
        let two = play_on(
            KEYED,
            serde_json::json!([
                { "trait": "Host", "event": "GO", "credentials": { "PW_NAME": "abc" } },
                { "trait": "Host", "event": "GO" }
            ]),
        )
        .unwrap();
        assert_eq!(
            two["steps"][0]["entityAfter"]["len"],
            serde_json::json!(3),
            "{two}"
        );
        assert_eq!(
            two["steps"][1]["entityAfter"]["len"],
            serde_json::json!(-1),
            "a step's credentials end with the step: {two}"
        );
        assert!(
            go(serde_json::json!({ "trait": "Host", "event": "GO", "credentials": 3 }))
                .unwrap_err()
                .contains("`credentials`")
        );
        assert!(go(
            serde_json::json!({ "trait": "Host", "event": "GO", "credentials": { "PW_NAME": 3 } })
        )
        .unwrap_err()
        .contains("must be a string"));
    }

    #[test]
    fn a_step_with_from_plays_from_that_state_and_reports_the_row_it_moved() {
        let report = play(serde_json::json!([
            { "trait": "Modes", "event": "KEY", "payload": { "key": "i" } },
            { "trait": "Modes", "event": "KEY", "payload": { "key": "v" }, "from": "NORMAL" }
        ]))
        .unwrap();
        let second = &report["steps"][1]["outcomes"][0];
        assert_eq!(second["previousState"], "NORMAL");
        assert_eq!(second["newState"], "VISUAL");
        assert_eq!(second["firedArm"], 1);
        assert_eq!(
            report["steps"][0]["entities"]["Modes"]["count"],
            serde_json::json!(1),
            "{report}"
        );
    }

    #[test]
    fn control_without_from_the_step_plays_where_the_last_one_left_the_trait_and_moves_no_row() {
        let report = play(serde_json::json!([
            { "trait": "Modes", "event": "KEY", "payload": { "key": "i" } },
            { "trait": "Modes", "event": "KEY", "payload": { "key": "v" } }
        ]))
        .unwrap();
        let second = &report["steps"][1]["outcomes"][0];
        assert_eq!(second["previousState"], "INSERT");
        assert_eq!(second["executed"], false);
        assert_eq!(
            report["steps"][1]["entities"],
            serde_json::json!({}),
            "{report}"
        );
    }

    /// One arm from `ready`, on a trait of a boot page and on a trait of a route page.
    const PLACED: &str = r#"{"name":"Placed","typeContractVersion":1,"orbitals":[{"name":"Main","entity":{"name":"Item","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"note","type":"string"}]},
        "traits":[
          {"name":"Booted","linkedEntity":"Item","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"ready"},{"name":"done"}],"transitions":[{"from":"ready","to":"done","event":"GO","effects":[["set","@entity.note",["str/concat","@entity.note","!"]]]}]}},
          {"name":"Paged","linkedEntity":"Item","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"ready"},{"name":"done"}],"transitions":[{"from":"ready","to":"done","event":"GO","effects":[["set","@entity.note",["str/concat","@entity.note","!"]]]}]}}],
        "pages":[{"name":"Home","path":"/","traits":[{"ref":"Paged"}]},{"name":"Bg","path":"","protocol":"boot","traits":[{"ref":"Booted"}]}]}]}"#;

    fn seeded_step(trait_name: &str, session: Option<&str>) -> serde_json::Value {
        let mut step = serde_json::json!({ "trait": trait_name, "event": "GO", "from": "ready", "entity": { "note": "seeded" } });
        if let Some(session) = session {
            step["session"] = serde_json::json!(session);
        }
        step
    }

    fn assert_played_from_the_seed(report: &serde_json::Value, trait_name: &str) {
        let step = &report["steps"][0];
        assert_eq!(step["outcomes"][0]["previousState"], "ready", "{report}");
        assert_eq!(step["outcomes"][0]["newState"], "done", "{report}");
        assert_eq!(step["entityAfter"]["note"], "seeded!", "{report}");
        assert_eq!(step["entities"][trait_name]["note"], "seeded!", "{report}");
        assert_eq!(step["states"][trait_name], "done", "{report}");
    }

    #[test]
    fn a_boot_trait_step_naming_a_session_is_seeded_in_the_program_that_steps_it() {
        let report = play_on(PLACED, serde_json::json!([seeded_step("Booted", Some("s1"))])).unwrap();
        assert_played_from_the_seed(&report, "Booted");
    }

    #[test]
    fn control_a_route_trait_step_naming_a_session_is_seeded_in_that_session() {
        let report = play_on(PLACED, serde_json::json!([seeded_step("Paged", Some("s1"))])).unwrap();
        assert_played_from_the_seed(&report, "Paged");
    }

    #[test]
    fn control_a_live_boot_trait_step_naming_no_session_is_seeded_in_the_program() {
        let schema: OrbitalSchema = from_json_str(PLACED).unwrap();
        let clock = StepClock::new();
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig { clock: Some(clock.dispatch_clock()), ..crate::support::config() },
        );
        let defs = trait_definitions(&schema);
        kernel.register_schema(schema).unwrap();
        let (credentials, answers) = (StepCredentials::new(), StepAnswers::new());
        let steps = vec![seeded_step("Booted", None)];
        let report = play_steps(&kernel, &StepSetup { clock: &clock, credentials: &credentials, answers: &answers, trait_defs: &defs, live: true, keep_states: true, record_entity_after: true }, &steps,
            &mut |t, e, p, _, s| replay_dispatch(&ReplayParts { kernel: &kernel, credentials: &credentials, answers: &answers }, t, e, p, s, false),
        )
        .unwrap();
        assert_played_from_the_seed(&serde_json::to_value(report).unwrap(), "Booted");
    }

    #[test]
    fn a_seeded_entity_is_the_row_the_step_starts_from() {
        let report = play(serde_json::json!([
            { "trait": "Modes", "event": "KEY", "payload": { "key": "i" }, "entity": { "count": 41 } }
        ]))
        .unwrap();
        assert_eq!(
            report["steps"][0]["entityAfter"]["count"],
            serde_json::json!(42),
            "{report}"
        );
    }

    #[test]
    fn edge_a_malformed_step_or_unknown_trait_is_refused() {
        let refusal = |step: serde_json::Value| play(serde_json::json!([step])).unwrap_err();
        assert!(
            refusal(serde_json::json!({ "trait": "Nope", "event": "KEY" })).contains("\"Nope\"")
        );
        assert!(
            refusal(serde_json::json!({ "trait": "Modes" })).contains("names neither")
        );
        assert!(
            refusal(serde_json::json!({ "trait": "Modes", "event": "KEY", "entity": 3 }))
                .contains("`entity`")
        );
        assert!(
            refusal(serde_json::json!({ "trait": "Modes", "event": "KEY", "now": "x" }))
                .contains("`now`")
        );
        assert!(
            refusal(serde_json::json!({ "trait": "Modes", "event": "KEY", "settleMs": 5 }))
                .contains("live call only")
        );
    }

    #[test]
    fn g_std_300_each_steps_states_are_the_states_after_that_step() {
        let report = play(serde_json::json!([
            { "trait": "Modes", "event": "KEY", "payload": { "key": "i" } },
            { "trait": "Modes", "event": "KEY", "payload": { "key": "x" } }
        ]))
        .unwrap();
        assert_eq!(report["steps"][0]["outcomes"][0]["newState"], "INSERT");
        assert_eq!(report["steps"][0]["states"]["Modes"], "INSERT");
        let control = play(serde_json::json!([
            { "trait": "Modes", "event": "KEY", "payload": { "key": "x" } }
        ]))
        .unwrap();
        assert_eq!(control["steps"][0]["states"]["Modes"], "NORMAL");
    }

    #[test]
    fn a_refusal_mid_replay_carries_the_failing_trait_and_the_outcomes_so_far() {
        let refusal = play_refusable(
            MODES,
            serde_json::json!([
                { "trait": "Modes", "event": "KEY", "payload": { "key": "i" } },
                { "trait": "Nope", "event": "KEY" }
            ]),
        )
        .unwrap_err();
        assert_eq!(refusal.trait_name.as_deref(), Some("Nope"));
        assert_eq!(refusal.outcomes.len(), 1);
        assert_eq!(refusal.outcomes[0].trait_name, "Modes");
        assert_eq!(refusal.outcomes[0].new_state, "INSERT");
        let outside = play_refusable(MODES, serde_json::json!([{ "event": "KEY" }])).unwrap_err();
        assert_eq!(outside.trait_name, None);
        assert!(outside.outcomes.is_empty());
    }

    fn played(keep_states: bool, steps: &serde_json::Value) -> StepReport {
        let schema: OrbitalSchema = from_json_str(MODES).unwrap();
        let clock = StepClock::new();
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig { clock: Some(clock.dispatch_clock()), ..crate::support::config() },
        );
        let defs = trait_definitions(&schema);
        kernel.register_schema(schema).unwrap();
        let (credentials, answers) = (StepCredentials::new(), StepAnswers::new());
        play_steps(&kernel, &StepSetup { clock: &clock, credentials: &credentials, answers: &answers, trait_defs: &defs, live: false, keep_states, record_entity_after: true }, steps.as_array().unwrap(),
            &mut |t, e, p, _, s| replay_dispatch(&ReplayParts { kernel: &kernel, credentials: &credentials, answers: &answers }, t, e, p, s, false))
        .expect("the steps play")
    }

    #[test]
    fn a_play_that_keeps_no_states_answers_the_same_outcomes_without_every_traits_state() {
        let steps = serde_json::json!([
            { "trait": "Modes", "from": "NORMAL", "event": "KEY", "payload": { "key": "i" } },
            { "trait": "Modes", "from": "NORMAL", "event": "KEY", "payload": { "key": "v" } },
            { "trait": "Modes", "from": "NORMAL", "event": "KEY", "payload": { "key": "x" } }
        ]);
        let kept = played(true, &steps);
        let lean = played(false, &steps);
        assert_eq!(kept.steps.len(), 3);
        assert_eq!(lean.steps.len(), 3);
        for (k, l) in kept.steps.iter().zip(&lean.steps) {
            assert_eq!(serde_json::to_value(&k.outcomes).unwrap(), serde_json::to_value(&l.outcomes).unwrap());
            assert_eq!(k.entity_after, l.entity_after);
            assert_eq!(serde_json::to_value(&k.pending_asks).unwrap(), serde_json::to_value(&l.pending_asks).unwrap());
            assert!(l.states.is_empty(), "a lean play keeps no per-step map of every trait's state");
            assert!(l.entities.is_empty(), "nor every executed trait's entity");
        }
        assert_eq!(kept.dispatch_modes, lean.dispatch_modes);
        assert_eq!(kept.steps[0].states["Modes"], "INSERT", "control: a kept play still records every trait's state");
        assert!(!kept.steps[0].entities.is_empty(), "control: and the executed traits' entities");
    }

    #[test]
    fn a_play_records_entity_after_only_when_asked() {
        let steps = serde_json::json!([{ "trait": "Modes", "from": "NORMAL", "event": "KEY", "payload": { "key": "i" } }]);
        let recorded = |ask: bool| {
            let schema: OrbitalSchema = from_json_str(MODES).unwrap();
            let clock = StepClock::new();
            let kernel = RuntimeKernel::new(
                RuntimeEnvironment::Server,
                Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
                KernelConfig { clock: Some(clock.dispatch_clock()), ..crate::support::config() },
            );
            let defs = trait_definitions(&schema);
            kernel.register_schema(schema).unwrap();
            let (credentials, answers) = (StepCredentials::new(), StepAnswers::new());
            let mut seen = false;
            play_steps(&kernel, &StepSetup { clock: &clock, credentials: &credentials, answers: &answers, trait_defs: &defs, live: false, keep_states: false, record_entity_after: ask }, steps.as_array().unwrap(), &mut |t, e, p, _, s| {
                seen |= kernel.records_entity_after();
                replay_dispatch(&ReplayParts { kernel: &kernel, credentials: &credentials, answers: &answers }, t, e, p, s, false)
            })
            .expect("the steps play");
            seen
        };
        assert!(!recorded(false), "a live run records no entity_after snapshot");
        assert!(recorded(true), "control: a verifier's run records it");
    }

    const TICKED: &str = r#"{"name":"TickApp","typeContractVersion":1,"orbitals":[{"name":"Beat","entity":{"name":"Counter","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"n","type":"number","default":0}]},"pages":[],"traits":[{"name":"Beater","linkedEntity":"Counter","stateMachine":{"states":[{"name":"on","isInitial":true},{"name":"off"}],"transitions":[{"from":"on","to":"off","event":"STOP"}]},"ticks":[{"name":"bump","interval":1000,"appliesTo":["on"],"effects":[["set","@entity.n",["+","@entity.n",1]]]}]}]}]}"#;

    #[test]
    fn a_tick_step_runs_the_trait_tick_as_the_driver_does() {
        let report = play_on(TICKED, serde_json::json!([{"trait":"Beater","tick":"bump"}])).expect("the tick step plays");
        assert_eq!(report["steps"][0]["outcomes"][0]["trait"], "Beater");
        assert_eq!(report["steps"][0]["outcomes"][0]["executed"], true);
        assert_eq!(report["steps"][0]["entityAfter"]["n"], 1);
    }

    const WAITING: &str = r#"{"name":"WaitApp","typeContractVersion":1,"orbitals":[{"name":"Waits","entity":{"name":"Hold","persistence":"runtime","fields":[{"name":"id","type":"string","required":true},{"name":"late","type":"number"}]},"traits":[{"name":"Waiter","linkedEntity":"Hold","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"waiting"}],"events":[{"key":"LOOK","name":"LOOK","payloadSchema":[]}],"transitions":[{"from":"waiting","to":"waiting","event":"LOOK"},{"from":"idle","to":"idle","event":"LOOK"}]},"ticks":[{"name":"look","interval":100,"effects":[["set","@entity.late",0]]},{"name":"expire","interval":100,"appliesTo":["waiting"],"afterEntryMs":60000,"effects":[["set","@entity.late",1]]}]}]}]}"#;

    /// Whether the tick bound to a minute in the state ran `later` ms after a step stating its own time started in it (a tick
    /// with no transition, so nothing but the start enters the state).
    fn expired_after(later: i64) -> bool {
        let report = play_on(WAITING, serde_json::json!([
            { "trait": "Waiter", "from": "waiting", "tick": "look", "now": 1_000_000 },
            { "trait": "Waiter", "tick": "expire", "now": 1_000_000 + later }
        ])).expect("the steps play");
        report["steps"][1].to_string().contains("\"late\":1")
    }

    // A step's stated time is the time its starting state is entered at, so a later step's time decides whether a bound of
    // that state has passed, whatever day the replay runs on.
    #[test]
    fn a_state_a_step_starts_in_is_entered_at_the_steps_stated_time() {
        assert!(expired_after(61_000), "a minute and a second later the bound has passed");
        assert!(!expired_after(30_000), "control: half a minute later it has not");
    }

    #[test]
    fn control_a_tick_whose_applies_to_excludes_the_state_does_nothing() {
        let report = play_on(TICKED, serde_json::json!([{"trait":"Beater","from":"off","tick":"bump"}])).expect("the tick step plays");
        let outcomes = report["steps"][0]["outcomes"].as_array().cloned().unwrap_or_default();
        assert!(outcomes.iter().all(|o| o["executed"] == false), "{outcomes:?}");
        assert_eq!(report["steps"][0]["entityAfter"]["n"], 0);
    }

    #[test]
    fn a_step_naming_both_event_and_tick_or_an_unknown_tick_is_refused() {
        let both = play_on(TICKED, serde_json::json!([{"trait":"Beater","event":"STOP","tick":"bump"}])).unwrap_err();
        assert!(both.contains("an `event` or a `tick`, not both"), "{both}");
        let neither = play_on(TICKED, serde_json::json!([{"trait":"Beater"}])).unwrap_err();
        assert!(neither.contains("neither"), "{neither}");
        let unknown = play_on(TICKED, serde_json::json!([{"trait":"Beater","tick":"nope"}]));
        assert!(unknown.is_err_and(|e| e.contains("declares no tick \"nope\"")), "an unknown tick is refused");
    }

    #[test]
    fn a_refused_dispatch_is_that_steps_result_and_the_later_steps_still_run() {
        let schema: OrbitalSchema = from_json_str(MODES).unwrap();
        let clock = StepClock::new();
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig {
                clock: Some(clock.dispatch_clock()),
                ..crate::support::config()
            },
        );
        let defs = trait_definitions(&schema);
        kernel.register_schema(schema).unwrap();
        let (credentials, answers) = (StepCredentials::new(), StepAnswers::new());
        let steps = serde_json::json!([
            { "trait": "Modes", "from": "NORMAL", "event": "KEY", "payload": { "key": "i" } },
            { "trait": "Modes", "from": "NORMAL", "event": "KEY", "payload": { "key": "v" } }
        ]);
        let report = play_steps(&kernel, &StepSetup { clock: &clock, credentials: &credentials, answers: &answers, trait_defs: &defs, live: false, keep_states: true, record_entity_after: true }, steps.as_array().unwrap(),
            &mut |t, e, p, _, s| {
                if serde_json::to_value(&p).unwrap()["key"] == "i" {
                    Err("Payload validation failed for event 'KEY': key (wrong-type)".to_string())
                } else {
                    replay_dispatch(&ReplayParts { kernel: &kernel, credentials: &credentials, answers: &answers }, t, e, p, s, false)
                }
            },
        )
        .expect("a refused dispatch is a step result, not a refused replay");
        let refused = &report.steps[0].outcomes;
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].trait_name, "Modes");
        assert!(!refused[0].executed);
        assert_eq!(refused[0].failure.as_deref(), Some("Payload validation failed for event 'KEY': key (wrong-type)"));
        assert_eq!((refused[0].previous_state.as_str(), refused[0].new_state.as_str()), ("NORMAL", "NORMAL"));
        assert_eq!(report.steps[0].states["Modes"], "NORMAL", "nothing moved");
        assert_eq!(report.steps[1].outcomes[0].new_state, "VISUAL", "control: the next step ran");
        assert_eq!(report.steps[1].outcomes[0].failure, None);
    }

    #[test]
    fn a_replayed_cancel_call_withdraws_the_pending_call_and_succeeds() {
        const CANCELLING: &str = r#"{"name":"CancelApp","typeContractVersion":1,"orbitals":[{"name":"Timer","entity":{"name":"Clock","persistence":"runtime","fields":[{"name":"id","type":"string"},{"name":"key","type":"string","default":"k"}]},"pages":[],"traits":[{"name":"Timeout","linkedEntity":"Clock","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"running"}],"transitions":[
            {"from":"running","to":"idle","event":"CANCEL","effects":[["cancel-call","@entity.key"]]}
        ]}}]}]}"#;
        const CANCELLING_BAD: &str = r#"{"name":"CancelApp","typeContractVersion":1,"orbitals":[{"name":"Timer","entity":{"name":"Clock","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Timeout","linkedEntity":"Clock","stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"running"}],"transitions":[
            {"from":"running","to":"idle","event":"BAD","effects":[["cancel-call",1]]}
        ]}}]}]}"#;
        let report = play_on(CANCELLING, serde_json::json!([{ "trait": "Timeout", "from": "running", "event": "CANCEL" }])).unwrap();
        let outcome = &report["steps"][0]["outcomes"][0];
        assert_eq!(outcome["newState"], "idle");
        assert_eq!(outcome["effects"][0]["status"], "executed", "{outcome}");
        assert_eq!(outcome["failure"], serde_json::Value::Null);
        let codes: Vec<String> = crate::kernel::load_check::check(&from_json_str(CANCELLING_BAD).unwrap()).into_iter().map(|finding| finding.code).collect();
        assert_eq!(codes, [crate::kernel::load_check::EFFECT_UNPARSEABLE], "control: the default refuses a key that is not text at load");
        // Report: the control's subject is the step's handling of that key in a program that reached it unchecked.
        let control = play_checked(CANCELLING_BAD, serde_json::json!([{ "trait": "Timeout", "from": "running", "event": "BAD" }]), crate::config::LoadCheck::Report)
            .map_err(|refusal| refusal.error)
            .unwrap();
        assert_ne!(control["steps"][0]["outcomes"][0]["effects"][0]["status"], "executed", "control: a key that is not text is not cancelled");
    }

    #[test]
    fn a_pinned_now_is_what_the_clock_reads_only_while_the_step_runs() {
        let clock = StepClock::new();
        let read = clock.dispatch_clock();
        clock.pin(Some(7.0));
        assert_eq!(read(), 7.0);
        clock.pin(None);
        assert!(read() > 7.0);
    }

    #[test]
    fn step_config_overrides_a_declared_knob_default_and_refuses_conflicts_and_unknown_knobs() {
        let program = r#"{"orbitals":[{"traits":[{"name":"T","stateMachine":{},"config":{"limit":{"default":1}}}]}]}"#;
        let steps = |a: i64, b: i64| {
            vec![
                serde_json::json!({ "trait": "T", "config": { "limit": a } }),
                serde_json::json!({ "trait": "T", "config": { "limit": b } }),
            ]
        };
        let folded = with_step_config(program, &steps(5, 5)).unwrap().unwrap();
        assert_eq!(
            from_json_str::<serde_json::Value>(&folded).unwrap()["orbitals"][0]["traits"][0]
                ["config"]["limit"]["default"],
            5
        );
        assert!(with_step_config(program, &steps(5, 6))
            .unwrap_err()
            .contains("earlier step set it"));
        assert!(with_step_config(
            program,
            &[serde_json::json!({ "trait": "T", "config": { "nope": 1 } })]
        )
        .unwrap_err()
        .contains("declares no knob"));
        assert_eq!(
            with_step_config(program, &[serde_json::json!({ "trait": "T" })]).unwrap(),
            None
        );
    }

    const SHAPE_ONLY: &str = r#"{"name":"ShapeApp","typeContractVersion":1,"orbitals":[{"name":"Shell",
        "expects":[{"kind":"entity","name":"Person","shape":[{"name":"id","type":"string"},{"name":"nick","type":"string","default":"x"},
          {"name":"navCounts","type":"array","items":{"type":"number"},"intrinsic":true,"default":[]}]}],
        "entity":{"name":"Run","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],
        "traits":[{"name":"Layout","linkedEntity":"Person","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
          {"from":"idle","to":"idle","event":"COUNT","effects":[["set","@entity.navCounts",["array/concat","@entity.navCounts",[1]]]]}]}}]}]}"#;

    const SHAPE_PROVIDED: &str = r#"{"name":"ProvidedApp","typeContractVersion":1,"orbitals":[{"name":"Roster",
        "entity":{"name":"Person","persistence":"runtime","fields":[{"name":"id","type":"string"},
          {"name":"navCounts","type":"array","items":{"type":"number"},"intrinsic":true,"default":[5]}]},"pages":[],"traits":[]},{"name":"Shell",
        "expects":[{"kind":"entity","name":"Person","shape":[{"name":"id","type":"string"},
          {"name":"navCounts","type":"array","items":{"type":"number"},"intrinsic":true,"default":[]}]}],
        "entity":{"name":"Run","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],
        "traits":[{"name":"Layout","linkedEntity":"Person","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
          {"from":"idle","to":"idle","event":"COUNT","effects":[["set","@entity.navCounts",["array/concat","@entity.navCounts",[1]]]]}]}}]}]}"#;

    #[test]
    fn an_expected_entity_with_no_provider_holds_its_shapes_intrinsic_defaults() {
        let report = play_on(SHAPE_ONLY, serde_json::json!([{ "trait": "Layout", "event": "COUNT" }])).unwrap();
        let after = &report["steps"][0]["entityAfter"];
        assert_eq!(after["navCounts"], serde_json::json!([1]), "{report}");
        assert!(after.get("nick").is_none(), "a data field's default is the provider's: {report}");
    }

    #[test]
    fn control_a_providers_definition_wins_over_an_expected_shape() {
        let report = play_on(SHAPE_PROVIDED, serde_json::json!([{ "trait": "Layout", "event": "COUNT" }])).unwrap();
        assert_eq!(report["steps"][0]["entityAfter"]["navCounts"], serde_json::json!([5, 1]), "{report}");
    }

    /// G-STD-581: a step reports the entity `@entity` reads, so a field no transition wrote shows its declared default.
    #[test]
    fn a_step_that_writes_no_field_reports_the_declared_defaults() {
        use crate::program_machine::PlayRequest;
        let after = |key: &str| {
            let report: StepReport = from_json_value(&play(serde_json::json!([{ "trait": "Modes", "event": "KEY", "payload": { "key": key } }])).unwrap()).unwrap();
            let asked: Vec<PlayRequest> = from_json_value(&serde_json::json!([{ "orbital": "Editor", "trait": "Modes", "from": "NORMAL", "event": "KEY", "payload": { "key": key } }])).unwrap();
            played_steps(&asked, &report).unwrap()[0].result.entity_after["count"].clone()
        };
        assert_eq!(after("v"), serde_json::json!(0), "VISUAL writes nothing: count is its declared default");
        assert_eq!(after("i"), serde_json::json!(1), "control: INSERT's write is reported over the default");
    }

    #[test]
    fn played_steps_answers_each_request_with_the_circuit_it_ran() {
        use crate::program_machine::{GuardVerdict, PlayRequest};
        let report = play(serde_json::json!([
            { "trait": "Modes", "event": "KEY", "payload": { "key": "i" } },
            { "trait": "Modes", "event": "KEY", "from": "NORMAL", "payload": { "key": "z" } }
        ]))
        .unwrap();
        let report: StepReport = from_json_value(&report).unwrap();
        let asked = |trait_name: &str, key: &str| serde_json::json!({ "orbital": "Editor", "trait": trait_name, "from": "NORMAL", "event": "KEY", "payload": { "key": key }, "now": 5, "identity": { "id": "u1" } });
        let requests: Vec<PlayRequest> = from_json_value(&(serde_json::json!([
            asked("Modes", "i"),
            asked("Modes", "z")
        ])))
        .unwrap();
        let played = played_steps(&requests, &report).unwrap();
        assert_eq!(played.len(), 2);
        let fired = &played[0].result;
        assert_eq!(fired.guard, GuardVerdict::Pass);
        assert_eq!(fired.fired_arm, Some(0));
        assert!(fired.transition_fired);
        assert_eq!(fired.state.after.as_deref(), Some("INSERT"));
        assert_eq!(fired.outcomes.len(), 1);
        assert_eq!(fired.entity_after["count"], serde_json::json!(1));
        assert_eq!(played[0].orbital, "Editor");
        assert_eq!(played[0].seeds.now, Some(5.0));
        assert_eq!(played[0].seeds.identity.as_ref().and_then(Option::as_ref).and_then(|i| i.get("id")), Some(&serde_json::json!("u1")));
        let refused = &played[1].result;
        assert_eq!(
            refused.guard,
            GuardVerdict::Fail,
            "control: every guard failed"
        );
        assert_eq!(refused.fired_arm, None);
        assert!(!refused.transition_fired);
        assert_eq!(refused.guards.len(), 2);

        let missing: Vec<PlayRequest> =
            from_json_value(&(serde_json::json!([asked("Nope", "i")]))).unwrap();
        let refusal = played_steps(&missing, &report).unwrap_err();
        assert_eq!(refusal.error, "trait \"Nope\" did not run");
    }

    #[test]
    fn the_report_is_the_typed_step_report_and_a_refusal_is_the_other_shape() {
        let report = play(serde_json::json!([
            { "trait": "Modes", "event": "KEY", "payload": { "key": "i" } }
        ]))
        .unwrap();
        let typed: StepReport =
            from_json_value(&report).expect("the report is a StepReport");
        assert!(typed.success);
        let outcome = &typed.steps[0].outcomes[0];
        assert_eq!(
            (
                outcome.trait_name.as_str(),
                outcome.orbital.as_str(),
                outcome.event.as_str()
            ),
            ("Modes", "Editor", "KEY")
        );
        assert_eq!(
            (outcome.previous_state.as_str(), outcome.new_state.as_str()),
            ("NORMAL", "INSERT")
        );
        assert_eq!(outcome.fired_arm, Some(0));
        assert_eq!(
            serde_json::to_value(&typed).unwrap(),
            report,
            "the typed report prints what the replay printed"
        );
        let refusal = serde_json::json!({ "success": false, "error": "no", "trait": "Modes", "outcomes": [] });
        let parsed: StepRefusal = from_json_value(&refusal).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), refusal);
        assert!(
            from_json_value::<StepReport>(&refusal).is_err(),
            "control: a refusal carries no steps, so it is not a report"
        );
    }

    fn pending_of(
        report: &serde_json::Value,
        step: usize,
    ) -> Vec<(String, String, serde_json::Value, String)> {
        report["steps"][step]["pendingAsks"]
            .as_array()
            .unwrap_or_else(|| panic!("pendingAsks is a list: {report}"))
            .iter()
            .map(|a| {
                (
                    a["trait"].as_str().unwrap().to_string(),
                    a["operator"].as_str().unwrap().to_string(),
                    a["args"].clone(),
                    a["key"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn a_failed_keyed_ask_nested_in_a_do_is_marked_failed_and_routed_in_the_played_trace() {
        let ask = |key: &str| serde_json::from_value(serde_json::json!(["os/read-file", "/a", { "key": key }])).unwrap();
        let run = |effect, nested| EffectRun { effect, status: EffectRunStatus::Executed, error: None, code: None, routed: false, nested, cost: None };
        let mut compound = run(serde_json::from_value(serde_json::json!(["do"])).unwrap(), Some(vec![run(ask("first"), None), run(ask("second"), None)]));
        assert!(mark_failed_ask(&mut compound, Some(&serde_json::json!("first")), Some("denied")));
        let inner = compound.nested.as_ref().unwrap();
        assert_eq!(inner[0].status, EffectRunStatus::Failed, "the nested ask the key names");
        assert!(inner[0].routed && inner[0].error.as_deref() == Some("denied"));
        assert_eq!(inner[1].status, EffectRunStatus::Executed, "control: another key's ask is untouched");
        assert_eq!(compound.status, EffectRunStatus::Failed, "a compound holding the failed ask reads failed too");
    }

    #[test]
    fn a_keyed_ask_nested_in_let_and_if_is_listed_pending_with_its_evaluated_args_and_key() {
        let report = play_on(
            ASKING,
            serde_json::json!([{ "trait": "Caller", "event": "GO" }]),
        )
        .unwrap();
        let pending = pending_of(&report, 0);
        assert_eq!(pending.len(), 1, "{report}");
        assert_eq!(pending[0].0, "Caller");
        assert_eq!(pending[0].1, "os/read-file");
        assert_eq!(
            pending[0].2,
            serde_json::json!(["/data/items"]),
            "the path is evaluated, not authored: {report}"
        );
        assert_eq!(pending[0].3, "first");
    }

    #[test]
    fn an_answered_ask_is_not_listed_again_and_an_earlier_open_one_stays_with_its_step() {
        let report = play_on(
            ASKING,
            serde_json::json!([
                { "trait": "Caller", "event": "GO_TWO" },
                { "trait": "Caller", "event": "DONE", "payload": { "key": "a" } },
                { "trait": "Caller", "event": "DONE", "payload": { "key": "b" } }
            ]),
        )
        .unwrap();
        let keys = |step| {
            pending_of(&report, step)
                .into_iter()
                .map(|p| p.3)
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(0), ["a", "b"], "{report}");
        assert!(keys(1).is_empty(), "a step that only answers an earlier ask left none of its own open: {report}");
        assert!(keys(2).is_empty(), "{report}");
        let answered = play_on(ASKING, serde_json::json!([{ "trait": "Caller", "event": "GO_TWO" }, { "trait": "Caller", "event": "DONE", "payload": { "key": "a" } }, { "trait": "Caller", "event": "GO_TWO" }])).unwrap();
        assert_eq!(pending_of(&answered, 2).into_iter().map(|p| p.3).collect::<Vec<_>>(), ["a"], "an answered ask asked again is open again, and b, still open, was the first step's: {answered}");
    }

    #[test]
    fn control_a_step_with_no_ask_lists_none() {
        let report = play_on(
            ASKING,
            serde_json::json!([{ "trait": "Caller", "event": "PLAIN" }]),
        )
        .unwrap();
        assert_eq!(
            report["steps"][0]["pendingAsks"],
            serde_json::json!([]),
            "{report}"
        );
    }

    #[test]
    fn a_step_lists_only_the_asks_it_left_open_not_those_of_earlier_steps() {
        let report = play_on(
            ASKING,
            serde_json::json!([
                { "trait": "Caller", "event": "GO" },
                { "trait": "Caller", "event": "PLAIN" },
                { "trait": "Caller", "event": "GO_TWO" }
            ]),
        )
        .unwrap();
        let keys = |i: usize| pending_of(&report, i).into_iter().map(|p| p.3).collect::<Vec<_>>();
        assert_eq!(keys(0), ["first"], "{report}");
        assert!(keys(1).is_empty(), "an earlier step's open ask is not this step's: {report}");
        assert_eq!(keys(2), ["a", "b"], "{report}");
    }

    #[test]
    fn two_pending_asks_keep_the_order_the_kernel_recorded_them() {
        let report = play_on(
            ASKING,
            serde_json::json!([{ "trait": "Caller", "event": "GO_TWO" }]),
        )
        .unwrap();
        let pending = pending_of(&report, 0);
        assert_eq!(
            pending.iter().map(|p| p.3.as_str()).collect::<Vec<_>>(),
            ["a", "b"],
            "{report}"
        );
        assert_eq!(
            pending
                .iter()
                .map(|p| p.2[0].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["/a", "/b"]
        );
        let typed: StepReport = from_json_value(&report).unwrap();
        assert_eq!(serde_json::to_value(&typed).unwrap(), report);
    }

    fn batching(persistence: &str, ops: serde_json::Value) -> String {
        serde_json::json!({"name":"BatchApp","typeContractVersion":1,"orbitals":[{"name":"Batches","entity":{"name":"Row","persistence":persistence,"read_policy":true,"create_policy":true,"update_policy":true,"delete_policy":true,"fields":[{"name":"id","type":"string"}]},"pages":[],"traits":[{"name":"Stager","linkedEntity":"Row","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
            {"from":"idle","to":"idle","event":"GO","effects":[["persist","batch",ops,{"emit":{"success":"STAGED","failure":"STAGE_FAILED"}}]]},
            {"from":"idle","to":"idle","event":"STAGED","effects":[["set","@entity.id","ok"]]},
            {"from":"idle","to":"idle","event":"STAGE_FAILED","effects":[["set","@entity.id","failed"]]}
        ]}}]}]}).to_string()
    }

    fn staged(persistence: &str, ops: serde_json::Value) -> serde_json::Value {
        play_on(&batching(persistence, ops), serde_json::json!([{ "trait": "Stager", "event": "GO" }])).unwrap()
    }

    fn two_creates() -> serde_json::Value {
        serde_json::json!([["create", "Row", { "id": "a" }], ["create", "Row", { "id": "b" }]])
    }

    #[test]
    fn control_a_one_op_batch_replayed_answers_its_success_route() {
        let report = staged("persistent", serde_json::json!([["create", "Row", { "id": "a" }]]));
        assert_eq!(report["steps"][0]["entityAfter"]["id"], "ok", "{report}");
    }

    #[test]
    fn a_two_create_batch_replayed_answers_its_success_route_when_every_op_lands() {
        let report = staged("persistent", two_creates());
        assert_eq!(report["steps"][0]["entityAfter"]["id"], "ok", "{report}");
    }

    #[test]
    fn a_compensated_batch_replayed_answers_its_failure_route_never_its_success() {
        let ops = serde_json::json!([["create", "Row", { "id": "a" }], ["create", "Row", { "id": "a" }]]);
        let report = staged("persistent", ops);
        assert_eq!(report["steps"][0]["entityAfter"]["id"], "failed", "{report}");
    }

    /// One `proc/submit` drop, asked with `options`: a keyed one is later work posted to the asking process's own mailbox.
    fn dropping(options: &str) -> String {
        r#"{"name":"DropApp","typeContractVersion":1,"osGrants":{"proc":[{"target":"lifecycle","kinds":["drop"]}]},"orbitals":[{"name":"Shop",
            "entity":{"name":"Cart","persistence":"runtime","fields":[{"name":"id","type":"string"}]},"pages":[],
            "traits":[{"name":"Desk","linkedEntity":"Cart","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[
              {"from":"idle","to":"idle","event":"SUBMIT","effects":[["proc/submit",[{"drop":{"id":"Line#r9"}}],OPTIONS]]},
              {"from":"idle","to":"idle","event":"DONE"},
              {"from":"idle","to":"idle","event":"FAILED"}]}}]}]}"#
            .replace("OPTIONS", options)
    }

    fn submitted_within_the_bound(options: &str) -> serde_json::Value {
        let program = dropping(options);
        let (told, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || told.send(play_on(&program, serde_json::json!([{ "trait": "Desk", "event": "SUBMIT" }]))));
        heard.recv_timeout(std::time::Duration::from_secs(5)).expect("the replayed step did not end").expect("the step ran")
    }

    fn answered_done(report: &serde_json::Value) -> bool {
        report["steps"][0]["outcomes"].as_array().is_some_and(|outcomes| outcomes.iter().any(|outcome| outcome["event"] == "DONE"))
    }

    #[test]
    fn a_keyed_work_that_posts_to_the_asking_process_lands_after_the_asking_dispatch() {
        let report = submitted_within_the_bound(r#"{"key":"d","emit":{"success":"DONE","failure":"FAILED"}}"#);
        assert!(answered_done(&report), "{report}");
    }

    #[test]
    fn control_an_unkeyed_work_of_the_asking_process_answers_in_its_dispatch() {
        let report = submitted_within_the_bound(r#"{"emit":{"success":"DONE","failure":"FAILED"}}"#);
        assert!(answered_done(&report), "{report}");
    }
}
