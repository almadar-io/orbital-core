//! Binding Context for S-expression evaluation
//!
//! The BindingContext provides variable resolution for S-expressions.
//! It supports bindings like:
//! - `@entity` - current entity data
//! - `@payload` - event payload
//! - `@state` - current state machine state
//! - `@config` - configuration values
//! - `@user` - the authenticated viewer
//! - `@now` - current timestamp
//! - `@currentTheme` - render-resolved `data-theme` key (kernel-populated)
//! - `@pages` - render-resolved app nav entries (kernel-populated)
//!
//! Nested paths are supported: `@entity.address.city`
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::error::{EvalError, OrbitalError};
use orbital_core_base::shared_entity::SharedEntity;
use orbital_core_base::value::{Shared, Value};
use orbital_core_base::value::ValueMap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

/// The key `@user` carries when the viewer's row could not be read: why. No field name can spell it. While it is
/// held, only `@user.id` is read; any other read of `@user` fails (EXEC-IDENTITY-1).
pub const UNREAD_VIEWER: &str = "\u{1}unread";

/// State of one `resolve_value` walk: the binding tokens being expanded (cycle bound) and the first typed
/// argument mismatch an embedded operator call raised.
#[derive(Default)]
struct Walk {
    expanding: Vec<String>,
    fault: Option<EvalError>,
    /// The value is an effect's data, not a render pattern: a binding that holds no value is null (EXEC-EVAL-9).
    data: bool,
}

/// Where an unseeded `prob/*` stream gets its seed: the kernel's journaled `Random` ask, supplied per dispatch.
#[derive(Clone)]
pub struct EntropySource(Arc<dyn Fn() -> Result<u32, String> + Send + Sync>);

impl EntropySource {
    pub fn new(source: impl Fn() -> Result<u32, String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(source))
    }
}

impl std::fmt::Debug for EntropySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EntropySource")
    }
}

/// How a cryptographic operator that draws entropy crosses into the kernel: the operator hands over its name, its
/// operands and a closure that runs it on 32 bytes of fresh entropy. The kernel runs the closure with entropy it draws
/// itself and records only the answer; a replay answers from the record without running the closure.
#[derive(Clone)]
pub struct SealedOutputs(Arc<SealedSource>);

type SealedSource = dyn Fn(&str, &[Value], &mut dyn FnMut([u8; 32]) -> Value) -> Result<Value, String> + Send + Sync;

impl SealedOutputs {
    pub fn new(
        source: impl Fn(&str, &[Value], &mut dyn FnMut([u8; 32]) -> Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(source))
    }
}

impl std::fmt::Debug for SealedOutputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SealedOutputs")
    }
}

/// The kernel's memory as a pure `mem/*` read sees it (EXEC-METAL-4): the committed arenas plus this step's staged
/// changes. Each read names the sealed handle it reads through and fails at the call when that handle is not live.
pub trait KernelMem: Send + Sync + std::fmt::Debug {
    /// `length` bytes at `offset` of the block a live borrow holds.
    fn read(&self, borrow: &Value, offset: i64, length: i64) -> Result<Vec<u8>, EvalError>;
    /// The length in bytes of a live block, or of the block a live borrow holds.
    fn length(&self, handle: &Value) -> Result<i64, EvalError>;
}

/// The kernel state a pure `kernel/*` read sees (EXEC-METAL-5/6): snapshots taken when the step began, and the
/// operators the asking orbital's grant lets `kernel/apply` call.
pub trait KernelIntrospect: Send + Sync + std::fmt::Debug {
    /// The pending worklist: `[{ event, trait, orbital }]`.
    fn worklist(&self) -> Value;
    /// The step's own position: `{ trait, state, event, entityId }`.
    fn frame(&self) -> Value;
    /// `{ now, dispatch, step, journal }`.
    fn stamp(&self) -> Value;
    /// Whether the grant covers `kernel/apply` of `operator`.
    fn may_apply(&self, operator: &str) -> bool;
    /// Whether the grant covers the `kernel/worklist`, `kernel/frame` and `kernel/stamp` reads.
    fn may_read(&self) -> bool;
    /// `kernel/step` (EXEC-METAL-7): one transition of the open guest `guest`, fired from the state and row `request`
    /// names, answered as data with nothing cascaded and the guest left as it was. A refusal is the error text.
    fn step(&self, guest: &Value, request: &Value) -> Result<Value, String> {
        let _ = (guest, request);
        Err("kernel/step: no kernel here answers it".to_string())
    }
    /// `kernel/guards`: the arm `kernel/step`'s arguments would fire and the guards tried, with no effect run and nothing kept.
    fn guards(&self, guest: &Value, request: &Value) -> Result<Value, String> {
        let _ = (guest, request);
        Err("kernel/guards: no kernel here answers it".to_string())
    }
    /// `kernel/index`: the program tables the guest's loader already holds (trait to orbital, initial state, shared key),
    /// narrowed by the options' `want`.
    fn index(&self, guest: &Value, options: &Value) -> Result<Value, String> {
        let _ = (guest, options);
        Err("kernel/index: no kernel here answers it".to_string())
    }
    /// Whether the grant covers the `proc/*` reads (`proc: { "introspect": [read] }`).
    fn may_proc_read(&self) -> bool {
        false
    }
    /// `proc/self`: the running step's own process, `{ id, kind, mailbox, held, asking }`.
    fn proc_self(&self) -> Result<Value, String> {
        Err("proc/self: no kernel here answers it".to_string())
    }
    /// `proc/table`: every process the kernel (or the open guest `guest`) holds, sorted by id; `kinds` narrows it (empty: all).
    fn proc_table(&self, guest: Option<&str>, kinds: &[String]) -> Result<Value, String> {
        let _ = (guest, kinds);
        Err("proc/table: no kernel here answers it".to_string())
    }
    /// Whether the grant covers the `sched/*` reads (`sched: { "introspect": [read] }`).
    fn may_sched_read(&self) -> bool {
        false
    }
    /// `sched/slots`: the scheduler's slots (of the open guest `guest` when named), `[{ slot, queued, sleeping }]`.
    fn sched_slots(&self, guest: Option<&str>) -> Result<Value, String> {
        let _ = guest;
        Err("sched/slots: no kernel here answers it".to_string())
    }
    /// `sched/queues`: the run queues the kernel sees, each with its entries in pick order.
    fn sched_queues(&self, guest: Option<&str>) -> Result<Value, String> {
        let _ = guest;
        Err("sched/queues: no kernel here answers it".to_string())
    }
    /// `sched/recorded`: the schedule the kernel followed, as the records of `twin.schema.json`.
    fn sched_recorded(&self) -> Result<Value, String> {
        Err("sched/recorded: no kernel here answers it".to_string())
    }
    /// `sched/units`: the running turn's unit counter, `{ perTurn, left }`.
    fn sched_units(&self, guest: Option<&str>) -> Result<Value, String> {
        let _ = guest;
        Err("sched/units: no kernel here answers it".to_string())
    }
    /// Whether the grant covers the `clock/*` reads (`clock: { "introspect": [read] }`).
    fn may_clock_read(&self) -> bool {
        false
    }
    /// `clock/next`: the next instant the kernel asks its host to wake it, `{ at, key }`.
    fn clock_next(&self, guest: Option<&str>) -> Result<Value, String> {
        let _ = guest;
        Err("clock/next: no kernel here answers it".to_string())
    }
    /// `clock/table`: every armed tick, deadline, interval and cron row, `[{ key, at, trait, kind }]` by instant.
    fn clock_table(&self, guest: Option<&str>) -> Result<Value, String> {
        let _ = guest;
        Err("clock/table: no kernel here answers it".to_string())
    }
}

