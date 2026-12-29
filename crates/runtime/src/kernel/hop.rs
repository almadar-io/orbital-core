//! The hop feed: one record per thing the kernel did for an operation, handed to whoever subscribed and kept by no one
//! else.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use core::num::NonZeroUsize;
use std::collections::VecDeque;
use std::sync::Arc;

use orbital_core_base::sync::Mutex;

use super::process::ProcessId;
use super::{OpId, RuntimeKernel, Turn};

/// The instant a hop reads: the scheduler's clock where the kernel has one.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn now_ns() -> u64 {
    super::scheduler::clock_ns()
}

/// The browser's kernel has no clock of its own: a hop reads the meter its host installed, and 0 before one is.
#[cfg(target_arch = "wasm32")]
static HOST_CLOCK: std::sync::OnceLock<std::sync::Arc<dyn orbital_core_base::cost::CostMeter>> = std::sync::OnceLock::new();

#[cfg(target_arch = "wasm32")]
pub(crate) fn install_clock(meter: &std::sync::Arc<dyn orbital_core_base::cost::CostMeter>) {
    let _ = HOST_CLOCK.set(std::sync::Arc::clone(meter));
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn now_ns() -> u64 {
    HOST_CLOCK.get().map_or(0, |meter| meter.now_ns())
}
use crate::dispatch_trace::TraceSwitch;

macro_rules! tags {
    ($(#[$meta:meta])* $name:ident { $($(#[$inner:meta])* $variant:ident = $tag:literal,)+ }) => {
        $(#[$meta])*
        #[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(rename_all = "kebab-case"))]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($(#[$inner])* $variant,)+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $tag,)+
                }
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }
    };
}

tags!(HopKind {
    /// An outside request at the kernel's door: admitted to a run, answered there, or refused.
    Door = "door",
    /// A declared tick's firing, where its operation begins.
    Tick = "tick",
    /// A message's wait in its process's mailbox, from its put to the turn that ran it; refused, it never ran.
    Mailbox = "mailbox",
    Step = "step",
    Effect = "effect",
    Ask = "ask",
    Answer = "answer",
    Deferred = "deferred",
    Completed = "completed",
    Unit = "unit",
    Fanout = "fanout",
    ListenerSkipped = "listener-skipped",
    Sent = "sent",
    Called = "called",
    Sealed = "sealed",
    Published = "published",
    Delivered = "delivered",
    Withheld = "withheld",
    /// The browser's kernel folded a server answer's frames into its view.
    Applied = "applied",
    /// The browser's kernel handed a paint to its shell.
    PaintAsked = "paint-asked",
});

tags!(
    #[derive(Default)]
    HopOutcome {
        #[default]
        Ok = "ok",
        Refused = "refused",
        Failed = "failed",
        Dropped = "dropped",
        Parked = "parked",
        Withheld = "withheld",
        /// The program's own declaration took no transition (a guard said no, no arm takes the event here): not a failure.
        Declined = "declined",
    }
);

tags!(HopReason {
    TraitHasNoOrbital = "trait-has-no-orbital",
    NoAskingTab = "no-asking-tab",
    PersistSuccessResentAsRows = "persist-success-resent-as-rows",
    StreamLaggedResync = "stream-lagged-resync",
    NotAddressedToClient = "not-addressed-to-client",
    NotAddressedOrUnheard = "not-addressed-or-unheard",
    WindowGone = "window-gone",
    SessionEndAsked = "session-end-asked",
    InstanceEnded = "instance-ended",
    ViewerOrRowUnjudged = "viewer-or-row-unjudged",
    PageDoesNotMountListener = "page-does-not-mount-listener",
    PageDoesNotMountTrait = "page-does-not-mount-trait",
    PageMountsNeitherEmitterNorListener = "page-mounts-neither-emitter-nor-listener",
    ClientIdNotATableKey = "client-id-not-a-table-key",
    FrameVersionGap = "frame-version-gap",
    WindowOverCapacity = "window-over-capacity",
    EarlierFailureUnread = "earlier-failure-unread",
    ReadRefused = "read-refused",
    ReadGateRefused = "read-gate-refused",
    DeletedRowNotHeld = "deleted-row-not-held",
    ReadRefusedOrMissing = "read-refused-or-missing",
    ViewerIsNotProgram = "viewer-is-not-program",
    EffectHasNoResponseEntry = "effect-has-no-response-entry",
    ViewHoldsNothingForViewer = "view-holds-nothing-for-viewer",
    MailboxFull = "mailbox-full",
    WaitCycle = "wait-cycle",
    RequestRefused = "request-refused",
    TurnAbandoned = "turn-abandoned",
    /// The run began an operation of its own because no door, tick or message carried one to it.
    Unrooted = "unrooted",
    ListenerInOtherUnit = "listener-in-other-unit",
    LeftToOtherHalf = "left-to-other-half",
    ListenGuardRefused = "listen-guard-refused",
    LazyFileNotOpened = "lazy-file-not-opened",
    GuardRejected = "guard-rejected",
    NoMatchingTransition = "no-matching-transition",
    /// An answer to a request made before the trait's current visit began.
    AnswerPredatesVisit = "answer-predates-visit",
});

tags!(HopProcessKind {
    Program = "program",
    Session = "session",
    Row = "row",
    StoreCall = "store-call",
    StoreDriver = "store-driver",
});

tags!(
    /// The kind of `.lolo` construct the kernel decided from; `None` says it decided from no declaration.
    #[derive(Default)]
    DeclaredKind {
        #[default]
        None = "none",
        PageAccess = "page-access",
        PagePlacement = "page-placement",
        PerKey = "per-key",
        StepOwner = "step-owner",
        Guard = "guard",
        Transition = "transition",
        Effect = "effect",
        PolicyRead = "policy-read",
        PolicyCreate = "policy-create",
        PolicyUpdate = "policy-update",
        PolicyDelete = "policy-delete",
        Grant = "grant",
        Listens = "listens",
        Emit = "emit",
        Tick = "tick",
        CallKey = "call-key",
        Mount = "mount",
        StoreDriver = "store-driver",
        /// The hop is the kernel's own mechanics: nothing is decided there, so no line could state it.
        Mechanics = "mechanics",
    }
);

/// The line that chose a trait's owner class, read once with the class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnerLine {
    pub(crate) kind: DeclaredKind,
    pub(crate) page: Option<Arc<str>>,
}

