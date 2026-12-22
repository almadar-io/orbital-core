//! The one pump that runs every keyed substrate stream (EXEC-QUEUE-13): a stream is polled on a worker
//! ([`super::workers::Workers`]) when its source may have an item, never on a thread of its own. A source that answers
//! `Waiting` is asked again only when its producer calls [`wake_streams`] (or after [`WAIT_AT_MOST`]). A stream has at most one poll in flight and at most one item its reader has not taken
//! (Erlang's `{active, once}`, G-ORBITAL-CORE-312): a poll hands on one item and the stream is asked again only once its
//! reader has run it, so items keep their order and a slow reader holds back only its own stream, never fills a mailbox.

use super::completion::{Completions, StreamPoll, Taken};
use super::supervise;
use super::workers::{Job, Workers};
use crate::resumable::CallSite;
use orbital_core_base::os::{OsError, OsErrorKind};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(crate) type StreamSource = Box<dyn FnMut() -> StreamPoll + Send + 'static>;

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
    /// An item is with its reader, not yet taken.
    awaiting: bool,
    done: bool,
}

impl Stream {
    fn crash(&self) {
        if self.completions.claim_current(&self.key, self.lease) {
            self.completions.deliver(&self.key, &self.site, Err(OsError::new(OsErrorKind::Crashed, "the stream pump crashed too often and was given up on")));
        }
    }
}

#[derive(Default)]
struct Pump {
    streams: Vec<Stream>,
    epoch: u64,
    signalled: bool,
    given_up: bool,
}

pub(crate) struct StreamPump {
    pump: Mutex<Pump>,
    signal: Condvar,
    #[cfg(test)]
    crash_rounds: std::sync::atomic::AtomicUsize,
}

