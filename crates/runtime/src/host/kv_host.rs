//! The native answerer of the `kv/` asks (`kv/get|put|delete|scan|batch`), reached through the os answerer's family
//! routing. The host owns the namespace `kv:<app>:<locale>:<store>`; the kernel names only the store.
//!
//! ON-DISK LAYOUT, identical to `renderers/node/src/kv-node.ts` (a state directory is portable between the two):
//! `<stateDir>/kv/<app>/<locale>/<store>.json` is ONE JSON object, keys sorted by UTF-8 byte order, no whitespace,
//! JSON escaping the only escaping. A write whose line is as long as the store file or longer serializes the whole store
//! to `<store>.json.tmp-<random>`, fsyncs it, renames it over `<store>.json` and empties `<store>.log`. A smaller write
//! appends one line (a JSON list of `["p", key, value]` and `["d", key]` ops, the whole `kv/batch`) to `<store>.log` and
//! fsyncs it, so a write costs its own size and the log never outgrows the store; a line that is torn is no commit and is
//! ignored. A reader replays the log over the file. Without a state directory the store is a memory map.
//! A store's files have one writer, the kernel that opened them: they are read at the first ask and not again.
use orbital_core_base::json_value::from_json_str;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::os_host::{OsHost, OsRequirement};
use orbital_core_base::kv_wire::{check_request, check_segment, fail, order_scan, BatchOp, KvAction, KvRequest};
use orbital_core_base::os::{OsError, OsErrorKind, OsOp};
use orbital_core_base::str_utils::js_number_string;
use orbital_core_base::value::{Value, ValueMap};
use orbital_core_base::sync::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

/// One store's content; `String`'s order is UTF-8 byte order.
pub type KvTable = BTreeMap<String, Value>;

struct KvCached {
    table: KvTable,
    json_len: u64,
    log_len: u64,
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

    /// The stores of `schema` kept under `state_dir`, named as [`Self::name_program`] names them.
    pub fn of_program(state_dir: impl Into<PathBuf>, schema: &orbital_core_base::schema::types::OrbitalSchema) -> Self {
        let medium = Mutex::new(KvMedium::Directory(state_dir.into(), HashMap::new()));
        let stores = Self { medium, ..Self::default() };
        stores.name_program(schema);
        stores
    }

    /// Answer a `kv/` host-ask of a client kernel, which has already checked the asking orbital's grant (EXEC-DIST-13).
    pub fn answer_host_ask(&self, op: OsOp, args: &[Value]) -> Result<Value, OsError> {
        run(op, check_request(op, args)?, self)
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
            for (i, item) in items.view().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(&item, out);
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

/// Replay the committed lines of a log over `table`. A final line with no newline is a write that never finished and is
/// ignored; a complete line that does not read as a list of ops is a corrupt log.
fn replay_log(table: &mut KvTable, text: &str) -> Result<(), String> {
    for (number, line) in text.split_inclusive('\n').enumerate() {
        if !line.ends_with('\n') {
            break;
        }
        let corrupt = || format!("line {} is not a list of ops", number + 1);
        let parsed: Result<Value, _> = from_json_str(line.trim_end());
        let Ok(Value::Array(ops)) = parsed else { return Err(corrupt()) };
        for item in ops.view().iter() {
            let Value::Array(parts) = item.as_ref() else { return Err(corrupt()) };
            let parts = parts.view();
            match (parts.get(0).as_deref(), parts.get(1).as_deref(), parts.get(2).as_deref()) {
                (Some(Value::String(kind)), Some(Value::String(key)), Some(value)) if kind.as_str() == "p" => {
                    table.insert(key.as_str().to_string(), value.clone());
                }
                (Some(Value::String(kind)), Some(Value::String(key)), _) if kind.as_str() == "d" => {
                    table.remove(key.as_str());
                }
                _ => return Err(corrupt()),
            }
        }
    }
    Ok(())
}

fn load_store(op: OsOp, file: &Path, log: &Path) -> Result<(KvCached, bool), OsError> {
    let (mut table, json_len) = load_file(op, file)?;
    let mut log_len = 0;
    let mut torn = false;
    match std::fs::read_to_string(log) {
        Ok(text) => {
            log_len = text.len() as u64;
            torn = !text.is_empty() && !text.ends_with('\n');
            replay_log(&mut table, &text).map_err(|e| fail(op, OsErrorKind::Io, format!("kv log is corrupt: {e}")))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(fail(op, OsErrorKind::Io, format!("kv log read failed: {e}"))),
    }
    Ok((KvCached { table, json_len, log_len }, torn))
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

fn load_file(op: OsOp, file: &Path) -> Result<(KvTable, u64), OsError> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((KvTable::new(), 0)),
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
    Ok((fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect(), text.len() as u64))
}

fn commit_file(op: OsOp, dir: &Path, file: &Path, table: &KvTable) -> Result<u64, OsError> {
    let mut suffix = [0u8; 6];
    getrandom::getrandom(&mut suffix)
        .map_err(|e| fail(op, OsErrorKind::Io, format!("kv write failed: {e}")))?;
    let hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(format!(".tmp-{hex}"));
    let tmp = PathBuf::from(tmp);
    let text = serialize_table(table);
    let written = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut handle = std::fs::File::create(&tmp)?;
        handle.write_all(text.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        std::fs::rename(&tmp, file)
    })();
    written.map(|()| text.len() as u64).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(op, OsErrorKind::Io, format!("kv write failed: {e}"))
    })
}

