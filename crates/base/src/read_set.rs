//! The files a piece of work read, each with its state at the read, and the behavior names it looked up, each with the
//! file it led to, so a result built from them is reused only while all of them still hold.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::path::{Path, PathBuf};

use crate::behavior_packages::{current_listing, DiscoverError, RegistryListing, RegistrySource};

/// The files read by one recording, by path, with the stamp each had when first read (`None`: the path did not exist).
/// A set a recording produced carries an identity (never stored), so a recording merges and verifies it once, and holds
/// it by reference (`includes`) rather than copying its paths: a directory listing many results replay is held once.
/// It is written as one flat map of every path it holds.
#[derive(Debug, Default, Clone)]
pub struct ReadSet {
    paths: std::sync::Arc<BTreeMap<PathBuf, Option<String>>>,
    names: std::sync::Arc<BTreeMap<LookedUp, Option<PathBuf>>>,
    includes: Vec<ReadSet>,
    /// What this work asked that no recorded state covers (a process run, a network answer): its result is never reused.
    unrepeatable: Option<std::sync::Arc<str>>,
    id: u64,
}

/// A behavior name looked up in one registry folder. The result rests on the file the name led to (or on there being
/// none), never on the folders: a behavior nobody looked up changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct LookedUp {
    pub(crate) root: PathBuf,
    pub(crate) extension: String,
    pub(crate) name: String,
}

/// A read set as it is stored.
#[derive(serde::Serialize, serde::Deserialize)]
struct Stored {
    paths: BTreeMap<PathBuf, Option<String>>,
    names: Vec<(LookedUp, Option<PathBuf>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unrepeatable: Option<String>,
}

impl serde::Serialize for ReadSet {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (mut paths, mut names) = (BTreeMap::new(), BTreeMap::new());
        self.collect(&mut paths);
        self.collect_names(&mut names);
        Stored {
            paths: paths.into_iter().map(|(path, seen)| (path.clone(), seen.clone())).collect(),
            names: names.into_iter().map(|(name, found)| (name.clone(), found.clone())).collect(),
            unrepeatable: self.unrepeatable().map(str::to_string),
        }
        .serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for ReadSet {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Stored { paths, names, unrepeatable } = Stored::deserialize(deserializer)?;
        Ok(ReadSet { paths: std::sync::Arc::new(paths), names: std::sync::Arc::new(names.into_iter().collect()), includes: Vec::new(), unrepeatable: unrepeatable.map(Into::into), id: 0 })
    }
}

/// One open recording: what it read, and the identities of the sets it has merged, each verified current when merged.
struct Open {
    reads: ReadSet,
    merged: HashSet<u64>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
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

#[derive(Default)]
struct EpochState {
    depth: usize,
    verified: HashSet<u64>,
    stamps: HashMap<PathBuf, Option<String>>,
    hashes: HashMap<PathBuf, Option<String>>,
    listings: Listings,
}

impl Open {
    /// Takes over what `reads` holds, the paths `counts` lets through with the state they were recorded in.
    fn take(&mut self, reads: &ReadSet, counts: impl Fn(&Path) -> bool) {
        if let Some(asked) = reads.unrepeatable() {
            self.reads.unrepeatable.get_or_insert_with(|| asked.into());
        }
        let mut all = BTreeMap::new();
        reads.collect(&mut all);
        let own = std::sync::Arc::make_mut(&mut self.reads.paths);
        for (path, seen) in all.into_iter().filter(|(path, _)| counts(path)) {
            own.entry(path.clone()).or_insert_with(|| seen.clone());
        }
        let mut looked_up = BTreeMap::new();
        reads.collect_names(&mut looked_up);
        let own = std::sync::Arc::make_mut(&mut self.reads.names);
        for (name, found) in looked_up {
            own.entry(name.clone()).or_insert_with(|| found.clone());
        }
    }
}

/// Each registry folder's listing, by root and extension.
type Listings = HashMap<(PathBuf, String), std::sync::Arc<RegistryListing>>;

/// What one resolve, validate or request records: the open recordings (nested, innermost last) and the epoch that
/// caches stats. One value per piece of work, handed down to every reader; two recorders never see each other's reads. A clone is another
/// handle on the same recording, for the readers of one piece of work on one thread of control.
#[derive(Clone, Default)]
pub struct ReadRecorder {
    state: std::sync::Arc<Mutex<RecorderState>>,
}

impl std::fmt::Debug for ReadRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadRecorder").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct RecorderState {
    open: Vec<Open>,
    epoch: EpochState,
}

/// Guard of one resolve, validate or request on a recorder: while any guard is alive, [`ReadRecorder::is_current`] stats a
/// path once and skips a set it already proved current. Nested guards share the outermost epoch; it ends when the last drops.
pub struct Epoch<'a>(&'a ReadRecorder);

