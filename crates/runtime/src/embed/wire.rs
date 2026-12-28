//! The embedded kernel's wire: what every host (C ABI, JNI, WASM) hands across its boundary as
//! JSON. Field names are the hosts' contract; `tests/fixtures/embed/golden` pins them.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::collections::BTreeMap;
use crate::credential_admin::{AssertionSpec, ClientAuth, ClientCredentialsSpec, JsonTokenSpec, ConnectFailure, CredentialGrant, CredentialStanding, EnvTails, RotateCounts, StoreListing};
use crate::effects::executor::{ServiceCaller, SubstrateFailure};
use crate::resumable::{CallRoutes, CallSite, IoAnswer, IoReply, IoRequest, ModelFailure, ModelFailureKind, PageFacts, PendingRequest, RequestId};
use orbital_core_base::ir::effects::PageFactField;
use orbital_core_base::envelope::{Accepted, DeliverRefusal, Envelope};
use orbital_core_base::os::{OsError, OsOp};
use orbital_core_base::tab::{TabAsk, TabFailure};
use crate::row_query::{RowCommit, RowIdPage, RowPage, RowProjection, RowWriteBatch, RowWriteOutcome};
use orbital_core_base::row_set::RowQuery;
use crate::kernel::AwaitingTrait;
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::theme::ResolvedTheme;
use crate::effects::response::{EventRequest, EventResponse};
use orbital_core_base::secret::Secret;
use orbital_core_base::value::Value;
use std::sync::Arc;
use serde::{Deserialize, Serialize};

/// A server leg and the orbital that owns the trait it is addressed to (the route it posts to).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutedLeg {
    pub orbital: String,
    pub leg: EventRequest,
}

/// The `(trait, event)` that began a dispatch; a leg failure is reported against its event.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
pub struct SeedWire {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub event: String,
}

/// One dispatch: the local response, the legs to post, the mode, the `(trait, event)` pairs already realized
/// locally and the traits awaiting the legs.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchWire {
    pub orbital: String,
    /// The flight this dispatch holds while it owes the host a leg: its answers fold in flight order
    /// (the client port orders them) and the host ends it when the last is folded (`endFlight`). Absent when nothing is owed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flight: Option<u64>,
    pub seed: SeedWire,
    pub response: EventResponse,
    pub server_legs: Vec<RoutedLeg>,
    pub mode: DispatchMode,
    pub already_delivered: Vec<(String, String)>,
    pub awaiting: Vec<AwaitingTrait>,
    /// The plain leg a stateful host is posted when the dispatch delegated no effect.
    pub stateful_leg: Option<StatefulLegWire>,
    /// The steps the dispatch ran, in order, for a mount batch to read as one cascade (EXEC-DIST-10).
    #[serde(skip)]
    #[cfg_attr(all(test, feature = "ts-export"), ts(skip))]
    pub steps: Vec<BatchStep>,
}

/// One step a dispatch ran: the trait, the trait whose emit delivered it, and whether it delegated an effect.
#[derive(Debug, Clone)]
pub struct BatchStep {
    pub trait_name: String,
    /// The event the step ran (`None` for a tick).
    pub event: Option<String>,
    pub emitter: Option<String>,
    /// The event as its emitter emitted it (before a listen's mapping), when a delivery ran the step.
    pub delivered: Option<String>,
    /// The events the step's effects emitted, in order.
    pub emitted: Vec<String>,
    pub delegated: bool,
}

/// The leg of a server-backed dispatch that delegated nothing, and the traits awaiting its answer.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatefulLegWire {
    pub orbital: String,
    pub leg: EventRequest,
    pub awaiting: Vec<AwaitingTrait>,
}

/// One `mount` leg: the seeds of one owning orbital that need the host, posted together.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MountLegWire {
    pub orbital: String,
    pub seeds: Vec<SeedWire>,
    pub leg: EventRequest,
    /// The union of the seeds' already-realized `(trait, event)` pairs.
    pub already_delivered: Vec<(String, String)>,
    pub awaiting: Vec<AwaitingTrait>,
}

/// A mount batch: each seed's local dispatch and the legs to post, per host topology.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MountWire {
    /// The browser's own `$MOUNT` for the route it opens, to the `[client]` route traits that listen (EXEC-SEED-7): it ran
    /// before the seeds, and its legs are posted before the mount legs, on every topology. Absent when none listens.
    pub announced: Option<DispatchWire>,
    pub seeds: Vec<DispatchWire>,
    /// For a host that carries the circuit state (stateless): a leg per orbital whose seeds delegated effects.
    pub legs: Vec<MountLegWire>,
    /// For a host that holds it (stateful): the legs of every server-backed seed, delegated effect or not.
    pub stateful_legs: Vec<MountLegWire>,
    /// The server hops the seeds' cascades owe that the host's replay of the mount cannot reach (a step on the way ran as
    /// a delivery to a `[client]` trait a browser runs, EXEC-ENDPOINT-3a), in seed order: each is posted after the mount
    /// legs, on every topology, and folded as a dispatch's leg is (EXEC-DIST-10).
    pub hops: Vec<RoutedLeg>,
    /// The seed that failed to dispatch; the batch stopped there and carries no legs.
    pub failed: Option<MountFailure>,
}

/// The seed a mount batch stopped at, and why.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
pub struct MountFailure {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub event: String,
    pub message: String,
}

/// The traits of one orbital the page entered that have left, and the one leg that releases them on its host.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Left {
    pub orbital: String,
    pub traits: Vec<String>,
    pub leg: EventRequest,
}

/// What entering a page's traits answers: the seeds to mount, and the traits that left.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entered {
    pub seeds: Vec<crate::effects::response::MountSeed>,
    pub left: Vec<Left>,
}

