//! The kernel's entity frames, keyed by frame slot, each with the version of its last write: a repaint compares the
//! versions it last saw for an instance's slots and reads its `@entity` again only when one moved.

use crate::shared_entity::SharedEntity;
use orbital_core_base::value::Value;
use std::sync::Arc;
use std::borrow::Borrow;
use orbital_core_base::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Deref;

/// `(frame key, row id)`: the row id is the instance's own, for the table sits in its process's record.
pub(crate) type FrameSlot = (String, String);

/// A slot's two parts, so a table is searched without building the owned slot.
pub(crate) trait SlotKey {
    fn key(&self) -> &str;
    fn row(&self) -> &str;
}

impl SlotKey for FrameSlot {
    fn key(&self) -> &str {
        &self.0
    }

    fn row(&self) -> &str {
        &self.1
    }
}

impl SlotKey for (&str, &str) {
    fn key(&self) -> &str {
        self.0
    }

    fn row(&self) -> &str {
        self.1
    }
}

impl<'a> Borrow<dyn SlotKey + 'a> for FrameSlot {
    fn borrow(&self) -> &(dyn SlotKey + 'a) {
        self
    }
}

impl Hash for dyn SlotKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
        self.row().hash(state);
    }
}

impl PartialEq for dyn SlotKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key() && self.row() == other.row()
    }
}

impl Eq for dyn SlotKey + '_ {}

/// The value held at `(key, row)`, found without building the slot.
pub(crate) fn slot_get<'a, V>(map: &'a HashMap<FrameSlot, V>, key: &str, row: &str) -> Option<&'a V> {
    let parts = (key, row);
    map.get(&parts as &dyn SlotKey)
}

fn fields_addr(entity: &SharedEntity) -> Option<usize> {
    entity.fields().map(|f| f as *const _ as usize)
}

/// `defaults + row` for the store row a slot read last: a hit is the same row allocation under the same defaults.
struct RowMerge {
    row: Arc<Value>,
    defaults: SharedEntity,
    merged: SharedEntity,
}

#[derive(Default)]
pub(crate) struct FrameTable {
    frames: HashMap<FrameSlot, SharedEntity>,
    row_merges: HashMap<FrameSlot, RowMerge>,
    versions: HashMap<FrameSlot, u64>,
    next: u64,
}

impl Deref for FrameTable {
    type Target = HashMap<FrameSlot, SharedEntity>;

    fn deref(&self) -> &Self::Target {
        &self.frames
    }
}

impl FrameTable {
    pub(crate) fn insert(&mut self, slot: FrameSlot, frame: SharedEntity) {
        self.next += 1;
        match self.versions.get_mut(&slot) {
            Some(version) => *version = self.next,
            None => {
                self.versions.insert(slot.clone(), self.next);
            }
        }
        self.frames.insert(slot, frame);
    }

    pub(crate) fn get_at(&self, key: &str, row: &str) -> Option<&SharedEntity> {
        slot_get(&self.frames, key, row)
    }

    /// [`Self::insert`] for a slot named by its parts: an owned slot is built only for a frame the table did not hold.
    pub(crate) fn insert_at(&mut self, key: &str, row: &str, frame: SharedEntity) {
        self.next += 1;
        let parts = (key, row);
        match self.versions.get_mut(&parts as &dyn SlotKey) {
            Some(version) => *version = self.next,
            None => {
                self.versions.insert((key.to_string(), row.to_string()), self.next);
            }
        }
        match self.frames.get_mut(&parts as &dyn SlotKey) {
            Some(held) => *held = frame,
            None => {
                self.frames.insert((key.to_string(), row.to_string()), frame);
            }
        }
    }

    pub(crate) fn remove_at(&mut self, key: &str, row: &str) -> Option<SharedEntity> {
        let parts = (key, row);
        self.row_merges.remove(&parts as &dyn SlotKey);
        self.versions.remove(&parts as &dyn SlotKey);
        self.frames.remove(&parts as &dyn SlotKey)
    }

