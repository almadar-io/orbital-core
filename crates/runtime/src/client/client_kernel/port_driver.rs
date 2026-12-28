//! A typed host's side of a [`ClientPort`] (P-058 W19b-5): a native host whose bridge registers the program and sends
//! legs itself, and whose lazy programs are read where they stand. The port decides every page, mount and history step;
//! the driver only does the host's I/O, so the host paints what the port answers and keeps no navigation of its own.

use std::sync::Arc;

use orbital_core_base::json_value::from_json_str;
use orbital_core_base::sync::Mutex;

use orbital_core_base::schema::types::OrbitalSchema;

use std::prelude::v1::*;

use super::{ClientIn, ClientOut, ClientPort, LazyAnswer, LegAnswer};
use crate::client::bridge::{HostTopology, ServerBridge};
use crate::client::http::{BridgeError, FeedEvent, HostFeed};
use crate::effects::frame_delta::FrameIdentity;
use crate::effects::response::{EventRequest, EventResponse};

/// Where a host keeps what the port asks it to keep across a restart ([`ClientOut::KeepIdentity`],
/// [`ClientOut::KeepLocale`]); the next start hands it back with [`ClientIn::Kept`]. A native app keeps trails only while
/// it runs (it has no reload), so they are not kept here.
pub trait PortKeeper: Send + Sync {
    /// What was kept, as the [`ClientIn::Kept`] a start posts first; nothing kept keeps nothing.
    fn kept(&self) -> ClientIn;
    fn keep_identity(&self, identity: Option<FrameIdentity>);
    fn keep_locale(&self, locale: Option<String>);
}

/// A [`PortKeeper`] in one JSON file that keeps the locale only: a host with no secure store keeps no identity, so the
/// viewer signs in again after a restart. An identity an older build wrote there is cleared when the file is opened.
pub struct FileKept {
    path: std::path::PathBuf,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct KeptFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<FrameIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    locale: Option<String>,
}

impl FileKept {
    pub fn at(path: impl Into<std::path::PathBuf>) -> Self {
        let kept = Self { path: path.into() };
        match kept.read_checked() {
            Ok(file) if file.identity.is_some() => kept.commit(|file| file.identity = None),
            Ok(_) => {}
            Err(reason) => kept.report_unwritten(&reason),
        }
        kept
    }

    /// The kept file, or why it could not be read; a file never written is nothing kept.
    fn read_checked(&self) -> Result<KeptFile, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => from_json_str(&text).map_err(|error| format!("{}: {error}", self.path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(KeptFile::default()),
            Err(error) => Err(format!("{}: {error}", self.path.display())),
        }
    }

    /// Change the kept file; one that cannot be read is left as it is.
    fn write(&self, change: impl FnOnce(&mut KeptFile)) -> Result<(), String> {
        let mut file = self.read_checked()?;
        change(&mut file);
        let failed = |error: std::io::Error| format!("{}: {error}", self.path.display());
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        let text = serde_json::to_string(&file).map_err(|error| format!("{}: {error}", self.path.display()))?;
        std::fs::write(&self.path, text).map_err(failed)
    }

    fn commit(&self, change: impl FnOnce(&mut KeptFile)) {
        if let Err(reason) = self.write(change) {
            self.report_unwritten(&reason);
        }
    }

    fn report_unwritten(&self, reason: &str) {
        tracing::error!(target: "almadar::client", path = %self.path.display(), %reason, "kept file not written");
    }
}

impl PortKeeper for FileKept {
    fn kept(&self) -> ClientIn {
        match self.read_checked() {
            Ok(file) => ClientIn::Kept { identity: None, locale: file.locale, trails: None, unread: None },
            Err(reason) => ClientIn::Kept { identity: None, locale: None, trails: None, unread: Some(reason) },
        }
    }

    fn keep_identity(&self, _identity: Option<FrameIdentity>) {}

    fn keep_locale(&self, locale: Option<String>) {
        self.commit(|file| file.locale = locale);
    }
}

