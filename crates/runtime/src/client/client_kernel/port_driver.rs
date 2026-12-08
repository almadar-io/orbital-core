//! A typed host's side of a [`ClientPort`] (P-058 W19b-5): a native host whose bridge registers the program and sends
//! legs itself, and whose lazy programs are read where they stand. The port decides every page, mount and history step;
//! the driver only does the host's I/O, so the host paints what the port answers and keeps no navigation of its own.

use std::sync::Arc;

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
        if kept.read().identity.is_some() {
            kept.write(|file| file.identity = None);
        }
        kept
    }

    /// The kept file, or why it could not be read; a file never written is nothing kept.
    fn read_checked(&self) -> Result<KeptFile, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).map_err(|error| format!("{}: {error}", self.path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(KeptFile::default()),
            Err(error) => Err(format!("{}: {error}", self.path.display())),
        }
    }

    fn read(&self) -> KeptFile {
        self.read_checked().unwrap_or_default()
    }

    fn write(&self, change: impl FnOnce(&mut KeptFile)) {
        let mut file = self.read();
        change(&mut file);
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let written = serde_json::to_string(&file).map_err(|e| e.to_string()).and_then(|text| std::fs::write(&self.path, text).map_err(|e| e.to_string()));
        if let Err(error) = written {
            tracing::warn!(target: "almadar::client", path = %self.path.display(), %error, "kept file not written");
        }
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
        self.write(|file| file.locale = locale);
    }
}

/// What a run hands its host to do: the I/O that blocks, and what it paints.
#[derive(Debug)]
pub enum PortWork {
    /// Register the program with the bridge, off the thread that paints, then answer with [`PortDriver::registered`].
    Register,
    /// Send `leg` to `orbital` on the bridge, off the thread that paints, then answer with [`PortDriver::answer`].
    Leg { ask: u64, orbital: String, leg: EventRequest },
    /// Every other out, in order: pages, mounts, folds, trails, failures, the next wake.
    Out(ClientOut),
}

pub struct PortDriver {
    port: ClientPort,
    bridge: Option<Arc<dyn ServerBridge>>,
    schema: OrbitalSchema,
    keeper: Option<Arc<dyn PortKeeper>>,
    feed: Mutex<Option<Box<dyn HostFeed>>>,
}

impl PortDriver {
    /// A port over `schema` posting through `bridge` (none: a host with no server, whose legs are dropped), reading lazy
    /// programs through `lazy` (none: the program's lazy pages cannot open on this host, and say so).
    pub fn new(
        schema: OrbitalSchema,
        client_id: impl Into<String>,
        bridge: Option<Arc<dyn ServerBridge>>,
        lazy: Option<Arc<dyn crate::LazySource>>,
    ) -> Result<Self, crate::kernel::EntryError> {
        Ok(Self { port: ClientPort::reading_lazy(schema.clone(), client_id, lazy)?, bridge, schema, keeper: None, feed: Mutex::new(None) })
    }

    /// Keep what the port asks to keep across a restart in `keeper`.
    pub fn keeping(mut self, keeper: Arc<dyn PortKeeper>) -> Self {
        self.keeper = Some(keeper);
        self
    }

    /// Whether this host can open a live stream: only then does it post [`ClientIn::FeedStart`].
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
        let mut work = Vec::new();
        self.post_feed();
        loop {
            self.port.run(now_ms);
            let mut answered = false;
            while let Some(out) = self.port.take() {
                match out {
                    ClientOut::Register if self.bridge.is_none() => {
                        answered = true;
                        self.port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
                    }
                    ClientOut::Register => work.push(PortWork::Register),
                    ClientOut::ReadLazy { ask, file } => {
                        answered = true;
                        let message = format!("this host reads no lazy programs, so {file} cannot open");
                        self.port.post(ClientIn::LazyRead { ask, answer: LazyAnswer::Unreadable { message } });
                    }
                    ClientOut::Post { ask, orbital, leg } => work.push(PortWork::Leg { ask, orbital, leg }),
                    ClientOut::OpenFeed { since } => {
                        let client_id = self.port.kernel().embedded().client_id().to_string();
                        let opened = self.bridge.as_ref().and_then(|bridge| bridge.open_feed(&client_id, since.as_deref()));
                        if opened.is_none() {
                            answered = true;
                            self.port.post(ClientIn::FeedClosed { refused: true });
                        }
                        *self.feed.lock() = opened;
                    }
                    ClientOut::CloseFeed => *self.feed.lock() = None,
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
                    other => work.push(PortWork::Out(other)),
                }
            }
            if !answered {
                return work;
            }
        }
    }

    /// Post what the open stream carried since the last run, in arrival order. A stream that closed is dropped; the
    /// kernel decides whether and when to ask for it again.
    fn post_feed(&self) {
        let events = self.feed.lock().as_ref().map(|feed| feed.drain()).unwrap_or_default();
        for event in events {
            match event {
                FeedEvent::Opened => {
                    self.port.post(ClientIn::FeedOpened);
                }
                FeedEvent::Frame { id, data } => {
                    self.port.post(ClientIn::FeedFrame { id, data });
                }
                FeedEvent::Closed { refused } => {
                    *self.feed.lock() = None;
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
            for item in self.run(now_ms) {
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
                            None => Err(BridgeError::Network("this host has no server".to_string())),
                        };
                        self.answer(ask, response);
                    }
                    PortWork::Out(out) => outs.push(out),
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
}
