//! A guest's sealed snapshots (`kernel/submit` `snapshot`, `restore`, `drop-snapshot`): a deep copy of the guest's in-memory
//! rows and of every trait instance's state and frame, held in a table the guest owns, so it ends with the guest and is
//! counted in the bytes the guest holds (EXEC-COST-2).
use super::dispatch_scope::ProcessKey;
use super::frame_table::FrameSlot;
use super::RuntimeKernel;
use crate::entity_source::RowsCopy;
use crate::shared_entity::SharedEntity;
use orbital_core_base::session_key::SessionKey;
use orbital_core_base::sync::Mutex;
use orbital_core_eval::state_machine::types::TraitState;
use std::collections::HashMap;
use std::sync::Arc;

/// What one process's record held: its trait instances and, for the program and a viewer, its frames.
pub(super) struct RecordCopy {
    key: ProcessKey,
    states: Vec<TraitState>,
    frames: Option<Vec<(FrameSlot, SharedEntity)>>,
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
            for ((trait_name, row), frame) in record.frames.iter().flatten() {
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

fn session_of(key: &ProcessKey) -> Option<SessionKey> {
    match key {
        ProcessKey::Program => Some(SessionKey::Program),
        ProcessKey::Session(id) => Some(SessionKey::Viewer(id.clone())),
        ProcessKey::Row(..) | ProcessKey::Frame(..) => None,
    }
}

impl RuntimeKernel {
    pub(crate) fn seal(&self, rows: RowsCopy) -> Sealed {
        let mut records = Vec::new();
        self.records.each(|key, record| {
            let frames = session_of(key).map(|_| record.frames.iter().map(|(slot, frame)| (slot.clone(), frame.clone())).collect());
            records.push(RecordCopy { key: key.clone(), states: record.states.instances().cloned().collect(), frames });
        });
        Sealed { rows, records }
    }

    /// Put every record's trait instances and frames back as `sealed` holds them; a record it never held ends empty.
    pub(crate) fn unseal(&self, sealed: &Sealed) {
        let mut present = Vec::new();
        self.records.each(|key, _| present.push(key.clone()));
        for key in present.iter().filter(|key| !sealed.records.iter().any(|copy| &copy.key == *key)) {
            self.records.write_states_with(key, |states| states.clear_instances());
            if let Some(session) = session_of(key) {
                self.records.write_frames_with(&session, |frames| frames.retain(|_, _| false));
            }
        }
        for copy in &sealed.records {
            self.records.write_states_with(&copy.key, |states| {
                states.clear_instances();
                for state in &copy.states {
                    states.insert_state(state.clone());
                }
            });
            if let (Some(session), Some(held)) = (session_of(&copy.key), &copy.frames) {
                self.records.write_frames_with(&session, |frames| {
                    frames.retain(|_, _| false);
                    for (slot, frame) in held {
                        frames.insert(slot.clone(), frame.clone());
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::InMemoryEntityCache;

    fn sealed() -> Sealed {
        Sealed { rows: InMemoryEntityCache::new().copy_rows(), records: Vec::new() }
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
