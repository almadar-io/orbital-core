//! The `kv/` ask's request checking and scan order, once for every host: the native answerer (`kv_host`) and the browser
//! kernel module (`orbital-wasm`, whose IndexedDB adapter only stores) both call these, so no host re-implements them.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::Serialize;

use crate::json_value::value_to_json;
use crate::os::{OsError, OsErrorKind, OsOp};
use crate::os_grants::KvMode;
use crate::value::Value;

/// One step of a `kv/batch`.
pub enum BatchOp {
    Put(String, Value),
    Delete(String),
}

/// What a checked `kv/` ask wants done to its store.
pub enum KvAction {
    Get { key: String },
    Put { key: String, value: Value },
    Delete { key: String },
    Scan { prefix: String, limit: Option<usize> },
    Batch(Vec<BatchOp>),
}

/// A checked `kv/` ask: the store it names, the grant mode it needs, and the action.
pub struct KvRequest {
    pub store: String,
    pub mode: KvMode,
    pub action: KvAction,
}

/// One kv row on the wire.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KvEntryWire {
    pub key: String,
    #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
    pub value: serde_json::Value,
}

/// The answer a host outside the kernel reads for a checked `kv/` ask: `{"ok":…}` or `{"error":{kind,message}}`.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KvCheckWire {
    Ok(KvCheckedWire),
    Error(OsError),
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KvCheckedWire {
    pub store: String,
    pub mode: KvMode,
    pub action: KvActionWire,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum KvActionWire {
    Get {
        key: String,
    },
    Put {
        key: String,
        #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
        value: serde_json::Value,
    },
    Delete {
        key: String,
    },
    Scan {
        prefix: String,
        limit: Option<usize>,
    },
    Batch {
        ops: Vec<KvBatchOpWire>,
    },
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum KvBatchOpWire {
    Put {
        key: String,
        #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
        value: serde_json::Value,
    },
    Delete {
        key: String,
    },
}

impl From<BatchOp> for KvBatchOpWire {
    fn from(op: BatchOp) -> Self {
        match op {
            BatchOp::Put(key, value) => Self::Put { key, value: value_to_json(&value) },
            BatchOp::Delete(key) => Self::Delete { key },
        }
    }
}

impl From<KvAction> for KvActionWire {
    fn from(action: KvAction) -> Self {
        match action {
            KvAction::Get { key } => Self::Get { key },
            KvAction::Put { key, value } => Self::Put { key, value: value_to_json(&value) },
            KvAction::Delete { key } => Self::Delete { key },
            KvAction::Scan { prefix, limit } => Self::Scan { prefix, limit },
            KvAction::Batch(ops) => Self::Batch { ops: ops.into_iter().map(KvBatchOpWire::from).collect() },
        }
    }
}

impl From<Result<KvRequest, OsError>> for KvCheckWire {
    fn from(checked: Result<KvRequest, OsError>) -> Self {
        match checked {
            Ok(KvRequest { store, mode, action }) => Self::Ok(KvCheckedWire { store, mode, action: action.into() }),
            Err(error) => Self::Error(error),
        }
    }
}

pub fn fail(op: OsOp, kind: OsErrorKind, what: impl std::fmt::Display) -> OsError {
    OsError::new(kind, format!("{}: {what}", op.name()))
}

pub fn check_segment(op: OsOp, what: &str, seg: &str) -> Result<(), OsError> {
    let ok = !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(fail(
            op,
            OsErrorKind::Invalid,
            format!("kv {what} name {seg:?} is not [A-Za-z0-9._-]+"),
        ))
    }
}

pub fn string_arg<'a>(op: OsOp, args: &'a [Value], i: usize, what: &str) -> Result<&'a str, OsError> {
    match args.get(i) {
        Some(Value::String(s)) => Ok(s),
        _ => Err(fail(op, OsErrorKind::Invalid, format!("kv {what} must be a string"))),
    }
}

