//! The kernel's `mem/*` memory (EXEC-METAL-1..4): arenas, the blocks allocated in them and the borrows lent over those
//! blocks, held in one table the kernel answers from. It is safe Rust: every access is a bounds-checked slice and every
//! size a checked sum. A step works on a staged copy of the table and, when it commits, writes back only the entries it
//! touched, so owner kernels whose steps overlap keep each other's changes. Handle ids come from one counter every kernel
//! sharing the table mints from; a step that parks hands its ids to its replay, so they stay deterministic. Handles are
//! sealed values only this module mints.

use super::audio_decode::{self, Pcm};
use super::*;
use orbital_core_base::os::OsOp;
use orbital_core_base::os_grants::{MemKind, OsRequirement};
use orbital_core_base::sync::Mutex;
use orbital_core_eval::evaluator::context::KernelMem;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

const ARENA: &str = "Arena";
const BLOCK: &str = "Block";
const BORROW: &str = "Borrow";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArenaKind {
    Bump,
    Stack,
    Shared,
}

impl ArenaKind {
    fn name(self) -> &'static str {
        match self {
            ArenaKind::Bump => "bump",
            ArenaKind::Stack => "stack",
            ArenaKind::Shared => "shared",
        }
    }
}

/// One block of a shared arena: its bytes behind a lock, so an atomic cell op is one critical section, and the freeze
/// flag every kernel holding the arena sees.
#[derive(Debug)]
struct SharedBlock {
    bytes: Mutex<Vec<u8>>,
    frozen: AtomicBool,
}

#[derive(Debug, Clone, Copy)]
enum Atomic {
    Load,
    Store(i64),
    Add(i64),
    Cas { expected: i64, new: i64 },
}

impl SharedBlock {
    fn new(size: usize) -> Self {
        Self { bytes: Mutex::new(vec![0; size]), frozen: AtomicBool::new(false) }
    }

    fn len(&self) -> usize {
        self.bytes.lock().len()
    }

    fn is_frozen(&self) -> bool {
        self.frozen.load(Ordering::SeqCst)
    }

    /// One op on the aligned 8-byte cell at `offset`, under the block's lock. A frozen block answers loads only.
    fn atomic(&self, offset: u64, op: Atomic) -> Result<Value, OsError> {
        let mut bytes = self.bytes.lock();
        if !offset.is_multiple_of(8) {
            return Err(refuse(OsErrorKind::Invalid, "an atomic cell is 8-byte aligned"));
        }
        let outside = || refuse(OsErrorKind::Invalid, "the atomic cell is outside the block");
        let start = usize::try_from(offset).map_err(|_| outside())?;
        let end = start.checked_add(8).ok_or_else(outside)?;
        let cell = bytes.get_mut(start..end).ok_or_else(outside)?;
        let current = i64::from_le_bytes(<[u8; 8]>::try_from(&*cell).map_err(|_| outside())?);
        if !matches!(op, Atomic::Load) && self.is_frozen() {
            return Err(refuse(OsErrorKind::Borrowed, "the block is frozen"));
        }
        match op {
            Atomic::Load => Ok(Value::record([("value", Value::Int(current))])),
            Atomic::Store(value) => {
                cell.copy_from_slice(&value.to_le_bytes());
                Ok(Value::record([]))
            }
            Atomic::Add(delta) => {
                let next = current.checked_add(delta).ok_or_else(|| refuse(OsErrorKind::Invalid, "the sum exceeds the int range"))?;
                cell.copy_from_slice(&next.to_le_bytes());
                Ok(Value::record([("value", Value::Int(next))]))
            }
            Atomic::Cas { expected, new } => {
                let swapped = current == expected;
                if swapped {
                    cell.copy_from_slice(&new.to_le_bytes());
                }
                Ok(Value::record([("value", Value::Int(current)), ("swapped", Value::Bool(swapped))]))
            }
        }
    }
}

/// The storage of a `shared` arena. The kernel that made it and every kernel it is handed to hold the same `Arc`, so a
/// frozen block is readable by all of them and an atomic cell op is seen by all of them at once. Blocks are keyed by
/// the id the owner minted, so a replayed step's allocation finds the block it made before.
#[derive(Debug)]
pub struct SharedArena {
    capacity: u64,
    /// Set once a guest kernel adopts the arena: from then every kernel reaches a committed block only by the frozen-or-atomics rule.
    handed: AtomicBool,
    blocks: Mutex<BTreeMap<i64, Arc<SharedBlock>>>,
}

impl SharedArena {
    fn new(capacity: u64) -> Self {
        Self { capacity, handed: AtomicBool::new(false), blocks: Mutex::new(BTreeMap::new()) }
    }

    fn publish(&self, id: i64, block: Arc<SharedBlock>) {
        self.blocks.lock().insert(id, block);
    }

    fn is_handed(&self) -> bool {
        self.handed.load(Ordering::SeqCst)
    }

    fn committed_blocks(&self) -> Vec<Arc<SharedBlock>> {
        self.blocks.lock().values().cloned().collect()
    }
}

/// The result of an atomic op as the journal records it.
fn encode_atomic(answer: Result<Value, OsError>) -> Value {
    match answer {
        Ok(value) => Value::record([("ok", value)]),
        Err(error) => Value::record([("error", Value::string(error.message)), ("kind", Value::string(error.kind.as_str()))]),
    }
}

fn decode_atomic(recorded: &Value) -> Result<Value, OsError> {
    if let Some(Value::String(message)) = recorded.get("error") {
        let kind = match recorded.get("kind") {
            Some(Value::String(kind)) if *kind == "borrowed" => OsErrorKind::Borrowed,
            Some(Value::String(kind)) if *kind == "closed" => OsErrorKind::Closed,
            Some(Value::String(kind)) if *kind == "denied" => OsErrorKind::Denied,
            _ => OsErrorKind::Invalid,
        };
        return Err(OsError::new(kind, message.to_string()));
    }
    recorded.get("ok").cloned().ok_or_else(|| refuse(OsErrorKind::Invalid, "the recorded atomic answer is malformed"))
}

fn span(length: usize, offset: u64, count: usize, what: &str) -> Result<std::ops::Range<usize>, OsError> {
    let outside = || refuse(OsErrorKind::Invalid, format!("the {what} is outside the block"));
    let start = usize::try_from(offset).map_err(|_| outside())?;
    let end = start.checked_add(count).ok_or_else(outside)?;
    if end > length {
        return Err(outside());
    }
    Ok(start..end)
}

#[derive(Debug, Clone)]
struct ArenaEntry {
    kind: ArenaKind,
    capacity: u64,
    /// The committed bytes handed out.
    used: u64,
    /// The committed bytes plus those running steps hold, shared by every copy: an allocation is checked against it.
    reserved: Arc<AtomicU64>,
    /// The dispatch a `stack` arena lives for.
    dispatch: Option<u64>,
    /// The viewer session whose step minted it, freed with that session; `None` for a program-owned arena.
    session: Option<Arc<str>>,
    /// The storage of a `shared` arena.
    shared: Option<Arc<SharedArena>>,
    /// Held from another kernel: its committed blocks are reachable here by atomic cell ops and, once frozen, by reads;
    /// it takes no allocation, no exclusive borrow and no freeze.
    adopted: bool,
}

#[derive(Debug, Clone)]
enum BlockData {
    Local(Arc<Vec<u8>>),
    Shared(Arc<SharedBlock>),
}

#[derive(Debug, Clone)]
struct BlockEntry {
    arena: i64,
    data: BlockData,
    /// Read-only (a local block; a shared block's flag is in its storage, where every holder sees it).
    frozen: bool,
    /// Made by the running step in a shared arena: no other kernel sees it until the step commits.
    fresh: bool,
    /// The running step's writes and freeze of a committed shared block, applied to its storage when the step commits.
    pending: Pending,
}

#[derive(Debug, Clone, Default)]
struct Pending {
    writes: Vec<(usize, Vec<u8>)>,
    frozen: bool,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.writes.is_empty() && !self.frozen
    }
}

impl BlockEntry {
    fn is_frozen(&self) -> bool {
        match &self.data {
            BlockData::Local(_) => self.frozen,
            BlockData::Shared(block) => block.is_frozen() || self.pending.frozen,
        }
    }

    fn len(&self) -> usize {
        match &self.data {
            BlockData::Local(data) => data.len(),
            BlockData::Shared(block) => block.len(),
        }
    }
}

#[derive(Debug, Clone)]
struct BorrowEntry {
    block: i64,
    exclusive: bool,
}

/// A map by handle id a copy shares with its source: the copy holds the source's entries by `Arc` and keeps only its own
/// changes (an entry it wrote, or a tombstone for one it removed), so copying a table costs the changes, never the entries.
#[derive(Debug)]
struct CowMap<V> {
    base: Arc<BTreeMap<i64, V>>,
    changes: BTreeMap<i64, Option<V>>,
    /// A copy: its writes go to `changes` and leave `base` as the source holds it.
    layered: bool,
}

impl<V> Default for CowMap<V> {
    fn default() -> Self {
        Self { base: Arc::default(), changes: BTreeMap::new(), layered: false }
    }
}

impl<V: Clone> Clone for CowMap<V> {
    fn clone(&self) -> Self {
        Self { base: Arc::clone(&self.base), changes: self.changes.clone(), layered: true }
    }
}

impl<V: Clone> CowMap<V> {
    fn get(&self, id: &i64) -> Option<&V> {
        match self.changes.get(id) {
            Some(change) => change.as_ref(),
            None => self.base.get(id),
        }
    }

    fn contains_key(&self, id: &i64) -> bool {
        self.get(id).is_some()
    }

    fn get_mut(&mut self, id: &i64) -> Option<&mut V> {
        if !self.layered {
            return Arc::make_mut(&mut self.base).get_mut(id);
        }
        if !self.changes.contains_key(id) {
            let held = self.base.get(id)?.clone();
            self.changes.insert(*id, Some(held));
        }
        self.changes.get_mut(id).and_then(Option::as_mut)
    }