/// The `prob/*` stream of one evaluation: Mulberry32, the generator `@almadar/evaluator` ran, and the rejection flag
/// `prob/condition` raises inside a `prob/posterior` / `prob/infer` sample. Shared by every child context, so a
/// `prob/sample` loop and a lambda body advance one stream.
#[derive(Debug, Default)]
pub struct ProbState {
    state: AtomicU32,
    started: AtomicBool,
    rejected: AtomicBool,
}

/// JavaScript `n | 0`: truncate toward zero, then wrap to 32 bits; NaN and the infinities are 0.
fn to_int32(n: f64) -> u32 {
    if !n.is_finite() {
        return 0;
    }
    n.trunc().rem_euclid(4_294_967_296.0) as u32
}

impl ProbState {
    /// Restart the stream from `n` (`prob/seed`).
    pub fn seed(&self, n: f64) {
        self.state.store(to_int32(n), Ordering::Relaxed);
        self.started.store(true, Ordering::Relaxed);
    }

    /// The next value in [0, 1). An unseeded stream asks `entropy` for its seed once; with no source it is an error
    /// naming `prob/seed`.
    pub fn next(&self, entropy: Option<&EntropySource>) -> Result<f64, String> {
        if !self.started.load(Ordering::Relaxed) {
            let Some(source) = entropy else {
                return Err("prob/*: the stream has no seed and this evaluation has no entropy source; call (prob/seed n) first".to_string());
            };
            let seed = (source.0)()?;
            self.state.store(seed, Ordering::Relaxed);
            self.started.store(true, Ordering::Relaxed);
        }
        let mut t = self
            .state
            .fetch_add(0x6D2B_79F5, Ordering::Relaxed)
            .wrapping_add(0x6D2B_79F5);
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        Ok(f64::from(t ^ (t >> 14)) / 4_294_967_296.0)
    }

    /// Mark the sample in flight rejected (`prob/condition`).
    pub fn reject(&self) {
        self.rejected.store(true, Ordering::Relaxed);
    }

    /// Whether the sample in flight was rejected; the flag is cleared.
    pub fn take_rejected(&self) -> bool {
        self.rejected.swap(false, Ordering::Relaxed)
    }

    /// Put back the flag an enclosing sample had raised.
    pub fn restore_rejected(&self, rejected: bool) {
        self.rejected.store(rejected, Ordering::Relaxed);
    }
}

/// Binding context for S-expression evaluation
///
/// Provides access to runtime values during expression evaluation.
#[derive(Debug, Clone)]
pub struct BindingContext {
    /// The bindings every scope of one evaluation shares, held behind one `Arc` made for the evaluation's root: a child
    /// scope clones that one counter, which only its own thread touches, instead of one shared counter per binding.
    scope: Arc<StepScope>,
    /// Entity data (`@entity`), held field by field as the kernel keeps it: kept beside the scope, not in it, because a row
    /// read (a policy or filter over many rows) binds it per row, and a write into the shared scope would copy the scope.
    pub entity: SharedEntity,
    /// Local bindings (`let`, callback params, `@item`/`@index`): a chain of shared frames, so a child scope
    /// pushes one frame instead of copying every enclosing binding.
    locals: Arc<LocalFrame>,
    /// A local the scope reads at most once (a reduce accumulator its body reads once): the read moves it out,
    /// so a write to it (`array/append @acc …`) is in place instead of a copy of the whole accumulator.
    linear: Option<Arc<LinearLocal>>,
    /// What the program keeps per expression list (plans, declared callback kinds); `None` outside a kernel step, where
    /// nothing is kept between evaluations.
    /// The program's per-list memo: the kernel's, set before a step runs; one of its own only when a context no kernel
    /// built first reads it.
    program_memo: std::sync::OnceLock<Arc<super::literal_list::ProgramMemo>>,
    /// The step budget of the run this evaluation belongs to; `None` is unbounded, as outside a unit.
    step_meter: Option<Arc<super::steps::StepMeter>>,
    /// The islands this run's expressions may answer from; `None` is the walker alone.
    islands: Option<super::islands::RunIslands>,
    /// The walker alone evaluates in this context, whatever islands it carries.
    walk_only: bool,
    /// How many kept elements this evaluation is inside of (EXEC-EVAL-15).
    kept_depth: u8,
    /// The trace this evaluation records into; `None` outside [`super::trace::evaluate_traced`].
    trace: Option<Arc<super::trace::Collector>>,
}