fn check_json(op: OsOp, value: &Value, path: &str) -> Result<(), OsError> {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(()),
        Value::Number(n) if n.is_finite() => Ok(()),
        Value::Number(_) => Err(fail(
            op,
            OsErrorKind::Invalid,
            format!("kv value at {path} is not a finite number"),
        )),
        Value::Int(i) if crate::value::exact_float(*i).is_some() => Ok(()),
        Value::Int(i) => Err(fail(
            op,
            OsErrorKind::Invalid,
            format!("kv value at {path} is the int {i}, beyond 2^53, which a JavaScript host cannot read back exactly"),
        )),
        Value::Bytes(_) => Err(fail(
            op,
            OsErrorKind::Invalid,
            format!("kv value at {path} is bytes, which a kv store keeps only as text; store (bytes/to-base64 …)"),
        )),
        Value::Array(items) => items
            .view()
            .iter()
            .enumerate()
            .try_for_each(|(i, v)| check_json(op, &v, &format!("{path}[{i}]"))),
        Value::Object(fields) => fields
            .iter()
            .try_for_each(|(k, v)| check_json(op, v, &format!("{path}.{k}"))),
        Value::Lambda(_) | Value::Sealed(_) | Value::Blob(_) => Err(fail(
            op,
            OsErrorKind::Invalid,
            format!("kv value at {path} is not JSON"),
        )),
    }
}

fn batch_ops(op: OsOp, args: &[Value]) -> Result<Vec<BatchOp>, OsError> {
    let Some(Value::Array(items)) = args.get(1) else {
        return Err(fail(op, OsErrorKind::Invalid, "kv batch ops must be a list"));
    };
    let Some(items) = items.as_boxed_or_empty() else {
        return Err(fail(op, OsErrorKind::Invalid, "kv batch op 0 is not an object"));
    };
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let Value::Object(fields) = item else {
                return Err(fail(op, OsErrorKind::Invalid, format!("kv batch op {i} is not an object")));
            };
            let Some(Value::String(key)) = fields.get("key") else {
                return Err(fail(op, OsErrorKind::Invalid, format!("kv batch op {i} key must be a string")));
            };
            match fields.get("kind") {
                Some(Value::String(kind)) if kind == "put" => {
                    let value = fields.get("value").ok_or_else(|| {
                        fail(op, OsErrorKind::Invalid, format!("kv value at ops[{i}].value is not JSON"))
                    })?;
                    check_json(op, value, &format!("ops[{i}].value"))?;
                    Ok(BatchOp::Put(key.clone().into_inner(), value.clone()))
                }
                Some(Value::String(kind)) if kind == "delete" => Ok(BatchOp::Delete(key.clone().into_inner())),
                _ => Err(fail(op, OsErrorKind::Invalid, format!("kv batch op {i} has unknown kind"))),
            }
        })
        .collect()
}

/// Check a `kv/` ask's arguments (`invalid`) and say what it needs; the grant check and the store come after.
pub fn check_request(op: OsOp, args: &[Value]) -> Result<KvRequest, OsError> {
    let store = string_arg(op, args, 0, "store")?;
    check_segment(op, "store", store)?;
    let store = store.to_string();
    let (mode, action) = match op {
        OsOp::KvGet => (KvMode::Read, KvAction::Get { key: string_arg(op, args, 1, "key")?.to_string() }),
        OsOp::KvDelete => (KvMode::Write, KvAction::Delete { key: string_arg(op, args, 1, "key")?.to_string() }),
        OsOp::KvPut => {
            let key = string_arg(op, args, 1, "key")?.to_string();
            let Some(value) = args.get(2) else {
                return Err(fail(op, OsErrorKind::Invalid, "kv value at value is not JSON"));
            };
            check_json(op, value, "value")?;
            (KvMode::Write, KvAction::Put { key, value: value.clone() })
        }
        OsOp::KvScan => {
            let prefix = string_arg(op, args, 1, "prefix")?.to_string();
            let limit = match args.get(2) {
                None => None,
                Some(limit) => match limit.as_int().and_then(|n| usize::try_from(n).ok()) {
                    Some(n) => Some(n),
                    None => {
                        return Err(fail(op, OsErrorKind::Invalid, "kv scan limit must be a non-negative integer"))
                    }
                },
            };
            (KvMode::Read, KvAction::Scan { prefix, limit })
        }
        OsOp::KvBatch => (KvMode::Write, KvAction::Batch(batch_ops(op, args)?)),
        _ => return Err(fail(op, OsErrorKind::Unsupported, "not a kv operation")),
    };
    Ok(KvRequest { store, mode, action })
}