    fn insert(&mut self, id: i64, value: V) -> Option<V> {
        if !self.layered {
            return Arc::make_mut(&mut self.base).insert(id, value);
        }
        let before = self.get(&id).cloned();
        self.changes.insert(id, Some(value));
        before
    }

    fn remove(&mut self, id: &i64) -> Option<V> {
        if !self.layered {
            return Arc::make_mut(&mut self.base).remove(id);
        }
        let before = self.get(id).cloned();
        if before.is_some() {
            if self.base.contains_key(id) {
                self.changes.insert(*id, None);
            } else {
                self.changes.remove(id);
            }
        }
        before
    }

    fn iter(&self) -> impl Iterator<Item = (&i64, &V)> {
        let mut base = self.base.iter().peekable();
        let mut changes = self.changes.iter().peekable();
        std::iter::from_fn(move || loop {
            match (base.peek().map(|(id, _)| **id), changes.peek().map(|(id, _)| **id)) {
                (None, None) => return None,
                (Some(_), None) => return base.next(),
                (Some(b), Some(c)) if b < c => return base.next(),
                (None, Some(_)) => {
                    let (id, change) = changes.next()?;
                    if let Some(value) = change {
                        return Some((id, value));
                    }
                }
                (Some(b), Some(c)) => {
                    if b == c {
                        base.next();
                    }
                    let (id, change) = changes.next()?;
                    if let Some(value) = change {
                        return Some((id, value));
                    }
                }
            }
        })
    }

    /// What this copy changed, without the entries it shared: `Some(value)` written, `None` removed. A copy that is not
    /// layered changed everything it holds.
    fn into_changes(self) -> BTreeMap<i64, Option<V>> {
        if self.layered {
            return self.changes;
        }
        let CowMap { base, .. } = self;
        Arc::try_unwrap(base).unwrap_or_else(|shared| (*shared).clone()).into_iter().map(|(id, value)| (id, Some(value))).collect()
    }

    fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    #[cfg(test)]
    fn keys(&self) -> impl Iterator<Item = &i64> {
        self.iter().map(|(id, _)| id)
    }

    fn len(&self) -> usize {
        let added = self.changes.iter().filter(|(id, change)| change.is_some() && !self.base.contains_key(id)).count();
        let removed = self.changes.iter().filter(|(id, change)| change.is_none() && self.base.contains_key(id)).count();
        self.base.len() + added - removed
    }

    fn retain(&mut self, mut keep: impl FnMut(&i64, &V) -> bool) {
        if !self.layered {
            Arc::make_mut(&mut self.base).retain(|id, value| keep(id, value));
            return;
        }
        let dropped: Vec<i64> = self.iter().filter(|(id, value)| !keep(id, value)).map(|(id, _)| *id).collect();
        for id in dropped {
            self.remove(&id);
        }
    }
}

/// Every live arena, block and borrow, with the one monotonic id sequence they are minted from, shared by every copy.
#[derive(Debug, Clone, Default)]
pub(super) struct MemTable {
    arenas: CowMap<ArenaEntry>,
    blocks: CowMap<BlockEntry>,
    borrows: CowMap<BorrowEntry>,
    next_id: Arc<AtomicI64>,
    /// Set on a step's staged copy only.
    staging: Option<Staging>,
}

/// What a step's staged copy did: the ids it minted, in order, and every id it created, changed or removed.
#[derive(Debug, Clone, Default)]
struct Staging {
    touched: BTreeSet<i64>,
    minted: Vec<i64>,
    /// Ids an earlier attempt of the step minted and did not commit, minted again first.
    spare: VecDeque<i64>,
    /// The bytes the step reserved in each arena, added to the committed count on commit and given back otherwise.
    reserved: BTreeMap<i64, (Arc<AtomicU64>, u64)>,
}

impl Staging {
    fn give_back(&self) {
        for (counter, bytes) in self.reserved.values() {
            let _ = counter.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |held| Some(held.saturating_sub(*bytes)));
        }
    }
}

/// Where a bump allocation of `length` at `align` ends when `held` bytes are taken.
fn bump_end(held: u64, length: u64, align: u64) -> Option<u64> {
    held.checked_add(align - 1)?.checked_div(align)?.checked_mul(align)?.checked_add(length)
}

pub(super) fn refuse(kind: OsErrorKind, message: impl Into<String>) -> OsError {
    OsError::new(kind, message)
}

pub(super) fn closed(what: &str, id: i64) -> OsError {
    refuse(OsErrorKind::Closed, format!("the {what} {id} is not live"))
}