/// The step-wide bindings of a [`BindingContext`] (read and written through it).
#[derive(Debug, Clone)]
pub struct StepScope {
    /// Event payload (`@payload`)
    pub payload: Arc<Value>,
    /// Current state (`@state`)
    pub state: Arc<Value>,
    /// Configuration (`@config`)
    pub config: Arc<Value>,
    /// Current user (`@user`)
    pub user: Arc<Value>,
    /// Render-resolved `@currentTheme` — the host orbital's active `data-theme`
    /// key, set by the kernel from `resolve_theme` (precedence: orbital theme
    /// → app theme → default). `Value::Null` until populated.
    pub current_theme: Arc<Value>,
    /// Render-resolved `@pages` — the app's root nav entries (`NavItem[]`). `Value::Null` until the
    /// kernel sets it; the token then stays unresolved.
    pub pages: Arc<Value>,
    /// The dispatch's one `now` stamp (ms epoch); `None` = unstamped, read the wall clock.
    pub now: Option<f64>,
    /// `@locale`: the active locale code (`Value::Null` until the host sets it).
    pub locale: Arc<Value>,
    /// The active locale's merged catalog (qualified key → message) for `i18n/t`.
    messages: Arc<HashMap<String, String>>,
    /// Every declared locale's catalog, for `i18n/t` and `i18n/direction` given a `locale`.
    catalogs: Arc<HashMap<String, Arc<HashMap<String, String>>>>,
    /// Every entity the program declares, by name, for `entity/relations`.
    entity_definitions: Arc<HashMap<String, Arc<orbital_core_base::schema::types::EntityDefinition>>>,
    /// Each `tree/fold` declaration text the program writes, parsed once when the program registered.
    fold_definitions: Arc<HashMap<String, Arc<orbital_core_base::schema::types::FieldDefinition>>>,
    /// `@event`: the delivery being processed (`delivery_record_value`, Runtime Spec Clause 5.5).
    pub event: Arc<Value>,
    /// `@prevEvents`: deliveries this trait already received this dispatch.
    pub prev_events: crate::util::SharedLog<std::sync::Arc<Value>>,
    /// `@prevStates`: states this trait left this dispatch.
    pub prev_states: crate::util::SharedLog<String>,
    /// `@callsitePayload`: the payload of the transition that composed this trait into its embedder
    /// (`Value::Null` until composed).
    pub callsite_payload: Arc<Value>,
    /// `@fromState` / `@toState`: the transition's ends.
    pub from_state: Option<Arc<str>>,
    pub to_state: Option<Arc<str>>,
    /// Credential values the kernel resolved for this evaluation, by credential name. Only an operator that takes a
    /// credential slot (`hash/scrypt`'s salt) reads them; they are never reachable as a binding.
    secrets: Arc<SecretValues>,
    /// The `prob/*` stream and rejection flag, shared with every child of this context.
    prob: Arc<ProbState>,
    /// The dispatch's seed source for an unseeded `prob/*` stream; `None` in a pure evaluation.
    prob_entropy: Option<EntropySource>,
    /// The kernel's boundary for operators that draw entropy and must not journal it; `None` in a pure evaluation.
    sealed: Option<SealedOutputs>,
    /// The kernel memory `mem/*` reads see; `None` outside a kernel step.
    kernel_mem: Option<Arc<dyn KernelMem>>,
    /// The kernel state `kernel/*` reads see; `None` outside a kernel step.
    kernel_introspect: Option<Arc<dyn KernelIntrospect>>,
    /// What kind of step this evaluation belongs to, for the effects that gate a read or a write on it.
    step_role: StepRole,
    /// What the render slot being resolved kept from its last render's maps (EXEC-RENDER-9); `None` elsewhere.
    map_memo: Option<super::map_memo::SharedMapMemo>,
}

impl std::ops::Deref for BindingContext {
    type Target = StepScope;
    fn deref(&self) -> &StepScope {
        &self.scope
    }
}

impl std::ops::DerefMut for BindingContext {
    fn deref_mut(&mut self) -> &mut StepScope {
        Arc::make_mut(&mut self.scope)
    }
}

orbital_core_base::kernel_local! {
    static NO_MESSAGES: Arc<HashMap<String, String>> = Arc::default();
    static NO_CATALOGS: Arc<HashMap<String, Arc<HashMap<String, String>>>> = Arc::default();
    static NO_ENTITY_DEFINITIONS: Arc<HashMap<String, Arc<orbital_core_base::schema::types::EntityDefinition>>> = Arc::default();
    static NO_FOLD_DEFINITIONS: Arc<HashMap<String, Arc<orbital_core_base::schema::types::FieldDefinition>>> = Arc::default();
}

