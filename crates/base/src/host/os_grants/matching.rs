//! Path, glob and target matching, and what a grant set allows.

use super::*;

#[cfg(feature = "std")]
/// The absolute path as its `/`-separated segments with `.` dropped and `..` collapsed; `None` for a
/// relative path, a non-UTF-8 segment, a `..` that climbs above the root, or a platform prefix other than a drive
/// letter. A drive-rooted Windows path (`C:\x`, `\\?\C:\x`) is `/C:/x`: its drive is the first segment.
pub(super) fn normalized_segments(path: &Path) -> Option<Vec<String>> {
    let mut segments: Vec<String> = Vec::new();
    let mut rooted = false;
    let mut floor = 0;
    for component in path.components() {
        match component {
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if segments.len() == floor {
                    return None;
                }
                segments.pop();
            }
            Component::Normal(part) => segments.push(part.to_str()?.to_string()),
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) if segments.is_empty() => {
                    segments.push(format!("{}:", char::from(letter.to_ascii_uppercase())));
                    floor = 1;
                }
                _ => return None,
            },
        }
    }
    rooted.then_some(segments)
}

pub(super) fn segment_matches(pattern: &[char], text: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('*', rest)) => (0..=text.len()).any(|skip| segment_matches(rest, &text[skip..])),
        Some(('?', rest)) => text
            .split_first()
            .is_some_and(|(_, tail)| segment_matches(rest, tail)),
        Some((c, rest)) => text
            .split_first()
            .is_some_and(|(t, tail)| t == c && segment_matches(rest, tail)),
    }
}

pub(super) fn segments_match(pattern: &[&str], path: &[String]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| segments_match(rest, &path[skip..])),
        Some((segment, rest)) => path.split_first().is_some_and(|(head, tail)| {
            let pattern_chars: Vec<char> = segment.chars().collect();
            let text_chars: Vec<char> = head.chars().collect();
            segment_matches(&pattern_chars, &text_chars) && segments_match(rest, tail)
        }),
    }
}

/// Where a grant glob or a path is rooted: the filesystem root, the user's home (`~/`) or the directory the host
/// started the program in (`./`). An anchored form matches only a form under the same anchor; a host checks an
/// absolute path against anchored grants through its [`OsAnchors`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Anchor {
    Root,
    Home,
    Start,
}

/// The anchor of `text` and the part after it; `None` for a bare relative path.
pub(super) fn anchor_of(text: &str) -> Option<(Anchor, &str)> {
    if let Some(rest) = text.strip_prefix("~/") {
        Some((Anchor::Home, rest))
    } else if text == "~" {
        Some((Anchor::Home, ""))
    } else if let Some(rest) = text.strip_prefix("./") {
        Some((Anchor::Start, rest))
    } else if text == "." {
        Some((Anchor::Start, ""))
    } else if text.starts_with('/') {
        Some((Anchor::Root, text))
    } else {
        None
    }
}

#[cfg(feature = "std")]
/// [`normalized_segments`] for any anchored form: a home or start form is normalized under its anchor and refused
/// when a `..` climbs above it.
pub(super) fn anchored_segments(path: &Path) -> Option<(Anchor, Vec<String>)> {
    let text = path.to_str()?;
    match anchor_of(text) {
        None if path.is_absolute() => Some((Anchor::Root, normalized_segments(path)?)),
        None => None,
        Some((Anchor::Root, _)) => Some((Anchor::Root, normalized_segments(path)?)),
        Some((anchor, rest)) => {
            let mut segments: Vec<String> = Vec::new();
            for component in Path::new(rest).components() {
                match component {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        segments.pop()?;
                    }
                    Component::Normal(part) => segments.push(part.to_str()?.to_string()),
                    Component::RootDir | Component::Prefix(_) => return None,
                }
            }
            Some((anchor, segments))
        }
    }
}

#[cfg(feature = "std")]
/// Whether `glob` (anchored, no `..`) matches the already-normalized `path` under `anchor`.
pub(super) fn glob_matches(glob: &str, anchor: Anchor, path: &[String]) -> bool {
    let Some((glob_anchor, rest)) = anchor_of(glob) else {
        return false;
    };
    if glob_anchor != anchor {
        return false;
    }
    let pattern: Vec<&str> = rest
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if pattern.contains(&"..") {
        return false;
    }
    segments_match(&pattern, path)
}

/// Whether the anchor-relative `glob` (no `..`) matches the already-normalized relative `path`.
pub(super) fn relative_glob_matches(glob: &str, path: &[String]) -> bool {
    if !valid_relative(glob) {
        return false;
    }
    let pattern: Vec<&str> = glob.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    segments_match(&pattern, path)
}

/// Whether the anchor-relative `glob` (no `..`) can match some path strictly under the normalized directory `root`.
/// A computed path under `root` is then accepted statically and the host checks the glob on the resolved path.
pub(super) fn relative_glob_reaches_under(glob: &str, root: &[String]) -> bool {
    if !valid_relative(glob) {
        return false;
    }
    let pattern: Vec<&str> = glob.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    pattern_reaches_under(&pattern, root)
}

