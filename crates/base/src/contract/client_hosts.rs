//! The client hosts a program targets, the host asks each one answers (G-CROSS-805) and the patterns each one's renderer
//! paints (G-CROSS-1061). A host ask is an operator the operator table runs on the client that is no renderer effect.
//! Each shell declares, in a table with one row per host ask and one with a row per installed pattern, what it answers
//! and what it paints; an app names its target hosts in its header (`hosts: [...]`, every host when absent).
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
    /// One row per contract of the generic `host/ask` (EXEC-DIST-13b): whether this host answers it.
    #[serde(default)]
    pub contracts: BTreeMap<String, bool>,
}

impl HostAskTable {
    /// The table core generates for `asks`: each row this table already holds keeps its answer, a host ask it lacks is
    /// added as not answered, and a row naming no host ask is dropped.
    pub fn regenerated(&self, asks: &[String]) -> HostAskTable {
        let answers = asks.iter().map(|ask| (ask.clone(), self.answers.get(ask).copied().unwrap_or(false))).collect();
        HostAskTable { host: self.host, answers, contracts: self.contracts.clone() }
    }

    /// [`Self::regenerated`] for the contracts: a contract the table lacks is added as not answered, and a row naming no
    /// declared contract is dropped.
    pub fn regenerated_contracts(&self, contracts: &[String]) -> HostAskTable {
        let rows = contracts.iter().map(|name| (name.clone(), self.contracts.get(name).copied().unwrap_or(false))).collect();
        HostAskTable { host: self.host, answers: self.answers.clone(), contracts: rows }
    }

    /// Whether this table lists exactly the declared `contracts`, one row each.
    pub fn is_current_contracts(&self, contracts: &[String]) -> bool {
        self.contracts.len() == contracts.len() && contracts.iter().all(|name| self.contracts.contains_key(name))
    }

    /// Whether this host answers the generic ask's `contract`.
    pub fn answers_contract(&self, contract: &str) -> bool {
        self.contracts.get(contract).copied().unwrap_or(false)
    }

    /// Whether this table lists exactly `asks`, one row each.
    pub fn is_current(&self, asks: &[String]) -> bool {
        self.answers.len() == asks.len() && asks.iter().all(|ask| self.answers.contains_key(ask))
    }

    pub fn answers(&self, ask: &str) -> bool {
        self.answers.get(ask).copied().unwrap_or(false)
    }
}

/// One renderer's table: every installed pattern, and whether this host paints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatternTable {
    pub host: ClientHost,
    pub paints: BTreeMap<String, bool>,
}

impl PatternTable {
    /// The table core generates for `patterns`: each row this table already holds keeps its answer, a pattern it lacks
    /// is added as not painted, and a row naming no installed pattern is dropped.
    pub fn regenerated(&self, patterns: &[String]) -> PatternTable {
        let paints = patterns.iter().map(|name| (name.clone(), self.paints.get(name).copied().unwrap_or(false))).collect();
        PatternTable { host: self.host, paints }
    }

    /// Whether this table lists exactly `patterns`, one row each.
    pub fn is_current(&self, patterns: &[String]) -> bool {
        self.paints.len() == patterns.len() && patterns.iter().all(|name| self.paints.contains_key(name))
    }

    pub fn paints(&self, pattern: &str) -> bool {
        self.paints.get(pattern).copied().unwrap_or(false)
    }
}

/// Every installed pattern, in name order.
pub fn installed_patterns() -> Vec<String> {
    let mut patterns: Vec<String> = crate::language::pattern_registry::get_all_patterns().into_iter().map(str::to_string).collect();
    patterns.sort();
    patterns.dedup();
    patterns
}