pub(super) fn sealed<const N: usize>(kind: &'static str, fields: [(&str, Value); N]) -> Value {
    Value::sealed(kind, fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

fn handle(value: Option<&Value>, kind: &str) -> Result<i64, OsError> {
    value
        .filter(|value| value.is_sealed_as(kind))
        .and_then(|value| value.get("id"))
        .and_then(Value::as_int)
        .ok_or_else(|| refuse(OsErrorKind::Invalid, format!("expects a live {kind} handle")))
}

pub(super) fn int(value: Option<&Value>, what: &str) -> Result<i64, OsError> {
    value.and_then(Value::as_int).ok_or_else(|| refuse(OsErrorKind::Invalid, format!("{what} must be an int")))
}

pub(super) fn non_negative(value: Option<&Value>, what: &str) -> Result<u64, OsError> {
    u64::try_from(int(value, what)?).map_err(|_| refuse(OsErrorKind::Invalid, format!("{what} must not be negative")))
}

pub(super) fn as_int64(value: u64) -> Result<i64, OsError> {
    i64::try_from(value).map_err(|_| refuse(OsErrorKind::Invalid, "the size exceeds the int range"))
}

impl MemTable {
    /// The bytes this kernel's own arenas have handed out (EXEC-COST-2); an arena adopted from another kernel is that
    /// kernel's.
    pub(super) fn held_bytes(&self) -> u64 {
        self.arenas.values().filter(|a| !a.adopted).map(|a| a.used).sum()
    }

    pub(super) fn entry_count(&self) -> usize {
        self.arenas.len() + self.blocks.len() + self.borrows.len()
    }

    fn mint(&mut self) -> Result<i64, OsError> {
        let id = match self.staging.as_mut().and_then(|staging| staging.spare.pop_front()) {
            Some(id) => id,
            None => {
                let exhausted = || refuse(OsErrorKind::Invalid, "the handle ids are exhausted");
                let last = self.next_id.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |id| id.checked_add(1)).map_err(|_| exhausted())?;
                last.checked_add(1).ok_or_else(exhausted)?
            }
        };
        if let Some(staging) = &mut self.staging {
            staging.minted.push(id);
            staging.touched.insert(id);
        }
        Ok(id)
    }

    fn touch(&mut self, id: i64) {
        if let Some(staging) = &mut self.staging {
            staging.touched.insert(id);
        }
    }

    /// Take a committed step's staged copy: every entry it touched takes its value or, gone from it, is removed; an
    /// arena it did not make gains the bytes the step allocated in it instead. An entry it changed that another kernel
    /// removed meanwhile stays removed, and nothing is kept whose arena or block is gone.
    fn apply(&mut self, staged: MemTable, staging: &Staging) {
        let created: BTreeSet<i64> = staging.minted.iter().copied().collect();
        let MemTable { arenas, blocks, borrows, .. } = staged;
        let (mut arenas, mut blocks, mut borrows) = (arenas.into_changes(), blocks.into_changes(), borrows.into_changes());
        for id in &staging.touched {
            match arenas.remove(id) {
                Some(Some(arena)) if created.contains(id) => {
                    self.arenas.insert(*id, arena);
                }
                Some(Some(_)) | None => {
                    if let (Some(held), Some((_, bytes))) = (self.arenas.get_mut(id), staging.reserved.get(id)) {
                        held.used = held.used.saturating_add(*bytes);
                    }
                }
                Some(None) if self.arenas.contains_key(id) => self.discard_arena(*id),
                Some(None) => {}
            }
        }
        for id in &staging.touched {
            match blocks.remove(id) {
                Some(Some(block)) if (created.contains(id) || self.blocks.contains_key(id)) && self.arenas.contains_key(&block.arena) => {
                    self.blocks.insert(*id, block);
                }
                Some(Some(_)) | None => {}
                Some(None) => {
                    if self.blocks.remove(id).is_some() {
                        self.borrows.retain(|_, borrow| borrow.block != *id);
                    }
                }
            }
        }
        for id in &staging.touched {
            match borrows.remove(id) {
                Some(Some(borrow)) if (created.contains(id) || self.borrows.contains_key(id)) && self.blocks.contains_key(&borrow.block) => {
                    self.borrows.insert(*id, borrow);
                }
                Some(Some(_)) | None => {}
                Some(None) => {
                    self.borrows.remove(id);
                }
            }
        }
    }

    fn borrows_of(&self, block: i64) -> impl Iterator<Item = &BorrowEntry> {
        self.borrows.values().filter(move |borrow| borrow.block == block)
    }

    fn block_borrowed(&self, block: i64) -> bool {
        self.borrows_of(block).next().is_some()
    }

    fn arena_borrowed(&self, arena: i64) -> bool {
        self.blocks.iter().any(|(id, block)| block.arena == arena && self.block_borrowed(*id))
    }

    pub(super) fn arena_new(&mut self, kind: ArenaKind, capacity: u64, dispatch: Option<u64>, session: Option<Arc<str>>) -> Result<Value, OsError> {
        let capacity_int = as_int64(capacity)?;
        let id = self.mint()?;
        let shared = (kind == ArenaKind::Shared).then(|| Arc::new(SharedArena::new(capacity)));
        self.arenas.insert(id, ArenaEntry { kind, capacity, used: 0, reserved: Arc::new(AtomicU64::new(0)), dispatch, session, shared, adopted: false });
        Ok(Value::record([(
            "arena",
            sealed(
                ARENA,
                [("id", Value::Int(id)), ("kind", Value::string(kind.name())), ("capacity", Value::Int(capacity_int))],
            ),
        )]))
    }

    fn arena_drop(&mut self, id: i64) -> Result<Value, OsError> {
        if !self.arenas.contains_key(&id) {
            return Err(closed("arena", id));
        }
        if self.arena_borrowed(id) {
            return Err(refuse(OsErrorKind::Borrowed, format!("the arena {id} has a block with a live borrow")));
        }
        self.discard_arena(id);
        Ok(Value::record([]))
    }

    fn discard_arena(&mut self, id: i64) {
        self.touch(id);
        self.arenas.remove(&id);
        let dead: Vec<i64> = self.blocks.iter().filter(|(_, block)| block.arena == id).map(|(block, _)| *block).collect();
        for block in dead {
            self.blocks.remove(&block);
            self.borrows.retain(|_, borrow| borrow.block != block);
        }
    }

    fn alloc(&mut self, arena: i64, length: u64, align: u64) -> Result<Value, OsError> {
        if !matches!(align, 1 | 2 | 4 | 8 | 16) {
            return Err(refuse(OsErrorKind::Invalid, "align must be 1, 2, 4, 8 or 16"));
        }
        let entry = self.arenas.get(&arena).ok_or_else(|| closed("arena", arena))?;
        if entry.adopted {
            return Err(refuse(OsErrorKind::Invalid, format!("the arena {arena} is held from another kernel and takes no allocation")));
        }
        let shared = entry.shared.clone();
        let counter = Arc::clone(&entry.reserved);
        let capacity = entry.capacity;
        let room = || refuse(OsErrorKind::Invalid, format!("the arena {arena} has no room for {length} bytes at align {align}"));
        let size = usize::try_from(length).map_err(|_| room())?;
        let length_int = as_int64(length)?;
        let held = counter
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |held| bump_end(held, length, align).filter(|end| *end <= capacity))
            .map_err(|_| room())?;
        let taken = bump_end(held, length, align).ok_or_else(room)? - held;
        let id = match self.mint() {
            Ok(id) => id,
            Err(error) => {
                counter.fetch_sub(taken, Ordering::SeqCst);
                return Err(error);
            }
        };
        self.touch(arena);
        if let Some(staging) = &mut self.staging {
            staging.reserved.entry(arena).or_insert_with(|| (Arc::clone(&counter), 0)).1 += taken;
        }
        if let Some(entry) = self.arenas.get_mut(&arena) {
            entry.used = entry.used.saturating_add(taken);
        }
        let fresh = shared.is_some();
        let data = match shared {
            Some(_) => BlockData::Shared(Arc::new(SharedBlock::new(size))),
            None => BlockData::Local(Arc::new(vec![0; size])),
        };
        self.blocks.insert(id, BlockEntry { arena, data, frozen: false, fresh, pending: Pending::default() });
        Ok(Value::record([(
            "block",
            sealed(BLOCK, [("id", Value::Int(id)), ("arena", Value::Int(arena)), ("length", Value::Int(length_int))]),
        )]))
    }

    /// One block of the arena holding the decoded samples as f32 little-endian bytes, with the answer record.
    fn alloc_pcm(&mut self, arena: i64, pcm: &Pcm) -> Result<Value, OsError> {
        let data: Vec<u8> = pcm.samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        let length = u64::try_from(data.len()).map_err(|_| refuse(OsErrorKind::Invalid, "the decoded audio is too large"))?;
        let answer = self.alloc(arena, length, 4)?;
        let block = answer.get("block").cloned().ok_or_else(|| refuse(OsErrorKind::Invalid, "the allocation answered no block"))?;
        let id = handle(Some(&block), BLOCK)?;
        let entry = self.blocks.get_mut(&id).ok_or_else(|| closed("block", id))?;
        match &mut entry.data {
            BlockData::Local(bytes) => *bytes = Arc::new(data),
            BlockData::Shared(shared) => {
                let mut bytes = shared.bytes.lock();
                let range = span(bytes.len(), 0, data.len(), "write")?;
                bytes.get_mut(range).ok_or_else(|| refuse(OsErrorKind::Invalid, "the write is outside the block"))?.copy_from_slice(&data);
            }
        }
        Ok(Value::record([
            ("block", block),
            ("sampleRate", Value::Int(i64::from(pcm.sample_rate))),
            ("channels", Value::Int(i64::from(pcm.channels))),
            ("frames", as_int64(pcm.frames)?.into()),
        ]))
    }

    fn free(&mut self, id: i64) -> Result<Value, OsError> {
        if !self.blocks.contains_key(&id) {
            return Err(closed("block", id));
        }
        if self.block_borrowed(id) {
            return Err(refuse(OsErrorKind::Borrowed, format!("the block {id} has a live borrow")));
        }
        self.blocks.remove(&id);
        self.touch(id);
        Ok(Value::record([]))
    }

    /// A committed, unfrozen shared block of an arena a guest has adopted.
    fn block_handed_live(&self, block: i64) -> bool {
        self.blocks.get(&block).is_some_and(|entry| {
            matches!(entry.data, BlockData::Shared(_))
                && !entry.fresh
                && !entry.is_frozen()
                && self.arenas.get(&entry.arena).and_then(|arena| arena.shared.as_ref()).is_some_and(|shared| shared.is_handed())
        })
    }

    fn block_adopted(&self, block: i64) -> bool {
        self.blocks
            .get(&block)
            .and_then(|entry| self.arenas.get(&entry.arena))
            .is_some_and(|arena| arena.adopted)
    }

    fn borrow(&mut self, block: i64, exclusive: bool) -> Result<Value, OsError> {
        if !self.blocks.contains_key(&block) {
            return Err(closed("block", block));
        }
        if self.block_handed_live(block) {
            // Once a guest can reach it, a live shared block changes under atomics, so a plain read would not replay.
            return Err(refuse(OsErrorKind::Invalid, "a live shared block is reached only through mem/atomic-*; freeze it to read it"));
        }
        if exclusive && self.block_adopted(block) {
            return Err(refuse(OsErrorKind::Borrowed, format!("the block {block} is held from another kernel and takes no exclusive borrow")));
        }
        if exclusive && self.blocks.get(&block).is_some_and(BlockEntry::is_frozen) {
            return Err(refuse(OsErrorKind::Borrowed, format!("the block {block} is frozen")));
        }
        let held_exclusive = self.borrows_of(block).any(|borrow| borrow.exclusive);
        if held_exclusive || (exclusive && self.block_borrowed(block)) {
            return Err(refuse(OsErrorKind::Borrowed, format!("the block {block} is already borrowed")));
        }
        let id = self.mint()?;
        self.borrows.insert(id, BorrowEntry { block, exclusive });
        let mode = if exclusive { "exclusive" } else { "shared" };
        Ok(Value::record([(
            "borrow",
            sealed(BORROW, [("id", Value::Int(id)), ("block", Value::Int(block)), ("mode", Value::string(mode))]),
        )]))
    }

    fn release(&mut self, id: i64) -> Result<Value, OsError> {
        self.borrows.remove(&id).ok_or_else(|| closed("borrow", id))?;
        self.touch(id);
        Ok(Value::record([]))
    }

    fn write(&mut self, borrow: i64, offset: u64, data: &[u8]) -> Result<Value, OsError> {
        let entry = self.borrows.get(&borrow).ok_or_else(|| closed("borrow", borrow))?;
        if !entry.exclusive {
            return Err(refuse(OsErrorKind::Borrowed, format!("the borrow {borrow} is shared and cannot write")));
        }
        let target = entry.block;
        let block = self.blocks.get_mut(&target).ok_or_else(|| closed("block", target))?;
        if block.is_frozen() {
            return Err(refuse(OsErrorKind::Borrowed, format!("the block {} is frozen", entry.block)));
        }
        match &mut block.data {
            BlockData::Local(bytes) => {
                let range = span(bytes.len(), offset, data.len(), "write")?;
                Arc::make_mut(bytes).get_mut(range).ok_or_else(|| refuse(OsErrorKind::Invalid, "the write is outside the block"))?.copy_from_slice(data);
            }
            BlockData::Shared(shared) if block.fresh => {
                let mut bytes = shared.bytes.lock();
                let range = span(bytes.len(), offset, data.len(), "write")?;
                bytes.get_mut(range).ok_or_else(|| refuse(OsErrorKind::Invalid, "the write is outside the block"))?.copy_from_slice(data);
            }
            BlockData::Shared(_) if self.arenas.get(&block.arena).and_then(|arena| arena.shared.as_ref()).is_some_and(|arena| arena.is_handed()) => {
                return Err(refuse(OsErrorKind::Invalid, "a live shared block is reached only through mem/atomic-*; freeze it to read it"));
            }
            BlockData::Shared(shared) => {
                let range = span(shared.len(), offset, data.len(), "write")?;
                block.pending.writes.push((range.start, data.to_vec()));
            }
        }
        self.touch(target);
        Ok(Value::record([]))
    }

    fn read(&self, borrow: i64, offset: u64, length: u64) -> Result<Vec<u8>, OsError> {
        let entry = self.borrows.get(&borrow).ok_or_else(|| closed("borrow", borrow))?;
        let block = self.blocks.get(&entry.block).ok_or_else(|| closed("block", entry.block))?;
        let count = usize::try_from(length).map_err(|_| refuse(OsErrorKind::Invalid, "the read is outside the block"))?;
        let outside = || refuse(OsErrorKind::Invalid, "the read is outside the block");
        match &block.data {
            BlockData::Local(bytes) => {
                let range = span(bytes.len(), offset, count, "read")?;
                bytes.get(range).map(<[u8]>::to_vec).ok_or_else(outside)
            }
            BlockData::Shared(shared) => {
                let (range, mut out) = {
                    let bytes = shared.bytes.lock();
                    let range = span(bytes.len(), offset, count, "read")?;
                    let out = bytes.get(range.clone()).map(<[u8]>::to_vec).ok_or_else(outside)?;
                    (range, out)
                };
                for (start, data) in &block.pending.writes {
                    let from = (*start).max(range.start);
                    let to = (*start + data.len()).min(range.end);
                    if from < to {
                        out[from - range.start..to - range.start].copy_from_slice(&data[from - *start..to - *start]);
                    }
                }
                Ok(out)
            }
        }
    }

    fn length(&self, value: &Value) -> Result<i64, OsError> {
        let block = if value.is_sealed_as(BORROW) {
            let id = handle(Some(value), BORROW)?;
            self.borrows.get(&id).ok_or_else(|| closed("borrow", id))?.block
        } else {
            handle(Some(value), BLOCK)?
        };
        let entry = self.blocks.get(&block).ok_or_else(|| closed("block", block))?;
        as_int64(entry.len() as u64)
    }

    /// Make a block read-only. A shared block's flag is set in its storage at once, so every kernel holding the arena
    /// sees it.
    fn freeze(&mut self, id: i64) -> Result<Value, OsError> {
        if self.borrows_of(id).any(|borrow| borrow.exclusive) {
            return Err(refuse(OsErrorKind::Borrowed, format!("the block {id} has a live exclusive borrow")));
        }
        if self.block_adopted(id) {
            return Err(refuse(OsErrorKind::Borrowed, format!("the block {id} is held from another kernel and cannot be frozen here")));
        }
        let block = self.blocks.get_mut(&id).ok_or_else(|| closed("block", id))?;
        match &block.data {
            BlockData::Local(_) => block.frozen = true,
            BlockData::Shared(shared) if block.fresh => shared.frozen.store(true, Ordering::SeqCst),
            BlockData::Shared(_) => block.pending.frozen = true,
        }
        self.touch(id);
        Ok(Value::record([]))
    }

    /// A step committed: its new shared blocks become visible in their arenas and its writes and freezes take hold in
    /// the shared storage.
    fn publish(&mut self, touched: &BTreeSet<i64>) {
        for id in touched {
            let Some(block) = self.blocks.get_mut(id) else { continue };
            let BlockData::Shared(shared) = &block.data else { continue };
            if block.fresh {
                if let Some(arena) = self.arenas.get(&block.arena).and_then(|arena| arena.shared.as_ref()) {
                    arena.publish(*id, Arc::clone(shared));
                }
                block.fresh = false;
            }
            if block.pending.is_empty() {
                continue;
            }
            let mut bytes = shared.bytes.lock();
            for (start, data) in std::mem::take(&mut block.pending.writes) {
                if let Some(target) = bytes.get_mut(start..start + data.len()) {
                    target.copy_from_slice(&data);
                }
            }
            if std::mem::take(&mut block.pending.frozen) {
                shared.frozen.store(true, Ordering::SeqCst);
            }
        }
    }

    fn shared_block(&self, id: i64) -> Result<Arc<SharedBlock>, OsError> {
        let entry = self.blocks.get(&id).ok_or_else(|| closed("block", id))?;
        if entry.fresh || !entry.pending.is_empty() {
            return Err(refuse(
                OsErrorKind::Invalid,
                "the block is not committed yet; atomics act on committed shared blocks",
            ));
        }
        match &entry.data {
            BlockData::Shared(block) => Ok(Arc::clone(block)),
            BlockData::Local(_) => Err(refuse(OsErrorKind::Invalid, "an atomic op needs a block of a shared arena")),
        }
    }

    /// Hold `arena` from another kernel: an arena entry with no room to allocate and an entry for each of its committed
    /// blocks. The handle lists those blocks, in the order the owner made them.
    fn adopt(&mut self, arena: Arc<SharedArena>) -> Result<Value, OsError> {
        let capacity = arena.capacity;
        let capacity_int = as_int64(capacity)?;
        let id = self.mint()?;
        arena.handed.store(true, Ordering::SeqCst);
        let mut handles = Vec::new();
        for block in arena.committed_blocks() {
            let block_id = self.mint()?;
            let length = as_int64(block.len() as u64)?;
            self.blocks.insert(block_id, BlockEntry { arena: id, data: BlockData::Shared(block), frozen: false, fresh: false, pending: Pending::default() });
            handles.push(sealed(
                BLOCK,
                [("id", Value::Int(block_id)), ("arena", Value::Int(id)), ("length", Value::Int(length))],
            ));
        }
        self.arenas.insert(
            id,
            ArenaEntry {
                kind: ArenaKind::Shared,
                capacity,
                used: capacity,
                reserved: Arc::new(AtomicU64::new(capacity)),
                dispatch: None,
                session: None,
                shared: Some(arena),
                adopted: true,
            },
        );
        Ok(sealed(
            ARENA,
            [
                ("id", Value::Int(id)),
                ("kind", Value::string(ArenaKind::Shared.name())),
                ("capacity", Value::Int(capacity_int)),
                ("blocks", Value::Array(handles.into())),
            ],
        ))
    }

    fn end_dispatch(&mut self, dispatch: u64) {
        let dead: Vec<i64> = self
            .arenas
            .iter()
            .filter(|(_, arena)| arena.kind == ArenaKind::Stack && arena.dispatch == Some(dispatch))
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            self.discard_arena(id);
        }
    }

    fn end_session(&mut self, session: &str) {
        let dead: Vec<i64> = self.arenas.iter().filter(|(_, arena)| arena.session.as_deref() == Some(session)).map(|(id, _)| *id).collect();
        for id in dead {
            self.discard_arena(id);
        }
    }
}

