//! The one pump that runs every keyed substrate stream (EXEC-QUEUE-13): a stream is polled on a worker
//! ([`super::workers::Workers`]) when its source may have an item, never on a thread of its own. A source that answers
//! `Idle` is asked again after [`POLL_AGAIN`]; one that answers `Waiting` only when its producer calls [`wake_streams`]
//! (or after [`WAIT_AT_MOST`]). A stream has at most one poll in flight, and each poll delivers what it read in order before
//! the next one begins, so items keep their order and a slow delivery holds back only its own stream.

use super::completion::{Completions, StreamPoll};
use super::workers::Workers;
use crate::resumable::CallSite;
use orbital_core_base::os::{OsError, OsErrorKind};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(crate) type StreamSource = Box<dyn FnMut() -> StreamPoll + Send + 'static>;

const POLL_AGAIN: Duration = Duration::from_millis(16);
const WAIT_AT_MOST: Duration = Duration::from_secs(5);

struct Stream {
    id: u64,
    completions: Arc<Completions>,
    key: String,
    lease: u64,
    site: CallSite,
    source: Arc<Mutex<Option<StreamSource>>>,
    due: Instant,
    woken_at: u64,
    busy: bool,
    done: bool,
}

#[derive(Default)]
struct Pump {
    streams: Vec<Stream>,
    epoch: u64,
    signalled: bool,
}

pub(crate) struct StreamPump {
    pump: Mutex<Pump>,
    signal: Condvar,
}

impl StreamPump {
    fn shared() -> &'static Arc<StreamPump> {
        static SHARED: OnceLock<Arc<StreamPump>> = OnceLock::new();
        SHARED.get_or_init(|| {
            let pump = Arc::new(StreamPump { pump: Mutex::new(Pump::default()), signal: Condvar::new() });
            let running = Arc::clone(&pump);
            if let Err(error) = std::thread::Builder::new().name("stream-pump".to_string()).spawn(move || running.run()) {
                tracing::error!(%error, "the stream pump could not start");
            }
            pump
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pump> {
        self.pump.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn add(&self, stream: Stream) {
        self.lock().streams.push(stream);
        self.wake_all();
    }

    fn wake_all(&self) {
        let mut pump = self.lock();
        pump.epoch += 1;
        pump.signalled = true;
        self.signal.notify_one();
    }

    fn run(self: Arc<Self>) {
        let mut pump = self.lock();
        loop {
            let now = Instant::now();
            let epoch = pump.epoch;
            pump.streams.retain(|stream| !stream.done);
            let mut next = now + WAIT_AT_MOST;
            for stream in pump.streams.iter_mut() {
                if stream.busy {
                    continue;
                }
                if stream.woken_at < epoch || stream.due <= now {
                    stream.busy = true;
                    stream.woken_at = epoch;
                    let job = PollJob {
                        pump: Arc::clone(&self),
                        id: stream.id,
                        completions: Arc::clone(&stream.completions),
                        key: stream.key.clone(),
                        lease: stream.lease,
                        site: stream.site.clone(),
                        source: Arc::clone(&stream.source),
                    };
                    if Workers::shared().submit(move || job.run()).is_err() {
                        stream.busy = false;
                    }
                } else {
                    next = next.min(stream.due);
                }
            }
            pump.signalled = false;
            let wait = next.saturating_duration_since(Instant::now());
            let (woken, _) = self.signal.wait_timeout_while(pump, wait, |p| !p.signalled).unwrap_or_else(std::sync::PoisonError::into_inner);
            pump = woken;
        }
    }

    fn finish(&self, id: u64, outcome: Option<Duration>) {
        let mut pump = self.lock();
        if let Some(stream) = pump.streams.iter_mut().find(|s| s.id == id) {
            stream.busy = false;
            match outcome {
                Some(after) => stream.due = Instant::now() + after,
                None => stream.done = true,
            }
        }
        pump.signalled = true;
        self.signal.notify_one();
    }
}

struct PollJob {
    pump: Arc<StreamPump>,
    id: u64,
    completions: Arc<Completions>,
    key: String,
    lease: u64,
    site: CallSite,
    source: Arc<Mutex<Option<StreamSource>>>,
}

impl PollJob {
    /// Poll the source until it has nothing more, delivering each item in order; then tell the pump when to ask again
    /// (`None`: the stream is over).
    fn run(self) {
        let again = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.poll())) {
            Ok(again) => again,
            Err(_) => {
                tracing::error!(key = %self.key, "a stream's source crashed; its asker hears a crashed failure");
                if self.completions.claim_current(&self.key, self.lease) {
                    self.completions.deliver(&self.key, &self.site, Err(OsError::new(OsErrorKind::Crashed, "the stream's source crashed")));
                }
                None
            }
        };
        self.pump.finish(self.id, again);
    }

    fn poll(&self) -> Option<Duration> {
        let mut held = self.source.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let source = held.as_mut()?;
        loop {
            if !self.completions.is_current(&self.key, self.lease) {
                return None;
            }
            match source() {
                StreamPoll::Item(item) => {
                    if !self.completions.message(&self.key, self.lease, &self.site, item) {
                        return None;
                    }
                }
                StreamPoll::Idle => return Some(POLL_AGAIN),
                StreamPoll::Waiting => return Some(WAIT_AT_MOST),
                StreamPoll::Ended => {
                    self.completions.end_stream(&self.key, self.lease, &self.site);
                    return None;
                }
                StreamPoll::Failed(message) => {
                    if self.completions.claim_current(&self.key, self.lease) {
                        self.completions.deliver(&self.key, &self.site, Err(OsError::new(OsErrorKind::Invalid, message)));
                    }
                    return None;
                }
            }
        }
    }
}

/// Run `source` as the keyed stream `key` on the pump.
pub(crate) fn open(completions: &Arc<Completions>, key: &str, lease: u64, site: &CallSite, source: StreamSource) {
    let pump = StreamPump::shared();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    pump.add(Stream {
        id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        completions: Arc::clone(completions),
        key: key.to_string(),
        lease,
        site: site.clone(),
        source: Arc::new(Mutex::new(Some(source))),
        due: Instant::now(),
        woken_at: 0,
        busy: false,
        done: false,
    });
}

/// A producer has something for some stream that answered `Waiting`: poll the waiting streams again now.
pub fn wake_streams() {
    StreamPump::shared().wake_all();
}
