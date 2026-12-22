//! The program's `os/` grants (`docs/Almadar_OS_Operators.md` §4): closed by default, matched by pure
//! total functions. The native answerer re-checks them after `realpath`; the validator reads the same data.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

#[cfg(feature = "std")]
use crate::os::{OsError, OsErrorKind};
use crate::os::OsOp;
use crate::schema::sexpr::SExpression;
use crate::value::Value;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(feature = "std")]
use std::path::{Component, Path, PathBuf};

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FsMode {
    Read,
    Write,
    Create,
    Remove,
    Meta,
}

/// What a `kv/` call does to a store: `read` (get, scan) or `write` (put, delete, batch).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KvMode {
    Read,
    Write,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetKind {
    Tcp,
    Udp,
    Listen,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StdioKind {
    In,
    Out,
    Err,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SysKind {
    Cpu,
    Memory,
    Disk,
    Network,
    PowerState,
    Identity,
    /// `os/process-list`: every process of the machine, with its command line.
    Processes,
    /// `os/kill` of the host's own pid: a program ending or signalling its own process (P-022, a served program's restart).
    SelfSignal,
    /// `os/kill` of a process the program did not spawn, owned by the user it runs as (owner ruling 2026-11-11).
    ProcessSignal,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DesktopKind {
    Notify,
    Speak,
    Brightness,
    Volume,
    Power,
}

macro_rules! named_kinds {
    ($ty:ident { $($variant:ident => $name:literal),+ $(,)? }) => {
        impl $ty {
            /// Every kind, in declaration order.
            pub const ALL: &'static [$ty] = &[$($ty::$variant),+];

            /// The `.lolo` / `.orb` spelling.
            pub fn name(self) -> &'static str {
                match self { $($ty::$variant => $name),+ }
            }
        }
    };
}

/// What a program may do with the credential store beyond the declared-credential asks: `admin` is the raw
/// `credential-list|set|remove|test|mode|rotate` operators.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialKind {
    Admin,
}

/// What a device call does: read or write a register in an `mmio` window, wait for or acknowledge an `irq` line.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DevKind {
    Read,
    Write,
    Wait,
    Ack,
}

/// What a memory call does: make an arena (`create`), or release one and the blocks in it (`free`).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemKind {
    Create,
    Free,
    Atomic,
}

/// What a kernel call does: `call` an operator by computed name, `reorder` the worklist, `read` the kernel's own state,
/// or `spawn` a guest kernel.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KernelKind {
    Call,
    Reorder,
    Read,
    Spawn,
    /// `guest` only: a live guest keeps every grant it declares (EXEC-CONC-7), unnarrowed.
    Declared,
    /// `guest` only: a guest opened with `program: true` is answered by the opener's program port (EXEC-CONC-7).
    Program,
    /// `guest` only: `kernel/step` fires one transition of an open guest (EXEC-METAL-7).
    Step,
}

named_kinds!(MemKind { Create => "create", Free => "free", Atomic => "atomic" });
named_kinds!(KernelKind { Call => "call", Reorder => "reorder", Read => "read", Spawn => "spawn", Declared => "declared", Program => "program", Step => "step" });
named_kinds!(FsMode { Read => "read", Write => "write", Create => "create", Remove => "remove", Meta => "meta" });
named_kinds!(KvMode { Read => "read", Write => "write" });
named_kinds!(NetKind { Tcp => "tcp", Udp => "udp", Listen => "listen" });
named_kinds!(CredentialKind { Admin => "admin" });
named_kinds!(DevKind { Read => "read", Write => "write", Wait => "wait", Ack => "ack" });
named_kinds!(StdioKind { In => "in", Out => "out", Err => "err" });
named_kinds!(SysKind {
    Cpu => "cpu",
    Memory => "memory",
    Disk => "disk",
    Network => "network",
    PowerState => "power-state",
    Identity => "identity",
    Processes => "processes",
    SelfSignal => "self-signal",
    ProcessSignal => "process-signal",
});
named_kinds!(DesktopKind {
    Notify => "notify",
    Speak => "speak",
    Brightness => "brightness",
    Volume => "volume",
    Power => "power",
});

