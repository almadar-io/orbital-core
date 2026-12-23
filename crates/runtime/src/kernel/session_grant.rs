//! Naming another session in an operator argument needs the calling orbital's `proc` grant, at every door.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::RuntimeKernel;
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::os_grants::{OsRequirement, ProcKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Act {
    Read,
    Act,
}

impl RuntimeKernel {
    /// Free when `named` is absent or is the caller's `own` session; otherwise `orbital`'s grants decide.
    pub(crate) fn may_name_session(&self, orbital: &str, named: Option<&str>, own: Option<&str>, act: Act) -> Result<(), OsError> {
        let Some(named) = named else { return Ok(()) };
        if own == Some(named) {
            return Ok(());
        }
        let (kind, key) = match act {
            Act::Read => (ProcKind::Read, "proc: { \"introspect\": [read] }"),
            Act::Act => (ProcKind::Post, "proc: { \"mailbox\": [post] }"),
        };
        if self.program().os_grants.allows(Some(orbital), &OsRequirement::Proc { kind }) {
            return Ok(());
        }
        Err(OsError::new(
            OsErrorKind::Denied,
            format!("naming another session needs the grant {key} on orbital {orbital}"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KernelConfig;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;
    use std::sync::Arc;

    fn kernel() -> Arc<RuntimeKernel> {
        let orbital = |name: &str, grants: serde_json::Value| {
            json!({ "name": name, "entity": { "name": format!("{name}Row"), "fields": [] }, "traits": [], "pages": [], "osGrants": grants })
        };
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::default(),
        );
        let schema = json!({ "name": "p", "typeContractVersion": 1, "orbitals": [
            orbital("Plain", json!({})),
            orbital("Poster", json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }] })),
            orbital("Reader", json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] })),
        ] });
        kernel.register_schema(from_json_value(&schema).unwrap()).unwrap();
        kernel
    }

    /// EXEC-BOUND-7: only a grant line lets a step name another session.
    #[test]
    fn q4_naming_another_session_without_the_grant_is_denied() {
        let kernel = kernel();
        for (orbital, act, key) in [
            ("Plain", Act::Act, "mailbox"),
            ("Plain", Act::Read, "introspect"),
            ("Reader", Act::Act, "mailbox"),
            ("Poster", Act::Read, "introspect"),
        ] {
            for own in [None, Some("mine")] {
                let refused = kernel.may_name_session(orbital, Some("theirs"), own, act).expect_err("no grant");
                assert_eq!(refused.kind, OsErrorKind::Denied);
                assert!(refused.message.contains(key), "{}", refused.message);
            }
        }
    }

    #[test]
    fn control_q4_the_granted_orbital_names_the_session() {
        let kernel = kernel();
        assert!(kernel.may_name_session("Poster", Some("theirs"), Some("mine"), Act::Act).is_ok());
        assert!(kernel.may_name_session("Reader", Some("theirs"), None, Act::Read).is_ok());
    }

    #[test]
    fn control_q4_naming_the_asking_session_needs_no_grant() {
        let kernel = kernel();
        for act in [Act::Read, Act::Act] {
            assert!(kernel.may_name_session("Plain", Some("mine"), Some("mine"), act).is_ok());
            assert!(kernel.may_name_session("Plain", None, Some("mine"), act).is_ok());
            assert!(kernel.may_name_session("Plain", None, None, act).is_ok());
        }
    }
}
