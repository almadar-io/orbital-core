//! Effect Executor
//!
//! Environment-aware effect execution with routing logic.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::bus_event::ServerEffectCode;
use orbital_core_base::runs_on::RunsOn;
use orbital_core_base::effect_types::{call_key_text, Effect, EffectResult, FetchDeliver, LogLevel, PersistOperation, RuntimeEnvironment};
use orbital_core_base::value::ValueMap;
use orbital_core_eval::evaluator::context::{BindingContext, StepLedgerRef};
use orbital_core_eval::evaluator::Evaluator;
use orbital_core_base::value::Value;
use crate::entity_access::{scope_fetched_rows, EntityAccessTable};
use crate::row_query::{compare_rows, compile_predicate, default_row_order, lower_object_filter, PredicateRole, RowWriteBatch, RowWriteFailureMode, RowWriteOp, RowWriteOutcome};
use orbital_core_base::row_set::{nearest_rows, RowDirection, RowNearest, RowOrder, RowPredicate, RowSetRef, RowTotalMode};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::sync::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

/// A persist update/delete that resolved no row key.
const NO_ROW_KEY: &str = "persist update/delete resolved no row key — the id was neither \
     supplied as the operation's id argument nor present on the row \
     being written. Bind it before the write, e.g. \
     `(set @entity.id ?row.id)` on the transition that selects the row.";

/// Handler for persist operations
pub trait PersistenceHandler: Send + Sync {
    /// `data` in the form this store writes it.
    fn as_written<'d>(&self, _entity_type: &str, data: &'d Value) -> std::borrow::Cow<'d, Value> {
        std::borrow::Cow::Borrowed(data)
    }
    fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String>;
    fn read(&self, entity_type: &str, id: &str) -> Result<Value, String>;
    /// The row, or `None` when no such row exists; an `Err` is a failure, not a miss. The default
    /// reads the row and takes `Ok(Null)` as absent; a store that tracks absence overrides it.
    fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
        match self.read(entity_type, id)? {
            Value::Null => Ok(None),
            row => Ok(Some(row)),
        }
    }
    fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String>;
    fn delete(&self, entity_type: &str, id: &str) -> Result<(), String>;
    /// List all entities of a type (for fetch without ID)
    fn list(&self, entity_type: &str) -> Result<Vec<Value>, String>;
    /// At most `limit` rows of `entity_type` exactly as the store holds them: no policy, no row-shape check, no order. The
    /// default lists the table and keeps the first `limit`; a store that can read no more than `limit` rows overrides it.
    fn sample(&self, entity_type: &str, limit: usize) -> Result<Vec<Value>, String> {
        let mut rows = self.list(entity_type)?;
        rows.truncate(limit);
        Ok(rows)
    }
    /// One conditional write: the row is tested against the op's guard (on its pre-image) and written in one
    /// step. `None` = this store cannot, and nothing was written; the caller takes the read-then-write path.
    fn write_where(&self, _op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
        None
    }
    /// Several conditional writes at once, `atomic` or `stop` as the batch says. `None` = this store cannot, and
    /// nothing was written.
    fn write_batch(&self, _batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
        None
    }
    /// Whether the step in flight is awaiting host I/O (a replay divergence is not): an `Err` it just returned is "no answer yet", not a failure.
    fn suspended(&self) -> bool {
        false
    }
    /// This handler as the step `step` names it sees the host: the handler an effect of that step runs through. `None`
    /// when the handler asks the host for nothing.
    fn in_step(&self, _step: &dyn StepLedgerRef) -> Option<Arc<dyn PersistenceHandler>> {
        None
    }
    /// `ctx` with `@held` bound for the access `directives` of a persist. A failed membership read is carried in the
    /// context ([`crate::entity_access::bind_held_persist`]); `Err` is a read still awaited. A handler that holds no
    /// store of memberships answers [`crate::entity_access::without_memberships`].
    fn bind_held_read<'a>(&self, directives: &[&Value], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault>;
    /// [`Self::bind_held_read`] as the `planned` writes of an atomic batch leave the memberships. A handler that cannot
    /// read them so leaves a rule that reads `@held` unjudged.
    fn bind_held_over<'a>(&self, directives: &[&Value], _planned: &[&RowWriteOp], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
        Ok(crate::entity_access::without_memberships(directives, ctx))
    }
}

/// Why a fetch did not answer. `Denied` is a read the declared access refuses (EXEC-FETCH-3: the failure completion
/// carries `code`); `Unevaluated` is a filter that did not evaluate; `Failed` is any other failure and carries no code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    Denied(String),
    Unevaluated(String),
    Failed(String),
}

