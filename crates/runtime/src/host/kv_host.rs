//! The native answerer of the `kv/` asks (`kv/get|put|delete|scan|batch`), reached through the os answerer's family
//! routing. The host owns the namespace `kv:<app>:<locale>:<store>`; the kernel names only the store.
//!
//! ON-DISK LAYOUT, identical to `renderers/node/src/kv-node.ts` (a state directory is portable between the two):
//! `<stateDir>/kv/<app>/<locale>/<store>.json` is ONE JSON object, keys sorted by UTF-8 byte order, no whitespace,
//! JSON escaping the only escaping. A write whose line is as long as the store file or longer serializes the whole store
//! to `<store>.json.tmp-<random>`, fsyncs it, renames it over `<store>.json` and removes `<store>.log`. A smaller write
//! appends one line (a JSON list of `["p", key, value]` and `["d", key]` ops, the whole `kv/batch`) to `<store>.log` and
//! fsyncs it, so a write costs its own size and the log never outgrows the store; a line that is torn is no commit and is
//! ignored. A reader replays the log over the file. Without a state directory the store is a memory map.
use orbital_core_base::json_value::from_json_str;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::os_host::{KvMode, OsHost, OsRequirement};
use orbital_core_base::os::{OsError, OsErrorKind, OsOp};
use orbital_core_base::str_utils::js_number_string;
use orbital_core_base::value::{Value, ValueMap};
use orbital_core_base::sync::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

/// One store's content; `String`'s order is UTF-8 byte order.
pub type KvTable = BTreeMap<String, Value>;

/// What a store's files held when this host last read or wrote them: a change by anyone else shows in a stamp.
#[derive(Clone, PartialEq)]
struct FileStamp(Option<(std::time::SystemTime, u64)>);

impl FileStamp {
    fn of(file: &Path) -> Self {
        Self(std::fs::metadata(file).ok().and_then(|meta| Some((meta.modified().ok()?, meta.len()))))
    }

    fn len(&self) -> u64 {
        self.0.map_or(0, |(_, len)| len)
    }
}

struct KvCached {
    table: KvTable,
    json: FileStamp,
    log: FileStamp,
}

enum KvMedium {
    Memory(HashMap<String, KvTable>),
    Directory(PathBuf, HashMap<PathBuf, KvCached>),
}

/// A store's table with the writes made on it, in order.
struct KvTx<'a> {
    table: &'a mut KvTable,
    ops: Vec<BatchOp>,
}

impl KvTx<'_> {
    fn get(&self, key: &str) -> Option<&Value> {
        self.table.get(key)
    }

    fn put(&mut self, key: String, value: Value) {
        self.table.insert(key.clone(), value.clone());
        self.ops.push(BatchOp::Put(key, value));
    }

    fn delete(&mut self, key: &str) -> bool {
        let existed = self.table.remove(key).is_some();
        if existed {
            self.ops.push(BatchOp::Delete(key.to_string()));
        }
        existed
    }

    fn table(&self) -> &KvTable {
        self.table
    }
}

/// Where one program instance keeps its kv stores, and the app and locale its namespaces are under.
pub struct KvStores {
    namespace: orbital_core_base::sync::RwLock<Option<(String, String)>>,
    medium: Mutex<KvMedium>,
}

impl Default for KvStores {
    /// No namespace: every `kv/` ask is `unsupported` until the host names the app and locale.
    fn default() -> Self {
        Self {
            namespace: orbital_core_base::sync::RwLock::new(None),
            medium: Mutex::new(KvMedium::Memory(HashMap::new())),
        }
    }
}

impl KvStores {
    pub fn memory(app: &str, locale: &str) -> Self {
        Self {
            namespace: orbital_core_base::sync::RwLock::new(Some((app.to_string(), locale.to_string()))),
            medium: Mutex::new(KvMedium::Memory(HashMap::new())),
        }
    }

    /// Name the app and locale of a host created without one; `false` when it is already named (the first name stands).
    pub fn name(&self, app: &str, locale: &str) -> bool {
        let mut namespace = self.namespace.write();
        if namespace.is_some() {
            return false;
        }
        *namespace = Some((app.to_string(), locale.to_string()));
        true
    }

    /// Name the store for a program: its name, under its default locale (the first it declares, as `effective_locale`
    /// falls back to). A program that declares no locale leaves the store unnamed, so every `kv/` ask is `unsupported`.
    pub fn name_program(&self, schema: &orbital_core_base::schema::types::OrbitalSchema) -> bool {
        match schema.locales.as_ref().and_then(|locales| locales.first()) {
            Some(locale) => self.name(&schema.name, locale),
            None => false,
        }
    }

    pub fn namespace(&self) -> Option<(String, String)> {
        self.namespace.read().clone()
    }

