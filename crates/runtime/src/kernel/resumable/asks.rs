//! What a dispatch asks the host and how the host answers: requests, routes, call sites and answers.

use super::*;
use orbital_core_base::os_grants::OsGrants;

/// The guest session kernel a guest ask runs in. It is live state in the asking process, so it rides beside the ask and
/// is never serialized: a wire host receives the ask without it and can only refuse it. Two asks naming the same
/// session are equal whatever kernel they carry.
#[derive(Clone, Default)]
pub struct GuestKernel(pub Option<crate::kernel::GuestSession>);

impl std::fmt::Debug for GuestKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "GuestKernel(live)" } else { "GuestKernel(detached)" })
    }
}

impl PartialEq for GuestKernel {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// A guest's work the host runs once, off the asking dispatch when keyed (EXEC-CONC-7): a `program/open { path }` reads,
/// builds, registers and mounts the guest; a `kernel/submit` commit steps it. Like [`GuestKernel`] it is live state that rides beside
/// the ask and is never serialized; two asks are equal whatever work they carry.
pub type GuestWorkFn = Box<dyn FnOnce() -> Result<Value, crate::effects::executor::SubstrateFailure> + Send>;

/// Guest work that answers through `done` once the guest's own dispatch lands, holding no thread while it runs
/// (G-ORBITAL-CORE-366).
pub type GuestWorkLaterFn = Box<dyn FnOnce(crate::kernel::guest_hosting::GuestLegDone) + Send>;

/// [`GuestWorkLaterFn`] told the answer it runs under, so what it posts is admitted beside the turn that waits on it.
pub type GuestWorkAskedFn = Box<dyn FnOnce(&crate::kernel::Answering, crate::kernel::guest_hosting::GuestLegDone) + Send>;

enum GuestWorkForm {
    Now(GuestWorkFn),
    Later(GuestWorkLaterFn),
    Asked(GuestWorkAskedFn),
    Own(crate::kernel::dispatch_run::OwnStart),
}

/// Works [`GuestWorkOnce::start_all`] started: their answers, in the works' order.
pub(crate) struct StartedWorks<T> {
    #[cfg(feature = "std")]
    lineage: Arc<crate::kernel::mount_barrier::MountLineage>,
    answers: Vec<Arc<orbital_core_base::sync::Mutex<Option<T>>>>,
}

impl<T: Send + 'static> StartedWorks<T> {
    /// Serve `kernel`'s schedulers from a host's thread until every work has answered.
    pub(crate) fn serve(self, kernel: &crate::kernel::RuntimeKernel, unanswered: impl Fn(Option<&crate::kernel::KernelError>) -> T) -> Vec<T> {
        #[cfg(feature = "std")]
        let diverged = kernel.await_lineage(&self.lineage, crate::kernel::mount_barrier::Until::Settled).err();
        #[cfg(not(feature = "std"))]
        let diverged: Option<crate::kernel::KernelError> = {
            let _ = kernel;
            None
        };
        self.answers
            .iter()
            .map(|answer| answer.lock().take().unwrap_or_else(|| unanswered(diverged.as_ref())))
            .collect()
    }
}

#[derive(Clone, Default)]
pub struct GuestWorkOnce(Arc<orbital_core_base::sync::Mutex<Option<GuestWorkForm>>>);

impl GuestWorkOnce {
    pub fn of(work: GuestWorkFn) -> Self {
        Self(Arc::new(orbital_core_base::sync::Mutex::new(Some(GuestWorkForm::Now(work)))))
    }

    pub fn later(work: GuestWorkLaterFn) -> Self {
        Self(Arc::new(orbital_core_base::sync::Mutex::new(Some(GuestWorkForm::Later(work)))))
    }

    pub fn asked(work: GuestWorkAskedFn) -> Self {
        Self(Arc::new(orbital_core_base::sync::Mutex::new(Some(GuestWorkForm::Asked(work)))))
    }

    /// Work the asking process runs on its own turns; only the dispatch drive starts it.
    pub(crate) fn own(start: crate::kernel::dispatch_run::OwnStart) -> Self {
        Self(Arc::new(orbital_core_base::sync::Mutex::new(Some(GuestWorkForm::Own(start)))))
    }

    /// The start of asker-turn work, taken once; `None` for any other form.
    pub(crate) fn take_own(&self) -> Option<crate::kernel::dispatch_run::OwnStart> {
        let mut held = self.0.lock();
        match held.take() {
            Some(GuestWorkForm::Own(start)) => Some(start),
            other => {
                *held = other;
                None
            }
        }
    }

    /// Whether the work answers through a callback: a parked turn's answerer starts it and does not wait.
    pub fn answers_later(&self) -> bool {
        matches!(*self.0.lock(), Some(GuestWorkForm::Later(_) | GuestWorkForm::Asked(_)))
    }

    /// Start the work, answering through `done`; a second start (a replayed ask) is refused, never repeated.
    pub fn start(&self, done: crate::kernel::guest_hosting::GuestLegDone) {
        self.start_asked(&crate::kernel::Answering::outside(), done)
    }

    /// [`Self::start`] under the answer `asked`.
    pub(crate) fn start_asked(&self, asked: &crate::kernel::Answering, done: crate::kernel::guest_hosting::GuestLegDone) {
        let taken = self.0.lock().take();
        match taken {
            Some(GuestWorkForm::Now(work)) => done(work()),
            Some(GuestWorkForm::Later(work)) => work(done),
            Some(GuestWorkForm::Asked(work)) => work(asked, done),
            Some(GuestWorkForm::Own(_)) => done(Err(Self::asker_only())),
            None => done(Err(Self::ran())),
        }
    }

    /// Run work that answers when called: a host that answers the ask in place. Work that answers later is refused.
    pub fn run(&self) -> Result<Value, crate::effects::executor::SubstrateFailure> {
        let taken = self.0.lock().take();
        match taken {
            Some(GuestWorkForm::Now(work)) => work(),
            Some(GuestWorkForm::Later(_) | GuestWorkForm::Asked(_)) => Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, "this guest work answers later; a sync answerer cannot run it")),
            Some(GuestWorkForm::Own(_)) => Err(Self::asker_only()),
            None => Err(Self::ran()),
        }
    }

    /// Start each work and serve `kernel`'s schedulers from a host's thread until all have answered, in order.
    pub(crate) fn start_and_serve<W, T: Send + 'static>(kernel: &crate::kernel::RuntimeKernel, works: &[W], start: impl Fn(&W, Box<dyn FnOnce(T) + Send>), unanswered: impl Fn(Option<&crate::kernel::KernelError>) -> T) -> Vec<T> {
        if works.is_empty() {
            return Vec::new();
        }
        Self::start_all(works, start).serve(kernel, unanswered)
    }

    /// Start each work and wait for none: an asker whose process the works may post to serves them once its ask is answered.
    pub(crate) fn start_all<W, T: Send + 'static>(works: &[W], start: impl Fn(&W, Box<dyn FnOnce(T) + Send>)) -> StartedWorks<T> {
        #[cfg(feature = "std")]
        let lineage = Arc::new(crate::kernel::mount_barrier::MountLineage::default());
        let answers = works
            .iter()
            .map(|work| {
                let answer = Arc::new(orbital_core_base::sync::Mutex::new(None));
                let landed = Arc::clone(&answer);
                #[cfg(feature = "std")]
                let ticket = lineage.ticket();
                start(work, Box::new(move |answered| {
                    *landed.lock() = Some(answered);
                    #[cfg(feature = "std")]
                    drop(ticket);
                }));
                answer
            })
            .collect();
        StartedWorks {
            #[cfg(feature = "std")]
            lineage,
            answers,
        }
    }

    pub(crate) fn unanswered() -> crate::effects::executor::SubstrateFailure {
        crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, "the guest work ended without an answer")
    }

    fn asker_only() -> crate::effects::executor::SubstrateFailure {
        crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, "this work runs on the asking process's turns; only the dispatch drive starts it")
    }

    fn ran() -> crate::effects::executor::SubstrateFailure {
        crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, "this guest work already ran")
    }
}

impl std::fmt::Debug for GuestWorkOnce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GuestWorkOnce")
    }
}