impl StreamPump {
    fn shared() -> &'static Arc<StreamPump> {
        static SHARED: OnceLock<Arc<StreamPump>> = OnceLock::new();
        SHARED.get_or_init(|| Self::start("stream-pump".to_string()))
    }

    /// A pump on a supervised thread named `name`: a crash restarts its loop over the streams it holds.
    fn start(name: String) -> Arc<StreamPump> {
        let pump = Arc::new(StreamPump {
            pump: Mutex::new(Pump::default()),
            signal: Condvar::new(),
            #[cfg(test)]
            crash_rounds: std::sync::atomic::AtomicUsize::new(0),
        });
        let running = Arc::clone(&pump);
        let heard_by = Arc::clone(&pump);
        #[allow(clippy::disallowed_methods)] // the stream pump: host reads, never a kernel step
        if let Err(error) = supervise::spawn(name, move || running.run(), move || heard_by.give_up()) {
            tracing::error!(%error, "the stream pump could not start");
        }
        pump
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pump> {
        self.pump.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn add(&self, stream: Stream) {
        {
            let mut pump = self.lock();
            if pump.given_up {
                drop(pump);
                stream.crash();
                return;
            }
            pump.streams.push(stream);
        }
        self.wake_all();
    }

    /// The pump crashed too often and is given up on: every stream it holds, and any added later, ends with its asker
    /// hearing `Crashed`.
    fn give_up(&self) {
        let streams = {
            let mut pump = self.lock();
            pump.given_up = true;
            std::mem::take(&mut pump.streams)
        };
        for stream in streams {
            stream.crash();
        }
    }

    fn wake_all(&self) {
        let mut pump = self.lock();
        pump.epoch += 1;
        pump.signalled = true;
        self.signal.notify_one();
    }

    fn run(self: &Arc<Self>) -> supervise::Exit {
        let mut pump = self.lock();
        loop {
            #[cfg(test)]
            if self.crash_rounds.fetch_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                panic!("an injected pump crash");
            }
            let now = orbital_core_base::time_util::instant_now();
            let epoch = pump.epoch;
            if pump.streams.iter().any(|stream| stream.done) {
                let (done, live): (Vec<_>, Vec<_>) = std::mem::take(&mut pump.streams).into_iter().partition(|stream| stream.done);
                pump.streams = live;
                drop(pump);
                drop(done);
                pump = self.lock();
                continue;
            }
            let mut jobs = Vec::new();
            let mut next = now + WAIT_AT_MOST;
            for stream in pump.streams.iter_mut() {
                if stream.busy || stream.awaiting {
                    continue;
                }
                if stream.woken_at < epoch || stream.due <= now {
                    stream.woken_at = epoch;
                    let job = PollJob {
                        pump: Arc::clone(self),
                        id: stream.id,
                        completions: Arc::clone(&stream.completions),
                        key: stream.key.clone(),
                        lease: stream.lease,
                        site: stream.site.clone(),
                        source: Arc::clone(&stream.source),
                    };
                    stream.busy = true;
                    jobs.push((Arc::as_ptr(&stream.completions) as usize, job));
                } else {
                    next = next.min(stream.due);
                }
            }
            pump.signalled = false;
            if !jobs.is_empty() {
                drop(pump);
                for (owner, job) in jobs {
                    if let Err(error) = Workers::shared().submit_job(owner, job.into_job()) {
                        tracing::warn!(%error, "a stream's poll could not start");
                    }
                }
                pump = self.lock();
            }
            let wait = next.saturating_duration_since(orbital_core_base::time_util::instant_now());
            let (woken, _) = self.signal.wait_timeout_while(pump, wait, |p| !p.signalled).unwrap_or_else(std::sync::PoisonError::into_inner);
            pump = woken;
        }
    }

    fn finish(&self, id: u64, outcome: Option<Duration>) {
        let mut pump = self.lock();
        if let Some(stream) = pump.streams.iter_mut().find(|s| s.id == id) {
            stream.busy = false;
            match outcome {
                Some(after) => stream.due = orbital_core_base::time_util::instant_now() + after,
                None => stream.done = true,
            }
        }
        pump.signalled = true;
        self.signal.notify_one();
    }

    /// Stream `id` is handing an item on: it is not asked again until the item's credit comes back.
    fn hand_on(&self, id: u64) {
        if let Some(stream) = self.lock().streams.iter_mut().find(|s| s.id == id) {
            stream.awaiting = true;
        }
    }

    /// The reader of stream `id` has run its item: the stream may make the next.
    fn taken(&self, id: u64) {
        let mut pump = self.lock();
        if let Some(stream) = pump.streams.iter_mut().find(|s| s.id == id) {
            stream.awaiting = false;
            stream.due = orbital_core_base::time_util::instant_now();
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
    /// A poll no thread can run leaves its stream to be asked again.
    fn into_job(self) -> Job {
        Box::new(move |refused| match refused {
            None => self.run(),
            Some(_) => self.pump.finish(self.id, Some(WAIT_AT_MOST)),
        })
    }

    /// Poll the source once, handing on at most one item; then tell the pump when to ask again (`None`: the stream is
    /// over). After an item the stream waits for its credit, whatever the answer says.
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
        let PollJob { pump, id, source, .. } = self;
        drop(source);
        pump.finish(id, again);
    }

    fn poll(&self) -> Option<Duration> {
        let mut held = self.source.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let source = held.as_mut()?;
        if !self.completions.is_current(&self.key, self.lease) {
            return None;
        }
        match source() {
            StreamPoll::Item(item) => {
                self.pump.hand_on(self.id);
                let (pump, id) = (Arc::clone(&self.pump), self.id);
                let taken = Taken::new(move || pump.taken(id));
                self.completions.message(&self.key, self.lease, &self.site, item, taken).then_some(Duration::ZERO)
            }
            StreamPoll::Waiting => Some(WAIT_AT_MOST),
            StreamPoll::Ended => {
                self.completions.end_stream(&self.key, self.lease, &self.site);
                None
            }
            StreamPoll::Failed(message) => {
                if self.completions.claim_current(&self.key, self.lease) {
                    self.completions.deliver(&self.key, &self.site, Err(OsError::new(OsErrorKind::Invalid, message)));
                }
                None
            }
        }
    }
}

/// Run `source` as the keyed stream `key` on the pump.
pub(crate) fn open(completions: &Arc<Completions>, key: &str, lease: u64, site: &CallSite, source: StreamSource) {
    open_on(StreamPump::shared(), completions, key, lease, site, source);
}

fn open_on(pump: &StreamPump, completions: &Arc<Completions>, key: &str, lease: u64, site: &CallSite, source: StreamSource) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    pump.add(Stream {
        id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        completions: Arc::clone(completions),
        key: key.to_string(),
        lease,
        site: site.clone(),
        source: Arc::new(Mutex::new(Some(source))),
        due: orbital_core_base::time_util::instant_now(),
        woken_at: 0,
        busy: false,
        awaiting: false,
        done: false,
    });
}