/// A process: its kind and a mark that tells it from the others of its kind (not an order, and not its name).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HopProcess {
    pub kind: HopProcessKind,
    pub ordinal: u32,
}

impl HopProcess {
    pub(crate) fn of(process: &ProcessId) -> Self {
        match process {
            ProcessId::Program => HopProcess { kind: HopProcessKind::Program, ordinal: 0 },
            ProcessId::Session(session) | ProcessId::Part(session, _) => Self::session(session),
            ProcessId::Row(..) => HopProcess { kind: HopProcessKind::Row, ordinal: mark(&process.spelled()) },
            ProcessId::StoreCall(_) => HopProcess { kind: HopProcessKind::StoreCall, ordinal: mark(&process.spelled()) },
            ProcessId::Driver(_) => HopProcess { kind: HopProcessKind::StoreDriver, ordinal: mark(&process.spelled()) },
        }
    }

    /// The process of session `session`, at every site that knows a session by its name.
    pub(crate) fn session(session: &str) -> Self {
        HopProcess { kind: HopProcessKind::Session, ordinal: mark(session) }
    }
}

/// A number that tells one process from another of its kind in every hop of one boot, and is the same wherever the
/// process appears: the process's name hashed under a secret made at boot that never leaves the kernel, so a reader
/// cannot test a guessed name against it. 0 is the program's alone; with no random source every other process reads 1.
fn mark(name: &str) -> u32 {
    static SECRET: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let Some(secret) = SECRET.get_or_init(super::deleted_rows::nonce) else { return 1 };
    let mut keyed = Vec::with_capacity(8 + name.len());
    keyed.extend_from_slice(&secret.to_le_bytes());
    keyed.extend_from_slice(name.as_bytes());
    let digest = orbital_core_base::codec::sha256(&keyed);
    u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]).max(1)
}