impl PartialEq for GuestWorkOnce {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// Where an ask that is later work lands its answer.
pub type LaterDone = Box<dyn FnOnce(IoAnswer) + Send>;

/// Whether an unkeyed `os/` call of `op` may wait on I/O for as long as its peer likes. Whether an fd is a file or a
/// pipe lives only in the host's table, so the op alone decides.
fn reads_later(op: OsOp) -> bool {
    use OsOp::*;
    match op {
        Read | Recv | Recvfrom | StdinRead | Send | Wait => true,
        ReadFile | WriteFile | AppendFile | Open | Close | Write | Seek | Truncate | Fsync | Copy | Rename | Remove
        | Link | Symlink | Readlink | WatchFiles | Mkdir | Rmdir | ListDir | Glob | Mktemp | Realpath | Cwd | Chdir
        | Stat | Lstat | Access | Exists | Chmod | Chown | Utimes | Spawn | Kill | Pid | Ppid | CurrentExe
        | WatchProcess | WatchSignal | Getenv | Setenv | Unsetenv | Environ | WatchEnv | StdoutWrite | StderrWrite
        | Isatty | TtySize | TcpConnect | TcpListen | TlsUpgrade | UdpBind | Sendto | DnsResolve | Shutdown
        | WatchPort | Fetch | ClockMonotonic | Uid | Gid | Username | GroupOf | WatchCron | CpuUsage | MemoryInfo
        | ProcessList | Uptime | LoadAvg | Hostname | Uname | DiskUsage | Mounts | DiskIo | NetworkInterfaces
        | NetworkStats | NetworkConnected | DefaultGateway | BatteryStatus | AcPower | ThermalZones | Notify | Speak
        | BrightnessGet | BrightnessSet | VolumeGet | VolumeSet | VolumeMute | Suspend | Hibernate | MmioRead
        | MmioWrite | IrqWait | IrqAck | KvGet | KvPut | KvDelete | KvScan | KvBatch | MemSubmit | AudioDecode
        | KernelSubmit | ProcSubmit | SchedSubmit | ClockSubmit | FfiCall | GpuDeviceOpen | GpuDeviceClose
        | GpuBufferCreate | GpuTextureCreate | GpuSamplerCreate | GpuQueryCreate | GpuShaderCreate
        | GpuPipelineCreate | GpuBindGroupCreate | GpuSubmit | GpuRelease => false,
    }
}

/// Names one request of one dispatch; an answer carries the id of the request it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(pub(super) u64);

impl RequestId {
    pub fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

/// `program/dispatch { reply: { events, match, timeoutMs } }` into a guest (EXEC-CONC-7): the dispatch answers once the guest
/// emits one of `events` whose payload's `field` equals `value`, the same field of the dispatched payload, or fails after
/// `timeout_ms`. An outcome the guest reaches in a later completion (a sign-in after a key fetch) is waited for this way.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestReply {
    pub events: Vec<String>,
    pub field: String,
    pub value: Value,
    pub timeout_ms: u64,
}

/// The I/O the kernel needs the host to do. The kernel applies row policy, filters and paging itself
/// around these, so a host answers plain storage reads and writes. A credential value is a [`Secret`], which never
/// prints (an `HttpRequest` redacts its own credentials).
#[derive(Clone, PartialEq, Debug)]
pub enum IoRequest {
    ReadRow {
        entity_type: String,
        /// The store the row lives in: its entity's declared collection, else its name. The kernel decides it, a host keys
        /// its storage by it and never by the entity (P-058 W19b-4).
        collection: String,
        id: String,
    },
    ListRows {
        entity_type: String,
        /// The store the row lives in: its entity's declared collection, else its name. The kernel decides it, a host keys
        /// its storage by it and never by the entity (P-058 W19b-4).
        collection: String,
        /// At most this many rows, in the store's own order, when the asker needs no more; absent, every row. Only `store/sample` sets it, and its rows
        /// are read raw: they are not checked against the declaration on arrival, the kernel judges them afterwards.
        limit: Option<usize>,
    },
    /// A query the host runs where the data lives: only the page (or its ids) crosses. Sent only to a host
    /// that declared capabilities covering `query`.
    QueryRows {
        entity_type: String,
        /// The store the row lives in: its entity's declared collection, else its name. The kernel decides it, a host keys
        /// its storage by it and never by the entity (P-058 W19b-4).
        collection: String,
        query: RowQuery,
        project: RowProjection,
    },
    /// Conditional writes the host runs in one step: `batch.on_failure` is `atomic` (a `persist batch`) or
    /// `stop` (a run of plain persists). Sent only to a host that declared write capabilities covering it.
    WriteRows {
        batch: RowWriteBatch,
        /// Each entity the batch writes, to the store its rows live in, decided by the kernel (P-058 W19b-4).
        collections: std::collections::BTreeMap<String, String>,
    },
    /// Rows the kernel decided, committed together only if every one still equals the version read
    /// (EXEC-STORE-5). Sent only to a host that declared `commitRows`.
    CommitRows {
        rows: Vec<RowCommit>,
        /// Each entity the commit writes, to the store its rows live in, decided by the kernel (P-058 W19b-4).
        collections: std::collections::BTreeMap<String, String>,
    },
    CreateRow {
        entity_type: String,
        /// The store the row lives in: its entity's declared collection, else its name. The kernel decides it, a host keys
        /// its storage by it and never by the entity (P-058 W19b-4).
        collection: String,
        data: Value,
    },
    WriteRow {
        entity_type: String,
        /// The store the row lives in: its entity's declared collection, else its name. The kernel decides it, a host keys
        /// its storage by it and never by the entity (P-058 W19b-4).
        collection: String,
        id: String,
        data: Value,
    },
    DeleteRow {
        entity_type: String,
        /// The store the row lives in: its entity's declared collection, else its name. The kernel decides it, a host keys
        /// its storage by it and never by the entity (P-058 W19b-4).
        collection: String,
        id: String,
    },
    CallService {
        service: String,
        method: String,
        args: Value,
        key: Option<String>,
        caller: Option<ServiceCaller>,
        /// A keyless call's record, named by its ask: [`host_call_key`] with no program key.
        record: Option<String>,
        /// Where the call is made from; `None` for a call outside a transition's effects.
        site: Option<CallSite>,
    },
    CancelCall {
        key: String,
    },
    /// One substrate or program op. A keyed op with a declared route sets `key` and `site`: the host may then answer
    /// [`IoAnswer::ServiceDeferred`] and deliver its outcome later as a dispatch of its own (R-a).
    Substrate {
        op: String,
        args: Vec<Value>,
        key: Option<String>,
        site: Option<CallSite>,
        /// Who the asking step works for: a host that answers by stepping the kernel again steps as it.
        asker: Asker,
    },
    /// A `program/dispatch` into the guest session `guest` that the host runs (EXEC-CONC-7): `event` with `payload` (a copy)
    /// to each of `targets` in the session `kernel`, its asks answered by a host holding only `grants`. Keyed, the host runs
    /// it on a thread of its own and answers [`IoAnswer::ServiceDeferred`], the outcome arriving as the call site's keyed
    /// completion event (EXEC-CONC-3); unkeyed, it answers the outcome in place. With `leg`, the request options of a
    /// split guest's viewer kernel, the guest's host answers `payload` as a served events request instead (EXEC-CONC-7).
    Guest {
        guest: String,
        kernel: Box<GuestKernel>,
        targets: Vec<String>,
        event: String,
        payload: Value,
        /// `options.entityId`: the keyed row each target's delivery steps (EXEC-STEP-1a); `None` steps its default row.
        row: Option<String>,
        grants: Box<OsGrants>,
        leg: Option<Value>,
        key: Option<String>,
        site: Option<CallSite>,
        /// `options.reply`: the dispatch answers once the guest emits one of these events for the same request.
        reply: Option<GuestReply>,
    },
    /// The guest work `op` asks for (`program/open { path }`, `kernel/submit`): the host runs `work` and answers what it
    /// answers; keyed with a declared route it runs off the dispatch and settles through the call site's routes, so the
    /// asker's turn never waits on the guest (G-ORBITAL-CORE-371).
    GuestWork {
        op: &'static str,
        work: GuestWorkOnce,
        key: Option<String>,
        site: Option<CallSite>,
        /// `program/dispatch { reply }` on a kernel-run dispatch; in-process only, no wire form.
        reply: Option<GuestReply>,
    },
    /// The page facts a `browser/page-facts` asks for, in read order.
    PageFacts {
        fields: Vec<PageFactField>,
    },
    /// A `browser/prompt`: the on-device model answers with JSON text satisfying the JSON Schema text `schema`.
    /// `key` lets `cancel-call` abort the ask in flight.
    Prompt {
        text: String,
        schema: String,
        key: Option<String>,
    },
    /// A `browser/embed`: the on-device embedder answers one vector per text, in order.
    Embed {
        texts: Vec<String>,
        key: Option<String>,
    },
    /// One raw ask of a `browser/tab-*` effect: the host performs a tab or page operation and answers its JSON
    /// reply. `key` lets `cancel-call` abort the ask in flight.
    Tab {
        ask: TabAsk,
        key: Option<String>,
    },
    /// A credential by name. `principal` is the dispatch's `@user` id for a user-scoped credential
    /// (set by the kernel, never by the program); `None` is the app-wide credential.
    Secret {
        name: String,
        principal: Option<String>,
    },
    /// Keep a derived secret in the host's store.
    SecretSet {
        name: String,
        value: Secret<String>,
        ttl_ms: u64,
        principal: Option<String>,
    },
    /// Replace the credential `name` the host holds with `value`, durably (a rotated refresh token).
    SecretRotate {
        name: String,
        value: Secret<String>,
        principal: Option<String>,
    },
    /// `bytes` of CSPRNG output, journaled so a replay sees the same bytes.
    Random {
        bytes: u32,
    },
    /// The dispatch's wall clock in epoch milliseconds, journaled so a replay sees the same instant.
    Clock,
    /// A cryptographic operator that draws entropy of its own (`rsa/sign` blinding, the `ecdh/p256-ephemeral` scalar).
    /// The kernel answers it itself and never sends it to a host: the entropy is drawn fresh and is never journaled.
    /// `args` are the operator's operands (a credential name, public values), never a secret value; the answer is the
    /// operator's output, which a replay returns without running the operator again.
    Sealed {
        op: String,
        args: Vec<Value>,
    },
    /// One `os/<op>` effect. A streaming op sets `site`: the host dispatches each event to its route, then
    /// answers [`IoAnswer::Os`] with the final reply. `key` lets `cancel-call` abort the ask in flight.
    Os {
        op: OsOp,
        args: Vec<Value>,
        key: Option<String>,
        site: Option<CallSite>,
        /// The signed-in viewer's id, set by the kernel from the dispatch's `@user`, for a `scope: "user"` credential segment.
        principal: Option<String>,
        /// The orbital whose trait made the ask: the one whose `osGrants` (plus the app's) the answerer checks.
        orbital: Option<String>,
    },
    /// Whether the host holds a value for the credential `name` (for `principal` when set).
    CredentialStatus {
        name: String,
        principal: Option<String>,
    },
    /// Drop the credential `name` the host holds (for `principal` when set).
    CredentialForget {
        name: String,
        principal: Option<String>,
    },
    /// Exchange an OAuth code at the grant's token endpoint and keep the result under its credential name. The code and
    /// verifier are [`Secret`]s, so the journaled ask never shows them.
    CredentialConnect {
        grant: Box<crate::credential_admin::CredentialGrant>,
    },
    /// The credential store's state: whether it can encrypt (a master key is present) and the service and name of every
    /// stored row, never a value. Answered `None` by a host that holds no store.
    CredentialStoreList,
    /// The last four characters of each of `names` the host's own environment holds, never a value.
    CredentialEnvTails {
        names: Vec<String>,
    },
    /// The stored value of credential `name`, from the store only (no environment fallthrough).
    CredentialStoreRead {
        name: String,
    },
    /// Encrypt `value` into the store as credential `name` of `service`, replacing any row of that name.
    CredentialStoreWrite {
        service: String,
        name: String,
        value: Secret<String>,
    },
    /// Delete the stored row of credential `name`; whether one existed.
    CredentialStoreRemove {
        name: String,
    },
    /// Re-encrypt every stored row under the current master key.
    CredentialStoreRotate,
    /// The host's integrations mode flag; answered `None` by a host that keeps none.
    CredentialModeRead,
    /// Switch the host's integrations mode flag to `mock` or `real`; the host may refuse.
    CredentialModeWrite {
        mode: String,
    },
    /// An `emit` whose declared listener runs in another deployment unit (EXEC-QUEUE-9). `site` is the emitting
    /// trait's call site; `key` lets `cancel-call` withdraw the ask.
    Deliver {
        envelope: Envelope,
        key: Option<String>,
        site: CallSite,
    },
}

impl IoRequest {
    /// The `WriteRows` ask for `batch`, each entity it writes named to the store `store` gives.
    pub fn write_rows_in(batch: RowWriteBatch, store: impl Fn(&str) -> String) -> Self {
        let collections = batch.ops.iter().map(|op| (op.entity_type().to_string(), store(op.entity_type()))).collect();
        Self::WriteRows { batch, collections }
    }

