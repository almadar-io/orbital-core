//! Shared result and info types produced by the runtime kernel.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::dispatch_memory::DispatchView;
use super::shared_entity::SharedEntity;
use orbital_core_base::effect_types::{Effect, EffectResult};
use orbital_core_base::value::{Shared, Value};
use orbital_core_base::schema::types::{FieldDefinition, PageRef};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_eval::state_machine::types::ArmGuard;

/// The entity key of a trait instance bound to no row: the `[runtime]` singleton. No row id can produce it, so a row whose
/// id is literally `singleton` keeps its own frame and state (EXEC-DATA-2). Frames, states and held states all key by it.
pub const RUNTIME_SINGLETON: &str = "\u{0}singleton";

/// The one shared `Null` payload a step without a payload carries, so a tick or a repaint allocates none.
pub(crate) fn null_payload() -> std::sync::Arc<Value> {
    Value::shared_null()
}

/// The id a wire names the runtime singleton by: `singleton`.
pub fn public_entity_id(entity_id: &str) -> &str {
    if entity_id == RUNTIME_SINGLETON {
        "singleton"
    } else {
        entity_id
    }
}

/// The row a frame key names, or `None` for the runtime singleton: a return address names a frame only when it is a row.
pub fn frame_row(entity_id: &str) -> Option<&str> {
    (entity_id != RUNTIME_SINGLETON).then_some(entity_id)
}

/// The store row a frame key reads: the runtime singleton's row is `singleton`.
pub(crate) fn store_row_id(entity_id: &str) -> &str {
    public_entity_id(entity_id)
}

/// Result of processing an event through the runtime kernel.
#[derive(Debug, Clone)]
pub struct ProcessEventResult {
    /// Who the step ran as, for the answer's doors (EXEC-FIELD-3).
    pub ran_as: crate::kernel::RunViewer,

    /// Its place in the order its process ran its steps, taken as it committed; 0 for a step that is not numbered.
    pub step: u64,

    /// Whether the transition was executed.
    pub executed: bool,

    /// Previous state name.
    pub previous_state: String,

    /// New state name after the transition (or current state if blocked).
    pub new_state: String,

    /// Number of effects executed.
    pub effects_executed: u32,

    /// Individual effect results.
    pub effect_results: Vec<EffectResult>,

    /// Entity data after effect execution (captures Set effects).
    pub entity_data: SharedEntity,

    /// Linked entity type name (for data keying in responses).
    pub linked_entity: String,

    /// Event key of the transition that fired; `None` when none did (a blocked event, a tick).
    pub event: Option<String>,

    /// The payload this event was delivered to the trait with, after any listen mapping; `Null` when none (a tick, an empty delivery).
    /// Shared with the delivery, so a long cascade keeps one payload, not a copy per step.
    pub payload: std::sync::Arc<Value>,

    /// What the delivery looked like going in; `None` for a delivery that did not execute and for a tick.
    pub entry: Option<DeliveryEntry>,

    /// Position of the arm that fired among the state's `from --event-->` arms.
    pub fired_arm: Option<usize>,
    pub transition_index: Option<usize>,
    pub entity_id: String,
    pub state_entity_id: String,

    /// Every guarded arm evaluated while choosing the arm, in order.
    pub guards: Vec<ArmGuard>,

    /// One run per authored effect of the fired arm, in order.
    pub effect_runs: Vec<EffectRun>,

    /// Traits the dispatch's cross-trait worklist dropped when it hit `CROSS_TRAIT_CASCADE_CAP`,
    /// in first-dropped order; carried on the last outcome processed before the cap. Empty when the
    /// whole worklist ran.
    pub cascade_dropped: Vec<String>,

    /// Where `CROSS_TRAIT_CASCADE_CAP` cut the dispatch, carried on the same outcome as `cascade_dropped`; `None` when the whole
    /// worklist ran.
    pub cascade_cut: Option<CascadeCut>,

    /// Positions in `effect_results` of the `emit`s this dispatch consumed itself: the emitter's own
    /// arm for the event, or a listener target. The response marks them `source.dispatched`.
    pub consumed_emits: Vec<usize>,

    /// The `{ orbital, trait }` envelope (plus ids, and `tick` for a tick) every `emit` this step ran leaves under.
    pub emit_source: orbital_core_base::bus_event::BusEventSource,

    /// The message of the first effect that failed the way the JS executor throws (an unevaluable `set`,
    /// a `call-service` or substrate operator with no `emit.failure` route). The new state stands.
    pub failure: Option<String>,

    /// The payload this trait's `@callsitePayload` read during the step (its composer's), when it has one.
    pub callsite_payload: Option<Box<Value>>,

    /// Each `render-ui` the step ran: what a watching session draws again for its own viewer. Kept only for a shown row.
    /// Boxed, as `callsite_payload` is: a step with neither pays one pointer for each.
    pub(crate) drew: Option<Box<Vec<crate::kernel::drawing::Redraw>>>,

    /// The fields this step's `set` effects wrote, as the step captured them: the same `Arc`s `entity_data` holds, so a
    /// step that writes a large field keeps one copy of it. Null for a step that did not run or wrote nothing. A
    /// dispatch response row is these plus the `id` (EXEC-DIST-7).
    pub written: SharedEntity,