/// The entries of a scan: those whose key starts with `prefix`, in UTF-8 byte order of the key (IndexedDB compares
/// UTF-16 code units, which differs above U+FFFF), cut to `limit`.
pub fn order_scan(mut entries: Vec<(String, Value)>, prefix: &str, limit: Option<usize>) -> Vec<(String, Value)> {
    entries.retain(|(key, _)| key.as_bytes().starts_with(prefix.as_bytes()));
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    entries.truncate(limit.unwrap_or(usize::MAX));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Value {
        Value::string(text)
    }

    #[test]
    fn scan_orders_by_utf8_bytes_and_limits() {
        let entries = vec![
            ("\u{FFFF}".to_string(), Value::Null),
            ("\u{10000}".to_string(), Value::Null),
            ("b".to_string(), Value::Null),
            ("a2".to_string(), Value::Null),
            ("a1".to_string(), Value::Null),
        ];
        let keys = |v: Vec<(String, Value)>| v.into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(keys(order_scan(entries.clone(), "a", None)), vec!["a1", "a2"]);
        assert_eq!(keys(order_scan(entries.clone(), "", Some(3))), vec!["a1", "a2", "b"]);
        assert_eq!(keys(order_scan(entries, "", None))[3..], ["\u{FFFF}", "\u{10000}"]);
    }

    #[test]
    fn g_cross_1285_the_check_answer_keeps_its_json_shape() {
        let text = |op, args: &[Value]| {
            crate::js_readable::to_js_readable_json(&KvCheckWire::from(check_request(op, args))).unwrap()
        };
        assert_eq!(
            text(OsOp::KvGet, &[s("st"), s("k")]),
            r#"{"ok":{"store":"st","mode":"read","action":{"kind":"get","key":"k"}}}"#
        );
        assert_eq!(
            text(OsOp::KvPut, &[s("st"), s("k"), Value::Number(1.0)]),
            r#"{"ok":{"store":"st","mode":"write","action":{"kind":"put","key":"k","value":1}}}"#
        );
        assert_eq!(
            text(OsOp::KvDelete, &[s("st"), s("k")]),
            r#"{"ok":{"store":"st","mode":"write","action":{"kind":"delete","key":"k"}}}"#
        );
        assert_eq!(
            text(OsOp::KvScan, &[s("st"), s("p")]),
            r#"{"ok":{"store":"st","mode":"read","action":{"kind":"scan","prefix":"p","limit":null}}}"#
        );
        let ops: Value = crate::json_value::from_json_str(r#"[{"kind":"put","key":"a","value":true},{"kind":"delete","key":"b"}]"#).unwrap();
        assert_eq!(
            text(OsOp::KvBatch, &[s("st"), ops]),
            r#"{"ok":{"store":"st","mode":"write","action":{"kind":"batch","ops":[{"kind":"put","key":"a","value":true},{"kind":"delete","key":"b"}]}}}"#
        );
        assert_eq!(
            text(OsOp::KvGet, &[s("../x"), s("k")]),
            r#"{"error":{"kind":"invalid","message":"kv/get: kv store name \"../x\" is not [A-Za-z0-9._-]+"}}"#
        );
    }

    #[test]
    fn requests_are_checked_before_they_are_served() {
        let bad_store = check_request(OsOp::KvGet, &[s("../x"), s("k")]).err().unwrap();
        assert_eq!(bad_store.kind, OsErrorKind::Invalid);
        let bad_limit = check_request(OsOp::KvScan, &[s("st"), s(""), Value::Int(-1)]).err().unwrap();
        assert_eq!(bad_limit.kind, OsErrorKind::Invalid);
        let ok = check_request(OsOp::KvScan, &[s("st"), s("p"), Value::Int(2)]).ok().unwrap();
        assert_eq!(ok.mode, KvMode::Read);
        assert!(matches!(ok.action, KvAction::Scan { limit: Some(2), .. }));
        let put = check_request(OsOp::KvPut, &[s("st"), s("k"), Value::Number(f64::NAN)]).err().unwrap();
        assert_eq!(put.kind, OsErrorKind::Invalid);
    }
}
