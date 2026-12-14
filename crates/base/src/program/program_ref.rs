//! A program crosses a boundary (host to kernel, server to client) by its content hash when the receiver already holds
//! it, and whole only when it does not (G-ORBITAL-CORE-083). The hash is SHA-256 over the program's JSON in its written
//! order, each expression list or record hashed on its own (`def_refs::digest_scope`), so two holders of the same program
//! compute the same one however they share its parts, and no expanded copy is made (G-ORBITAL-CORE-375).

use crate::schema::OrbitalSchema;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

/// The content hash of a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProgramDigest([u8; 32]);

impl ProgramDigest {
    pub fn of(schema: &OrbitalSchema) -> Result<Self, serde_json::Error> {
        crate::def_refs::digest_scope(|| crate::def_refs::sha256_of(schema)).map(ProgramDigest)
    }

    /// The lowercase hex text a wire carries.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(ProgramDigest(out))
    }
}

impl fmt::Display for ProgramDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Why a program reference could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramRefError {
    /// The receiver holds no program with this hash: the sender sends the program whole.
    NotHeld(ProgramDigest),
    /// The program could not be hashed.
    Unhashable(String),
}

impl fmt::Display for ProgramRefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProgramRefError::NotHeld(digest) => write!(f, "program-not-held: no program with hash {digest} is held; send it whole"),
            ProgramRefError::Unhashable(why) => write!(f, "program-unhashable: {why}"),
        }
    }
}

impl std::error::Error for ProgramRefError {}

/// The process's one table of held programs: every guest and every kernel the C ABI opens in this process resolves here.
pub fn held_programs() -> &'static HeldPrograms {
    static HELD: std::sync::OnceLock<HeldPrograms> = std::sync::OnceLock::new();
    HELD.get_or_init(HeldPrograms::default)
}

/// The programs a receiver holds, by content hash: each parsed once, shared by every holder.
#[derive(Default)]
pub struct HeldPrograms {
    by_digest: Mutex<HashMap<ProgramDigest, Held>>,
    /// The last program held without its hash: hashing one serializes all of it, so it waits for a lookup.
    unhashed: Mutex<Option<Arc<OrbitalSchema>>>,
}

/// A held program, and every other copy of it the table was handed: a runner of one of those still runs the program.
struct Held {
    program: Arc<OrbitalSchema>,
    copies: Vec<std::sync::Weak<OrbitalSchema>>,
}

impl HeldPrograms {
    /// Holds `schema` and answers its hash; a program already held under that hash is kept as the one copy.
    pub fn hold(&self, schema: Arc<OrbitalSchema>) -> Result<ProgramDigest, ProgramRefError> {
        let digest = ProgramDigest::of(&schema).map_err(|e| ProgramRefError::Unhashable(e.to_string()))?;
        let mut table = self.by_digest.lock().unwrap_or_else(|p| p.into_inner());
        match table.get_mut(&digest) {
            Some(held) if !Arc::ptr_eq(&held.program, &schema) => held.copies.push(Arc::downgrade(&schema)),
            Some(_) => {}
            None => {
                table.insert(digest, Held { program: schema, copies: Vec::new() });
            }
        }
        Ok(digest)
    }

    /// Holds `schema` without hashing it now: the first lookup after does. One that does not serialize is not held,
    /// and its sender, told `program-not-held`, sends it whole.
    pub fn hold_unhashed(&self, schema: Arc<OrbitalSchema>) {
        let mut slot = self.unhashed.lock().unwrap_or_else(|p| p.into_inner());
        let earlier = slot.replace(schema);
        self.hash_held(earlier);
        drop(slot);
    }

    fn hash_held(&self, schema: Option<Arc<OrbitalSchema>>) {
        if let Some(schema) = schema {
            let _ = self.hold(schema);
        }
    }

    fn hash_unhashed(&self) {
        // The slot stays locked until its program is in the table, so a lookup on another thread never misses it in between.
        let mut slot = self.unhashed.lock().unwrap_or_else(|p| p.into_inner());
        let pending = slot.take();
        self.hash_held(pending);
        drop(slot);
    }

    pub fn get(&self, digest: &ProgramDigest) -> Option<Arc<OrbitalSchema>> {
        self.hash_unhashed();
        self.by_digest.lock().unwrap_or_else(|p| p.into_inner()).get(digest).map(|held| Arc::clone(&held.program))
    }

