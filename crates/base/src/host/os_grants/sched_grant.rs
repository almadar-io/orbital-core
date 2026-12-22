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

grant_family!("sched", SchedGrant, SchedKind, SchedTarget, sched_target {
    Introspect => "introspect" [Read],
    Queue => "queue" [Push, Take, Run, Steal, Park, Unpark],
});

impl OsGrants {
    /// Whether a grant on the target `kind` belongs to lists `kind`.
    pub fn sched_allows(&self, kind: SchedKind) -> bool {
        SchedGrant::allows(&self.sched, kind)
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