/// What a pure `mem/*` read sees: the running step's staged table when it has one, else the committed one.
pub(super) struct StepMem {
    committed: Arc<RwLock<MemTable>>,
    scratch: Arc<super::run_scratch::RunScratch>,
}

impl StepMem {
    pub(super) fn new(committed: Arc<RwLock<MemTable>>, scratch: Arc<super::run_scratch::RunScratch>) -> Self {
        Self { committed, scratch }
    }

    fn seen<R>(&self, f: impl FnOnce(&MemTable) -> R) -> R {
        let staged = self.scratch.mem_change.read();
        match &*staged {
            Some(table) => f(table),
            None => f(&self.committed.read()),
        }
    }
}

impl std::fmt::Debug for StepMem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StepMem").finish_non_exhaustive()
    }
}

fn eval_failure(op: &str, error: OsError) -> EvalError {
    EvalError::InvalidArgument(format!("{op}: {}", error.message))
}

impl KernelMem for StepMem {
    fn read(&self, borrow: &Value, offset: i64, length: i64) -> Result<Vec<u8>, EvalError> {
        let read = || -> Result<Vec<u8>, OsError> {
            let id = handle(Some(borrow), BORROW)?;
            let offset = non_negative(Some(&Value::Int(offset)), "offset")?;
            let length = non_negative(Some(&Value::Int(length)), "length")?;
            self.seen(|table| table.read(id, offset, length))
        };
        read().map_err(|error| eval_failure("mem/read", error))
    }

    fn length(&self, handle: &Value) -> Result<i64, EvalError> {
        self.seen(|table| table.length(handle)).map_err(|error| eval_failure("mem/length", error))
    }
}

impl crate::kernel::Turn<'_> {
    /// The memory this turn's pure `mem/*` reads see: its own scratch's staged table over the committed one.
    pub(super) fn kernel_mem(&self) -> Arc<dyn KernelMem> {
        Arc::new(StepMem::new(Arc::clone(&self.kernel().mem), self.scratch()))
    }
}

impl RuntimeKernel {
    /// Hold a shared arena another kernel made: the Arena handle of this kernel's table for it, carrying the handles of
    /// its frozen blocks in a `blocks` field.
    pub fn adopt_shared_arena(&self, arena: Arc<SharedArena>) -> Result<Value, OsError> {
        self.mem.write().adopt(arena)
    }

    /// A dispatch ended: every `stack` arena it created, with its blocks and borrows, is freed.
    pub(super) fn end_dispatch_mem(&self, dispatch: u64) {
        if self.mem.read().arenas.values().any(|arena| arena.dispatch == Some(dispatch)) {
            self.mem.write().end_dispatch(dispatch);
        }
    }

    /// A session ended: every arena its steps minted, with its blocks and borrows, is freed; a program-owned arena stays.
    pub(super) fn end_session_mem(&self, session: &str) {
        if self.mem.read().arenas.values().any(|arena| arena.session.as_deref() == Some(session)) {
            self.mem.write().end_session(session);
        }
    }

    fn mem_granted(&self, orbital: Option<&str>, need: &OsRequirement) -> Result<(), OsError> {
        if self.program().os_grants.allows(orbital, need) {
            return Ok(());
        }
        Err(refuse(OsErrorKind::Denied, "no mem grant covers it"))
    }
}

