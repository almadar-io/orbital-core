//! The kernel's entity frames, keyed by frame slot, each with the version of its last write: a repaint compares the
//! versions it last saw for an instance's slots and reads its `@entity` again only when one moved.

use crate::shared_entity::SharedEntity;
use orbital_core_base::value::Value;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;

pub(crate) type FrameSlot = (String, String);

#[derive(Default)]
pub(crate) struct FrameTable {
    frames: HashMap<FrameSlot, SharedEntity>,
    versions: HashMap<FrameSlot, u64>,
    next: u64,
    /// Bumped when something every frame reads changes (the registered entity defaults).
    epoch: u64,
    /// Each framed slot's last read `@entity`, with what it was read from: it lives as long as the slot's frame.
    reads: orbital_core_base::sync::Mutex<HashMap<FrameSlot, EntityRead>>,
}

/// What one read of a framed slot's `@entity` was made from: the frame versions (its own, and the trait's own
/// `@intrinsic` frame), the epoch, and the row the store handed out.
#[derive(Clone)]
pub(crate) struct ReadFrom {
    pub version: u64,
    pub own: Option<Option<u64>>,
    pub epoch: u64,
    pub row: Option<Arc<Value>>,
}

impl PartialEq for ReadFrom {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.own == other.own
            && self.epoch == other.epoch
            && match (&self.row, &other.row) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

struct EntityRead {
    from: ReadFrom,
    entity: SharedEntity,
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

    pub(crate) fn remove(&mut self, slot: &FrameSlot) -> Option<SharedEntity> {
        self.versions.remove(slot);
        self.reads.get_mut().remove(slot);
        self.frames.remove(slot)
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&FrameSlot, &SharedEntity) -> bool) {
        self.frames.retain(|slot, frame| keep(slot, frame));
        let frames = &self.frames;
        self.versions.retain(|slot, _| frames.contains_key(slot));
        self.reads.get_mut().retain(|slot, _| frames.contains_key(slot));
    }

    /// The `@entity` last read for `slot` when it was read from exactly `from`.
    pub(crate) fn read_from(&self, slot: &FrameSlot, from: &ReadFrom) -> Option<SharedEntity> {
        self.reads.lock().get(slot).filter(|read| read.from == *from).map(|read| read.entity.clone())
    }

    /// Keep `entity` as `slot`'s read from `from`, while the slot holds a frame.
    pub(crate) fn remember_read(&self, slot: &FrameSlot, from: ReadFrom, entity: &SharedEntity) {
        if self.frames.contains_key(slot) {
            self.reads.lock().insert(slot.clone(), EntityRead { from, entity: entity.clone() });
        }
    }

    /// The version of `slot`'s last write, `None` when it holds no frame.
    pub(crate) fn version(&self, slot: &FrameSlot) -> Option<u64> {
        self.versions.get(slot).copied()
    }

    /// Record that every slot reads something new.
    pub(crate) fn mark_all(&mut self) {
        self.epoch += 1;
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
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

    fn from(table: &FrameTable, s: &FrameSlot, row: Option<Arc<Value>>) -> ReadFrom {
        ReadFrom { version: table.version(s).unwrap_or(0), own: None, epoch: table.epoch(), row }
    }

    #[test]
    fn a_read_is_kept_while_its_frame_version_epoch_and_row_hold() {
        let mut table = FrameTable::default();
        table.insert(slot("A"), SharedEntity::empty_object());
        let row = Arc::new(Value::Null);
        let read = SharedEntity::empty_object();
        table.remember_read(&slot("A"), from(&table, &slot("A"), Some(row.clone())), &read);
        assert!(table.read_from(&slot("A"), &from(&table, &slot("A"), Some(row.clone()))).is_some(), "the same frame, epoch and row read the kept entity");
        assert!(table.read_from(&slot("A"), &from(&table, &slot("A"), Some(Arc::new(Value::Null)))).is_none(), "control: another row allocation reads anew");
        table.mark_all();
        assert!(table.read_from(&slot("A"), &from(&table, &slot("A"), Some(row.clone()))).is_none(), "a new epoch reads anew");
        table.remember_read(&slot("A"), from(&table, &slot("A"), Some(row.clone())), &read);
        table.insert(slot("A"), SharedEntity::empty_object());
        assert!(table.read_from(&slot("A"), &from(&table, &slot("A"), Some(row.clone()))).is_none(), "a frame write reads anew");
    }

    #[test]
    fn a_kept_read_lives_only_as_long_as_its_frame() {
        let mut table = FrameTable::default();
        let read = SharedEntity::empty_object();
        table.remember_read(&slot("A"), from(&table, &slot("A"), None), &read);
        assert!(table.reads.lock().is_empty(), "a slot with no frame keeps no read");
        table.insert(slot("A"), SharedEntity::empty_object());
        table.insert(slot("B"), SharedEntity::empty_object());
        table.remember_read(&slot("A"), from(&table, &slot("A"), None), &read);
        table.remember_read(&slot("B"), from(&table, &slot("B"), None), &read);
        table.remove(&slot("A"));
        table.retain(|s, _| *s != slot("B"));
        assert!(table.reads.lock().is_empty(), "a removed or dropped frame drops its read");
    }

    #[test]
    fn marking_all_moves_the_epoch() {
        let mut table = FrameTable::default();
        let before = table.epoch();
        table.mark_all();
        assert_ne!(table.epoch(), before);
    }
}
