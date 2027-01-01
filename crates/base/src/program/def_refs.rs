//! Repeated expression subtrees written once per document (G-CROSS-637). Inside [`to_vec_with_defs`], a list or record
//! of an S-expression that another holder shares is written the first time as `{ "$def": n, "value": … }` and afterwards
//! as `{ "$def": n }`; reading resolves each id against the document's own interning scope. Outside the scope a program
//! is written exactly as before. This is storage only: a document read back equals the plain encoding.

use std::cell::RefCell;
use std::collections::HashMap;

/// Key of a repeated-subtree leaf.
pub const DEF_MARKER: &str = "$def";

/// Whether `key` would be read as [`DEF_MARKER`] in a `$def` document: the marker or one already escaped (`$$def`, …).
/// A value's own such key is written with one more `$` and read back with one less (G-ORBITAL-CORE-378).
pub fn is_marker_key(key: &str) -> bool {
    key.strip_suffix("def").is_some_and(|dollars| !dollars.is_empty() && dollars.bytes().all(|b| b == b'$'))
}

/// `key` as a `$def` document writes it.
pub fn escape_key(key: &str) -> std::borrow::Cow<'_, str> {
    if is_marker_key(key) {
        std::borrow::Cow::Owned(format!("${key}"))
    } else {
        std::borrow::Cow::Borrowed(key)
    }
}

/// `key` as a `$def` document reads it back.
pub fn unescape_key(key: &str) -> &str {
    if key.starts_with("$$") && is_marker_key(key) {
        &key[1..]
    } else {
        key
    }
}

/// Whether a `$def` document is being written, so a value's own marker-spelled key is escaped.
pub(crate) fn writing_defs() -> bool {
    WRITING.with(|w| w.borrow().is_some())
}

struct WriteScope {
    ids: HashMap<usize, u64>,
    next: u64,
    /// When set, only these nodes are written as definitions: the ones a counting pass met more than once.
    only: Option<std::collections::HashSet<usize>>,
}

thread_local! {
    static WRITING: RefCell<Option<WriteScope>> = const { RefCell::new(None) };
}

/// The codec scratch of one scope: what [`Scoped`] installs, and holds of the outer scope until it drops.
#[derive(Default)]
struct Scratch {
    write: Option<WriteScope>,
    tally: Option<HashMap<usize, u32>>,
    counting: Option<std::collections::HashSet<usize>>,
    digest: Option<DigestScope>,
}

impl Scratch {
    fn swap(&mut self) {
        self.write = WRITING.with(|w| w.replace(self.write.take()));
        self.tally = TALLY.with(|t| t.replace(self.tally.take()));
        self.counting = COUNTING.with(|c| c.replace(self.counting.take()));
        self.digest = DIGESTING.with(|d| d.replace(self.digest.take()));
    }
}

/// A scope that sees only its own scratch and gives the outer one back on drop.
struct Scoped(Scratch);

impl Scoped {
    fn enter(mut own: Scratch) -> Self {
        own.swap();
        Scoped(own)
    }
}

impl Drop for Scoped {
    fn drop(&mut self) {
        self.0.swap();
    }
}

/// `value` as JSON with every shared expression subtree after its first occurrence written as a `$def` reference.
pub fn to_vec_with_defs<T: serde::Serialize + ?Sized>(value: &T) -> serde_json::Result<Vec<u8>> {
    let _scoped = Scoped::enter(Scratch { write: Some(WriteScope { ids: HashMap::new(), next: 0, only: None }), ..Scratch::default() });
    serde_json::to_vec(value)
}

thread_local! {
    static TALLY: RefCell<Option<HashMap<usize, u32>>> = const { RefCell::new(None) };
}

/// Inside a counting pass: whether the shared node at `at` was met before, so its children are not walked again.
pub(crate) fn tallied_before(at: usize, shared: bool) -> bool {
    shared
        && TALLY.with(|t| {
            t.borrow_mut().as_mut().is_some_and(|tally| {
                let times = tally.entry(at).or_insert(0);
                *times += 1;
                *times > 1
            })
        })
}