impl crate::kernel::Turn<'_> {
    /// The bytes of the block a live Borrow lends, as the running step sees them, for an `ffi/call` pointer argument or a `gpu/submit` write's data;
    /// `exclusive` demands an exclusive borrow (a `mutptr`).
    pub(super) fn borrow_bytes(&self, borrow: &Value, exclusive: bool) -> Result<Vec<u8>, OsError> {
        let id = handle(Some(borrow), BORROW)?;
        self.mem_seen(|table| {
            let entry = table.borrows.get(&id).ok_or_else(|| closed("borrow", id))?;
            if exclusive && !entry.exclusive {
                return Err(refuse(OsErrorKind::Invalid, format!("the borrow {id} is shared and a mutptr needs an exclusive one")));
            }
            let length = u64::try_from(table.length(borrow)?).map_err(|_| refuse(OsErrorKind::Invalid, "the block length is negative"))?;
            table.read(id, 0, length)
        })
    }

    fn mem_seen<R>(&self, f: impl FnOnce(&MemTable) -> R) -> R {
        StepMem::new(Arc::clone(&self.kernel().mem), self.scratch()).seen(f)
    }

    /// The storage of the `shared` arena a live Arena handle names, as the running step sees it: the one `Arc` a kernel
    /// handed to a guest holds.
    pub fn shared_arena_for(&self, arena: &Value) -> Option<Arc<SharedArena>> {
        let id = handle(Some(arena), ARENA).ok()?;
        self.mem_seen(|table| table.arenas.get(&id).and_then(|arena| arena.shared.clone()))
    }

    /// Atomics act at once on committed shared blocks only; a block the step made or touched is refused (`invalid`).
    /// An atomic cell op acts on shared memory at once, so it is a journaled kernel answer: a replayed step returns the
    /// recorded answer and never runs the op again.
    fn answer_atomic(&self, op: MemCmd, args: &[Value], orbital: Option<&str>) -> Result<Value, OsError> {
        let block = handle(args.first(), BLOCK)?;
        let offset = non_negative(args.get(1), "the offset")?;
        let action = match op {
            MemCmd::AtomicLoad => Atomic::Load,
            MemCmd::AtomicStore => Atomic::Store(int(args.get(2), "the value")?),
            MemCmd::AtomicAdd => Atomic::Add(int(args.get(2), "the delta")?),
            MemCmd::AtomicCas => Atomic::Cas { expected: int(args.get(2), "expected")?, new: int(args.get(3), "new")? },
            _ => return Err(refuse(OsErrorKind::Unsupported, "not an atomic op")),
        };
        self.kernel().mem_granted(orbital, &OsRequirement::Mem { kind: MemKind::Atomic, capacity: None })?;
        let shared = self.mem_seen(|table| table.shared_block(block))?;
        let recorded = self
            .step_io()
            .sealed(op.name(), args, &mut |_| encode_atomic(shared.atomic(offset, action)))
            .map_err(|message| OsError::new(OsErrorKind::Io, message))?;
        decode_atomic(&recorded)
    }

    /// Write the whole block a `mutptr` borrow lends, staged with the step exactly as `mem/write` stages it.
    pub(super) fn ffi_write_back(&self, borrow: &Value, bytes: &[u8]) -> Result<(), OsError> {
        let id = handle(Some(borrow), BORROW)?;
        self.with_staged_mem(|table| {
            let length = table.length(borrow)?;
            if usize::try_from(length).ok() != Some(bytes.len()) {
                return Err(refuse(OsErrorKind::Io, "the returned buffer is not the length of its block"));
            }
            table.write(id, 0, bytes).map(drop)
        })
    }

    pub(super) fn with_staged_mem<R>(&self, f: impl FnOnce(&mut MemTable) -> R) -> R {
        let scratch = self.scratch();
        let mut staged = scratch.mem_change.write();
        f(staged.get_or_insert_with(|| {
            let mut table = self.kernel().mem.read().clone();
            table.staging = Some(Staging { spare: self.take_mem_spare(), ..Staging::default() });
            table
        }))
    }

    /// The process whose record keeps this turn's spare ids: the one whose message it runs; a turn of no message has its
    /// session's.
    fn mem_spare_holder(&self) -> Option<ProcessId> {
        self.acting().or_else(|| self.session_key().map(|session| ProcessId::from(&session)))
    }

    /// The ids an uncommitted step of the running process minted, which its replay mints again.
    fn take_mem_spare(&self) -> VecDeque<i64> {
        let Some(process) = self.mem_spare_holder() else { return VecDeque::new() };
        self.kernel().records.take_mem_spare(process.borrowed())
    }

    fn keep_mem_spare(&self, spare: VecDeque<i64>) {
        let Some(process) = self.mem_spare_holder() else { return };
        if spare.is_empty() {
            self.kernel().records.clear_mem_spare(process.borrowed());
        } else {
            self.kernel().records.set_mem_spare(&process, spare);
        }
    }

    /// End the step: the `mem/*` entries it touched take hold when `committed`, and are dropped otherwise.
    pub(super) fn settle_mem(&self, committed: bool) {
        let Some(mut table) = self.scratch().mem_change.write().take() else { return };
        let mut staging = table.staging.take().unwrap_or_default();
        if !committed {
            staging.give_back();
            self.keep_mem_spare(staging.minted.iter().copied().chain(staging.spare).collect());
            return;
        }
        self.keep_mem_spare(std::mem::take(&mut staging.spare));
        table.publish(&staging.touched);
        self.kernel().mem.write().apply(table, &staging);
    }

    /// Answer a `mem/*` op (EXEC-METAL-1): the kernel's own table answers it in every build, never a host. `None` for an
    /// op outside the family.
    pub(super) fn mem_os(&self, op: OsOp, args: &[Value], orbital: Option<&str>) -> Option<Result<Value, OsError>> {
        if !matches!(op, OsOp::MemSubmit | OsOp::AudioDecode) {
            return None;
        }
        let answer = self.answer_mem(op, args, orbital);
        Some(answer.map_err(|error| OsError::new(error.kind, format!("{}: {}", op.name(), error.message))))
    }

    fn answer_command(&self, cmd: MemCmd, args: &[Value], orbital: Option<&str>) -> Result<Value, OsError> {
        match cmd {
            MemCmd::ArenaNew => {
                let kind = match args.first() {
                    Some(Value::String(kind)) if *kind == "bump" => ArenaKind::Bump,
                    Some(Value::String(kind)) if *kind == "stack" => ArenaKind::Stack,
                    Some(Value::String(kind)) if *kind == "shared" => ArenaKind::Shared,
                    _ => return Err(refuse(OsErrorKind::Invalid, "the kind must be \"bump\", \"stack\" or \"shared\"")),
                };
                let capacity = non_negative(args.get(1), "the capacity")?;
                match kind {
                    ArenaKind::Shared => self.kernel().mem_granted(orbital, &OsRequirement::MemShared { capacity: Some(capacity) })?,
                    _ => self.kernel().mem_granted(orbital, &OsRequirement::Mem { kind: MemKind::Create, capacity: Some(capacity) })?,
                }
                let dispatch = match kind {
                    ArenaKind::Stack => Some(
                        self.held_dispatch()
                            .ok_or_else(|| refuse(OsErrorKind::Invalid, "a stack arena needs a running dispatch"))?,
                    ),
                    ArenaKind::Bump | ArenaKind::Shared => None,
                };
                let session = self.thread_session();
                self.with_staged_mem(|table| table.arena_new(kind, capacity, dispatch, session))
            }
            MemCmd::ArenaDrop => {
                let arena = handle(args.first(), ARENA)?;
                self.kernel().mem_granted(orbital, &OsRequirement::Mem { kind: MemKind::Free, capacity: None })?;
                self.with_staged_mem(|table| table.arena_drop(arena))
            }
            MemCmd::Alloc => {
                let arena = handle(args.first(), ARENA)?;
                let length = non_negative(args.get(1), "the length")?;
                let align = non_negative(args.get(2), "the align")?;
                self.with_staged_mem(|table| table.alloc(arena, length, align))
            }
            MemCmd::Free => {
                let block = handle(args.first(), BLOCK)?;
                self.with_staged_mem(|table| table.free(block))
            }
            MemCmd::Borrow => {
                let block = handle(args.first(), BLOCK)?;
                let exclusive = match args.get(1) {
                    Some(Value::String(mode)) if *mode == "shared" => false,
                    Some(Value::String(mode)) if *mode == "exclusive" => true,
                    _ => return Err(refuse(OsErrorKind::Invalid, "the mode must be \"shared\" or \"exclusive\"")),
                };
                self.with_staged_mem(|table| table.borrow(block, exclusive))
            }
            MemCmd::Release => {
                let borrow = handle(args.first(), BORROW)?;
                self.with_staged_mem(|table| table.release(borrow))
            }
            MemCmd::Write => {
                let borrow = handle(args.first(), BORROW)?;
                let offset = non_negative(args.get(1), "the offset")?;
                let data = args
                    .get(2)
                    .ok_or_else(|| refuse(OsErrorKind::Invalid, "the data must be bytes"))?
                    .bytes_view()
                    .map_err(|e| refuse(OsErrorKind::Invalid, format!("the data must be bytes: {e}")))?;
                self.with_staged_mem(|table| table.write(borrow, offset, &data))
            }
            MemCmd::Freeze => {
                let block = handle(args.first(), BLOCK)?;
                self.with_staged_mem(|table| table.freeze(block))
            }
            MemCmd::AtomicLoad | MemCmd::AtomicStore | MemCmd::AtomicAdd | MemCmd::AtomicCas => self.answer_atomic(cmd, args, orbital),
        }
    }

    fn answer_mem(&self, op: OsOp, args: &[Value], orbital: Option<&str>) -> Result<Value, OsError> {
        match op {
            OsOp::MemSubmit => self.submit_mem(args, orbital),
            OsOp::AudioDecode => {
                let arena = handle(args.first(), ARENA)?;
                let source = args.get(1).ok_or_else(|| refuse(OsErrorKind::Invalid, "the data must be bytes"))?;
                let encoded = if source.is_sealed_as(BORROW) {
                    self.borrow_bytes(source, false)?
                } else {
                    source.bytes_view().map_err(|e| refuse(OsErrorKind::Invalid, format!("the data must be bytes: {e}")))?.into_owned()
                };
                let mono = match args.get(2) {
                    None | Some(Value::Null) => false,
                    Some(options) => match options.get("mono") {
                        None | Some(Value::Null) => false,
                        Some(flag) => flag.as_bool().ok_or_else(|| refuse(OsErrorKind::Invalid, "mono must be a boolean"))?,
                    },
                };
                let pcm = audio_decode::decode(&encoded, mono)?;
                self.with_staged_mem(|table| table.alloc_pcm(arena, &pcm))
            }
            _ => Err(refuse(OsErrorKind::Unsupported, "not a mem op")),
        }
    }
}