/// Whether the glob segments `pattern` can match some path strictly under the directory segments `root`.
fn pattern_reaches_under(mut pattern: &[&str], root: &[String]) -> bool {
    for segment in root {
        match pattern.split_first() {
            Some((&"**", _)) => return true,
            Some((head, rest)) if segment_matches(&head.chars().collect::<Vec<_>>(), &segment.chars().collect::<Vec<_>>()) => pattern = rest,
            _ => return false,
        }
    }
    !pattern.is_empty()
}

/// The literal suffix of a host-pattern grant host (`*.notify.windows.com` gives `notify.windows.com`): a leading
/// `*.` and at least two more labels of letters, digits, `-` or `_`, the last not all digits. `None` for anything else,
/// including a `*` anywhere but the first label.
pub(super) fn host_pattern_suffix(host: &str) -> Option<&str> {
    let suffix = host.strip_prefix("*.")?;
    let labels: Vec<&str> = suffix.split('.').collect();
    let label = |l: &str| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    (labels.len() >= 2
        && labels.iter().all(|l| label(l))
        && !labels[labels.len() - 1].chars().all(|c| c.is_ascii_digit()))
    .then_some(suffix)
}

/// Whether a grant host covers `host`: an exact name (case-insensitive), or a pattern `*.<suffix>` that `host`
/// matches with exactly one non-empty label before `<suffix>` (the TLS wildcard rule: `*.x.y` covers `a.x.y`, not
/// `a.b.x.y` and not `x.y`). A pattern is never an exact name.
pub(super) fn grant_host_covers(grant_host: &str, host: &str) -> bool {
    if grant_host.contains('*') {
        return host_pattern_suffix(grant_host).is_some_and(|suffix| {
            let host = host.to_ascii_lowercase();
            host.strip_suffix(&suffix.to_ascii_lowercase())
                .and_then(|rest| rest.strip_suffix('.'))
                .is_some_and(|label| {
                    !label.is_empty()
                        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                })
        });
    }
    grant_host.eq_ignore_ascii_case(host)
}

pub(super) fn split_target(target: &str) -> Option<(&str, u16)> {
    let (host, port) = target.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then_some(())?;
    Some((host, port.parse().ok()?))
}

pub(super) fn extend_missing<T: Clone + PartialEq>(into: &mut Vec<T>, from: &[T]) {
    for item in from {
        if !into.contains(item) {
            into.push(item.clone());
        }
    }
}

impl OsGrants {
    pub fn is_empty(&self) -> bool {
        OsGrants { config_gated: Vec::new(), ..self.clone() } == OsGrants::default()
    }

    /// Adds every entry of `other` this set does not already hold; a glob or target already present gains
    /// the other entry's modes or kinds.
    pub fn union(&mut self, other: &OsGrants) {
        for grant in &other.fs {
            match self.fs.iter_mut().find(|g| g.glob == grant.glob) {
                Some(held) => extend_missing(&mut held.modes, &grant.modes),
                None => self.fs.push(grant.clone()),
            }
        }
        for grant in &other.net {
            match self.net.iter_mut().find(|g| g.target == grant.target) {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.net.push(grant.clone()),
            }
        }
        for grant in &other.dev {
            match self.dev.iter_mut().find(|g| g.target == grant.target) {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.dev.push(grant.clone()),
            }
        }
        for grant in &other.mem {
            match self.mem.iter_mut().find(|g| g.target == grant.target) {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.mem.push(grant.clone()),
            }
        }
        for grant in &other.kernel {
            match self.kernel.iter_mut().find(|g| g.target == grant.target) {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.kernel.push(grant.clone()),
            }
        }
        extend_missing(&mut self.ffi, &other.ffi);
        extend_missing(&mut self.config_gated, &other.config_gated);
        for grant in &other.gpu {
            match self.gpu.iter_mut().find(|g| g.target == grant.target) {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.gpu.push(grant.clone()),
            }
        }
        for grant in &other.proc {
            match self.proc.iter_mut().find(|g| g.target == grant.target) {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.proc.push(grant.clone()),
            }
        }
        for grant in &other.sched {
            match self.sched.iter_mut().find(|g| g.target == grant.target) {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.sched.push(grant.clone()),
            }
        }
        for grant in &other.clock {
            match self.clock.iter_mut().find(|g| g.target == grant.target) {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.clock.push(grant.clone()),
            }
        }
        for grant in &other.anchored.fs {
            match self
                .anchored
                .fs
                .iter_mut()
                .find(|g| g.anchor == grant.anchor && g.glob == grant.glob)
            {
                Some(held) => extend_missing(&mut held.modes, &grant.modes),
                None => self.anchored.fs.push(grant.clone()),
            }
        }
        extend_missing(&mut self.anchored.exec, &other.anchored.exec);
        for grant in &other.anchored.net {
            match self
                .anchored
                .net
                .iter_mut()
                .find(|g| g.host == grant.host && g.port == grant.port)
            {
                Some(held) => extend_missing(&mut held.kinds, &grant.kinds),
                None => self.anchored.net.push(grant.clone()),
            }
        }
        extend_missing(&mut self.exec, &other.exec);
        extend_missing(&mut self.env, &other.env);
        extend_missing(&mut self.stdio, &other.stdio);
        extend_missing(&mut self.sys, &other.sys);
        extend_missing(&mut self.desktop, &other.desktop);
        extend_missing(&mut self.credentials, &other.credentials);
        for (store, modes) in &other.kv {
            extend_missing(self.kv.entry(store.clone()).or_default(), modes);
        }
    }

