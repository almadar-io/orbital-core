//! A replaceable handle to another owner's code. Its destructor is that code, so no handle is dropped under the lock
//! (EXEC-CONC-15), and no method hands out a guard.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::sync::Arc;

use orbital_core_base::sync::RwLock;

pub struct HandleSlot<T: ?Sized>(RwLock<Option<Arc<T>>>);

impl<T: ?Sized> Default for HandleSlot<T> {
    fn default() -> Self {
        Self(RwLock::new(None))
    }
}

impl<T: ?Sized> HandleSlot<T> {
    pub(crate) fn set(&self, new: Option<Arc<T>>) {
        let replaced = core::mem::replace(&mut *self.0.write(), new);
        drop(replaced);
    }

    /// Hold `new` only when nothing is held; a handle not taken is dropped here, outside the lock.
    pub(crate) fn set_if_empty(&self, new: Option<Arc<T>>) {
        let unused = {
            let mut held = self.0.write();
            if held.is_none() {
                *held = new;
                None
            } else {
                new
            }
        };
        drop(unused);
    }

    pub(crate) fn get(&self) -> Option<Arc<T>> {
        self.0.read().clone()
    }

    pub(crate) fn take(&self) -> Option<Arc<T>> {
        self.0.write().take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    trait Handle: Send + Sync {}

    struct Plain;

    impl Handle for Plain {}

    /// Reads its own slot when dropped: under the slot's lock that read never returns.
    struct Probe {
        slot: Arc<HandleSlot<dyn Handle>>,
        seen: std::sync::mpsc::Sender<Option<Arc<dyn Handle>>>,
    }

    impl Handle for Probe {}

    impl Drop for Probe {
        fn drop(&mut self) {
            let _ = self.seen.send(self.slot.get());
        }
    }

    #[test]
    fn a_replaced_handle_is_dropped_outside_the_lock() {
        let slot: Arc<HandleSlot<dyn Handle>> = Arc::default();
        let (seen, read) = std::sync::mpsc::channel();
        slot.set(Some(Arc::new(Probe { slot: Arc::clone(&slot), seen })));
        let next: Arc<dyn Handle> = Arc::new(Plain);
        let (replacing, offered) = (Arc::clone(&slot), Arc::clone(&next));
        std::thread::spawn(move || replacing.set(Some(offered)));
        let held = read.recv_timeout(std::time::Duration::from_secs(5)).expect("the drop read the slot");
        assert!(held.is_some_and(|held| Arc::ptr_eq(&held, &next)));
    }

    #[test]
    fn control_get_returns_the_current_handle() {
        let slot: HandleSlot<dyn Handle> = HandleSlot::default();
        assert!(slot.get().is_none());
        let first: Arc<dyn Handle> = Arc::new(Plain);
        slot.set(Some(Arc::clone(&first)));
        slot.set_if_empty(Some(Arc::new(Plain)));
        assert!(slot.get().is_some_and(|held| Arc::ptr_eq(&held, &first)));
        assert!(slot.take().is_some_and(|held| Arc::ptr_eq(&held, &first)));
        assert!(slot.get().is_none());
    }
}