/// A command of `mem/submit` (EXEC-METAL-8).
#[derive(Clone, Copy, PartialEq, Eq)]
enum MemCmd {
    ArenaNew,
    ArenaDrop,
    Alloc,
    Free,
    Borrow,
    Release,
    Write,
    Freeze,
    AtomicLoad,
    AtomicStore,
    AtomicAdd,
    AtomicCas,
}

impl MemCmd {
    /// The journal key of an atomic command, unchanged from when it was its own op.
    fn name(self) -> &'static str {
        match self {
            MemCmd::AtomicLoad => "mem/atomic-load",
            MemCmd::AtomicStore => "mem/atomic-store",
            MemCmd::AtomicAdd => "mem/atomic-add",
            MemCmd::AtomicCas => "mem/atomic-cas",
            _ => "mem/submit",
        }
    }
}

/// The commands of `mem/submit`, with their arguments read by field name.
const SUBMIT_COMMANDS: &[(&str, MemCmd, &[&str])] = &[
    ("arena-new", MemCmd::ArenaNew, &["kind", "capacity"]),
    ("arena-drop", MemCmd::ArenaDrop, &["arena"]),
    ("alloc", MemCmd::Alloc, &["arena", "length", "align"]),
    ("free", MemCmd::Free, &["block"]),
    ("borrow", MemCmd::Borrow, &["block", "mode"]),
    ("release", MemCmd::Release, &["borrow"]),
    ("write", MemCmd::Write, &["borrow", "offset", "data"]),
    ("freeze", MemCmd::Freeze, &["block"]),
    ("atomic-load", MemCmd::AtomicLoad, &["block", "offset"]),
    ("atomic-store", MemCmd::AtomicStore, &["block", "offset", "value"]),
    ("atomic-add", MemCmd::AtomicAdd, &["block", "offset", "delta"]),
    ("atomic-cas", MemCmd::AtomicCas, &["block", "offset", "expected", "new"]),
];

impl crate::kernel::Turn<'_> {
    /// `mem/submit` (EXEC-METAL): the commands run in list order, each through the code path of its single-step op, and
    /// answer one record `{ results, failed }`. A handle an earlier command made is named `{ ref: <index> }`. A failing
    /// command stops the list: the borrows the list took and still holds are released, the commands after it answer
    /// `{ skipped: <failing index> }` and `failed` names the index; what earlier commands did stays.
    fn submit_mem(&self, args: &[Value], orbital: Option<&str>) -> Result<Value, OsError> {
        let commands = args
            .first()
            .and_then(Value::as_list)
            .ok_or_else(|| refuse(OsErrorKind::Invalid, "the commands must be a list"))?;
        let mut answers: Vec<Option<Value>> = Vec::with_capacity(commands.len());
        let mut results: Vec<Value> = Vec::with_capacity(commands.len());
        let mut held_borrows: Vec<i64> = Vec::new();
        let mut failed: Option<usize> = None;
        for (index, command) in commands.iter().enumerate() {
            if let Some(at) = failed {
                answers.push(None);
                results.push(Value::record([("skipped", Value::Int(at as i64))]));
                continue;
            }
            match self.submit_command(&command, &answers, orbital) {
                Ok((op, call, answer)) => {
                    match op {
                        MemCmd::Borrow => held_borrows.extend(answer.get("borrow").and_then(|taken| handle(Some(taken), BORROW).ok())),
                        MemCmd::Release => {
                            if let Ok(released) = handle(call.first(), BORROW) {
                                held_borrows.retain(|id| *id != released);
                            }
                        }
                        _ => {}
                    }
                    let done = if matches!(&answer, Value::Object(fields) if fields.is_empty()) { Value::Null } else { answer.clone() };
                    results.push(Value::record([("ok", done)]));
                    answers.push(Some(answer));
                }
                Err(error) => {
                    failed = Some(index);
                    answers.push(None);
                    results.push(Value::record([(
                        "error",
                        Value::record([("kind", Value::string(error.kind.as_str())), ("message", Value::string(error.message))]),
                    )]));
                }
            }
        }
        if failed.is_some() {
            for id in held_borrows {
                self.with_staged_mem(|table| table.release(id)).ok();
            }
        }
        let failed = failed.map_or(Value::Null, |at| Value::Int(at as i64));
        Ok(Value::record([("results", Value::array(results)), ("failed", failed)]))
    }

    fn submit_command(&self, command: &Value, answers: &[Option<Value>], orbital: Option<&str>) -> Result<(MemCmd, Vec<Value>, Value), OsError> {
        let object = command.as_object().filter(|object| object.len() == 1).ok_or_else(|| refuse(OsErrorKind::Invalid, "a command has exactly one key"))?;
        let (name, body) = object.iter().next().ok_or_else(|| refuse(OsErrorKind::Invalid, "a command has exactly one key"))?;
        let (_, op, fields) = SUBMIT_COMMANDS
            .iter()
            .find(|(known, _, _)| *known == name.as_str())
            .ok_or_else(|| refuse(OsErrorKind::Invalid, format!("`{}` is not a mem command", name.as_str())))?;
        let mut call = Vec::with_capacity(fields.len());
        for field in *fields {
            let value = body.get(field).ok_or_else(|| refuse(OsErrorKind::Invalid, format!("{}: `{field}` is missing", name.as_str())))?;
            call.push(submit_target(value, answers)?);
        }
        let answer = self.answer_command(*op, &call, orbital).map_err(|error| OsError::new(error.kind, format!("{}: {}", name.as_str(), error.message)))?;
        Ok((*op, call, answer))
    }
}