    pub(crate) fn remove(&mut self, slot: &FrameSlot) -> Option<SharedEntity> {
        self.row_merges.remove(slot);
        self.versions.remove(slot);
        self.frames.remove(slot)
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&FrameSlot, &SharedEntity) -> bool) {
        self.frames.retain(|slot, frame| keep(slot, frame));
        let frames = &self.frames;
        self.versions.retain(|slot, _| frames.contains_key(slot));
        self.row_merges.retain(|slot, _| frames.contains_key(slot));
    }

    /// The `defaults + row` merge the slot kept for this very `row` allocation under these very `defaults`.
    pub(crate) fn row_merge_at(&self, key: &str, entity_id: &str, row: &Arc<Value>, defaults: &SharedEntity) -> Option<SharedEntity> {
        let held = slot_get(&self.row_merges, key, entity_id)?;
        (Arc::ptr_eq(&held.row, row) && fields_addr(&held.defaults) == fields_addr(defaults)).then(|| held.merged.clone())
    }

    pub(crate) fn keep_row_merge_at(&mut self, key: &str, entity_id: &str, row: Arc<Value>, defaults: SharedEntity, merged: SharedEntity) {
        let entry = RowMerge { row, defaults, merged };
        let parts = (key, entity_id);
        match self.row_merges.get_mut(&parts as &dyn SlotKey) {
            Some(held) => *held = entry,
            None => {
                self.row_merges.insert((key.to_string(), entity_id.to_string()), entry);
            }
        }
    }

    /// The version of `slot`'s last write, `None` when it holds no frame.
    #[cfg(test)]
    pub(crate) fn version(&self, slot: &FrameSlot) -> Option<u64> {
        self.versions.get(slot).copied()
    }

    pub(crate) fn version_at(&self, key: &str, row: &str) -> Option<u64> {
        slot_get(&self.versions, key, row).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(t: &str) -> FrameSlot {
        (t.to_string(), "singleton".to_string())
    }

    #[test]
    fn every_write_moves_its_slot_version_and_no_other() {
        let mut table = FrameTable::default();
        table.insert(slot("A"), SharedEntity::empty_object());
        table.insert(slot("B"), SharedEntity::empty_object());
        let (a, b) = (table.version(&slot("A")), table.version(&slot("B")));
        table.insert(slot("A"), SharedEntity::empty_object());
        assert_ne!(table.version(&slot("A")), a, "a write moves the slot's version");
        assert_eq!(table.version(&slot("B")), b, "control: a slot nothing wrote keeps its version");
        assert!(table.contains_key(&slot("A")), "reads see the frames");
    }

    #[test]
    fn a_removed_or_dropped_frame_has_no_version() {
        let mut table = FrameTable::default();
        table.insert(slot("A"), SharedEntity::empty_object());
        table.insert(slot("B"), SharedEntity::empty_object());
        table.remove(&slot("A"));
        table.retain(|s, _| *s != slot("B"));
        assert_eq!(table.version(&slot("A")), None);
        assert_eq!(table.version(&slot("B")), None);
        assert!(table.versions.is_empty(), "a version lives only as long as its frame, so a server keeps none for ended sessions");
    }

    #[test]
    fn a_frame_is_found_and_replaced_by_its_parts() {
        let mut table = FrameTable::default();
        table.insert_at("A", "r1", SharedEntity::empty_object());
        let first = table.version_at("A", "r1");
        table.insert_at("A", "r1", SharedEntity::empty_object());
        assert_ne!(table.version_at("A", "r1"), first, "a write moves the version of the frame it replaced");
        assert_eq!(table.len(), 1, "control: the replaced frame did not leave a second slot");
        assert!(table.get_at("A", "r2").is_none(), "control: another row has no frame");
        assert!(table.remove_at("A", "r1").is_some());
        assert!(table.version_at("A", "r1").is_none());
    }

    #[test]
    fn a_row_merge_is_kept_per_slot_for_the_same_row_and_dropped_with_its_frame() {
        let mut table = FrameTable::default();
        let row = Arc::new(Value::Null);
        let defaults = SharedEntity::empty_object();
        table.insert_at("A", "r1", SharedEntity::empty_object());
        table.keep_row_merge_at("A", "r1", row.clone(), defaults.clone(), SharedEntity::empty_object());
        assert!(table.row_merge_at("A", "r1", &row, &defaults).is_some());
        assert!(table.row_merge_at("A", "r1", &Arc::new(Value::Null), &defaults).is_none(), "control: another allocation misses");
        assert!(table.row_merge_at("B", "r1", &row, &defaults).is_none(), "control: another slot misses");
        table.remove_at("A", "r1");
        assert!(table.row_merge_at("A", "r1", &row, &defaults).is_none());
    }
}