/// The construct a hop was decided from and its place in the program.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeclaredBy {
    pub kind: DeclaredKind,
    #[serde(rename = "trait")]
    pub trait_name: Option<String>,
    pub entity: Option<String>,
    pub page: Option<String>,
    pub event: Option<String>,
}

/// [`DeclaredBy`], borrowed.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DeclaredByRef<'a> {
    pub(crate) kind: DeclaredKind,
    pub(crate) trait_name: Option<&'a str>,
    pub(crate) entity: Option<&'a str>,
    pub(crate) page: Option<&'a str>,
    pub(crate) event: Option<&'a str>,
}

fn op_id<S: serde::Serializer>(op: &Option<OpId>, serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(serde::Serialize)]
    struct Wire {
        kernel: u32,
        n: u64,
    }
    serde::Serialize::serialize(&op.map(|op| Wire { kernel: op.kernel(), n: op.number() }), serializer)
}

#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceHop {
    /// Feed order, set at push.
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number"))]
    pub seq: u64,
    /// `None` when the work carried no operation.
    #[serde(serialize_with = "op_id")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "{ kernel: number, n: number } | null"))]
    pub op: Option<OpId>,
    pub boot: String,
    #[serde(serialize_with = "op_id")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "{ kernel: number, n: number } | null"))]
    pub cause: Option<OpId>,
    /// `None` outside a running unit.
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number | null"))]
    pub run: Option<u64>,
    pub unit: Option<u32>,
    pub step: Option<u32>,
    pub effect: Option<u32>,
    pub ask: Option<u32>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number | null"))]
    pub parent: Option<u64>,
    pub kind: HopKind,
    pub process: HopProcess,
    #[serde(rename = "trait")]
    pub trait_name: Option<String>,
    pub event: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub name: Option<String>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number"))]
    pub t_in_ns: u64,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number | null"))]
    pub t_out_ns: Option<u64>,
    pub outcome: HopOutcome,
    pub reason: Option<HopReason>,
    pub replay: u32,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number | null"))]
    pub payload_bytes: Option<u64>,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number | null"))]
    pub frame_bytes: Option<u64>,
    pub rows_cut: Option<u32>,
    pub depth: Option<u32>,
    /// Listeners a fan-out queued.
    pub listeners: Option<u32>,
    /// Operations a frame carried.
    pub ops: Option<u32>,
    pub declared_by: DeclaredBy,
    /// The browser operation a server door hop answers, as the browser's kernel named it: the join of the two halves.
    pub client_ref: Option<String>,
    /// The event of the declared failure route that took a failed call: the program accounted for the failure.
    pub handled_by: Option<String>,
}

/// What a site knows of its hop. `t_in_ns: None` is the instant the hop is written; `process: None` is the turn's own.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct HopFacts<'a> {
    pub(crate) cause: Option<OpId>,
    pub(crate) unit: Option<u32>,
    pub(crate) step: Option<u32>,
    pub(crate) effect: Option<u32>,
    pub(crate) ask: Option<u32>,
    pub(crate) parent: Option<u64>,
    pub(crate) process: Option<HopProcess>,
    pub(crate) trait_name: Option<&'a str>,
    pub(crate) event: Option<&'a str>,
    pub(crate) from: Option<&'a str>,
    pub(crate) to: Option<&'a str>,
    pub(crate) name: Option<&'a str>,
    pub(crate) t_in_ns: Option<u64>,
    pub(crate) t_out_ns: Option<u64>,
    pub(crate) outcome: HopOutcome,
    pub(crate) reason: Option<HopReason>,
    pub(crate) replay: u32,
    pub(crate) payload_bytes: Option<u64>,
    pub(crate) frame_bytes: Option<u64>,
    pub(crate) rows_cut: Option<u32>,
    pub(crate) depth: Option<u32>,
    pub(crate) listeners: Option<u32>,
    pub(crate) ops: Option<u32>,
    pub(crate) declared_by: DeclaredByRef<'a>,
    pub(crate) client_ref: Option<&'a str>,
    pub(crate) handled_by: Option<&'a str>,
}