/// One thing an `os/` or `kv/` call needs from the grants, as the operator table declares it (`grant` in the
/// operator table): the access and which positional arguments hold the path, host, store or line. Reading the
/// literal arguments, anchors and glob matching are the kernel's.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum OsGrantNeed {
    Fs { access: FsMode, path: usize },
    FsGlob { glob: usize },
    FsOpen { path: usize, flags: usize },
    Exec { command: usize, options: usize },
    Env { name: usize },
    Stdio { access: StdioKind },
    Net {
        access: Vec<NetKind>,
        host: usize,
        #[serde(default)]
        port: Option<usize>,
    },
    Sys { access: SysKind },
    /// A signal sent to the process at `pid`: it is the program's own process when that value is its own pid, which
    /// the kernel allows only under `sys: [self-signal]`, and a process the program did not spawn only under
    /// `sys: [process-signal]`. Never a requirement (a spawned child needs no grant); both grants are possibly used
    /// by any call whose `pid` is not a literal number.
    SelfSignal { pid: usize },
    Desktop { access: DesktopKind },
    Kv { access: KvMode, store: usize },
    Mmio { access: DevKind, base: usize, offset: usize, width: usize },
    Irq { access: DevKind, line: usize },
    Mem {
        access: MemKind,
        #[serde(default)]
        capacity: Option<usize>,
        /// The argument holding the arena kind: a literal `"shared"` is checked against `shared:` targets.
        #[serde(default, rename = "arenaKind")]
        arena_kind: Option<usize>,
        /// The argument holding a literal command list: each entry names its own need (`arena-new`, `arena-drop`, an atomic).
        #[serde(default)]
        commands: Option<usize>,
    },
    /// `commands` (`kernel/submit`) is the argument holding a literal command list: each entry's key names what it needs.
    Kernel { access: KernelKind, #[serde(default)] operator: Option<usize>, #[serde(default)] commands: Option<usize> },
    Ffi { library: usize, symbol: usize },
    /// A gpu call: `commands` is the argument holding a literal command list, each entry of which names the kind of
    /// work it needs (`compute` or `render`).
    Gpu {
        access: GpuKind,
        #[serde(default)]
        commands: Option<usize>,
    },
    /// A proc call: a read of the process table or the step's own process, or a lifecycle or mailbox act. `commands`
    /// (`proc/submit`) is the argument holding a literal command list: each entry's key names what it needs.
    Proc {
        access: ProcKind,
        #[serde(default)]
        commands: Option<usize>,
    },
    /// A sched call: a read of the slots, queues or recorded schedule, or a queue act. `commands` (`sched/submit`) is
    /// the argument holding a literal command list: each entry's key names what it needs.
    Sched {
        access: SchedKind,
        #[serde(default)]
        commands: Option<usize>,
    },
    /// A clock call: a read of the armed table or next wake, or a deadline arm or cancel. `commands` (`clock/submit`)
    /// is the argument holding a literal command list: each entry's key names what it needs.
    Clock {
        access: ClockKind,
        #[serde(default)]
        commands: Option<usize>,
    },
}

/// The needs the installed operator table declares for `op`; empty for a call on a handle, whose grant was checked
/// where the handle was made.
pub fn os_grant_needs(op: OsOp) -> &'static [OsGrantNeed] {
    crate::language::registry::get_operator(op.name())
        .and_then(|operator| operator.grant.as_deref())
        .unwrap_or_else(|| panic!("the operator table declares no `grant` for `{}`", op.name()))
}