/// Whether a once-pass or a counting pass already met the shared node at `at`.
pub(crate) fn seen_before(at: usize, shared: bool) -> bool {
    counted_before(at, shared) || tallied_before(at, shared)
}

/// `value` written by `write` with each list or record that appears in it more than once (the same allocation, a
/// `Value` or an expression) written in full the first time as `{ "$def": n, "value": … }` and as `{ "$def": n }` after:
/// a held value nothing repeats is written plainly, and a repeated part is walked and written once (G-ORBITAL-CORE-375).
pub fn write_with_repeats<T: serde::Serialize + ?Sized, R>(value: &T, write: impl FnOnce(&T) -> serde_json::Result<R>) -> serde_json::Result<R> {
    let tallied = {
        let _scoped = Scoped::enter(Scratch { tally: Some(HashMap::new()), ..Scratch::default() });
        len_plain(value)?;
        TALLY.with(|t| t.borrow_mut().take()).unwrap_or_default()
    };
    let only: std::collections::HashSet<usize> = tallied.into_iter().filter(|(_, times)| *times > 1).map(|(at, _)| at).collect();
    let _scoped = Scoped::enter(Scratch { write: Some(WriteScope { ids: HashMap::new(), next: 0, only: Some(only) }), ..Scratch::default() });
    write(value)
}

fn len_plain<T: serde::Serialize + ?Sized>(value: &T) -> serde_json::Result<()> {
    #[cfg(feature = "std")]
    {
        serde_json::to_writer(std::io::sink(), value)
    }
    #[cfg(not(feature = "std"))]
    {
        serde_json::to_vec(value).map(|_| ())
    }
}

/// Whether a [`write_with_repeats`] scope is open: only there is a shared value list or record written as a definition;
/// a program document ([`to_vec_with_defs`]) defines expressions only.
fn writing_repeats() -> bool {
    WRITING.with(|w| w.borrow().as_ref().is_some_and(|scope| scope.only.is_some()))
}

/// How a shared value list or record is written in whatever scope is open: once in a counting pass, as a definition or
/// a reference in a [`write_with_repeats`] scope, plainly otherwise. `body` is the node's own contents.
pub(crate) fn write_node<S: serde::Serializer, B: serde::Serialize + ?Sized>(at: usize, shared: bool, serializer: S, body: &B) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    if seen_before(at, shared) {
        return serializer.serialize_unit();
    }
    // A shared value is hashed once in a digest scope, as a shared expression is (G-ORBITAL-CORE-376).
    if digesting() {
        let digest = node_digest(at, shared, || sha256_of(body)).map_err(serde::ser::Error::custom)?;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("$sha256", &digest.iter().map(|b| format!("{b:02x}")).collect::<String>())?;
        return map.end();
    }
    if !writing_repeats() {
        return body.serialize(serializer);
    }
    match decide(at, shared) {
        DefWrite::Plain => body.serialize(serializer),
        DefWrite::Reference(id) => {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry(DEF_MARKER, &id)?;
            map.end()
        }
        DefWrite::First(id) => {
            let mut map = serializer.serialize_map(Some(2))?;
            map.serialize_entry(DEF_MARKER, &id)?;
            map.serialize_entry("value", body)?;
            map.end()
        }
    }
}