impl From<String> for FetchError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(message) | Self::Unevaluated(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

/// Why an effect's argument gave nothing to use: it did not evaluate, or the effect refuses the value it evaluated to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArgError {
    Unevaluated(String),
    Refused(String),
}

impl ArgError {
    pub(crate) fn into_result(self, effect: Effect) -> EffectResult {
        match self {
            Self::Unevaluated(m) | Self::Refused(m) => EffectResult::unevaluated(effect, &m),
        }
    }
}

impl std::fmt::Display for ArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unevaluated(message) | Self::Refused(message) => f.write_str(message),
        }
    }
}

/// The query of a plain `fetch`: an optional row id, the filter expression (S-expression format), the page
/// window and the relation fields to include.
#[derive(Debug, Clone, Copy)]
pub struct FetchQuery<'a> {
    pub id: Option<&'a str>,
    pub filter: Option<&'a Value>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub include: Option<&'a Vec<String>>,
}

/// A `fetch` with its ordering, count mode and nearest ranking.
#[derive(Debug, Clone, Copy)]
pub struct OrderedFetchQuery<'a> {
    pub id: Option<&'a str>,
    pub filter: Option<&'a Value>,
    pub order: Option<&'a RowOrder>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub include: Option<&'a Vec<String>>,
    pub total: RowTotalMode,
    pub nearest: Option<&'a RowNearest>,
}

/// A collection query delivered by reference: no `id` and no `include`.
#[derive(Debug, Clone, Copy)]
pub struct RowSetQuery<'a> {
    pub filter: Option<&'a Value>,
    pub order: Option<&'a RowOrder>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub total: RowTotalMode,
    pub nearest: Option<&'a RowNearest>,
}

/// Handler for fetch operations (server-only)
///
/// This trait handles the `fetch` effect which queries entities from persistence.
/// It supports fetching all entities, by ID, with filters, and with pagination.
///
/// Reference: Orbital_Pattern.orb uses fetch in INIT transitions like:
/// - `["fetch", "User"]` - fetch all users
/// - `["fetch", "User", {"id": "@payload.row.id"}]` - fetch by ID
pub trait FetchHandler: Send + Sync {
    /// Fetch entities from persistence
    ///
    /// # Arguments
    /// * `entity_type` - The entity type to fetch (e.g., "User", "Connection")
    /// * `query` - The id, filter, page window and includes
    /// * `ctx` - Binding context for resolving @-references in filter
    ///
    /// # Returns
    /// The page of rows plus the count before offset/limit, or error
    fn fetch(&self, entity_type: &str, query: FetchQuery<'_>, ctx: &BindingContext) -> Result<FetchPage, FetchError>;

    /// `fetch` with an `orderBy`: the page is the window of the matches ordered by `order` (ties by `id`
    /// ascending; with no `order`, by `createdAt` then `id`, EXEC-FETCH-1). The default fetches every match and orders them here; a handler that can order where the
    /// data lives overrides it.
    fn fetch_ordered(&self, entity_type: &str, query: OrderedFetchQuery<'_>, ctx: &BindingContext) -> Result<FetchPage, FetchError> {
        let OrderedFetchQuery { id, filter, order, limit, offset, include, total: _, nearest } = query;
        let unwindowed = FetchQuery { id, filter, limit: None, offset: None, include };
        if let Some(nearest) = nearest {
            let page = self.fetch(entity_type, unwindowed, ctx)?;
            let rows = nearest_rows(page.rows.into_iter().map(Arc::new).collect(), nearest).map_err(FetchError::Failed)?;
            let rows: Vec<Value> = rows.iter().map(|row| (**row).clone()).collect();
            return Ok(FetchPage { total: rows.len(), rows });
        }
        let default_order = default_row_order();
        match (order, id) {
            (None, Some(_)) => self.fetch(entity_type, FetchQuery { id, filter, limit, offset, include }, ctx),
            (order, _) => self
                .fetch(entity_type, unwindowed, ctx)
                .map(|page| FetchPage {
                    total: page.total,
                    rows: page_ordered_rows(
                        page.rows,
                        order.unwrap_or(&default_order),
                        offset,
                        limit,
                    ),
                }),
        }
    }

    /// A collection fetch delivered by reference (`deliver: ids`): the window's ids, the count of every match,
    /// and the query that re-counts it at resolve time. A handler that cannot express the fetch as a row query
    /// refuses, since a reference without its query could not re-count `total` (Q6).
    fn fetch_row_set(&self, entity_type: &str, _query: RowSetQuery<'_>, _ctx: &BindingContext) -> Result<RowSetRef, FetchError> {
        Err(FetchError::Failed(format!(
            "{entity_type}: this fetch handler cannot deliver rows by reference"
        )))
    }
    /// Whether the step in flight is awaiting host I/O (a replay divergence is not): an `Err` it just returned is "no answer yet", not a failure.
    fn suspended(&self) -> bool {
        false
    }
    /// This handler as the step `step` names it sees the host ([`PersistenceHandler::in_step`]).
    fn in_step(&self, _step: &dyn StepLedgerRef) -> Option<Arc<dyn FetchHandler>> {
        None
    }
}

/// A fetch's rows after `@read`, `filter:`, offset and limit, with `total` counted
/// before offset/limit — the success payload's `totalCount`.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchPage {
    pub rows: Vec<Value>,
    pub total: usize,
}