impl HopFacts<'_> {
    /// The record of these facts, for [`HopFeed::push`]; call it only while the feed is on.
    pub(crate) fn record(&self, kind: HopKind, op: Option<OpId>, run: Option<u64>, process: HopProcess) -> TraceHop {
        let owned = |name: Option<&str>| name.map(str::to_string);
        TraceHop {
            seq: 0,
            op,
            boot: super::live_boot_id(),
            cause: self.cause,
            run,
            unit: self.unit,
            step: self.step,
            effect: self.effect,
            ask: self.ask,
            parent: self.parent,
            kind,
            process: self.process.unwrap_or(process),
            trait_name: owned(self.trait_name),
            event: owned(self.event),
            from: owned(self.from),
            to: owned(self.to),
            name: owned(self.name),
            t_in_ns: self.t_in_ns.unwrap_or_else(now_ns),
            t_out_ns: self.t_out_ns,
            outcome: self.outcome,
            reason: self.reason,
            replay: self.replay,
            payload_bytes: self.payload_bytes,
            frame_bytes: self.frame_bytes,
            rows_cut: self.rows_cut,
            depth: self.depth,
            listeners: self.listeners,
            ops: self.ops,
            declared_by: DeclaredBy {
                kind: match (self.declared_by.kind, kind) {
                    (DeclaredKind::None, kind) if !kind.decides() => DeclaredKind::Mechanics,
                    (declared, _) => declared,
                },
                trait_name: owned(self.declared_by.trait_name),
                entity: owned(self.declared_by.entity),
                page: owned(self.declared_by.page),
                event: owned(self.declared_by.event),
            },
            client_ref: owned(self.client_ref),
            handled_by: owned(self.handled_by),
        }
    }
}

#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HopDropped {
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number"))]
    pub n: u64,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "number"))]
    pub since_seq: u64,
}

/// Everything a subscriber had pending: `{ type: "trace", dropped?, hops }`.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, serde::Serialize)]
pub struct HopBatch {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
    pub dropped: Option<HopDropped>,
    pub hops: Vec<TraceHop>,
}

#[derive(Default)]
struct Pending {
    ok: VecDeque<TraceHop>,
    bad: VecDeque<TraceHop>,
    dropped: Option<HopDropped>,
}

impl Pending {
    fn drop_one(&mut self, seq: u64) {
        let dropped = self.dropped.get_or_insert(HopDropped { n: 0, since_seq: seq });
        dropped.n += 1;
        dropped.since_seq = dropped.since_seq.min(seq);
    }
}

/// One subscriber's bounded queue: full, it loses an ok hop before a bad one.
struct HopQueue {
    pending: Mutex<Pending>,
    capacity: NonZeroUsize,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl HopKind {
    /// Whether the kernel decides anything at a hop of this kind. Sealing a frame, applying one in the browser and
    /// handing a paint to the shell decide nothing.
    fn decides(self) -> bool {
        !matches!(self, HopKind::Sealed | HopKind::Applied | HopKind::PaintAsked)
    }
}

fn is_bad(hop: &TraceHop) -> bool {
    match hop.outcome {
        // A failure its program's declared route took is accounted for.
        HopOutcome::Failed => hop.handled_by.is_none(),
        HopOutcome::Refused | HopOutcome::Dropped => true,
        HopOutcome::Ok | HopOutcome::Parked | HopOutcome::Withheld | HopOutcome::Declined => false,
    }
}

impl HopQueue {
    /// Whether the queue held nothing before: its reader is told once per fill, not once per hop.
    fn offer(&self, hop: TraceHop) -> bool {
        let bad = is_bad(&hop);
        let mut pending = self.pending.lock();
        let was_empty = pending.ok.is_empty() && pending.bad.is_empty() && pending.dropped.is_none();
        if pending.ok.len() + pending.bad.len() >= self.capacity.get() {
            let lost = match pending.ok.pop_front() {
                Some(oldest) => Some(oldest),
                None if bad => pending.bad.pop_front(),
                None => None,
            };
            match lost {
                Some(lost) => pending.drop_one(lost.seq),
                None => {
                    pending.drop_one(hop.seq);
                    return was_empty;
                }
            }
        }
        if bad {
            pending.bad.push_back(hop);
        } else {
            pending.ok.push_back(hop);
        }
        was_empty
    }