    pub fn directory(state_dir: impl Into<PathBuf>, app: &str, locale: &str) -> Self {
        Self {
            namespace: orbital_core_base::sync::RwLock::new(Some((app.to_string(), locale.to_string()))),
            medium: Mutex::new(KvMedium::Directory(state_dir.into(), HashMap::new())),
        }
    }
}

fn fail(op: OsOp, kind: OsErrorKind, what: impl std::fmt::Display) -> OsError {
    OsError::new(kind, format!("{}: {what}", op.name()))
}

fn check_segment(op: OsOp, what: &str, seg: &str) -> Result<(), OsError> {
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

fn string_arg<'a>(op: OsOp, args: &'a [Value], i: usize, what: &str) -> Result<&'a str, OsError> {
    match args.get(i) {
        Some(Value::String(s)) => Ok(s),
        _ => Err(fail(
            op,
            OsErrorKind::Invalid,
            format!("kv {what} must be a string"),
        )),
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
        Value::Int(i) if orbital_core_base::value::exact_float(*i).is_some() => Ok(()),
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
            .iter()
            .enumerate()
            .try_for_each(|(i, v)| check_json(op, v, &format!("{path}[{i}]"))),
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

/// `JSON.stringify` of a checked JSON value: JS number spelling, JSON escaping, object fields in their order.
pub fn json_text(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_string(s: &str, out: &mut String) {
    out.push_str(&serde_json::to_string(s).unwrap_or_default());
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null | Value::Lambda(_) | Value::Sealed(_) | Value::Blob(_) => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&js_number_string(*n)),
        Value::Int(i) => out.push_str(&i.to_string()),
        Value::Bytes(b) => write_string(&orbital_core_base::codec::base64_encode(b), out),
        Value::String(s) => write_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(k, out);
                out.push(':');
                write_json(v, out);
            }
            out.push('}');
        }
    }
}

/// The store file's bytes: one JSON object, keys in UTF-8 byte order.
pub fn serialize_table(table: &KvTable) -> String {
    let mut out = String::from("{");
    for (i, (k, v)) in table.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(k, &mut out);
        out.push(':');
        write_json(v, &mut out);
    }
    out.push('}');
    out
}

fn store_file(state_dir: &Path, app: &str, locale: &str, store: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = state_dir.join("kv").join(app).join(locale);
    let file = dir.join(format!("{store}.json"));
    let log = dir.join(format!("{store}.log"));
    (dir, file, log)
}

/// One log line: the ops of one write, as a JSON list.
fn log_line(ops: &[BatchOp]) -> String {
    let mut out = String::from("[");
    for (i, item) in ops.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match item {
            BatchOp::Put(key, value) => {
                out.push_str("[\"p\",");
                write_string(key, &mut out);
                out.push(',');
                write_json(value, &mut out);
                out.push(']');
            }
            BatchOp::Delete(key) => {
                out.push_str("[\"d\",");
                write_string(key, &mut out);
                out.push(']');
            }
        }
    }
    out.push_str("]\n");
    out
}

/// Replay the committed lines of a log over `table`; the last line, when it has no newline or does not parse, is a
/// write that never finished and is ignored.
fn replay_log(table: &mut KvTable, text: &str) {
    for line in text.split_inclusive('\n') {
        if !line.ends_with('\n') {
            return;
        }
        let parsed: Result<Value, _> = from_json_str(line.trim_end());
        let Ok(Value::Array(ops)) = parsed else { return };
        for item in ops.iter() {
            let Value::Array(parts) = item else { continue };
            match (parts.first(), parts.get(1), parts.get(2)) {
                (Some(Value::String(kind)), Some(Value::String(key)), Some(value)) if kind.as_str() == "p" => {
                    table.insert(key.as_str().to_string(), value.clone());
                }
                (Some(Value::String(kind)), Some(Value::String(key)), _) if kind.as_str() == "d" => {
                    table.remove(key.as_str());
                }
                _ => {}
            }
        }
    }
}

fn load_store(op: OsOp, file: &Path, log: &Path) -> Result<(KvCached, bool), OsError> {
    let json = FileStamp::of(file);
    let log_stamp = FileStamp::of(log);
    let mut table = load_file(op, file)?;
    let mut torn = false;
    match std::fs::read_to_string(log) {
        Ok(text) => {
            torn = !text.is_empty() && !text.ends_with('\n');
            replay_log(&mut table, &text);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(fail(op, OsErrorKind::Io, format!("kv log read failed: {e}"))),
    }
    Ok((KvCached { table, json, log: log_stamp }, torn))
}

fn append_log(op: OsOp, dir: &Path, log: &Path, line: &str) -> Result<(), OsError> {
    let appended = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut handle = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
        handle.write_all(line.as_bytes())?;
        handle.sync_all()
    })();
    appended.map_err(|e| fail(op, OsErrorKind::Io, format!("kv write failed: {e}")))
}