impl Drop for Epoch<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        let e = &mut state.epoch;
        e.depth -= 1;
        if e.depth == 0 {
            e.verified.clear();
            e.stamps.clear();
            e.hashes.clear();
            e.listings.clear();
        }
    }
}

#[cfg(test)]
thread_local! {
    static STAMPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The state of the file or directory at `path`: size, modification and change time, inode. A write, rename or
/// replacement changes it; `None` when nothing exists there. A link's state is its own and that of the
/// file or folder it leads to: what is read through it is the target.
pub fn stamp(path: &Path) -> Option<String> {
    #[cfg(test)]
    STAMPS.with(|n| n.set(n.get() + 1));
    let meta = std::fs::symlink_metadata(path).ok()?;
    let own = stamp_of(&meta)?;
    if !meta.file_type().is_symlink() {
        return Some(own);
    }
    match std::fs::metadata(path) {
        Ok(target) => Some(format!("{own} > {}", stamp_of(&target)?)),
        Err(_) => Some(own),
    }
}

fn stamp_of(meta: &std::fs::Metadata) -> Option<String> {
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

impl ReadRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RecorderState> {
        self.state.lock().expect("read recorder poisoned")
    }

    /// Opens (or joins) the epoch of this recorder. A change made after a path's first stat reads as unchanged until the
    /// epoch ends, as in a recording, which keeps the first stamp. Hold it per request, never across a long-lived loop.
    pub fn epoch(&self) -> Epoch<'_> {
        self.lock().epoch.depth += 1;
        Epoch(self)
    }

    /// Starts recording every read made on this recorder until the matching [`end`](Self::end).
    pub fn begin(&self) {
        self.lock().open.push(Open { reads: ReadSet::default(), merged: HashSet::new() });
    }

    /// The reads since the matching [`begin`](Self::begin).
    pub fn end(&self) -> ReadSet {
        let popped = self.lock().open.pop();
        let mut reads = popped.map(|o| o.reads).unwrap_or_default();
        reads.id = next_id();
        reads
    }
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

/// The SHA-256 of the regular file at `path`; `None` for a directory, a missing path, an unreadable file, or a link: the
/// same bytes behind a link that now leads elsewhere have other neighbours.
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

impl ReadRecorder {
    /// Counts `path` (a file, a directory listed, or a path whose absence decided something) as read, stamped now.
    pub fn note(&self, path: &Path) {
        let mut state = self.lock();
        let open = &mut state.open;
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
    }

    /// Counts every link on the way to `path` as read: what `path` names rests on where each leads.
    pub fn note_links(&self, path: &Path) {
        if self.lock().open.is_empty() {
            return;
        }
        path.ancestors().filter(|on| on.is_symlink()).for_each(|link| self.note(link));
    }

    /// The listing of `source`: inside an [`epoch`](Self::epoch) the one it began with, so a library that changes under a
    /// piece of work is not walked again at each lookup. A lookup in it is recorded ([`RegistryListing::find`]);
    /// a failure rests on the folders walked until then.
    pub(crate) fn listing(&self, source: &RegistrySource) -> Result<std::sync::Arc<RegistryListing>, DiscoverError> {
        let key = (source.root().to_path_buf(), source.extension().to_string());
        if let Some(held) = self.lock().epoch.listings.get(&key) {
            return Ok(std::sync::Arc::clone(held));
        }
        let listing = current_listing(&key.0, &key.1).map_err(|failed| {
            self.note_folders(&failed.folders);
            failed.error
        })?;
        let mut state = self.lock();
        if state.epoch.depth == 0 {
            return Ok(listing);
        }
        Ok(std::sync::Arc::clone(state.epoch.listings.entry(key).or_insert(listing)))
    }

    /// Counts `asked` as read with no state a later check could compare: what rests on this recording is never reused.
    pub fn note_unrepeatable(&self, asked: &str) {
        for o in self.lock().open.iter_mut() {
            o.reads.unrepeatable.get_or_insert_with(|| asked.into());
        }
    }

    /// Counts the lookup of `name`, which led to `found`, as read.
    pub(crate) fn note_name(&self, name: &LookedUp, found: Option<&PathBuf>) {
        for o in self.lock().open.iter_mut() {
            if !o.reads.names.contains_key(name) {
                std::sync::Arc::make_mut(&mut o.reads.names).insert(name.clone(), found.cloned());
            }
        }
    }

    /// Counts each of `folders` as read, in the state it was listed in.
    pub(crate) fn note_folders(&self, folders: &[(PathBuf, Option<String>)]) {
        for o in self.lock().open.iter_mut() {
            let own = std::sync::Arc::make_mut(&mut o.reads.paths);
            for (path, seen) in folders {
                own.entry(path.clone()).or_insert_with(|| seen.clone());
            }
        }
    }

    /// `std::fs::read_to_string`, recorded: the path is stamped before the read, so a change in between reads as changed.
    pub fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        self.note(path);
        std::fs::read_to_string(path)
    }

    /// [`replay`](Self::replay) without what lies under `folder`: a scratch copy that is gone when the work ends.
    pub fn replay_outside(&self, reads: &ReadSet, folder: &Path) {
        for o in self.lock().open.iter_mut() {
            o.take(reads, |path| !path.starts_with(folder));
        }
    }

    /// Counts every path of `reads` as read by the open recordings, with the state it was recorded in. A recording that
    /// already merged this set takes nothing again.
    pub fn replay(&self, reads: &ReadSet) {
        for o in self.lock().open.iter_mut() {
            if reads.id == 0 {
                o.take(reads, |_| true);
            } else if o.merged.insert(reads.id) {
                o.reads.includes.push(reads.clone());
            }
        }
    }

    /// Every recorded path of `reads` is in the state it was read in. Inside a recording that already merged this set it
    /// was verified when merged: what is built from it matches the stamps the recording keeps, which are checked the
    /// next time the recording's own result is reused. Inside an [`epoch`](Self::epoch) a set proved current, and a path
    /// already stat-ed, are not checked again; a stale answer is never kept.
    pub fn is_current(&self, reads: &ReadSet) -> bool {
        let mut state = self.lock();
        let RecorderState { open, epoch } = &mut *state;
        let merged = open.last().map(|o| &o.merged);
        let EpochState { depth, verified, stamps, hashes, listings } = epoch;
        let tracking = *depth > 0;
        let mut local = HashMap::new();
        let (mut local_hashes, mut local_listings) = (HashMap::new(), HashMap::new());
        let stamps = if tracking { stamps } else { &mut local };
        let hashes = if tracking { hashes } else { &mut local_hashes };
        let listings = if tracking { listings } else { &mut local_listings };
        let mut visited = HashSet::new();
        let ok = reads.verify(&mut visited, &|id| merged.is_some_and(|m| m.contains(&id)) || verified.contains(&id), stamps, hashes, listings);
        if ok && tracking {
            verified.extend(visited);
        }
        ok
    }
}