    /// The `CommitRows` ask for `rows`, each entity it writes named to the store `store` gives.
    pub fn commit_rows_in(rows: Vec<RowCommit>, store: impl Fn(&str) -> String) -> Self {
        let collections = rows.iter().map(|row| (row.entity_type.clone(), store(&row.entity_type))).collect();
        Self::CommitRows { rows, collections }
    }
}

impl IoRequest {
    /// Whether this ask reads or writes stored rows.
    pub(crate) fn is_row_ask(&self) -> bool {
        match self {
            IoRequest::ReadRow { .. }
            | IoRequest::ListRows { .. }
            | IoRequest::QueryRows { .. }
            | IoRequest::WriteRows { .. }
            | IoRequest::CommitRows { .. }
            | IoRequest::CreateRow { .. }
            | IoRequest::WriteRow { .. }
            | IoRequest::DeleteRow { .. } => true,
            IoRequest::CallService { .. }
            | IoRequest::CancelCall { .. }
            | IoRequest::Substrate { .. }
            | IoRequest::Guest { .. }
            | IoRequest::GuestWork { .. }
            | IoRequest::PageFacts { .. }
            | IoRequest::Prompt { .. }
            | IoRequest::Embed { .. }
            | IoRequest::Tab { .. }
            | IoRequest::Secret { .. }
            | IoRequest::SecretSet { .. }
            | IoRequest::SecretRotate { .. }
            | IoRequest::Random { .. }
            | IoRequest::Clock
            | IoRequest::Sealed { .. }
            | IoRequest::Os { .. }
            | IoRequest::CredentialStatus { .. }
            | IoRequest::CredentialForget { .. }
            | IoRequest::CredentialConnect { .. }
            | IoRequest::CredentialStoreList
            | IoRequest::CredentialEnvTails { .. }
            | IoRequest::CredentialStoreRead { .. }
            | IoRequest::CredentialStoreWrite { .. }
            | IoRequest::CredentialStoreRemove { .. }
            | IoRequest::CredentialStoreRotate
            | IoRequest::CredentialModeRead
            | IoRequest::CredentialModeWrite { .. }
            | IoRequest::Deliver { .. } => false,
        }
    }

    /// The unkeyed guest work this ask carries when it answers through a callback: a parked turn's answerer starts it and
    /// waits on no thread for it (G-ORBITAL-CORE-366).
    pub fn later_guest_work(&self) -> Option<&GuestWorkOnce> {
        match self {
            IoRequest::GuestWork { work, key: None, .. } if work.answers_later() => Some(work),
            _ => None,
        }
    }

    /// Whether this ask is work a parked turn starts and waits on no thread for, rather than one its host answers.
    pub(crate) fn is_later_work(&self) -> bool {
        match self {
            IoRequest::Guest { key: None, .. } => true,
            IoRequest::Os { op, key: None, .. } => reads_later(*op),
            _ => self.later_guest_work().is_some(),
        }
    }

    /// Start a later ask under `asked`, answering through `done`: an `os/` read through `os`, the asking scope's own
    /// starter, anything else as guest work.
    pub fn start_later_work(&self, asked: &crate::kernel::Answering, done: LaterDone, os: impl FnOnce(&IoRequest, LaterDone)) {
        match self {
            IoRequest::Os { .. } => os(self, done),
            _ => self.start_guest_work(asked, done),
        }
    }

    /// Start this ask's later guest work (see [`Self::is_later_work`]).
    pub(crate) fn start_guest_work(&self, asked: &crate::kernel::Answering, done: LaterDone) {
        let done: crate::kernel::guest_hosting::GuestLegDone = Box::new(move |answered| done(IoAnswer::Substrate(answered)));
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let IoRequest::Guest { key: None, .. } = self {
            return crate::native_host::run_guest_later(asked, self, done);
        }
        match self.later_guest_work() {
            Some(work) => work.start_asked(asked, done),
            None => done(Err(super::hosts::unprovided(self).substrate_failure())),
        }
    }