/// Every `@` binding unset: the value bindings share one `Null` instead of allocating one each, so a step's context costs
/// only what it sets.
impl Default for BindingContext {
    fn default() -> Self {
        let null = Value::shared_null;
        Self {
            entity: SharedEntity::default(),
            scope: Arc::new(StepScope {
                payload: null(),
                state: null(),
                config: null(),
                user: null(),
                current_theme: null(),
                pages: null(),
                now: None,
                locale: null(),
                messages: NO_MESSAGES.with(Arc::clone),
                catalogs: NO_CATALOGS.with(Arc::clone),
                entity_definitions: NO_ENTITY_DEFINITIONS.with(Arc::clone),
                fold_definitions: NO_FOLD_DEFINITIONS.with(Arc::clone),
                event: null(),
                prev_events: Default::default(),
                prev_states: Default::default(),
                callsite_payload: null(),
                from_state: None,
                to_state: None,
                secrets: Arc::default(),
                prob: Arc::default(),
                prob_entropy: None,
                sealed: None,
                kernel_mem: None,
                kernel_introspect: None,
                step_role: StepRole::default(),
                map_memo: None,
            }),
            locals: Arc::default(),
            linear: None,
            program_memo: std::sync::OnceLock::new(),
            step_meter: None,
            islands: None,
            walk_only: false,
            kept_depth: 0,
            trace: None,
        }
    }
}

/// The run a step belongs to, as the write rule of a persist reads it (EXEC-FIELD-4).
pub trait StepRun: Send + Sync + std::fmt::Debug {
    /// Whether no identity is bound for the step's `viewer` (`None`: the program), so its `@user` is the anonymous viewer.
    fn unbound(&self, viewer: Option<&str>) -> bool;
}

/// The ledger of the step a context belongs to: the journal its asks to the host are recorded in. The kernel that minted it
/// is the only one that reads it back.
pub trait StepLedgerRef: Send + Sync + std::fmt::Debug {
    fn as_any(&self) -> &dyn std::any::Any;
}

/// What a step is, carried with the step's own context so that a nested step never reads its parent's: the program
/// acting on no viewer's behalf (EXEC-IDENTITY-1, EXEC-FIELD-1), a step that runs in the client, the run it steps in,
/// and the ledger its asks are journaled in.
#[derive(Debug, Clone, Default)]
pub struct StepRole {
    pub program_step: bool,
    /// The owner the running trait's `stepOwner` knob states (EXEC-OWNER-1); `None` when it states none.
    pub owner: Option<orbital_core_base::schema::types::StepOwner>,
    pub client_step: bool,
    pub run: Option<Arc<dyn StepRun>>,
    /// Who the step runs as; `None` is the program.
    pub viewer: Option<Arc<str>>,
    pub ledger: Option<Arc<dyn StepLedgerRef>>,
}

impl StepRole {
    /// Whether the run this step belongs to has no identity bound; `false` when it belongs to no run.
    pub fn run_unbound(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.unbound(self.viewer.as_deref()))
    }
}

/// The locale an `i18n/*` read answers under, and the catalogs it reads.
#[derive(Debug, Clone)]
pub(crate) struct LocaleStamp {
    locale: Arc<Value>,
    messages: Arc<HashMap<String, String>>,
    catalogs: Arc<HashMap<String, Arc<HashMap<String, String>>>>,
}

impl PartialEq for LocaleStamp {
    fn eq(&self, other: &Self) -> bool {
        *self.locale == *other.locale
            && (Arc::ptr_eq(&self.messages, &other.messages) || *self.messages == *other.messages)
            && Arc::ptr_eq(&self.catalogs, &other.catalogs)
    }
}

#[derive(Debug)]
pub(crate) struct LinearLocal {
    name: String,
    slot: std::sync::Mutex<Option<Value>>,
    /// A record local read field by field: each field whose last read moves it out, with the reads of it left.
    moves: Option<std::sync::Mutex<Vec<(String, usize)>>>,
    /// An unplanned local's reads left: the last one moves it out, every one before it copies.
    left: std::sync::atomic::AtomicUsize,
}

impl LinearLocal {
    /// A read of the local at `rest` (`None`: the whole value). An unplanned local is read once and moved; a planned one
    /// moves a field out on its last counted read, when no other handle shares the record, and copies every other read.
    fn read(&self, rest: Option<&str>) -> Option<Value> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let Some(moves) = &self.moves else {
            if self.left.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) > 1 {
                return match rest {
                    Some(path) => slot.as_ref()?.get_path_owned(path),
                    None => slot.clone(),
                };
            }
            let taken = slot.take()?;
            return match rest {
                Some(path) => taken.get_path_owned(path),
                None => Some(taken),
            };
        };
        let Some(path) = rest else {
            return slot.clone();
        };
        let field = path.split(['.', '[']).next().unwrap_or(path);
        let mut moves = moves.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, left)) = moves.iter_mut().find(|(name, _)| name == field) {
            *left = left.saturating_sub(1);
            if *left == 0 && path == field {
                if let Some(Value::Object(record)) = slot.as_mut() {
                    if !Shared::is_shared(record) {
                        if let Some(held) = record.get_mut(field) {
                            return Some(std::mem::take(held));
                        }
                    }
                }
            }
        }
        slot.as_ref()?.get_path_owned(path)
    }
}