/// The patterns a program's `render-ui` trees and trait knob defaults name (`{ "type": "<pattern>" }`), among `patterns`.
pub fn program_patterns<'a>(orbitals: &'a Value, patterns: &[String]) -> BTreeSet<&'a str> {
    fn tree<'a>(value: &'a Value, patterns: &[String], out: &mut BTreeSet<&'a str>) {
        match value {
            Value::Array(list) => list.as_boxed().unwrap_or(&[]).iter().for_each(|item| tree(item, patterns, out)),
            Value::Object(map) => {
                if let Some(Value::String(name)) = map.get("type") {
                    if patterns.iter().any(|pattern| pattern == name) {
                        out.insert(name.as_str());
                    }
                }
                map.values().for_each(|item| tree(item, patterns, out));
            }
            _ => {}
        }
    }
    fn walk<'a>(value: &'a Value, patterns: &[String], out: &mut BTreeSet<&'a str>) {
        match value {
            Value::Array(list) => {
                let items = list.as_boxed().unwrap_or(&[]);
                if items.first().and_then(Value::as_str) == Some("render-ui") {
                    items.iter().skip(2).for_each(|item| tree(item, patterns, out));
                } else {
                    items.iter().for_each(|item| walk(item, patterns, out));
                }
            }
            Value::Object(map) => {
                for (key, item) in map.iter() {
                    if key == "config" {
                        tree(item, patterns, out);
                    } else {
                        walk(item, patterns, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    walk(orbitals, patterns, &mut out);
    out
}

/// The names of the pages, in program order, of the orbitals whose trees paint `pattern`.
fn pattern_pages(orbitals: &Value, pattern: &str, patterns: &[String]) -> Vec<String> {
    let mut pages: Vec<String> = Vec::new();
    for orbital in orbitals.as_boxed_list().into_iter().flatten() {
        if !program_patterns(orbital, patterns).contains(pattern) {
            continue;
        }
        for page in orbital.get("pages").and_then(Value::as_boxed_list).into_iter().flatten() {
            if let Some(name) = page.get("name").and_then(Value::as_str) {
                if !pages.iter().any(|seen| seen == name) {
                    pages.push(name.to_string());
                }
            }
        }
    }
    pages
}

/// A pattern a program paints that a target host's renderer does not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpaintedPattern {
    pub pattern: String,
    pub hosts: Vec<ClientHost>,
    /// The pages of the orbitals whose trees paint the pattern, in program order.
    #[serde(default)]
    pub pages: Vec<String>,
}

/// Each pattern `orbitals` paints that a target host's renderer does not paint, against the renderers' `tables`. A
/// target with no table paints nothing.
pub fn unpainted_patterns(targets: &[ClientHost], orbitals: &Value, tables: &[PatternTable], patterns: &[String]) -> Vec<UnpaintedPattern> {
    program_patterns(orbitals, patterns)
        .into_iter()
        .filter_map(|pattern| {
            let hosts: Vec<ClientHost> = targets
                .iter()
                .copied()
                .filter(|host| !tables.iter().any(|table| table.host == *host && table.paints(pattern)))
                .collect();
            let pages = pattern_pages(orbitals, pattern, patterns);
            (!hosts.is_empty()).then(|| UnpaintedPattern { pattern: pattern.to_string(), hosts, pages })
        })
        .collect()
}

/// A host ask a program calls that a target host does not answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnansweredAsk {
    pub op: String,
    pub hosts: Vec<ClientHost>,
}

/// What the lint index reads about hosts: the program's target hosts, each host ask it calls that one of them does
/// not answer, and each pattern it paints that one of them does not paint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostsFact {
    /// Whether the header names `hosts: [...]`; without it `targets` is every host and nothing was declared.
    #[serde(default)]
    pub declared: bool,
    pub targets: Vec<ClientHost>,
    pub unanswered: Vec<UnansweredAsk>,
    #[serde(default)]
    pub unpainted: Vec<UnpaintedPattern>,
}

/// The hosts fact of a program whose header names `targets` (every host when `None`) and whose orbitals are
/// `orbitals`, against the shells' `tables`. A target with no table answers nothing.
pub fn hosts_fact(targets: Option<&[ClientHost]>, orbitals: &Value, tables: &[HostAskTable], asks: &[String]) -> HostsFact {
    let targets_declared = targets.is_some();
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
    HostsFact { declared: targets_declared, targets, unanswered, unpainted: Vec::new() }
}

/// [`hosts_fact`] with the renderers' pattern tables read as well.
pub fn hosts_fact_with_patterns(
    targets: Option<&[ClientHost]>,
    orbitals: &Value,
    tables: &[HostAskTable],
    asks: &[String],
    pattern_tables: &[PatternTable],
    patterns: &[String],
) -> HostsFact {
    let mut fact = hosts_fact(targets, orbitals, tables, asks);
    fact.unpainted = unpainted_patterns(&fact.targets, orbitals, pattern_tables, patterns);
    fact
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;
    use serde_json::json;

    fn table(host: ClientHost, answered: &[&str]) -> HostAskTable {
        HostAskTable { host, answers: ["audio/play-sound", "browser/beacon"].iter().map(|ask| (ask.to_string(), answered.contains(ask))).collect(), contracts: Default::default() }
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
        assert!(!fact.declared, "no header names no hosts");
        assert!(hosts_fact(Some(&[ClientHost::Web]), &calling("audio/play-sound"), &[], &asks()).declared);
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

    fn patterns() -> Vec<String> {
        vec!["box".to_string(), "scene-canvas".to_string()]
    }

    fn painting(host: ClientHost, painted: &[&str]) -> PatternTable {
        PatternTable { host, paints: patterns().into_iter().map(|name| { let p = painted.contains(&name.as_str()); (name, p) }).collect() }
    }

    fn rendering(pattern: &str) -> Value {
        from_json_value(&json!([{ "name": "O",
            "entity": { "fields": [{ "name": "box", "type": "string" }] },
            "traits": [{ "name": "T", "stateMachine": { "transitions": [{ "effects": [["render-ui", "main", { "type": "stack", "children": [{ "type": pattern }] }]] }] } }] }]))
        .unwrap()
    }

    #[test]
    fn g_cross_1061_a_target_whose_renderer_does_not_paint_a_rendered_pattern_is_named() {
        let tables = [painting(ClientHost::Web, &["box", "scene-canvas"]), painting(ClientHost::Desktop, &["scene-canvas"])];
        let unpainted = unpainted_patterns(&[ClientHost::Web, ClientHost::Desktop], &rendering("box"), &tables, &patterns());
        assert_eq!(unpainted, vec![UnpaintedPattern { pattern: "box".to_string(), hosts: vec![ClientHost::Desktop], pages: Vec::new() }]);
    }

    #[test]
    fn g_cross_1061_an_unpainted_pattern_names_the_pages_of_the_orbitals_that_paint_it() {
        let program = from_json_value(&json!([
            { "name": "A", "pages": [{ "name": "Home" }, { "name": "Blog" }],
              "traits": [{ "name": "T", "stateMachine": { "transitions": [{ "effects": [["render-ui", "main", { "type": "box" }]] }] } }] },
            { "name": "B", "pages": [{ "name": "Other" }], "traits": [] }
        ]))
        .unwrap();
        let tables = [painting(ClientHost::Desktop, &[])];
        let unpainted = unpainted_patterns(&[ClientHost::Desktop], &program, &tables, &patterns());
        assert_eq!(unpainted[0].pages, vec!["Home".to_string(), "Blog".to_string()]);
    }

    #[test]
    fn control_a_pattern_every_target_paints_and_a_field_type_are_not_named() {
        let tables = [painting(ClientHost::Web, &["box", "scene-canvas"]), painting(ClientHost::Desktop, &["scene-canvas"])];
        assert!(unpainted_patterns(&[ClientHost::Web, ClientHost::Desktop], &rendering("scene-canvas"), &tables, &patterns()).is_empty());
        assert!(unpainted_patterns(&[ClientHost::Web], &rendering("box"), &tables, &patterns()).is_empty(), "a host the header does not target is not asked");
        let field_only = from_json_value(&json!([{ "name": "O", "entity": { "fields": [{ "name": "f", "type": "box" }] } }])).unwrap();
        assert!(program_patterns(&field_only, &patterns()).is_empty(), "a field's type is no pattern");
    }

    #[test]
    fn a_regenerated_pattern_table_keeps_its_rows_adds_new_patterns_unpainted_and_drops_unknown_rows() {
        let mut held = painting(ClientHost::Desktop, &["scene-canvas"]);
        held.paints.insert("retired-pattern".to_string(), true);
        let wanted = vec!["box".to_string(), "new-pattern".to_string(), "scene-canvas".to_string()];
        let fresh = held.regenerated(&wanted);
        assert!(fresh.is_current(&wanted) && !held.is_current(&wanted));
        assert_eq!((fresh.paints("scene-canvas"), fresh.paints("box"), fresh.paints("new-pattern"), fresh.paints.contains_key("retired-pattern")), (true, false, false, false));
    }

    #[test]
    fn a_host_name_reads_back_as_its_header_spelling() {
        for host in ClientHost::ALL {
            assert_eq!(ClientHost::parse(host.as_str()), Some(host));
        }
        assert_eq!(ClientHost::parse("server"), None);
    }
}