/// [`os_grant_needs`] for a running kernel: the typed language-data error when no operator table is installed.
pub fn try_os_grant_needs(op: OsOp) -> Result<&'static [OsGrantNeed], crate::language_data::LanguageDataError> {
    op.try_table_entry()?.grant.as_deref().ok_or_else(|| crate::language_data::LanguageDataError::Invalid {
        path: Default::default(),
        reason: format!("the operator table declares no `grant` for `{}`", op.name()),
    })
}

/// A path glob (`**` any number of segments, `*` and `?` within one) and the modes it grants.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsGrant {
    pub glob: String,
    pub modes: Vec<FsMode>,
}

/// An exact `host:port` and the kinds of traffic it grants.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetGrant {
    pub target: String,
    pub kinds: Vec<NetKind>,
}

/// A device resource and the kinds of access it grants: `mmio:<base>+<length>` (a register window) or
/// `irq:<line>`, numbers decimal or `0x` hex.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevGrant {
    pub target: String,
    pub kinds: Vec<DevKind>,
}

/// The device resource a call touches: `width` bytes at `offset` into the window based at `base`, or an irq line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "resource", rename_all = "kebab-case")]
pub enum DevResource {
    Mmio { base: u64, offset: u64, width: u64 },
    Irq { line: u64 },
}

/// What a `dev` grant's target names: a register window or an interrupt line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevTarget {
    Mmio { base: u64, length: u64 },
    Irq { line: u64 },
}

fn dev_number(text: &str) -> Option<u64> {
    match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// The window or line a `dev` grant target names; `None` for a target that names neither.
pub fn dev_target(target: &str) -> Option<DevTarget> {
    if let Some(window) = target.strip_prefix("mmio:") {
        let (base, length) = window.split_once('+')?;
        let (base, length) = (dev_number(base)?, dev_number(length)?);
        (length > 0 && base.checked_add(length).is_some()).then_some(DevTarget::Mmio { base, length })
    } else {
        target.strip_prefix("irq:").and_then(dev_number).map(|line| DevTarget::Irq { line })
    }
}

/// A memory resource and the kinds of access it grants: `arena:<maxBytes>`, an arena of at most that capacity.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemGrant {
    pub target: String,
    pub kinds: Vec<MemKind>,
}

/// What a `mem` grant's target names: an arena bounded by `max_bytes`, or a shared arena (also holding atomic cells)
/// bounded by `max_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemTarget {
    Arena { max_bytes: u64 },
    Shared { max_bytes: u64 },
}

/// The arena a `mem` grant target names; `None` for a target that is not `arena:<positive decimal>` or
/// `shared:<positive decimal>`.
pub fn mem_target(target: &str) -> Option<MemTarget> {
    let (shared, digits) = match (target.strip_prefix("arena:"), target.strip_prefix("shared:")) {
        (Some(digits), _) => (false, digits),
        (_, Some(digits)) => (true, digits),
        _ => return None,
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|max| *max > 0).map(|max_bytes| {
        if shared {
            MemTarget::Shared { max_bytes }
        } else {
            MemTarget::Arena { max_bytes }
        }
    })
}

/// A kernel capability and the kinds of access it grants: `apply:<pattern>` (`call`), `queue` (`reorder`),
/// `introspect` (`read`) or `guest` (`spawn`).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelGrant {
    pub target: String,
    pub kinds: Vec<KernelKind>,
}

/// What a `kernel` grant's target names: the operators `kernel/apply` may call (an exact name, or `ns/*` for every
/// operator of a namespace), the worklist, the kernel's own state, or guest kernels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelTarget {
    Apply { pattern: String },
    Queue,
    Introspect,
    Guest,
}

impl KernelTarget {
    /// Whether a grant of this target may name `kind`: its own, and for `guest` also `declared`, `program` and `step`.
    pub fn grants_kind(&self, kind: KernelKind) -> bool {
        kind == self.kind() || (*self == KernelTarget::Guest && matches!(kind, KernelKind::Declared | KernelKind::Program | KernelKind::Step))
    }