/// What a run hands its host to do: the I/O that blocks, and what it paints.
#[derive(Debug)]
pub enum PortWork {
    /// Register the program with the bridge, off the thread that paints, then answer with [`PortDriver::registered`].
    Register,
    /// Send `leg` to `orbital` on the bridge, off the thread that paints, then answer with [`PortDriver::answer`].
    Leg { ask: u64, orbital: String, leg: Box<EventRequest> },
    /// Every other out, in order: pages, mounts, folds, trails, failures, the next wake.
    Out(Box<ClientOut>),
}

pub struct PortDriver {
    port: ClientPort,
    bridge: Option<Arc<dyn ServerBridge>>,
    schema: OrbitalSchema,
    lazy: Option<Arc<dyn crate::LazySource>>,
    halves: crate::config::ProgramHalves,
    scheduler: crate::config::HostScheduler,
    keeper: Option<Arc<dyn PortKeeper>>,
    feed: Mutex<FeedSlot>,
    /// The host's wake, held so a client started afresh tells it too.
    landed: Arc<crate::kernel::handle_slot::HandleSlot<dyn Fn() + Send + Sync>>,
    /// Who answers the client's `gpu/` asks; none: the kernel answers them `unsupported`.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    gpu: Option<(super::GpuAnswerers, super::gpu_worker::GpuWorker)>,
}

/// The open stream. No stream is drained or dropped while the slot is locked.
#[derive(Default)]
struct FeedSlot {
    open: Option<Box<dyn HostFeed>>,
    /// Counts opens and closes, so a stream taken out to drain goes back only if neither happened meanwhile.
    generation: u64,
}

impl PortDriver {
    /// A port over `schema` posting through `bridge` (none: a host with no server, whose legs are dropped), reading lazy
    /// programs through `lazy` (none: the program's lazy pages cannot open on this host, and say so).
    pub fn new(
        schema: OrbitalSchema,
        client_id: impl Into<String>,
        bridge: Option<Arc<dyn ServerBridge>>,
        lazy: Option<Arc<dyn crate::LazySource>>,
        scheduler: crate::config::HostScheduler,
    ) -> Result<Self, crate::kernel::EntryError> {
        Self::with_halves(schema, client_id, bridge, lazy, crate::config::ProgramHalves::Whole, scheduler)
    }

    /// [`Self::new`] on a host that states the program's halves (EXEC-TICK-3).
    pub fn with_halves(
        schema: OrbitalSchema,
        client_id: impl Into<String>,
        bridge: Option<Arc<dyn ServerBridge>>,
        lazy: Option<Arc<dyn crate::LazySource>>,
        halves: crate::config::ProgramHalves,
        scheduler: crate::config::HostScheduler,
    ) -> Result<Self, crate::kernel::EntryError> {
        Ok(Self { port: ClientPort::reading_lazy(schema.clone(), client_id, lazy.clone(), halves, scheduler)?, bridge, schema, lazy, halves, scheduler, keeper: None, feed: Mutex::default(), landed: Default::default(),
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            gpu: None,
        })
    }

    /// The one hook of a host that drives this port from its own loop: `told` is called on the answering thread when an
    /// answer lands for the client's kernel or the bridge's, and only wakes that loop, whose next [`Self::run`] drains.
    pub fn on_landed(&self, told: Arc<dyn Fn() + Send + Sync>) {
        self.port.kernel().embedded().on_landed(Arc::clone(&told));
        if let Some(bridge) = &self.bridge {
            bridge.on_landed(Arc::clone(&told));
        }
        self.landed.set(Some(told));
    }