fn load_file(op: OsOp, file: &Path) -> Result<KvTable, OsError> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(KvTable::new()),
        Err(e) => return Err(fail(op, OsErrorKind::Io, format!("kv read failed: {e}"))),
    };
    let parsed: Value = from_json_str(&text).map_err(|e| {
        fail(
            op,
            OsErrorKind::Io,
            format!("kv store file is corrupt: {e}"),
        )
    })?;
    let Value::Object(fields) = parsed else {
        return Err(fail(
            op,
            OsErrorKind::Io,
            "kv store file is not a JSON object",
        ));
    };
    Ok(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn commit_file(op: OsOp, dir: &Path, file: &Path, table: &KvTable) -> Result<(), OsError> {
    let mut suffix = [0u8; 6];
    getrandom::getrandom(&mut suffix)
        .map_err(|e| fail(op, OsErrorKind::Io, format!("kv write failed: {e}")))?;
    let hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(format!(".tmp-{hex}"));
    let tmp = PathBuf::from(tmp);
    let written = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut handle = std::fs::File::create(&tmp)?;
        handle.write_all(serialize_table(table).as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        std::fs::rename(&tmp, file)
    })();
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(op, OsErrorKind::Io, format!("kv write failed: {e}"))
    })
}

impl KvStores {
    /// Run `f` on the store's table under the one lock; the writes it makes are committed as one unit.
    fn with_table<R>(
        &self,
        op: OsOp,
        store: &str,
        f: impl FnOnce(&mut KvTx<'_>) -> Result<R, OsError>,
    ) -> Result<R, OsError> {
        let Some((app, locale)) = self.namespace() else {
            return Err(fail(
                op,
                OsErrorKind::Unsupported,
                "no kv namespace is configured on this host",
            ));
        };
        let (app, locale) = (app.as_str(), locale.as_str());
        check_segment(op, "app", app)?;
        check_segment(op, "locale", locale)?;
        let mut medium = self.medium.lock();
        match &mut *medium {
            KvMedium::Memory(tables) => {
                let id = format!("kv:{app}:{locale}:{store}");
                let table = tables.entry(id).or_default();
                f(&mut KvTx { table, ops: Vec::new() })
            }
            KvMedium::Directory(state_dir, cache) => {
                let (dir, file, log) = store_file(state_dir, app, locale, store);
                let (json_now, log_now) = (FileStamp::of(&file), FileStamp::of(&log));
                let fresh = cache.get(&file).is_some_and(|held| held.json == json_now && held.log == log_now);
                if !fresh {
                    let (mut loaded, torn) = load_store(op, &file, &log)?;
                    if torn {
                        commit_file(op, &dir, &file, &loaded.table)?;
                        let _ = std::fs::remove_file(&log);
                        loaded.json = FileStamp::of(&file);
                        loaded.log = FileStamp::of(&log);
                    }
                    cache.insert(file.clone(), loaded);
                }
                let held = cache.get_mut(&file).ok_or_else(|| fail(op, OsErrorKind::Io, "kv store is not held"))?;
                let mut tx = KvTx { table: &mut held.table, ops: Vec::new() };
                let outcome = f(&mut tx);
                let ops = tx.ops;
                let out = match outcome {
                    Ok(out) => out,
                    Err(error) => {
                        cache.remove(&file);
                        return Err(error);
                    }
                };
                if ops.is_empty() {
                    return Ok(out);
                }
                let line = log_line(&ops);
                let committed = if held.log.len() + line.len() as u64 > held.json.len() {
                    commit_file(op, &dir, &file, &held.table).map(|()| {
                        let _ = std::fs::remove_file(&log);
                    })
                } else {
                    append_log(op, &dir, &log, &line)
                };
                match committed {
                    Ok(()) => {
                        held.json = FileStamp::of(&file);
                        held.log = FileStamp::of(&log);
                        Ok(out)
                    }
                    Err(error) => {
                        cache.remove(&file);
                        Err(error)
                    }
                }
            }
        }
    }
}

enum BatchOp {
    Put(String, Value),
    Delete(String),
}

fn batch_ops(op: OsOp, args: &[Value]) -> Result<Vec<BatchOp>, OsError> {
    let Some(Value::Array(items)) = args.get(1) else {
        return Err(fail(
            op,
            OsErrorKind::Invalid,
            "kv batch ops must be a list",
        ));
    };
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let Value::Object(fields) = item else {
                return Err(fail(
                    op,
                    OsErrorKind::Invalid,
                    format!("kv batch op {i} is not an object"),
                ));
            };
            let Some(Value::String(key)) = fields.get("key") else {
                return Err(fail(
                    op,
                    OsErrorKind::Invalid,
                    format!("kv batch op {i} key must be a string"),
                ));
            };
            match fields.get("kind") {
                Some(Value::String(kind)) if kind == "put" => {
                    let value = fields.get("value").ok_or_else(|| {
                        fail(
                            op,
                            OsErrorKind::Invalid,
                            format!("kv value at ops[{i}].value is not JSON"),
                        )
                    })?;
                    check_json(op, value, &format!("ops[{i}].value"))?;
                    Ok(BatchOp::Put(key.clone().into_inner(), value.clone()))
                }
                Some(Value::String(kind)) if kind == "delete" => Ok(BatchOp::Delete(key.clone().into_inner())),
                _ => Err(fail(
                    op,
                    OsErrorKind::Invalid,
                    format!("kv batch op {i} has unknown kind"),
                )),
            }
        })
        .collect()
}