    /// The one kind a target grants.
    pub fn kind(&self) -> KernelKind {
        match self {
            KernelTarget::Apply { .. } => KernelKind::Call,
            KernelTarget::Queue => KernelKind::Reorder,
            KernelTarget::Introspect => KernelKind::Read,
            KernelTarget::Guest => KernelKind::Spawn,
        }
    }

    /// Whether an `apply` target covers the operator `name`; false for every other target.
    pub fn covers(&self, name: &str) -> bool {
        match self {
            KernelTarget::Apply { pattern } => match pattern.strip_suffix("/*") {
                Some(namespace) => name.strip_prefix(namespace).is_some_and(|rest| rest.starts_with('/') && rest.len() > 1),
                None => pattern == name,
            },
            _ => false,
        }
    }
}

/// The capability a `kernel` grant target names; `None` for a target that is none of `apply:<pattern>`, `queue`,
/// `introspect`, `guest`, or whose pattern is not an operator name or `<namespace>/*`.
pub fn kernel_target(target: &str) -> Option<KernelTarget> {
    match target {
        "queue" => return Some(KernelTarget::Queue),
        "introspect" => return Some(KernelTarget::Introspect),
        "guest" => return Some(KernelTarget::Guest),
        _ => {}
    }
    let pattern = target.strip_prefix("apply:")?;
    let plain = |text: &str| !text.is_empty() && !text.contains(['*', ':']) && !text.chars().any(char::is_whitespace);
    let well_formed = match pattern.strip_suffix("/*") {
        Some(namespace) => plain(namespace) && !namespace.ends_with('/'),
        None => plain(pattern) && !pattern.starts_with('/') && !pattern.ends_with('/'),
    };
    well_formed.then(|| KernelTarget::Apply { pattern: pattern.to_string() })
}

/// Where an anchored grant or path is rooted, resolved once when the host boots: the directory of the running
/// executable, the directory the program was invoked in, or the value of an environment variable, which must be an
/// absolute path.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantAnchor {
    /// The running executable itself: a command, never a directory.
    Exe,
    ExeDir,
    Cwd,
    Env(String),
}

impl GrantAnchor {
    /// The `.lolo` spelling: `exe`, `exe-dir`, `cwd` or `env NAME`.
    pub fn label(&self) -> String {
        match self {
            GrantAnchor::Exe => "exe".to_string(),
            GrantAnchor::ExeDir => "exe-dir".to_string(),
            GrantAnchor::Cwd => "cwd".to_string(),
            GrantAnchor::Env(name) => format!("env {name}"),
        }
    }
}

/// A glob relative to its anchor and the modes it grants.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnchoredFsGrant {
    pub anchor: GrantAnchor,
    pub glob: String,
    pub modes: Vec<FsMode>,
}

/// A command at an anchor: `path` under it, or with no `path` the anchor's own value (an `env` anchor naming the
/// executable itself).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnchoredExec {
    pub anchor: GrantAnchor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// One half of an anchored `net` target: a literal host or port, or an `env` anchor whose boot value is it.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetPart {
    Literal(String),
    Anchor(GrantAnchor),
}

impl NetPart {
    pub fn label(&self) -> String {
        match self {
            NetPart::Literal(text) => format!("{text:?}"),
            NetPart::Anchor(anchor) => anchor.label(),
        }
    }
}

/// A `net` target whose host, port or both come from an anchor, and the kinds of traffic it grants.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnchoredNetGrant {
    pub host: NetPart,
    pub port: NetPart,
    pub kinds: Vec<NetKind>,
}

impl AnchoredNetGrant {
    fn label(&self) -> String {
        format!("{}, {}", self.host.label(), self.port.label())
    }
}

/// The `fs`, `exec` and `net` entries rooted at an anchor. They match nothing until a host resolves them
/// ([`OsGrants::resolve_anchors`]) into plain entries.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AnchoredGrants {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<AnchoredFsGrant>>"))]
    pub fs: Vec<AnchoredFsGrant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<AnchoredExec>>"))]
    pub exec: Vec<AnchoredExec>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<AnchoredNetGrant>>"))]
    pub net: Vec<AnchoredNetGrant>,
}