/// An argument of a command: the value itself, or for `{ ref: N }` the handle the answer of command N holds.
fn submit_target(value: &Value, answers: &[Option<Value>]) -> Result<Value, OsError> {
    let Some(reference) = value.as_object().filter(|object| object.len() == 1).and_then(|_| value.get("ref")) else {
        return Ok(value.clone());
    };
    let at = usize::try_from(int(Some(reference), "a ref")?).map_err(|_| refuse(OsErrorKind::Invalid, "a ref must not be negative"))?;
    let answer = answers
        .get(at)
        .ok_or_else(|| refuse(OsErrorKind::Invalid, format!("ref {at} names a command that has not run")))?
        .as_ref()
        .ok_or_else(|| refuse(OsErrorKind::Invalid, format!("ref {at} names a command that failed")))?;
    let fields = answer.as_object().filter(|fields| fields.len() == 1);
    fields
        .and_then(|fields| fields.iter().next().map(|(_, value)| value.clone()))
        .filter(|value| value.is_sealed_as(ARENA) || value.is_sealed_as(BLOCK) || value.is_sealed_as(BORROW))
        .ok_or_else(|| refuse(OsErrorKind::Invalid, format!("ref {at} names a command that made no handle")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A step that makes a fresh shared block, writes it while it is step-private, and either commits or fails: the
    /// staged table replaces the committed one only on commit, as `settle_mem` does.
    fn step(committed: &mut MemTable, commits: bool) -> i64 {
        let mut staged = committed.clone();
        let arena = staged.arena_new(ArenaKind::Shared, 64, None, None).unwrap();
        let arena_id = handle(arena.get("arena"), ARENA).unwrap();
        let block = staged.alloc(arena_id, 16, 8).unwrap();
        let block_id = handle(block.get("block"), BLOCK).unwrap();
        let borrow = staged.borrow(block_id, true).expect("a fresh shared block takes an exclusive borrow");
        let borrow_id = handle(borrow.get("borrow"), BORROW).unwrap();
        staged.write(borrow_id, 0, &5i64.to_le_bytes()).unwrap();
        staged.release(borrow_id).unwrap();
        if commits {
            let touched: BTreeSet<i64> = staged.blocks.keys().copied().collect();
            staged.publish(&touched);
            *committed = staged;
        }
        block_id
    }

    fn row_turn_for_ana<'k>(kernel: &'k RuntimeKernel, row: &str) -> crate::kernel::Turn<'k> {
        kernel.message_turn(ProcessId::row("Owner", row)).carrying(kernel.host_turn(Some("ana")))
    }

    fn made_failed_in_row(kernel: &RuntimeKernel, row: &str) -> i64 {
        let turn = row_turn_for_ana(kernel, row);
        let made = arena_made_in_a_step_of(&turn);
        turn.settle_mem(false);
        made
    }

    fn replayed_in_row(kernel: &RuntimeKernel, row: &str) -> i64 {
        let turn = row_turn_for_ana(kernel, row);
        let made = arena_made_in_a_step_of(&turn);
        turn.settle_mem(true);
        made
    }

    #[test]
    fn two_rows_working_for_one_viewer_each_replay_the_ids_their_own_step_minted() {
        let kernel = program();
        let first = made_failed_in_row(&kernel, "r1");
        assert_ne!(replayed_in_row(&kernel, "r2"), first, "another row's step took the ids r1's failed step left");
        assert_eq!(replayed_in_row(&kernel, "r1"), first, "r1's replay minted a different handle");
    }

    #[test]
    fn control_one_row_replays_the_ids_its_failed_step_minted() {
        let kernel = program();
        let first = made_failed_in_row(&kernel, "r1");
        assert_eq!(replayed_in_row(&kernel, "r1"), first);
    }

    #[test]
    fn a_failed_step_leaves_no_fresh_shared_block_or_write_behind_and_a_committed_one_is_visible() {
        let mut failed = MemTable::default();
        let block = step(&mut failed, false);
        assert_eq!(failed.shared_block(block).unwrap_err().kind, OsErrorKind::Closed, "the failed step's block does not exist");
        let mut committed = MemTable::default();
        let block = step(&mut committed, true);
        let cell = committed.shared_block(block).expect("the committed block is reachable").atomic(0, Atomic::Load).unwrap();
        assert_eq!(cell.get("value"), Some(&Value::Int(5)), "the write made in the step is the committed cell");
        committed.borrow(block, false).expect("control: no guest holds the arena, so the owner still borrows it");
        let arena = committed.blocks.get(&block).and_then(|entry| committed.arenas.get(&entry.arena)).and_then(|arena| arena.shared.clone()).unwrap();
        MemTable::default().adopt(arena).unwrap();
        let borrow = committed.borrow(block, false).unwrap_err();
        assert_eq!(borrow.kind, OsErrorKind::Invalid, "once a guest holds the arena a live block is reached only through atomics");
    }

    #[test]
    fn a_partial_read_of_a_shared_block_overlays_only_the_pending_writes_that_touch_it() {
        let mut table = MemTable::default();
        let arena = table.arena_new(ArenaKind::Shared, 64, None, None).unwrap();
        let arena_id = handle(arena.get("arena"), ARENA).unwrap();
        let block = table.alloc(arena_id, 16, 8).unwrap();
        let block_id = handle(block.get("block"), BLOCK).unwrap();
        table.blocks.get_mut(&block_id).unwrap().fresh = false;
        let borrow = table.borrow(block_id, true).unwrap();
        let borrow_id = handle(borrow.get("borrow"), BORROW).unwrap();
        table.write(borrow_id, 0, &[1, 2, 3, 4]).unwrap();
        table.write(borrow_id, 6, &[9, 9, 9, 9]).unwrap();
        assert_eq!(table.read(borrow_id, 2, 6).unwrap(), vec![3, 4, 0, 0, 9, 9]);
        assert_eq!(table.read(borrow_id, 8, 2).unwrap(), vec![9, 9]);
        assert_eq!(table.read(borrow_id, 12, 4).unwrap(), vec![0, 0, 0, 0]);
    }

    fn wav(rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    fn decoded(table: &mut MemTable, arena: i64, encoded: &[u8], mono: bool) -> Result<(Value, Vec<f32>), OsError> {
        let pcm = audio_decode::decode(encoded, mono)?;
        let answer = table.alloc_pcm(arena, &pcm)?;
        let block = handle(answer.get("block"), BLOCK)?;
        let borrow = table.borrow(block, false)?;
        let borrow_id = handle(borrow.get("borrow"), BORROW)?;
        let length = table.length(borrow.get("borrow").unwrap())?;
        let bytes = table.read(borrow_id, 0, u64::try_from(length).unwrap())?;
        let floats = bytes.chunks_exact(4).map(|chunk| f32::from_le_bytes(<[u8; 4]>::try_from(chunk).unwrap())).collect();
        Ok((answer, floats))
    }

    fn bump(table: &mut MemTable, capacity: u64) -> i64 {
        let arena = table.arena_new(ArenaKind::Bump, capacity, None, None).unwrap();
        handle(arena.get("arena"), ARENA).unwrap()
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_stereo_wav_decodes_into_a_block_of_f32_samples() {
        let pcm = [0i16, 16384, -16384, 32767, 8192, -8192];
        let mut table = MemTable::default();
        let arena = bump(&mut table, 1024);
        let (answer, floats) = decoded(&mut table, arena, &wav(8000, 2, &pcm), false).unwrap();
        assert_eq!(answer.get("sampleRate"), Some(&Value::Int(8000)));
        assert_eq!(answer.get("channels"), Some(&Value::Int(2)));
        assert_eq!(answer.get("frames"), Some(&Value::Int(3)));
        assert_eq!(floats.len(), pcm.len(), "block length is frames * channels * 4 bytes");
        for (got, want) in floats.iter().zip(pcm) {
            assert!((got - f32::from(want) / 32768.0).abs() < 1e-4, "{got} vs {want}");
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn mono_averages_the_channels_into_one() {
        let pcm = [0i16, 16384, -16384, 16384];
        let mut table = MemTable::default();
        let arena = bump(&mut table, 1024);
        let (answer, floats) = decoded(&mut table, arena, &wav(8000, 2, &pcm), true).unwrap();
        assert_eq!(answer.get("channels"), Some(&Value::Int(1)));
        assert_eq!(answer.get("frames"), Some(&Value::Int(2)));
        assert_eq!(floats.len(), 2);
        assert!((floats[0] - 0.25).abs() < 1e-4 && floats[1].abs() < 1e-4, "{floats:?}");
    }

    #[cfg(feature = "std")]
    #[test]
    fn an_mp3_decodes_gapless_so_its_samples_sit_where_the_browser_plays_them() {
        // lame-encoded 22.05 kHz mono, one second, a click at sample 11025; ffmpeg and browsers trim the LAME delay.
        let mp3 = include_bytes!("../../tests/fixtures/click-at-half-second.mp3");
        let mut table = MemTable::default();
        let arena = bump(&mut table, 1 << 20);
        let (answer, floats) = decoded(&mut table, arena, mp3, true).unwrap();
        assert_eq!(answer.get("frames"), Some(&Value::Int(22050)), "edge: encoder delay and padding are trimmed");
        let first = floats.iter().position(|s| s.abs() > 0.25).unwrap();
        assert!((11020..=11030).contains(&first), "click at {first}, expected about 11025");
    }

    #[cfg(feature = "std")]
    #[test]
    fn garbage_and_a_full_arena_answer_invalid() {
        let mut table = MemTable::default();
        let arena = bump(&mut table, 1024);
        assert_eq!(decoded(&mut table, arena, b"this is not audio at all, nor a container", false).unwrap_err().kind, OsErrorKind::Invalid);
        let small = bump(&mut table, 8);
        let room = decoded(&mut table, small, &wav(8000, 2, &[1, 2, 3, 4]), false).unwrap_err();
        assert_eq!(room.kind, OsErrorKind::Invalid, "{}", room.message);
        assert!(room.message.contains("no room"), "{}", room.message);
        assert!(decoded(&mut table, arena, &wav(8000, 1, &[1, 2]), false).is_ok(), "control: the same data fits a big arena");
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_dropped_arena_answers_closed() {
        let mut table = MemTable::default();
        let arena = bump(&mut table, 1024);
        table.arena_drop(arena).unwrap();
        assert_eq!(decoded(&mut table, arena, &wav(8000, 1, &[1, 2]), false).unwrap_err().kind, OsErrorKind::Closed);
    }

    fn program() -> Arc<RuntimeKernel> {
        let store = Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn crate::entity_source::EntitySource>;
        RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store, crate::support::config())
    }

    /// An owner apart from the others on one kernel: each of its turns steps in its one session and scratch.
    struct Owner(Arc<crate::kernel::run_scratch::RunScratch>, Arc<str>);

    impl Owner {
        fn new(label: &'static str) -> Self {
            Self(Arc::default(), Arc::from(label))
        }

        fn turn<'k>(&self, kernel: &'k RuntimeKernel) -> crate::kernel::Turn<'k> {
            let context = Arc::new(crate::kernel::viewer_scope::RunContext::with_scratch(Arc::clone(&self.0)));
            kernel.turn(context.stepping_as(Some(Arc::clone(&self.1)), None, false))
        }

        fn settle_mem(&self, kernel: &RuntimeKernel, committed: bool) {
            self.turn(kernel).settle_mem(committed);
        }

        fn staged_mem<R>(&self, kernel: &RuntimeKernel, f: impl FnOnce(&mut MemTable) -> R) -> R {
            self.turn(kernel).with_staged_mem(f)
        }
    }

    fn arena_made_in_a_step(kernel: &RuntimeKernel, owner: &Owner) -> i64 {
        arena_made_in_a_step_of(&owner.turn(kernel))
    }

    fn arena_made_in_a_step_of(turn: &crate::kernel::Turn<'_>) -> i64 {
        turn.with_staged_mem(|table| handle(table.arena_new(ArenaKind::Bump, 64, None, None).unwrap().get("arena"), ARENA).unwrap())
    }

    #[test]
    fn two_owners_whose_steps_overlap_each_keep_the_arena_they_made() {
        let program = program();
        let (a, b) = (Owner::new("a"), Owner::new("b"));
        let (made_a, made_b) = (arena_made_in_a_step(&program, &a), arena_made_in_a_step(&program, &b));
        a.settle_mem(&program, true);
        b.settle_mem(&program, true);
        assert_ne!(made_a, made_b, "two owners minted the same arena handle");
        let held = program.mem.read();
        assert!(held.arenas.contains_key(&made_a) && held.arenas.contains_key(&made_b), "one owner's committed step erased the other's arena");
    }

    #[test]
    fn control_two_owners_whose_steps_follow_each_other_keep_both_arenas() {
        let program = program();
        let (a, b) = (Owner::new("a"), Owner::new("b"));
        let made_a = arena_made_in_a_step(&program, &a);
        a.settle_mem(&program, true);
        let made_b = arena_made_in_a_step(&program, &b);
        b.settle_mem(&program, true);
        assert_ne!(made_a, made_b);
        let held = program.mem.read();
        assert!(held.arenas.contains_key(&made_a) && held.arenas.contains_key(&made_b));
    }

    /// Owner `a` makes an arena while owner `b` drops one made before both began, their steps overlapping or not.
    fn made_and_dropped(overlap: bool) -> (bool, bool) {
        let program = program();
        let (a, b) = (Owner::new("a"), Owner::new("b"));
        let before = arena_made_in_a_step(&program, &a);
        a.settle_mem(&program, true);
        let made = arena_made_in_a_step(&program, &a);
        if !overlap {
            a.settle_mem(&program, true);
        }
        b.staged_mem(&program, |table| table.arena_drop(before).unwrap());
        a.settle_mem(&program, true);
        b.settle_mem(&program, true);
        let held = program.mem.read();
        (held.arenas.contains_key(&made), held.arenas.contains_key(&before))
    }

    #[test]
    fn an_arena_one_owner_makes_while_another_drops_an_older_one_survives_and_the_dropped_one_is_gone() {
        assert_eq!(made_and_dropped(true), (true, false), "(made kept, dropped kept)");
    }

    #[test]
    fn control_an_arena_made_and_another_dropped_one_after_the_other() {
        assert_eq!(made_and_dropped(false), (true, false), "(made kept, dropped kept)");
    }

    fn adopted_survives(staged: bool) -> bool {
        let program = program();
        let a = Owner::new("a");
        if staged {
            arena_made_in_a_step(&program, &a);
        }
        let adopted = program.adopt_shared_arena(Arc::new(SharedArena::new(64))).unwrap();
        let adopted = handle(Some(&adopted), ARENA).unwrap();
        a.settle_mem(&program, true);
        let held = program.mem.read();
        held.arenas.contains_key(&adopted)
    }

    #[test]
    fn an_arena_adopted_while_another_owner_has_a_step_staged_survives_that_step_committing() {
        assert!(adopted_survives(true), "the committing step erased the adopted arena");
    }

    #[test]
    fn control_an_arena_adopted_with_no_step_staged_is_held() {
        assert!(adopted_survives(false));
    }

    #[test]
    fn a_staged_copy_shares_the_committed_entries_and_keeps_only_its_own_changes() {
        let mut committed = MemTable::default();
        let mut handles = Vec::new();
        for _ in 0..50 {
            let arena = committed.arena_new(ArenaKind::Bump, 64, None, None).unwrap();
            handles.push(handle(arena.get("arena"), ARENA).unwrap());
        }
        let mut staged = committed.clone();
        assert!(Arc::ptr_eq(&staged.arenas.base, &committed.arenas.base), "the copy holds the committed entries, not a duplicate");
        staged.arena_drop(handles[3]).unwrap();
        let added = staged.arena_new(ArenaKind::Bump, 64, None, None).unwrap();
        let added = handle(added.get("arena"), ARENA).unwrap();
        assert_eq!(staged.arenas.changes.len(), 2, "only the removed and the added arena are held by the copy");
        assert!(Arc::ptr_eq(&staged.arenas.base, &committed.arenas.base));
        assert!(!staged.arenas.contains_key(&handles[3]) && staged.arenas.contains_key(&added));
        assert!(committed.arenas.contains_key(&handles[3]) && !committed.arenas.contains_key(&added), "control: the committed table is untouched");
        assert_eq!(staged.arenas.len(), 50);
        assert_eq!(staged.arenas.keys().copied().collect::<Vec<_>>().windows(2).filter(|pair| pair[0] >= pair[1]).count(), 0, "the merged view stays in id order");
    }

    fn ids(table: &MemTable) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
        (table.arenas.keys().copied().collect(), table.blocks.keys().copied().collect(), table.borrows.keys().copied().collect())
    }

    #[test]
    fn a_step_that_fails_leaves_the_table_as_an_overlapping_committed_step_left_it() {
        let program = program();
        let (a, b) = (Owner::new("a"), Owner::new("b"));
        let before = arena_made_in_a_step(&program, &a);
        a.settle_mem(&program, true);
        let made = arena_made_in_a_step(&program, &a);
        b.staged_mem(&program, |table| {
            let arena = handle(table.arena_new(ArenaKind::Bump, 64, None, None).unwrap().get("arena"), ARENA).unwrap();
            table.alloc(arena, 8, 8).unwrap();
            table.arena_drop(before).unwrap();
        });
        a.settle_mem(&program, true);
        let left = ids(&program.mem.read());
        assert_eq!(left, (vec![before, made], vec![], vec![]), "the committed step's arena is held beside the older one");
        b.settle_mem(&program, false);
        assert_eq!(ids(&program.mem.read()), left, "the failed step changed the committed table");
    }

    #[test]
    fn a_failed_step_replayed_after_another_owner_minted_mints_the_ids_it_minted_before() {
        let program = program();
        let (a, b) = (Owner::new("a"), Owner::new("b"));
        let first = arena_made_in_a_step(&program, &a);
        let other = arena_made_in_a_step(&program, &b);
        b.settle_mem(&program, true);
        a.settle_mem(&program, false);
        let replayed = arena_made_in_a_step(&program, &a);
        a.settle_mem(&program, true);
        assert_eq!(replayed, first, "the replay minted a different handle");
        assert_ne!(other, first, "control: the other owner minted its own id");
        let held = program.mem.read();
        assert!(held.arenas.contains_key(&first) && held.arenas.contains_key(&other));
    }

    fn made_failed_in(kernel: &RuntimeKernel, session: &str) -> i64 {
        let turn = kernel.host_turn(Some(session));
        let made = arena_made_in_a_step_of(&turn);
        turn.settle_mem(false);
        made
    }

    fn replayed_in(kernel: &RuntimeKernel, session: &str) -> i64 {
        let turn = kernel.host_turn(Some(session));
        let made = arena_made_in_a_step_of(&turn);
        turn.settle_mem(true);
        made
    }

    #[test]
    fn two_processes_on_one_kernel_each_replay_the_ids_their_own_step_minted() {
        let kernel = program();
        let ana = made_failed_in(&kernel, "ana");
        let ben = made_failed_in(&kernel, "ben");
        assert_ne!(ana, ben, "ben's step took the ids ana's failed step left");
        assert_eq!(replayed_in(&kernel, "ana"), ana, "ana's replay minted a different handle");
        assert_eq!(replayed_in(&kernel, "ben"), ben, "ben's replay minted a different handle");
    }

    #[test]
    fn control_one_process_replays_the_ids_its_failed_step_minted() {
        let kernel = program();
        let ana = made_failed_in(&kernel, "ana");
        assert_eq!(replayed_in(&kernel, "ana"), ana);
    }

    fn allocated(kernel: &RuntimeKernel, owner: &Owner, arena: i64, length: u64) -> Result<i64, OsError> {
        owner.staged_mem(kernel, |table| table.alloc(arena, length, 8).and_then(|block| handle(block.get("block"), BLOCK)))
    }

    /// A committed 64-byte bump arena two owners share.
    fn shared_by_two() -> (std::sync::Arc<RuntimeKernel>, Owner, Owner, i64) {
        let program = program();
        let (a, b) = (Owner::new("a"), Owner::new("b"));
        let arena = arena_made_in_a_step(&program, &a);
        a.settle_mem(&program, true);
        (program, a, b, arena)
    }

    fn used(program: &RuntimeKernel, arena: i64) -> u64 {
        program.mem.read().arenas.get(&arena).map(|entry| entry.used).unwrap()
    }

    fn two_allocations(overlap: bool) -> (u64, u64, bool) {
        let (program, a, b, arena) = shared_by_two();
        let first = allocated(&program, &a, arena, 16).unwrap();
        if !overlap {
            a.settle_mem(&program, true);
        }
        let second = allocated(&program, &b, arena, 8).unwrap();
        a.settle_mem(&program, true);
        b.settle_mem(&program, true);
        let used = used(&program, arena);
        let held = program.mem.read();
        (used, held.held_bytes(), held.blocks.contains_key(&first) && held.blocks.contains_key(&second))
    }

    #[test]
    fn two_owners_allocating_in_one_arena_in_overlapping_steps_count_both() {
        assert_eq!(two_allocations(true), (24, 24, true), "(used, held bytes, both blocks kept)");
    }

    #[test]
    fn control_two_owners_allocating_in_one_arena_one_after_the_other_count_both() {
        assert_eq!(two_allocations(false), (24, 24, true), "(used, held bytes, both blocks kept)");
    }

    #[test]
    fn an_allocation_past_what_an_overlapping_step_holds_is_refused_when_it_is_made() {
        let (program, a, b, arena) = shared_by_two();
        allocated(&program, &a, arena, 40).unwrap();
        let refused = allocated(&program, &b, arena, 40).unwrap_err();
        assert_eq!(refused.kind, OsErrorKind::Invalid);
        assert!(refused.message.contains("no room"), "{}", refused.message);
        allocated(&program, &b, arena, 24).expect("control: what is left of the capacity is still allocated");
        a.settle_mem(&program, true);
        b.settle_mem(&program, true);
        assert_eq!(used(&program, arena), 64);
    }

    #[test]
    fn an_owner_allocating_while_another_frees_in_one_arena_keeps_both_changes() {
        let (program, a, b, arena) = shared_by_two();
        let old = allocated(&program, &a, arena, 8).unwrap();
        a.settle_mem(&program, true);
        let new = allocated(&program, &a, arena, 16).unwrap();
        b.staged_mem(&program, |table| table.free(old).unwrap());
        a.settle_mem(&program, true);
        b.settle_mem(&program, true);
        assert_eq!(used(&program, arena), 24, "a bump arena's bytes come back only when it is dropped");
        let held = program.mem.read();
        assert!(!held.blocks.contains_key(&old) && held.blocks.contains_key(&new), "(freed gone, allocated kept)");
    }

    #[test]
    fn a_failed_overlapping_allocation_leaves_used_as_the_committed_one_left_it_and_gives_its_room_back() {
        let (program, a, b, arena) = shared_by_two();
        allocated(&program, &a, arena, 16).unwrap();
        let lost = allocated(&program, &b, arena, 40).unwrap();
        a.settle_mem(&program, true);
        b.settle_mem(&program, false);
        assert_eq!(used(&program, arena), 16, "the failed step changed the committed count");
        assert!(!program.mem.read().blocks.contains_key(&lost));
        let replayed = allocated(&program, &b, arena, 48).expect("the failed step's reservation was not given back");
        b.settle_mem(&program, true);
        assert_eq!(replayed, lost, "the replay mints the id it minted before");
        assert_eq!(used(&program, arena), 64);
    }
}