fn obj<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(
        (fields
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect::<ValueMap>()).into(),
    )
}

/// Answer one `kv/` ask: arguments are checked (`invalid`), then the store's grant (`denied`), then the store is used.
pub fn answer(op: OsOp, args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let store = string_arg(op, args, 0, "store")?;
    check_segment(op, "store", store)?;
    let mode = match op {
        OsOp::KvGet | OsOp::KvScan => KvMode::Read,
        _ => KvMode::Write,
    };
    let checked = match op {
        OsOp::KvGet | OsOp::KvDelete => string_arg(op, args, 1, "key").map(|_| ()),
        OsOp::KvPut => string_arg(op, args, 1, "key").and_then(|_| match args.get(2) {
            Some(value) => check_json(op, value, "value"),
            None => Err(fail(
                op,
                OsErrorKind::Invalid,
                "kv value at value is not JSON",
            )),
        }),
        OsOp::KvScan => string_arg(op, args, 1, "prefix").and_then(|_| match args.get(2) {
            None => Ok(()),
            Some(limit) if limit.as_int().is_some_and(|n| n >= 0) => Ok(()),
            Some(_) => Err(fail(
                op,
                OsErrorKind::Invalid,
                "kv scan limit must be a non-negative integer",
            )),
        }),
        OsOp::KvBatch => batch_ops(op, args).map(|_| ()),
        _ => Err(fail(op, OsErrorKind::Unsupported, "not a kv operation")),
    };
    checked?;
    if !host.grants.allows(&OsRequirement::Kv {
        store: store.to_string(),
        mode,
    }) {
        return Err(fail(
            op,
            OsErrorKind::Denied,
            format!("no kv grant covers {} on store {store:?}", mode.name()),
        ));
    }
    let stores = &host.handles.kv;
    match op {
        OsOp::KvGet => {
            let key = string_arg(op, args, 1, "key")?;
            stores.with_table(op, store, |table| {
                Ok(match table.get(key) {
                    Some(value) => obj([("found", Value::Bool(true)), ("value", value.clone())]),
                    None => obj([("found", Value::Bool(false))]),
                })
            })
        }
        OsOp::KvPut => {
            let key = string_arg(op, args, 1, "key")?.to_string();
            let value = args[2].clone();
            stores.with_table(op, store, |table| {
                table.put(key.clone(), value);
                Ok(obj([("storedKey", Value::string(key))]))
            })
        }
        OsOp::KvDelete => {
            let key = string_arg(op, args, 1, "key")?;
            stores.with_table(op, store, |table| {
                let existed = table.delete(key);
                Ok(obj([("existed", Value::Bool(existed))]))
            })
        }
        OsOp::KvScan => {
            let prefix = string_arg(op, args, 1, "prefix")?;
            let limit = args.get(2).and_then(Value::as_int).and_then(|n| usize::try_from(n).ok());
            stores.with_table(op, store, |table| {
                let entries: Vec<Value> = table
                    .table()
                    .range(prefix.to_string()..)
                    .take_while(|(k, _)| k.as_bytes().starts_with(prefix.as_bytes()))
                    .take(limit.unwrap_or(usize::MAX))
                    .map(|(k, v)| obj([("key", Value::string(k.clone())), ("value", v.clone())]))
                    .collect();
                Ok(obj([("entries", Value::array(entries))]))
            })
        }
        OsOp::KvBatch => {
            let ops = batch_ops(op, args)?;
            let applied = ops.len();
            stores.with_table(op, store, |table| {
                for item in ops {
                    match item {
                        BatchOp::Put(key, value) => table.put(key, value),
                        BatchOp::Delete(key) => {
                            table.delete(&key);
                        }
                    }
                }
                Ok(obj([("applied", Value::Number(applied as f64))]))
            })
        }
        _ => Err(fail(op, OsErrorKind::Unsupported, "not a kv operation")),
    }
}