/// A local's name: written in the language (`let`, `fn` params, std names like `item`), so held without copying.
#[derive(Debug, Clone)]
pub enum LocalName {
    Fixed(&'static str),
    Shared(Shared<String>),
    Owned(String),
}

impl LocalName {
    pub fn as_str(&self) -> &str {
        match self {
            LocalName::Fixed(name) => name,
            LocalName::Shared(name) => name.as_str(),
            LocalName::Owned(name) => name,
        }
    }
}

impl From<Shared<String>> for LocalName {
    fn from(name: Shared<String>) -> Self {
        LocalName::Shared(name)
    }
}

impl From<&str> for LocalName {
    fn from(name: &str) -> Self {
        LocalName::Owned(name.to_owned())
    }
}

impl From<&Shared<String>> for LocalName {
    fn from(name: &Shared<String>) -> Self {
        LocalName::Shared(name.clone())
    }
}

impl From<&String> for LocalName {
    fn from(name: &String) -> Self {
        LocalName::from(name.as_str())
    }
}

/// One scope's local bindings over its parent's. `None` marks a binding removed in this scope.
#[derive(Debug, Clone, Default)]
struct LocalFrame {
    vars: Vec<(LocalName, Option<Value>)>,
    parent: Option<Arc<LocalFrame>>,
}

impl LocalFrame {
    fn get(&self, name: &str) -> Option<&Value> {
        let mut frame = self;
        loop {
            let same = |key: &str| key.len() == name.len() && (std::ptr::eq(key.as_ptr(), name.as_ptr()) || key == name);
            if let Some((_, value)) = frame.vars.iter().find(|(key, _)| same(key.as_str())) {
                return value.as_ref();
            }
            frame = frame.parent.as_deref()?;
        }
    }

    /// [`Self::put`] of an owned value: a slot that already holds the name is written in place.
    fn put_value(&mut self, name: LocalName, value: Value) {
        if let Err(value) = self.refill(name.as_str(), value) {
            self.vars.push((name, Some(value)));
        }
    }

    /// Write `value` to the slot this frame already has for `name`; `Err` gives it back when there is none.
    fn refill(&mut self, name: &str, value: Value) -> Result<(), Value> {
        let Some(slot) = self.vars.iter_mut().find(|(key, _)| key.as_str() == name) else {
            return Err(value);
        };
        slot.1 = Some(value);
        Ok(())
    }

    fn put(&mut self, name: LocalName, value: Option<Value>) {
        match self.vars.iter_mut().find(|(key, _)| key.as_str() == name.as_str()) {
            Some(slot) => slot.1 = value,
            None => self.vars.push((name, value)),
        }
    }
}

/// The `let` bindings in scope at one point of a step, for a resolution that runs after the step to see them again.
#[derive(Debug, Clone)]
pub struct LocalScope(Arc<LocalFrame>);

/// The credential values of one evaluation. `Debug` shows only the names.
#[derive(Clone, Default, Debug)]
pub struct SecretValues(HashMap<String, orbital_core_base::secret::Secret<String>>);

impl BindingContext {
    /// This context with the credential `name` holding `value` for the operators that take a credential slot.
    pub fn with_secret(mut self, name: &str, value: impl Into<orbital_core_base::secret::Secret<String>>) -> Self {
        let mut held = (*self.secrets).clone();
        held.0.insert(name.to_string(), value.into());
        self.secrets = Arc::new(held);
        self
    }

    /// The value of the credential `name` the kernel resolved for this evaluation.
    pub fn secret(&self, name: &str) -> Option<&str> {
        self.secrets.0.get(name).map(|value| value.expose().as_str())
    }

    /// Run `op` over `args` through the kernel's sealed boundary: `compute` is given 32 bytes of fresh entropy that
    /// never reach the journal, and the answer it returns is what the journal records and a replay returns. Without a
    /// boundary the operation fails with a message.
    pub fn sealed(&self, op: &str, args: &[Value], mut compute: impl FnMut([u8; 32]) -> Value) -> Result<Value, OrbitalError> {
        let source = self.sealed.as_ref().ok_or_else(|| {
            OrbitalError::Eval(EvalError::InvalidArgument(format!("{op}: this evaluation has no sealed-output boundary")))
        })?;
        (source.0)(op, args, &mut compute).map_err(|message| OrbitalError::Eval(EvalError::InvalidArgument(message)))
    }

    /// Give this evaluation the kernel's sealed boundary.
    pub fn set_sealed_outputs(&mut self, source: SealedOutputs) -> &mut Self {
        self.sealed = Some(source);
        self
    }

    /// Give this evaluation the kernel memory its `mem/*` reads see.
    pub fn set_kernel_mem(&mut self, memory: Arc<dyn KernelMem>) -> &mut Self {
        self.kernel_mem = Some(memory);
        self
    }

    /// Give this evaluation the kernel state its `kernel/*` reads see.
    pub fn set_kernel_introspect(&mut self, state: Arc<dyn KernelIntrospect>) -> &mut Self {
        self.kernel_introspect = Some(state);
        self
    }

    /// The kernel state, or the error a `kernel/*` read raises outside a kernel step.
    pub fn kernel_introspect(&self, op: &str) -> Result<&dyn KernelIntrospect, OrbitalError> {
        self.kernel_introspect.as_deref().ok_or_else(|| {
            OrbitalError::Eval(EvalError::InvalidArgument(format!("{op}: this evaluation runs outside a kernel step")))
        })
    }

    /// The kernel memory, or the error a `mem/*` read raises outside a kernel step.
    pub fn kernel_mem(&self, op: &str) -> Result<&dyn KernelMem, OrbitalError> {
        self.kernel_mem.as_deref().ok_or_else(|| {
            OrbitalError::Eval(EvalError::InvalidArgument(format!("{op}: this evaluation runs outside a kernel step and holds no memory")))
        })
    }

    /// The `prob/*` stream and rejection flag of this evaluation.
    pub fn prob(&self) -> &ProbState {
        &self.prob
    }

    /// The next `prob/*` value in [0, 1), or the error an unseeded stream without an entropy source raises.
    pub fn prob_next(&self) -> Result<f64, OrbitalError> {
        self.prob
            .next(self.prob_entropy.as_ref())
            .map_err(|message| OrbitalError::Eval(EvalError::InvalidArgument(message)))
    }

    /// Give the unseeded `prob/*` stream of this dispatch its seed source (the kernel's journaled `Random` ask).
    pub fn set_prob_entropy(&mut self, source: EntropySource) -> &mut Self {
        self.prob_entropy = Some(source);
        self
    }