/// The one place a folded log is emptied; if that fails, a reload replays it over the newer file (G-ORBITAL-CORE-470).
fn retire_log(op: OsOp, log: &Path) -> Result<(), OsError> {
    match std::fs::OpenOptions::new().write(true).truncate(true).open(log).and_then(|handle| handle.sync_all()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(fail(op, OsErrorKind::Io, format!("kv log could not be emptied: {e}"))),
    }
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
                if !cache.contains_key(&file) {
                    let (mut loaded, torn) = load_store(op, &file, &log)?;
                    if torn {
                        loaded.json_len = commit_file(op, &dir, &file, &loaded.table)?;
                        retire_log(op, &log)?;
                        loaded.log_len = 0;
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
                let committed = if held.log_len + line.len() as u64 > held.json_len {
                    commit_file(op, &dir, &file, &held.table).and_then(|written| {
                        retire_log(op, &log)?;
                        held.json_len = written;
                        held.log_len = 0;
                        Ok(())
                    })
                } else {
                    append_log(op, &dir, &log, &line).map(|()| held.log_len += line.len() as u64)
                };
                match committed {
                    Ok(()) => Ok(out),
                    Err(error) => {
                        cache.remove(&file);
                        Err(error)
                    }
                }
            }
        }
    }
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
    let request = check_request(op, args)?;
    let (store, mode) = (request.store.as_str(), request.mode);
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
    run(op, request, &host.handles.kv)
}

