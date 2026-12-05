use orbital_core_base::sync::Mutex;
use std::sync::Arc;

/// The keys of keyed calls whose asking dispatch is open (parked or running), each with the number of open holds: the one
/// table of asking dispatches. A completion for such a key is postponed in its owner's mailbox until the asking dispatch
/// has ended (EXEC-CONC-1).
#[derive(Default)]
pub(crate) struct KeyedParks {
    open: Mutex<std::collections::HashMap<String, usize>>,
    /// Told when a parked dispatch's keys settle: completions postponed on them may run.
    settled: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    dropped: std::sync::atomic::AtomicU64,
}

impl KeyedParks {
    pub(crate) fn on_settled(&self, settled: Box<dyn Fn() + Send + Sync>) {
        let _ = self.settled.set(settled);
    }

    /// Whether a parked dispatch is waiting on `key`.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn is_open(&self, key: &str) -> bool {
        self.open.lock().contains_key(key)
    }

    pub(crate) fn hold(self: &Arc<Self>, keys: Vec<String>) -> KeyedHold {
        let mut open = self.open.lock();
        for key in &keys {
            *open.entry(key.clone()).or_insert(0) += 1;
        }
        KeyedHold { parks: self.clone(), keys }
    }

    pub(crate) fn open_count(&self) -> usize {
        self.open.lock().len()
    }

    /// Count a completion dropped because nothing could take it (its owner ended, its mail was refused).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn completion_dropped(&self) {
        self.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn completions_dropped(&self) -> usize {
        usize::try_from(self.dropped.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX)
    }
}

/// The keyed calls one parked dispatch is waiting on; dropping it (the dispatch ended, was re-parked or abandoned)
/// lets their completions run.
pub struct KeyedHold {
    parks: Arc<KeyedParks>,
    keys: Vec<String>,
}

impl Drop for KeyedHold {
    fn drop(&mut self) {
        {
            let mut open = self.parks.open.lock();
            for key in &self.keys {
                if let Some(count) = open.get_mut(key) {
                    *count -= 1;
                    if *count == 0 {
                        open.remove(key);
                    }
                }
            }
        }
        if let (false, Some(settled)) = (self.keys.is_empty(), self.parks.settled.get()) {
            settled();
        }
    }
}
