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

grant_family!("clock", ClockGrant, ClockKind, ClockTarget, clock_target {
    Introspect => "introspect" [Read],
    Deadline => "deadline" [Arm, Cancel, Take],
});

impl OsGrants {
    /// Whether a grant on the target `kind` belongs to lists `kind`.
    pub fn clock_allows(&self, kind: ClockKind) -> bool {
        ClockGrant::allows(&self.clock, kind)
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