    /// Lets go of every program only this table still holds: one no kernel runs and no holder shares. A later open by
    /// its hash is then refused `program-not-held`, and the sender sends it whole (G-ORBITAL-CORE-377). Only for a table
    /// whose runners keep the `Arc` they run (the browser module's); a runner that clones its program out would lose it.
    pub fn release_unrun(&self) {
        let mut unhashed = self.unhashed.lock().unwrap_or_else(|p| p.into_inner());
        if unhashed.as_ref().is_some_and(|schema| Arc::strong_count(schema) == 1) {
            *unhashed = None;
        }
        drop(unhashed);
        self.by_digest.lock().unwrap_or_else(|p| p.into_inner()).retain(|_, held| {
            held.copies.retain(|copy| copy.strong_count() > 0);
            Arc::strong_count(&held.program) > 1 || !held.copies.is_empty()
        });
    }

    pub fn len(&self) -> usize {
        self.hash_unhashed();
        self.by_digest.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A program as a boundary carries it: its hash, when the receiver is known to hold it, else the program itself.
#[derive(Debug, Clone)]
pub enum ProgramRef {
    Held(ProgramDigest),
    Whole(Arc<OrbitalSchema>),
}

impl ProgramRef {
    /// What to send `receiver` for `schema`: its hash when the receiver holds it, else the program whole.
    pub fn for_receiver(schema: &Arc<OrbitalSchema>, receiver_holds: &dyn Fn(&ProgramDigest) -> bool) -> Result<Self, ProgramRefError> {
        let digest = ProgramDigest::of(schema).map_err(|e| ProgramRefError::Unhashable(e.to_string()))?;
        Ok(if receiver_holds(&digest) { ProgramRef::Held(digest) } else { ProgramRef::Whole(Arc::clone(schema)) })
    }

    /// The JSON a wire carries: `{"hash": hex}` for a held program, `{"program": ...}` for one sent whole.
    pub fn to_wire(&self) -> Result<serde_json::Value, ProgramRefError> {
        match self {
            ProgramRef::Held(digest) => Ok(serde_json::json!({ "hash": digest.to_hex() })),
            ProgramRef::Whole(schema) => serde_json::to_value(schema.as_ref()).map(|p| serde_json::json!({ "program": p })).map_err(|e| ProgramRefError::Unhashable(e.to_string())),
        }
    }

    /// Reads what `to_wire` wrote; a malformed one is refused.
    pub fn from_wire(wire: &serde_json::Value) -> Result<Self, ProgramRefError> {
        let bad = |why: &str| ProgramRefError::Unhashable(why.to_string());
        match (wire.get("hash"), wire.get("program")) {
            (Some(hash), None) => hash.as_str().and_then(ProgramDigest::from_hex).map(ProgramRef::Held).ok_or_else(|| bad("program reference hash is not a 64-digit lowercase hex text")),
            (None, Some(program)) => crate::json_value::from_json_value::<OrbitalSchema>(program).map(|s| ProgramRef::Whole(Arc::new(s))).map_err(|e| bad(&e.to_string())),
            _ => Err(bad("program reference carries exactly one of hash and program")),
        }
    }

    /// The program this reference names, held by `held` from now on when it arrived whole.
    pub fn resolve(self, held: &HeldPrograms) -> Result<Arc<OrbitalSchema>, ProgramRefError> {
        match self {
            ProgramRef::Held(digest) => held.get(&digest).ok_or(ProgramRefError::NotHeld(digest)),
            ProgramRef::Whole(schema) => {
                let digest = held.hold(Arc::clone(&schema))?;
                Ok(held.get(&digest).unwrap_or(schema))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;

    fn program(name: &str) -> Arc<OrbitalSchema> {
        Arc::new(
            from_json_value(&serde_json::json!({ "name": name, "typeContractVersion": 1, "orbitals": [{
                "name": "Home",
                "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [], "pages": [] }] }))
            .unwrap(),
        )
    }

    #[test]
    fn a_hash_is_the_same_for_the_same_program_and_differs_for_another() {
        let (a, b) = (ProgramDigest::of(&program("one")).unwrap(), ProgramDigest::of(&program("one")).unwrap());
        assert_eq!(a, b);
        assert_ne!(a, ProgramDigest::of(&program("two")).unwrap());
        assert_eq!(ProgramDigest::from_hex(&a.to_hex()), Some(a), "the hex text reads back");
        assert_eq!(ProgramDigest::from_hex("zz"), None);
    }

    #[test]
    fn a_receiver_that_holds_the_program_gets_its_hash_and_one_that_does_not_gets_it_whole() {
        let schema = program("one");
        let held = HeldPrograms::default();
        let first = ProgramRef::for_receiver(&schema, &|d| held.get(d).is_some()).unwrap();
        assert!(matches!(first, ProgramRef::Whole(_)), "nothing held yet: the program goes whole");
        let resolved = first.resolve(&held).unwrap();
        assert_eq!(held.len(), 1, "a program that arrived whole is held");
        let second = ProgramRef::for_receiver(&schema, &|d| held.get(d).is_some()).unwrap();
        let ProgramRef::Held(digest) = second.clone() else { panic!("held: the hash goes") };
        assert!(Arc::ptr_eq(&second.resolve(&held).unwrap(), &resolved), "the hash resolves to the one held copy");
        assert_eq!(held.hold(program("one")).unwrap(), digest, "holding the same program again changes nothing");
        assert_eq!(held.len(), 1);
    }

    #[test]
    fn a_program_held_without_its_hash_is_found_by_it_and_a_later_one_keeps_the_earlier() {
        let held = HeldPrograms::default();
        held.hold_unhashed(program("one"));
        held.hold_unhashed(program("two"));
        for name in ["one", "two"] {
            assert!(held.get(&ProgramDigest::of(&program(name)).unwrap()).is_some(), "{name}");
        }
        assert!(held.get(&ProgramDigest::of(&program("three")).unwrap()).is_none(), "control: never held");
        assert_eq!(held.len(), 2);
    }

    #[test]
    fn a_program_reference_round_trips_the_wire_and_a_malformed_one_is_refused() {
        let schema = program("one");
        let held = ProgramRef::Held(ProgramDigest::of(&schema).unwrap());
        let ProgramRef::Held(back) = ProgramRef::from_wire(&held.to_wire().unwrap()).unwrap() else { panic!("hash stays a hash") };
        assert_eq!(back, ProgramDigest::of(&schema).unwrap());
        let whole = ProgramRef::Whole(Arc::clone(&schema)).to_wire().unwrap();
        let ProgramRef::Whole(read) = ProgramRef::from_wire(&whole).unwrap() else { panic!("program stays whole") };
        assert_eq!(ProgramDigest::of(&read).unwrap(), ProgramDigest::of(&schema).unwrap());
        assert!(ProgramRef::from_wire(&serde_json::json!({})).is_err());
        assert!(ProgramRef::from_wire(&serde_json::json!({ "hash": "zz" })).is_err());
    }

    #[test]
    fn a_hash_the_receiver_does_not_hold_is_refused_so_the_sender_sends_the_program_whole() {
        let digest = ProgramDigest::of(&program("one")).unwrap();
        let err = ProgramRef::Held(digest).resolve(&HeldPrograms::default()).unwrap_err();
        assert_eq!(err, ProgramRefError::NotHeld(digest));
        assert!(err.to_string().starts_with("program-not-held"));
    }

    #[test]
    fn a_program_no_holder_shares_is_let_go_and_one_still_run_is_kept() {
        let held = HeldPrograms::default();
        let run = program("run");
        let (kept, gone) = (held.hold(Arc::clone(&run)).unwrap(), held.hold(program("closed")).unwrap());
        held.hold_unhashed(program("unhashed"));
        held.release_unrun();
        assert!(held.get(&kept).is_some(), "a program a kernel still runs stays held");
        assert!(held.get(&gone).is_none(), "a program no kernel runs is let go");
        assert_eq!(held.len(), 1, "an unhashed program no one runs is let go too");
    }

    #[test]
    fn a_second_copy_of_a_held_program_still_run_keeps_it_held_after_the_first_closes() {
        let held = HeldPrograms::default();
        let first = program("twice");
        let second = program("twice");
        let digest = held.hold(Arc::clone(&first)).unwrap();
        held.hold(Arc::clone(&second)).unwrap();
        drop(first);
        held.release_unrun();
        assert!(held.get(&digest).is_some(), "a kernel running the second copy still runs the program");
        drop(second);
        held.release_unrun();
        assert!(held.get(&digest).is_none(), "control: once no copy runs, it is let go");
    }

    #[test]
    fn control_a_program_let_go_resolves_again_when_sent_whole() {
        let held = HeldPrograms::default();
        let digest = held.hold(program("again")).unwrap();
        held.release_unrun();
        assert!(matches!(ProgramRef::Held(digest).resolve(&held), Err(ProgramRefError::NotHeld(_))));
        let back = ProgramRef::Whole(program("again")).resolve(&held).unwrap();
        assert_eq!(ProgramDigest::of(&back).unwrap(), digest);
    }
}