    #[cfg(feature = "std")]
    /// Whether `path` may be used in `mode`. The path is matched lexically (`.`/`..` collapsed, refused when
    /// it escapes the root); symlinks are resolved by the caller, which re-checks the real path.
    pub fn fs_allows(&self, path: &Path, mode: FsMode) -> bool {
        let Some((anchor, segments)) = anchored_segments(path) else {
            return false;
        };
        self.fs
            .iter()
            .any(|g| g.modes.contains(&mode) && glob_matches(&g.glob, anchor, &segments))
    }

    #[cfg(feature = "std")]
    /// [`Self::fs_allows`] for a host holding an absolute `path`: also matched in its `~/` and `./` forms when it lies
    /// under the home or start directory the host knows, so an anchored grant covers it.
    pub fn fs_allows_at(&self, path: &Path, mode: FsMode, anchors: &OsAnchors) -> bool {
        anchors.forms(path).iter().any(|form| self.fs_allows(form, mode))
    }

    #[cfg(feature = "std")]
    /// [`Self::fs_tree_allows`] for a host holding an absolute `root`, as [`Self::fs_allows_at`].
    pub fn fs_tree_allows_at(&self, root: &Path, mode: FsMode, anchors: &OsAnchors) -> bool {
        anchors.forms(root).iter().any(|form| self.fs_tree_allows(form, mode))
    }

    #[cfg(feature = "std")]
    /// Whether every path under the directory `root` may be used in `mode`: a grant that lists the mode, ends in
    /// `/**` and matches `root` itself covers `root` and all it contains. Matched lexically like [`fs_allows`].
    pub fn fs_tree_allows(&self, root: &Path, mode: FsMode) -> bool {
        let Some((anchor, segments)) = anchored_segments(root) else {
            return false;
        };
        self.fs.iter().any(|g| {
            g.modes.contains(&mode) && g.glob.ends_with("/**") && glob_matches(&g.glob, anchor, &segments)
        })
    }

    #[cfg(feature = "std")]
    /// Whether some grant of `mode` can match a path under the directory `root`: what a call whose path is computed
    /// beneath `root` may use, so no such grant is unused. A grant anchored at the home or start directory, or
    /// at `cwd`, is placed by the host, so it is taken as reaching. Read by the unused-grant analysis only.
    pub fn fs_tree_reachable(&self, root: &Path, mode: FsMode) -> bool {
        let Some((anchor, segments)) = anchored_segments(root) else {
            return false;
        };
        self.anchored.fs.iter().any(|g| g.modes.contains(&mode))
            || self.fs.iter().any(|g| {
                g.modes.contains(&mode)
                    && match anchor_of(&g.glob) {
                        Some((Anchor::Root, rest)) if anchor == Anchor::Root => {
                            let pattern: Vec<&str> = rest.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
                            !pattern.contains(&"..") && pattern_reaches_under(&pattern, &segments)
                        }
                        Some((glob_anchor, _)) => glob_anchor != Anchor::Root,
                        None => false,
                    }
            })
    }

    /// The one-grant set that matches exactly what `glob` matches, for reading.
    pub fn read_matcher(glob: &str) -> OsGrants {
        OsGrants {
            fs: vec![FsGrant { glob: glob.to_string(), modes: vec![FsMode::Read] }],
            ..OsGrants::default()
        }
    }

    #[cfg(feature = "std")]
    /// [`Self::read_matcher`] for a pattern the host holds as an absolute path (`C:\x\*` on Windows); `None` for a
    /// form [`normalized_segments`] refuses.
    pub fn host_read_matcher(pattern: &Path) -> Option<OsGrants> {
        normalized_segments(pattern).map(|segments| Self::read_matcher(&super::anchors::rooted(&segments, None)))
    }

    pub fn exec_allows(&self, command: &str) -> bool {
        self.exec.iter().any(|c| c == command)
    }

    pub fn net_allows(&self, host: &str, port: u16, kind: NetKind) -> bool {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        self.net.iter().any(|g| {
            g.kinds.contains(&kind)
                && split_target(&g.target)
                    .is_some_and(|(h, p)| p == port && grant_host_covers(h, host))
        })
    }

