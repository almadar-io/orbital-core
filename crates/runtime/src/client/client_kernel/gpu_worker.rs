//! Answers a native client's `gpu/` asks (EXEC-GPU-1) on the host's workers, so the device never holds the thread that
//! paints: one client's asks run one at a time, in the order the kernel let them start. The kernel says which ask may start
//! and in what order the answers go out; this only does the I/O. A browser has no thread to block and awaits the same
//! answerer (`orbital-wasm`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use orbital_core_base::gpu::GpuAnswerer;
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;

use super::{ClientIn, ClientPort};
use crate::embed::server::HeldGpuAsk;
use crate::kernel::handle_slot::HandleSlot;
use crate::os_host::net::WriteQueue;
use crate::os_host::workers::Workers;

/// Makes one client's own answerer: what one client opened on the device is never another's.
pub type GpuAnswerers = Arc<dyn Fn() -> Arc<dyn GpuAnswerer> + Send + Sync>;

type Outcome = (HeldGpuAsk, Result<Value, OsError>);

/// What a client shares with its jobs on the workers.
struct Answers {
    answerer: Arc<dyn GpuAnswerer>,
    landed: Arc<HandleSlot<dyn Fn() + Send + Sync>>,
    outcomes: Mutex<Vec<Outcome>>,
    closed: AtomicBool,
}

impl Answers {
    /// Answer `ask`, unless its client has closed.
    fn answer(&self, ask: HeldGpuAsk) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.answerer.answer(ask.op, &ask.args)));
        let outcome = answer.unwrap_or_else(|_| Err(OsError::new(OsErrorKind::Io, format!("answering {} panicked", ask.op.name()))));
        self.land(ask, outcome);
    }

    fn land(&self, ask: HeldGpuAsk, outcome: Result<Value, OsError>) {
        self.outcomes.lock().push((ask, outcome));
        if let Some(told) = self.landed.get() {
            told();
        }
    }
}

pub(super) struct GpuWorker {
    answers: Arc<Answers>,
    queue: Arc<WriteQueue>,
}

impl GpuWorker {
    /// Hold `port`'s `gpu/` asks from now on and answer them; `landed` is told of each answer. What the client opened
    /// closes with the worker.
    pub(super) fn start(port: &ClientPort, answerer: Arc<dyn GpuAnswerer>, landed: Arc<HandleSlot<dyn Fn() + Send + Sync>>) -> Self {
        port.kernel().embedded().hold_gpu();
        let answers = Arc::new(Answers { answerer, landed, outcomes: Mutex::default(), closed: AtomicBool::new(false) });
        Self { answers, queue: Arc::default() }
    }

    /// Post the completions of what was answered since the last call.
    pub(super) fn settle(&self, port: &ClientPort) {
        let landed: Vec<Outcome> = std::mem::take(&mut *self.answers.outcomes.lock());
        for (ask, outcome) in landed {
            for done in port.kernel().embedded().gpu_completions(&ask, outcome) {
                port.post(ClientIn::DispatchHeld { trait_name: done.trait_name, entity_id: done.entity_id, event: done.event, held: done.held_payload });
            }
        }
    }

    /// Hand the device every ask the kernel lets start now.
    pub(super) fn feed(&self, port: &ClientPort) {
        while let Some(ask) = port.kernel().embedded().take_gpu_ask() {
            self.hand(ask);
        }
    }

    /// Queue `ask` for the device; one no worker can run is answered with why.
    fn hand(&self, ask: HeldGpuAsk) {
        let (answers, unrun) = (Arc::clone(&self.answers), ask.clone());
        if let Err(error) = self.queued(move || answers.answer(ask)) {
            let why = format!("no thread to answer {} on: {error}", unrun.op.name());
            self.answers.land(unrun, Err(OsError::new(OsErrorKind::Io, why)));
        }
    }

    /// Run `job` on a worker after every job queued for this client before it.
    fn queued(&self, job: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let owner = Arc::as_ptr(&self.answers) as usize;
        self.queue.queue_later(|runner| Workers::shared().submit_for(owner, runner), Box::new(job))
    }
}

