//! The client hosts a program targets and the host asks each one answers (G-CROSS-805). A host ask is an operator the
//! operator table runs on the client that is no renderer effect. Each shell declares, in a table with one row per host
//! ask, whether it answers it; an app names its target hosts in its header (`hosts: [...]`, every host when absent).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::value::Value;

/// A host that runs a program's client half and answers its host asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientHost {
    Web,
    Chrome,
    Desktop,
    Android,
    Ios,
    Terminal,
}

impl ClientHost {
    pub const ALL: [ClientHost; 6] = [ClientHost::Web, ClientHost::Chrome, ClientHost::Desktop, ClientHost::Android, ClientHost::Ios, ClientHost::Terminal];

    /// The header spelling (`web`, `chrome`, `desktop`, `android`, `ios`, `terminal`).
    pub fn as_str(self) -> &'static str {
        match self {
            ClientHost::Web => "web",
            ClientHost::Chrome => "chrome",
            ClientHost::Desktop => "desktop",
            ClientHost::Android => "android",
            ClientHost::Ios => "ios",
            ClientHost::Terminal => "terminal",
        }
    }

    pub fn parse(name: &str) -> Option<ClientHost> {
        ClientHost::ALL.into_iter().find(|host| host.as_str() == name)
    }
}

/// Every host ask in the installed operator table, in name order: an operator that runs on the client and is not a
/// renderer effect (`category: effect`, such as `navigate` or `render-ui`).
pub fn client_host_asks() -> Result<Vec<String>, crate::language_data::LanguageDataError> {
    let mut asks: Vec<String> = crate::language::registry::try_operators()?
        .iter()
        .filter(|(_, op)| op.runs_on.as_deref() == Some("client") && op.category != "effect")
        .map(|(name, _)| name.clone())
        .collect();
    asks.sort();
    Ok(asks)
}

/// One shell's table: every host ask, and whether this host answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAskTable {
    pub host: ClientHost,
    pub answers: BTreeMap<String, bool>,
}

impl HostAskTable {
    /// The table core generates for `asks`: each row this table already holds keeps its answer, a host ask it lacks is
    /// added as not answered, and a row naming no host ask is dropped.
    pub fn regenerated(&self, asks: &[String]) -> HostAskTable {
        let answers = asks.iter().map(|ask| (ask.clone(), self.answers.get(ask).copied().unwrap_or(false))).collect();
        HostAskTable { host: self.host, answers }
    }

    /// Whether this table lists exactly `asks`, one row each.
    pub fn is_current(&self, asks: &[String]) -> bool {
        self.answers.len() == asks.len() && asks.iter().all(|ask| self.answers.contains_key(ask))
    }

    pub fn answers(&self, ask: &str) -> bool {
        self.answers.get(ask).copied().unwrap_or(false)
    }
}

/// A host ask a program calls that a target host does not answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnansweredAsk {
    pub op: String,
    pub hosts: Vec<ClientHost>,
}

/// What the lint index reads about hosts: the program's target hosts and each host ask it calls that one of them does
/// not answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostsFact {
    pub targets: Vec<ClientHost>,
    pub unanswered: Vec<UnansweredAsk>,
}

/// The hosts fact of a program whose header names `targets` (every host when `None`) and whose orbitals are
/// `orbitals`, against the shells' `tables`. A target with no table answers nothing.
pub fn hosts_fact(targets: Option<&[ClientHost]>, orbitals: &Value, tables: &[HostAskTable], asks: &[String]) -> HostsFact {
    let targets: Vec<ClientHost> = targets.map_or_else(|| ClientHost::ALL.to_vec(), <[ClientHost]>::to_vec);
    let mut heads = BTreeSet::new();
    crate::runs_on::collect_call_heads(orbitals, &mut heads);
    let unanswered = heads
        .into_iter()
        .filter(|head| asks.iter().any(|ask| ask == head))
        .filter_map(|op| {
            let hosts: Vec<ClientHost> = targets
                .iter()
                .copied()
                .filter(|host| !tables.iter().any(|table| table.host == *host && table.answers(op)))
                .collect();
            (!hosts.is_empty()).then(|| UnansweredAsk { op: op.to_string(), hosts })
        })
        .collect();
    HostsFact { targets, unanswered }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;
    use serde_json::json;

    fn table(host: ClientHost, answered: &[&str]) -> HostAskTable {
        HostAskTable { host, answers: ["audio/play-sound", "browser/beacon"].iter().map(|ask| (ask.to_string(), answered.contains(ask))).collect() }
    }

    fn asks() -> Vec<String> {
        vec!["audio/play-sound".to_string(), "browser/beacon".to_string()]
    }

    fn calling(op: &str) -> Value {
        from_json_value(&json!([{ "name": "O", "traits": [{ "name": "T", "stateMachine": { "transitions": [{ "effects": [[op, "x"]] }] } }] }])).unwrap()
    }

    #[test]
    fn a_target_that_does_not_answer_a_called_host_ask_is_named() {
        let tables = [table(ClientHost::Web, &["audio/play-sound", "browser/beacon"]), table(ClientHost::Desktop, &["audio/play-sound"])];
        let fact = hosts_fact(Some(&[ClientHost::Web, ClientHost::Desktop]), &calling("browser/beacon"), &tables, &asks());
        assert_eq!(fact.unanswered, vec![UnansweredAsk { op: "browser/beacon".to_string(), hosts: vec![ClientHost::Desktop] }]);
    }

    #[test]
    fn control_a_host_ask_every_target_answers_is_not_named() {
        let tables = [table(ClientHost::Web, &["audio/play-sound", "browser/beacon"]), table(ClientHost::Desktop, &["audio/play-sound"])];
        assert!(hosts_fact(Some(&[ClientHost::Web, ClientHost::Desktop]), &calling("audio/play-sound"), &tables, &asks()).unanswered.is_empty());
        assert!(hosts_fact(Some(&[ClientHost::Web]), &calling("browser/beacon"), &tables, &asks()).unanswered.is_empty(), "a host the header does not target is not asked");
    }

    #[test]
    fn a_header_naming_no_hosts_targets_every_host_and_a_host_with_no_table_answers_nothing() {
        let fact = hosts_fact(None, &calling("audio/play-sound"), &[table(ClientHost::Web, &["audio/play-sound"])], &asks());
        assert_eq!(fact.targets, ClientHost::ALL.to_vec());
        assert_eq!(fact.unanswered[0].hosts, vec![ClientHost::Chrome, ClientHost::Desktop, ClientHost::Android, ClientHost::Ios, ClientHost::Terminal]);
    }

    #[test]
    fn a_regenerated_table_keeps_its_answers_adds_new_asks_unanswered_and_drops_unknown_rows() {
        let mut held = table(ClientHost::Web, &["audio/play-sound"]);
        held.answers.insert("retired/op".to_string(), true);
        let wanted = vec!["audio/play-sound".to_string(), "browser/beacon".to_string(), "browser/new".to_string()];
        assert!(!held.is_current(&wanted));
        let fresh = held.regenerated(&wanted);
        assert!(fresh.is_current(&wanted));
        assert_eq!((fresh.answers("audio/play-sound"), fresh.answers("browser/beacon"), fresh.answers("browser/new"), fresh.answers.contains_key("retired/op")), (true, false, false, false));
    }

    #[test]
    fn a_host_name_reads_back_as_its_header_spelling() {
        for host in ClientHost::ALL {
            assert_eq!(ClientHost::parse(host.as_str()), Some(host));
        }
        assert_eq!(ClientHost::parse("server"), None);
    }
}