    /// Whether answering this ask never waits on I/O: a keyed ask at a call site completes later (the host books it and
    /// answers deferred), a cancel withdraws one, and a draw or the clock reads no device. An `os` op completes later only
    /// when its port declares it does ([`OsOp::defers_completion`]) or it is a stream; a keyed call of any other op (a
    /// connect, a spawn, a `kv` write) is answered when it is made. Every other ask is synchronous host I/O, which a
    /// scheduler thread hands to the I/O pool (S9, P-058 W19b-2).
    pub fn answers_without_io(&self) -> bool {
        match self {
            IoRequest::CallService { key, site, .. } => key.is_some() && site.is_some(),
            IoRequest::CancelCall { .. } | IoRequest::Random { .. } | IoRequest::Clock => true,
            _ => self.completes_later().is_some(),
        }
    }

    /// The one rule for an ask whose outcome arrives after the dispatch that asked it: its key, its call site, and whether
    /// it opens a stream. An `os` op qualifies when it defers or streams ([`OsOp::defers_completion`], [`OsOp::is_stream`]);
    /// a substrate, guest or guest-work ask qualifies when keyed and at a call site, and a substrate ask routed `onMessage`
    /// is a stream (EXEC-QUEUE-13).
    pub fn completes_later(&self) -> Option<(&String, &CallSite, bool)> {
        match self {
            IoRequest::Os { op, key: Some(key), site: Some(site), .. } if op.defers_completion() || op.is_stream() => Some((key, site, op.is_stream())),
            IoRequest::Substrate { key: Some(key), site: Some(site), .. } => Some((key, site, site.emit.on_message.is_some())),
            IoRequest::Guest { key: Some(key), site: Some(site), .. } | IoRequest::GuestWork { key: Some(key), site: Some(site), .. } => Some((key, site, false)),
            _ => None,
        }
    }
}

/// Who an ask is made for, carried by the ask (P-058 step 11): the session the asking step runs in, or for a program-session
/// step the viewer it works for (EXEC-FIELD-3). `None` is the program session.
/// The kernel's sink adds the tab the asking dispatch serves and the route mount whose work it is (P-058 step 11 W9), so
/// work a host begins for the ask runs for them without reading its own thread.
#[derive(Clone, Default)]
pub struct Asker {
    session: Option<Arc<str>>,
    client: Option<Arc<str>>,
    #[cfg(feature = "std")]
    lineage: Option<Arc<crate::kernel::mount_barrier::MountLineage>>,
    /// The context of the asking run: work a host begins for the ask steps in it ([`crate::kernel::RuntimeKernel::asked_turn`]).
    #[cfg(feature = "std")]
    context: Option<Arc<crate::kernel::viewer_dispatch::RunContext>>,
    /// The host answer the ask is being answered under: work the host begins for it names that answer.
    answering: Option<crate::kernel::Answering>,
}

impl Asker {
    pub(crate) fn new(session: Option<Arc<str>>) -> Self {
        Asker { session, ..Asker::default() }
    }

    /// This asker for a run stepping in `context`.
    #[cfg(feature = "std")]
    pub(crate) fn in_context(self, context: Arc<crate::kernel::viewer_dispatch::RunContext>) -> Self {
        Asker { context: Some(context), ..self }
    }

    #[cfg(feature = "std")]
    pub(crate) fn context(&self) -> Option<&Arc<crate::kernel::viewer_dispatch::RunContext>> {
        self.context.as_ref()
    }

    /// The asking session; `None` is the program session.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// The tab the asking dispatch serves, when one does.
    pub fn client(&self) -> Option<&str> {
        self.client.as_deref()
    }

    /// The locale the asking run steps in: work a host begins for the ask runs in it.
    #[cfg(feature = "std")]
    pub fn locale(&self) -> Option<&str> {
        self.context.as_ref().and_then(|context| context.locale()).map(String::as_str)
    }

    /// The route mount whose work the asking dispatch is (EXEC-SEED-7).
    #[cfg(feature = "std")]
    pub fn lineage(&self) -> Option<&Arc<crate::kernel::mount_barrier::MountLineage>> {
        self.lineage.as_ref()
    }

    /// This asker for work begun while the host answers under `answering`.
    pub(crate) fn answered_by(self, answering: &crate::kernel::Answering) -> Self {
        Asker { answering: Some(answering.clone()), ..self }
    }

    /// The host answer the ask is being answered under, when the host named one.
    pub(crate) fn answering(&self) -> Option<&crate::kernel::Answering> {
        self.answering.as_ref()
    }

    /// This asker for the dispatch serving `client` in the route mount `lineage`.
    #[cfg(feature = "std")]
    pub(crate) fn serving(self, client: Option<&str>, lineage: Option<Arc<crate::kernel::mount_barrier::MountLineage>>) -> Self {
        Asker { client: client.map(Arc::from), lineage, ..self }
    }
}

impl std::fmt::Debug for Asker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut asker = f.debug_struct("Asker");
        asker.field("session", &self.session).field("client", &self.client);
        #[cfg(feature = "std")]
        asker.field("mounting", &self.lineage.is_some());
        asker.finish()
    }
}

impl PartialEq for Asker {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(feature = "std")]
        let same_mount = match (&self.lineage, &other.lineage) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        #[cfg(not(feature = "std"))]
        let same_mount = true;
        self.session == other.session && self.client == other.client && same_mount
    }
}

impl Eq for Asker {}

/// The events a `call-service` call site routes its outcome and live messages to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallRoutes {
    pub success: Option<String>,
    pub failure: Option<String>,
    pub cancelled: Option<String>,
    pub on_message: Option<String>,
}

/// The call site of a `call-service`: the trait whose transition runs it (and that trait's orbital),
/// the routes it declares, and whether the step is a follow-on of the dispatch (a listener's arm, or
/// the calling trait's own next step) rather than the request's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSite {
    pub orbital: Option<String>,
    pub trait_name: String,
    pub follow_on: bool,
    /// The frame key the call was made on ([`crate::process_result::RUNTIME_SINGLETON`] for an id-less dispatch): a
    /// deferred outcome is dispatched to it. A host names it to a viewer through [`crate::process_result::public_entity_id`].
    pub entity_id: String,
    pub emit: CallRoutes,
}

/// The key a keyed host ask carries (EXEC-QUEUE-10): the asking session, the trait and row of its call site, then the
/// program's key. A host keeps one pending completion per key, so two callers' same program key never collide. Each
/// leading segment is length-prefixed, so no segment can be read as another.
pub fn host_call_key(session: Option<&str>, trait_name: &str, row: &str, key: &str) -> String {
    let mut scoped = String::new();
    for part in [session.unwrap_or_default(), trait_name, row] {
        scoped.push_str(&part.len().to_string());
        scoped.push(':');
        scoped.push_str(part);
    }
    scoped.push_str(key);
    scoped
}

/// [`host_call_key`] of a site named by its table row, whose singleton frame a key spells as the empty row.
pub fn site_call_key(session: Option<&str>, trait_name: &str, row: &str, key: &str) -> String {
    let row = if row == crate::process_result::RUNTIME_SINGLETON { "" } else { row };
    host_call_key(session, trait_name, row, key)
}

/// The owner a step runs for, as a [`host_call_key`] scopes it: the session it entered (none for the program session),
/// the trait it steps and that trait's row (empty for the singleton frame).
#[cfg(feature = "wire-drivers")]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct OwnerLabel {
    pub(crate) session: Option<Arc<str>>,
    pub(crate) trait_name: String,
    pub(crate) row: String,
}

#[cfg(feature = "wire-drivers")]
impl std::fmt::Display for OwnerLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let row = if self.row.is_empty() { "singleton" } else { self.row.as_str() };
        match &self.session {
            Some(session) => write!(f, "{} row {} in session {}", self.trait_name, row, session),
            None => write!(f, "{} row {} in the program session", self.trait_name, row),
        }
    }
}

/// The program's key a [`host_call_key`] carries. A key the kernel did not scope (one a host made itself) is
/// returned as it stands.
pub fn program_call_key(host_key: &str) -> &str {
    host_call_parts(host_key).map_or(host_key, |(_, key)| key)
}

/// The session (empty for the program session), trait and row a [`host_call_key`] names, and the program's key; `None`
/// for a key the kernel did not scope.
pub(crate) fn host_call_parts(host_key: &str) -> Option<([&str; 3], &str)> {
    let mut parts = [""; 3];
    let mut rest = host_key;
    for part in &mut parts {
        let (len, tail) = rest.split_once(':')?;
        let len = len.parse::<usize>().ok()?;
        *part = tail.get(..len)?;
        rest = tail.get(len..)?;
    }
    Some((parts, rest))
}

