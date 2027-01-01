//! What an evaluated list is, read once per list allocation: a literal list with no binding in it is the same value at
//! every read, built once and shared (a compiler-substituted config list read per item was rebuilt per item, 168 MB a
//! trait-wars paint); a call names its operator, found and arity-checked once.

use super::operators::arg_types::declared_signature;
use super::operators::get_operator;
use super::operators::kind::OperatorKind;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::{value_map_with_capacity, ByAllocation, Shared, Value};
use orbital_core_base::effect_types::Effect;
use orbital_core_base::ir::types::DeclaredShape;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// The element kind a callback list's results are declared to take, so a map over it may be built packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListKind {
    Int,
    Number,
}

/// What the store holds for a callback list: its kind, or the trait body that will type it on first use.
#[derive(Clone)]
enum Verdict {
    Known(ListKind),
    Pending(Arc<PendingTraitTypes>),
}

/// One trait body's callback typing, handed once to the host's background worker; a trait shared by several holders is
/// typed once, not once per holder at load. Without a worker the typing never runs and the maps stay boxed.
/// The store keeps this beside the lists it types, so `typer` must hold their program weakly.
pub struct PendingTraitTypes {
    submitted: AtomicBool,
    typer: Mutex<Option<CallbackTyper>>,
}

/// Each callback list a trait body types, with its kind.
type CallbackKinds = Vec<(Shared<Vec<SExpression>>, ListKind)>;
type CallbackTyper = Box<dyn FnOnce() -> CallbackKinds + Send + Sync>;

impl PendingTraitTypes {
    pub fn new(typer: impl FnOnce() -> CallbackKinds + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { submitted: AtomicBool::new(false), typer: Mutex::new(Some(Box::new(typer))) })
    }

    fn submit(&self, memo: &Arc<ProgramMemo>) {
        if !super::islands::compiler_installed() || self.submitted.swap(true, Ordering::AcqRel) {
            return;
        }
        let typer = self.typer.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(typer) = typer {
            let memo = Arc::clone(memo);
            super::islands::run_in_background(Box::new(move || memo.declare_callback_kinds(typer())));
        }
    }
}

/// What one program keeps per expression list, owned by the program and reached through the evaluation's context: the
/// plans of its lists and the result kinds declared for its callback lists. Both are keyed by the allocation of a list
/// the program holds, so a table lives exactly as long as the program it was made for.
///
/// A scheduler slot reads through a front of its own ([`Self::front_of`]): every evaluated list and binding looks here, so
/// a table all slots read would have its lock and its plans' reference counts written by all of them per expression. The
/// callback kinds and declared shapes, read once per map or typed read, are still the program's one table.
#[derive(Default)]
pub struct ProgramMemo {
    /// The program's memo this one is a front of; `None` for the program's own.
    behind: Option<Arc<ProgramMemo>>,
    plans: RwLock<ByAllocation<Vec<SExpression>, HeldPlan>>,
    declared: RwLock<ByAllocation<Vec<SExpression>, Verdict>>,
    paths: RwLock<ByAllocation<String, Arc<super::context::BindingPath>>>,
    shapes: RwLock<DeclaredShapes>,
    /// What the program's pure callbacks made in its last run (EXEC-EVAL-15); `None` where no host keeps it.
    kept: Option<Arc<super::kept_results::KeptResults>>,
    /// The callbacks met while `kept` is held, each `None` where its results are not kept.
    callbacks: RwLock<ByAllocation<Vec<SExpression>, Option<Arc<super::kept_results::Known>>>>,
    /// The fronts of the threads a parallel map spreads its elements over, by thread.
    workers: Mutex<Vec<Option<Arc<ProgramMemo>>>>,
    /// Whether this is such a thread's front: a parallel map inside one of its elements makes no more of them.
    of_worker: bool,
}

/// A list's plan, shared by every front, under a reference count of the one front that hands it out.
type HeldPlan = Arc<Arc<ExprPlan>>;