fn run(op: OsOp, request: KvRequest, stores: &KvStores) -> Result<Value, OsError> {
    let store = request.store.as_str();
    match request.action {
        KvAction::Get { key } => stores.with_table(op, store, |table| {
            Ok(match table.get(&key) {
                Some(value) => obj([("found", Value::Bool(true)), ("value", value.clone())]),
                None => obj([("found", Value::Bool(false))]),
            })
        }),
        KvAction::Put { key, value } => stores.with_table(op, store, |table| {
            table.put(key.clone(), value);
            Ok(obj([("storedKey", Value::string(key))]))
        }),
        KvAction::Delete { key } => stores.with_table(op, store, |table| {
            let existed = table.delete(&key);
            Ok(obj([("existed", Value::Bool(existed))]))
        }),
        KvAction::Scan { prefix, limit } => stores.with_table(op, store, |table| {
            let held: Vec<(String, Value)> = table
                .table()
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.as_bytes().starts_with(prefix.as_bytes()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let entries: Vec<Value> = order_scan(held, &prefix, limit)
                .into_iter()
                .map(|(k, v)| obj([("key", Value::string(k)), ("value", v)]))
                .collect();
            Ok(obj([("entries", Value::array(entries))]))
        }),
        KvAction::Batch(ops) => {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_torn_final_log_line_is_ignored() {
        let mut table = KvTable::new();
        replay_log(&mut table, "[[\"p\",\"a\",1]]\n[[\"p\",\"b\"").unwrap();
        assert!(table.contains_key("a"));
        assert!(!table.contains_key("b"));
    }

    #[test]
    fn an_unreadable_complete_log_line_is_an_error() {
        let mut table = KvTable::new();
        let error = replay_log(&mut table, "[[\"p\",\"a\",1]]\n[[\"p\",\n[[\"p\",\"c\",3]]\n").unwrap_err();
        assert_eq!(error, "line 2 is not a list of ops");
        assert!(replay_log(&mut KvTable::new(), "[[\"x\",\"a\"]]\n").is_err());
    }

    fn op(name: &str) -> OsOp {
        OsOp::from_name(name).expect("a kv op")
    }

    fn put_a(stores: &KvStores, value: &str) {
        stores
            .with_table(op("kv/put"), "rows", |table| {
                table.put("a".to_string(), Value::string(value.to_string()));
                Ok(())
            })
            .expect("put");
    }

    fn read_a(stores: &KvStores) -> Option<Value> {
        stores.with_table(op("kv/get"), "rows", |table| Ok(table.get("a").cloned())).expect("get")
    }

    #[test]
    fn the_kv_file_is_read_once_at_open_and_never_reread() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stores = KvStores::directory(dir.path(), "shop", "en");
        put_a(&stores, "mine");
        std::fs::write(dir.path().join("kv/shop/en/rows.json"), r#"{"a":"changed behind its back"}"#).expect("write");
        assert_eq!(read_a(&stores), Some(Value::string("mine".to_string())));
    }

    fn asked(stores: &KvStores, name: &str, args: serde_json::Value) -> Result<Value, OsError> {
        let args: Vec<Value> = from_json_str(&args.to_string()).expect("args");
        stores.answer_host_ask(op(name), &args)
    }

    fn program(locales: serde_json::Value) -> orbital_core_base::schema::types::OrbitalSchema {
        orbital_core_base::json_value::from_json_value(&serde_json::json!({ "name": "shop", "typeContractVersion": 1, "locales": locales, "orbitals": [] })).expect("program")
    }

    #[test]
    fn a_clients_ask_is_kept_for_the_programs_next_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let shop = program(serde_json::json!(["ar", "en"]));
        asked(&KvStores::of_program(dir.path(), &shop), "kv/put", serde_json::json!(["settings", "game", { "volume": 0.6 }])).expect("put");
        let next = KvStores::of_program(dir.path(), &shop);
        let read = asked(&next, "kv/get", serde_json::json!(["settings", "game"])).expect("get");
        assert_eq!(json_text(&read), r#"{"found":true,"value":{"volume":0.6}}"#);
        assert!(dir.path().join("kv/shop/ar").is_dir(), "under the program's default locale, whatever the viewer picks");
        assert_eq!(asked(&next, "kv/put", serde_json::json!(["settings"])).unwrap_err().kind, OsErrorKind::Invalid, "control: a malformed ask");
    }

    #[test]
    fn control_a_program_with_no_locale_has_no_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stores = KvStores::of_program(dir.path(), &program(serde_json::json!(null)));
        assert_eq!(asked(&stores, "kv/get", serde_json::json!(["settings", "game"])).unwrap_err().kind, OsErrorKind::Unsupported);
    }

    #[test]
    fn control_a_reopened_store_reads_what_was_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        put_a(&KvStores::directory(dir.path(), "shop", "en"), "mine");
        let reopened = KvStores::directory(dir.path(), "shop", "en");
        assert_eq!(read_a(&reopened), Some(Value::string("mine".to_string())));
    }

    #[test]
    fn a_log_that_cannot_be_retired_fails_the_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stores = KvStores::directory(dir.path(), "shop", "en");
        put_a(&stores, "old");
        let log = dir.path().join("kv/shop/en/rows.log");
        std::fs::create_dir(&log).expect("mkdir");
        std::fs::write(log.join("held"), "x").expect("write");
        let newer = "n".repeat(100);
        let outcome = stores.with_table(op("kv/put"), "rows", |table| {
            table.put("a".to_string(), Value::string(newer.clone()));
            Ok(())
        });
        assert!(outcome.is_err());
        std::fs::remove_dir_all(&log).expect("rmdir");
        let reopened = KvStores::directory(dir.path(), "shop", "en");
        assert_eq!(read_a(&reopened), Some(Value::string(newer)));
    }

    #[test]
    fn control_retiring_a_missing_log_succeeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(retire_log(op("kv/put"), &dir.path().join("rows.log")).is_ok());
    }

    #[test]
    fn a_retired_log_is_empty_and_replays_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stores = KvStores::directory(dir.path(), "shop", "en");
        let log = dir.path().join("kv/shop/en/rows.log");
        put_a(&stores, &"o".repeat(100));
        put_a(&stores, "logged");
        assert!(std::fs::metadata(&log).expect("log").len() > 0);
        let newer = "n".repeat(200);
        put_a(&stores, &newer);
        assert_eq!(std::fs::metadata(&log).expect("log").len(), 0);
        let reopened = KvStores::directory(dir.path(), "shop", "en");
        assert_eq!(read_a(&reopened), Some(Value::string(newer)));
    }
}