    fn take_all(&self) -> Option<HopBatch> {
        let Pending { mut ok, mut bad, dropped } = core::mem::take(&mut *self.pending.lock());
        if ok.is_empty() && bad.is_empty() && dropped.is_none() {
            return None;
        }
        let mut hops = Vec::with_capacity(ok.len() + bad.len());
        loop {
            let from = match (ok.front(), bad.front()) {
                (Some(a), Some(b)) if a.seq < b.seq => &mut ok,
                (Some(_), None) => &mut ok,
                (_, Some(_)) => &mut bad,
                (None, None) => break,
            };
            hops.extend(from.pop_front());
        }
        Some(HopBatch { kind: "trace", dropped, hops })
    }
}

#[derive(Default)]
struct Subscribers {
    queues: Vec<Arc<HopQueue>>,
    seq: u64,
}

/// The readers of one program's hops: its subscribers, and the log where the host's levels ask for
/// [`ns::TRACE_HOP`](orbital_core_base::logging::ns::TRACE_HOP). The program's [`TraceSwitch`] says hops are on
/// exactly while one of them reads.
pub struct HopFeed {
    switch: Arc<TraceSwitch>,
    subscribers: Mutex<Subscribers>,
}

impl HopFeed {
    pub(crate) fn new(switch: Arc<TraceSwitch>) -> Self {
        HopFeed { switch, subscribers: Mutex::default() }
    }

    pub(crate) fn on(&self) -> bool {
        self.switch.hops_on()
    }

    /// `wake` runs when a hop is queued for this subscriber and its queue held nothing, under no lock of the feed.
    pub fn subscribe(self: &Arc<Self>,capacity: NonZeroUsize, wake: Box<dyn Fn() + Send + Sync>) -> HopSubscription {
        let queue = Arc::new(HopQueue { pending: Mutex::default(), capacity, wake });
        let mut subscribers = self.subscribers.lock();
        subscribers.queues.push(Arc::clone(&queue));
        self.switch.hops(true);
        drop(subscribers);
        HopSubscription { feed: Arc::clone(self), queue }
    }