/// The declared shapes a program reads: by the allocation of the text they were read from, and by the text itself.
#[derive(Default)]
struct DeclaredShapes {
    at: ByAllocation<String, Arc<DeclaredShape>>,
    by_text: std::collections::HashMap<String, Arc<DeclaredShape>>,
}

impl std::fmt::Debug for ProgramMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgramMemo").field("plans", &self.held_plans()).finish_non_exhaustive()
    }
}

impl ProgramMemo {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The memo of a program whose host hands in what its callbacks made before.
    pub fn keeping(kept: Option<Arc<super::kept_results::KeptResults>>) -> Arc<Self> {
        Arc::new(Self { kept, ..Self::default() })
    }

    pub(crate) fn kept(&self) -> Option<&Arc<super::kept_results::KeptResults>> {
        self.kept.as_ref()
    }

    /// A front of `program`'s memo for one reader: what it finds is the program's, found again without touching a word
    /// another front writes.
    pub fn front_of(program: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self { behind: Some(Arc::clone(program)), kept: program.kept.clone(), ..Self::default() })
    }

    /// What `known` says of the callback list `items`, asked once per list.
    pub(crate) fn kept_callback(
        &self,
        items: &Shared<Vec<SExpression>>,
        known: impl FnOnce() -> Option<Arc<super::kept_results::Known>>,
    ) -> Option<Arc<super::kept_results::Known>> {
        if let Some(held) = self.callbacks.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(items) {
            return held.clone();
        }
        let made = known();
        self.callbacks.write().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(items, made.clone());
        made
    }

    /// The front parallel worker `thread` reads through: this front's own, kept for its next section. `None` for the
    /// program's own memo, which would hold itself through it, and for a worker's front.
    #[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
    pub(crate) fn worker_front(&self, thread: usize) -> Option<Arc<Self>> {
        let program = self.behind.as_ref().filter(|_| !self.of_worker)?;
        let mut workers = self.workers.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if workers.len() <= thread {
            workers.resize(thread + 1, None);
        }
        Some(Arc::clone(workers[thread].get_or_insert_with(|| {
            Arc::new(Self { behind: Some(Arc::clone(program)), kept: program.kept.clone(), of_worker: true, ..Self::default() })
        })))
    }

    /// The program's own memo: what is declared of a list, and a type's shape, is kept once.
    fn program(&self) -> &Self {
        self.behind.as_deref().unwrap_or(self)
    }

    /// Drops every kept plan: the program the lists belonged to was replaced.
    pub fn forget_plans(&self) {
        self.plans.write().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
        self.callbacks.write().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
        self.workers.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
    }

    /// Declares the result kind of each callback list; the store holds no strong reference, so a list's entry dies with it.
    pub fn declare_callback_kinds(&self, kinds: impl IntoIterator<Item = (Shared<Vec<SExpression>>, ListKind)>) {
        let mut store = self.program().declared.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        for (items, kind) in kinds {
            store.insert(&items, Verdict::Known(kind));
        }
    }

    /// Marks each callback list as typed by `pending` on its first read; a list already known keeps its kind.
    pub fn mark_pending_callbacks(&self, lists: impl IntoIterator<Item = Shared<Vec<SExpression>>>, pending: Arc<PendingTraitTypes>) {
        let mut store = self.program().declared.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        for items in lists {
            if !matches!(store.get(&items), Some(Verdict::Known(_))) {
                store.insert(&items, Verdict::Pending(pending.clone()));
            }
        }
    }

    fn stored(&self, items: &Shared<Vec<SExpression>>) -> Option<Verdict> {
        self.program().declared.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(items).cloned()
    }

    /// The parse of the binding text `binding`, made once per allocation of that text.
    pub(crate) fn binding_path(&self, binding: &Shared<String>) -> Arc<super::context::BindingPath> {
        if let Some(known) = self.paths.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(binding) {
            return known.clone();
        }
        let path = Arc::new(super::context::BindingPath::parse(binding.strip_prefix('@').unwrap_or(binding.as_str())));
        self.paths.write().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(binding, path.clone());
        path
    }

    /// The shape of the declared-shape text `text`, read once per text and found again by the allocation holding it.
    pub(crate) fn declared_shape_of<E>(
        &self,
        text: &Shared<String>,
        read: impl FnOnce() -> Result<DeclaredShape, E>,
    ) -> Result<Arc<DeclaredShape>, E> {
        let program = self.program();
        if let Some(known) = program.shapes.read().unwrap_or_else(|poisoned| poisoned.into_inner()).at.get(text) {
            return Ok(known.clone());
        }
        let mut shapes = program.shapes.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        let shape = match shapes.by_text.get(text.as_str()) {
            Some(known) => known.clone(),
            None => {
                let made = Arc::new(read()?);
                shapes.by_text.insert(text.as_str().to_owned(), made.clone());
                made
            }
        };
        shapes.at.insert(text, shape.clone());
        Ok(shape)
    }

    /// How many lists hold a plan.
    pub fn held_plans(&self) -> usize {
        self.plans.read().unwrap_or_else(|poisoned| poisoned.into_inner()).len()
    }

    /// Whether the list `items` holds a plan.
    pub fn holds_plan(&self, items: &Shared<Vec<SExpression>>) -> bool {
        self.plans.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(items).is_some()
    }

    fn plan_for(&self, items: &Shared<Vec<SExpression>>) -> HeldPlan {
        if let Some(kept) = self.plans.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(items) {
            return kept.clone();
        }
        let plan = self.behind.as_ref().map(|program| Arc::clone(&*program.plan_for(items))).unwrap_or_default();
        let mut table = self.plans.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(kept) = table.get(items) {
            return kept.clone();
        }
        let made = Arc::new(plan);
        table.insert(items, made.clone());
        made
    }

    /// The effect the list `items` parses to, computed once per list allocation.
    pub fn effect_of(&self, items: &Shared<Vec<SExpression>>, compute: impl FnOnce() -> Option<Arc<Effect>>) -> Option<Arc<Effect>> {
        match self.try_effect_of(items, || Ok::<_, std::convert::Infallible>(compute())) {
            Ok(effect) => effect,
            Err(never) => match never {},
        }
    }

    /// As `effect_of`, when computing may fail; a failure keeps nothing.
    pub fn try_effect_of<E>(&self, items: &Shared<Vec<SExpression>>, compute: impl FnOnce() -> Result<Option<Arc<Effect>>, E>) -> Result<Option<Arc<Effect>>, E> {
        let kept = self.plan_for(items);
        if let Some(found) = kept.effect.get() {
            return Ok(found.clone());
        }
        let made = compute()?;
        Ok(kept.effect.get_or_init(|| made).clone())
    }

    /// The credential operands the list `items` names, computed once per list allocation.
    pub fn credential_operands_of(&self, items: &Shared<Vec<SExpression>>, compute: impl FnOnce() -> Vec<SExpression>) -> Vec<SExpression> {
        self.plan_for(items).credential_operands.get_or_init(compute).clone()
    }

    /// The island fingerprint of the list `items`, computed once per list allocation.
    pub fn fingerprint_of(&self, items: &Shared<Vec<SExpression>>, compute: impl FnOnce() -> Option<String>) -> Option<String> {
        self.plan_for(items).fingerprint.get_or_init(compute).clone()
    }
}