/// The session of the step that made a [`host_call_key`] ask: `Some(None)` for the program session, `Some(Some(session))`
/// for a client session or for the viewer a program-session step worked for, `None` for a key the kernel did not scope
/// (one a host made itself).
pub fn call_key_session(host_key: &str) -> Option<Option<&str>> {
    let (len, tail) = host_key.split_once(':')?;
    let len = len.parse::<usize>().ok()?;
    let session = tail.get(..len)?;
    if program_call_key(host_key) == host_key {
        return None;
    }
    Some((!session.is_empty()).then_some(session))
}

/// Which ask a completion answers; the one place its payload is shaped is [`CompletionPayload::shape`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Os,
    CallService,
    Substrate,
    Fetch,
}

/// How an ask settled: an answer, a failure (a record carrying `error`, and `kind`, `errors` or `code` when the ask
/// has them; a failure that is not a record is the `error` text), or a `cancel-call`.
#[derive(Debug, Clone, PartialEq)]
pub enum CompletionOutcome {
    Answered(Value),
    Failed(Value),
    Cancelled,
}

/// The one payload a host answer reaches its route as (EXEC-QUEUE-10, EXEC-QUEUE-13), whatever asked.
pub struct CompletionPayload;

impl CompletionPayload {
    /// Every host answer (`os/`, `call-service`, substrate, `program/*`) is `{ value, key }` (no answer is `{ key }`); only
    /// a `fetch`'s own `{ data, totalCount }` wrapper keeps its fields and gains `key`. A failure is its record
    /// (`{ error, kind?, key }`). A cancel is `{ key }`, only for a keyed `call-service`. `key` is the program's key; a
    /// keyless call adds none.
    pub fn shape(kind: CompletionKind, outcome: CompletionOutcome, key: Option<&str>) -> Option<Value> {
        let mut fields = match outcome {
            CompletionOutcome::Failed(Value::Object(fields)) => fields,
            CompletionOutcome::Answered(Value::Object(fields)) if kind == CompletionKind::Fetch => fields,
            CompletionOutcome::Answered(Value::Null) => ValueMap::new().into(),
            CompletionOutcome::Answered(value) => ValueMap::from_iter([(orbital_core_base::emit_contract::ANSWER_FIELD.into(), value)]).into(),
            CompletionOutcome::Failed(error) => ValueMap::from_iter([("error".into(), error)]).into(),
            CompletionOutcome::Cancelled if kind == CompletionKind::CallService && key.is_some() => ValueMap::new().into(),
            CompletionOutcome::Cancelled => return None,
        };
        if let Some(key) = key {
            fields.insert("key".into(), Value::string(key.to_string()));
        }
        Some(Value::Object(fields))
    }
}

/// The trait whose step made a [`host_call_key`] ask, `None` for a key the kernel did not scope.
pub fn call_key_trait(host_key: &str) -> Option<&str> {
    if program_call_key(host_key) == host_key {
        return None;
    }
    let (len, tail) = host_key.split_once(':')?;
    let after_session = tail.get(len.parse::<usize>().ok()?..)?;
    let (len, tail) = after_session.split_once(':')?;
    tail.get(..len.parse::<usize>().ok()?)
}

/// The event and payload `outcome` fires on `site`'s routes.
pub fn substrate_completion_event(site: &CallSite, key: &str, outcome: Result<Value, Value>) -> Option<(String, Value)> {
    let (event, outcome) = match outcome {
        Ok(payload) => (site.emit.success.clone()?, CompletionOutcome::Answered(payload)),
        Err(payload) => (site.emit.failure.clone()?, CompletionOutcome::Failed(payload)),
    };
    Some((event, CompletionPayload::shape(CompletionKind::Substrate, outcome, Some(program_call_key(key)))?))
}

/// A substrate or `program/*` op's settled answer as its route reads it: the op's answer (`program_answer`) or the failure's `{ error, errors? }`, then shaped by [`substrate_completion_event`].
pub fn substrate_answer_event(
    site: &CallSite,
    key: &str,
    op: &str,
    args: &[Value],
    outcome: Result<Value, crate::effects::executor::SubstrateFailure>,
) -> Option<(String, Value)> {
    let outcome = outcome
        .and_then(|value| crate::agent_ports::program_answer(op, args, value))
        .map_err(|failure| crate::agent_ports::failure_payload(&failure));
    substrate_completion_event(site, key, outcome)
}

pub fn completion_event(
    site: &CallSite,
    key: &str,
    outcome: Result<Value, OsError>,
) -> Option<(String, Value)> {
    let (event, outcome) = match outcome {
        Ok(result) => (site.emit.success.clone()?, CompletionOutcome::Answered(result)),
        Err(error) => (
            site.emit.failure.clone()?,
            CompletionOutcome::Failed(Value::object(ValueMap::from_iter([
                ("error".into(), Value::String(error.message.into())),
                ("kind".into(), Value::String(error.kind.as_str().to_string().into())),
            ]))),
        ),
    };
    Some((event, CompletionPayload::shape(CompletionKind::Os, outcome, Some(program_call_key(key)))?))
}

/// How a deferred keyed `call-service` settled on its host.
#[derive(Debug, Clone, PartialEq)]
pub enum CallOutcome {
    Answered(Value),
    Failed(String),
    Cancelled,
}

/// The event a deferred keyed `call-service` outcome fires on its call site (EXEC-QUEUE-10), its payload shaped by
/// [`CompletionPayload::shape`]. `None` when the site declares no route for the outcome.
pub fn call_completion_event(site: &CallSite, key: Option<&str>, outcome: CallOutcome) -> Option<(String, Value)> {
    let key = key.map(program_call_key);
    let (event, outcome) = match outcome {
        CallOutcome::Answered(value) => (site.emit.success.clone()?, CompletionOutcome::Answered(value)),
        CallOutcome::Failed(message) => (
            site.emit.failure.clone()?,
            CompletionOutcome::Failed(Value::object(ValueMap::from_iter([("error".into(), Value::String(message.into()))]))),
        ),
        CallOutcome::Cancelled => (site.emit.cancelled.clone()?, CompletionOutcome::Cancelled),
    };
    Some((event, CompletionPayload::shape(CompletionKind::CallService, outcome, key)?))
}

/// How a host settled a `call-service` other than by a result or an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallVerdict {
    /// The call was aborted by `cancel-call`: the cancelled route fires with `{ key }`.
    Cancelled,
    /// The host started the call and runs its outcome later as its own dispatch: nothing fires now.
    Deferred,
}

/// A host's answer to one [`IoRequest`]; the variant must be the one the request calls for. A credential value
/// (`Secret`, `CredentialStoreRead`) and the entropy of `Random` are [`Secret`]s, which never print.
#[derive(Clone, PartialEq, Debug)]
pub enum IoAnswer {
    Row(Result<Value, String>),
    Rows(Result<Vec<Arc<Value>>, String>),
    Page(Result<RowPage, String>),
    IdPage(Result<RowIdPage, String>),
    /// The host cannot run the query it was sent; nothing was read. The kernel lists the table itself.
    QueryUnsupported(String),
    Wrote(Result<Vec<RowWriteOutcome>, String>),
    /// The host cannot run the writes it was sent; nothing was written. The kernel takes the one-row path.
    WriteUnsupported(String),
    /// `true` when every row was committed; `false` on a conflict, when nothing was.
    Committed(Result<bool, String>),
    Deleted(Result<(), String>),
    Service(Result<Value, String>),
    /// The call was aborted by `cancel-call` while it ran.
    ServiceCancelled,
    /// The call was started and its outcome will arrive as a dispatch of its own.
    ServiceDeferred,
    Cancelled(Result<(), String>),
    Substrate(Result<Value, SubstrateFailure>),
    PageFacts(Result<PageFacts, String>),
    Prompt(Result<String, ModelFailure>),
    Embed(Result<Vec<Vec<f64>>, ModelFailure>),
    Tab(Result<Value, TabFailure>),
    Secret(Result<Option<Secret<String>>, String>),
    SecretSet(Result<(), String>),
    SecretRotate(Result<(), String>),
    Random(Result<Secret<Vec<u8>>, String>),
    Clock(Result<i64, String>),
    /// The output of a [`IoRequest::Sealed`] operator.
    Sealed(Result<Value, String>),
    Os(Result<Secret<Value>, OsError>),
    CredentialStatus(Result<crate::credential_admin::CredentialStanding, String>),
    CredentialForget(Result<(), String>),
    CredentialConnect(Result<crate::credential_admin::CredentialStanding, crate::credential_admin::ConnectFailure>),
    CredentialStoreList(Result<Option<StoreListing>, String>),
    CredentialEnvTails(Result<crate::credential_admin::EnvTails, String>),
    CredentialStoreRead(Result<Option<Secret<String>>, String>),
    CredentialStoreWrite(Result<(), String>),
    CredentialStoreRemove(Result<bool, String>),
    CredentialStoreRotate(Result<RotateCounts, String>),
    CredentialModeRead(Result<Option<String>, String>),
    CredentialModeWrite(Result<String, String>),
    Deliver(Result<Accepted, DeliverRefusal>),
    /// The host provides nothing for this ask. A reply carrying it is replaced, on acceptance, by the answer the kernel's
    /// one table gives the request (`unprovided_answer`); the kernel never journals it.
    Unprovided,
}