    /// Restart the `prob/*` stream (`prob/seed`).
    pub fn prob_seed(&self, n: f64) {
        self.prob.seed(n);
    }

    /// Create a new empty binding context
    pub fn new() -> Self {
        Self::default()
    }

    /// The `now` every guard, effect and time operator in this dispatch reads.
    /// The active locale's message for a qualified catalog key.
    pub fn message(&self, key: &str) -> Option<&str> {
        self.messages.get(key).map(String::as_str)
    }

    /// A named locale's message for a qualified catalog key; `None` when that locale has no catalog or no such key.
    pub fn message_in(&self, locale: &str, key: &str) -> Option<&str> {
        self.catalogs.get(locale)?.get(key).map(String::as_str)
    }

    pub fn now_millis(&self) -> f64 {
        self.now.unwrap_or_else(|| {
            orbital_core_base::machine_facts::note_taken();
            orbital_core_base::time_util::now_millis_f64()
        })
    }

    /// Create a context with entity data
    pub fn with_entity(entity: Value) -> Self {
        Self { entity: SharedEntity::whole(entity), ..Self::default() }
    }

    /// Set the entity value
    pub fn set_entity(&mut self, entity: Value) -> &mut Self {
        self.entity = SharedEntity::whole(entity);
        self
    }

    /// Bind the entity as the kernel holds it: no field is copied.
    pub fn set_entity_shared(&mut self, entity: SharedEntity) -> &mut Self {
        self.entity = entity;
        self
    }

    /// Set the payload value
    pub fn set_payload(&mut self, payload: Value) -> &mut Self {
        self.payload = Arc::new(payload);
        self
    }

    /// Set the state value
    pub fn set_state(&mut self, state: Value) -> &mut Self {
        self.state = Arc::new(state);
        self
    }

    /// Set the config value
    pub fn set_config(&mut self, config: Value) -> &mut Self {
        self.config = Arc::new(config);
        self
    }

    /// Set the `@callsitePayload` root.
    pub fn set_callsite_payload(&mut self, payload: Value) -> &mut Self {
        self.callsite_payload = Arc::new(payload);
        self
    }

    /// Set the user value
    pub fn set_user(&mut self, user: Value) -> &mut Self {
        self.user = Arc::new(user);
        self
    }

    /// Set the render-resolved `@currentTheme` key.
    pub fn set_current_theme(&mut self, current_theme: Value) -> &mut Self {
        self.current_theme = Arc::new(current_theme);
        self
    }

    /// Set the render-resolved `@pages` nav entries.
    pub fn set_pages(&mut self, pages: Value) -> &mut Self {
        self.pages = Arc::new(pages);
        self
    }

    /// Set `@locale` and the catalogs `i18n/t` reads: a repaint re-reads the viewer's language (G-CROSS-941).
    pub fn set_i18n(
        &mut self,
        locale: Value,
        messages: Arc<HashMap<String, String>>,
        catalogs: Arc<HashMap<String, Arc<HashMap<String, String>>>>,
    ) -> &mut Self {
        self.locale = Arc::new(locale);
        self.messages = messages;
        self.catalogs = catalogs;
        self
    }

    /// Set the entities `entity/relations` reads: the program's declared entities, shared as the kernel holds them.
    pub fn set_entity_definitions(
        &mut self,
        entities: Arc<HashMap<String, Arc<orbital_core_base::schema::types::EntityDefinition>>>,
    ) -> &mut Self {
        self.entity_definitions = entities;
        self
    }

    /// Set the `tree/fold` declarations the program wrote, shared as the kernel's program snapshot holds them.
    pub fn set_fold_definitions(
        &mut self,
        definitions: Arc<HashMap<String, Arc<orbital_core_base::schema::types::FieldDefinition>>>,
    ) -> &mut Self {
        self.fold_definitions = definitions;
        self
    }

    /// The parsed declaration of a `tree/fold` whose written declaration is `text`, when the program registered it.
    pub fn fold_definition(&self, text: &str) -> Option<Arc<orbital_core_base::schema::types::FieldDefinition>> {
        self.fold_definitions.get(text).cloned()
    }

    /// The declared entity named `name`, if the program declares one.
    pub fn entity_definition(&self, name: &str) -> Option<&orbital_core_base::schema::types::EntityDefinition> {
        self.entity_definitions.get(name).map(|d| d.as_ref())
    }

    /// Set a local binding
    pub fn set_local(&mut self, name: impl Into<LocalName>, value: Value) -> &mut Self {
        let name = name.into();
        self.drop_linear(name.as_str());
        self.own_frame().put_value(name, value);
        self
    }

    /// [`Self::set_local`] for a loop that binds the same name step after step: a slot this context alone holds is
    /// refilled with no new name or frame.
    pub fn set_local_again(&mut self, name: &str, value: Value) -> &mut Self {
        self.drop_linear(name);
        let value = match Arc::get_mut(&mut self.locals) {
            Some(frame) => match frame.refill(name, value) {
                Ok(()) => return self,
                Err(value) => value,
            },
            None => value,
        };
        self.set_local(name, value)
    }

    /// Remove a local binding
    pub fn remove_local(&mut self, name: &str) -> Option<Value> {
        let removed = self.locals.get(name).cloned();
        self.drop_linear(name);
        if removed.is_some() {
            self.own_frame().put(name.into(), None);
        }
        removed
    }

    /// This context's own innermost frame: written in place when no other context shares it, else a fresh frame
    /// pushed over the shared chain (which stays untouched for every context holding it).
    fn own_frame(&mut self) -> &mut LocalFrame {
        if Arc::get_mut(&mut self.locals).is_none() {
            let parent = Arc::clone(&self.locals);
            self.locals = Arc::new(LocalFrame { vars: Vec::new(), parent: Some(parent) });
        }
        Arc::make_mut(&mut self.locals)
    }