/// The declared result kind of the callback list `items`; read straight from the store, since a plan for a callback
/// list the walker never plans would cost an allocation per list for the same one lookup. A list whose trait is not yet
/// typed answers none (boxed) and hands the typing to the background worker once; the read never waits for it.
pub(crate) fn callback_kind(memo: &Arc<ProgramMemo>, items: &Shared<Vec<SExpression>>) -> Option<ListKind> {
    match memo.stored(items)? {
        Verdict::Known(kind) => Some(kind),
        Verdict::Pending(pending) => {
            pending.submit(memo);
            None
        }
    }
}

fn plan_for(memo: &ProgramMemo, items: &Shared<Vec<SExpression>>) -> HeldPlan {
    memo.plan_for(items)
}

/// What a list evaluates as.
#[derive(Clone, Debug)]
pub(crate) enum Plan {
    /// A literal: this value.
    Literal(Value),
    /// A call of this operator, its operand count already checked against the operator's declared signature.
    Call(OperatorKind),
    /// A list the evaluator reads as data: its elements evaluated one by one.
    Evaluate,
    /// The operator exists and the operand count breaks its declared arity; `expected` is the count it needs.
    ArityBreach(usize),
    /// A string head that names no operator: bare `concat` and namespaced heads are refused, anything else is data.
    Unknown,
    /// Planned before the operator table loaded: read by the evaluator's full lookup, and planned again later.
    Unloaded,
}