/// A producer has something for some stream that answered `Waiting`: poll the waiting streams again now.
pub fn wake_streams() {
    StreamPump::shared().wake_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os_host::completion::OsCompletionSink;
    use orbital_core_base::value::Value;
    use std::sync::mpsc;

    struct Messages(Mutex<mpsc::Sender<(String, Value)>>);
    impl OsCompletionSink for Messages {
        fn complete(&self, _: &CallSite, _: &str, _: Result<Value, OsError>) {}
        fn message(&self, _: &CallSite, key: &str, event: Value) {
            let _ = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send((key.to_string(), event));
        }
    }

    fn site() -> CallSite {
        CallSite {
            orbital: None,
            trait_name: "Pump".to_string(),
            follow_on: false,
            entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(),
            emit: crate::resumable::CallRoutes { on_message: Some("ITEM".to_string()), ..crate::resumable::CallRoutes::default() },
        }
    }

    fn collecting() -> (Arc<Completions>, mpsc::Receiver<(String, Value)>) {
        let completions = Arc::new(Completions::default());
        let (tx, rx) = mpsc::channel();
        completions.set_sink(Arc::new(Messages(Mutex::new(tx))));
        (completions, rx)
    }

    fn stream(pump: &StreamPump, completions: &Arc<Completions>, key: &str, source: StreamSource) {
        let lease = completions.begin_lease(key).expect("a free key");
        open_on(pump, completions, key, lease, &site(), source);
    }

    fn one_item(item: f64) -> StreamSource {
        let mut sent = false;
        Box::new(move || if std::mem::replace(&mut sent, true) { StreamPoll::Waiting } else { StreamPoll::Item(Value::Number(item)) })
    }

    /// A reader that keeps each item's credit until the test hands it back.
    struct Holding {
        items: Mutex<mpsc::Sender<Value>>,
        credits: Mutex<Vec<Taken>>,
    }
    impl OsCompletionSink for Holding {
        fn complete(&self, _: &CallSite, _: &str, _: Result<Value, OsError>) {}
        fn message_taken(&self, _: &CallSite, _: &str, event: Value, taken: Taken) {
            self.credits.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(taken);
            let _ = self.items.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send(event);
        }
    }

    fn always_more() -> StreamSource {
        let mut next = 0.0;
        Box::new(move || {
            next += 1.0;
            StreamPoll::Item(Value::Number(next))
        })
    }

    // EXEC-CONC-16, G-ORBITAL-CORE-312: a source that always has more must not flood a reader that has not taken what it was sent.
    #[test]
    fn a_stream_hands_its_reader_one_item_and_the_next_only_once_the_reader_has_taken_it() {
        let pump = StreamPump::start("stream-pump-test-credit".to_string());
        let completions = Arc::new(Completions::default());
        let (tx, rx) = mpsc::channel();
        let reader = Arc::new(Holding { items: Mutex::new(tx), credits: Mutex::new(Vec::new()) });
        completions.set_sink(Arc::clone(&reader) as Arc<dyn OsCompletionSink>);
        stream(&pump, &completions, "flood", always_more());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Value::Number(1.0)));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "a second item was made before the first was taken");
        reader.credits.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Value::Number(2.0)));
    }

    #[test]
    fn control_a_reader_that_takes_each_item_at_once_gets_them_in_order() {
        let pump = StreamPump::start("stream-pump-test-credit-control".to_string());
        let (completions, rx) = collecting();
        stream(&pump, &completions, "flowing", always_more());
        let got: Vec<Value> = (0..5).map(|_| rx.recv_timeout(Duration::from_secs(5)).map(|(_, v)| v).expect("an item")).collect();
        assert_eq!(got, (1..=5).map(|n| Value::Number(f64::from(n))).collect::<Vec<_>>());
    }

    fn counting(polls: &Arc<std::sync::atomic::AtomicUsize>) -> StreamSource {
        let polls = Arc::clone(polls);
        Box::new(move || {
            polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            StreamPoll::Waiting
        })
    }

    #[test]
    fn a_source_with_nothing_yet_is_not_asked_again_until_it_is_woken() {
        let pump = StreamPump::start("stream-pump-test-waiting".to_string());
        let (completions, _rx) = collecting();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        stream(&pump, &completions, "quiet", counting(&polls));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn control_a_woken_source_is_asked_again_at_once() {
        let pump = StreamPump::start("stream-pump-test-woken".to_string());
        let (completions, _rx) = collecting();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        stream(&pump, &completions, "quiet", counting(&polls));
        std::thread::sleep(Duration::from_millis(100));
        pump.wake_all();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    struct ReentersOnDrop(Arc<StreamPump>, mpsc::Sender<()>);

    impl Drop for ReentersOnDrop {
        fn drop(&mut self) {
            self.0.wake_all();
            let _ = self.1.send(());
        }
    }

    #[test]
    fn a_finished_streams_source_is_dropped_outside_the_pump_lock() {
        let pump = StreamPump::start("stream-pump-test-drop".to_string());
        let (completions, rx) = collecting();
        let (dropped_tx, dropped) = mpsc::channel();
        let held = ReentersOnDrop(Arc::clone(&pump), dropped_tx);
        stream(&pump, &completions, "ending", Box::new(move || {
            let _ = &held;
            StreamPoll::Ended
        }));
        assert_eq!(dropped.recv_timeout(Duration::from_secs(5)), Ok(()), "the source's drop re-entered the pump");
        stream(&pump, &completions, "next", one_item(4.0));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(("next".to_string(), Value::Number(4.0))), "control: the pump still pumps");
    }

    #[test]
    fn a_crash_in_the_pump_restarts_it_and_the_streams_it_held_still_pump() {
        let name = "stream-pump-test-restart";
        let pump = StreamPump::start(name.to_string());
        let (completions, rx) = collecting();
        stream(&pump, &completions, "first", one_item(1.0));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).map(|(k, _)| k), Ok("first".to_string()));
        assert_eq!(supervise::thread_named(name).map(|t| t.restarts), Some(0), "control: a pump that pumps is no crash");
        pump.crash_rounds.store(1, std::sync::atomic::Ordering::SeqCst);
        stream(&pump, &completions, "second", one_item(2.0));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(("second".to_string(), Value::Number(2.0))), "the restarted pump kept the stream added before its crash");
        let row = supervise::thread_named(name).expect("still running");
        assert!(row.restarts == 1 && !row.given_up && row.last_crash.as_deref() == Some("an injected pump crash"), "{row:?}");
    }

    #[test]
    fn a_source_whose_poll_panics_ends_its_own_stream_and_the_pump_pumps_another() {
        let name = "stream-pump-test-source";
        let pump = StreamPump::start(name.to_string());
        let (completions, rx) = collecting();
        stream(&pump, &completions, "broken", Box::new(|| -> StreamPoll { panic!("a source crash") }));
        stream(&pump, &completions, "healthy", one_item(3.0));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(("healthy".to_string(), Value::Number(3.0))));
        assert_eq!(supervise::thread_named(name).map(|t| t.restarts), Some(0), "a source's crash is its stream's, not the pump's");
    }

    struct Completes(Mutex<mpsc::Sender<(String, Result<Value, OsError>)>>);
    impl OsCompletionSink for Completes {
        fn complete(&self, _: &CallSite, key: &str, outcome: Result<Value, OsError>) {
            let _ = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send((key.to_string(), outcome));
        }
        fn message(&self, _: &CallSite, key: &str, event: Value) {
            let _ = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send((key.to_string(), Ok(event)));
        }
    }

    type Outcome = (String, Result<Value, OsError>);

    fn completing() -> (Arc<Completions>, mpsc::Receiver<Outcome>) {
        let completions = Arc::new(Completions::default());
        let (tx, rx) = mpsc::channel();
        completions.set_sink(Arc::new(Completes(Mutex::new(tx))));
        (completions, rx)
    }

    // EXEC-DIST-9, EXEC-CALL-1: a pump given up on ends every open stream, its asker hearing `Crashed`.
    #[test]
    fn past_the_restart_limit_an_open_streams_asker_hears_crashed() {
        let name = "stream-pump-test-give-up";
        let pump = StreamPump::start(name.to_string());
        let (completions, rx) = completing();
        stream(&pump, &completions, "held", one_item(1.0));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).map(|(k, _)| k), Ok("held".to_string()), "control: the stream pumped before the crashes");
        pump.crash_rounds.store(supervise::MAX_RESTARTS + 1, std::sync::atomic::Ordering::SeqCst);
        pump.wake_all();
        let (key, outcome) = rx.recv_timeout(Duration::from_secs(5)).expect("the held stream's asker heard nothing");
        assert_eq!(key, "held");
        assert!(outcome.is_err_and(|error| error.kind == OsErrorKind::Crashed));
        assert!(supervise::thread_named(name).is_some_and(|row| row.given_up));
        stream(&pump, &completions, "late", one_item(2.0));
        let (key, outcome) = rx.recv_timeout(Duration::from_secs(5)).expect("a stream opened on a given-up pump heard nothing");
        assert_eq!(key, "late");
        assert!(outcome.is_err_and(|error| error.kind == OsErrorKind::Crashed));
    }

    #[test]
    fn control_under_the_restart_limit_the_pump_restarts_and_the_stream_goes_on() {
        let name = "stream-pump-test-under-limit";
        let pump = StreamPump::start(name.to_string());
        let (completions, rx) = completing();
        stream(&pump, &completions, "held", one_item(1.0));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).map(|(k, _)| k), Ok("held".to_string()));
        pump.crash_rounds.store(supervise::MAX_RESTARTS, std::sync::atomic::Ordering::SeqCst);
        pump.wake_all();
        stream(&pump, &completions, "after", one_item(2.0));
        let (key, outcome) = rx.recv_timeout(Duration::from_secs(5)).expect("the restarted pump pumped nothing");
        assert_eq!((key.as_str(), outcome.is_ok()), ("after", true), "the held stream's asker heard a failure while the pump was restarting");
        assert!(supervise::thread_named(name).is_some_and(|row| !row.given_up && row.restarts == supervise::MAX_RESTARTS as u64));
    }
}