    /// Whether a grant of `kind` names `host` at any port: the check for a TLS server name, which carries no port.
    pub fn net_names_host(&self, host: &str, kind: NetKind) -> bool {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        self.net.iter().any(|g| {
            g.kinds.contains(&kind) && split_target(&g.target).is_some_and(|(h, _)| grant_host_covers(h, host))
        })
    }

    /// Whether a grant of one of `kinds` is a host pattern at `port`: what covers a call whose host is chosen per
    /// call. The host itself is checked by [`Self::net_allows`] when the call runs.
    pub fn net_pattern_allows(&self, port: u16, kinds: &[NetKind]) -> bool {
        self.net.iter().any(|g| {
            kinds.iter().any(|k| g.kinds.contains(k))
                && split_target(&g.target).is_some_and(|(h, p)| p == port && host_pattern_suffix(h).is_some())
        }) || self.anchored.net.iter().any(|g| {
            kinds.iter().any(|k| g.kinds.contains(k))
                && matches!(&g.host, NetPart::Anchor(GrantAnchor::Env(_)))
                && matches!(&g.port, NetPart::Literal(text) if text.parse::<u16>().ok() == Some(port))
        })
    }

    /// Whether any net entry of one of `kinds` sits at `port`, literal host or pattern: a call whose host is chosen per
    /// call may connect to any of them, so none is unused. Read by the unused-grant analysis only.
    pub fn net_port_reachable(&self, port: u16, kinds: &[NetKind]) -> bool {
        self.net.iter().any(|g| kinds.iter().any(|k| g.kinds.contains(k)) && split_target(&g.target).is_some_and(|(_, p)| p == port))
            || self.net_pattern_allows(port, kinds)
    }

    /// Whether a grant of `kind` at `port` is the very host pattern `pattern`: what covers a call whose literal host is
    /// that pattern (a dynamic-host client's config host). A concrete host is still checked by [`Self::net_allows`].
    pub fn net_names_pattern(&self, pattern: &str, port: u16, kind: NetKind) -> bool {
        self.net.iter().any(|g| {
            g.kinds.contains(&kind)
                && split_target(&g.target).is_some_and(|(h, p)| p == port && h.eq_ignore_ascii_case(pattern))
        })
    }

    pub fn env_allows(&self, name: &str) -> bool {
        self.env.iter().any(|n| n == name)
    }

    pub fn stdio_allows(&self, kind: StdioKind) -> bool {
        self.stdio.contains(&kind)
    }

    pub fn sys_allows(&self, kind: SysKind) -> bool {
        self.sys.contains(&kind)
    }

    pub fn desktop_allows(&self, kind: DesktopKind) -> bool {
        self.desktop.contains(&kind)
    }

    pub fn credentials_allow(&self, kind: CredentialKind) -> bool {
        self.credentials.contains(&kind)
    }

    /// Whether `resource` may be used for `kind`: a register access lies wholly inside a granted window, an irq line
    /// is granted exactly.
    pub fn dev_allows(&self, resource: &DevResource, kind: DevKind) -> bool {
        self.dev.iter().any(|g| {
            g.kinds.contains(&kind)
                && match (dev_target(&g.target), resource) {
                    (Some(DevTarget::Mmio { base, length }), DevResource::Mmio { base: at, offset, width }) => {
                        matches!(kind, DevKind::Read | DevKind::Write)
                            && at.checked_add(*offset).and_then(|start| start.checked_add(*width)).is_some_and(|end| {
                                *at + *offset >= base && end <= base + length
                            })
                    }
                    (Some(DevTarget::Irq { line }), DevResource::Irq { line: asked }) => {
                        matches!(kind, DevKind::Wait | DevKind::Ack) && line == *asked
                    }
                    _ => false,
                }
        })
    }

    /// Whether an arena may be made (`create`, of `capacity` bytes), released (`free`) or its cells used atomically
    /// (`atomic`): `create` needs a granted `arena:` target at least that large, `free` any granted target listing it,
    /// `atomic` a granted `shared:` target listing it.
    pub fn mem_allows(&self, kind: MemKind, capacity: Option<u64>) -> bool {
        self.mem.iter().any(|g| {
            g.kinds.contains(&kind)
                && match (mem_target(&g.target), kind, capacity) {
                    (Some(MemTarget::Arena { max_bytes }), MemKind::Create, Some(asked)) => asked <= max_bytes,
                    (Some(MemTarget::Arena { .. }), MemKind::Create, None) => false,
                    (Some(MemTarget::Arena { .. } | MemTarget::Shared { .. }), MemKind::Free, _) => true,
                    (Some(MemTarget::Shared { .. }), MemKind::Atomic, _) => true,
                    _ => false,
                }
        })
    }

    /// Whether some `arena:` grant lists `create`: what a call that asks for a capacity it does not state may use.
    pub fn mem_may_create(&self) -> bool {
        self.mem
            .iter()
            .any(|g| g.kinds.contains(&MemKind::Create) && matches!(mem_target(&g.target), Some(MemTarget::Arena { .. })))
    }