/// Which island answers a list under the island table of one generation.
#[derive(Clone, Copy, Default)]
enum IslandSlot {
    #[default]
    Unresolved,
    NoIsland,
    Island(usize),
}

/// Where a list stands on its way from the walker to its island: it counts the work of its walked runs, then tiers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Tier {
    Counting { runs: u32, steps: u64 },
    Hot,
    Cold,
}

impl Default for Tier {
    fn default() -> Self {
        Tier::Counting { runs: 0, steps: 0 }
    }
}

/// Everything kept for one expression list: how it evaluates, the effect it parses to, the credential operands it names.
#[derive(Default)]
struct ExprPlan {
    list: OnceLock<Plan>,
    effect: OnceLock<Option<Arc<Effect>>>,
    credential_operands: OnceLock<Vec<SExpression>>,
    fingerprint: OnceLock<Option<String>>,
    island: Mutex<(u64, IslandSlot)>,
    tier: AtomicU64,
    reads: Mutex<KeptReads>,
}

/// The reads kept per set of callback parameter names.
type KeptReads = Vec<(Vec<Shared<String>>, Option<Arc<super::map_memo::Reads>>)>;

const TIER_HOT: u64 = u64::MAX;
const TIER_COLD: u64 = u64::MAX - 1;

/// A counting tier is `runs << 32 | steps`; its steps stay under the tier budget, so they never reach the two sentinels.
fn tier_bits(tier: Tier) -> u64 {
    match tier {
        Tier::Counting { runs, steps } => (u64::from(runs) << 32) | steps,
        Tier::Hot => TIER_HOT,
        Tier::Cold => TIER_COLD,
    }
}

fn tier_of(bits: u64) -> Tier {
    match bits {
        TIER_HOT => Tier::Hot,
        TIER_COLD => Tier::Cold,
        counting => Tier::Counting { runs: (counting >> 32) as u32, steps: counting & u64::from(u32::MAX) },
    }
}

/// The kept plan of one list, held across the island consult and the evaluation that follows it.
pub(crate) struct Kept(HeldPlan);

impl Kept {
    pub(crate) fn of(memo: &ProgramMemo, items: &Shared<Vec<SExpression>>) -> Self {
        Self(plan_for(memo, items))
    }

    pub(crate) fn plan(&self, items: &[SExpression]) -> Plan {
        plan_in(&self.0, items)
    }

    pub(crate) fn fingerprint(&self, compute: impl FnOnce() -> Option<String>) -> Option<String> {
        self.0.fingerprint.get_or_init(compute).clone()
    }

    pub(crate) fn tier(&self) -> Tier {
        #[cfg(feature = "test-hooks")]
        if super::islands::TIER_AT_ONCE.load(std::sync::atomic::Ordering::Relaxed) {
            return Tier::Hot;
        }
        tier_of(self.0.tier.load(Ordering::Relaxed))
    }