    /// What the step cost, when it ran inside a cost scope with a meter (EXEC-COST-1).
    pub cost: Option<orbital_core_base::cost::StepCost>,

    /// The planner notices (`kernel.fetch.pushdown-fallback`, `kernel.write.pushdown-fallback`) this step hit, in order, when it ran in a cost scope (EXEC-COST-1).
    pub notices: Vec<String>,
}

impl ProcessEventResult {
    /// EXEC-STEP-5: an arm declares the event and its guard refused it, as against no arm declaring it.
    pub(crate) fn guard_rejected(&self) -> bool {
        !self.executed && self.fired_arm.is_none() && self.failure.is_none() && !self.guards.is_empty()
    }

    /// The fields this step wrote, in write order, last write winning.
    pub fn written_values(&self) -> impl Iterator<Item = (&Shared<String>, &Value)> {
        self.written
            .fields()
            .into_iter()
            .flat_map(|fields| fields.iter().map(|(name, value)| (name, &**value)))
    }

    /// The result as a dispatch keeps it among its outcomes: each `set` names its path, and the value it wrote is the one
    /// in `entity_data`, and a persist or batch the host did not take over keeps its operation but not its rows, so a long cascade does not hold a second copy of either.
    pub fn released(mut self) -> Self {
        for result in &mut self.effect_results {
            let delegated = result.is_delegated();
            match &mut result.effect {
                Effect::Set { value, .. } => *value = Value::Null,
                Effect::Persist { data, .. } if !delegated => *data = Value::Null,
                Effect::PersistBatch { ops, .. } if !delegated => *ops = Value::Null,
                _ => {}
            }
        }
        self
    }
}

/// How one authored effect ran: failed when any effect it expanded to failed, executed when
/// any ran (here or delegated), skipped when none did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectRunStatus {
    Executed,
    Failed,
    Skipped,
}

/// One authored effect of a fired arm and how it ran.
#[derive(Debug, Clone)]
pub struct EffectRun {
    pub effect: SExpression,
    pub status: EffectRunStatus,
    pub error: Option<String>,
    /// The typed reason a failed effect carries (a persist refused by its policy answers `Denied`); never read from `error`.
    pub code: Option<orbital_core_base::bus_event::ServerEffectCode>,
    /// The failure was delivered to the declared `emit.failure` route of the op that failed, which may sit inside a compound effect.
    pub routed: bool,
    /// The body effects a compound (`let` / `do` / `if` / `when`) ran, in order, each traced the same way; `None` for a leaf effect.
    pub nested: Option<Vec<EffectRun>>,
    /// What the authored effect cost, when its step was measured (EXEC-COST-1).
    pub cost: Option<orbital_core_base::cost::StepCost>,
}

/// The state a transition ran against: the trait's `@entity` frame before its effects, and the dispatch's `@event` / `@prevEvents` / `@prevStates` view.
#[derive(Debug, Clone)]
pub struct DeliveryEntry {
    pub entity_before: SharedEntity,
    /// The same layered read after the effects (the row after its persists, the frame with its sets), recorded only
    /// when the kernel is asked to ([`RuntimeKernel::set_record_entity_after`](crate::kernel::RuntimeKernel)): what a
    /// transition's `@ensures` is judged on, with `entity_before` as its `@fromEntity`.
    pub entity_after: Option<SharedEntity>,
    pub view: DispatchView,
}

/// Summary info about an orbital.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OrbitalInfo {
    /// Orbital name.
    pub name: String,

    /// Primary entity name.
    pub entity_name: String,

    /// Number of traits.
    pub trait_count: usize,

    /// Number of pages.
    pub page_count: usize,
}

/// What a route needs to know of an orbital's entity: its name (the reference text for an imported one) and, for an inline
/// entity, its fields. An imported entity has no fields here.
#[derive(Debug, Clone)]
pub struct EntitySummary {
    pub name: String,
    pub fields: orbital_core_base::value::Shared<Vec<FieldDefinition>>,
}

/// Detailed orbital information.
#[derive(Debug, Clone)]
pub struct OrbitalDetail {
    /// Orbital name.
    pub name: String,

    /// The primary entity's name and declared fields. Never its authored `instances`: a detail is read on every
    /// dispatch's route, and cloning a 100 000-row table to read a name cost 30 ms.
    pub entity: EntitySummary,

    /// Trait names.
    pub traits: Vec<String>,

    /// Page references.
    pub pages: Vec<PageRef>,
}

/// Runtime statistics.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RuntimeStats {
    /// Number of registered schemas.
    pub registered_schemas: usize,

    /// Number of registered traits.
    pub registered_traits: usize,

    /// Number of active trait instances.
    pub active_instances: usize,

    /// Number of cached/stored entities, or why the store could not count them.
    pub cached_entities: Result<usize, String>,
}

/// The delivery a dispatch did not run because it reached its step cap: the cap and the trait and event it stopped at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CascadeCut {
    pub cap: usize,
    pub trait_name: String,
    pub event: String,
}

impl CascadeCut {
    pub fn message(&self) -> String {
        format!("cascade-cap: the dispatch reached its {}-step cap before {} handled {}, so the work behind it never ran", self.cap, self.trait_name, self.event)
    }
}
