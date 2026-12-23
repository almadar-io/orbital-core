//! The findings of the static `os/` grant check over a lowered program (`program/os-grants`) and the knob-value reader
//! it shares with the bind-group check. The pass that walks the program through its linked trait bodies is
//! `orbital_core_eval::os_grants`; this module holds the typed answers.

use crate::collections::IndexMap;
use crate::schema::{ConfigField, SExpression};
use serde::{Deserialize, Serialize};

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OsGrantFindingCode {
    Missing,
    Unused,
    EntryInvalid,
    TargetNotStatic,
    ShaderInvalid,
    BindingMismatch,
    ConfigEnvUngranted,
}

/// One finding. `entry` is what the call needs (`missing`), the granted entry (`unused`) or the problem
/// (`entry-invalid`); `grant` is the entry to add for a `missing` one and `app` says the app-level bracket takes it
/// too; `argument` is the 1-based argument of a `target-not-static` call; `via` says how a finding of the finished
/// program arose (`config`, `config-unresolvable`, `computed-path`) and is absent for one of the program as written;
/// `bounded` is set on a `missing` finding: `false` when the need's target is chosen per call (a host-pattern `net`
/// need), `true` when the need names a literal target.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsGrantFinding {
    pub code: OsGrantFindingCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orbital: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    pub site: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<OsGrantVia>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounded: Option<bool>,
}

/// How a finding of the finished program arose.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OsGrantVia {
    Config,
    ConfigUnresolvable,
    ComputedPath,
}

/// What `program/os-grants` answers: the findings of one pass.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsGrantsReport {
    pub findings: Vec<OsGrantFinding>,
}

/// Which pass: the program as written, or the finished program, where a config-fed target is a literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsGrantPass {
    Written,
    Final,
}

/// The values a config-fed `os/` target can take in the finished program, read from the trait's composed knob
/// defaults. `@config.k.p` reads a knob and a path into it; `array/nth` with a literal index takes that element and
/// with any other index every element; `object/get` with a literal key takes that field of each object. `None` for
/// anything else; a knob with no value yields no candidate.
pub fn config_values(
    expr: &SExpression,
    config: &IndexMap<String, ConfigField>,
) -> Option<Vec<SExpression>> {
    if let Some(literal) = expr.declared_knob_literal() {
        return Some(vec![literal.clone()]);
    }
    if let SExpression::Array(arr) = expr {
        if expr.is_call() {
            return match arr.first().and_then(SExpression::as_str)? {
                "array/nth" | "nth" => {
                    let mut found = Vec::new();
                    for source in config_values(arr.get(1)?, config)? {
                        let SExpression::Array(items) = source else {
                            return None;
                        };
                        let items = match items.first().and_then(SExpression::as_str) {
                            Some("list") => items[1..].to_vec().into(),
                            _ => items,
                        };
                        match arr.get(2) {
                            Some(SExpression::Number(at)) if *at >= 0.0 && at.fract() == 0.0 => {
                                found.extend(items.get(*at as usize).cloned());
                            }
                            _ => found.extend(items),
                        }
                    }
                    Some(found)
                }
                "object/merge" => {
                    let overlays = arr
                        .get(2..)?
                        .iter()
                        .map(|overlay| match overlay {
                            SExpression::Object(fields) => Some(fields),
                            _ => None,
                        })
                        .collect::<Option<Vec<_>>>()?;
                    let mut found = Vec::new();
                    for source in config_values(arr.get(1)?, config)? {
                        let SExpression::Object(mut fields) = source else {
                            return None;
                        };
                        for overlay in &overlays {
                            for (key, value) in overlay.iter() {
                                fields.insert(key.clone(), value.clone());
                            }
                        }
                        found.push(SExpression::Object(fields));
                    }
                    Some(found)
                }
                "object/get" => {
                    let key = arr.get(2)?.as_str()?;
                    let mut found = Vec::new();
                    for source in config_values(arr.get(1)?, config)? {
                        let SExpression::Object(fields) = source else {
                            return None;
                        };
                        found.extend(fields.get(key).cloned());
                    }
                    Some(found)
                }
                _ => None,
            };
        }
    }
    let path = expr.binding_path()?;
    let mut parts = path.split('.');
    if parts.next() != Some("config") {
        return None;
    }
    let Some(mut value) = config.get(parts.next()?)?.default.clone() else {
        return Some(Vec::new());
    };
    for part in parts {
        let SExpression::Object(fields) = value else {
            return None;
        };
        value = fields.get(part)?.clone();
    }
    Some(vec![value])
}

#[cfg(test)]
mod tests {
    use crate::json_value::from_json_value;
    use crate::os_grants::{OsRequirement, ProcKind};
    use crate::schema::SExpression;
    use serde_json::json;

    fn uses(head: &str, args: serde_json::Value) -> Vec<OsRequirement> {
        let args: Vec<SExpression> = from_json_value(&args).expect("args");
        OsRequirement::named_session_uses(head, &args)
    }

    #[test]
    fn a_named_session_argument_is_a_proc_use() {
        let post = vec![OsRequirement::Proc { kind: ProcKind::Post }];
        let read = vec![OsRequirement::Proc { kind: ProcKind::Read }];
        assert_eq!(uses("program/tick", json!([{ "guest": "@entity.g", "session": "@entity.s" }])), post);
        assert_eq!(uses("program/dispatch", json!(["A.B", {}, { "clientId": "@entity.c" }])), post);
        assert_eq!(uses("kernel/submit", json!(["@entity.g", [{ "mount": { "route": "/", "session": "s" } }]])), post);
        assert_eq!(uses("clock/submit", json!([[{ "take": { "now": 1, "session": "s" } }]])), post);
        assert_eq!(uses("identity/sign-out", json!(["@payload.session"])), post);
        assert_eq!(uses("program/inputs", json!([{ "session": "@entity.s" }])), read);
        assert_eq!(uses("program/live", json!([{ "clientId": "@entity.c" }])), read);
    }

    #[test]
    fn control_a_call_naming_no_session_is_no_proc_use() {
        for (head, args) in [
            ("program/tick", json!([{ "guest": "@entity.g" }])),
            ("program/dispatch", json!(["A.B", {}])),
            ("kernel/submit", json!(["@entity.g", [{ "mount": { "route": "/" } }]])),
            ("clock/submit", json!([[{ "take": { "now": 1 } }]])),
            ("identity/sign-out", json!([])),
            ("program/live", json!([{ "kind": "guest" }])),
            ("set", json!(["@entity.x", "s"])),
        ] {
            assert!(uses(head, args).is_empty(), "{head}");
        }
    }
}
