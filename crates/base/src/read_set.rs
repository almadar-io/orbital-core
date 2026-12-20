//! The files a piece of work read, each with its state at the read, so a result built from them is reused only while all are unchanged.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::path::{Path, PathBuf};

/// The files read by one recording, by path, with the stamp each had when first read (`None`: the path did not exist).
/// A set a recording produced carries an identity (never stored), so a recording merges and verifies it once, and holds
/// it by reference (`includes`) rather than copying its paths: a directory listing many results replay is held once.
/// It is written as one flat map of every path it holds.
#[derive(Debug, Default, Clone)]
pub struct ReadSet {
    paths: std::sync::Arc<BTreeMap<PathBuf, Option<String>>>,
    includes: Vec<ReadSet>,
    id: u64,
}

impl serde::Serialize for ReadSet {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut all = BTreeMap::new();
        self.collect(&mut all);
        all.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for ReadSet {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let paths = BTreeMap::<PathBuf, Option<String>>::deserialize(deserializer)?;
        Ok(ReadSet { paths: std::sync::Arc::new(paths), includes: Vec::new(), id: 0 })
    }
}

/// One open recording: what it read, and the identities of the sets it has merged, each verified current when merged.
struct Open {
    reads: ReadSet,
    merged: HashSet<u64>,
}

static NEXT_BLOCK: AtomicU64 = AtomicU64::new(0);
const ID_BLOCK: u64 = 1 << 20;

