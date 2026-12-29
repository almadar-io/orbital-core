//! `IoPort`, the one door the kernel's I/O goes through.

use super::*;

/// An ask the host answered `ServiceDeferred`: the operator and its arguments as the kernel dispatched them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeferredCall {
    pub(crate) operator: String,
    pub(crate) args: Vec<Value>,
}

/// Answers an `os/` ask a kernel makes with no journal in flight (a client-role kernel, whose dispatch never awaits its
/// host), given the call site of the effect making it. `None` leaves the ask unanswered: the kernel reports that no host
/// answers it.
pub trait DirectOs: Send + Sync {
    fn ask(&self, request: IoRequest, site: Option<CallSite>) -> Option<IoAnswer>;
}

/// The sealed operators a `drawSeed` reaches: the draws a program makes for its own values, never a cryptographic one.
const SEEDED_DRAWS: [&str; 4] = ["math/random", "math/randomInt", "array/shuffle", "random-bytes"];

/// The one door the kernel's I/O goes through.
pub(crate) struct IoPort {
    shared: Arc<PortShared>,
    /// The step this view of the port asks for; `None` is a view outside any step.
    step: Option<StepHandle>,
    /// The run whose turn asks through this view ([`Self::view_in`]); its scratch holds the call facts of asks made outside
    /// a step and the answerer its drive installed.
    run: Option<Arc<crate::kernel::run_scratch::RunScratch>>,
}

impl std::ops::Deref for IoPort {
    type Target = PortShared;

    fn deref(&self) -> &PortShared {
        &self.shared
    }
}

/// What every view of one port shares: its host handlers and tables.
pub(crate) struct PortShared {
    pub(super) source: Arc<dyn EntitySource>,
    pub(super) service: Option<Arc<dyn ServiceHandler>>,
    pub(super) substrate: Option<Arc<dyn SubstrateHandler>>,
    /// The call facts of an ask made outside any step; a step keeps its own.
    pub(super) outside: Scratch,
    /// What the host's query push-down honours, per entity type; an entity not listed is never sent a query.
    pub(super) query_capabilities: Arc<RwLock<HashMap<String, QueryCapabilities>>>,
    /// What the host's conditional writes honour, per entity type; an entity not listed is never sent `WriteRows`.
    pub(super) write_capabilities: Arc<RwLock<HashMap<String, WriteCapabilities>>>,
    /// How many asks each store driver that states `maxOpen` answers at the same time (EXEC-STORE-4), set at registration.
    max_open: Arc<RwLock<HashMap<String, usize>>>,
    /// Fallback notices already logged, one per (kind, entity, reason).
    pub(super) noticed: Arc<Mutex<HashSet<String>>>,
    /// Per entity, how many commits of this kernel landed (EXEC-STORE-5); a step reads it only through [`IoPort::sealed`].
    pub(super) commit_marks: Arc<Mutex<HashMap<String, u64>>>,
    /// The kernel's configured clock: when set, the time a driver reads (TLS) is this clock's, not a host ask.
    pub(super) clock: Option<crate::config::DispatchClock>,
    /// The stream a guest opened with `drawSeed` draws from (EXEC-CONC-7): `math/random`, `math/randomInt` and
    /// `array/shuffle` take their 32 bytes from it. Every other sealed operator still draws fresh entropy.
    pub(super) draws: Arc<Mutex<Option<rand_chacha::ChaCha20Rng>>>,
    /// `[runtime]` entities live in `memory` and are never a host ask, when the kernel is configured to own them.
    pub(super) runtime_in_kernel: std::sync::atomic::AtomicBool,
    /// No host drives the kernel ([`Self::set_rows_in_kernel`]); with a source that holds rows, the kernel answers its row
    /// asks itself. A fact of the kernel, never of the drive a step runs in, so a step and its replay make the same asks.
    pub(super) rows_in_kernel: std::sync::atomic::AtomicBool,
    /// The kernel is a guest opened with no port host; set once at its creation, constant for its life.
    pub(super) no_port_host: std::sync::atomic::AtomicBool,
    /// Entity -> why its driver could not ensure its declared indexes (EXEC-STORE-6).
    pub(super) index_failures: Arc<RwLock<HashMap<String, String>>>,
    pub(super) runtime_types: Arc<RwLock<HashSet<String>>>,
    pub(super) memory: Arc<crate::entity_source::InMemoryEntityCache>,
    /// `[store: Driver]` bindings: entity type -> the driver orbital that answers its row asks.
    pub(super) store_drivers: Arc<RwLock<HashMap<String, String>>>,
    /// Entity type -> the `[persistent: tbl]` collection it declares; sent to its store driver (EXEC-STORE-4).
    pub(super) collections: Arc<RwLock<HashMap<String, String>>>,
    /// The `@index` paths each entity declares; a driver verb carries them (EXEC-STORE-6).
    pub(super) index_paths: Arc<RwLock<HashMap<String, Vec<orbital_core_base::schema::types::EntityIndex>>>>,
    pub(super) store_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Where a sealed operator's fresh entropy comes from; never journaled.
    pub(super) entropy: Arc<dyn Fn() -> Result<[u8; 32], String> + Send + Sync>,
    /// Whether a keyed ask is scoped to its step's owner when handed to the host ([`Self::host_key`]); a port outside a
    /// kernel hands the host the program's key as it stands.
    pub(super) scoped_keys: bool,
    /// Answers the `os/` asks made with no journal in flight ([`DirectOs`]).
    pub(super) direct_os: Arc<crate::kernel::handle_slot::HandleSlot<dyn DirectOs>>,
    /// The answerer the driving host installed for its drive ([`Self::answer_now`]).
    pub(super) now: Mutex<Option<NowCall>>,
}

/// The answerer a driving host installs: an answer to an ask, or `None` when it cannot answer at once.
pub type NowFn = dyn Fn(&IoRequest) -> Option<IoAnswer> + Send + Sync;

/// Who answers: a host's closure, or the kernel itself ([`IoPort::answer_here`]) with the row check of its registry.
#[derive(Clone)]
pub(crate) enum NowCall {
    Host(Arc<NowFn>),
    Kernel(KernelRowChecks),
}

/// The tables the kernel's own answerer checks the rows it answers against, shared with the kernel's registry.
#[derive(Clone)]
pub(crate) struct KernelRowChecks {
    pub(crate) program: crate::kernel::program_snapshot::ProgramSlot,
    /// The answerer stands for a guest with no host of its own: an ask that would start a guest kernel is refused unprovided, as a native dispatch into it is.
    pub(crate) contained: bool,
}

/// The ledger of a context that steps outside any journal: it names the run whose answerer its row asks reach.
pub(crate) struct RunLedger(pub(crate) Arc<crate::kernel::run_scratch::RunScratch>);

impl std::fmt::Debug for RunLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunLedger")
    }
}

impl StepLedgerRef for RunLedger {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// An answerer installed on a port: a step gives it the asks no journal entry answers, at the ask point, and journals
/// its answers. It is removed, and the one it replaced restored, when dropped.
pub struct AnswerNow<'a> {
    port: &'a IoPort,
    previous: Option<NowCall>,
    slot: NowSlot,
}

/// The call facts an ask is stamped with: its step's, else, outside any step, its run's ([`IoPort::view_in`]), else the
/// port's own.
pub(super) enum ScratchRef<'a> {
    Step(&'a Scratch),
    Run(&'a Arc<crate::kernel::run_scratch::RunScratch>),
}

impl std::ops::Deref for ScratchRef<'_> {
    type Target = Scratch;
    fn deref(&self) -> &Scratch {
        match self {
            ScratchRef::Step(scratch) => scratch,
            ScratchRef::Run(run) => &run.outside,
        }
    }
}