/// A folded server response: each applied `(trait, newState)` and the merged response.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedWire {
    pub applied: Vec<(String, String)>,
    pub response: EventResponse,
    /// The host's own renders in the folded answer that still apply: none of a trait this client stepped past the
    /// host's report of (EXEC-DIST-4). The host paints them, never the answer's raw `clientEffectsByTrait`.
    pub host_paints: Vec<crate::effects::response::ClientEffectByTrait>,
    /// The legs the fold's own arms owe the host (a refetch after a browser-stored write), to post and fold in turn.
    pub server_legs: Vec<RoutedLeg>,
    /// Set when the response's frame delta started past the version this client holds: ask the host for
    /// `frames_since(since)` and fold the snapshot (EXEC-DIST-7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resync: Option<crate::kernel::FramesResync>,
    /// The fold's rejections the dispatch's caller hears ([`TransitionRejectionCode::is_failure`]).
    ///
    /// [`TransitionRejectionCode::is_failure`]: crate::effects::response::TransitionRejectionCode::is_failure
    pub surfaced: Vec<crate::effects::response::TransitionRejection>,
}

/// One lazy file a server did not take, and why (EXEC-LOAD-2).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefusedLazyFile {
    pub file: String,
    pub reason: String,
}

#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
pub struct FiredTick {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub tick: String,
}

/// What one wake of the program's clock hands its host (P-058 step 11 W10): the ticks due, each started as a `runTick`
/// request to the orbital that keys it, the relayed items whose window closed, and when to wake next.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Wake {
    pub ticks: BTreeMap<String, Vec<FiredTick>>,
    pub relayed: Vec<crate::effects::LiveBroadcastItem>,
    /// The deferred calls a reply or a timeout released, each the request the host starts.
    pub completions: Vec<super::server::CompletionRequestWire>,
    pub next_wake_in_ms: Option<u64>,
}

/// The listener cascade of one tick `emit`.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
pub struct FrameDispatch {
    #[serde(rename = "trait")]
    pub trait_name: String,
    #[serde(flatten)]
    pub dispatch: DispatchWire,
}

/// One host frame of the tick clock.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameWire {
    /// The fired ticks under the orbital that declares them: the one a `runTick` request is addressed to.
    pub fired: BTreeMap<String, Vec<FiredTick>>,
    pub response: EventResponse,
    pub dispatches: Vec<FrameDispatch>,
    /// The `runTick` legs of fired ticks that write browser-stored data, for the host that owns the store.
    pub browser_legs: Vec<RoutedLeg>,
    pub dropped_server_effects: usize,
    pub errors: Vec<String>,
}

/// A trait name more than one orbital declares; never listed under `states`.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
pub struct AmbiguousTrait {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub orbitals: Vec<String>,
}

/// The knobs the kernel binds as `@config` for one trait: knob name to knob value.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
pub struct TraitConfigWire(#[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonObject"))] pub Value);

/// Every trait state plus the resolved theme and what it derives.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotWire {
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonObject"))]
    pub states: serde_json::Map<String, serde_json::Value>,
    pub ambiguous_traits: Vec<AmbiguousTrait>,
    pub theme: ResolvedTheme,
    pub canvas_theme: crate::canvas_theme::CanvasTheme,
    pub motion: crate::motion::ResolvedMotion,
}

/// Who a `call-service` runs for.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallerWire {
    pub principal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// The events a `call-service` call site routes its outcome and live messages to.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRoutesWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_message: Option<String>,
}

/// Where a `call-service` is made from: the trait (and orbital) whose transition runs it, its routes,
/// and whether the step is a follow-on of the dispatch.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallSiteWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orbital: Option<String>,
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub follow_on: bool,
    /// The frame the call was made on; absent for the singleton (an id-less dispatch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    pub emit: CallRoutesWire,
    /// Who the asking dispatch served, stamped by the kernel on the ask: a deferred outcome's request is theirs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asker: Option<AskerWire>,
    /// Names the run that made a streaming call; the host echoes it with each of the call's live messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_as_ref: Option<String>,
    /// The kernel's reference to its own record of a keyless call; the host echoes the site back as it got it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_ref: Option<u64>,
}

/// The tab and locale a deferred ask's outcome returns to (EXEC-QUEUE-10).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskerWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

/// A substrate operator's failure.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubstrateFailureWire {
    pub message: String,
    pub errors: Vec<Value>,
}

/// A host's result for one request: the value, or the message it failed with.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Settled<T, E> {
    Ok(T),
    Error(E),
}

impl<T, E> From<Result<T, E>> for Settled<T, E> {
    fn from(result: Result<T, E>) -> Self {
        match result {
            Ok(value) => Settled::Ok(value),
            Err(error) => Settled::Error(error),
        }
    }
}

impl<T, E> From<Settled<T, E>> for Result<T, E> {
    fn from(settled: Settled<T, E>) -> Self {
        match settled {
            Settled::Ok(value) => Ok(value),
            Settled::Error(error) => Err(error),
        }
    }
}

pub use orbital_core_base::secret::SecretText;

#[cfg(all(test, feature = "ts-export"))]
pub mod ts_export;
#[cfg(all(test, feature = "ts-export"))]
mod serde_index;

mod io_wire;
mod io_convert;
pub use io_wire::{
    CredentialGrantWire, IoAnswerWire, IoReplyWire, IoRequestWire, ModelFailureKindWire,
    ModelFailureWire, PageFactFieldWire, PageFactsWire, PendingRequestWire, ResolveProgressWire,
    NextWire, ServerProgressWire,
};

#[cfg(test)]
mod call_site_tests;

#[cfg(test)]
mod tab_wire_tests;