thread_local! {
    static LOCAL_IDS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

fn next_id() -> u64 {
    LOCAL_IDS.with(|ids| {
        let (next, end) = ids.get();
        let (next, end) = if next < end {
            (next, end)
        } else {
            let start = NEXT_BLOCK.fetch_add(1, Ordering::Relaxed) * ID_BLOCK + 1;
            (start, start + ID_BLOCK)
        };
        ids.set((next + 1, end));
        next
    })
}

static IMMUTABLE_ROOTS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();

/// Declares, once at host start, the roots whose files never change while the host runs: a path under one reads as
/// unchanged without a stat. Answers the roots back when the host already declared its own.
pub fn declare_immutable_roots(roots: Vec<PathBuf>) -> Result<(), Vec<PathBuf>> {
    IMMUTABLE_ROOTS.set(roots)
}

/// Whether `path` is under a root the host declared unchanging for the run ([`declare_immutable_roots`]).
pub fn is_immutable(path: &Path) -> bool {
    IMMUTABLE_ROOTS.get().is_some_and(|roots| roots.iter().any(|root| path.starts_with(root)))
}

thread_local! {
    static OPEN: RefCell<Vec<Open>> = const { RefCell::new(Vec::new()) };
}

#[derive(Default)]
struct EpochState {
    depth: usize,
    verified: HashSet<u64>,
    stamps: HashMap<PathBuf, Option<String>>,
    hashes: HashMap<PathBuf, Option<String>>,
}

thread_local! {
    static EPOCH: RefCell<EpochState> = RefCell::new(EpochState::default());
}

/// Guard of one resolve, validate or request on this thread: while any guard is alive, [`ReadSet::is_current`] stats a
/// path once and skips a set it already proved current. Nested guards share the outermost epoch; it ends when the last drops.
pub struct Epoch(());

/// Opens (or joins) the epoch of this thread. A change made after a path's first stat reads as unchanged until the
/// epoch ends, as in a recording, which keeps the first stamp. Hold it per request, never across a long-lived loop.
pub fn epoch() -> Epoch {
    EPOCH.with(|e| e.borrow_mut().depth += 1);
    Epoch(())
}

impl Drop for Epoch {
    fn drop(&mut self) {
        EPOCH.with(|e| {
            let mut e = e.borrow_mut();
            e.depth -= 1;
            if e.depth == 0 {
                e.verified.clear();
                e.stamps.clear();
                e.hashes.clear();
            }
        });
    }
}

#[cfg(test)]
thread_local! {
    static STAMPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The state of the file or directory at `path`: size, modification and change time, inode. A write, rename or
/// replacement changes it; `None` when nothing exists there.
pub fn stamp(path: &Path) -> Option<String> {
    #[cfg(test)]
    STAMPS.with(|n| n.set(n.get() + 1));
    let meta = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!("{} {}.{} {}.{} {}", meta.size(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        Some(format!("{} {} {}", meta.file_size(), meta.last_write_time(), meta.creation_time()))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("{} {}", meta.len(), modified.as_nanos()))
    }
}

/// Starts recording every read made on this thread until the matching [`end`].
pub fn begin() {
    OPEN.with(|open| open.borrow_mut().push(Open { reads: ReadSet::default(), merged: HashSet::new() }));
}

/// The reads since the matching [`begin`].
pub fn end() -> ReadSet {
    let mut reads = OPEN.with(|open| open.borrow_mut().pop().map(|o| o.reads).unwrap_or_default());
    reads.id = next_id();
    reads
}

/// The state recorded for `path`: its [`stamp`], and for a regular file the SHA-256 of its content after a `#`. A stamp
/// that no longer matches still reads as current when the content hash does (a restored or copied tree), so a stored
/// result is keyed by the content of every file it read, not by when the file was written.
fn recorded_state(path: &Path) -> Option<String> {
    let fast = stamp(path)?;
    Some(match content_hash(path) {
        Some(hash) => format!("{fast}#{hash}"),
        None => fast,
    })
}

/// The SHA-256 of the regular file at `path`; `None` for a directory, a missing path or an unreadable file.
fn content_hash(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether `path` is in the state `seen` records: its stamp is the one recorded, or it differs and the content hash the
/// record holds equals the file's now. `now` is the stamp the path has now.
fn state_matches(path: &Path, seen: &Option<String>, now: &Option<String>) -> bool {
    state_matches_with(seen, now, &mut || content_hash(path))
}

fn state_matches_with(seen: &Option<String>, now: &Option<String>, hash_now: &mut dyn FnMut() -> Option<String>) -> bool {
    let (Some(seen), Some(now)) = (seen, now) else { return seen.is_none() && now.is_none() };
    let (fast, hash) = seen.split_once('#').unwrap_or((seen.as_str(), ""));
    if fast == now {
        return true;
    }
    !hash.is_empty() && hash_now().is_some_and(|now_hash| now_hash == hash)
}

/// Counts `path` (a file, a directory listed, or a path whose absence decided something) as read, stamped now.
pub fn note(path: &Path) {
    OPEN.with(|open| {
        let mut open = open.borrow_mut();
        if open.is_empty() {
            return;
        }
        if open.iter().all(|o| o.reads.paths.contains_key(path)) {
            return;
        }
        let stamp = if is_immutable(path) { None } else { recorded_state(path) };
        for o in open.iter_mut() {
            std::sync::Arc::make_mut(&mut o.reads.paths).entry(path.to_path_buf()).or_insert_with(|| stamp.clone());
        }
    });
}

/// `std::fs::read_to_string`, recorded: the path is stamped before the read, so a change in between reads as changed.
pub fn read_to_string(path: &Path) -> std::io::Result<String> {
    note(path);
    std::fs::read_to_string(path)
}

impl ReadSet {
    /// Counts every path of `reads` as read by the open recordings, with the state it was recorded in. A recording that
    /// already merged this set takes nothing again.
    pub fn replay(&self) {
        OPEN.with(|open| {
            for o in open.borrow_mut().iter_mut() {
                if self.id == 0 {
                    let mut all = BTreeMap::new();
                    self.collect(&mut all);
                    let own = std::sync::Arc::make_mut(&mut o.reads.paths);
                    for (path, seen) in all {
                        own.entry(path.clone()).or_insert_with(|| seen.clone());
                    }
                } else if o.merged.insert(self.id) {
                    o.reads.includes.push(self.clone());
                }
            }
        });
    }

    /// Every path this set holds, its own and its included sets', with the stamp it was first read with.
    fn collect<'a>(&'a self, into: &mut BTreeMap<&'a PathBuf, &'a Option<String>>) {
        self.each_set(&mut HashSet::new(), &mut |set| {
            for (path, seen) in set.paths.iter() {
                into.entry(path).or_insert(seen);
            }
            true
        });
    }

    /// Visits this set and every set it includes, each once (an included set is shared, so the sets form a graph, not
    /// a tree), until `visit` answers false; answers whether every visit answered true.
    fn each_set<'a>(&'a self, visited: &mut HashSet<u64>, visit: &mut impl FnMut(&'a ReadSet) -> bool) -> bool {
        if self.id != 0 && !visited.insert(self.id) {
            return true;
        }
        visit(self) && self.includes.iter().all(|included| included.each_set(visited, visit))
    }

    /// Every recorded path is in the state it was read in. Inside a recording that already merged this set it was
    /// verified when merged: what is built from it matches the stamps the recording keeps, which are checked the next
    /// time the recording's own result is reused. Inside an [`epoch`] a set proved current, and a path already stat-ed,
    /// are not checked again; a stale answer is never kept.
    pub fn is_current(&self) -> bool {
        OPEN.with(|open| {
            EPOCH.with(|epoch| {
                let open = open.borrow();
                let merged = open.last().map(|o| &o.merged);
                let mut state = epoch.borrow_mut();
                let EpochState { depth, verified, stamps, hashes } = &mut *state;
                let tracking = *depth > 0;
                let mut local = HashMap::new();
                let mut local_hashes = HashMap::new();
                let stamps = if tracking { stamps } else { &mut local };
                let hashes = if tracking { hashes } else { &mut local_hashes };
                let mut visited = HashSet::new();
                let ok = self.verify(&mut visited, &|id| merged.is_some_and(|m| m.contains(&id)) || verified.contains(&id), stamps, hashes);
                if ok && tracking {
                    verified.extend(visited);
                }
                ok
            })
        })
    }

    fn verify(&self, visited: &mut HashSet<u64>, skip: &dyn Fn(u64) -> bool, stamps: &mut HashMap<PathBuf, Option<String>>, hashes: &mut HashMap<PathBuf, Option<String>>) -> bool {
        if self.id != 0 && (skip(self.id) || !visited.insert(self.id)) {
            return true;
        }
        let own = self.paths.iter().all(|(path, seen)| {
            is_immutable(path) || {
                if !stamps.contains_key(path) {
                    stamps.insert(path.clone(), stamp(path));
                }
                state_matches_with(seen, &stamps[path], &mut || hashes.entry(path.clone()).or_insert_with(|| content_hash(path)).clone())
            }
        });
        own && self.includes.iter().all(|included| included.verify(visited, skip, stamps, hashes))
    }

    /// Whether this set read `path` and it is still in the state it was read in; `false` for a path the set never read.
    pub fn path_is_current(&self, path: &Path) -> bool {
        let mut recorded = None;
        self.each_set(&mut HashSet::new(), &mut |set| {
            recorded = set.paths.get(path);
            recorded.is_none()
        });
        recorded.is_some_and(|seen| is_immutable(path) || state_matches(path, seen, &stamp(path)))
    }

    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        let mut all = BTreeMap::new();
        self.collect(&mut all);
        all.into_keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::{from_json_str, from_json_value};

    #[test]
    fn a_read_is_current_until_the_file_changes_or_a_missing_one_appears() {
        let dir = tempfile::tempdir().unwrap();
        let (present, absent) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&present, "one").unwrap();
        begin();
        read_to_string(&present).unwrap();
        note(&absent);
        let reads = end();
        assert!(reads.is_current());
        std::fs::write(&absent, "now here").unwrap();
        assert!(!reads.is_current(), "a path that did not exist and now does");
        std::fs::remove_file(&absent).unwrap();
        assert!(reads.is_current());
        std::fs::write(&present, "changed").unwrap();
        assert!(!reads.is_current());
    }

    #[test]
    fn a_file_rewritten_with_the_same_content_reads_current_and_an_edit_of_the_same_size_reads_changed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        begin();
        read_to_string(&file).unwrap();
        let reads = end();
        std::fs::write(&file, "one").unwrap();
        assert!(reads.is_current(), "same content under a new stamp (a restored or copied tree) is the same input");
        assert!(reads.path_is_current(&file));
        std::fs::write(&file, "two").unwrap();
        assert!(!reads.is_current(), "control: the same size with other content is changed");
        assert!(!reads.path_is_current(&file));
    }

    #[test]
    fn edge_a_set_stored_with_a_stamp_only_record_still_compares_the_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let written = serde_json::json!({ file.to_string_lossy(): stamp(&file) });
        let old: ReadSet = from_json_value(&written).unwrap();
        assert!(old.is_current());
        std::fs::write(&file, "one").unwrap();
        assert!(!old.is_current(), "a record with no content hash cannot be matched by content");
    }

    #[test]
    fn a_replayed_set_lands_in_the_open_recording() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        begin();
        read_to_string(&file).unwrap();
        let inner = end();
        begin();
        inner.replay();
        let outer = end();
        assert!(outer.paths().any(|p| p == &file));
        std::fs::write(&file, "yy").unwrap();
        assert!(!outer.is_current());
    }

    #[test]
    fn nothing_is_recorded_outside_a_recording() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        read_to_string(&file).unwrap();
        begin();
        assert_eq!(end().paths().count(), 0);
    }

    #[test]
    fn inside_a_recording_a_set_it_merged_counts_as_current_and_the_recording_keeps_the_first_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        begin();
        read_to_string(&file).unwrap();
        let inner = end();
        begin();
        assert!(inner.is_current());
        inner.replay();
        std::fs::write(&file, "changed").unwrap();
        assert!(inner.is_current(), "verified once for this recording: what is built from it matches the stamp the recording keeps");
        let outer = end();
        assert!(!outer.is_current(), "the recording kept the first stamp, so its result is seen as stale next time");
        assert!(!inner.is_current(), "control: outside the recording the change is seen");
    }

    #[test]
    fn a_set_replayed_again_into_the_same_recording_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "y").unwrap();
        begin();
        read_to_string(&a).unwrap();
        let inner = end();
        begin();
        inner.replay();
        read_to_string(&b).unwrap();
        inner.replay();
        let outer = end();
        assert_eq!(outer.paths().count(), 2);
    }

    #[test]
    fn edge_a_set_read_back_from_disk_keeps_its_paths_and_stamps_and_merges_as_any_other() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        begin();
        read_to_string(&file).unwrap();
        let written = serde_json::to_string(&end()).unwrap();
        assert!(written.starts_with('{') && written.contains("a.txt"), "the stored form is the path map alone: {written}");
        let read_back: ReadSet = from_json_str(&written).unwrap();
        assert!(read_back.is_current());
        begin();
        read_back.replay();
        assert_eq!(end().paths().count(), 1);
    }

    #[test]
    fn a_set_replayed_into_many_recordings_is_shared_by_them_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        begin();
        note(&file);
        let shared = end();
        let recorded: Vec<ReadSet> = (0..3)
            .map(|_| {
                begin();
                shared.replay();
                end()
            })
            .collect();
        for reads in &recorded {
            assert!(reads.paths.is_empty(), "the recording copied no path");
            assert!(std::sync::Arc::ptr_eq(&reads.includes[0].paths, &shared.paths));
            assert_eq!(reads.paths().collect::<Vec<_>>(), vec![&file]);
        }
        std::fs::write(&file, "two").unwrap();
        assert!(recorded.iter().all(|reads| !reads.is_current()), "a change under a shared set makes each recording stale");
    }

    fn diamonds_over(file: &Path, depth: usize) -> ReadSet {
        begin();
        note(file);
        let mut top = end();
        for _ in 0..depth {
            let sides: Vec<ReadSet> = (0..2)
                .map(|_| {
                    begin();
                    top.replay();
                    end()
                })
                .collect();
            begin();
            sides.iter().for_each(ReadSet::replay);
            top = end();
        }
        top
    }

    #[test]
    fn a_set_shared_through_many_paths_is_checked_once_and_each_path_stamped_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let reads = diamonds_over(&file, 16);
        let before = STAMPS.with(std::cell::Cell::get);
        assert!(reads.is_current());
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 1, "one path, one stat, however many ways it is included");
        assert_eq!(reads.paths().collect::<Vec<_>>(), vec![&file]);
        std::fs::write(&file, "two!").unwrap();
        assert!(!reads.is_current(), "control: a change under the shared set is still seen");
    }

    #[test]
    fn edge_two_sets_recording_one_path_with_different_stamps_are_each_compared_to_its_one_current_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        begin();
        note(&file);
        let old = end();
        std::fs::write(&file, "two!").unwrap();
        begin();
        note(&file);
        let new = end();
        begin();
        new.replay();
        old.replay();
        let both = end();
        assert!(new.is_current());
        assert!(!both.is_current(), "the older stamp no longer matches, even though the newer one does");
    }

    #[test]
    fn control_a_recording_with_a_shared_set_writes_the_same_flat_form() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "one").unwrap();
        begin();
        note(&a);
        let shared = end();
        begin();
        shared.replay();
        note(&b);
        let reads = end();
        let written = serde_json::to_value(&reads).unwrap();
        assert_eq!(written.as_object().unwrap().len(), 2, "{written}");
        let back: ReadSet = from_json_value(&written).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), written);
        assert!(back.is_current());
    }

    #[test]
    fn a_changed_file_under_an_immutable_root_reads_current_with_no_stat_and_a_control_outside_it_reads_changed() {
        let dir = tempfile::tempdir().unwrap();
        let (frozen, live) = (dir.path().join("frozen"), dir.path().join("live"));
        std::fs::create_dir_all(&frozen).unwrap();
        std::fs::create_dir_all(&live).unwrap();
        let (inside, outside) = (frozen.join("a.txt"), live.join("b.txt"));
        std::fs::write(&inside, "one").unwrap();
        std::fs::write(&outside, "one").unwrap();
        assert!(declare_immutable_roots(vec![frozen.clone()]).is_ok());
        let before_notes = STAMPS.with(std::cell::Cell::get);
        begin();
        note(&inside);
        let under_root = end();
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before_notes, 0, "noting a path under an immutable root takes no stat");
        assert!(is_immutable(&inside) && !is_immutable(&outside));
        begin();
        note(&outside);
        let control = end();
        std::fs::write(&inside, "changed!").unwrap();
        std::fs::write(&outside, "changed!").unwrap();
        let before = STAMPS.with(std::cell::Cell::get);
        assert!(under_root.is_current());
        assert!(under_root.path_is_current(&inside));
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 0, "a path under an immutable root is not stat'ed");
        assert!(!control.is_current(), "control: a path outside the root is re-stat'ed and seen changed");
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 1);
        assert!(declare_immutable_roots(vec![live]).is_err(), "the roots are declared once");
    }

    #[test]
    fn an_epoch_stats_a_path_once_across_is_current_calls() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        begin();
        read_to_string(&file).unwrap();
        let a = end();
        begin();
        read_to_string(&file).unwrap();
        let b = end();
        let before = STAMPS.with(std::cell::Cell::get);
        assert!(a.is_current() && a.is_current());
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 2, "control: with no epoch each call stats");
        let before = STAMPS.with(std::cell::Cell::get);
        let _e = epoch();
        assert!(a.is_current() && b.is_current() && a.is_current());
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 1, "one path, one stat in the epoch");
    }

    #[test]
    fn an_epoch_hashes_a_touched_file_once_across_many_sets() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let sets: Vec<ReadSet> = (0..5)
            .map(|_| {
                begin();
                read_to_string(&file).unwrap();
                end()
            })
            .collect();
        std::fs::write(&file, "one").unwrap();
        let before = STAMPS.with(std::cell::Cell::get);
        let _e = epoch();
        assert!(sets.iter().all(ReadSet::is_current), "same content reads current after a rewrite");
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 1, "five loads of one file stat it once in the epoch");
    }

    #[test]
    fn an_epoch_never_memoizes_a_stale_answer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        begin();
        read_to_string(&file).unwrap();
        let reads = end();
        std::fs::write(&file, "two!").unwrap();
        let _e = epoch();
        assert!(!reads.is_current());
        assert!(!reads.is_current(), "a false answer is evaluated again, never kept as current");
    }

    #[test]
    fn epoch_ends_with_its_guard_and_an_edit_between_epochs_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        begin();
        read_to_string(&file).unwrap();
        let reads = end();
        {
            let _outer = epoch();
            {
                let _inner = epoch();
                assert!(reads.is_current());
            }
            std::fs::write(&file, "two!").unwrap();
            assert!(reads.is_current(), "inside the epoch the first stat stands, and the nested guard did not end it");
        }
        assert!(!reads.is_current(), "after the guard drops the edit is seen");
        {
            let _next = epoch();
            assert!(!reads.is_current(), "control: a new epoch re-stats");
        }
    }
}