    /// Whether a shared arena of `capacity` bytes may be made: a granted `shared:` target at least that large
    /// listing `create`. An `arena:` target never admits it.
    pub fn mem_shared_allows(&self, capacity: Option<u64>) -> bool {
        self.mem.iter().any(|g| {
            g.kinds.contains(&MemKind::Create)
                && matches!((mem_target(&g.target), capacity), (Some(MemTarget::Shared { max_bytes }), Some(asked)) if asked <= max_bytes)
        })
    }

    /// Whether a kernel call of `kind` is granted; `call` names the operator `kernel/apply` is asked to run.
    pub fn kernel_allows(&self, kind: KernelKind, operator: Option<&str>) -> bool {
        self.kernel.iter().any(|g| {
            g.kinds.contains(&kind)
                && kernel_target(&g.target).is_some_and(|target| {
                    target.grants_kind(kind)
                        && match (&target, operator) {
                            (KernelTarget::Apply { .. }, Some(name)) => target.covers(name),
                            (KernelTarget::Apply { .. }, None) => false,
                            _ => true,
                        }
                })
        })
    }

    /// Whether the kv `store` may be used in `mode`: an entry naming it exactly or by a one-segment glob.
    pub fn kv_allows(&self, store: &str, mode: KvMode) -> bool {
        let text: Vec<char> = store.chars().collect();
        self.kv.iter().any(|(glob, modes)| {
            let pattern: Vec<char> = glob.chars().collect();
            modes.contains(&mode) && segment_matches(&pattern, &text)
        })
    }
}

fn glob_segments(glob: &str) -> Option<(Option<Anchor>, Vec<&str>)> {
    let segments: Vec<&str> = glob.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    (!segments.contains(&"..")).then(|| (anchor_of(glob).map(|(anchor, _)| anchor), segments))
}

fn segment_within(outer: &str, inner: &str) -> bool {
    outer == inner
        || (inner != "**"
            && (outer == "*"
                || (!inner.contains(['*', '?']) && segment_matches(&outer.chars().collect::<Vec<_>>(), &inner.chars().collect::<Vec<_>>()))))
}

fn segments_within(outer: &[&str], inner: &[&str]) -> bool {
    match outer.split_first() {
        None => inner.is_empty(),
        Some((&"**", rest)) => rest.is_empty() || (0..=inner.len()).any(|skip| segments_within(rest, &inner[skip..])),
        Some((head, rest)) => inner
            .split_first()
            .is_some_and(|(first, tail)| segment_within(head, first) && segments_within(rest, tail)),
    }
}

/// Whether every path `inner` matches, `outer` matches too. Sound, not complete: a pair it cannot prove is refused.
fn glob_within(outer: &str, inner: &str) -> bool {
    match (glob_segments(outer), glob_segments(inner)) {
        (Some((outer_anchor, outer)), Some((inner_anchor, inner))) => outer_anchor == inner_anchor && segments_within(&outer, &inner),
        _ => false,
    }
}