/// Who a `call-service` runs for: the dispatch's `@user` (`{ principal: id, role }`, as the JS runtime
/// passes it). `None` when nobody is signed in (the anonymous viewer) or the viewer has no id.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServiceCaller {
    pub principal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

impl ServiceCaller {
    pub fn of_user(user: &Value) -> Option<Self> {
        let Value::Object(fields) = user else {
            return None;
        };
        let Some(Value::String(principal)) = fields.get("id") else {
            return None;
        };
        if principal.as_str() == orbital_core_base::viewer::ANONYMOUS {
            return None;
        }
        let role = match fields.get("role") {
            Some(Value::String(role)) => Some(role.clone()),
            _ => None,
        };
        Some(Self {
            principal: principal.clone().into_inner(),
            role: role.map(|v| v.into_inner()),
        })
    }
}

/// Handler for service calls
pub trait ServiceHandler: Send + Sync {
    /// Run one call. `key` is the call's declared `key:` — the name `cancel`
    /// aborts it by; `None` for an unkeyed call.
    fn call(
        &self,
        service: &str,
        method: &str,
        args: &Value,
        key: Option<&str>,
        caller: Option<&ServiceCaller>,
    ) -> Result<Value, String>;

    /// Abort the in-flight call started with `key`. A call that already
    /// finished (or never started) is not an error.
    fn cancel(&self, key: &str) -> Result<(), String>;

    /// Whether this handler only marks that the host answers calls itself (through `Progress::Await`): the kernel never
    /// answers a call with it.
    fn answered_by_host(&self) -> bool {
        false
    }

    /// This handler as the step `step` names it sees the host ([`PersistenceHandler::in_step`]).
    fn in_step(&self, _step: &dyn StepLedgerRef) -> Option<Arc<dyn ServiceHandler>> {
        None
    }
}

/// A substrate operator's failure: the message, plus any structured issues (a program's
/// validator issues for `program/eval`) carried on the failure event as `errors`.
#[derive(Debug, Clone, PartialEq)]
pub struct SubstrateFailure {
    pub message: String,
    pub errors: Vec<Value>,
}

/// Host for substrate operators (`program/*`, `behavior/*`, `llm/*`, …): the effects the
/// installed operator table routes to a host (`ir::is_substrate_operator`). The JS twin is
/// `runProgramEffect` in `@almadar/runtime`'s program host (`host/program`).
pub trait SubstrateHandler: Send + Sync {
    /// Run one op with its positional arguments (the trailing `{ emit }` already split off).
    fn run(&self, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure>;

    /// [`Self::run`] for the step `asker` names: a host that answers by stepping the kernel again steps as it.
    fn run_as(&self, _asker: &crate::resumable::Asker, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
        self.run(op, args)
    }

    /// The resolved program at the absolute `path`, and each lazy program it resolved under the file (`orbRef`) its
    /// lazy page names: what `program/open { path }` opens, typed, so a host builds no value of the program between
    /// the file and the kernel. A handler that reads no programs refuses.
    fn resolved_program(&self, path: &str) -> Result<(orbital_core_base::schema::OrbitalSchema, HashMap<String, orbital_core_base::schema::OrbitalSchema>), SubstrateFailure> {
        Err(SubstrateFailure { message: format!("program/open: this host's program port reads no program, so not {path}"), errors: Vec::new() })
    }

    /// Whether this handler itself records what answering `op` reads; an op no handler follows makes what rests on it
    /// unrepeatable.
    fn follows_reads(&self, _op: &str) -> bool {
        false
    }

    /// This handler as the step `step` names it sees the host ([`PersistenceHandler::in_step`]).
    fn in_step(&self, _step: &dyn StepLedgerRef) -> Option<Arc<dyn SubstrateHandler>> {
        None
    }

    /// The bytes this host keeps for the programs it serves outside any kernel (its reopen cache), reported with the
    /// kernel's held bytes (EXEC-COST-2).
    fn held_bytes(&self) -> u64 {
        0
    }
}

/// Delegate for effects that need to be sent to another environment
pub trait EffectDelegate: Send + Sync {
    fn delegate(&self, effect: &Effect, target: RuntimeEnvironment) -> Result<(), String>;