impl AnchoredGrants {
    pub fn is_empty(&self) -> bool {
        self.fs.is_empty() && self.exec.is_empty() && self.net.is_empty()
    }
}

/// Every grant a program declares; the default grants nothing.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OsGrants {
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<FsGrant>>"))]
    pub fs: Vec<FsGrant>,
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<String>>"))]
    pub exec: Vec<String>,
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<NetGrant>>"))]
    pub net: Vec<NetGrant>,
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<String>>"))]
    pub env: Vec<String>,
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<StdioKind>>"))]
    pub stdio: Vec<StdioKind>,
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<SysKind>>"))]
    pub sys: Vec<SysKind>,
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<DesktopKind>>"))]
    pub desktop: Vec<DesktopKind>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<DevGrant>>"))]
    pub dev: Vec<DevGrant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<MemGrant>>"))]
    pub mem: Vec<MemGrant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<KernelGrant>>"))]
    pub kernel: Vec<KernelGrant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<FfiGrant>>"))]
    pub ffi: Vec<FfiGrant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<GpuGrant>>"))]
    pub gpu: Vec<GpuGrant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<ProcGrant>>"))]
    pub proc: Vec<ProcGrant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<SchedGrant>>"))]
    pub sched: Vec<SchedGrant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<ClockGrant>>"))]
    pub clock: Vec<ClockGrant>,
    /// `credentials: [admin]`: the raw credential-store operators, closed unless declared.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<CredentialKind>>"))]
    pub credentials: Vec<CredentialKind>,
    /// `kv: { <store>: [read, write] }`: a store name, or a `*`/`?` glob over one, and the modes it grants.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<BTreeMap<String, Vec<KvMode>>>"))]
    pub kv: BTreeMap<String, Vec<KvMode>>,
    #[serde(skip_serializing_if = "AnchoredGrants::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<AnchoredGrants>"))]
    pub anchored: AnchoredGrants,
    /// What `os/` calls need that sit behind a transition guard reading `@config`, stamped by the inline phase before
    /// it folds the knobs to their defaults: under some knob value those calls run, so the entries that cover them
    /// are used even when the folded guard looks statically false. It never makes an entry required.
    #[serde(default, rename = "configGated", skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(skip))]
    pub config_gated: Vec<ConfigGatedUse>,
}

/// One need reached only behind a guard that reads `@config` knobs, with the knobs it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigGatedUse {
    pub need: OsRequirement,
    pub knobs: Vec<String>,
}

/// A family of `{ target, kinds }` grants in which each kind belongs to one named target.
trait GrantFamily: Clone {
    type Kind: Copy + PartialEq + 'static;
    type Target: Copy + PartialEq + 'static;
    /// The `OsGrants` field, as findings spell it.
    const FAMILY: &'static str;
    const TARGETS: &'static [Self::Target];
    fn entry(resource: String, kinds: Vec<Self::Kind>) -> Self;
    fn resource(&self) -> &str;
    fn kinds(&self) -> &[Self::Kind];
    fn kinds_mut(&mut self) -> &mut Vec<Self::Kind>;
    fn kind_name(kind: Self::Kind) -> &'static str;
    fn target_name(target: Self::Target) -> &'static str;
    fn owner(kind: Self::Kind) -> Self::Target;

    fn named(resource: &str) -> Option<Self::Target> {
        Self::TARGETS.iter().copied().find(|target| Self::target_name(*target) == resource)
    }

    fn allows(held: &[Self], kind: Self::Kind) -> bool {
        held.iter().any(|g| g.kinds().contains(&kind) && Self::named(g.resource()) == Some(Self::owner(kind)))
    }
}

