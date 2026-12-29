//! A guest's sealed snapshots (`kernel/submit` `snapshot`, `restore`, `drop-snapshot`): a deep copy of the guest's in-memory
//! rows and of every trait instance's state and frame, held in a table the guest owns, so it ends with the guest and is
//! counted in the bytes the guest holds (EXEC-COST-2).
use super::frame_table::FrameSlot;
use super::guests::in_owner;
use super::process::ProcessId;
use super::RuntimeKernel;
use crate::entity_source::RowsCopy;
use crate::shared_entity::SharedEntity;
use orbital_core_base::sync::Mutex;
use orbital_core_eval::state_machine::types::TraitState;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// What one process's record held: its trait instances and its frames.
pub(super) struct RecordCopy {
    key: ProcessId,
    states: Vec<TraitState>,
    frames: Vec<(FrameSlot, SharedEntity)>,
}

pub(crate) struct Sealed {
    pub(crate) rows: RowsCopy,
    pub(super) records: Vec<RecordCopy>,
}

impl Sealed {
    fn held(&self, held: &mut orbital_core_base::held::HeldBytes) -> Result<(), serde_json::Error> {
        held.raw(core::mem::size_of::<Self>() as u64);
        self.rows.held(held);
        for record in &self.records {
            for state in &record.states {
                held.serialized(state)?;
            }
            for ((trait_name, row), frame) in &record.frames {
                held.raw((trait_name.capacity() + row.capacity()) as u64);
                held.entity(frame);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Snapshots {
    sealed: Mutex<HashMap<String, Arc<Sealed>>>,
    minted: std::sync::atomic::AtomicU64,
}

impl Snapshots {
    pub(crate) fn keep(&self, sealed: Sealed) -> String {
        let id = format!("snapshot-{}", self.minted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1);
        self.sealed.lock().insert(id.clone(), Arc::new(sealed));
        id
    }

    pub(crate) fn get(&self, id: &str) -> Option<Arc<Sealed>> {
        self.sealed.lock().get(id).cloned()
    }

    pub(crate) fn drop_one(&self, id: &str) -> bool {
        self.sealed.lock().remove(id).is_some()
    }

    pub(crate) fn held(&self, held: &mut orbital_core_base::held::HeldBytes) -> Result<(), serde_json::Error> {
        for (id, sealed) in self.sealed.lock().iter() {
            held.raw(id.capacity() as u64);
            sealed.held(held)?;
        }
        Ok(())
    }
}

impl RuntimeKernel {
    /// Copy every record, each in a turn of its owner (EXEC-CONC-7); called in the program's turn, `done` runs in one.
    pub(crate) fn seal(self: &Arc<Self>, rows: RowsCopy, done: Box<dyn FnOnce(Sealed) + Send>) {
        let keys = self.records.keys();
        let records = Arc::new(Mutex::new(Vec::new()));
        let copied = Arc::clone(&records);
        let copy = move |kernel: &RuntimeKernel, key: &ProcessId| {
            let held = kernel.records.read_at(key.borrowed(), |record| RecordCopy {
                key: key.clone(),
                states: record.states.instances().cloned().collect(),
                frames: record.frames.iter().map(|(slot, frame)| (slot.clone(), frame.clone())).collect(),
            });
            if let Some(held) = held {
                copied.lock().push(held);
            }
        };
        self.across_owners(keys, copy, move || {
            let records = std::mem::take(&mut *records.lock());
            done(Sealed { rows, records });
        });
    }

    /// Put every record's trait instances and frames back as `sealed` holds them, each in a turn of its owner as
    /// [`Self::seal`] copies it; a record it never held ends empty. A process that ended is not made again
    /// (EXEC-CONC-11).
    pub(crate) fn unseal(self: &Arc<Self>, sealed: Arc<Sealed>, done: Box<dyn FnOnce() + Send>) {
        let held: HashMap<ProcessId, usize> = sealed.records.iter().enumerate().map(|(at, copy)| (copy.key.clone(), at)).collect();
        let mut keys: Vec<ProcessId> = held.keys().cloned().collect();
        let mut live = HashSet::new();
        for key in self.records.keys() {
            live.insert(key.clone());
            if !held.contains_key(&key) {
                keys.push(key);
            }
        }
        let restore = move |kernel: &RuntimeKernel, key: &ProcessId| {
            if !kernel.ended_before_restore(key, live.contains(key)) {
                kernel.restore_record(key, held.get(key).map(|at| &sealed.records[*at]));
            }
        };
        self.across_owners(keys, restore, done);
    }

    /// Whether `key`'s process ended before its restore turn; `was_live`: it had a record when the restore was asked.
    /// A row removed before that is not counted: the restore puts its stored row back.
    fn ended_before_restore(&self, key: &ProcessId, was_live: bool) -> bool {
        match key {
            ProcessId::Program => false,
            ProcessId::Session(id) | ProcessId::Part(id, _) => self.session_ended(id) || !self.records.holds(key.borrowed()),
            // A store driver holds no record.
            ProcessId::Driver(_) => false,
            ProcessId::StoreCall(..) => !self.records.holds(key.borrowed()),
            ProcessId::Row(..) => was_live && !self.records.holds(key.borrowed()),
        }
    }

    fn restore_record(&self, key: &ProcessId, copy: Option<&RecordCopy>) {
        self.records.restore_instances(key, copy.map_or(&[], |copy| copy.states.as_slice()));
        self.records.write_frames_with(key.borrowed(), |frames| {
            frames.retain(|_, _| false);
            for (slot, frame) in copy.into_iter().flat_map(|copy| &copy.frames) {
                frames.insert(slot.clone(), frame.clone());
            }
        });
    }

    /// `visit` for each key in a message of that key's process (the program's here, whose turn this is); `done` once all
    /// have run, in the program's process. A message dropped unrun drops `done`.
    fn across_owners(self: &Arc<Self>, keys: Vec<ProcessId>, visit: impl Fn(&RuntimeKernel, &ProcessId) + Send + Sync + 'static, done: impl FnOnce() + Send + 'static) {
        let (own, others): (Vec<_>, Vec<_>) = keys.into_iter().partition(|key| matches!(key, ProcessId::Program));
        for key in &own {
            visit(self, key);
        }
        if others.is_empty() {
            return done();
        }
        let visit = Arc::new(visit);
        let left = Arc::new(AtomicUsize::new(others.len()));
        let done = Arc::new(Mutex::new(Some(done)));
        for key in others {
            let (kernel, visit, left, done) = (Arc::clone(self), Arc::clone(&visit), Arc::clone(&left), Arc::clone(&done));
            self.post_process_run(key.clone(), Box::new(move |_| {
                visit(&kernel, &key);
                if left.fetch_sub(1, Ordering::SeqCst) == 1 {
                    let last = done.lock().take();
                    if let Some(done) = last {
                        in_owner(&kernel, None, move |_| done());
                    }
                }
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::owners::ProcCommand;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::session_key::SessionKey;
    use std::sync::mpsc;
    use std::time::Duration;

    fn sealed() -> Sealed {
        Sealed { rows: InMemoryEntityCache::new().copy_rows(), records: Vec::new() }
    }

    /// A served kernel whose process `key` has a record and is held.
    fn held_process(key: &ProcessId) -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.serve_here();
        kernel.records.write_states_with(key, |_| {});
        kernel.proc_command(&ProcCommand::Hold { id: key.clone() }, &ProcessId::Program).expect("held");
        kernel
    }

    fn release(kernel: &RuntimeKernel, key: &ProcessId) {
        kernel.proc_command(&ProcCommand::Release { id: key.clone() }, &ProcessId::Program).expect("released");
        kernel.settle_host_work();
    }

    fn sealing(kernel: &Arc<RuntimeKernel>) -> mpsc::Receiver<Vec<ProcessId>> {
        let (tx, rx) = mpsc::channel();
        kernel.seal(InMemoryEntityCache::new().copy_rows(), Box::new(move |sealed| tx.send(sealed.records.into_iter().map(|copy| copy.key).filter(|key| !matches!(key, ProcessId::Program)).collect()).expect("the test listens")));
        kernel.settle_host_work();
        rx
    }

    fn sealed_in_its_own_turn(key: ProcessId) {
        let kernel = held_process(&key);
        let copied = sealing(&kernel);
        assert!(copied.try_recv().is_err(), "a held process's record was copied outside its turn");
        release(&kernel, &key);
        assert_eq!(copied.recv_timeout(Duration::from_secs(5)), Ok(vec![key]));
    }

// Guards the snapshot half: red if the frame move is applied without the guest_snapshots edits.
    fn frame_comes_back(key: ProcessId) -> bool {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.serve_here();
        kernel.records.write_frames_with(key.borrowed(), |frames| frames.insert_at("T", "k", SharedEntity::empty_object()));
        let (tx, rx) = mpsc::channel();
        kernel.seal(InMemoryEntityCache::new().copy_rows(), Box::new(move |sealed| tx.send(sealed).expect("the test listens")));
        kernel.settle_host_work();
        let sealed = rx.recv_timeout(Duration::from_secs(5)).expect("sealed");
        kernel.records.write_frames_with(key.borrowed(), |frames| frames.retain(|_, _| false));
        kernel.unseal(Arc::new(sealed), Box::new(|| {}));
        kernel.settle_host_work();
        kernel.records.read_at(key.borrowed(), |record| record.frames.get_at("T", "k").is_some()).unwrap_or(false)
    }

    #[test]
    fn a_store_calls_frames_are_sealed_and_restored() {
        assert!(frame_comes_back(ProcessId::store_call("k")));
    }

    #[test]
    fn control_a_viewers_frames_are_sealed_and_restored() {
        assert!(frame_comes_back(ProcessId::viewer("ana")));
    }

    #[test]
    fn a_rows_record_is_sealed_in_the_rows_own_turn() {
        sealed_in_its_own_turn(ProcessId::row("T", "r"));
    }

    #[test]
    fn a_store_calls_record_is_sealed_in_its_own_turn() {
        sealed_in_its_own_turn(ProcessId::store_call("k"));
    }

    #[test]
    fn a_rows_record_is_restored_in_the_rows_own_turn() {
        let key = ProcessId::row("T", "r");
        let kernel = held_process(&key);
        let (tx, restored) = mpsc::channel();
        kernel.unseal(Arc::new(sealed()), Box::new(move || tx.send(()).expect("the test listens")));
        kernel.settle_host_work();
        assert!(restored.try_recv().is_err(), "a held row's record was restored outside its turn");
        release(&kernel, &key);
        assert_eq!(restored.recv_timeout(Duration::from_secs(5)), Ok(()));
    }

    #[test]
    fn control_an_unheld_rows_record_is_sealed_at_once() {
        let key = ProcessId::row("T", "r");
        let kernel = held_process(&key);
        release(&kernel, &key);
        assert_eq!(sealing(&kernel).recv_timeout(Duration::from_secs(5)), Ok(vec![key]));
    }

    fn state_of_ana() -> TraitState {
        TraitState {
            trait_name: "T".to_string(),
            current_state: "open".to_string(),
            entity_id: None,
            entity_data: None,
            data: Default::default(),
            entered_at: 0,
        }
    }

    /// A served kernel whose session "ana" is in `state_of_ana`, and a snapshot taken of it.
    fn sealed_ana() -> (Arc<RuntimeKernel>, ProcessId, Arc<Sealed>) {
        let key = ProcessId::from(&SessionKey::viewer("ana").expect("a viewer"));
        let kernel = held_process(&key);
        release(&kernel, &key);
        kernel.records.write_states_with(&key, |states| states.insert_state(state_of_ana()));
        let (tx, rx) = mpsc::channel();
        kernel.seal(InMemoryEntityCache::new().copy_rows(), Box::new(move |sealed| tx.send(sealed).expect("the test listens")));
        kernel.settle_host_work();
        let sealed = rx.recv_timeout(Duration::from_secs(5)).expect("sealed");
        (kernel, key, Arc::new(sealed))
    }

    fn restored(kernel: &Arc<RuntimeKernel>, sealed: Arc<Sealed>) {
        let (tx, rx) = mpsc::channel();
        kernel.unseal(sealed, Box::new(move || tx.send(()).expect("the test listens")));
        kernel.settle_host_work();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(()));
    }

    #[test]
    fn a_restore_never_recreates_a_session_that_ended() {
        let (kernel, key, sealed) = sealed_ana();
        assert!(kernel.request_session_end("ana"));
        let _ = kernel.program_turn().await_session_end("ana");
        assert!(kernel.session_ended("ana"));
        restored(&kernel, sealed);
        assert!(!kernel.records.holds(key.borrowed()), "the restore made the ended session's record again");
    }

    #[test]
    fn control_a_restore_puts_a_live_sessions_states_back() {
        let (kernel, key, sealed) = sealed_ana();
        kernel.records.write_states_with(&key, |states| states.clear_instances());
        restored(&kernel, sealed);
        assert_eq!(kernel.records.read_at(key.borrowed(), |record| record.states.instances().count()), Some(1));
    }

    #[test]
    fn two_kernels_each_mint_their_first_snapshot_id() {
        let (one, two) = (Snapshots::default(), Snapshots::default());
        assert_eq!(one.keep(sealed()), "snapshot-1");
        assert_eq!(two.keep(sealed()), "snapshot-1");
    }

    #[test]
    fn control_one_kernel_mints_increasing_ids() {
        let one = Snapshots::default();
        let first = one.keep(sealed());
        let second = one.keep(sealed());
        assert_eq!(first, "snapshot-1");
        assert_eq!(second, "snapshot-2");
    }
}