thread_local! {
    static READING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct EndRead(bool);

impl Drop for EndRead {
    fn drop(&mut self) {
        READING.with(|r| r.set(self.0));
    }
}

/// Runs `read` with `$def` reserved: inside, a [`crate::value::Value`] read resolves `$def` records at any position.
pub(crate) fn reading_program<R>(read: impl FnOnce() -> R) -> R {
    let _end = EndRead(READING.with(|r| r.replace(true)));
    read()
}

/// Whether a program document is being read, so `$def` is a reference rather than an ordinary key.
pub(crate) fn reading() -> bool {
    READING.with(std::cell::Cell::get)
}

pub(crate) enum DefWrite {
    Plain,
    First(u64),
    Reference(u64),
}

/// How the node at `at` is written: plain outside a scope or when nothing else holds it, else first or by reference.
pub(crate) fn decide(at: usize, shared: bool) -> DefWrite {
    if !shared {
        return DefWrite::Plain;
    }
    WRITING.with(|w| match w.borrow_mut().as_mut() {
        None => DefWrite::Plain,
        Some(scope) if scope.only.as_ref().is_some_and(|only| !only.contains(&at)) => DefWrite::Plain,
        Some(scope) => match scope.ids.get(&at) {
            Some(id) => DefWrite::Reference(*id),
            None => {
                let id = scope.next;
                scope.next += 1;
                scope.ids.insert(at, id);
                DefWrite::First(id)
            }
        },
    })
}

/// Inside [`digest_scope`], every S-expression list or record is written as the SHA-256 of its own written form, its
/// children already written so: a node's hash is the same whether one holder or many share it, and a shared node is hashed
/// once however many places hold it (G-ORBITAL-CORE-375).
struct DigestScope {
    shared: HashMap<usize, [u8; 32]>,
    known: Option<std::sync::Arc<NodeDigests>>,
}

/// The hashes of shared nodes, kept from one digest to the next and for every thread. A node is known by its address, so
/// whoever digests with this holds each value it digested for as long as it lives.
#[derive(Debug, Default)]
pub struct NodeDigests([crate::sync::Mutex<HashMap<usize, [u8; 32]>>; 16]);

impl NodeDigests {
    fn shard(&self, at: usize) -> crate::sync::MutexGuard<'_, HashMap<usize, [u8; 32]>> {
        self.0[(at >> 6) % self.0.len()].lock()
    }

    pub fn holds(&self, at: usize) -> bool {
        self.shard(at).contains_key(&at)
    }

    /// How many nodes are known.
    pub fn len(&self) -> usize {
        self.0.iter().map(|shard| shard.lock().len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

thread_local! {
    static DIGESTING: RefCell<Option<DigestScope>> = const { RefCell::new(None) };
}

/// Runs `run` with expression nodes written as their hashes; a nested call joins the outer digest scope.
pub fn digest_scope<R>(run: impl FnOnce() -> R) -> R {
    digest_scope_in(None, run)
}

/// [`digest_scope`] that finds the nodes `known` holds and leaves the ones it hashes there.
pub fn digest_scope_with<R>(known: &std::sync::Arc<NodeDigests>, run: impl FnOnce() -> R) -> R {
    digest_scope_in(Some(std::sync::Arc::clone(known)), run)
}

fn digest_scope_in<R>(known: Option<std::sync::Arc<NodeDigests>>, run: impl FnOnce() -> R) -> R {
    let _scoped = (!digesting()).then(|| Scoped::enter(Scratch { digest: Some(DigestScope { shared: HashMap::new(), known }), ..Scratch::default() }));
    run()
}

pub(crate) fn digesting() -> bool {
    DIGESTING.with(|d| d.borrow().is_some())
}

/// The hash of the node at `at`: the one already taken for a shared node, else `hash()`, kept when the node is shared.
pub(crate) fn node_digest<E>(at: usize, shared: bool, hash: impl FnOnce() -> Result<[u8; 32], E>) -> Result<[u8; 32], E> {
    if shared {
        let held = DIGESTING.with(|d| {
            let scope = d.borrow();
            let scope = scope.as_ref()?;
            scope.shared.get(&at).copied().or_else(|| scope.known.as_ref()?.shard(at).get(&at).copied())
        });
        if let Some(held) = held {
            return Ok(held);
        }
    }
    let digest = hash()?;
    if shared {
        DIGESTING.with(|d| {
            if let Some(scope) = d.borrow_mut().as_mut() {
                scope.shared.insert(at, digest);
                if let Some(known) = &scope.known {
                    known.shard(at).insert(at, digest);
                }
            }
        });
    }
    Ok(digest)
}

/// The SHA-256 of `value` written as JSON, streamed into the hash with no copy of the text.
pub fn sha256_of<T: serde::Serialize + ?Sized>(value: &T) -> serde_json::Result<[u8; 32]> {
    use sha2::Digest;
    #[cfg(feature = "std")]
    {
        struct Hashing(sha2::Sha256);
        impl std::io::Write for Hashing {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut hashing = Hashing(sha2::Sha256::new());
        serde_json::to_writer(&mut hashing, value)?;
        Ok(hashing.0.finalize().into())
    }
    #[cfg(not(feature = "std"))]
    {
        Ok(sha2::Sha256::digest(serde_json::to_vec(value)?).into())
    }
}

thread_local! {
    static COUNTING: RefCell<Option<std::collections::HashSet<usize>>> = const { RefCell::new(None) };
}

/// Inside a once-pass ([`len_once`], [`once`]): whether the shared node at `at` was already met, so it is not read again.
pub(crate) fn counted_before(at: usize, shared: bool) -> bool {
    shared && COUNTING.with(|c| c.borrow_mut().as_mut().is_some_and(|seen| !seen.insert(at)))
}

/// `f` with a once-pass installed: a shared node is read the first time and skipped after, nested passes each with
/// their own set.
pub(crate) fn once<R>(f: impl FnOnce() -> R) -> R {
    let _scoped = Scoped::enter(Scratch { counting: Some(std::collections::HashSet::new()), ..Scratch::default() });
    f()
}

/// Whether `value` written as JSON takes at most `max` bytes, every shared part as often as it is written; writing stops
/// at the first byte past it.
pub fn written_within<T: serde::Serialize + ?Sized>(value: &T, max: usize) -> bool {
    #[cfg(feature = "std")]
    {
        struct Room(usize);
        impl std::io::Write for Room {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.checked_sub(bytes.len()).ok_or(std::io::ErrorKind::WriteZero)?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        serde_json::to_writer(Room(max), value).is_ok()
    }
    #[cfg(not(feature = "std"))]
    {
        serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= max)
    }
}

/// How many bytes `value` takes written as JSON with each expression list or record it holds in several places counted
/// once: what it holds, whatever else holds its parts for the moment. Counted with no copy of the text.
pub fn len_once<T: serde::Serialize + ?Sized>(value: &T) -> serde_json::Result<u64> {
    let _scoped = Scoped::enter(Scratch { counting: Some(std::collections::HashSet::new()), ..Scratch::default() });
    #[cfg(feature = "std")]
    {
        struct Counting(u64);
        impl std::io::Write for Counting {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 += bytes.len() as u64;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut counting = Counting(0);
        serde_json::to_writer(&mut counting, value)?;
        Ok(counting.0)
    }
    #[cfg(not(feature = "std"))]
    {
        Ok(serde_json::to_vec(value)?.len() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::{from_json_slice, from_json_str, from_json_value};
    use crate::schema::sexpr::SExpression;

    fn repeated() -> SExpression {
        let presets: SExpression = from_json_value(&(serde_json::json!({ "naqsh": { "fill": "#0d0f1e" }, "glass": { "fill": "#ffffff" } }))).unwrap();
        let read = |name: &str| SExpression::Array(vec![SExpression::from("object/get"), presets.clone(), SExpression::from(name)].into());
        SExpression::Array(vec![read("a"), read("b"), read("c")].into())
    }

    #[test]
    fn a_repeated_subtree_is_written_once_and_read_back_equal() {
        let tree = repeated();
        let plain = serde_json::to_vec(&tree).unwrap();
        let with_defs = to_vec_with_defs(&tree).unwrap();
        assert!(with_defs.len() < plain.len(), "{} >= {}", with_defs.len(), plain.len());
        assert_eq!(String::from_utf8_lossy(&with_defs).matches("#0d0f1e").count(), 1);
        let back: SExpression = from_json_slice(&with_defs).unwrap();
        assert_eq!(serde_json::to_vec(&back).unwrap(), plain);
    }

    /// `tree`, then whatever `mid` does from inside the `Serialize` impl, then `tree` again.
    struct Between<'a> {
        tree: &'a SExpression,
        mid: &'a dyn Fn(),
    }

    impl serde::Serialize for Between<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;
            let mut seq = serializer.serialize_seq(Some(2))?;
            seq.serialize_element(self.tree)?;
            (self.mid)();
            seq.serialize_element(self.tree)?;
            seq.end()
        }
    }

    #[test]
    fn a_scoped_call_inside_another_keeps_both_scopes() {
        let (tree, other) = (repeated(), repeated());
        let outer = to_vec_with_defs(&[&tree, &tree]).unwrap();
        let alone = to_vec_with_defs(&other).unwrap();
        let inner = std::cell::RefCell::new(Vec::new());
        let written = to_vec_with_defs(&Between { tree: &tree, mid: &|| *inner.borrow_mut() = to_vec_with_defs(&other).unwrap() }).unwrap();
        assert_eq!(String::from_utf8_lossy(&written), String::from_utf8_lossy(&outer));
        assert_eq!(String::from_utf8_lossy(&inner.borrow()), String::from_utf8_lossy(&alone));
        let counted = len_once(&[&tree, &tree]).unwrap();
        let nested = len_once(&Between { tree: &tree, mid: &|| assert!(len_once(&other).unwrap() > 0) }).unwrap();
        assert_eq!(nested, counted);
    }

    #[test]
    fn control_an_un_nested_scoped_write_is_unchanged() {
        let tree = repeated();
        let written = to_vec_with_defs(&Between { tree: &tree, mid: &|| {} }).unwrap();
        assert_eq!(written, to_vec_with_defs(&[&tree, &tree]).unwrap());
        assert!(String::from_utf8_lossy(&written).contains(DEF_MARKER));
    }

    #[test]
    fn control_outside_the_scope_a_program_is_written_as_before() {
        let tree = repeated();
        let plain = serde_json::to_string(&tree).unwrap();
        assert!(!plain.contains(DEF_MARKER));
        assert_eq!(plain.matches("#0d0f1e").count(), 3);
    }

    #[test]
    fn control_a_tree_with_no_shared_subtree_has_no_reference() {
        let tree: SExpression = from_json_value(&(serde_json::json!(["do", ["set", "@entity.a", 1], ["set", "@entity.b", 2]]))).unwrap();
        let written = String::from_utf8(to_vec_with_defs(&tree).unwrap()).unwrap();
        assert!(!written.contains(DEF_MARKER), "{written}");
    }

    #[test]
    fn a_program_document_defines_expressions_only_and_a_shared_value_stays_plain() {
        use crate::value::{Value, ValueMap};
        let mut config = ValueMap::default();
        config.insert("label".to_owned().into(), Value::String("Ledger".into()));
        let config = Value::object(config);
        let held = vec![config.clone(), config];
        let written = String::from_utf8(to_vec_with_defs(&held).unwrap()).unwrap();
        assert!(!written.contains(DEF_MARKER), "{written}");
        let repeated = String::from_utf8(write_with_repeats(&held, |v| serde_json::to_vec(v)).unwrap()).unwrap();
        assert_eq!(repeated.matches("Ledger").count(), 1, "control: an answer writes it once: {repeated}");
    }

    fn marker_keyed() -> crate::value::Value {
        use crate::value::{Value, ValueMap};
        let mut inner = ValueMap::default();
        inner.insert("$def".to_owned().into(), Value::Int(3));
        inner.insert("$$def".to_owned().into(), Value::Int(4));
        let inner = Value::object(inner);
        let mut outer = ValueMap::default();
        outer.insert("a".to_owned().into(), inner.clone());
        outer.insert("b".to_owned().into(), inner);
        Value::object(outer)
    }

    #[test]
    fn g_orbital_core_378_an_answer_holding_a_marker_keyed_record_reads_back_as_itself() {
        let value = marker_keyed();
        let text = crate::json_value::js_json_bytes_with_repeats(&value);
        let back: crate::value::Value = crate::json_value::program_from_json(&text).unwrap();
        assert_eq!(back, value, "{}", String::from_utf8_lossy(&text));
        let blob = crate::json_value::value_json_string_with_defs(&value);
        assert_eq!(crate::blobs::blob_json(blob.as_bytes()).unwrap(), serde_json::json!({ "a": { "$def": 3, "$$def": 4 }, "b": { "$def": 3, "$$def": 4 } }));
    }

    #[test]
    fn g_orbital_core_378_an_expression_holding_a_marker_keyed_record_round_trips() {
        let tree: SExpression = from_json_value(&serde_json::json!(["set", "@entity.v", { "$$def": 3 }])).unwrap();
        let SExpression::Array(items) = &tree else { panic!("a list") };
        let SExpression::Object(fields) = &items[2] else { panic!("a record") };
        assert!(fields.keys().any(|k| k.as_str() == "$def"), "read back with its own spelling");
        for written in [serde_json::to_vec(&tree).unwrap(), to_vec_with_defs(&tree).unwrap()] {
            let back: SExpression = from_json_slice(&written).unwrap();
            assert_eq!(back, tree, "{}", String::from_utf8_lossy(&written));
        }
    }

    #[test]
    fn control_a_key_that_only_resembles_the_marker_is_written_as_is() {
        for key in ["define", "$defs", "x$def", "def", "$"] {
            assert!(!is_marker_key(key), "{key}");
            assert_eq!(escape_key(key), key);
            assert_eq!(unescape_key(key), key);
        }
        assert_eq!(escape_key("$def"), "$$def");
        assert_eq!(unescape_key("$$$def"), "$$def");
    }

    #[test]
    fn edge_a_reference_to_an_id_never_written_is_refused() {
        let bad = from_json_str::<SExpression>(r#"["object/get", {"$def": 7}, "a"]"#);
        assert!(bad.is_err());
    }

    #[test]
    fn edge_a_program_written_with_defs_reads_back_as_its_plain_form() {
        let program: crate::schema::OrbitalSchema = from_json_value(&(serde_json::json!({
            "name": "app", "orbitals": [{ "name": "A", "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [{ "name": "T", "linkedEntity": "E", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "X", "effects": [["set", "@entity.v", { "big": [1, 2, 3, 4, 5, 6, 7, 8] }]] },
                { "from": "idle", "to": "idle", "event": "Y", "effects": [["set", "@entity.v", { "big": [1, 2, 3, 4, 5, 6, 7, 8] }]] }
            ] } }] }]
        })))
        .unwrap();
        let plain = serde_json::to_vec(&program).unwrap();
        let with_defs = to_vec_with_defs(&program).unwrap();
        assert!(String::from_utf8_lossy(&with_defs).contains(DEF_MARKER));
        let back: crate::schema::OrbitalSchema = from_json_slice(&with_defs).unwrap();
        assert_eq!(serde_json::to_vec(&back).unwrap(), plain);
    }

    fn two_equal_transitions() -> crate::schema::OrbitalSchema {
        from_json_value(&(serde_json::json!({
            "name": "app", "orbitals": [{ "name": "A", "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [{ "name": "T", "linkedEntity": "E", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "X", "effects": [["set", "@entity.v", { "big": [1, 2, 3, 4, 5, 6, 7, 8] }]] },
                { "from": "idle", "to": "idle", "event": "X", "effects": [["set", "@entity.v", { "big": [1, 2, 3, 4, 5, 6, 7, 8] }]] }
            ] } }] }]
        })))
        .unwrap()
    }

    fn typed_defs_text(program: &crate::schema::OrbitalSchema) -> String {
        let value = crate::value_serialize::to_canonical_value(program).unwrap();
        crate::json_value::value_json_string_with_defs(&value)
    }

    fn plain_text(program: &crate::schema::OrbitalSchema) -> Vec<u8> {
        serde_json::to_vec(&crate::json_value::value_to_json(&crate::value_serialize::to_canonical_value(program).unwrap())).unwrap()
    }

    #[test]
    fn a_program_whose_typed_records_repeat_reads_back_through_the_program_entry() {
        let program = two_equal_transitions();
        let text = typed_defs_text(&program);
        let transition_by_reference = serde_json::from_str::<serde_json::Value>(&text).unwrap()["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][1]
            .get(DEF_MARKER)
            .is_some();
        assert!(transition_by_reference, "the repeated transition is written by reference: {text}");
        let back: crate::schema::OrbitalSchema = crate::json_value::program_from_json(text.as_bytes()).unwrap();
        assert_eq!(plain_text(&back), plain_text(&program));
    }

    #[test]
    fn a_program_whose_typed_records_repeat_reads_back_through_parse_schema() {
        let program = two_equal_transitions();
        let back = crate::schema::parse_schema(&typed_defs_text(&program)).unwrap();
        assert_eq!(plain_text(&back), plain_text(&program));
    }

    #[test]
    fn a_value_read_from_a_text_with_typed_defs_is_the_plain_value() {
        let program = two_equal_transitions();
        let back: crate::value::Value = crate::json_value::program_from_json(typed_defs_text(&program).as_bytes()).unwrap();
        let plain: serde_json::Value = serde_json::from_slice(&plain_text(&program)).unwrap();
        assert_eq!(crate::json_value::value_to_json(&back), plain);
    }

    #[test]
    fn control_a_text_with_no_repeat_is_written_plain_and_reads_as_before() {
        let program: crate::schema::OrbitalSchema = from_json_value(&(serde_json::json!({ "name": "app", "orbitals": [] }))).unwrap();
        let text = typed_defs_text(&program);
        assert!(!text.contains(DEF_MARKER), "{text}");
        assert_eq!(text.as_bytes(), plain_text(&program).as_slice());
    }

    #[test]
    fn control_the_marker_as_a_string_value_is_text_not_a_reference() {
        let back: serde_json::Value = crate::json_value::program_from_json(br#"{"name":"$def","items":["$def",{"note":"{\"$def\":1}"}]}"#).unwrap();
        assert_eq!(back, serde_json::json!({ "name": "$def", "items": ["$def", { "note": "{\"$def\":1}" }] }));
    }

    #[test]
    fn edge_a_typed_reference_never_defined_is_refused() {
        let bad = r#"{"name":"app","orbitals":[{"$def":3}]}"#;
        assert!(crate::json_value::program_from_json::<crate::schema::OrbitalSchema>(bad.as_bytes()).is_err());
        assert!(crate::schema::parse_schema(bad).is_err());
    }

    #[test]
    fn edge_a_definition_with_another_key_is_refused() {
        let bad = r#"{"name":"app","orbitals":[],"locales":{"$def":0,"value":["en"],"extra":1}}"#;
        assert!(crate::json_value::program_from_json::<crate::value::Value>(bad.as_bytes()).is_err());
    }

    #[test]
    fn control_outside_a_program_document_the_marker_is_an_ordinary_key() {
        let body: crate::value::Value = from_json_str(r#"{"$def":3}"#).unwrap();
        assert_eq!(crate::json_value::value_to_json(&body), serde_json::json!({ "$def": 3 }));
    }

    #[test]
    fn a_program_document_leaves_a_small_repeat_plain_and_defines_a_large_one() {
        let small: crate::value::Value = from_json_str(r#"{"a":["x"],"b":["x"]}"#).unwrap();
        assert!(crate::json_value::value_json_string_with_defs(&small).contains(DEF_MARKER));
        assert!(!crate::json_value::program_json_string_with_defs(&small).contains(DEF_MARKER));
        let record = r##"{"label":"a long enough shared record","fill":"#0d0f1e","stroke":"#ffffff","width":12}"##;
        let large: crate::value::Value = from_json_str(&format!(r#"{{"a":{record},"b":{record},"c":{record}}}"#)).unwrap();
        let written = crate::json_value::program_json_string_with_defs(&large);
        assert!(written.contains(DEF_MARKER), "{written}");
        assert!(written.len() < crate::json_value::value_json_string(&large, false).len());
        let back: crate::value::Value = crate::json_value::program_from_json(written.as_bytes()).unwrap();
        assert_eq!(crate::json_value::value_to_json(&back), crate::json_value::value_to_json(&large));
    }

    /// G-ORBITAL-CORE-376: a shell's embedded program and `resolved.orb` are written by `program_document` from one
    /// interned value, and every reader (`schema::parse_schema`) reads back the program that was written.
    #[test]
    fn g_orbital_core_376_a_program_document_reads_back_as_the_program_written() {
        let effect = r#"["render-ui","main",{"type":"stack","children":[{"type":"typography","text":"a long enough shared cell"},{"type":"typography","text":"a second long enough shared cell"}]}]"#;
        let text = format!(r#"{{"name":"App","typeContractVersion":1,"orbitals":[{{"name":"Home","entity":{{"name":"Row","fields":[{{"name":"id","type":"string"}}]}},"traits":[{{"name":"T","stateMachine":{{"states":[{{"name":"idle","isInitial":true}}],"events":[{{"key":"A"}},{{"key":"B"}}],"transitions":[{{"from":"idle","to":"idle","event":"A","effects":[{effect}]}},{{"from":"idle","to":"idle","event":"B","effects":[{effect}]}}]}}}}],"pages":[]}}]}}"#);
        let program: crate::schema::OrbitalSchema = crate::intern::scope(|| from_json_str(&text)).unwrap();
        let written = crate::json_value::program_document(&program).unwrap();
        assert!(written.contains(DEF_MARKER), "the shared effect is written once: {written}");
        let back = crate::schema::parse_schema(&written).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&program).unwrap());
        let plain = serde_json::to_string(&program).unwrap();
        assert_eq!(serde_json::to_value(crate::schema::parse_schema(&plain).unwrap()).unwrap(), serde_json::to_value(&program).unwrap(), "control: the plain text reads the same");
    }

    fn record(text: &str) -> crate::value::Value {
        let mut fields = crate::value::ValueMap::new();
        fields.insert("text".into(), crate::value::Value::string(text));
        crate::value::Value::Object(crate::value::Shared::new(fields))
    }

    #[test]
    fn g_orbital_core_376_a_shared_value_is_hashed_once_however_many_places_hold_it() {
        let one = record("a config default many traits hold");
        let held = crate::value::Value::Array(crate::value::Shared::from(vec![one.clone(); 64]));
        let (digest, memo) = digest_scope(|| {
            let digest = sha256_of(&held).unwrap();
            (digest, DIGESTING.with(|d| d.borrow().as_ref().map_or(0, |scope| scope.shared.len())))
        });
        assert_eq!(memo, 1, "the one shared value is hashed once and kept");
        let apart = crate::value::Value::Array(crate::value::Shared::new((0..64).map(|_| record("a config default many traits hold")).collect()));
        assert_eq!(digest_scope(|| sha256_of(&apart).unwrap()), digest, "control: equal values held apart hash the same");
        assert_ne!(digest_scope(|| sha256_of(&crate::value::Value::Array(crate::value::Shared::from(vec![record("another"); 64]))).unwrap()), digest);
    }

    #[test]
    fn a_node_shared_by_two_values_is_hashed_once_for_both() {
        use crate::value::{Shared, Value};
        let part = Value::Array(Shared::from(vec![Value::from("one"), Value::from("two")]));
        let of = |name: &str| Value::Array(Shared::from(vec![Value::from(name), part.clone()]));
        let (a, b) = (of("a"), of("b"));
        let known = std::sync::Arc::new(NodeDigests::default());
        let with = |value: &Value| digest_scope_with(&known, || sha256_of(value).unwrap());
        assert_eq!(with(&a), digest_scope(|| sha256_of(&a).unwrap()), "the same hash as without");
        let after_one = known.len();
        assert!(after_one >= 1);
        assert_eq!(with(&b), digest_scope(|| sha256_of(&b).unwrap()));
        assert_eq!(known.len(), after_one, "the part was found, not hashed again");
    }
}