    /// The `let` bindings in scope here; `None` outside every `let`.
    pub fn local_scope(&self) -> Option<LocalScope> {
        let mut frame = Some(&*self.locals);
        while let Some(f) = frame {
            if !f.vars.is_empty() {
                return Some(LocalScope(Arc::clone(&self.locals)));
            }
            frame = f.parent.as_deref();
        }
        None
    }

    /// This context outside every `let`.
    pub fn without_locals(&self) -> Self {
        Self { locals: Arc::default(), ..self.clone() }
    }

    /// This context with `scope`'s `let` bindings in scope instead of its own.
    pub fn with_local_scope(&self, scope: &LocalScope) -> Self {
        let mut ctx = self.child();
        ctx.locals = Arc::clone(&scope.0);
        ctx
    }

    /// [`Self::child`] whose own frame is ready for `bindings` locals, so binding them allocates the slot list once.
    pub fn child_with_capacity(&self, bindings: usize) -> Self {
        let mut ctx = self.child();
        ctx.locals = Arc::new(LocalFrame { vars: Vec::with_capacity(bindings), parent: Some(Arc::clone(&self.locals)) });
        ctx
    }

    /// Create a child context with additional local bindings
    ///
    /// Useful for `let` expressions and lambda scopes.
    pub fn child(&self) -> Self {
        Self {
            scope: Arc::clone(&self.scope),
            entity: self.entity.clone(),
            locals: Arc::clone(&self.locals),
            linear: self.linear.clone(),
            program_memo: self.program_memo.clone(),
            step_meter: self.step_meter.clone(),
            islands: self.islands.clone(),
            walk_only: self.walk_only,
            kept_depth: self.kept_depth,
            trace: self.trace.clone(),
        }
    }

    /// Give this evaluation the role of the step it belongs to.
    pub fn set_step_role(&mut self, role: StepRole) -> &mut Self {
        self.step_role = role;
        self
    }

    pub fn step_role(&self) -> &StepRole {
        &self.step_role
    }

    /// Resolve under `memo`: an `array/map` keeps what it makes per element there and answers from it.
    pub fn set_map_memo(&mut self, memo: super::map_memo::SharedMapMemo) -> &mut Self {
        self.map_memo = Some(memo);
        self
    }

    pub(crate) fn kept_results(&self) -> Option<&Arc<super::kept_results::KeptResults>> {
        self.program_memo.get()?.kept().filter(|_| !self.viewer_unread())
    }

    pub(crate) fn kept_depth(&self) -> u8 {
        self.kept_depth
    }

    /// A child for evaluating a kept element.
    pub(crate) fn kept_child(&self) -> Self {
        let mut ctx = self.child();
        ctx.kept_depth += 1;
        ctx
    }

    /// Evaluate under the program's per-list memo.
    pub fn set_program_memo(&mut self, memo: Arc<super::literal_list::ProgramMemo>) -> &mut Self {
        self.program_memo = std::sync::OnceLock::from(memo);
        self
    }

    /// Evaluate under `meter`: every node and operator work this evaluation does is charged to it.
    pub fn set_step_meter(&mut self, meter: Arc<super::steps::StepMeter>) -> &mut Self {
        self.step_meter = Some(meter);
        self
    }

    /// Evaluate under no meter: a context kept past its run does not carry that run's.
    pub fn clear_step_meter(&mut self) -> &mut Self {
        self.step_meter = None;
        self
    }

    pub fn step_meter(&self) -> Option<&Arc<super::steps::StepMeter>> {
        self.step_meter.as_ref()
    }

    /// Evaluate with `islands` answering the expressions they compiled.
    pub fn set_islands(&mut self, islands: super::islands::RunIslands) -> &mut Self {
        self.islands = Some(islands);
        self
    }

    pub fn clear_islands(&mut self) -> &mut Self {
        self.islands = None;
        self
    }

    pub fn islands(&self) -> Option<&super::islands::RunIslands> {
        self.islands.as_ref()
    }

    /// The walker alone evaluates in this context: no island answers (the reference a compiled run is held to, EXEC-EVAL-14).
    pub fn set_walk_only(&mut self, on: bool) -> &mut Self {
        self.walk_only = on;
        self
    }

    pub fn walk_only(&self) -> bool {
        self.walk_only
    }

    /// One evaluated node, charged to this evaluation's meter.
    #[inline]
    pub(crate) fn step(&self) -> Result<(), OrbitalError> {
        match &self.step_meter {
            Some(meter) => meter.step(),
            None => Ok(()),
        }
    }

    /// `work` steps an operator does in one call, charged to this evaluation's meter.
    #[inline]
    pub(crate) fn charge(&self, work: u64) -> Result<(), OrbitalError> {
        match &self.step_meter {
            Some(meter) => meter.charge(work),
            None => Ok(()),
        }
    }

    /// The steps this evaluation's unit has left; `u64::MAX` when nothing bounds it.
    #[inline]
    pub(crate) fn steps_left(&self) -> u64 {
        self.step_meter.as_ref().map_or(u64::MAX, |meter| meter.left())
    }

    pub(crate) fn restore_steps(&self, left: u64) {
        if let Some(meter) = &self.step_meter {
            meter.restore(left);
        }
    }

    pub(crate) fn set_trace(&mut self, trace: Arc<super::trace::Collector>) {
        self.trace = Some(trace);
    }

    pub(crate) fn trace(&self) -> Option<&Arc<super::trace::Collector>> {
        self.trace.as_ref()
    }