    pub(crate) fn push(&self, mut hop: TraceHop) {
        if hop.op.is_some_and(|op| op.is_untraced()) {
            return;
        }
        let filled: Vec<Arc<HopQueue>> = {
            let mut subscribers = self.subscribers.lock();
            subscribers.seq += 1;
            hop.seq = subscribers.seq;
            subscribers.queues.iter().filter(|queue| queue.offer(hop.clone())).cloned().collect()
        };
        if self.switch.hops_logged() {
            log_hop(&hop);
        }
        for queue in filled {
            (queue.wake)();
        }
    }
}

fn log_hop(hop: &TraceHop) {
    let took_us = hop.t_out_ns.map(|out| out.saturating_sub(hop.t_in_ns) / 1_000);
    tracing::debug!(
        target: orbital_core_base::logging::ns::TRACE_HOP,
        op = hop.op.map(|op| op.number()),
        run = hop.run,
        kind = hop.kind.as_str(),
        process = hop.process.kind.as_str(),
        process_mark = hop.process.ordinal,
        trait_name = hop.trait_name.as_deref(),
        event = hop.event.as_deref(),
        name = hop.name.as_deref(),
        outcome = hop.outcome.as_str(),
        replay = hop.replay,
        in_us = hop.t_in_ns / 1_000,
        took_us,
        "hop",
    );
}

/// One subscription; dropping it unsubscribes.
pub struct HopSubscription {
    feed: Arc<HopFeed>,
    queue: Arc<HopQueue>,
}

impl HopSubscription {
    /// Everything pending, hops in `seq` order; `None` when there is nothing.
    pub fn take_all(&self) -> Option<HopBatch> {
        self.queue.take_all()
    }
}

impl Drop for HopSubscription {
    fn drop(&mut self) {
        let mut subscribers = self.feed.subscribers.lock();
        subscribers.queues.retain(|queue| !Arc::ptr_eq(queue, &self.queue));
        if subscribers.queues.is_empty() {
            self.feed.switch.hops(false);
        }
    }
}

impl RuntimeKernel {
    pub fn hop_feed(&self) -> &Arc<HopFeed> {
        self.settings.hop_feed()
    }

    /// The clock for a site off any turn that times its hop; `None`, and no clock read, while hops are off.
    pub(crate) fn hop_clock(&self) -> Option<u64> {
        self.settings.trace_switch.hops_on().then(now_ns)
    }

    /// Write one hop of `op` in `process` from a site that holds no turn of that work; nothing while hops are off.
    pub(crate) fn hop_of(&self, kind: HopKind, op: Option<OpId>, process: HopProcess, facts: HopFacts<'_>) {
        if !self.settings.trace_switch.hops_on() {
            return;
        }
        self.hop_feed().push(facts.record(kind, op, None, process));
    }
}

impl Turn<'_> {
    /// The clock for a site that times its hop; `None`, and no clock read, while hops are off.
    pub(crate) fn hop_clock(&self) -> Option<u64> {
        self.kernel().settings.trace_switch.hops_on().then(now_ns)
    }

    /// The hop of a declared tick's firing as this process begins to step it, named by the tick's declaration.
    pub(crate) fn tick_hop(&self, trait_name: &str, tick_name: &str) {
        self.hop(HopKind::Tick, HopFacts {
            trait_name: Some(trait_name),
            name: Some(tick_name),
            declared_by: DeclaredByRef { kind: DeclaredKind::Tick, trait_name: Some(trait_name), event: Some(tick_name), ..Default::default() },
            ..Default::default()
        });
    }