    /// A new client of the same program on the same bridge, holding what this one's host kept and the credential it told:
    /// no row, state or answer of the last viewer's is in it (EXEC-IDENTITY-4).
    pub fn afresh(&self) -> Result<Self, crate::kernel::EntryError> {
        let mut next = Self::with_halves(self.schema.clone(), super::next_client_id(), self.bridge.clone(), self.lazy.clone(), self.halves, self.scheduler)?;
        if let Some(keeper) = &self.keeper {
            next.post(keeper.kept());
            next = next.keeping(Arc::clone(keeper));
        }
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some((answerers, _)) = &self.gpu {
            next = next.answering_gpu(Arc::clone(answerers));
        }
        if let Some(told) = self.landed.get() {
            next.on_landed(told);
        }
        if let Some(credential) = self.port.kernel().embedded().kernel().host_credential() {
            next.post(ClientIn::Credential { credential, subject: self.port.settled_subject() });
        }
        Ok(next)
    }

    /// Answer the client's `gpu/` asks through an answerer of its own (EXEC-GPU-1), off the thread that runs the port.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn answering_gpu(mut self, answerers: super::GpuAnswerers) -> Self {
        let worker = super::gpu_worker::GpuWorker::start(&self.port, answerers(), Arc::clone(&self.landed));
        self.gpu = Some((answerers, worker));
        self
    }

    /// Keep what the port asks to keep across a restart in `keeper`.
    pub fn keeping(mut self, keeper: Arc<dyn PortKeeper>) -> Self {
        self.keeper = Some(keeper);
        self
    }

    /// Whether this host can open a live stream: only then does it post [`ClientIn::Views`] with `feed`.
    pub fn feeds(&self) -> bool {
        self.bridge.is_some()
    }

    pub fn port(&self) -> &ClientPort {
        &self.port
    }

    pub fn bridge(&self) -> Option<Arc<dyn ServerBridge>> {
        self.bridge.clone()
    }

    pub fn post(&self, input: ClientIn) -> u64 {
        self.port.post(input)
    }

    /// The bridge's answer to [`PortWork::Register`].
    pub fn registered(&self, topology: Result<HostTopology, BridgeError>) {
        self.port.post_registered(topology);
    }

    /// The bridge's answer to [`PortWork::Leg`] `ask`.
    pub fn answer(&self, ask: u64, response: Result<EventResponse, BridgeError>) {
        self.port.post_read_answer(ask, response);
    }

    /// Register on `bridge`, as a host thread does for [`PortWork::Register`].
    pub fn register_on(bridge: &dyn ServerBridge, schema: &OrbitalSchema) -> Result<HostTopology, BridgeError> {
        bridge.register(schema)
    }

    pub fn schema(&self) -> &OrbitalSchema {
        &self.schema
    }

    /// Run what was posted at monotonic `now_ms` and hand back the host's work. A host with no bridge is answered here:
    /// its register says there is no host, and a lazy file it cannot read fails the navigation by name.
    pub fn run(&self, now_ms: u64) -> Vec<PortWork> {
        self.start(now_ms);
        self.rest(now_ms)
    }

    /// What earlier runs handed out and the host has not taken.
    pub(crate) fn rest(&self, now_ms: u64) -> Vec<PortWork> {
        std::iter::from_fn(|| self.take(now_ms)).collect()
    }

    /// [`Self::run`] up to the first I/O, for a host that does one at a time: the next request it takes names what this
    /// one's answer left open, so the server never holds it for a request this host has yet to send.
    pub fn run_to_io(&self, now_ms: u64) -> Vec<PortWork> {
        self.start(now_ms);
        let mut work = Vec::new();
        while let Some(item) = self.take(now_ms) {
            let io = !matches!(item, PortWork::Out(_));
            work.push(item);
            if io {
                break;
            }
        }
        work
    }

    fn start(&self, now_ms: u64) {
        if let Some(bridge) = &self.bridge {
            bridge.settle_landed();
        }
        self.post_feed();
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some((_, worker)) = &self.gpu {
            worker.settle(&self.port);
        }
        self.port.run(now_ms);
        self.feed_gpu();
    }

    /// What the last run asked of the device goes to it at once.
    fn feed_gpu(&self) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some((_, worker)) = &self.gpu {
            worker.feed(&self.port);
        }
    }

    /// The next thing the host must do; what is answered here is answered on the way.
    fn take(&self, now_ms: u64) -> Option<PortWork> {
        while let Some(out) = self.port.take() {
            match out {
                ClientOut::Register if self.bridge.is_none() => {
                    self.port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
                    self.port.run(now_ms);
                }
                ClientOut::Register => return Some(PortWork::Register),
                ClientOut::ReadLazy { ask, files } => {
                    let answers = files.iter().map(|_| LazyAnswer::Unreadable { message: "this host reads no lazy programs".to_string() }).collect();
                    self.port.post(ClientIn::LazyRead { ask, answers });
                    self.port.run(now_ms);
                }
                ClientOut::Post { ask, orbital, leg } => return Some(PortWork::Leg { ask, orbital, leg }),
                ClientOut::OpenFeed { since } => {
                    let client_id = self.port.kernel().embedded().client_id().to_string();
                    let opened = self.bridge.as_ref().and_then(|bridge| bridge.open_feed(&client_id, since.as_deref()));
                    let refused = opened.is_none();
                    self.replace_feed(opened);
                    if refused {
                        self.port.post(ClientIn::FeedClosed { refused: true });
                        self.port.run(now_ms);
                    }
                }
                ClientOut::CloseFeed => self.replace_feed(None),
                ClientOut::KeepIdentity { identity } => {
                    if let Some(keeper) = &self.keeper {
                        keeper.keep_identity(identity);
                    }
                }
                ClientOut::KeepLocale { locale } => {
                    if let Some(keeper) = &self.keeper {
                        keeper.keep_locale(locale);
                    }
                }
                ClientOut::KeepTrails { .. } => {}
                other => return Some(PortWork::Out(Box::new(other))),
            }
        }
        self.feed_gpu();
        None
    }

    fn replace_feed(&self, next: Option<Box<dyn HostFeed>>) {
        let previous = {
            let mut slot = self.feed.lock();
            slot.generation += 1;
            std::mem::replace(&mut slot.open, next)
        };
        drop(previous);
    }

    /// Post what the open stream carried since the last run, in arrival order. A stream that closed is dropped; the
    /// kernel decides whether and when to ask for it again.
    fn post_feed(&self) {
        let (taken, generation) = {
            let mut slot = self.feed.lock();
            (slot.open.take(), slot.generation)
        };
        let Some(feed) = taken else { return };
        let events = feed.drain();
        let closed = events.iter().any(|event| matches!(event, FeedEvent::Closed { .. }));
        let dropped = {
            let mut slot = self.feed.lock();
            if !closed && slot.generation == generation {
                slot.open = Some(feed);
                None
            } else {
                Some(feed)
            }
        };
        drop(dropped);
        for event in events {
            match event {
                FeedEvent::Opened => {
                    self.port.post(ClientIn::FeedOpened);
                }
                FeedEvent::Frame { id, data } => {
                    self.port.post(ClientIn::FeedFrame { id, data });
                }
                FeedEvent::Closed { refused } => {
                    self.port.post(ClientIn::FeedClosed { refused });
                }
            }
        }
    }

    /// [`Self::run`] doing the I/O on the calling thread until nothing waits on the bridge: a host with no thread that
    /// paints (a terminal, a probe, a test). Answers every out in order.
    pub fn run_blocking(&self, now_ms: u64) -> Vec<ClientOut> {
        let mut outs = Vec::new();
        let mut refused = false;
        loop {
            let mut waited = false;
            for item in self.run_to_io(now_ms) {
                match item {
                    PortWork::Register if refused => return outs,
                    PortWork::Register => {
                        waited = true;
                        let topology = match &self.bridge {
                            Some(bridge) => bridge.register(&self.schema),
                            None => Ok(HostTopology::CarriesCircuitState),
                        };
                        refused |= topology.is_err();
                        self.registered(topology);
                    }
                    PortWork::Leg { ask, orbital, leg } => {
                        waited = true;
                        let response = match &self.bridge {
                            Some(bridge) => bridge.send_request(&orbital, &leg),
                            None => Err(BridgeError::InvalidRequest("this host has no server".to_string())),
                        };
                        self.answer(ask, response);
                    }
                    PortWork::Out(out) => outs.push(*out),
                }
            }
            if !waited {
                return outs;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_driver() -> PortDriver {
        let program = serde_json::json!({ "name": "Idle", "typeContractVersion": 1, "orbitals": [{
            "name": "PageOrbital",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Title", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
        }] });
        let driver = PortDriver::new(orbital_core_base::json_value::from_json_value(&program).expect("a program"), "c1", None, None, crate::support::SCHEDULER).expect("a driver");
        driver.run(0);
        driver
    }

    /// With no host call in progress an answer lands on a worker: the host's loop is woken, and its next run alone
    /// completes the work.
    fn woken_and_completed(driver: &PortDriver, heard: &std::sync::mpsc::Receiver<()>) {
        let kernel = driver.port().kernel().embedded().kernel();
        let (ran, done) = std::sync::mpsc::channel();
        assert!(heard.try_recv().is_err(), "control: nothing is queued, nobody is woken");
        std::thread::scope(|answering| {
            answering.spawn(move || kernel.post_host_run(None, false, Box::new(move |_| {
                let _ = ran.send(());
            })));
        });
        assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(5)), Ok(()));
        assert!(done.try_recv().is_err(), "the hook runs no turn");
        driver.run(0);
        assert_eq!(done.try_recv(), Ok(()));
    }

    #[test]
    fn a_landed_answer_wakes_the_hosts_loop_and_its_next_run_completes_the_work() {
        let driver = idle_driver();
        let (woke, heard) = std::sync::mpsc::channel();
        driver.on_landed(Arc::new(move || {
            let _ = woke.send(());
        }));
        woken_and_completed(&driver, &heard);
    }

    #[test]
    fn a_client_started_afresh_still_wakes_the_hosts_loop() {
        let driver = idle_driver();
        let (woke, heard) = std::sync::mpsc::channel();
        driver.on_landed(Arc::new(move || {
            let _ = woke.send(());
        }));
        let next = driver.afresh().expect("a new client");
        next.run(0);
        woken_and_completed(&next, &heard);
    }

    fn identity() -> FrameIdentity {
        serde_json::from_str(r#"{"user":{"sub":"u1"}}"#).expect("a frame identity")
    }

    fn kept_parts(kept: ClientIn) -> (Option<FrameIdentity>, Option<String>) {
        match kept {
            ClientIn::Kept { identity, locale, .. } => (identity, locale),
            _ => panic!("kept() answers ClientIn::Kept"),
        }
    }

    #[test]
    fn a_kept_file_that_does_not_parse_reaches_the_kernel_as_unread_and_a_missing_one_as_nothing_kept() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("kept.json");
        assert!(matches!(FileKept::at(&path).kept(), ClientIn::Kept { unread: None, locale: None, .. }), "control: never written");
        std::fs::write(&path, "{not json").expect("write");
        match (FileKept { path: path.clone() }).kept() {
            ClientIn::Kept { unread: Some(reason), .. } => assert!(reason.contains("kept.json"), "{reason}"),
            other => panic!("expected an unread kept store, got {other:?}"),
        }
    }

    #[test]
    fn file_kept_never_writes_identity() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("kept.json");
        let kept = FileKept::at(&path);
        kept.keep_locale(Some("sl".to_string()));
        kept.keep_identity(Some(identity()));
        let text = std::fs::read_to_string(&path).expect("kept file");
        assert!(!text.contains("identity"), "{text}");
        assert!(kept_parts(kept.kept()).0.is_none());
    }

    #[test]
    fn control_file_kept_still_keeps_locale() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("kept.json");
        FileKept::at(&path).keep_locale(Some("sl".to_string()));
        let (identity, locale) = kept_parts(FileKept::at(&path).kept());
        assert!(identity.is_none());
        assert_eq!(locale.as_deref(), Some("sl"));
    }

    #[test]
    fn file_kept_clears_identity_written_by_an_older_build() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("kept.json");
        let old = KeptFile { identity: Some(identity()), locale: Some("sl".to_string()) };
        std::fs::write(&path, serde_json::to_string(&old).expect("kept json")).expect("write old file");
        let kept = FileKept::at(&path);
        let text = std::fs::read_to_string(&path).expect("kept file");
        assert!(!text.contains("identity"), "{text}");
        let (identity, locale) = kept_parts(kept.kept());
        assert!(identity.is_none());
        assert_eq!(locale.as_deref(), Some("sl"));
    }

    #[test]
    fn a_corrupt_kept_file_is_not_overwritten_by_keep_locale() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("kept.json");
        std::fs::write(&path, "{not json").expect("write");
        let kept = FileKept::at(&path);
        kept.keep_locale(Some("sl".to_string()));
        assert_eq!(std::fs::read_to_string(&path).expect("kept file"), "{not json");
        let reason = kept.write(|file| file.locale = None).expect_err("an unreadable file is not written");
        assert!(reason.contains("kept.json"), "{reason}");
    }

    #[test]
    fn control_a_readable_kept_file_takes_the_new_locale() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("kept.json");
        std::fs::write(&path, r#"{"locale":"ar"}"#).expect("write");
        let kept = FileKept::at(&path);
        assert_eq!(kept.write(|file| file.locale = Some("sl".to_string())), Ok(()));
        assert_eq!(kept_parts(kept.kept()).1.as_deref(), Some("sl"));
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_file_whose_directory_cannot_be_made_is_a_failure_not_success() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let link = dir.path().join("gone");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).expect("a dangling link");
        let kept = FileKept { path: link.join("kept.json") };
        let reason = kept.write(|file| file.locale = Some("sl".to_string())).expect_err("nothing can be written");
        assert!(reason.contains("kept.json"), "{reason}");
    }

    /// Records, for each drain and drop, whether the driver's feed slot was free.
    struct ProbeFeed {
        driver: std::sync::Weak<PortDriver>,
        seen: Arc<Mutex<Vec<(&'static str, bool)>>>,
        events: fn() -> Vec<FeedEvent>,
    }

    impl ProbeFeed {
        fn record(&self, what: &'static str) {
            let free = self.driver.upgrade().is_some_and(|driver| driver.feed.try_lock().is_some());
            self.seen.lock().push((what, free));
        }
    }

    impl HostFeed for ProbeFeed {
        fn drain(&self) -> Vec<FeedEvent> {
            self.record("drain");
            (self.events)()
        }
    }

    impl Drop for ProbeFeed {
        fn drop(&mut self) {
            self.record("drop");
        }
    }

    fn probed(events: fn() -> Vec<FeedEvent>) -> (Arc<PortDriver>, Arc<Mutex<Vec<(&'static str, bool)>>>) {
        let program = serde_json::json!({ "name": "FeedApp", "typeContractVersion": 1, "orbitals": [{
            "name": "PageOrbital",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Title", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
        }] });
        let schema = orbital_core_base::json_value::from_json_value(&program).expect("a program");
        let driver = Arc::new(PortDriver::new(schema, "c1", None, None, crate::support::SCHEDULER).expect("a driver"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        driver.replace_feed(Some(Box::new(ProbeFeed { driver: Arc::downgrade(&driver), seen: seen.clone(), events })));
        (driver, seen)
    }

    #[test]
    fn a_feed_is_drained_and_dropped_with_its_slot_unlocked() {
        let (driver, seen) = probed(Vec::new);
        driver.post_feed();
        driver.replace_feed(None);
        assert_eq!(*seen.lock(), vec![("drain", true), ("drop", true)]);

        let (driver, seen) = probed(|| vec![FeedEvent::Closed { refused: false }]);
        driver.post_feed();
        assert_eq!(*seen.lock(), vec![("drain", true), ("drop", true)]);
    }

    #[test]
    fn control_an_open_feed_stays_held_after_a_drain() {
        let (driver, seen) = probed(Vec::new);
        driver.post_feed();
        driver.post_feed();
        assert_eq!(*seen.lock(), vec![("drain", true), ("drain", true)]);
    }
}