    pub(crate) fn program_memo(&self) -> &Arc<super::literal_list::ProgramMemo> {
        self.program_memo.get_or_init(super::literal_list::ProgramMemo::new)
    }

    pub(crate) fn plans(&self) -> &super::literal_list::ProgramMemo {
        self.program_memo()
    }

    pub(crate) fn map_memo(&self) -> Option<&super::map_memo::SharedMapMemo> {
        self.map_memo.as_ref().filter(|_| !self.viewer_unread())
    }

    /// Whether `@user` is held without the viewer's row ([`UNREAD_VIEWER`]).
    pub fn viewer_unread(&self) -> bool {
        self.user.get(UNREAD_VIEWER).is_some()
    }

    /// The failure of reading the binding token `binding` while the viewer's row is unread.
    pub(crate) fn refuse_unread(&self, binding: &str) -> Result<(), EvalError> {
        let Some(rest) = binding.strip_prefix("@user") else { return Ok(()) };
        if rest == ".id" || !(rest.is_empty() || rest.starts_with(['.', '['])) || !self.viewer_unread() {
            return Ok(());
        }
        Err(EvalError::UnreadViewer)
    }

    /// Whether `guard` reads a role the client does not hold yet (EXEC-IDENTITY-4): it does not pass, negated or not.
    pub fn guard_waits_for_viewer(&self, guard: &orbital_core_base::schema::SExpression) -> bool {
        orbital_core_base::viewer::is_unconfirmed(&self.user)
            && !matches!(self.user.get("program"), Some(Value::Bool(true)))
            && guard.any_string(|text| {
                text.strip_prefix("@user").is_some_and(|rest| {
                    (rest.is_empty() || rest.starts_with(['.', '['])) && !matches!(rest, ".id" | ".program" | ".roster")
                })
            })
    }

    pub(crate) fn locale_stamp(&self) -> LocaleStamp {
        LocaleStamp {
            locale: Arc::clone(&self.locale),
            messages: Arc::clone(&self.messages),
            catalogs: Arc::clone(&self.catalogs),
        }
    }

    pub(crate) fn holds_linear_local(&self) -> bool {
        self.linear.is_some()
    }

    /// Bind `name` to `value` for a single read: the read takes it. Only for a local the scope reads once
    /// and never rebinds (the caller checks); a local of the same name in an inner scope still wins.
    pub fn set_linear_local(&mut self, name: &str, value: Value) -> &mut Self {
        self.set_counted_local(name, value, 1)
    }

    /// [`Self::set_linear_local`] for a local read `reads` times on its longest path: the last read moves it.
    pub(crate) fn set_counted_local(&mut self, name: &str, value: Value, reads: usize) -> &mut Self {
        if self.locals.get(name).is_some() {
            self.own_frame().put(name.into(), None);
        }
        self.linear = Some(Arc::new(LinearLocal {
            name: name.to_string(),
            slot: std::sync::Mutex::new(Some(value)),
            moves: None,
            left: std::sync::atomic::AtomicUsize::new(reads),
        }));
        self
    }

    /// Bind `name` to a record the scope reads field by field: the last read of each field in `moves` (with its count of
    /// reads) moves it out. The caller has checked that no read of `name` follows those, whole or nested.
    pub fn set_moving_local(&mut self, name: &str, value: Value, moves: Vec<(String, usize)>) -> &mut Self {
        if self.locals.get(name).is_some() {
            self.own_frame().put(name.into(), None);
        }
        self.linear = Some(Arc::new(LinearLocal {
            name: name.to_string(),
            slot: std::sync::Mutex::new(Some(value)),
            moves: Some(std::sync::Mutex::new(moves)),
            left: std::sync::atomic::AtomicUsize::new(0),
        }));
        self
    }

    fn drop_linear(&mut self, name: &str) {
        if self.linear.as_ref().is_some_and(|l| l.name == name) {
            self.linear = None;
        }
    }

    /// [`Self::set_linear_local`] / [`Self::set_moving_local`] for the next step of a loop that keeps this context: the
    /// slot this context already holds is refilled and its read counts reset, so a step builds no new one. A slot some
    /// other context still holds, or another kind of slot, is replaced as the setters do.
    pub(crate) fn rebind_linear(&mut self, name: &str, value: Value, moves: Option<&[(String, usize)]>, reads: usize) {
        if let Some(linear) = self.linear.as_mut().and_then(Arc::get_mut) {
            *linear.left.get_mut() = reads;
            let counts_fit = match (&mut linear.moves, moves) {
                (None, None) => true,
                (Some(held), Some(fresh)) => {
                    let held = held.get_mut().unwrap_or_else(|e| e.into_inner());
                    let fits = held.len() == fresh.len() && held.iter().zip(fresh).all(|(h, f)| h.0 == f.0);
                    if fits {
                        for (h, f) in held.iter_mut().zip(fresh) {
                            h.1 = f.1;
                        }
                    }
                    fits
                }
                _ => false,
            };
            if counts_fit && linear.name == name {
                *linear.slot.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(value);
                return;
            }
        }
        match moves {
            Some(moves) => self.set_moving_local(name, value, moves.to_vec()),
            None => self.set_counted_local(name, value, reads),
        };
    }

    /// A read of the linear local `name` at `rest` ([`LinearLocal::read`]).
    pub(super) fn read_linear(&self, name: &str, rest: Option<&str>) -> Option<Value> {
        self.linear.as_ref().filter(|l| l.name == name)?.read(rest)
    }

}

use super::operators;

mod builder;
mod resolve;
pub(crate) use resolve::{names_a_root, BindingPath};
pub use resolve::binding_may_hold_rows;
pub use builder::{BindingContextBuilder, StepFacts};

#[cfg(test)]
mod tests;