fn missing_kinds<K: Copy + PartialEq>(held: &[K], asked: &[K], name: impl Fn(K) -> &'static str) -> Vec<&'static str> {
    asked.iter().filter(|kind| !held.contains(kind)).map(|kind| name(*kind)).collect()
}

fn net_target_within(held: &str, asked: &str) -> bool {
    match (split_target(held), split_target(asked)) {
        (Some((held_host, held_port)), Some((asked_host, asked_port))) => {
            held_port == asked_port
                && (held_host.eq_ignore_ascii_case(asked_host)
                    || (host_pattern_suffix(asked_host).is_none() && grant_host_covers(held_host, asked_host)))
        }
        _ => held == asked,
    }
}

fn dev_target_within(held: &str, asked: &str) -> bool {
    match (dev_target(held), dev_target(asked)) {
        (Some(DevTarget::Mmio { base, length }), Some(DevTarget::Mmio { base: at, length: span })) => at >= base && at + span <= base + length,
        (Some(DevTarget::Irq { line }), Some(DevTarget::Irq { line: at })) => line == at,
        _ => held == asked,
    }
}

fn mem_target_within(held: &str, asked: &str) -> bool {
    match (mem_target(held), mem_target(asked)) {
        (Some(MemTarget::Arena { max_bytes }), Some(MemTarget::Arena { max_bytes: at })) => at <= max_bytes,
        (Some(MemTarget::Shared { max_bytes }), Some(MemTarget::Shared { max_bytes: at })) => at <= max_bytes,
        _ => held == asked,
    }
}

fn gpu_target_within(held: &str, asked: &str) -> bool {
    match (gpu_target(held), gpu_target(asked)) {
        (Some(GpuTarget { max_bytes }), Some(GpuTarget { max_bytes: at })) => at <= max_bytes,
        _ => held == asked,
    }
}

fn kernel_target_within(held: &str, asked: &str) -> bool {
    match (kernel_target(held), kernel_target(asked)) {
        (Some(KernelTarget::Apply { pattern }), Some(KernelTarget::Apply { pattern: at })) => {
            pattern == at || pattern.strip_suffix("/*").is_some_and(|namespace| at.strip_prefix(namespace).is_some_and(|rest| rest.starts_with('/') && rest.len() > 1))
        }
        _ => held == asked,
    }
}

/// The admission rule of `program/open`: what the opener refuses, from the grants it holds, the grants it passes and the `env`
/// names it passes. The guest's declared grants are not an input. Each entry is spelled as `covers` spells it.
pub fn open_refusals(held: &OsGrants, passed: Option<&OsGrants>, env_names: &[&str]) -> Vec<String> {
    let mut refused = passed.and_then(|passed| covers(held, passed).err()).unwrap_or_default();
    refused.extend(env_names.iter().filter(|name| !held.env_allows(name)).map(|name| format!("env {name:?}")));
    refused
}

/// Whether `asker`'s grants cover every grant `guest` names: what a kernel may hand a guest kernel it starts. `Err` names
/// each guest grant the asker does not hold, as the program would declare it. Sound, not complete: a glob or pattern the
/// check cannot show contained is refused, never admitted.
pub fn covers(asker: &OsGrants, guest: &OsGrants) -> Result<(), Vec<String>> {
    let mut missing: Vec<String> = Vec::new();
    for grant in &guest.fs {
        let held: Vec<FsMode> = asker.fs.iter().filter(|g| glob_within(&g.glob, &grant.glob)).flat_map(|g| g.modes.iter().copied()).collect();
        for mode in missing_kinds(&held, &grant.modes, FsMode::name) {
            missing.push(format!("fs {:?} [{mode}]", grant.glob));
        }
    }
    for command in guest.exec.iter().filter(|command| !asker.exec.contains(command)) {
        missing.push(format!("exec {command:?}"));
    }
    for grant in &guest.net {
        let held: Vec<NetKind> = asker.net.iter().filter(|g| net_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, NetKind::name) {
            missing.push(format!("net {:?} [{kind}]", grant.target));
        }
    }
    for name in guest.env.iter().filter(|name| !asker.env.contains(name)) {
        missing.push(format!("env {name:?}"));
    }
    for kind in missing_kinds(&asker.stdio, &guest.stdio, StdioKind::name) {
        missing.push(format!("stdio [{kind}]"));
    }
    for kind in missing_kinds(&asker.sys, &guest.sys, SysKind::name) {
        missing.push(format!("sys [{kind}]"));
    }
    for kind in missing_kinds(&asker.desktop, &guest.desktop, DesktopKind::name) {
        missing.push(format!("desktop [{kind}]"));
    }
    for kind in missing_kinds(&asker.credentials, &guest.credentials, CredentialKind::name) {
        missing.push(format!("credentials [{kind}]"));
    }
    for grant in &guest.dev {
        let held: Vec<DevKind> = asker.dev.iter().filter(|g| dev_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, DevKind::name) {
            missing.push(format!("dev {:?} [{kind}]", grant.target));
        }
    }
    for grant in &guest.mem {
        let held: Vec<MemKind> = asker.mem.iter().filter(|g| mem_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, MemKind::name) {
            missing.push(format!("mem {:?} [{kind}]", grant.target));
        }
    }
    for grant in &guest.kernel {
        let held: Vec<KernelKind> = asker.kernel.iter().filter(|g| kernel_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, KernelKind::name) {
            missing.push(format!("kernel {:?} [{kind}]", grant.target));
        }
    }
    for grant in &guest.gpu {
        let held: Vec<GpuKind> = asker.gpu.iter().filter(|g| gpu_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, GpuKind::name) {
            missing.push(format!("gpu {:?} [{kind}]", grant.target));
        }
    }
    for grant in &guest.proc {
        let held: Vec<ProcKind> = asker.proc.iter().filter(|g| g.target == grant.target).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, ProcKind::name) {
            missing.push(format!("proc {:?} [{kind}]", grant.target));
        }
    }
    for grant in &guest.sched {
        let held: Vec<SchedKind> = asker.sched.iter().filter(|g| g.target == grant.target).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, SchedKind::name) {
            missing.push(format!("sched {:?} [{kind}]", grant.target));
        }
    }
    for grant in &guest.clock {
        let held: Vec<ClockKind> = asker.clock.iter().filter(|g| g.target == grant.target).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, ClockKind::name) {
            missing.push(format!("clock {:?} [{kind}]", grant.target));
        }
    }
    for grant in guest.ffi.iter().filter(|grant| !asker.ffi.contains(grant)) {
        missing.push(format!("ffi {:?} {}", grant.library, grant.symbol));
    }
    for (store, modes) in &guest.kv {
        let literal = !store.contains(['*', '?']);
        let held: Vec<KvMode> = asker
            .kv
            .iter()
            .filter(|(glob, _)| *glob == store || glob.as_str() == "*" || (literal && segment_matches(&glob.chars().collect::<Vec<_>>(), &store.chars().collect::<Vec<_>>())))
            .flat_map(|(_, held)| held.iter().copied())
            .collect();
        for mode in missing_kinds(&held, modes, KvMode::name) {
            missing.push(format!("kv {store:?} [{mode}]"));
        }
    }
    for grant in &guest.anchored.fs {
        let held: Vec<FsMode> = asker.anchored.fs.iter().filter(|g| g.anchor == grant.anchor && glob_within(&g.glob, &grant.glob)).flat_map(|g| g.modes.iter().copied()).collect();
        for mode in missing_kinds(&held, &grant.modes, FsMode::name) {
            missing.push(format!("fs {} {:?} [{mode}]", grant.anchor.label(), grant.glob));
        }
    }
    for entry in guest.anchored.exec.iter().filter(|entry| !asker.anchored.exec.contains(entry)) {
        missing.push(format!("exec {} {:?}", entry.anchor.label(), entry.path));
    }
    for grant in &guest.anchored.net {
        let held: Vec<NetKind> = asker.anchored.net.iter().filter(|g| g.host == grant.host && g.port == grant.port).flat_map(|g| g.kinds.iter().copied()).collect();
        for kind in missing_kinds(&held, &grant.kinds, NetKind::name) {
            missing.push(format!("net {} [{kind}]", grant.label()));
        }
    }
    if missing.is_empty() { Ok(()) } else { Err(missing) }
}

