//! The thread a native client answers its kernel's `gpu/` asks on (EXEC-GPU-1), so the device never holds the thread that
//! paints. The kernel says which ask may start and in what order the answers go out; this only does the I/O. A browser has
//! no thread to block and awaits the same answerer (`orbital-wasm`).

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use orbital_core_base::gpu::GpuAnswerer;
use orbital_core_base::os::OsError;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;

use super::{ClientIn, ClientPort};
use crate::embed::server::HeldGpuAsk;
use crate::kernel::handle_slot::HandleSlot;

/// Makes one client's own answerer: what one client opened on the device is never another's.
pub type GpuAnswerers = Arc<dyn Fn() -> Arc<dyn GpuAnswerer> + Send + Sync>;

type Outcome = (HeldGpuAsk, Result<Value, OsError>);

pub(super) struct GpuWorker {
    asks: Sender<HeldGpuAsk>,
    outcomes: Mutex<Receiver<Outcome>>,
}

impl GpuWorker {
    /// Hold `port`'s `gpu/` asks from now on and answer them; `landed` is told of each answer. The thread ends with the
    /// worker, and what the client opened closes with it.
    pub(super) fn start(port: &ClientPort, answerer: Arc<dyn GpuAnswerer>, landed: Arc<HandleSlot<dyn Fn() + Send + Sync>>) -> Self {
        let (asks, asked) = channel::<HeldGpuAsk>();
        let (answered, outcomes) = channel();
        port.kernel().embedded().hold_gpu();
        #[allow(clippy::disallowed_methods)] // the device's own wait: GPU I/O, never a kernel step
        std::thread::spawn(move || {
            for ask in asked {
                let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answerer.answer(ask.op, &ask.args)));
                let outcome = answer.unwrap_or_else(|_| Err(OsError::new(orbital_core_base::os::OsErrorKind::Io, format!("answering {} panicked", ask.op.name()))));
                if answered.send((ask, outcome)).is_err() {
                    break;
                }
                if let Some(told) = landed.get() {
                    told();
                }
            }
            answerer.close_all();
        });
        Self { asks, outcomes: Mutex::new(outcomes) }
    }

    /// Post the completions of what was answered since the last call.
    pub(super) fn settle(&self, port: &ClientPort) {
        let landed: Vec<Outcome> = self.outcomes.lock().try_iter().collect();
        for (ask, outcome) in landed {
            for done in port.kernel().embedded().gpu_completions(&ask, outcome) {
                port.post(ClientIn::DispatchHeld { trait_name: done.trait_name, entity_id: done.entity_id, event: done.event, held: done.held_payload });
            }
        }
    }

    /// Hand the device every ask the kernel lets start now.
    pub(super) fn feed(&self, port: &ClientPort) {
        while let Some(ask) = port.kernel().embedded().take_gpu_ask() {
            if self.asks.send(ask).is_err() {
                tracing::error!(target: "almadar::client", "the gpu thread is gone, so a gpu ask is never answered");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ClientIn, PortDriver};
    use super::*;
    use orbital_core_base::os::{OsErrorKind, OsOp};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// Answers `gpu/device-open` with a device, or refuses it.
    struct Device {
        opens: bool,
        closed: Arc<AtomicUsize>,
        painter: std::thread::ThreadId,
    }

    impl GpuAnswerer for Device {
        fn answer(&self, op: OsOp, _: &[Value]) -> Result<Value, OsError> {
            assert_ne!(std::thread::current().id(), self.painter, "the device is waited for on the thread that paints");
            match (op, self.opens) {
                (OsOp::GpuDeviceOpen, true) => Ok(orbital_core_base::json_value::from_json_value(&serde_json::json!({ "device": 1, "features": [], "limits": {} })).expect("a value")),
                _ => Err(OsError::new(OsErrorKind::Denied, "no adapter".to_string())),
            }
        }

        fn close_all(&self) {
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
        let closed = Arc::new(AtomicUsize::new(0));
        let (counted, painter) = (Arc::clone(&closed), std::thread::current().id());
        let driver = driver().answering_gpu(Arc::new(move || Arc::new(Device { opens, closed: Arc::clone(&counted), painter }) as Arc<dyn GpuAnswerer>));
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
}