    /// Records one walked run that charged `steps`; the list tiers once its counted work reaches the budget.
    pub(crate) fn record_walk(&self, steps: u64) {
        let Tier::Counting { runs, steps: total } = tier_of(self.0.tier.load(Ordering::Relaxed)) else { return };
        let (runs, total) = (runs.saturating_add(1), total.saturating_add(steps));
        let next = if total < super::islands::TIER_BUDGET {
            Tier::Counting { runs, steps: total }
        } else if total / u64::from(runs) >= super::islands::TIER_BREAK_EVEN {
            Tier::Hot
        } else {
            Tier::Cold
        };
        self.0.tier.store(tier_bits(next), Ordering::Relaxed);
    }

    /// The island index of this list under island table `table`, resolved once per table.
    pub(crate) fn island(&self, table: u64, resolve: impl FnOnce() -> Option<usize>) -> Option<usize> {
        let mut cell = self.0.island.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (held, slot) = *cell;
        if held == table {
            match slot {
                IslandSlot::Island(index) => return Some(index),
                IslandSlot::NoIsland => return None,
                IslandSlot::Unresolved => {}
            }
        }
        let found = resolve();
        *cell = (table, found.map_or(IslandSlot::NoIsland, IslandSlot::Island));
        found
    }
}

/// What the list `items` evaluates as.
pub(crate) fn plan(memo: &ProgramMemo, items: &Shared<Vec<SExpression>>) -> Plan {
    plan_in(&plan_for(memo, items), items)
}

fn plan_in(kept: &ExprPlan, items: &[SExpression]) -> Plan {
    if let Some(found) = kept.list.get() {
        return found.clone();
    }
    let (made, final_verdict) = plan_of(items);
    if final_verdict {
        let _ = kept.list.set(made.clone());
    }
    made
}

/// What the callback body `items` reads under `params`, computed once per list allocation and parameter list.
pub(crate) fn reads_of(
    memo: &ProgramMemo,
    items: &Shared<Vec<SExpression>>,
    params: &[Shared<String>],
    compute: impl FnOnce() -> Option<Arc<super::map_memo::Reads>>,
) -> Option<Arc<super::map_memo::Reads>> {
    let kept = plan_for(memo, items);
    if let Some((_, found)) = kept.reads.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).iter().find(|(key, _)| key.as_slice() == params) {
        return found.clone();
    }
    let made = compute();
    kept.reads.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((params.to_vec(), made.clone()));
    made
}

/// The plan, and whether it is final: a call seen before the operator table loads is planned again later.
fn plan_of(items: &[SExpression]) -> (Plan, bool) {
    if let Some(value) = may_be_literal(items).then(|| list_value(items)).flatten() {
        return (Plan::Literal(value), true);
    }
    let Some(operator) = items.first().and_then(SExpression::as_str).and_then(get_operator) else {
        let named = matches!(items.first(), Some(SExpression::String(_)));
        return (if named { Plan::Unknown } else { Plan::Evaluate }, true);
    };
    if orbital_core_base::language_data::operator_data_if_loaded().is_none() {
        return (Plan::Unloaded, false);
    }
    match declared_signature(&operator).and_then(|signature| signature.arity_breach(&items[1..])) {
        Some(expected) => (Plan::ArityBreach(expected), true),
        None => (Plan::Call(operator), true),
    }
}

/// The value of the list `items` when nothing in it reads a binding or calls an operator other than `list`.
#[cfg(test)]
fn shared(memo: &ProgramMemo, items: &Shared<Vec<SExpression>>) -> Option<Value> {
    match plan(memo, items) {
        Plan::Literal(value) => Some(value),
        _ => None,
    }
}

/// Whether the list's head leaves it a literal: `list`, or a head the evaluator reads as data (not a string, or a
/// string that is no operator, no binding and no namespaced name).
fn may_be_literal(items: &[SExpression]) -> bool {
    match items.first() {
        None => false,
        Some(SExpression::String(head)) => {
            head.as_str() == "list"
                || !(head.starts_with('@')
                    || head.contains('/')
                    || head.as_str() == "concat"
                    || get_operator(head).is_some())
        }
        Some(_) => true,
    }
}