/// Why the on-device model or embedder gave no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFailureKind {
    /// The host wires no model or embedder.
    Unconfigured,
    /// The host has one that cannot answer now (still downloading, not supported on this device).
    Unavailable,
    /// The model or embedder answered with an error, or with an answer outside the contract.
    Failed,
}

impl ModelFailureKind {
    /// The word a failure payload carries as `kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
        }
    }

    /// The class this kind belongs to.
    pub fn failure(self) -> orbital_core_base::failure::FailureKind {
        use orbital_core_base::failure::FailureKind;
        match self {
            Self::Unconfigured | Self::Unavailable => FailureKind::Unavailable,
            Self::Failed => FailureKind::Failed,
        }
    }
}

/// A `browser/prompt` or `browser/embed` the host could not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFailure {
    pub kind: ModelFailureKind,
    pub message: String,
}

impl ModelFailure {
    pub fn new(kind: ModelFailureKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

/// What the page offered: `available` is false when there is no page; the other facts are as read.
#[derive(Debug, Clone, PartialEq)]
pub struct PageFacts {
    pub available: bool,
    pub hostname: String,
    pub referrer: String,
    pub screen_width: Option<f64>,
    pub href: String,
}

impl IoAnswer {
    /// Whether the host answered with an error or refused the ask outright.
    pub(crate) fn is_failure(&self) -> bool {
        match self {
            Self::Row(answer) => answer.is_err(),
            Self::Rows(answer) => answer.is_err(),
            Self::Page(answer) => answer.is_err(),
            Self::IdPage(answer) => answer.is_err(),
            Self::Wrote(answer) => answer.is_err(),
            Self::Committed(answer) => answer.is_err(),
            Self::Deleted(answer) => answer.is_err(),
            Self::Service(answer) => answer.is_err(),
            Self::Cancelled(answer) => answer.is_err(),
            Self::Substrate(answer) => answer.is_err(),
            Self::PageFacts(answer) => answer.is_err(),
            Self::Prompt(answer) => answer.is_err(),
            Self::Embed(answer) => answer.is_err(),
            Self::Tab(answer) => answer.is_err(),
            Self::Secret(answer) => answer.is_err(),
            Self::SecretSet(answer) => answer.is_err(),
            Self::SecretRotate(answer) => answer.is_err(),
            Self::Random(answer) => answer.is_err(),
            Self::Clock(answer) => answer.is_err(),
            Self::Sealed(answer) => answer.is_err(),
            Self::Os(answer) => answer.is_err(),
            Self::CredentialStatus(answer) => answer.is_err(),
            Self::CredentialForget(answer) => answer.is_err(),
            Self::CredentialConnect(answer) => answer.is_err(),
            Self::CredentialStoreList(answer) => answer.is_err(),
            Self::CredentialEnvTails(answer) => answer.is_err(),
            Self::CredentialStoreRead(answer) => answer.is_err(),
            Self::CredentialStoreWrite(answer) => answer.is_err(),
            Self::CredentialStoreRemove(answer) => answer.is_err(),
            Self::CredentialStoreRotate(answer) => answer.is_err(),
            Self::CredentialModeRead(answer) => answer.is_err(),
            Self::CredentialModeWrite(answer) => answer.is_err(),
            Self::Deliver(answer) => answer.is_err(),
            Self::Unprovided => true,
            Self::QueryUnsupported(_) | Self::WriteUnsupported(_) | Self::ServiceCancelled | Self::ServiceDeferred => false,
        }
    }

    pub(super) fn answers(&self, request: &IoRequest) -> bool {
        if let (IoRequest::Os { op, key, site, .. }, IoAnswer::ServiceDeferred) = (request, self) {
            return key.is_some() && (site.is_some() || !op.defers_completion());
        }
        if let (IoRequest::Substrate { .. } | IoRequest::Guest { .. } | IoRequest::GuestWork { .. }, IoAnswer::ServiceDeferred) = (request, self) {
            return request.completes_later().is_some();
        }
        if let (IoRequest::Guest { .. }, IoAnswer::Substrate(_)) = (request, self) {
            return true;
        }
        if let (IoRequest::GuestWork { .. }, IoAnswer::Substrate(_)) = (request, self) {
            return true;
        }
        matches!(
            (request, self),
            (
                IoRequest::ReadRow { .. }
                    | IoRequest::CreateRow { .. }
                    | IoRequest::WriteRow { .. },
                IoAnswer::Row(_)
            ) | (IoRequest::ListRows { .. }, IoAnswer::Rows(_))
                | (
                    IoRequest::QueryRows {
                        project: RowProjection::Rows,
                        ..
                    },
                    IoAnswer::Page(_) | IoAnswer::QueryUnsupported(_)
                )
                | (
                    IoRequest::QueryRows {
                        project: RowProjection::Ids,
                        ..
                    },
                    IoAnswer::IdPage(_) | IoAnswer::QueryUnsupported(_)
                )
                | (
                    IoRequest::WriteRows { .. },
                    IoAnswer::Wrote(_) | IoAnswer::WriteUnsupported(_)
                )
                | (IoRequest::CommitRows { .. }, IoAnswer::Committed(_))
                | (IoRequest::DeleteRow { .. }, IoAnswer::Deleted(_))
                | (
                    IoRequest::CallService { .. },
                    IoAnswer::Service(_) | IoAnswer::ServiceCancelled | IoAnswer::ServiceDeferred
                )
                | (IoRequest::CancelCall { .. }, IoAnswer::Cancelled(_))
                | (IoRequest::Substrate { .. }, IoAnswer::Substrate(_))
                | (IoRequest::PageFacts { .. }, IoAnswer::PageFacts(_))
                | (IoRequest::Prompt { .. }, IoAnswer::Prompt(_) | IoAnswer::ServiceCancelled)
                | (IoRequest::Embed { .. }, IoAnswer::Embed(_) | IoAnswer::ServiceCancelled)
                | (IoRequest::Tab { .. }, IoAnswer::Tab(_) | IoAnswer::ServiceCancelled)
                | (IoRequest::Secret { .. }, IoAnswer::Secret(_))
                | (IoRequest::SecretSet { .. }, IoAnswer::SecretSet(_))
                | (IoRequest::SecretRotate { .. }, IoAnswer::SecretRotate(_))
                | (IoRequest::Random { .. }, IoAnswer::Random(_))
                | (IoRequest::Clock, IoAnswer::Clock(_))
                | (IoRequest::Sealed { .. }, IoAnswer::Sealed(_))
                | (IoRequest::Os { .. }, IoAnswer::Os(_) | IoAnswer::ServiceCancelled)
                | (IoRequest::CredentialStatus { .. }, IoAnswer::CredentialStatus(_))
                | (IoRequest::CredentialForget { .. }, IoAnswer::CredentialForget(_))
                | (IoRequest::CredentialConnect { .. }, IoAnswer::CredentialConnect(_))
                | (IoRequest::CredentialStoreList, IoAnswer::CredentialStoreList(_))
                | (IoRequest::CredentialEnvTails { .. }, IoAnswer::CredentialEnvTails(_))
                | (IoRequest::CredentialStoreRead { .. }, IoAnswer::CredentialStoreRead(_))
                | (IoRequest::CredentialStoreWrite { .. }, IoAnswer::CredentialStoreWrite(_))
                | (IoRequest::CredentialStoreRemove { .. }, IoAnswer::CredentialStoreRemove(_))
                | (IoRequest::CredentialStoreRotate, IoAnswer::CredentialStoreRotate(_))
                | (IoRequest::CredentialModeRead, IoAnswer::CredentialModeRead(_))
                | (IoRequest::CredentialModeWrite { .. }, IoAnswer::CredentialModeWrite(_))
                | (IoRequest::Deliver { .. }, IoAnswer::Deliver(_))
        )
    }
}

#[cfg(test)]
mod call_completion_tests {
    use super::*;

    fn site(success: Option<&str>, failure: Option<&str>, cancelled: Option<&str>) -> CallSite {
        CallSite {
            orbital: None,
            trait_name: "Keyed".into(),
            follow_on: true,
            entity_id: "r1".into(),
            emit: CallRoutes {
                success: success.map(Into::into),
                failure: failure.map(Into::into),
                cancelled: cancelled.map(Into::into),
                on_message: None,
            },
        }
    }

    fn key_of(payload: &Value) -> Option<&str> {
        payload.get("key").and_then(Value::as_str)
    }

    #[test]
    fn a_scoped_key_names_the_trait_whose_step_asked() {
        assert_eq!(call_key_trait(&host_call_key(Some("tab-1"), "Keyed", "r1", "job")), Some("Keyed"));
        assert_eq!(call_key_trait(&host_call_key(None, "Seed:er", "", "3:x")), Some("Seed:er"));
    }

    #[test]
    fn control_a_key_the_host_made_names_no_trait() {
        assert_eq!(call_key_trait("job"), None);
        assert_eq!(call_key_trait("5:hello"), None);
    }

    #[test]
    fn each_outcome_fires_its_route_with_the_programs_key_not_the_hosts() {
        let host_key = host_call_key(Some("tab-1"), "Keyed", "r1", "job");
        let at = site(Some("DONE"), Some("FAILED"), Some("STOPPED"));
        let answer = Value::object(ValueMap::from_iter([("answer".into(), Value::from(42.0))]));
        let (event, payload) = call_completion_event(&at, Some(&host_key), CallOutcome::Answered(answer)).expect("success route");
        assert_eq!((event.as_str(), key_of(&payload)), ("DONE", Some("job")));
        assert_eq!(payload.get("value").and_then(|v| v.get("answer")).and_then(|v| v.number().ok()), Some(42.0));
        let (event, payload) = call_completion_event(&at, Some(&host_key), CallOutcome::Failed("model down".into())).expect("failure route");
        assert_eq!((event.as_str(), key_of(&payload)), ("FAILED", Some("job")));
        assert_eq!(payload.get("error").and_then(Value::as_str), Some("model down"));
        let (event, payload) = call_completion_event(&at, Some(&host_key), CallOutcome::Cancelled).expect("cancelled route");
        assert_eq!((event.as_str(), key_of(&payload)), ("STOPPED", Some("job")));
    }

    #[test]
    fn edge_an_answer_that_is_not_a_record_is_wrapped_as_value_and_a_key_the_kernel_did_not_scope_is_kept() {
        let at = site(Some("DONE"), None, None);
        let (_, payload) = call_completion_event(&at, Some("plain"), CallOutcome::Answered(Value::from(7.0))).expect("success route");
        assert_eq!(payload.get("value").and_then(|v| v.number().ok()), Some(7.0));
        assert_eq!(key_of(&payload), Some("plain"));
        let (_, payload) = call_completion_event(&at, Some("plain"), CallOutcome::Answered(Value::object(ValueMap::new()))).expect("success route");
        assert_eq!(key_of(&payload), Some("plain"));
        let (_, payload) = call_completion_event(&at, None, CallOutcome::Answered(Value::object(ValueMap::new()))).expect("success route");
        assert_eq!(key_of(&payload), None, "edge: a keyless call adds no key");
        assert!(call_completion_event(&site(None, None, Some("STOPPED")), None, CallOutcome::Cancelled).is_none(), "edge: only a keyed call is cancelled");
    }

    #[test]
    fn one_answer_reaches_its_route_as_one_payload_whichever_ask_made_it() {
        let at = site(Some("DONE"), Some("FAILED"), None);
        let host_key = host_call_key(None, "Keyed", "r1", "job");
        let os = completion_event(&at, &host_key, Ok(Value::from(3.0))).expect("os").1;
        let call = call_completion_event(&at, Some(&host_key), CallOutcome::Answered(Value::from(3.0))).expect("call").1;
        let substrate = substrate_completion_event(&at, &host_key, Ok(Value::from(3.0))).expect("substrate").1;
        assert_eq!(os, call);
        assert_eq!(os, substrate);
        assert_eq!(os.get("value").and_then(|v| v.number().ok()), Some(3.0));
        assert_eq!(key_of(&os), Some("job"));
        let record = Value::object(ValueMap::from_iter([("answer".into(), Value::from(1.0))]));
        let substrate = substrate_completion_event(&at, &host_key, Ok(record.clone())).expect("substrate").1;
        assert_eq!((substrate.get("value").and_then(|v| v.get("answer")).and_then(|v| v.number().ok()), key_of(&substrate)), (Some(1.0), Some("job")));
        for payload in [
            completion_event(&at, &host_key, Ok(record.clone())).expect("os").1,
            call_completion_event(&at, Some(&host_key), CallOutcome::Answered(record.clone())).expect("call").1,
        ] {
            assert_eq!(payload, substrate);
            assert_eq!((payload.get("value").and_then(|v| v.get("answer")).and_then(|v| v.number().ok()), key_of(&payload), payload.get("answer").is_none()), (Some(1.0), Some("job"), true));
        }
    }

    #[test]
    fn one_failure_rule_error_kind_when_the_ask_has_one_and_key() {
        let at = site(Some("DONE"), Some("FAILED"), None);
        let host_key = host_call_key(None, "Keyed", "r1", "job");
        let os = completion_event(&at, &host_key, Err(OsError::new(orbital_core_base::os::OsErrorKind::Denied, "no"))).expect("os").1;
        assert_eq!((os.get("error").and_then(Value::as_str), os.get("kind").and_then(Value::as_str), key_of(&os)), (Some("no"), Some("denied"), Some("job")));
        let call = call_completion_event(&at, Some(&host_key), CallOutcome::Failed("no".into())).expect("call").1;
        assert_eq!((call.get("error").and_then(Value::as_str), call.get("kind").is_none(), key_of(&call)), (Some("no"), true, Some("job")));
        let failure = Value::object(ValueMap::from_iter([("error".into(), Value::string("no".to_string())), ("kind".into(), Value::string("io".to_string()))]));
        let substrate = substrate_completion_event(&at, &host_key, Err(failure)).expect("substrate").1;
        assert_eq!((substrate.get("kind").and_then(Value::as_str), key_of(&substrate)), (Some("io"), Some("job")));
    }

    #[test]
    fn control_an_outcome_whose_route_is_not_declared_fires_nothing() {
        let at = site(Some("DONE"), None, None);
        assert!(call_completion_event(&at, Some("k"), CallOutcome::Failed("x".into())).is_none());
        assert!(call_completion_event(&at, Some("k"), CallOutcome::Cancelled).is_none());
    }

    #[test]
    fn only_an_error_or_a_host_that_provides_nothing_is_a_failed_answer() {
        assert!(!IoAnswer::Clock(Ok(0)).is_failure());
        assert!(!IoAnswer::Committed(Ok(false)).is_failure(), "edge: a conflict is an answer");
        assert!(IoAnswer::Clock(Err("no".into())).is_failure());
        assert!(IoAnswer::Unprovided.is_failure());
        for answer in [
            IoAnswer::QueryUnsupported("q".into()),
            IoAnswer::WriteUnsupported("w".into()),
            IoAnswer::ServiceCancelled,
            IoAnswer::ServiceDeferred,
        ] {
            assert!(!answer.is_failure(), "control: {answer:?}");
        }
    }

    #[test]
    fn exactly_the_eight_stored_row_asks_are_row_asks() {
        let text = || "x".to_string();
        let secret = || Secret::new(text());
        let grant = crate::credential_admin::CredentialGrant {
            name: text(),
            principal: None,
            token_endpoint: text(),
            grant: text(),
            code: secret(),
            redirect_uri: text(),
            verifier: None,
            client_id: text(),
            client_secret: None,
            client_auth: crate::credential_admin::ClientAuth::None,
            scopes: Vec::new(),
            refresh_credential: None,
            assertion: None,
            json_token: None,
            client_credentials: None,
        };
        let instance = || orbital_core_base::envelope::InstanceRef { instance: text(), orbital: text(), trait_name: None };
        let envelope = Envelope { id: text(), from: instance(), to: instance(), event: text(), payload: Value::from(0.0), causal_id: text(), hop: 0, seq: 0, listen: None };
        let rows = [
            IoRequest::ReadRow { entity_type: text(), collection: text(), id: text() },
            IoRequest::ListRows { entity_type: text(), collection: text(), limit: None },
            IoRequest::QueryRows { entity_type: text(), collection: text(), query: RowQuery::default(), project: RowProjection::Rows },
            IoRequest::WriteRows { batch: RowWriteBatch { ops: Vec::new(), on_failure: RowWriteFailureMode::Atomic }, collections: Default::default() },
            IoRequest::CommitRows { rows: Vec::new(), collections: Default::default() },
            IoRequest::CreateRow { entity_type: text(), collection: text(), data: Value::from(0.0) },
            IoRequest::WriteRow { entity_type: text(), collection: text(), id: text(), data: Value::from(0.0) },
            IoRequest::DeleteRow { entity_type: text(), collection: text(), id: text() },
        ];
        let others = [
            IoRequest::CallService { service: text(), method: text(), args: Value::from(0.0), key: None, caller: None, record: None, site: None },
            IoRequest::CancelCall { key: text() },
            IoRequest::Substrate { op: text(), args: Vec::new(), key: None, site: None, asker: Asker::default() },
            IoRequest::Guest {
                guest: text(),
                kernel: Box::default(),
                targets: Vec::new(),
                event: text(),
                payload: Value::from(0.0),
                row: None,
                grants: Box::default(),
                leg: None,
                key: None,
                site: None,
                reply: None,
            },
            IoRequest::GuestWork { op: "o", work: GuestWorkOnce::default(), key: None, site: None, reply: None },
            IoRequest::PageFacts { fields: Vec::new() },
            IoRequest::Prompt { text: text(), schema: text(), key: None },
            IoRequest::Embed { texts: Vec::new(), key: None },
            IoRequest::Tab { ask: TabAsk::List, key: None },
            IoRequest::Secret { name: text(), principal: None },
            IoRequest::SecretSet { name: text(), value: secret(), ttl_ms: 0, principal: None },
            IoRequest::SecretRotate { name: text(), value: secret(), principal: None },
            IoRequest::Random { bytes: 16 },
            IoRequest::Clock,
            IoRequest::Sealed { op: text(), args: Vec::new() },
            IoRequest::Os { op: OsOp::Wait, args: Vec::new(), key: None, site: None, principal: None, orbital: None },
            IoRequest::CredentialStatus { name: text(), principal: None },
            IoRequest::CredentialForget { name: text(), principal: None },
            IoRequest::CredentialConnect { grant: Box::new(grant) },
            IoRequest::CredentialStoreList,
            IoRequest::CredentialEnvTails { names: Vec::new() },
            IoRequest::CredentialStoreRead { name: text() },
            IoRequest::CredentialStoreWrite { service: text(), name: text(), value: secret() },
            IoRequest::CredentialStoreRemove { name: text() },
            IoRequest::CredentialStoreRotate,
            IoRequest::CredentialModeRead,
            IoRequest::CredentialModeWrite { mode: text() },
            IoRequest::Deliver { envelope, key: None, site: site(None, None, None) },
        ];
        for request in &rows {
            assert!(request.is_row_ask(), "{request:?}");
        }
        for request in &others {
            assert!(!request.is_row_ask(), "control: {request:?}");
        }
    }

    fn keyed_os(op: OsOp) -> IoRequest {
        IoRequest::Os { op, args: Vec::new(), key: Some("k".into()), site: Some(site(Some("DONE"), None, None)), principal: None, orbital: None }
    }

    #[test]
    fn a_keyed_routed_os_call_the_port_answers_when_made_is_io_a_scheduler_thread_hands_off() {
        assert!(!keyed_os(OsOp::TcpConnect).answers_without_io(), "a connect is answered when made, however it is keyed");
        assert!(!keyed_os(OsOp::Spawn).answers_without_io(), "a spawn is answered when made");
    }

    #[test]
    fn control_a_keyed_routed_os_call_the_port_defers_or_streams_waits_on_no_io() {
        assert!(keyed_os(OsOp::Wait).answers_without_io(), "a keyed wait completes later");
        assert!(keyed_os(OsOp::ReadFile).answers_without_io(), "a keyed file read completes later");
        assert!(keyed_os(OsOp::TcpListen).answers_without_io(), "a listener streams");
    }

    #[test]
    fn edge_an_unkeyed_or_unrouted_deferring_os_call_is_io() {
        let unkeyed = IoRequest::Os { op: OsOp::Wait, args: Vec::new(), key: None, site: Some(site(Some("DONE"), None, None)), principal: None, orbital: None };
        assert!(!unkeyed.answers_without_io());
        let unrouted = IoRequest::Os { op: OsOp::Wait, args: Vec::new(), key: Some("k".into()), site: None, principal: None, orbital: None };
        assert!(!unrouted.answers_without_io());
    }

    fn unkeyed_os(op: OsOp) -> IoRequest {
        IoRequest::Os { op, args: Vec::new(), key: None, site: None, principal: None, orbital: None }
    }

    #[test]
    fn an_unkeyed_os_read_is_later_work() {
        for op in [OsOp::Read, OsOp::Recv, OsOp::Recvfrom, OsOp::StdinRead, OsOp::Send, OsOp::Wait] {
            assert!(unkeyed_os(op).is_later_work(), "{op:?}");
        }
    }

    #[test]
    fn control_a_keyed_read_and_a_write_are_not() {
        assert!(!keyed_os(OsOp::Read).is_later_work());
        assert!(!unkeyed_os(OsOp::Write).is_later_work());
    }

    fn guest_work() -> IoRequest {
        IoRequest::Guest {
            guest: "g".into(),
            kernel: Box::default(),
            targets: Vec::new(),
            event: "E".into(),
            payload: Value::Null,
            row: None,
            grants: Box::default(),
            leg: None,
            key: None,
            site: None,
            reply: None,
        }
    }

    fn started_under(work: GuestWorkOnce, asked: &crate::kernel::Answering) {
        let (sent, landed) = std::sync::mpsc::channel();
        work.start_asked(asked, Box::new(move |answered| sent.send(answered).expect("the test waits")));
        let answered = landed.recv_timeout(std::time::Duration::from_secs(5)).expect("answered");
        assert!(matches!(answered, Ok(Value::Null)), "{answered:?}");
    }

    #[test]
    fn asked_guest_work_is_started_with_the_answer_it_runs_under() {
        let asked = crate::kernel::Answering::outside();
        let (told, heard) = std::sync::mpsc::channel();
        let work = GuestWorkOnce::asked(Box::new(move |asked, done| {
            told.send(asked.ask()).expect("the test waits");
            done(Ok(Value::Null));
        }));
        assert!(work.answers_later());
        started_under(work, &asked);
        assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(5)), Ok(asked.ask()));
    }

