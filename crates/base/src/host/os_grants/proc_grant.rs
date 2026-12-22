//! The `proc` grant: what a program may read of the processes its kernel holds, and the lifecycle and mailbox acts it may
//! make on them (EXEC-METAL-8).

use super::*;

/// What a proc call does: `read` the process table and the step's own process; `create` and `drop` a process; `post` to,
/// `take` from, `hold`, `release` and `monitor` a process's mailbox.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcKind {
    Read,
    Create,
    Drop,
    Post,
    Take,
    Hold,
    Release,
    Monitor,
}

named_kinds!(ProcKind {
    Read => "read",
    Create => "create",
    Drop => "drop",
    Post => "post",
    Take => "take",
    Hold => "hold",
    Release => "release",
    Monitor => "monitor",
});

/// A proc capability and the kinds of access it grants: `introspect` (`read`), `lifecycle` (`create`, `drop`) and `mailbox`
/// (`post`, `take`, `hold`, `release`, `monitor`).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcGrant {
    pub target: String,
    pub kinds: Vec<ProcKind>,
}

grant_family!("proc", ProcGrant, ProcKind, ProcTarget, proc_target {
    Introspect => "introspect" [Read],
    Lifecycle => "lifecycle" [Create, Drop],
    Mailbox => "mailbox" [Post, Take, Hold, Release, Monitor],
});

impl OsGrants {
    /// Whether a grant on the target `kind` belongs to lists `kind`.
    pub fn proc_allows(&self, kind: ProcKind) -> bool {
        ProcGrant::allows(&self.proc, kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(target: &str, kinds: &[ProcKind]) -> OsGrants {
        OsGrants { proc: vec![ProcGrant { target: target.to_string(), kinds: kinds.to_vec() }], ..OsGrants::default() }
    }

    #[test]
    fn a_kind_is_allowed_only_under_its_own_target() {
        assert!(held("lifecycle", &[ProcKind::Create]).proc_allows(ProcKind::Create));
        assert!(held("mailbox", &[ProcKind::Post]).proc_allows(ProcKind::Post));
        assert!(held("introspect", &[ProcKind::Read]).proc_allows(ProcKind::Read));
        assert!(!held("introspect", &[ProcKind::Create]).proc_allows(ProcKind::Create), "edge: create listed under introspect");
        assert!(!held("lifecycle", &[ProcKind::Create]).proc_allows(ProcKind::Drop), "control: a kind not listed");
        assert!(!held("lifecycle", &[ProcKind::Create]).proc_allows(ProcKind::Post), "control: another target's kind");
    }

    #[test]
    fn every_kind_belongs_to_one_named_target() {
        for kind in ProcKind::ALL {
            assert_eq!(proc_target(kind.target().name()), Some(kind.target()), "{}", kind.name());
        }
        assert_eq!(proc_target("queue"), None);
    }
}
