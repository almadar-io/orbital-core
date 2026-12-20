//! The `clock` grant: what a program may read of the kernel's armed clock, and the deadlines it may arm and cancel on it
//! (EXEC-METAL-9).

use super::*;

/// What a clock call does: `read` the armed table and next wake; `arm` a deadline that delivers an event, `cancel` one, `take` the ticks due.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClockKind {
    Read,
    Arm,
    Cancel,
    Take,
}

named_kinds!(ClockKind {
    Read => "read",
    Arm => "arm",
    Cancel => "cancel",
    Take => "take",
});

/// A clock capability and the kinds of access it grants: `introspect` (`read`) and `deadline` (`arm`, `cancel`, `take`).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockGrant {
    pub target: String,
    pub kinds: Vec<ClockKind>,
}

/// What a `clock` grant's target names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockTarget {
    Introspect,
    Deadline,
}

impl ClockTarget {
    /// The `.lolo` / `.orb` spelling.
    pub fn name(self) -> &'static str {
        match self {
            ClockTarget::Introspect => "introspect",
            ClockTarget::Deadline => "deadline",
        }
    }
}

impl ClockKind {
    /// The one target that lists this kind.
    pub fn target(self) -> ClockTarget {
        match self {
            ClockKind::Read => ClockTarget::Introspect,
            ClockKind::Arm | ClockKind::Cancel | ClockKind::Take => ClockTarget::Deadline,
        }
    }
}

/// The capability a `clock` grant target names; `None` for any target but `introspect` and `deadline`.
pub fn clock_target(target: &str) -> Option<ClockTarget> {
    [ClockTarget::Introspect, ClockTarget::Deadline].into_iter().find(|known| known.name() == target)
}

impl OsGrants {
    /// Whether a grant on the target `kind` belongs to lists `kind`.
    pub fn clock_allows(&self, kind: ClockKind) -> bool {
        self.clock.iter().any(|g| g.kinds.contains(&kind) && clock_target(&g.target) == Some(kind.target()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(target: &str, kinds: &[ClockKind]) -> OsGrants {
        OsGrants { clock: vec![ClockGrant { target: target.to_string(), kinds: kinds.to_vec() }], ..OsGrants::default() }
    }

    #[test]
    fn a_kind_is_allowed_only_under_its_own_target() {
        assert!(held("deadline", &[ClockKind::Arm]).clock_allows(ClockKind::Arm));
        assert!(held("introspect", &[ClockKind::Read]).clock_allows(ClockKind::Read));
        assert!(!held("introspect", &[ClockKind::Arm]).clock_allows(ClockKind::Arm), "edge: arm listed under introspect");
        assert!(!held("deadline", &[ClockKind::Arm]).clock_allows(ClockKind::Cancel), "control: a kind not listed");
        assert!(!held("deadline", &[ClockKind::Read]).clock_allows(ClockKind::Read), "control: read listed under deadline");
    }

    #[test]
    fn every_kind_belongs_to_one_named_target() {
        for kind in ClockKind::ALL {
            assert_eq!(clock_target(kind.target().name()), Some(kind.target()), "{}", kind.name());
        }
        assert_eq!(clock_target("mailbox"), None);
    }
}