    /// Write one hop of the work this turn steps; nothing while hops are off.
    pub(crate) fn hop(&self, kind: HopKind, facts: HopFacts<'_>) {
        if !self.kernel().settings.trace_switch.hops_on() {
            return;
        }
        let op = self.thread_op();
        if op.is_some_and(|op| op.is_untraced()) {
            return;
        }
        let process = match self.acting() {
            Some(process) => HopProcess::of(&process),
            None => match self.thread_session() {
                Some(session) => HopProcess::session(&session),
                None => HopProcess { kind: HopProcessKind::Program, ordinal: 0 },
            },
        };
        self.kernel().hop_feed().push(facts.record(kind, op, self.held_dispatch(), process));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config())
    }

    /// A log that takes lines up to a level, each as its fields' text.
    struct Log {
        level: tracing::Level,
        lines: Arc<Mutex<Vec<String>>>,
    }

    struct Text(String);

    impl tracing::field::Visit for Text {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    impl tracing::Subscriber for Log {
        /// Asked at every line: two tests of one process read at different levels.
        fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }

        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= self.level
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut text = Text(event.metadata().target().to_string());
            event.record(&mut text);
            self.lines.lock().push(text.0);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// What the log holds after one timed step of a kernel made under `level`, and whether its hops are on.
    fn logged_under(level: tracing::Level) -> (Vec<String>, bool) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let on = tracing::subscriber::with_default(Log { level, lines: Arc::clone(&lines) }, || {
            let kernel = kernel();
            kernel.program_turn().hop(HopKind::Step, HopFacts {
                trait_name: Some("Board"),
                event: Some("ADD"),
                t_in_ns: Some(1_000_000),
                t_out_ns: Some(3_500_000),
                ..HopFacts::default()
            });
            drop(subscribe(&kernel, 4));
            kernel.hop_feed().on()
        });
        let hops = lines.lock().iter().filter(|line| line.starts_with(orbital_core_base::logging::ns::TRACE_HOP)).cloned().collect();
        (hops, on)
    }

    #[test]
    fn a_hop_is_one_log_line_where_the_levels_ask_for_it() {
        let (hops, on) = logged_under(tracing::Level::DEBUG);
        assert_eq!(hops.len(), 1, "{hops:?}");
        for part in ["Board", "ADD", "kind=\"step\"", "took_us=2500"] {
            assert!(hops[0].contains(part), "{part} in {}", hops[0]);
        }
        assert!(on, "a subscriber that leaves does not end the log's reading");
    }

    #[test]
    fn control_no_level_asks_for_hops_so_none_is_made() {
        let (hops, on) = logged_under(tracing::Level::INFO);
        assert!(hops.is_empty(), "{hops:?}");
        assert!(!on);
    }

    fn subscribe(kernel: &RuntimeKernel, capacity: usize) -> HopSubscription {
        kernel.hop_feed().subscribe(NonZeroUsize::new(capacity).unwrap(), Box::new(|| {}))
    }

    fn write(kernel: &RuntimeKernel, outcome: HopOutcome) {
        kernel.program_turn().hop(HopKind::Step, HopFacts { outcome, ..HopFacts::default() });
    }

    fn seqs(batch: &HopBatch) -> Vec<u64> {
        batch.hops.iter().map(|hop| hop.seq).collect()
    }

    #[test]
    fn hops_off_reach_no_feed() {
        let kernel = kernel();
        assert!(!kernel.hop_feed().on());
        assert!(kernel.program_turn().hop_clock().is_none());
        write(&kernel, HopOutcome::Ok);
        let subscription = subscribe(&kernel, 4);
        assert!(subscription.take_all().is_none());
        write(&kernel, HopOutcome::Ok);
        assert_eq!(seqs(&subscription.take_all().unwrap()), [1], "the hop written while off took no seq");
    }

    #[test]
    fn hops_are_on_exactly_while_a_subscriber_exists() {
        let kernel = kernel();
        let first = subscribe(&kernel, 1);
        let second = subscribe(&kernel, 1);
        assert!(kernel.hop_feed().on());
        drop(first);
        assert!(kernel.hop_feed().on());
        drop(second);
        assert!(!kernel.hop_feed().on());
        assert_eq!(kernel.settings.trace_switch.read(), (false, false));
    }

    #[test]
    fn a_full_queue_drops_ok_before_bad_and_reports_the_lowest_seq_once() {
        let kernel = kernel();
        let subscription = subscribe(&kernel, 2);
        for outcome in [HopOutcome::Failed, HopOutcome::Ok, HopOutcome::Refused, HopOutcome::Ok] {
            write(&kernel, outcome);
        }
        let batch = subscription.take_all().unwrap();
        assert_eq!(seqs(&batch), [1, 3]);
        assert_eq!(batch.dropped, Some(HopDropped { n: 2, since_seq: 2 }));
        assert!(subscription.take_all().is_none());
    }

    #[test]
    fn a_batch_is_in_seq_order() {
        let kernel = kernel();
        let subscription = subscribe(&kernel, 8);
        for outcome in [HopOutcome::Ok, HopOutcome::Failed, HopOutcome::Ok, HopOutcome::Dropped] {
            write(&kernel, outcome);
        }
        let batch = subscription.take_all().unwrap();
        assert_eq!(seqs(&batch), [1, 2, 3, 4]);
        assert_eq!(batch.dropped, None);
    }
}