/// Where a port keeps its installed answerer: on the scratch of the run that drives, so a drive's answerer answers only the
/// asks of its own run; on the port itself for a port with no run, outside any kernel.
enum NowSlot {
    Port,
    Run(Arc<crate::kernel::run_scratch::RunScratch>),
}

/// Whether answering `request` cannot start a dispatch on a kernel: rows, `os`, the clock, randomness, secrets and plain
/// service calls. A guest, substrate, agent, `program/*` or any other ask goes down the park path.
fn cannot_enter_a_kernel(request: &IoRequest) -> bool {
    request.is_row_ask()
        || matches!(request, IoRequest::Os { .. } | IoRequest::Clock | IoRequest::Random { .. } | IoRequest::Secret { .. } | IoRequest::CallService { .. })
}

enum Installed {
    /// The ask is not the installed answerer's, or none is installed.
    NotOffered,
    Answered(IoAnswer),
    /// The host's answerer was offered the ask and gave no answer of the kind it calls for.
    Declined,
}

impl Drop for AnswerNow<'_> {
    fn drop(&mut self) {
        let previous = self.previous.take();
        self.port.with_now(&self.slot, |now| *now = previous);
    }
}

impl IoPort {
    pub(crate) fn new(
        source: Arc<dyn EntitySource>,
        service: Option<Arc<dyn ServiceHandler>>,
        substrate: Option<Arc<dyn SubstrateHandler>>,
    ) -> Self {
        Self::of(PortShared {
            source,
            service,
            substrate,
            outside: Scratch::default(),
            query_capabilities: Arc::default(),
            write_capabilities: Arc::default(),
            max_open: Arc::default(),
            noticed: Arc::default(),
            commit_marks: Arc::default(),
            clock: None,
            draws: Arc::default(),
            runtime_in_kernel: std::sync::atomic::AtomicBool::new(false),
            rows_in_kernel: std::sync::atomic::AtomicBool::new(false),
            no_port_host: std::sync::atomic::AtomicBool::new(false),
            index_failures: Arc::default(),
            runtime_types: Arc::default(),
            memory: Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            store_drivers: Arc::default(),
            collections: Arc::default(),
            index_paths: Arc::default(),
            store_seq: Arc::default(),
            entropy: Arc::new(fresh_entropy),
            scoped_keys: false,
            direct_os: Arc::default(),
            now: Mutex::new(None),
        })
    }

    fn of(shared: PortShared) -> Self {
        Self { shared: Arc::new(shared), step: None, run: None }
    }

    /// The port configured while it is still the only view of its tables.
    fn configured(&mut self) -> &mut PortShared {
        Arc::get_mut(&mut self.shared).expect("a port is configured before any view of it is taken")
    }

    /// This port seen from the step `step` names (`None`: from outside any step). A step's asks go through the view of it;
    /// they belong to the run its asker names, else to this view's run.
    pub(crate) fn view(&self, step: Option<StepHandle>) -> IoPort {
        let run = step.as_ref().and_then(Self::run_of).or_else(|| self.run.clone());
        IoPort { shared: Arc::clone(&self.shared), step, run }
    }

    /// The run a step's asks belong to: the run its asker names.
    #[cfg(feature = "std")]
    fn run_of(step: &StepHandle) -> Option<Arc<crate::kernel::run_scratch::RunScratch>> {
        step.asker().context().map(|context| Arc::clone(context.run_scratch()))
    }

    #[cfg(not(feature = "std"))]
    fn run_of(_: &StepHandle) -> Option<Arc<crate::kernel::run_scratch::RunScratch>> {
        None
    }

    /// [`Self::view`] for a turn: the asks made outside a step, and the answerer, are the scratch of the run `run`.
    pub(crate) fn view_in(&self, step: Option<StepHandle>, run: Arc<crate::kernel::run_scratch::RunScratch>) -> IoPort {
        IoPort { shared: Arc::clone(&self.shared), step, run: Some(run) }
    }

    /// The run a step-less context names as its ledger ([`RunLedger`]): the handlers ask through this port's view of it.
    pub(crate) fn run_ledger_of(step: &dyn StepLedgerRef) -> Option<Arc<crate::kernel::run_scratch::RunScratch>> {
        step.as_any().downcast_ref::<RunLedger>().map(|ledger| Arc::clone(&ledger.0))
    }

    /// This port as the context carrying `ledger` sees the host: the run's view for a step-less context, else the
    /// step's; `None` when `ledger` is not of this kernel.
    pub(crate) fn view_for(&self, ledger: &dyn StepLedgerRef) -> Option<IoPort> {
        Some(match Self::run_ledger_of(ledger) {
            Some(run) => self.view_in(None, run),
            None => self.view(Some(Self::step_of(ledger)?)),
        })
    }

    /// The step this view asks for.
    pub(crate) fn step_handle(&self) -> Option<&StepHandle> {
        self.step.as_ref()
    }

    /// The session the step this view asks for works for, and the row of the instance it steps.
    pub(crate) fn works_for(&self) -> Option<(Arc<str>, String)> {
        let step = self.step.as_ref()?;
        let session = step.asker().session().map(Arc::from)?;
        let (_, row) = step.0.scratch.owner.lock().clone()?;
        Some((session, row))
    }