impl Drop for GpuWorker {
    /// What the client opened closes after the ask under way, on a worker; asks not yet started are left.
    fn drop(&mut self) {
        self.answers.closed.store(true, Ordering::SeqCst);
        let answers = Arc::clone(&self.answers);
        if self.queued(move || answers.answerer.close_all()).is_err() {
            self.answers.answerer.close_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ClientIn, PortDriver};
    use super::*;
    use orbital_core_base::os::OsOp;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::time::{Duration, Instant};

    /// Answers `gpu/device-open` with a device, refuses it, or panics.
    struct Device {
        opens: bool,
        panics: bool,
        closed: Arc<AtomicUsize>,
        painter: std::thread::ThreadId,
    }

    impl GpuAnswerer for Device {
        fn answer(&self, op: OsOp, _: &[Value]) -> Result<Value, OsError> {
            assert_ne!(std::thread::current().id(), self.painter, "the device is waited for on the thread that paints");
            assert!(!self.panics, "the device broke");
            match (op, self.opens) {
                (OsOp::GpuDeviceOpen, true) => Ok(orbital_core_base::json_value::from_json_value(&serde_json::json!({ "device": 1, "features": [], "limits": {} })).expect("a value")),
                _ => Err(OsError::new(OsErrorKind::Denied, "no adapter".to_string())),
            }
        }

        fn close_all(&self) {
            assert_ne!(std::thread::current().id(), self.painter, "the device closes on the thread that paints");
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn driver() -> PortDriver {
        let arm = |from: &str, to: &str, event: &str, effects: serde_json::Value| serde_json::json!({ "from": from, "to": to, "event": event, "effects": effects });
        let program = serde_json::json!({ "name": "Sim", "typeContractVersion": 1, "osGrants": { "gpu": [{ "target": "device:1048576", "kinds": ["open"] }] }, "orbitals": [{
            "name": "SimOrbital",
            "entity": { "name": "World", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Sim", "linkedEntity": "World", "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "opening" }, { "name": "open" }, { "name": "refused" }],
                "events": [{ "key": "GO" }, { "key": "OPENED" }, { "key": "FAILED" }],
                "transitions": [
                    arm("idle", "opening", "GO", serde_json::json!([["gpu/device-open", {}, { "key": "dev", "emit": { "success": "OPENED", "failure": "FAILED" } }]])),
                    arm("opening", "open", "OPENED", serde_json::json!([])),
                    arm("opening", "refused", "FAILED", serde_json::json!([])),
                    arm("idle", "refused", "FAILED", serde_json::json!([]))
                ]
            } }]
        }] });
        PortDriver::new(orbital_core_base::json_value::from_json_value(&program).expect("a program"), "c1", None, None, crate::config::HostScheduler::CallingThread).expect("a driver")
    }

    fn state_after_go(driver: &PortDriver, woken: &Receiver<()>) -> (String, String) {
        let mut outs = String::new();
        driver.post(ClientIn::Dispatch { trait_name: "Sim".into(), entity_id: None, event: "GO".into(), payload: None });
        outs.push_str(&format!("{:?}", driver.run(0)));
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let state = driver.port().kernel().embedded().get_state("Sim", None);
            if !matches!(state.as_str(), "idle" | "opening") || Instant::now() > until {
                return (state, outs);
            }
            // Only the wake of a landed answer runs the port again, as in a window with nothing to paint.
            if woken.recv_timeout(Duration::from_millis(500)).is_ok() {
                outs.push_str(&format!("{:?}", driver.run(0)));
            } else if Instant::now() + Duration::from_secs(4) > until {
                return (state, outs);
            }
        }
    }

    fn answered(opens: bool) -> (PortDriver, Receiver<()>, Arc<AtomicUsize>) {
        answered_by(opens, false)
    }

    fn answered_by(opens: bool, panics: bool) -> (PortDriver, Receiver<()>, Arc<AtomicUsize>) {
        let closed = Arc::new(AtomicUsize::new(0));
        let (counted, painter) = (Arc::clone(&closed), std::thread::current().id());
        let driver = driver().answering_gpu(Arc::new(move || Arc::new(Device { opens, panics, closed: Arc::clone(&counted), painter }) as Arc<dyn GpuAnswerer>));
        let (woke, woken) = channel();
        let woke = Mutex::new(woke);
        driver.on_landed(Arc::new(move || {
            let _ = woke.lock().send(());
        }));
        (driver, woken, closed)
    }

    #[test]
    fn a_native_clients_gpu_ask_is_answered_off_the_thread_that_paints() {
        let (driver, woken, _) = answered(true);
        let (state, outs) = state_after_go(&driver, &woken);
        assert_eq!(state, "open", "{outs}");
    }

    #[test]
    fn control_a_device_that_refuses_takes_the_failure_route() {
        let (driver, woken, _) = answered(false);
        let (state, outs) = state_after_go(&driver, &woken);
        assert_eq!(state, "refused", "{outs}");
    }

    #[test]
    fn a_client_started_afresh_opens_its_own_device_and_the_last_ones_closes() {
        let (driver, woken, closed) = answered(true);
        assert_eq!(state_after_go(&driver, &woken).0, "open");
        let next = driver.afresh().expect("a new client");
        drop(driver);
        assert_eq!(state_after_go(&next, &woken).0, "open");
        let until = Instant::now() + Duration::from_secs(5);
        while closed.load(Ordering::SeqCst) == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_device_that_panics_answers_a_failure() {
        let (driver, woken, _) = answered_by(true, true);
        let (state, outs) = state_after_go(&driver, &woken);
        assert_eq!(state, "refused", "{outs}");
    }

    /// Tells `begun` each ask it starts, and holds it until `release`.
    struct Holding {
        begun: Mutex<Sender<i64>>,
        release: Mutex<Receiver<()>>,
    }

    impl GpuAnswerer for Holding {
        fn answer(&self, _: OsOp, args: &[Value]) -> Result<Value, OsError> {
            let n = args.first().and_then(Value::as_int).unwrap_or_default();
            let _ = self.begun.lock().send(n);
            let _ = self.release.lock().recv_timeout(Duration::from_secs(5));
            Ok(Value::Number(n as f64))
        }

        fn close_all(&self) {}
    }

    #[test]
    fn asks_handed_over_together_are_answered_one_at_a_time_in_the_order_asked() {
        let (begun, began) = channel();
        let (release, held) = channel();
        let driver = driver();
        let answerer = Arc::new(Holding { begun: Mutex::new(begun), release: Mutex::new(held) });
        let worker = GpuWorker::start(driver.port(), answerer, Arc::new(HandleSlot::default()));
        for n in 1..=2 {
            worker.hand(HeldGpuAsk { ticket: n, op: OsOp::GpuSubmit, args: vec![Value::Number(n as f64)], key: None, site: None, orbital: None });
        }
        assert_eq!(began.recv_timeout(Duration::from_secs(5)), Ok(1));
        assert!(began.recv_timeout(Duration::from_millis(150)).is_err(), "the second ask started before the first had answered");
        release.send(()).expect("the first ask is held");
        assert_eq!(began.recv_timeout(Duration::from_secs(5)), Ok(2));
        release.send(()).expect("the second ask is held");
    }
}
