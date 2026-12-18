//! The `sched` grant: what a program may read of the scheduler its kernel runs on, and the queue acts it may make on it
//! (EXEC-METAL-8).

use super::*;

/// What a sched call does: `read` the slots, queues and recorded schedule; `push` a process on a run queue, `take` the
/// process off a queue without running it, `run` a process taken, `steal` one between queues, `park` and `unpark` a process.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SchedKind {
    Read,
    Push,
    Take,
    Run,
    Steal,
    Park,
    Unpark,
}

named_kinds!(SchedKind {
    Read => "read",
    Push => "push",
    Take => "take",
    Run => "run",
    Steal => "steal",
    Park => "park",
    Unpark => "unpark",
});

/// A sched capability and the kinds of access it grants: `introspect` (`read`) and `queue` (`push`, `take`, `run`, `steal`,
/// `park`, `unpark`).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedGrant {
    pub target: String,
    pub kinds: Vec<SchedKind>,
}

/// What a `sched` grant's target names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedTarget {
    Introspect,
    Queue,
}

impl SchedTarget {
    /// The `.lolo` / `.orb` spelling.
    pub fn name(self) -> &'static str {
        match self {
            SchedTarget::Introspect => "introspect",
            SchedTarget::Queue => "queue",
        }
    }
}

impl SchedKind {
    /// The one target that lists this kind.
    pub fn target(self) -> SchedTarget {
        match self {
            SchedKind::Read => SchedTarget::Introspect,
            SchedKind::Push | SchedKind::Take | SchedKind::Run | SchedKind::Steal | SchedKind::Park | SchedKind::Unpark => SchedTarget::Queue,
        }
    }
}

/// The capability a `sched` grant target names; `None` for any target but `introspect` and `queue`.
pub fn sched_target(target: &str) -> Option<SchedTarget> {
    [SchedTarget::Introspect, SchedTarget::Queue].into_iter().find(|known| known.name() == target)
}

impl OsGrants {
    /// Whether a grant on the target `kind` belongs to lists `kind`.
    pub fn sched_allows(&self, kind: SchedKind) -> bool {
        self.sched.iter().any(|g| g.kinds.contains(&kind) && sched_target(&g.target) == Some(kind.target()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(target: &str, kinds: &[SchedKind]) -> OsGrants {
        OsGrants { sched: vec![SchedGrant { target: target.to_string(), kinds: kinds.to_vec() }], ..OsGrants::default() }
    }

    #[test]
    fn a_kind_is_allowed_only_under_its_own_target() {
        assert!(held("queue", &[SchedKind::Push]).sched_allows(SchedKind::Push));
        assert!(held("introspect", &[SchedKind::Read]).sched_allows(SchedKind::Read));
        assert!(!held("introspect", &[SchedKind::Push]).sched_allows(SchedKind::Push), "edge: push listed under introspect");
        assert!(!held("queue", &[SchedKind::Push]).sched_allows(SchedKind::Take), "control: a kind not listed");
        assert!(!held("queue", &[SchedKind::Read]).sched_allows(SchedKind::Read), "control: read listed under queue");
    }

    #[test]
    fn every_kind_belongs_to_one_named_target() {
        for kind in SchedKind::ALL {
            assert_eq!(sched_target(kind.target().name()), Some(kind.target()), "{}", kind.name());
        }
        assert_eq!(sched_target("mailbox"), None);
    }
}