impl ReadSet {
    /// Every path this set holds, its own and its included sets', with the stamp it was first read with.
    fn collect<'a>(&'a self, into: &mut BTreeMap<&'a PathBuf, &'a Option<String>>) {
        self.each_set(&mut HashSet::new(), &mut |set| {
            for (path, seen) in set.paths.iter() {
                into.entry(path).or_insert(seen);
            }
            true
        });
    }

    /// Every name this set holds, its own and its included sets', with the file it first led to.
    fn collect_names<'a>(&'a self, into: &mut BTreeMap<&'a LookedUp, &'a Option<PathBuf>>) {
        self.each_set(&mut HashSet::new(), &mut |set| {
            for (name, found) in set.names.iter() {
                into.entry(name).or_insert(found);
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

    fn verify(&self, visited: &mut HashSet<u64>, skip: &dyn Fn(u64) -> bool, stamps: &mut HashMap<PathBuf, Option<String>>, hashes: &mut HashMap<PathBuf, Option<String>>, listings: &mut Listings) -> bool {
        if self.id != 0 && (skip(self.id) || !visited.insert(self.id)) {
            return true;
        }
        let own = self.unrepeatable.is_none() && self.paths.iter().all(|(path, seen)| {
            is_immutable(path) || {
                if !stamps.contains_key(path) {
                    stamps.insert(path.clone(), stamp(path));
                }
                state_matches_with(seen, &stamps[path], &mut || hashes.entry(path.clone()).or_insert_with(|| content_hash(path)).clone())
            }
        });
        own && self.names.iter().all(|(name, found)| {
            let key = (name.root.clone(), name.extension.clone());
            if !listings.contains_key(&key) {
                let Ok(listing) = current_listing(&key.0, &key.1) else { return false };
                listings.insert(key.clone(), listing);
            }
            listings[&key].leads_to(&name.name) == found.as_ref()
        }) && self.includes.iter().all(|included| included.verify(visited, skip, stamps, hashes, listings))
    }

    /// The first thing asked that no recorded state covers, in this set or one it includes; `None` when every read can be checked.
    pub fn unrepeatable(&self) -> Option<&str> {
        let mut asked = None;
        self.each_set(&mut HashSet::new(), &mut |set| {
            asked = set.unrepeatable.as_deref();
            asked.is_none()
        });
        asked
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
    fn a_set_identity_comes_from_one_counter_whatever_the_thread() {
        let first = next_id();
        let second = std::thread::spawn(next_id).join().unwrap();
        let third = next_id();
        assert!(second > first && third > second, "one counter orders ids across threads");
    }

    #[test]
    fn two_recorders_on_one_thread_never_see_each_others_reads_and_a_clone_shares_its_recording() {
        let dir = tempfile::tempdir().unwrap();
        let (a_file, b_file) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a_file, "x").unwrap();
        std::fs::write(&b_file, "y").unwrap();
        let (a, b) = (ReadRecorder::new(), ReadRecorder::new());
        a.begin();
        b.begin();
        a.note(&a_file);
        b.note(&b_file);
        let (a_reads, b_reads) = (a.end(), b.end());
        assert_eq!(a_reads.paths().collect::<Vec<_>>(), vec![&a_file]);
        assert_eq!(b_reads.paths().collect::<Vec<_>>(), vec![&b_file]);
        let shared = a.clone();
        a.begin();
        shared.note(&b_file);
        assert_eq!(a.end().paths().collect::<Vec<_>>(), vec![&b_file], "control: a clone is the same recording");
    }

    #[test]
    fn a_read_is_current_until_the_file_changes_or_a_missing_one_appears() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let (present, absent) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&present, "one").unwrap();
        rec.begin();
        rec.read_to_string(&present).unwrap();
        rec.note(&absent);
        let reads = rec.end();
        assert!(rec.is_current(&reads));
        std::fs::write(&absent, "now here").unwrap();
        assert!(!rec.is_current(&reads), "a path that did not exist and now does");
        std::fs::remove_file(&absent).unwrap();
        assert!(rec.is_current(&reads));
        std::fs::write(&present, "changed").unwrap();
        assert!(!rec.is_current(&reads));
    }

    #[test]
    fn a_set_holding_something_no_state_covers_is_never_current_and_says_so_wherever_it_goes() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        rec.begin();
        rec.note(&file);
        rec.note_unrepeatable("os/spawn");
        let reads = rec.end();
        assert_eq!(reads.unrepeatable(), Some("os/spawn"));
        assert!(!rec.is_current(&reads), "no file changed, and the set is still not reusable");
        let stored: ReadSet = from_json_str(&serde_json::to_string(&reads).unwrap()).unwrap();
        for set in [&reads, &stored] {
            rec.begin();
            rec.replay(set);
            let outer = rec.end();
            assert_eq!(outer.unrepeatable(), Some("os/spawn"), "what includes it rests on it too");
            assert!(!ReadRecorder::new().is_current(&outer));
        }
        rec.begin();
        rec.note(&file);
        let plain = rec.end();
        assert!(plain.unrepeatable().is_none() && rec.is_current(&plain), "control: a set of files alone is reusable");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_listed_through_a_link_is_changed_when_a_file_is_added_to_it() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let (folder, link) = (dir.path().join("packs"), dir.path().join("link"));
        std::fs::create_dir(&folder).unwrap();
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        rec.begin();
        rec.note(&link);
        let reads = rec.end();
        assert!(rec.is_current(&reads), "control: nothing changed");
        std::fs::write(folder.join("new.json"), "{}").unwrap();
        assert!(!rec.is_current(&reads), "the link is the same and the folder it leads to is not");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_read_through_a_link_is_changed_when_the_file_is() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let (file, link) = (dir.path().join("a.txt"), dir.path().join("link.txt"));
        std::fs::write(&file, "one").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        rec.begin();
        rec.read_to_string(&link).unwrap();
        let reads = rec.end();
        assert!(rec.is_current(&reads), "control: nothing changed");
        std::fs::write(&file, "two").unwrap();
        assert!(!rec.is_current(&reads), "the link is the same and the file it leads to is not");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_leads_elsewhere_is_changed_though_the_bytes_behind_it_are_the_same() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        for folder in ["one", "two"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
            std::fs::write(dir.path().join(folder).join("main.txt"), "same").unwrap();
        }
        let (file, folder) = (dir.path().join("main.txt"), dir.path().join("current"));
        std::os::unix::fs::symlink(dir.path().join("one/main.txt"), &file).unwrap();
        std::os::unix::fs::symlink(dir.path().join("one"), &folder).unwrap();
        rec.begin();
        rec.note(&file);
        let by_file = rec.end();
        rec.begin();
        rec.note_links(&folder.join("main.txt"));
        let by_folder = rec.end();
        assert!(rec.is_current(&by_file) && rec.is_current(&by_folder), "control: nothing changed");
        for (link, to) in [(&file, "two/main.txt"), (&folder, "two")] {
            std::fs::remove_file(link).unwrap();
            std::os::unix::fs::symlink(dir.path().join(to), link).unwrap();
        }
        assert!(!rec.is_current(&by_file), "the file's own link leads to another folder");
        assert!(!rec.is_current(&by_folder), "a link on the way to the file leads to another folder");
    }

    #[test]
    fn a_file_rewritten_with_the_same_content_reads_current_and_an_edit_of_the_same_size_reads_changed() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        rec.begin();
        rec.read_to_string(&file).unwrap();
        let reads = rec.end();
        std::fs::write(&file, "one").unwrap();
        assert!(rec.is_current(&reads), "same content under a new stamp (a restored or copied tree) is the same input");
        assert!(reads.path_is_current(&file));
        std::fs::write(&file, "two").unwrap();
        assert!(!rec.is_current(&reads), "control: the same size with other content is changed");
        assert!(!reads.path_is_current(&file));
    }

    #[test]
    fn edge_a_set_stored_with_a_stamp_only_record_still_compares_the_stamp() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let written = serde_json::json!({ "paths": { file.to_string_lossy(): stamp(&file) }, "names": [] });
        let old: ReadSet = from_json_value(&written).unwrap();
        assert!(rec.is_current(&old));
        std::fs::write(&file, "one").unwrap();
        assert!(!rec.is_current(&old), "a record with no content hash cannot be matched by content");
    }

    #[test]
    fn a_replayed_set_lands_in_the_open_recording() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        rec.begin();
        rec.read_to_string(&file).unwrap();
        let inner = rec.end();
        rec.begin();
        rec.replay(&inner);
        let outer = rec.end();
        assert!(outer.paths().any(|p| p == &file));
        std::fs::write(&file, "yy").unwrap();
        assert!(!rec.is_current(&outer));
    }

    #[test]
    fn nothing_is_recorded_outside_a_recording() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        rec.read_to_string(&file).unwrap();
        rec.begin();
        assert_eq!(rec.end().paths().count(), 0);
    }

    #[test]
    fn inside_a_recording_a_set_it_merged_counts_as_current_and_the_recording_keeps_the_first_stamp() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        rec.begin();
        rec.read_to_string(&file).unwrap();
        let inner = rec.end();
        rec.begin();
        assert!(rec.is_current(&inner));
        rec.replay(&inner);
        std::fs::write(&file, "changed").unwrap();
        assert!(rec.is_current(&inner), "verified once for this recording: what is built from it matches the stamp the recording keeps");
        let outer = rec.end();
        assert!(!rec.is_current(&outer), "the recording kept the first stamp, so its result is seen as stale next time");
        assert!(!rec.is_current(&inner), "control: outside the recording the change is seen");
    }

    #[test]
    fn a_set_replayed_again_into_the_same_recording_changes_nothing() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "y").unwrap();
        rec.begin();
        rec.read_to_string(&a).unwrap();
        let inner = rec.end();
        rec.begin();
        rec.replay(&inner);
        rec.read_to_string(&b).unwrap();
        rec.replay(&inner);
        let outer = rec.end();
        assert_eq!(outer.paths().count(), 2);
    }

    #[test]
    fn edge_a_set_read_back_from_disk_keeps_its_paths_and_stamps_and_merges_as_any_other() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        rec.begin();
        rec.read_to_string(&file).unwrap();
        let written = serde_json::to_string(&rec.end()).unwrap();
        assert!(written.starts_with('{') && written.contains("a.txt"), "the stored form is the path map alone: {written}");
        let read_back: ReadSet = from_json_str(&written).unwrap();
        assert!(rec.is_current(&read_back));
        rec.begin();
        rec.replay(&read_back);
        assert_eq!(rec.end().paths().count(), 1);
    }

    #[test]
    fn a_set_replayed_into_many_recordings_is_shared_by_them_not_copied() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        rec.begin();
        rec.note(&file);
        let shared = rec.end();
        let recorded: Vec<ReadSet> = (0..3)
            .map(|_| {
                rec.begin();
                rec.replay(&shared);
                rec.end()
            })
            .collect();
        for reads in &recorded {
            assert!(reads.paths.is_empty(), "the recording copied no path");
            assert!(std::sync::Arc::ptr_eq(&reads.includes[0].paths, &shared.paths));
            assert_eq!(reads.paths().collect::<Vec<_>>(), vec![&file]);
        }
        std::fs::write(&file, "two").unwrap();
        assert!(recorded.iter().all(|reads| !rec.is_current(reads)), "a change under a shared set makes each recording stale");
    }

    fn diamonds_over(rec: &ReadRecorder, file: &Path, depth: usize) -> ReadSet {
        rec.begin();
        rec.note(file);
        let mut top = rec.end();
        for _ in 0..depth {
            let sides: Vec<ReadSet> = (0..2)
                .map(|_| {
                    rec.begin();
                    rec.replay(&top);
                    rec.end()
                })
                .collect();
            rec.begin();
            sides.iter().for_each(|side| rec.replay(side));
            top = rec.end();
        }
        top
    }

    #[test]
    fn a_set_shared_through_many_paths_is_checked_once_and_each_path_stamped_once() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let reads = diamonds_over(&rec, &file, 16);
        let before = STAMPS.with(std::cell::Cell::get);
        assert!(rec.is_current(&reads));
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 1, "one path, one stat, however many ways it is included");
        assert_eq!(reads.paths().collect::<Vec<_>>(), vec![&file]);
        std::fs::write(&file, "two!").unwrap();
        assert!(!rec.is_current(&reads), "control: a change under the shared set is still seen");
    }

    #[test]
    fn edge_two_sets_recording_one_path_with_different_stamps_are_each_compared_to_its_one_current_stamp() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        rec.begin();
        rec.note(&file);
        let old = rec.end();
        std::fs::write(&file, "two!").unwrap();
        rec.begin();
        rec.note(&file);
        let new = rec.end();
        rec.begin();
        rec.replay(&new);
        rec.replay(&old);
        let both = rec.end();
        assert!(rec.is_current(&new));
        assert!(!rec.is_current(&both), "the older stamp no longer matches, even though the newer one does");
    }

    #[test]
    fn control_a_recording_with_a_shared_set_writes_the_same_flat_form() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "one").unwrap();
        rec.begin();
        rec.note(&a);
        let shared = rec.end();
        rec.begin();
        rec.replay(&shared);
        rec.note(&b);
        let reads = rec.end();
        let written = serde_json::to_value(&reads).unwrap();
        assert_eq!(written.as_object().unwrap().len(), 2, "{written}");
        let back: ReadSet = from_json_value(&written).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), written);
        assert!(rec.is_current(&back));
    }

    #[test]
    fn a_changed_file_under_an_immutable_root_reads_current_with_no_stat_and_a_control_outside_it_reads_changed() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let (frozen, live) = (dir.path().join("frozen"), dir.path().join("live"));
        std::fs::create_dir_all(&frozen).unwrap();
        std::fs::create_dir_all(&live).unwrap();
        let (inside, outside) = (frozen.join("a.txt"), live.join("b.txt"));
        std::fs::write(&inside, "one").unwrap();
        std::fs::write(&outside, "one").unwrap();
        assert!(declare_immutable_roots(vec![frozen.clone()]).is_ok());
        let before_notes = STAMPS.with(std::cell::Cell::get);
        rec.begin();
        rec.note(&inside);
        let under_root = rec.end();
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before_notes, 0, "noting a path under an immutable root takes no stat");
        assert!(is_immutable(&inside) && !is_immutable(&outside));
        rec.begin();
        rec.note(&outside);
        let control = rec.end();
        std::fs::write(&inside, "changed!").unwrap();
        std::fs::write(&outside, "changed!").unwrap();
        let before = STAMPS.with(std::cell::Cell::get);
        assert!(rec.is_current(&under_root));
        assert!(under_root.path_is_current(&inside));
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 0, "a path under an immutable root is not stat'ed");
        assert!(!rec.is_current(&control), "control: a path outside the root is re-stat'ed and seen changed");
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 1);
        assert!(declare_immutable_roots(vec![live]).is_err(), "the roots are declared once");
    }

    #[test]
    fn an_epoch_stats_a_path_once_across_is_current_calls() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        rec.begin();
        rec.read_to_string(&file).unwrap();
        let a = rec.end();
        rec.begin();
        rec.read_to_string(&file).unwrap();
        let b = rec.end();
        let before = STAMPS.with(std::cell::Cell::get);
        assert!(rec.is_current(&a) && rec.is_current(&a));
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 2, "control: with no epoch each call stats");
        let before = STAMPS.with(std::cell::Cell::get);
        let _e = rec.epoch();
        assert!(rec.is_current(&a) && rec.is_current(&b) && rec.is_current(&a));
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 1, "one path, one stat in the epoch");
    }

    #[test]
    fn an_epoch_hashes_a_touched_file_once_across_many_sets() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let sets: Vec<ReadSet> = (0..5)
            .map(|_| {
                rec.begin();
                rec.read_to_string(&file).unwrap();
                rec.end()
            })
            .collect();
        std::fs::write(&file, "one").unwrap();
        let before = STAMPS.with(std::cell::Cell::get);
        let _e = rec.epoch();
        assert!(sets.iter().all(|set| rec.is_current(set)), "same content reads current after a rewrite");
        assert_eq!(STAMPS.with(std::cell::Cell::get) - before, 1, "five loads of one file stat it once in the epoch");
    }

    #[test]
    fn an_epoch_never_memoizes_a_stale_answer() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        rec.begin();
        rec.read_to_string(&file).unwrap();
        let reads = rec.end();
        std::fs::write(&file, "two!").unwrap();
        let _e = rec.epoch();
        assert!(!rec.is_current(&reads));
        assert!(!rec.is_current(&reads), "a false answer is evaluated again, never kept as current");
    }

    #[test]
    fn epoch_ends_with_its_guard_and_an_edit_between_epochs_is_seen() {
        let rec = ReadRecorder::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        rec.begin();
        rec.read_to_string(&file).unwrap();
        let reads = rec.end();
        {
            let _outer = rec.epoch();
            {
                let _inner = rec.epoch();
                assert!(rec.is_current(&reads));
            }
            std::fs::write(&file, "two!").unwrap();
            assert!(rec.is_current(&reads), "inside the epoch the first stat stands, and the nested guard did not end it");
        }
        assert!(!rec.is_current(&reads), "after the guard drops the edit is seen");
        {
            let _next = rec.epoch();
            assert!(!rec.is_current(&reads), "control: a new epoch re-stats");
        }
    }
}