    /// The call facts of the step this view asks for, or of an ask outside any step.
    pub(super) fn scratch(&self) -> ScratchRef<'_> {
        match (&self.step, &self.run) {
            (Some(step), _) => ScratchRef::Step(&step.0.scratch),
            (None, Some(run)) => ScratchRef::Run(run),
            (None, None) => ScratchRef::Step(&self.shared.outside),
        }
    }

    /// The step this view asks for, taken as the type the evaluator carries it as.
    pub(crate) fn step_of(step: &dyn StepLedgerRef) -> Option<StepHandle> {
        step.as_any().downcast_ref::<StepHandle>().cloned()
    }

    /// Answer the `os/` asks made with no journal in flight through `direct`; `None` leaves them unanswered.
    pub(crate) fn set_direct_os(&self, direct: Option<Arc<dyn DirectOs>>) {
        self.direct_os.set(direct);
    }

    /// Keyed asks name the kernel's step in flight to the host.
    pub(crate) fn with_scoped_keys(mut self) -> Self {
        self.configured().scoped_keys = true;
        self
    }

    /// The session of the step this view asks for and the scratch of the run it asks in: the view's own turn run, else the
    /// one minted with the step, so a step recorded on one thread and replayed on another keys its asks alike
    /// (G-ORBITAL-CORE-319, G-ORBITAL-CORE-327). A view with no step
    /// context has the program session and the run it was taken for, if any.
    fn step_context(&self) -> (Option<Arc<str>>, Option<Arc<crate::kernel::run_scratch::RunScratch>>) {
        #[cfg(feature = "std")]
        if let Some(context) = self.step.as_ref().and_then(|step| step.asker().context()) {
            return (context.naming_session(), self.run.clone().or_else(|| Some(Arc::clone(context.run_scratch()))));
        }
        (None, self.run.clone())
    }

    /// The trait and row the step in flight runs a transition of: the step's own stamp, else the run's scratch. The
    /// singleton frame is the empty row: its reserved key holds a NUL a host thread name refuses, and a row id is never
    /// empty (EXEC-STEP-1a), so no row reads as it.
    fn step_site_of(&self, scratch: Option<&crate::kernel::run_scratch::RunScratch>) -> (String, String) {
        let (trait_name, row) = match self.scratch().owner.lock().clone() {
            Some(owner) => owner,
            None => scratch
                .map(|scratch| {
                    (
                        scratch.step_site.read().as_ref().map(|(name, _)| name.clone()).unwrap_or_default(),
                        scratch.step_frame.read().clone().unwrap_or_default(),
                    )
                })
                .unwrap_or_default(),
        };
        let row = if row == crate::process_result::RUNTIME_SINGLETON { String::new() } else { row };
        (trait_name, row)
    }

    /// The key a keyed ask of the step in flight carries to the host ([`host_call_key`]); a port outside a kernel hands
    /// the host the program's key as it stands.
    pub(crate) fn host_key(&self, key: &str) -> String {
        if !self.scoped_keys {
            return key.to_string();
        }
        let (session, run) = self.step_context();
        let (trait_name, row) = self.step_site_of(run.as_deref());
        host_call_key(session.as_deref(), &trait_name, &row, key)
    }

    /// [`Self::host_key`] for a turn: the session and run it names, never the thread's.
    pub(crate) fn host_key_in(&self, session: Option<&str>, run: &crate::kernel::run_scratch::RunScratch, key: &str) -> String {
        let (trait_name, row) = self.step_site_of(Some(run));
        host_call_key(session, &trait_name, &row, key)
    }

    /// The owner the step in flight runs for, in `session` and `run`, scoped as [`Self::host_key`] scopes its keys.
    #[cfg(feature = "wire-drivers")]
    pub(crate) fn step_owner_in(&self, session: Option<&str>, run: &crate::kernel::run_scratch::RunScratch) -> Option<OwnerLabel> {
        let (trait_name, row) = self.step_site_of(Some(run));
        if trait_name.is_empty() {
            return None;
        }
        Some(OwnerLabel { session: session.map(Arc::from), trait_name, row })
    }

    /// The configured clock's time in epoch milliseconds, when the kernel has one ([`Self::clock`] reads it first).
    #[cfg(feature = "wire-drivers")]
    pub(crate) fn configured_now(&self) -> Option<i64> {
        self.clock.as_ref().map(|clock| clock() as i64)
    }

    /// Whether this view asks for a resumable step, so its asks are journaled.
    pub(crate) fn in_step(&self) -> bool {
        self.step.is_some()
    }

    /// The ledger of the step this view asks for; `None` outside any step.
    fn ledger(&self) -> Option<MutexGuard<'_, StepLedger>> {
        self.step.as_ref().map(StepHandle::ledger)
    }

    /// An `os/` operation on a socket the kernel owns, journaled as the program asked it. With no answer yet it is the
    /// step's one pending request, marked as a socket call: the dispatch hands it to the socket's connection actor and
    /// journals the actor's answer, so the replayed step reads it and never reaches the socket again.
    #[cfg(feature = "wire-drivers")]
    pub(crate) fn socket_os(
        &self,
        op: OsOp,
        args: &[Value],
        key: Option<&str>,
        principal: Option<&str>,
        orbital: Option<&str>,
        owner: Option<OwnerLabel>,
    ) -> Result<Value, OsError> {
        let request = IoRequest::Os {
            op,
            args: args.to_vec(),
            key: key.map(str::to_string),
            site: self.os_site(op, key),
            principal: principal.map(str::to_string),
            orbital: orbital.map(str::to_string),
        };
        let answer = match self.ask(|| request.clone()) {
            Asked::Answer(answer) => answer,
            Asked::Withheld => {
                if let Some(mut ledger) = self.ledger() {
                    if ledger.diverged.is_none() && ledger.pending.len() == 1 && ledger.pending[0] == request {
                        ledger.socket_call = Some(SocketCall { owner });
                    }
                }
                return Err(OsError::new(OsErrorKind::Io, self.withheld_error()));
            }
        };
        match answer {
            IoAnswer::Os(out) => out
                .map(Secret::into_inner)
                .and_then(|answer| orbital_core_base::os::answer_with_declared_bytes(op, answer)),
            IoAnswer::ServiceDeferred => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Deferred);
                *self.scratch().deferred_call.lock() = Some(DeferredCall { operator: op.name().to_string(), args: args.to_vec() });
                Ok(Value::Null)
            }
            IoAnswer::ServiceCancelled => {
                *self.scratch().verdict.lock() = Some(CallVerdict::Cancelled);
                Err(OsError::new(OsErrorKind::Closed, CALL_CANCELLED))
            }
            _ => Err(OsError::new(OsErrorKind::Io, self.withheld_error())),
        }
    }

    /// This port draws a sealed operator's entropy from `entropy`.
    #[cfg(test)]
    pub(crate) fn with_entropy(mut self, entropy: impl Fn() -> Result<[u8; 32], String> + Send + Sync + 'static) -> Self {
        self.configured().entropy = Arc::new(entropy);
        self
    }

    /// From here on the draw operators of this port's kernel take their bytes from the stream `seed` starts.
    pub(crate) fn seed_draws(&self, seed: [u8; 32]) {
        *self.draws.lock() = Some(rand_chacha::rand_core::SeedableRng::from_seed(seed));
    }

    /// Whether a `drawSeed` started this port's draw stream.
    pub(crate) fn draws_seeded(&self) -> bool {
        self.draws.lock().is_some()
    }

    /// Run the sealed operator `op` over `args`: `compute` gets fresh entropy that is never journaled, and the journal
    /// records the output it returns. A replay answers from the recorded output without running `compute`, and the same
    /// step run twice outside a replay draws different entropy.
    pub(crate) fn sealed(&self, op: &str, args: &[Value], compute: &mut dyn FnMut([u8; 32]) -> Value) -> Result<Value, String> {
        let request = IoRequest::Sealed { op: op.to_string(), args: args.to_vec() };
        let in_step = {
            let mut slot = self.ledger();
            match slot.as_deref_mut() {
                None => false,
                Some(ledger) => {
                    if let Some(diverged) = &ledger.diverged {
                        return Err(diverged.to_string());
                    }
                    let next = (0..ledger.journal.len()).find(|i| !ledger.claimed.has(*i));
                    match next {
                        Some(i) => {
                            let recorded = &ledger.journal[i];
                            if let (true, IoAnswer::Sealed(out)) = (recorded.request == request, &recorded.answer) {
                                let out = out.clone();
                                ledger.claimed.claim(i);
                                return out;
                            }
                            let diverged = ResumeError::Diverged {
                                recorded: Box::new(recorded.request.clone()),
                                got: Box::new(request),
                            };
                            let message = diverged.to_string();
                            ledger.diverged = Some(diverged);
                            return Err(message);
                        }
                        None if ledger.blocked => return Err(AWAITING_HOST.to_string()),
                        None => true,
                    }
                }
            }
        };
        let seeded = match (SEEDED_DRAWS.contains(&op), self.draws.lock().as_mut()) {
            (true, Some(stream)) => {
                let mut bytes = [0u8; 32];
                rand_chacha::rand_core::RngCore::fill_bytes(stream, &mut bytes);
                Some(bytes)
            }
            _ => None,
        };
        let entropy = match seeded {
            Some(bytes) => bytes,
            None => (self.entropy)()?,
        };
        let output = compute(entropy);
        if in_step {
            if let Some(ledger) = self.ledger().as_deref_mut() {
                ledger.journal.push(Exchange::new(request, IoAnswer::Sealed(Ok(output.clone()))));
                let at = ledger.journal.len() - 1;
                ledger.claimed.claim(at);
            }
        }
        Ok(output)
    }

    /// The ask that sends the driver of `entity_type` its declared `indexes` and stored `fields`; `None` when unbound.
    pub(crate) fn store_ensure(
        &self,
        entity_type: &str,
        indexes: Vec<orbital_core_base::schema::types::EntityIndex>,
        fields: Vec<crate::store_driver::StoredColumn>,
    ) -> Option<StoreAsk> {
        let driver = self.store_drivers.read().get(entity_type).cloned()?;
        Some(StoreAsk {
            driver,
            key: self.next_store_key(),
            request: IoRequest::ListRows { entity_type: entity_type.to_string(), collection: self.store_of(entity_type), limit: None },
            ensure: Some(EnsureIndexes { entity_type: entity_type.to_string(), indexes, fields }),
        })
    }

    /// Record (or clear) why the indexes of `entity_type` could not be ensured: its row asks fail with it.
    pub(crate) fn set_index_failure(&self, entity_type: &str, failure: Option<String>) {
        let mut failures = self.index_failures.write();
        match failure {
            Some(message) => failures.insert(entity_type.to_string(), message),
            None => failures.remove(entity_type),
        };
    }

    pub(crate) fn has_index_failure(&self, entity_type: &str) -> bool {
        self.index_failures.read().contains_key(entity_type)
    }

    pub(crate) fn next_store_key(&self) -> String {
        format!("store-{}", self.store_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    /// `entity_type` declares `store: <driver>`: its row asks are answered by that driver orbital.
    pub(crate) fn bind_store(&self, entity_type: &str, driver: &str) {
        self.store_drivers.write().insert(entity_type.to_string(), driver.to_string());
    }

    /// A store-bound entity's rows exist only in its driver, reached on the resumable path.
    /// In a host-less guest's step no host provides the driver, so it fails as a dispatch's unprovided ask does.
    pub(super) fn store_off_path(&self, entity_type: &str) -> String {
        if self.no_port_host.load(std::sync::atomic::Ordering::Relaxed) {
            return super::io_port_calls::NO_PORT_HOST.to_string();
        }
        let driver = self.store_drivers.read().get(entity_type).cloned().unwrap_or_default();
        format!("entity {entity_type} is bound to store driver {driver}: its rows are answered only on the resumable path (EXEC-STORE-4)")
    }

    /// The `@index` paths `entity_type` declares, empty when none.
    pub(crate) fn index_paths_of(&self, entity_type: &str) -> Vec<orbital_core_base::schema::types::EntityIndex> {
        self.index_paths.read().get(entity_type).cloned().unwrap_or_default()
    }

    /// The collection `entity_type` declares, when it declares one.
    pub(crate) fn collection_of(&self, entity_type: &str) -> Option<String> {
        self.collections.read().get(entity_type).cloned()
    }

    /// The store `entity_type`'s rows live in, which every row ask names: its declared collection, else its name. The
    /// kernel decides it once here; a host keys its storage by it (P-058 W19b-4).
    pub(crate) fn store_of(&self, entity_type: &str) -> String {
        self.collection_of(entity_type).unwrap_or_else(|| entity_type.to_string())
    }

    /// [`Self::store_of`] for each of `entity_types`.
    pub(crate) fn stores_of<'a>(&self, entity_types: impl IntoIterator<Item = &'a str>) -> std::collections::BTreeMap<String, String> {
        entity_types.into_iter().map(|entity| (entity.to_string(), self.store_of(entity))).collect()
    }

    /// [`Self::store_of`] for each entity `batch` writes.
    pub(crate) fn stores_of_batch(&self, batch: &RowWriteBatch) -> std::collections::BTreeMap<String, String> {
        self.stores_of(batch.ops.iter().map(RowWriteOp::entity_type))
    }

    /// `entity_type`'s host store applies only rows the kernel decided, by compare-and-commit (EXEC-STORE-5).
    pub(super) fn commits(&self, entity_type: &str) -> bool {
        self.write_capabilities.read().get(entity_type).and_then(|c| c.commit_rows) == Some(true)
    }

    /// `data` for a create on a store-bound or committing entity: a row naming no id is minted a UUID v4 drawn from the
    /// host's journaled randomness, so ids stay unique across restarts of a persistent store and a deleted row's id is
    /// not given out again (EXEC-STEP-8, create versus upsert). A replay keeps the id its journaled create already
    /// carries, or re-reads the journaled draw.
    pub(super) fn with_minted_id<'d>(&self, entity_type: &str, data: &'d Value) -> Result<std::borrow::Cow<'d, Value>, String> {
        let Value::Object(fields) = data else {
            return Ok(std::borrow::Cow::Borrowed(data));
        };
        if !(self.commits(entity_type) || (self.store_bound(entity_type) && self.in_step()))
            || fields.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty())
        {
            return Ok(std::borrow::Cow::Borrowed(data));
        }
        let id = match self.journaled_mint(entity_type, fields) {
            Some(id) => id,
            None => uuid_v4(&self.random(16)?)?,
        };
        let mut fields = fields.clone();
        fields.insert("id".into(), Value::string(id));
        Ok(std::borrow::Cow::Owned(Value::Object(fields)))
    }

    /// The id the next unclaimed journal entry already minted for this very create, when it is one.
    fn journaled_mint(&self, entity_type: &str, fields: &orbital_core_base::value::ValueMap) -> Option<String> {
        let slot = self.ledger()?;
        let ledger = &*slot;
        let next = (0..ledger.journal.len()).find(|i| !ledger.claimed.has(*i))?;
        let IoRequest::WriteRows { batch, .. } = &ledger.journal[next].request else {
            return None;
        };
        let [RowWriteOp::Create { entity_type: recorded, data: Value::Object(row) }] = batch.ops.as_slice() else {
            return None;
        };
        let id = row.get("id").and_then(Value::as_str)?;
        let bare = |map: &orbital_core_base::value::ValueMap| {
            map.iter().filter(|(name, _)| name.as_str() != "id").map(|(n, v)| (n.clone(), v.clone())).collect::<Vec<_>>()
        };
        (recorded == entity_type && bare(row) == bare(fields)).then(|| id.to_string())
    }

    /// Whether `orbital` is the driver orbital of any `[store: Driver]` binding.
    pub(crate) fn is_store_driver(&self, orbital: &str) -> bool {
        self.store_drivers.read().values().any(|driver| driver == orbital)
    }

    pub(crate) fn store_bound(&self, entity_type: &str) -> bool {
        self.store_drivers.read().contains_key(entity_type)
    }

    /// The driver orbital that answers `request`; a batch is answered by one only when every op is bound to it.
    pub(super) fn store_driver_for(&self, request: &IoRequest) -> Option<String> {
        let drivers = self.store_drivers.read();
        match request {
            IoRequest::ReadRow { entity_type, .. }
            | IoRequest::ListRows { entity_type, .. }
            | IoRequest::QueryRows { entity_type, .. } => drivers.get(entity_type).cloned(),
            IoRequest::WriteRows { batch, .. } => {
                let mut ops = batch.ops.iter().map(|op| drivers.get(op.entity_type()));
                let first = ops.next()??;
                ops.all(|d| d == Some(first)).then(|| first.clone())
            }
            _ => None,
        }
    }

    /// A single write on a store-bound or committing entity: ONE conditional op, so a missing row fails on every
    /// store (EXEC-STEP-8, EXEC-STORE-5). `None` when the entity is neither.
    pub(super) fn bound_single_write(
        &self,
        entity_type: &str,
        op: impl FnOnce() -> RowWriteOp,
    ) -> Option<Result<RowWriteOutcome, String>> {
        if !self.store_bound(entity_type) {
            if self.at_hand() || !self.commits(entity_type) {
                return None;
            }
            let batch = RowWriteBatch { ops: vec![op()], on_failure: RowWriteFailureMode::Stop };
            return Some(self.commit_writes(&batch).and_then(|mut o| o.pop().ok_or_else(|| "the kernel answered a write with no outcome".to_string())));
        }
        if !self.in_step() {
            return Some(Err(self.store_off_path(entity_type)));
        }
        let batch = RowWriteBatch { ops: vec![op()], on_failure: RowWriteFailureMode::Stop };
        let collections = self.stores_of_batch(&batch);
        Some(match self.ask(|| IoRequest::WriteRows { batch, collections }) {
            Asked::Answer(IoAnswer::Wrote(outcomes)) => {
                self.forget_reads(entity_type);
                outcomes.and_then(|mut o| o.pop().ok_or_else(|| "the store driver answered a write with no outcome".to_string()))
            }
            Asked::Answer(_) | Asked::Withheld => Err(self.withheld_error()),
        })
    }

    /// Serve the rows of `[runtime]` entities from the kernel's own memory instead of asking the host.
    pub(crate) fn with_runtime_rows(self, in_kernel: bool) -> Self {
        self.serve_runtime_rows(in_kernel);
        self
    }

    /// [`Self::with_runtime_rows`] for a port already built: a host that answers this kernel's I/O through its completion
    /// sink turns it on whenever it attaches, whatever order the schema was registered in.
    pub(crate) fn serve_runtime_rows(&self, in_kernel: bool) {
        self.runtime_in_kernel.store(in_kernel, std::sync::atomic::Ordering::Relaxed);
    }

    /// `entity_type` is a `[runtime]` entity: its rows live in the kernel when the kernel owns them.
    pub(crate) fn claim_runtime(&self, entity_type: &str) {
        self.runtime_types.write().insert(entity_type.to_string());
    }

    pub(super) fn local(&self, entity_type: &str) -> bool {
        self.runtime_in_kernel.load(std::sync::atomic::Ordering::Relaxed) && self.runtime_types.read().contains(entity_type)
    }

    /// Where the rows of `entity_type` are read and written when no resumable step is in flight.
    pub(super) fn source_for(&self, entity_type: &str) -> &dyn EntitySource {
        if self.local(entity_type) {
            &*self.memory
        } else {
            self.source.as_ref()
        }
    }

    /// The entity a row request addresses, when it is one a kernel-owned `[runtime]` entity answers itself.
    pub(super) fn local_entity<'r>(&self, request: &'r IoRequest) -> Option<&'r str> {
        if let IoRequest::WriteRows { batch, .. } = request {
            let first = batch.ops.first()?.entity_type();
            return batch.ops.iter().all(|op| self.local(op.entity_type())).then_some(first);
        }
        let entity = match request {
            IoRequest::ReadRow { entity_type, .. }
            | IoRequest::ListRows { entity_type, .. }
            | IoRequest::QueryRows { entity_type, .. }
            | IoRequest::CreateRow { entity_type, .. }
            | IoRequest::WriteRow { entity_type, .. }
            | IoRequest::DeleteRow { entity_type, .. } => entity_type.as_str(),
            _ => return None,
        };
        self.local(entity).then_some(entity)
    }

    /// This port reads time from `clock`, the kernel's configured dispatch clock (`KernelConfig.clock`).
    pub(crate) fn with_clock(mut self, clock: Option<crate::config::DispatchClock>) -> Self {
        self.configured().clock = clock;
        self
    }

    /// `None` removes what was declared.
    pub(crate) fn set_query_capabilities(
        &self,
        entity_type: &str,
        capabilities: impl Into<Option<QueryCapabilities>>,
    ) {
        let mut declared = self.query_capabilities.write();
        match capabilities.into() {
            Some(capabilities) => declared.insert(entity_type.to_string(), capabilities),
            None => declared.remove(entity_type),
        };
    }

    /// `None` removes what was declared.
    pub(crate) fn set_write_capabilities(
        &self,
        entity_type: &str,
        capabilities: impl Into<Option<WriteCapabilities>>,
    ) {
        let mut declared = self.write_capabilities.write();
        match capabilities.into() {
            Some(capabilities) => declared.insert(entity_type.to_string(), capabilities),
            None => declared.remove(entity_type),
        };
    }

    /// `None`: `driver` states no bound.
    pub(crate) fn set_max_open(&self, driver: &str, most: Option<usize>) {
        let mut declared = self.max_open.write();
        match most {
            Some(most) => declared.insert(driver.to_string(), most),
            None => declared.remove(driver),
        };
    }

    pub(crate) fn max_open_of(&self, driver: &str) -> Option<usize> {
        self.max_open.read().get(driver).copied()
    }

    /// The stores `request` writes whose driver declares it writes them one at a time (`serialWrites`); none for a read.
    pub(crate) fn serial_stores_of(&self, request: &IoRequest) -> Vec<Box<str>> {
        let IoRequest::WriteRows { collections, .. } = request else { return Vec::new() };
        let declared = self.write_capabilities.read();
        collections.iter().filter(|(entity, _)| declared.get(&***entity).is_some_and(|write| write.serial_writes == Some(true))).map(|(_, store)| Box::from(store.as_str())).collect()
    }

    pub(crate) fn unbind_store(&self, entity_type: &str) {
        self.store_drivers.write().remove(entity_type);
        self.set_index_failure(entity_type, None);
    }

    /// What the host declared its query push-down honours for `entity_type`, when it declared anything.
    pub(crate) fn query_capabilities_of(&self, entity_type: &str) -> Option<QueryCapabilities> {
        self.query_capabilities.read().get(entity_type).cloned()
    }

    /// One warn per (kind, entity, reason) per port.
    pub(super) fn notice(&self, kind: &str, entity_type: &str, reason: &str, detail: &str) {
        if let (_, Some(run)) = self.step_context() {
            run.cost.notice(kind);
        }
        if self
            .noticed
            .lock()
            .insert(format!("{kind}\u{1f}{entity_type}\u{1f}{reason}"))
        {
            tracing::warn!(
                target: orbital_core_base::logging::ns::RUNTIME_FETCH,
                entity = %entity_type,
                reason = %reason,
                detail = %detail,
                "{}",
                kind
            );
        }
    }

    /// Install `answer` for the steps this port's views run, until the guard drops: a port with no run answers here.
    #[cfg(test)]
    pub(crate) fn answer_now(&self, answer: Arc<NowFn>) -> AnswerNow<'_> {
        self.install_now(self.now_slot(), NowCall::Host(answer))
    }

    /// Install `answer` on the scratch of `run`: the asks of the views [`Self::view_in`] gave that run's turns.
    pub(crate) fn answer_now_in(&self, run: Arc<crate::kernel::run_scratch::RunScratch>, answer: Arc<NowFn>) -> AnswerNow<'_> {
        self.install_now(NowSlot::Run(run), NowCall::Host(answer))
    }

    /// Install the kernel's own answerer ([`Self::answer_here`]) on the scratch of `run`, until the guard drops. Every
    /// answer passes the row check of `checks`, as a resumed reply does.
    pub(crate) fn answer_kernel_in(&self, run: Arc<crate::kernel::run_scratch::RunScratch>, checks: KernelRowChecks) -> AnswerNow<'_> {
        self.install_now(NowSlot::Run(run), NowCall::Kernel(checks))
    }

    fn install_now(&self, slot: NowSlot, call: NowCall) -> AnswerNow<'_> {
        let previous = self.with_now(&slot, |now| now.replace(call));
        AnswerNow { port: self, previous, slot }
    }

    fn now_slot(&self) -> NowSlot {
        match &self.run {
            Some(run) => NowSlot::Run(Arc::clone(run)),
            None => NowSlot::Port,
        }
    }

    fn with_now<R>(&self, slot: &NowSlot, f: impl FnOnce(&mut Option<NowCall>) -> R) -> R {
        match slot {
            NowSlot::Port => f(&mut self.now.lock()),
            NowSlot::Run(scratch) => f(&mut scratch.answerer.lock()),
        }
    }

    /// Whether the kernel's own answerer is installed: it answers from the port's source, so the source's own query and
    /// batch writes are used where the host declared no capabilities.
    pub(crate) fn kernel_answers(&self) -> bool {
        self.rows_in_kernel.load(std::sync::atomic::Ordering::Relaxed) && self.source.holds_rows()
    }

    pub(crate) fn no_port_host(&self) -> bool {
        self.no_port_host.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set_no_port_host(&self) {
        self.no_port_host.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn set_rows_in_kernel(&self, in_kernel: bool) {
        self.rows_in_kernel.store(in_kernel, std::sync::atomic::Ordering::Relaxed);
    }

    /// The ledger a step-less context of the run `run` names, when a host-less guest's own answerer stands on that run
    /// (`kernel/step`): its row reads then reach that answerer, as a native dispatch's parked asks do.
    pub(crate) fn run_ledger(&self, run: &Arc<crate::kernel::run_scratch::RunScratch>) -> Option<Arc<dyn StepLedgerRef>> {
        self.view_in(None, Arc::clone(run)).contained().then(|| Arc::new(RunLedger(Arc::clone(run))) as Arc<dyn StepLedgerRef>)
    }

    fn now_installed(&self) -> bool {
        self.with_now(&self.now_slot(), |now| now.is_some())
    }

    /// What the installed answerer makes of `request`. The answerer is out of the port while it answers, so the I/O it
    /// makes goes to the host handlers.
    fn answer_installed(&self, request: &IoRequest) -> Installed {
        if !cannot_enter_a_kernel(request) || self.local_entity(request).is_some() {
            return Installed::NotOffered;
        }
        let slot = self.now_slot();
        let Some(installed) = self.with_now(&slot, Option::take) else {
            return Installed::NotOffered;
        };
        let answered = match &installed {
            NowCall::Host(call) => call(request),
            // A host's port asks are its host's, never the kernel's answerer's (EXEC-BOUND); an `os/` ask the kernel's
            // own direct answerer takes (a held `gpu/` ask) is the one exception.
            NowCall::Kernel(_) if matches!(request, IoRequest::CallService { .. }) && self.service.as_ref().is_some_and(|service| service.answered_by_host()) => None,
            NowCall::Kernel(_) if super::hosts::is_port_ask(request) => match request {
                IoRequest::Os { .. } => {
                    let direct = self.direct_os.get();
                    direct.and_then(|direct| direct.ask(request.clone(), self.scratch().site.lock().clone()))
                }
                _ => None,
            },
            NowCall::Kernel(checks) => {
                let program = Arc::clone(&checks.program.read());
                let check = crate::kernel::row_intake::RowCheck { program: &program };
                Some(check.checked_answer(request, self.answer_here(request)))
            }
        };
        let unanswered = match &installed {
            NowCall::Host(_) => Installed::Declined,
            NowCall::Kernel(_) => Installed::NotOffered,
        };
        self.with_now(&slot, |now| *now = Some(installed));
        match answered.filter(|answer| answer.answers(request)) {
            Some(answer) => Installed::Answered(answer),
            None => unanswered,
        }
    }

    /// The answer of a guest with no host to a parked ask: it answers what its own port holds without a host (its rows of
    /// entities no store driver binds, checked as `kernel/step`'s contained answerer checks them, its configured clock and
    /// its `direct_os`); every other ask is unprovided.
    pub(crate) fn answer_hostless(&self, request: &IoRequest, checks: &KernelRowChecks) -> IoAnswer {
        // Held by the port itself, no host needed.
        if matches!(request, IoRequest::Clock | IoRequest::Os { .. }) {
            return self.answer_here(request);
        }
        if !request.is_row_ask() || self.store_driver_for(request).is_some() {
            return super::hosts::unprovided_answer(request);
        }
        let program = Arc::clone(&checks.program.read());
        crate::kernel::row_intake::RowCheck { program: &program }.checked_answer(request, self.answer_here(request))
    }

    /// The installed answerer is a host-less guest's own.
    fn contained(&self) -> bool {
        self.with_now(&self.now_slot(), |now| matches!(now, Some(NowCall::Kernel(checks)) if checks.contained))
    }

    /// Whether a row ask is the port's own to answer from its source: this view asks for no step and no answerer is
    /// installed.
    pub(super) fn at_hand(&self) -> bool {
        !self.in_step() && !self.now_installed()
    }

    /// Stamp the trait and row whose transition the step `step` runs while its effects run; `None` clears it.
    pub(crate) fn stamp_step_owner(step: &dyn orbital_core_eval::evaluator::context::StepLedgerRef, owner: Option<(&str, &str)>) {
        if let Some(step) = Self::step_of(step) {
            *step.0.scratch.owner.lock() = owner.map(|(trait_name, row)| (trait_name.to_string(), row.to_string()));
        }
    }

    /// Stamp the fetch group of the effect about to run (EXEC-QUEUE-8a); `None` for an effect outside any group.
    pub(crate) fn set_fetch_group(&self, group: Option<(usize, usize)>) {
        *self.scratch().fetch_group.lock() = group;
    }

    /// Stamp `site` on the `call-service` made while it is set.
    pub(crate) fn set_call_site(&self, site: Option<CallSite>) {
        let scratch = self.scratch();
        *scratch.site.lock() = site;
        *scratch.verdict.lock() = None;
        *scratch.substrate_key.lock() = None;
    }

    /// Stamp `site` and `key` on the substrate op run while they are set.
    pub(crate) fn set_substrate_call(&self, site: Option<CallSite>, key: Option<String>) {
        let scratch = self.scratch();
        *scratch.site.lock() = site;
        *scratch.verdict.lock() = None;
        *scratch.substrate_key.lock() = key;
    }

    /// A keyed substrate op with a declared route: the key and site its ask carries, else neither.
    pub(super) fn substrate_site(&self) -> (Option<String>, Option<CallSite>) {
        let key = self.scratch().substrate_key.lock().clone();
        let site = self.scratch().site.lock().clone().filter(|site| {
            site.emit.success.is_some() || site.emit.failure.is_some() || site.emit.on_message.is_some()
        });
        match (key, site) {
            (Some(key), Some(site)) => (Some(self.host_key(&key)), Some(site)),
            _ => (None, None),
        }
    }

    /// Whether the host deferred the call in hand: its answer arrives later, as the call site's keyed completion.
    pub(crate) fn call_deferred(&self) -> bool {
        *self.scratch().verdict.lock() == Some(CallVerdict::Deferred)
    }

    /// How the host settled the last `call-service`, when not by a result or an error.
    pub(crate) fn take_call_verdict(&self) -> Option<CallVerdict> {
        self.scratch().verdict.lock().take()
    }

    /// The ask the host deferred (operator and evaluated arguments), once.
    pub(crate) fn take_deferred_call(&self) -> Option<DeferredCall> {
        self.scratch().deferred_call.lock().take()
    }

    pub(crate) fn has_service(&self) -> bool {
        self.service.is_some()
    }

    pub(crate) fn has_substrate(&self) -> bool {
        self.substrate.is_some()
    }

    /// What the substrate host keeps outside this kernel (EXEC-COST-2).
    pub(crate) fn substrate_held(&self) -> u64 {
        self.substrate.as_ref().map_or(0, |substrate| substrate.held_bytes())
    }

    /// Whether the step this view asks for has asked for I/O it has no answer for yet, or
    /// diverged from its record: the step's result is garbage and must be rolled back.
    pub(crate) fn suspended(&self) -> bool {
        self.ledger().is_some_and(|l| !l.pending.is_empty() || !l.store_asks.is_empty() || l.diverged.is_some())
    }

    /// How many journal entries, in order from the first, the step this view asks for has claimed; 0 outside a step.
    pub(crate) fn claimed_prefix(&self) -> usize {
        self.ledger().map_or(0, |ledger| ledger.claimed.prefix)
    }

    /// The error of an ask the step could not have answered: the divergence from the journal when the replay asked
    /// differently than it recorded, else [`AWAITING_HOST`].
    pub(crate) fn withheld_error(&self) -> String {
        self.ledger()
            .and_then(|l| l.diverged.as_ref().map(ToString::to_string))
            .unwrap_or_else(|| AWAITING_HOST.to_string())
    }

    /// Whether the step this view asks for is waiting on host or store answers, and has not diverged from its record.
    pub(crate) fn awaiting_host(&self) -> bool {
        self.ledger().is_some_and(|l| l.diverged.is_none() && (!l.pending.is_empty() || !l.store_asks.is_empty()))
    }

    /// Run `step` with `journal` as the answers its I/O is served from. The step gets the view of this port that names
    /// its own ledger: what it asks through the view is journaled into the step, what it asks any other way is not.
    /// `reads` are the rows the dispatch has already read, which the step reads without asking; every ask carries `asker`.
    pub(crate) fn run_step_as<R>(
        &self,
        journal: Vec<Exchange>,
        reads: Reads,
        asker: Asker,
        step: impl FnOnce(&IoPort) -> R,
    ) -> (R, StepEnd) {
        let handle = StepHandle::mint(journal, reads, asker);
        let result = step(&self.view(Some(handle.clone())));
        (result, handle.finish())
    }

    /// Who the step this view asks for works for; outside a step, the program session.
    pub(super) fn asker(&self) -> Asker {
        self.step.as_ref().map(|step| step.asker().clone()).unwrap_or_default()
    }

    /// The row the dispatch already read from the host, when the step this view asks for may answer from it.
    pub(super) fn read_before(&self, entity_type: &str, id: &str) -> Option<Option<Arc<Value>>> {
        let ledger = self.ledger()?;
        if ledger.blocked || ledger.diverged.is_some() {
            return None;
        }
        ledger.reads.lookup(entity_type, id)
    }

    /// Whether a read of `entity_type`'s row `id` asked now is answered by what this step read or journaled before,
    /// not by its store now: a remembered read, or a journaled ask the replayed step has yet to claim.
    pub(crate) fn rereads(&self, entity_type: &str, id: &str) -> bool {
        if self.at_hand() {
            return false;
        }
        // A blocked or diverged step's read is withheld, so its store answers nothing now either.
        self.ledger().is_some_and(|ledger| {
            ledger.blocked || ledger.diverged.is_some() || ledger.reads.lookup(entity_type, id).is_some() || !ledger.claimed.covers(ledger.journal.len())
        })
    }

    pub(super) fn remember_read(&self, entity_type: &str, id: &str, row: Option<Arc<Value>>) {
        if self.local(entity_type) {
            return;
        }
        if let Some(mut ledger) = self.ledger() {
            ledger.reads.remember(entity_type, id, row);
        }
    }

    /// Whether the step's latest ask got no answer: nothing was asked of the store that the step heard back.
    pub(crate) fn ask_withheld(&self) -> bool {
        self.ledger().is_some_and(|ledger| ledger.last_ask == LastAsk::Withheld)
    }

    /// Whether the step's latest ask was answered to an earlier run of this step too.
    pub(crate) fn answered_again(&self) -> bool {
        self.ledger().is_some_and(|ledger| ledger.last_ask == LastAsk::Again)
    }

    /// The rows the dispatch has read so far, for a unit of it that another process steps.
    pub(crate) fn lent_reads(&self) -> Reads {
        self.ledger().map(|ledger| ledger.reads.clone()).unwrap_or_default()
    }

    /// The rows the dispatch has read, as the unit they were lent to left them: what it wrote is forgotten here too, and a
    /// replay of this step starts from them.
    pub(crate) fn take_back_reads(&self, reads: Reads) {
        if let Some(mut ledger) = self.ledger() {
            ledger.reads_at_start = reads.clone();
            ledger.reads = reads;
        }
    }

    /// The kernel wrote `entity_type`: what the dispatch read of it is no longer what the host holds.
    pub(crate) fn forget_reads(&self, entity_type: &str) {
        if let Some(mut ledger) = self.ledger() {
            ledger.reads.forget(entity_type);
        }
    }

    /// Serve `request` from the journal, or record it. A keyed `call-service` is matched to its recorded
    /// answer by key and, with no answer yet, is recorded as one more pending request while the call
    /// returns the deferred value, so the step goes on and a later keyed call is asked in the same step.
    /// Every other ask is matched to the first unclaimed journal entry and, with no answer yet, is answered at the
    /// ask point by the answerer the driver installed ([`Self::answer_now`]) and journaled while the step goes on, or
    /// else is the step's one pending request; any further ask of that kind is withheld unrecorded.
    pub(super) fn ask(&self, request: impl FnOnce() -> IoRequest) -> Asked {
        let Some(step) = &self.step else {
            return Asked::Answer(self.answer_outside_a_step(&request()));
        };
        let mut slot = step.ledger();
        let ledger = &mut *slot;
        let group = *self.scratch().fetch_group.lock();
        let in_group = ledger.blocked && group.is_some() && ledger.group == group;
        ledger.last_ask = LastAsk::Answered;
        if ledger.diverged.is_some() || (ledger.blocked && !in_group && ledger.claimed.covers(ledger.journal.len())) {
            ledger.last_ask = LastAsk::Withheld;
            return Asked::Withheld;
        }
        let request = request();
        if let Some(answer) = self.index_failure_answer(&request) {
            return Asked::Answer(answer);
        }
        let keyed = match &request {
            IoRequest::CallService { key: Some(key), .. } => Some(key.clone()),
            _ => None,
        };
        if let Some(key) = &keyed {
            if !ledger.keys.insert(key.clone()) {
                return Asked::Answer(IoAnswer::Service(Err(format!(
                    "call-service key '{key}' is already used by another call in this step"
                ))));
            }
        }
        let store_driver = self.store_driver_for(&request);
        let claimed = &ledger.claimed;
        let at = ledger.journal.iter().enumerate().position(|(i, recorded)| {
            !claimed.has(i)
                && match &keyed {
                    Some(key) => matches!(
                        &recorded.request,
                        IoRequest::CallService { key: Some(recorded_key), .. } if recorded_key == key
                    ),
                    None => !recorded.ahead || recorded.request == request,
                }
        });
        let joins = in_group && is_row_read(&request) && self.local_entity(&request).is_none();
        let joins_host = joins && store_driver.is_none() && ledger.store_asks.is_empty();
        let joins_store = joins && ledger.pending.is_empty();
        if let Some(driver) = store_driver.filter(|_| at.is_none() && (!ledger.blocked || joins_store)) {
            if !ledger.blocked {
                ledger.group = group;
            }
            ledger.store_asks.push(StoreAsk { driver, key: self.next_store_key(), request, ensure: None });
            ledger.blocked = true;
            ledger.last_ask = LastAsk::Withheld;
            return Asked::Withheld;
        }
        if at.is_none()
            && keyed.is_none()
            && !ledger.blocked
            && ledger.pending.is_empty()
            && ledger.store_asks.is_empty()
            && self.local_entity(&request).is_none()
            && self.now_installed()
        {
            drop(slot);
            let answered = self.answer_installed(&request);
            slot = step.ledger();
            match answered {
                Installed::Answered(answer) => {
                    let ledger = &mut *slot;
                    if ledger.journal.capacity() == 0 {
                        ledger.journal.reserve_exact(2);
                    }
                    ledger.journal.push(Exchange::new(request, answer.clone()));
                    let at = ledger.journal.len() - 1;
                    ledger.claimed.claim(at);
                    return Asked::Answer(answer);
                }
                // A step parks what was not answered at once.
                Installed::NotOffered | Installed::Declined => {}
            }
        }
        let ledger = &mut *slot;
        match at {
            Some(i) => {
                let recorded = &ledger.journal[i];
                if recorded.request == request {
                    let answer = recorded.answer.clone();
                    if recorded.replayed {
                        ledger.last_ask = LastAsk::Again;
                    }
                    ledger.claimed.claim(i);
                    Asked::Answer(answer)
                } else {
                    ledger.diverged = Some(ResumeError::Diverged {
                        recorded: Box::new(recorded.request.clone()),
                        got: Box::new(request),
                    });
                    ledger.last_ask = LastAsk::Withheld;
                    Asked::Withheld
                }
            }
            None if !ledger.blocked && self.local_entity(&request).is_some() => {
                let answer = self.answer_local(&request);
                ledger.journal.push(Exchange::new(request, answer.clone()));
                let at = ledger.journal.len() - 1;
                ledger.claimed.claim(at);
                Asked::Answer(answer)
            }
            None if keyed.is_some() && !ledger.blocked => {
                ledger.pending.push(request);
                Asked::Answer(IoAnswer::ServiceDeferred)
            }
            None => {
                if ledger.pending.is_empty() && !ledger.blocked {
                    ledger.pending.push(request);
                    ledger.group = group;
                } else if joins_host {
                    ledger.pending.push(request);
                }
                ledger.blocked = true;
                ledger.last_ask = LastAsk::Withheld;
                Asked::Withheld
            }
        }
    }

    /// The kernel's own answer to a row ask on an entity it holds itself.
    fn answer_local(&self, request: &IoRequest) -> IoAnswer {
        BlockingHost { source: &*self.memory, service: None, substrate: None }.answer(request)
    }

    /// The failed answer of a row ask on an entity whose declared indexes the driver could not ensure.
    pub(super) fn index_failure_answer(&self, request: &IoRequest) -> Option<IoAnswer> {
        let failures = self.index_failures.read();
        if failures.is_empty() {
            return None;
        }
        let message = failures.get(request_entity(request)?)?;
        crate::store_driver::failed_answer(request, message.clone())
    }

    /// The failed answer of a row ask on a store-bound entity asked off the resumable path.
    fn store_bound_failure(&self, request: &IoRequest) -> Option<IoAnswer> {
        let entity = request_entity(request).filter(|entity| self.store_bound(entity))?;
        crate::store_driver::failed_answer(request, self.store_off_path(entity))
    }

    /// An ask with no step in flight is answered in place: by the answerer installed on the port when it is offered the
    /// ask (unprovided when it declines), else by the port's own source, service, substrate and `os` answerer; a row ask
    /// on a store-bound entity fails.
    fn answer_outside_a_step(&self, request: &IoRequest) -> IoAnswer {
        if let Some(answer) = self.store_bound_failure(request) {
            return answer;
        }
        match self.answer_installed(request) {
            Installed::Answered(answer) => answer,
            Installed::Declined => super::hosts::unprovided_answer(request),
            Installed::NotOffered => self.answer_here(request),
        }
    }

    /// The kernel's own answer to `request`: its source for rows, its service and substrate handlers, its `os` answerer,
    /// its clock; every other ask is [`BlockingHost::answer_at`]'s, so a kernel and a blocking host answer one way. What a
    /// dispatch started by a host that serves no asks of its own is answered with.
    pub(crate) fn answer_here(&self, request: &IoRequest) -> IoAnswer {
        if let Some(answer) = self.store_bound_failure(request) {
            return answer;
        }
        let own = |source: &dyn EntitySource| {
            BlockingHost { source, service: self.service.clone(), substrate: self.substrate.as_deref() }.answer_at(self.clock.as_ref(), request)
        };
        match request {
            row if row.is_row_ask() => match request_entity(row) {
                Some(entity) => own(self.source_for(entity)),
                None => own(self.source.as_ref()),
            },
            IoRequest::Os { .. } => {
                let direct = self.direct_os.get();
                direct
                    .and_then(|direct| direct.ask(request.clone(), self.scratch().site.lock().clone()))
                    .unwrap_or_else(|| IoAnswer::Os(Err(OsError::new(OsErrorKind::Unsupported, super::hosts::unprovided(request).message))))
            }
            _ => own(self.source.as_ref()),
        }
    }

    /// Take the keyed `call-service` this step has recorded as pending out of the step, so it is never sent.
    /// `false` when the step has no such pending call (or can no longer trust its own state); the cancel is
    /// then an ask of its own.
    pub(super) fn withdraw_pending_call(&self, key: &str) -> bool {
        let Some(mut ledger) = self.ledger() else {
            return false;
        };
        if ledger.blocked || ledger.diverged.is_some() {
            return false;
        }
        let Some(at) = ledger.pending.iter().position(|pending| {
            matches!(pending, IoRequest::CallService { key: Some(pending_key), .. } if pending_key == key)
        }) else {
            return false;
        };
        ledger.pending.remove(at);
        true
    }
}

/// A UUID v4 string from exactly 16 random bytes.
fn uuid_v4(raw: &[u8]) -> Result<String, String> {
    let mut bytes: [u8; 16] = raw
        .try_into()
        .map_err(|_| format!("the host answered {} random bytes for an id, asked for 16", raw.len()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = orbital_core_base::codec::hex(&bytes);
    Ok(format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped_port() -> IoPort {
        IoPort::new(Arc::new(HostAnswered), None, None).with_scoped_keys()
    }

    fn scheduler_run() -> Arc<crate::kernel::run_scratch::RunScratch> {
        let run = Arc::new(crate::kernel::run_scratch::RunScratch::default());
        *run.step_site.write() = Some(("Worker".to_string(), false));
        run
    }

    fn step() -> StepHandle {
        StepHandle::mint(Vec::new(), Reads::default(), Asker::default())
    }

    #[test]
    fn a_keyed_os_ask_on_a_scheduler_place_keys_alike_through_the_thread_and_the_explicit_run() {
        let port = scoped_port();
        let run = scheduler_run();
        let view = port.view_in(Some(step()), Arc::clone(&run));
        assert_eq!(view.host_key("list"), view.host_key_in(None, &run, "list"));
        assert_eq!(view.host_key_in(None, &run, "list"), host_call_key(None, "Worker", "", "list"));
    }

    #[test]
    fn control_a_view_with_no_run_has_no_site_to_key_on() {
        let port = scoped_port();
        let view = port.view(Some(step()));
        assert_eq!(view.host_key("list"), host_call_key(None, "", "", "list"));
    }

    #[test]
    fn control_a_step_with_an_owner_stamp_keys_alike_through_both() {
        let port = scoped_port();
        let run = scheduler_run();
        let step = step();
        IoPort::stamp_step_owner(&step, Some(("Owner", "r1")));
        let view = port.view(Some(step));
        assert_eq!(view.host_key("list"), view.host_key_in(None, &run, "list"));
        assert_eq!(view.host_key("list"), host_call_key(None, "Owner", "r1", "list"));
    }
}

/// A store read a fetch makes, the only ask that joins a fetch group's round.
fn is_row_read(request: &IoRequest) -> bool {
    matches!(request, IoRequest::ReadRow { .. } | IoRequest::ListRows { .. } | IoRequest::QueryRows { .. })
}