    #[test]
    fn control_later_guest_work_starts_as_before() {
        let work = GuestWorkOnce::later(Box::new(|done| done(Ok(Value::Null))));
        assert!(work.answers_later());
        started_under(work, &crate::kernel::Answering::outside());
    }

    fn batch(requests: Vec<IoRequest>) -> Vec<super::super::PendingRequest> {
        requests.into_iter().zip(1..).map(|(request, id)| super::super::PendingRequest { id: RequestId::from_raw(id), request }).collect()
    }

    fn later_ids(requests: Vec<IoRequest>) -> Vec<u64> {
        batch(requests).iter().filter(|p| p.request.is_later_work()).map(|p| p.id.raw()).collect()
    }

    #[test]
    fn unkeyed_os_waits_and_reads_are_later_work_for_every_driver() {
        let asks = vec![guest_work(), IoRequest::Clock, unkeyed_os(OsOp::Read), unkeyed_os(OsOp::Write), unkeyed_os(OsOp::Wait), unkeyed_os(OsOp::StdinRead)];
        assert_eq!(later_ids(asks), [1, 3, 5, 6]);
    }

    #[test]
    fn a_keyed_ask_is_never_started_as_later_work() {
        assert_eq!(later_ids(vec![keyed_os(OsOp::Read), keyed_os(OsOp::Wait)]), Vec::<u64>::new());
    }

    #[test]
    fn completes_later_is_keyed_and_site_and_an_os_op_that_defers_or_streams() {
        let wait = keyed_os(OsOp::Wait);
        let (key, _, stream) = wait.completes_later().expect("a keyed wait");
        assert_eq!((key.as_str(), stream), ("k", false));
        assert_eq!(keyed_os(OsOp::TcpListen).completes_later().map(|(_, _, stream)| stream), Some(true));
        assert!(keyed_os(OsOp::TcpConnect).completes_later().is_none(), "a connect is answered when made");
        let at = site(Some("DONE"), None, None);
        let substrate = IoRequest::Substrate { op: "o".into(), args: Vec::new(), key: Some("k".into()), site: Some(at.clone()), asker: Asker::default() };
        assert_eq!(substrate.completes_later().map(|(key, _, stream)| (key.as_str(), stream)), Some(("k", false)));
        let unkeyed = IoRequest::Substrate { op: "o".into(), args: Vec::new(), key: None, site: Some(at), asker: Asker::default() };
        assert!(unkeyed.completes_later().is_none());
    }
}