fn list_value(items: &[SExpression]) -> Option<Value> {
    let elements = match items.first() {
        Some(SExpression::String(head)) if head.as_str() == "list" => &items[1..],
        _ => items,
    };
    elements
        .iter()
        .map(literal_value)
        .collect::<Option<Vec<Value>>>()
        .map(Value::array)
}

fn literal_value(expr: &SExpression) -> Option<Value> {
    match expr {
        SExpression::Null => Some(Value::Null),
        SExpression::Bool(b) => Some(Value::Bool(*b)),
        SExpression::Number(n) => Some(orbital_core_base::value::literal_number(*n)),
        SExpression::String(s) if s.starts_with('@') => None,
        SExpression::String(s) => Some(Value::String(s.clone())),
        SExpression::Array(items) if items.is_empty() => Some(Value::array(Vec::new())),
        SExpression::Array(items) => {
            if may_be_literal(items) {
                list_value(items)
            } else {
                None
            }
        }
        SExpression::Object(map) => {
            let mut out = value_map_with_capacity(map.len());
            for (key, value) in map.iter() {
                out.insert(key.clone(), literal_value(value)?);
            }
            Some(Value::object(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept_list(memo: &ProgramMemo, items: &Shared<Vec<SExpression>>) -> Option<Plan> {
        memo.plan_for(items).list.get().cloned()
    }

    fn literal(n: usize) -> Shared<Vec<SExpression>> {
        match orbital_core_base::json_value::from_json_value(&serde_json::json!(["list", { "n": n }])).expect("a list") {
            SExpression::Array(items) => items,
            other => panic!("{other:?}"),
        }
    }

    // Nothing shared is written to find a list's plan: however often one front reads a list, the plan every front
    // shares is counted once for that front, so two slots evaluating one program never write the same word.
    #[test]
    fn a_parallel_worker_keeps_its_front_until_the_plans_are_forgotten() {
        let program = ProgramMemo::new();
        assert!(program.worker_front(0).is_none(), "the program's own memo is read as it is");
        let front = ProgramMemo::front_of(&program);
        let (one, other) = (front.worker_front(3).unwrap(), front.worker_front(0).unwrap());
        assert!(one.worker_front(3).is_none(), "a parallel map inside a parallel map makes no more fronts");
        assert!(Arc::ptr_eq(&one, &front.worker_front(3).unwrap()) && !Arc::ptr_eq(&one, &other));
        front.forget_plans();
        assert!(!Arc::ptr_eq(&one, &front.worker_front(3).unwrap()), "a replaced program leaves no worker its plans");
    }

    #[test]
    fn a_fronts_reads_leave_the_shared_plans_count_alone() {
        let program = ProgramMemo::new();
        let (one, other) = (ProgramMemo::front_of(&program), ProgramMemo::front_of(&program));
        let list = literal(31);
        let first = one.plan_for(&list);
        let counted = Arc::strong_count(&*first);
        let held: Vec<HeldPlan> = (0..100).map(|_| one.plan_for(&list)).collect();
        assert_eq!(Arc::strong_count(&*first), counted, "a read through the front counted on the shared plan");
        assert!(held.iter().all(|plan| Arc::ptr_eq(plan, &first)));
        assert!(Arc::ptr_eq(&*other.plan_for(&list), &*first), "each front answers the program's one plan");
        assert!(program.holds_plan(&list));
    }

    // Control: what is learned of a list through one front (its plan, its kind) is known through the other, and a
    // replaced program's plans are dropped from a front as from the program's memo.
    #[test]
    fn control_what_one_front_learns_every_front_knows() {
        let program = ProgramMemo::new();
        let (one, other) = (ProgramMemo::front_of(&program), ProgramMemo::front_of(&program));
        let list = literal(32);
        assert!(shared(&one, &list).is_some());
        assert!(kept_list(&other, &list).is_some(), "the plan made through one front is made again through the other");
        one.declare_callback_kinds([(list.clone(), ListKind::Int)]);
        assert_eq!(callback_kind(&other, &list), Some(ListKind::Int));
        one.forget_plans();
        assert!(!one.holds_plan(&list));
    }

    #[test]
    fn a_pending_trait_is_never_typed_without_a_background_worker() {
        let (a, b) = (literal(11), literal(12));
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = runs.clone();
        let typed = a.clone();
        let pending = PendingTraitTypes::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            vec![(typed, ListKind::Number)]
        });
        let memo = ProgramMemo::new();
        memo.mark_pending_callbacks([a.clone(), b.clone()], pending);
        for _ in 0..3 {
            assert_eq!(callback_kind(&memo, &a), None);
            assert_eq!(callback_kind(&memo, &b), None);
        }
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    // G-CROSS-1219: lists built per request and dropped after it are kept only up to the memo's slack past the live ones.
    #[test]
    fn a_list_that_reads_a_binding_is_scanned_once() {
        let items = match orbital_core_base::json_value::from_json_value(&serde_json::json!(["list", { "n": 1 }, "@x"])).expect("a list") {
            SExpression::Array(items) => items,
            other => panic!("{other:?}"),
        };
        let memo = ProgramMemo::new();
        assert_eq!(shared(&memo, &items), None);
        if orbital_core_base::language_data::operator_data_if_loaded().is_some() {
            assert!(kept_list(&memo, &items).is_some(), "the verdict is kept with the list");
        } else {
            assert!(kept_list(&memo, &items).is_none(), "a call planned before the operator table loads is not kept");
        }
        assert_eq!(shared(&memo, &items), None, "control: it still answers no value");
    }

    #[test]
    fn a_call_finds_its_operator_once() {
        crate::language_loader::operator_data().expect("the operator table");
        let items = match orbital_core_base::json_value::from_json_value(&serde_json::json!(["+", "@x", 1])).expect("a call") {
            SExpression::Array(items) => items,
            other => panic!("{other:?}"),
        };
        let memo = ProgramMemo::new();
        assert!(matches!(plan(&memo, &items), Plan::Call(OperatorKind::AddOp)));
        assert!(matches!(kept_list(&memo, &items), Some(Plan::Call(_))), "the operator is kept with the call");
        let wrong = match orbital_core_base::json_value::from_json_value(&serde_json::json!(["not", 1, 2, 3])).expect("a call") {
            SExpression::Array(items) => items,
            other => panic!("{other:?}"),
        };
        assert!(matches!(plan(&memo, &wrong), Plan::ArityBreach(..)), "control: a call breaking its arity is refused by the plan");
    }

    #[test]
    fn g_cross_1219_dropped_lists_are_held_only_up_to_a_slack_past_the_live_ones() {
        let memo = ProgramMemo::new();
        let live: Vec<_> = (0..2000).map(literal).collect();
        live.iter().for_each(|items| assert!(shared(&memo, items).is_some()));
        for n in 0..3000 {
            assert!(shared(&memo, &literal(10_000 + n)).is_some());
        }
        let held = memo.held_plans();
        assert!(held <= live.len() + orbital_core_base::value::BY_ALLOCATION_DEAD_SLACK + 1, "held {held} for {} live lists", live.len());
        assert_eq!(shared(&memo, &live[7]), list_value(&live[7]), "control: a live list keeps its value");
        assert!(memo.holds_plan(&live[7]), "control: a live list stays cached");
    }

    #[test]
    fn plans_follow_the_memo_not_the_thread() {
        let items = literal(31);
        let (one, other) = (ProgramMemo::new(), ProgramMemo::new());
        assert!(shared(&one, &items).is_some());
        assert!(one.holds_plan(&items));
        assert!(!other.holds_plan(&items), "control: a second memo on the same thread keeps nothing of the first");
        let moved = Arc::clone(&one);
        let held = std::thread::spawn(move || moved.held_plans()).join().expect("joins");
        assert_eq!(held, 1, "the plan is visible from another thread through the memo");
        one.forget_plans();
        assert_eq!(one.held_plans(), 0);
    }
}