fn held_kinds<K: Copy + PartialEq>(held: impl Iterator<Item = K>, asked: &[K]) -> Vec<K> {
    let held: Vec<K> = held.collect();
    asked.iter().copied().filter(|kind| held.contains(kind)).collect()
}

/// `guest` narrowed to what `asker` holds (EXEC-CONC-7 `declared`): each guest grant keeps only the kinds the asker
/// holds over its target, by the same containment [`covers`] checks, and a grant left with none is dropped, so
/// `covers(asker, &narrow(asker, guest))` holds for every grant but the guest's own worklist (`kernel: queue`), which it
/// keeps whatever the asker holds.
pub fn narrow(asker: &OsGrants, guest: &OsGrants) -> OsGrants {
    let mut out = OsGrants::default();
    for grant in &guest.fs {
        let modes = held_kinds(asker.fs.iter().filter(|g| glob_within(&g.glob, &grant.glob)).flat_map(|g| g.modes.iter().copied()), &grant.modes);
        if !modes.is_empty() {
            out.fs.push(FsGrant { glob: grant.glob.clone(), modes });
        }
    }
    out.exec = guest.exec.iter().filter(|command| asker.exec.contains(command)).cloned().collect();
    for grant in &guest.net {
        let kinds = held_kinds(asker.net.iter().filter(|g| net_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.net.push(NetGrant { target: grant.target.clone(), kinds });
        }
    }
    out.env = guest.env.iter().filter(|name| asker.env.contains(name)).cloned().collect();
    out.stdio = held_kinds(asker.stdio.iter().copied(), &guest.stdio);
    out.sys = held_kinds(asker.sys.iter().copied(), &guest.sys);
    out.desktop = held_kinds(asker.desktop.iter().copied(), &guest.desktop);
    out.credentials = held_kinds(asker.credentials.iter().copied(), &guest.credentials);
    for grant in &guest.dev {
        let kinds = held_kinds(asker.dev.iter().filter(|g| dev_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.dev.push(DevGrant { target: grant.target.clone(), kinds });
        }
    }
    for grant in &guest.mem {
        let kinds = held_kinds(asker.mem.iter().filter(|g| mem_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.mem.push(MemGrant { target: grant.target.clone(), kinds });
        }
    }
    for grant in &guest.kernel {
        // The worklist grant reorders only the guest's own worklist, so the guest keeps it (owner 2026-11-24).
        if kernel_target(&grant.target) == Some(KernelTarget::Queue) {
            out.kernel.push(grant.clone());
            continue;
        }
        let kinds = held_kinds(asker.kernel.iter().filter(|g| kernel_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.kernel.push(KernelGrant { target: grant.target.clone(), kinds });
        }
    }
    for grant in &guest.gpu {
        let kinds = held_kinds(asker.gpu.iter().filter(|g| gpu_target_within(&g.target, &grant.target)).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.gpu.push(GpuGrant { target: grant.target.clone(), kinds });
        }
    }
    for grant in &guest.proc {
        let kinds = held_kinds(asker.proc.iter().filter(|g| g.target == grant.target).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.proc.push(ProcGrant { target: grant.target.clone(), kinds });
        }
    }
    for grant in &guest.sched {
        let kinds = held_kinds(asker.sched.iter().filter(|g| g.target == grant.target).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.sched.push(SchedGrant { target: grant.target.clone(), kinds });
        }
    }
    for grant in &guest.clock {
        let kinds = held_kinds(asker.clock.iter().filter(|g| g.target == grant.target).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.clock.push(ClockGrant { target: grant.target.clone(), kinds });
        }
    }
    out.ffi = guest.ffi.iter().filter(|grant| asker.ffi.contains(grant)).cloned().collect();
    for (store, modes) in &guest.kv {
        let literal = !store.contains(['*', '?']);
        let held = asker
            .kv
            .iter()
            .filter(|(glob, _)| *glob == store || glob.as_str() == "*" || (literal && segment_matches(&glob.chars().collect::<Vec<_>>(), &store.chars().collect::<Vec<_>>())))
            .flat_map(|(_, held)| held.iter().copied());
        let modes = held_kinds(held, modes);
        if !modes.is_empty() {
            out.kv.insert(store.clone(), modes);
        }
    }
    for grant in &guest.anchored.fs {
        let modes = held_kinds(asker.anchored.fs.iter().filter(|g| g.anchor == grant.anchor && glob_within(&g.glob, &grant.glob)).flat_map(|g| g.modes.iter().copied()), &grant.modes);
        if !modes.is_empty() {
            out.anchored.fs.push(AnchoredFsGrant { anchor: grant.anchor.clone(), glob: grant.glob.clone(), modes });
        }
    }
    out.anchored.exec = guest.anchored.exec.iter().filter(|entry| asker.anchored.exec.contains(entry)).cloned().collect();
    for grant in &guest.anchored.net {
        let kinds = held_kinds(asker.anchored.net.iter().filter(|g| g.host == grant.host && g.port == grant.port).flat_map(|g| g.kinds.iter().copied()), &grant.kinds);
        if !kinds.is_empty() {
            out.anchored.net.push(AnchoredNetGrant { host: grant.host.clone(), port: grant.port.clone(), kinds });
        }
    }
    out
}

/// `a` and `b` together: every grant of either.
pub fn union(a: &OsGrants, b: &OsGrants) -> OsGrants {
    let mut out = a.clone();
    out.fs.extend(b.fs.iter().cloned());
    out.exec.extend(b.exec.iter().filter(|c| !a.exec.contains(c)).cloned());
    out.net.extend(b.net.iter().cloned());
    out.env.extend(b.env.iter().filter(|n| !a.env.contains(n)).cloned());
    out.stdio.extend(b.stdio.iter().filter(|k| !a.stdio.contains(k)).copied());
    out.sys.extend(b.sys.iter().filter(|k| !a.sys.contains(k)).copied());
    out.desktop.extend(b.desktop.iter().filter(|k| !a.desktop.contains(k)).copied());
    out.credentials.extend(b.credentials.iter().filter(|k| !a.credentials.contains(k)).copied());
    out.dev.extend(b.dev.iter().cloned());
    out.mem.extend(b.mem.iter().cloned());
    out.kernel.extend(b.kernel.iter().cloned());
    out.gpu.extend(b.gpu.iter().cloned());
    out.proc.extend(b.proc.iter().cloned());
    out.sched.extend(b.sched.iter().cloned());
    out.clock.extend(b.clock.iter().cloned());
    out.ffi.extend(b.ffi.iter().filter(|g| !a.ffi.contains(g)).cloned());
    for (store, modes) in &b.kv {
        let held = out.kv.entry(store.clone()).or_default();
        held.extend(modes.iter().filter(|m| !held.contains(m)).copied().collect::<Vec<_>>());
    }
    out.anchored.fs.extend(b.anchored.fs.iter().cloned());
    out.anchored.exec.extend(b.anchored.exec.iter().filter(|e| !a.anchored.exec.contains(e)).cloned());
    out.anchored.net.extend(b.anchored.net.iter().cloned());
    out
}

/// The `declared` egress origins an opener holding `held` also holds, by the exact scheme, host and port match an `os/fetch`
/// is held to: a guest program never reaches an origin its opener cannot (EXEC-CONC-7).
pub fn narrow_egress(held: &[String], declared: &[String]) -> Vec<String> {
    declared.iter().filter(|origin| crate::http_wire::origin_allowed(origin, held)).cloned().collect()
}

/// `schema`'s own `egress` narrowed to what the opener holds; a program that declares none still declares none.
pub fn narrow_program_egress(schema: &mut crate::schema::types::OrbitalSchema, held: &[String]) {
    schema.egress = schema.egress.take().map(|declared| narrow_egress(held, &declared));
}

/// What a guest opened with `declared` holds (EXEC-CONC-7): each orbital's declared grants and the app level's narrowed
/// to `held`, with `passed` added at the app level.
pub fn narrow_program_grants(schema: &mut crate::schema::types::OrbitalSchema, held: &OsGrants, passed: &OsGrants) {
    let app = schema.os_grants.as_ref().map(|declared| narrow(held, declared)).unwrap_or_default();
    schema.os_grants = Some(union(passed, &app));
    for orbital in schema.orbitals.iter_mut() {
        orbital.os_grants = orbital.os_grants.as_ref().map(|declared| narrow(held, declared));
    }
}