macro_rules! grant_family {
    ($family:literal, $grant:ident, $kind_ty:ident, $target_ty:ident, $lookup:ident { $($variant:ident => $name:literal [$($kind:ident),+]),+ $(,)? }) => {
        #[doc = concat!("What a `", $family, "` grant's target names.")]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $target_ty {
            $($variant),+
        }

        impl $target_ty {
            /// The `.lolo` / `.orb` spelling.
            pub fn name(self) -> &'static str {
                match self { $($target_ty::$variant => $name),+ }
            }
        }

        impl $kind_ty {
            /// The one target that lists this kind.
            pub fn target(self) -> $target_ty {
                match self { $($($kind_ty::$kind)|+ => $target_ty::$variant),+ }
            }
        }

        #[doc = concat!("The capability a `", $family, "` grant target names; `None` for any other text.")]
        pub fn $lookup(target: &str) -> Option<$target_ty> {
            <$grant as GrantFamily>::named(target)
        }

        impl GrantFamily for $grant {
            type Kind = $kind_ty;
            type Target = $target_ty;
            const FAMILY: &'static str = $family;
            const TARGETS: &'static [$target_ty] = &[$($target_ty::$variant),+];
            fn entry(resource: String, kinds: Vec<$kind_ty>) -> Self {
                Self { target: resource, kinds }
            }
            fn resource(&self) -> &str {
                &self.target
            }
            fn kinds(&self) -> &[$kind_ty] {
                &self.kinds
            }
            fn kinds_mut(&mut self) -> &mut Vec<$kind_ty> {
                &mut self.kinds
            }
            fn kind_name(kind: $kind_ty) -> &'static str {
                kind.name()
            }
            fn target_name(target: $target_ty) -> &'static str {
                target.name()
            }
            fn owner(kind: $kind_ty) -> $target_ty {
                kind.target()
            }
        }
    };
}

/// The `OsGrants` fields whose union, cover, narrowing, atoms and problems are the generic family loops.
macro_rules! each_family {
    ($apply:ident) => {
        $apply!(proc);
        $apply!(sched);
        $apply!(clock);
    };
}

mod matching;
mod anchors;
mod config_env;
mod entries;
mod ffi;
mod gpu;
mod proc_grant;
mod sched_grant;
mod clock_grant;
mod requirements;
mod static_check;
#[cfg(feature = "wgsl")]
pub mod gpu_bindings;
mod table;
pub use table::OsGrantTable;
pub use gpu::{gpu_target, GpuGrant, GpuKind, GpuTarget};
pub use proc_grant::{proc_target, ProcGrant, ProcKind, ProcTarget};
pub use sched_grant::{sched_target, SchedGrant, SchedKind, SchedTarget};
pub use clock_grant::{clock_target, ClockGrant, ClockKind, ClockTarget};
pub use ffi::{parse_ffi_signature, FfiGrant, FfiRet, FfiSignature, FfiType, FFI_MAX_PARAMS};
pub use static_check::{config_values, OsGrantFinding, OsGrantFindingCode, OsGrantPass, OsGrantVia, OsGrantsReport};
use matching::*;
pub use matching::{covers, open_refusals, narrow, narrow_egress, narrow_program_egress, narrow_program_grants, union};
use anchors::*;
pub use config_env::{config_env_findings, is_env_value, resolve_config_env, ConfigEnvCode, ConfigEnvFinding, CONFIG_ENV_KEY};
pub use anchors::{anchored_sexpr, AnchoredPath,EntryProblem, EnvSnapshot, GrantAtom, NonLiteralAnchor, OsAnchors};
#[cfg(feature = "std")]
pub use anchors::ToolPaths;
pub use requirements::{
    anchored_arg_positions, anchored_net_args, concat_static_prefix, need_of, os_requirements,
    os_possible_uses, os_requirements_deferring, requirement_target_positions, resolve_anchored_args, OsRequirement,
};

#[cfg(test)]
mod tests;
