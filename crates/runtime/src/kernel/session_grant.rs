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
        self.needs_proc(orbital, act, "naming another session")
    }

    /// A trace or activity stream is read only under `orbital`'s `proc` introspect `read` grant.
    pub(crate) fn may_read_traces(&self, orbital: &str) -> Result<(), OsError> {
        self.needs_proc(orbital, Act::Read, "reading a trace")
    }

    fn needs_proc(&self, orbital: &str, act: Act, what: &str) -> Result<(), OsError> {
        let (kind, key) = match act {
            Act::Read => (ProcKind::Read, "proc: { \"introspect\": [read] }"),
            Act::Act => (ProcKind::Post, "proc: { \"mailbox\": [post] }"),
        };
        if self.program().os_grants.allows(Some(orbital), &OsRequirement::Proc { kind }) {
            return Ok(());
        }
        Err(OsError::new(
            OsErrorKind::Denied,
            format!("{what} needs the grant {key} on orbital {orbital}"),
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
            KernelConfig::new(crate::support::SCHEDULER),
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

    /// Why each of the two trace reads of `orbital` was refused, as its own failure arms heard it.
    fn trace_read_refusals(grants: serde_json::Value) -> Vec<String> {
        let read = |event: &str, effect: serde_json::Value| {
            json!({ "from": "idle", "to": "idle", "event": event, "effects": [effect] })
        };
        let heard = |event: &str| {
            json!({ "from": "idle", "to": "idle", "event": event, "effects": [["set", "@entity.why", "@payload.error"]] })
        };
        let schema = json!({ "name": "p", "typeContractVersion": 1, "orbitals": [{
            "name": "Watch",
            "osGrants": grants,
            "entity": { "name": "WatchRow", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "why", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "Watcher", "linkedEntity": "WatchRow", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    read("INPUTS", json!(["program/inputs", { "trace": 1 }, { "emit": { "success": "ANSWERED", "failure": "INPUTS_REFUSED" } }])),
                    read("LIVE", json!(["program/live", { "kind": "trace", "traits": ["Watcher"] }, { "key": "t", "emit": { "onMessage": "ITEM", "failure": "LIVE_REFUSED" } }])),
                    heard("INPUTS_REFUSED"),
                    heard("LIVE_REFUSED")
                ]
            } }]
        }] });
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        kernel.register_schema(from_json_value(&schema).unwrap()).unwrap();
        ["INPUTS", "LIVE"]
            .into_iter()
            .flat_map(|event| {
                let outcomes = kernel.program_turn().dispatch("Watcher", None, event, orbital_core_base::value::Value::Null).expect("dispatched");
                outcomes
                    .iter()
                    .filter(|(_, outcome)| outcome.event.as_deref().is_some_and(|heard| heard.ends_with("_REFUSED")))
                    .filter_map(|(_, outcome)| outcome.entity_data.to_value().get("why").and_then(|why| why.as_str()).map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// EXEC-TRACE-6: reading hops needs the grant.
    #[test]
    fn q6_a_trace_read_without_the_introspect_grant_is_denied() {
        let refusals = trace_read_refusals(json!({}));
        assert_eq!(refusals.len(), 2, "{refusals:?}");
        assert!(refusals.iter().all(|why| why.contains("reading a trace needs the grant") && why.contains("introspect")), "{refusals:?}");
    }

    #[test]
    fn control_q6_the_granted_orbital_reads_its_trace() {
        let refusals = trace_read_refusals(json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] }));
        assert!(refusals.iter().all(|why| !why.contains("needs the grant")), "{refusals:?}");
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