    /// Escape hatch for recovering a concrete delegate type after
    /// `KernelConfig`/`EffectExecutor` erase it to `Arc<dyn EffectDelegate>` —
    /// e.g. `RuntimeKernel::dispatch_with_server_leg` downcasting to
    /// `runtime::server_leg::ServerLegCollector` to drain what it collected
    /// during one dispatch. `None` by default; a delegate opts in by
    /// overriding it with `Some(self)`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}


/// Effect executor with environment-aware routing
#[derive(Clone)]
pub struct EffectExecutor {
    /// Current runtime environment
    environment: RuntimeEnvironment,

    /// Persistence handler
    persistence: Option<Arc<dyn PersistenceHandler>>,

    /// Fetch handler (server-only)
    fetch_handler: Option<Arc<dyn FetchHandler>>,

    /// Service handler
    service_handler: Option<Arc<dyn ServiceHandler>>,
    /// Where `cancel-call` goes when no service handler is set: the host, which may hold a keyed substrate or `os/`
    /// call under the key (EXEC-QUEUE-10/13).
    call_canceller: Option<Arc<dyn ServiceHandler>>,
    substrate_handler: Option<Arc<dyn SubstrateHandler>>,

    /// Delegate for cross-environment effects
    delegate: Option<Arc<dyn EffectDelegate>>,

    /// Schema-derived `@create`/`@update`/`@delete` directives, keyed by
    /// entity name. Checked in `do_persist` before every mutation — the
    /// un-bypassable twin of the read-side policy `FetchHandler`s apply via
    /// `apply_read_access`. `None` when no kernel has wired a schema yet.
    entity_policies: Option<crate::kernel::program_snapshot::TableView<EntityAccessTable>>,

    /// The operator sites the registered program carries; none for an executor no kernel wired.
    operator_sites: Option<crate::kernel::program_snapshot::TableView<std::collections::BTreeMap<String, orbital_core_base::runs_on::RunsOn>>>,

    /// The dispatch mode of a registered trait by name: what places a trace subscription (EXEC-DIST-14).
    trait_modes: Option<Arc<TraitModes>>,
    /// The keys of the trace streams this client kernel handed its host, which a `cancel-call` of them reaches.
    host_streams: Arc<orbital_core_base::sync::Mutex<std::collections::HashSet<String>>>,
    /// This kernel stands in for a browser that is not there (a guest session): its client host asks are listed for
    /// the opener's viewer to answer, as a browser kernel lists them for its host (EXEC-ENDPOINT-3a).
    asks_viewer: Arc<std::sync::atomic::AtomicBool>,
    /// Checks a `host/ask` call's resolved arguments against the host contracts the program's std declares.
    host_contracts: Option<Arc<HostContractCheck>>,
    /// The kernel's table of deleted rows; an executor no kernel wired keeps its own.
    deleted_rows: Arc<crate::kernel::deleted_rows::DeletedRows>,
}

/// The kernel's check of one generic host ask: the contract's declared reply (JSON text), or the refusal's wording.
pub type HostContractCheck = dyn Fn(&[orbital_core_base::value::Value]) -> Result<String, String> + Send + Sync;

/// The dispatch mode of the registered trait a name names; `None` when no such trait is registered.
pub type TraitModes = dyn Fn(&str) -> Option<orbital_core_base::dispatch_mode::DispatchMode> + Send + Sync;

impl Default for EffectExecutor {
    fn default() -> Self {
        Self::new(RuntimeEnvironment::Server)
    }
}


impl std::fmt::Debug for EffectExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectExecutor")
            .field("environment", &self.environment)
            .field("has_persistence", &self.persistence.is_some())
            .field("has_fetch_handler", &self.fetch_handler.is_some())
            .finish()
    }
}

mod in_memory;
mod builder;
mod run;
mod bindings;
mod persist;
mod persist_batch;
mod fetch;
mod persist_types;
use in_memory::*;
use persist_types::*;
pub use in_memory::InMemoryPersistence;
pub(crate) use in_memory::filter_fault;
pub(crate) use persist_types::page_ordered_rows;

#[cfg(test)]
mod tests;
