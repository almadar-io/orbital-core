//! Trait frames: how a trait's row is keyed, read, written, snapshotted and restored, and its state.

use super::*;

impl RuntimeKernel {
    /// The key of the frame `trait_name` reads: its own name, or the shared entity's group key.
    pub fn trait_frame_key(&self, trait_name: &str) -> String {
        let entity_type = self
            .registry.trait_definitions
            .read()
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string());
        self.frame_key_for(trait_name, &entity_type).into_owned()
    }

    /// The key of the frame `trait_name` reads when it is bound to `entity_type`.
    pub(super) fn frame_key_for<'a>(&self, trait_name: &'a str, entity_type: &str) -> std::borrow::Cow<'a, str> {
        if self.entity_is_shared(entity_type) {
            std::borrow::Cow::Owned(format!("{SHARED_FRAME_PREFIX}{entity_type}"))
        } else {
            std::borrow::Cow::Borrowed(trait_name)
        }
    }

    pub(super) fn with_frames<R>(&self, f: impl FnOnce(&frame_table::FrameTable) -> R) -> R {
        self.turn_here().with_frames(f)
    }

    pub(super) fn with_frames_mut<R>(&self, f: impl FnOnce(&mut frame_table::FrameTable) -> R) -> R {
        self.turn_here().with_frames_mut(f)
    }

    pub(super) fn carried_row(&self, key: &str, row: &str) -> Option<String> {
        self.turn_here().carried_row(key, row)
    }

    pub(super) fn set_carried_row(&self, slot: (String, String), id: Option<String>) {
        self.turn_here().set_carried_row(slot, id)
    }

    /// Whether `trait_name` reads its entity's one `[shared]` frame.
    pub fn reads_shared_frame(&self, trait_name: &str) -> bool {
        let entity_type = self
            .registry.trait_definitions
            .read()
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string());
        self.registry.entity_definitions
            .read()
            .get(&entity_type)
            .is_some_and(|d| d.shared)
    }

    /// `(frame key, entity id)` of `trait_name`'s frame (Runtime Spec Clause 2.3).
    pub(super) fn frame_slot(&self, trait_name: &str, entity_type: &str, entity_id: &str) -> (String, String) {
        let mut slot = (String::new(), String::new());
        frame_slot_into(&mut slot, trait_name, entity_type, entity_id, self.entity_is_shared(entity_type));
        slot
    }

    /// Whether `entity_type` is `[shared]`: its traits read one group frame.
    pub(super) fn entity_is_shared(&self, entity_type: &str) -> bool {
        self.registry.entity_definitions.read().get(entity_type).is_some_and(|d| d.shared)
    }

    /// The `@intrinsic` field names of `entity_type` when it is `[shared]` and declares any: those fields are each
    /// trait's own frame (G-ORB-540), never the one `$shared::<Entity>` frame.
    pub(super) fn shared_intrinsic_fields(&self, entity_type: &str) -> Option<Vec<String>> {
        let defs = self.registry.entity_definitions.read();
        let def = defs.get(entity_type).filter(|d| d.shared)?;
        let names = crate::entity_access::intrinsic_field_names(def);
        (!names.is_empty()).then_some(names)
    }

    /// The slot holding `trait_name`'s own `@intrinsic` fields of a `[shared]` entity: the trait's own frame key.
    pub(super) fn own_frame_slot(&self, trait_name: &str, entity_id: &str) -> (String, String) {
        (trait_name.to_string(), entity_id.to_string())
    }

    /// `fields` split into what the `[shared]` frame holds and what `trait_name`'s own frame holds.
    pub(super) fn split_intrinsic(&self, entity_type: &str, fields: &SharedEntity) -> Option<(SharedEntity, SharedEntity)> {
        let intrinsic = self.shared_intrinsic_fields(entity_type)?;
        let all = fields.fields()?;
        let (mut shared, mut own) = (SharedEntity::empty_object(), SharedEntity::empty_object());
        for (name, value) in all.iter() {
            let side = if intrinsic.iter().any(|n| n == name.as_str()) { &mut own } else { &mut shared };
            side.set_field(name.clone(), (**value).clone());
        }
        Some((shared, own))
    }

    pub(super) fn held_state(&self, trait_name: &str, row: &str) -> Option<TraitState> {
        self.turn_here().held_state(trait_name, row)
    }

    pub(super) fn with_held_state<R>(&self, trait_name: &str, row: &str, f: impl FnOnce(&TraitState) -> R) -> Option<R> {
        self.turn_here().with_held_state(trait_name, row, f)
    }

    pub(super) fn remove_instance(&self, trait_name: &str, row: &str) {
        self.turn_here().remove_instance(trait_name, row)
    }

    pub(crate) fn session_instance_id(&self, held_key: Option<&str>) -> Option<Option<String>> {
        self.turn_here().session_instance_id(held_key)
    }

    pub(super) fn session_eid(&self, entity_id: &str) -> String {
        self.turn_here().session_eid(entity_id)
    }

    pub(super) fn read_trait_entity(
        &self,
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> SharedEntity {
        self.turn_here().read_trait_entity(trait_name, entity_type, entity_id)
    }

    pub(super) fn read_trait_entity_at(
        &self,
        slot: &(String, String),
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> SharedEntity {
        self.turn_here().read_trait_entity_at(slot, trait_name, entity_type, entity_id)
    }

    fn read_entity_under(&self, key: &str, trait_name: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        self.turn_here().read_entity_under(key, trait_name, entity_type, entity_id)
    }

    /// `entity` as a step in the frame of store ask `entity_id` reads it: with the ask key as its `id` when it has none,
    /// in the step's view only (EXEC-STORE-4).
    pub(super) fn with_store_ask_id(&self, entity: SharedEntity, entity_id: &str) -> SharedEntity {
        if !self.is_store_ask_frame(entity_id) {
            return entity;
        }
        if entity.fields().is_some_and(|fields| fields.get("id").is_some_and(|id| !id.is_null())) {
            return entity;
        }
        let mut id = SharedEntity::empty_object();
        id.set_field("id".to_string(), Value::string(entity_id));
        entity.merged(&id)
    }

    pub(super) fn unframed_trait_entity(&self, trait_name: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        self.turn_here().unframed_trait_entity(trait_name, entity_type, entity_id)
    }

    pub(super) fn instance_row_at(&self, slot: &(String, String), entity_type: &str, entity_id: &str) -> Option<Arc<Value>> {
        self.turn_here().instance_row_at(slot, entity_type, entity_id)
    }

    fn unframed_entity_under(&self, key: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        self.turn_here().unframed_entity_under(key, entity_type, entity_id)
    }

    fn stamp_new_instance(&self, key: &str, entity_type: &str, entity_id: &str) {
        self.turn_here().stamp_new_instance(key, entity_type, entity_id)
    }

    pub(super) fn step_entity_view(&self, trait_name: &str, entity_id: &str) -> Value {
        self.turn_here().step_entity_view(trait_name, entity_id)
    }

    pub(super) fn step_frame(&self, trait_name: &str, entity_id: &str) -> SharedEntity {
        self.turn_here().step_frame(trait_name, entity_id)
    }

    pub(super) fn write_trait_frame(
        &self,
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
        writes: &SharedEntity,
    ) {
        self.turn_here().write_trait_frame(trait_name, entity_type, entity_id, writes)
    }

    pub fn snapshot_trait(&self, trait_name: &str, entity_id: Option<&str>) -> TraitSnapshot {
        self.turn_here().snapshot_trait(trait_name, entity_id)
    }

    pub fn restore_trait(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        snapshot: TraitSnapshot,
    ) {
        self.turn_here().restore_trait(trait_name, entity_id, snapshot)
    }

    pub fn trait_snapshot(
        &self,
        entity_id: Option<&str>,
    ) -> BTreeMap<String, (String, DispatchMode)> {
        self.turn_here().trait_snapshot(entity_id)
    }

    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> Option<TraitState> {
        self.turn_here().get_state(trait_name, entity_id)
    }

    pub(super) fn entry_ms(&self) -> i64 {
        self.turn_here().entry_ms()
    }

    pub(super) fn stamp_now(&self) -> f64 {
        self.turn_here().stamp_now()
    }

    pub fn reset_state(&self, trait_name: &str, entity_id: Option<&str>) {
        self.turn_here().reset_state(trait_name, entity_id)
    }

    pub(super) fn current_state_name(&self, trait_name: &str, entity_id: Option<&str>) -> String {
        self.turn_here().current_state_name(trait_name, entity_id)
    }

    /// Get the initial state for a trait.
    pub fn get_initial_state(&self, trait_name: &str) -> Option<String> {
        let schemas = self.registry.schemas.read();

        for schema in schemas.values() {
            for orbital in &schema.orbitals {
                for trait_ref in &orbital.traits {
                    if let Some(name) = trait_ref.trait_name() {
                        if name == trait_name {
                            if let TraitReference::Inline(trait_def) = trait_ref {
                                let sm = &trait_def.state_machine;
                                for state in &sm.states {
                                    if state.is_initial.unwrap_or(false) {
                                        return Some(state.name.clone());
                                    }
                                }
                                if let Some(first_state) = sm.states.first() {
                                    return Some(first_state.clone().name);
                                }
                            }
                        }
                    }
                }
            }
        }

        None
    }
}

impl crate::kernel::Turn<'_> {
    /// `f` over this thread's session's frame table: an empty one when the session holds none.
    pub(super) fn with_frames<R>(&self, f: impl FnOnce(&frame_table::FrameTable) -> R) -> R {
        match self.session_key() {
            Some(session) => self.records.read_or_empty(&session, |record| f(&record.frames)),
            None => f(&frame_table::FrameTable::default()),
        }
    }

    /// `f` over this thread's session's frame table, which it holds the record to write.
    pub(super) fn with_frames_mut<R>(&self, f: impl FnOnce(&mut frame_table::FrameTable) -> R) -> R {
        match self.session_key() {
            Some(session) => self.records.write(&session, |record| f(&mut record.frames)),
            None => f(&mut frame_table::FrameTable::default()),
        }
    }

    /// The row id a carried row named for the frame at `(key, row)` in this thread's session, if one did.
    pub(super) fn carried_row(&self, key: &str, row: &str) -> Option<String> {
        let session = self.session_key()?;
        self.records.read_or_empty(&session, |record| frame_table::slot_get(&record.carried_rows, key, row).cloned())
    }

    /// Note that the frame at `slot` reads the row `id` named, or that it reads its own.
    pub(super) fn set_carried_row(&self, slot: (String, String), id: Option<String>) {
        if let Some(session) = self.session_key() {
            self.records.write(&session, |record| match id {
                Some(id) => record.carried_rows.insert(slot, id),
                None => record.carried_rows.remove(&slot),
            });
        }
    }

    /// `trait_name`'s instance `row`, copied. It lives in the record of the process that owns the row, keyed by trait and
    /// row alone (see [`Self::row_process`]).
    pub(super) fn held_state(&self, trait_name: &str, row: &str) -> Option<TraitState> {
        self.with_row_process(trait_name, row, |process| self.records.state_in(process, trait_name, row)).flatten()
    }

    /// `f` over `trait_name`'s instance `row` when it is held.
    pub(super) fn with_held_state<R>(&self, trait_name: &str, row: &str, f: impl FnOnce(&TraitState) -> R) -> Option<R> {
        self.with_row_process(trait_name, row, |process| self.records.read_at(process, |record| record.states.get_state(trait_name, Some(row)).map(f)))
            .flatten()
            .flatten()
    }

    /// `trait_name`'s instance `row` goes from the record that holds it.
    pub(super) fn remove_instance(&self, trait_name: &str, row: &str) {
        self.with_row_process(trait_name, row, |process| self.records.remove_state(process, trait_name, row));
    }

    /// The instance's own entity id when it belongs to the current session, else `None`.
    pub(crate) fn session_instance_id(&self, held_key: Option<&str>) -> Option<Option<String>> {
        let session = self.thread_session();
        match (held_key, session) {
            (Some(key), Some(session)) => match split_held_key(key) {
                (entity, Some(owner)) if owner == escape_key_part(&session) => Some(Some(unescape_key_part(entity).into_owned())),
                _ => None,
            },
            (Some(key), None) => match split_held_key(key) {
                (entity, None) => Some(Some(unescape_key_part(entity).into_owned())),
                (_, Some(_)) => None,
            },
            (None, None) => Some(None),
            (None, Some(_)) => None,
        }
    }

    /// `entity_id` as the current session's frames key it: unchanged in the program session.
    pub(super) fn session_eid(&self, entity_id: &str) -> String {
        let session = self.thread_session();
        let mut eid = String::with_capacity(session_eid_len(entity_id, session.as_deref()));
        push_session_eid(&mut eid, entity_id, session.as_deref());
        eid
    }

    /// A trait's `@entity`: declared field defaults, then its row, then its frame.
    pub(super) fn read_trait_entity(
        &self,
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> SharedEntity {
        self.read_entity_under(&self.frame_key_for(trait_name, entity_type), trait_name, entity_type, entity_id)
    }

    /// [`Self::read_trait_entity`] for the frame slot already found.
    pub(super) fn read_trait_entity_at(
        &self,
        slot: &(String, String),
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> SharedEntity {
        self.read_entity_under(&slot.0, trait_name, entity_type, entity_id)
    }

    /// A trait's `@entity` with its frame found under `key`.
    fn read_entity_under(&self, key: &str, trait_name: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        self.stamp_new_instance(key, entity_type, entity_id);
        let frame = self.with_frames(|frames| frames.get_at(key, entity_id).cloned()).unwrap_or_default();
        let entity = self.unframed_entity_under(key, entity_type, entity_id).merged(&frame);
        if self.shared_intrinsic_fields(entity_type).is_some() {
            let own = self.with_frames(|frames| frames.get_at(trait_name, entity_id).cloned()).unwrap_or_default();
            return entity.merged(&own);
        }
        entity
    }

    /// A trait's `@entity` before any frame: declared field defaults, then its row.
    pub(super) fn unframed_trait_entity(&self, trait_name: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        self.unframed_entity_under(&self.frame_key_for(trait_name, entity_type), entity_type, entity_id)
    }

    /// The store row the instance at frame `slot` reads under its frame, as the store holds it.
    pub(super) fn instance_row_at(&self, slot: &(String, String), entity_type: &str, entity_id: &str) -> Option<Arc<Value>> {
        let carried = self.carried_row(&slot.0, &slot.1);
        let row_id = carried.as_deref().unwrap_or(store_row_id(entity_id));
        self.step_io().read(entity_type, row_id).ok()
    }

    /// [`Self::unframed_trait_entity`] for the frame found under `key`.
    fn unframed_entity_under(&self, key: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        let defaults = self
            .registry.entity_defaults
            .read()
            .get(entity_type)
            .cloned()
            .unwrap_or_default();
        let row_id = self.carried_row(key, entity_id);
        let row = self
            .step_io()
            .read(entity_type, row_id.as_deref().unwrap_or(store_row_id(entity_id)))
            .ok()
            .map(|row| SharedEntity::from_value_ref(&row))
            .unwrap_or_default();
        defaults.merged(&row)
    }

    /// A `[runtime]` instance's `@now` defaults its row does not hold, resolved once on the step's clock when its frame
    /// first exists and kept in that frame, so a read before the first write and every later read show one instant.
    fn stamp_new_instance(&self, key: &str, entity_type: &str, entity_id: &str) {
        let Some(def) = self
            .registry.entity_definitions
            .read()
            .get(entity_type)
            .filter(|def| crate::entity_access::has_runtime_now_defaults(def))
            .cloned()
        else {
            return;
        };
        if self.with_frames(|frames| frames.get_at(key, entity_id).is_some()) {
            return;
        }
        let stamps = crate::entity_access::now_defaults(&def);
        let unframed = self.unframed_entity_under(key, entity_type, entity_id);
        let now = self.scratch().dispatch_now.read().unwrap_or_else(|| self.clock_now());
        let mut stamp = SharedEntity::empty_object();
        for (name, shape) in stamps {
            if unframed.get(&name).is_none_or(|held| held.is_null()) {
                stamp.set_field(name, shape.value(now));
            }
        }
        if stamp.fields().is_none_or(|fields| fields.is_empty()) {
            return;
        }
        self.with_frames_mut(|frames| {
            if frames.get_at(key, entity_id).is_none() {
                frames.insert_at(key, entity_id, stamp);
            }
        });
    }

    /// The `@entity` a step of `trait_name` would read now, for the cascade's visit key.
    pub(super) fn step_entity_view(&self, trait_name: &str, entity_id: &str) -> Value {
        self.step_frame(trait_name, entity_id).to_value()
    }

    /// The trait's `@entity` as the step about to run reads it, as the kernel holds it.
    pub(super) fn step_frame(&self, trait_name: &str, entity_id: &str) -> SharedEntity {
        let entity_type = self
            .registry.trait_definitions
            .read()
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string());
        self.read_trait_entity(trait_name, &entity_type, entity_id)
    }

    /// Merge `set` writes into a trait's frame; the row store is never touched.
    pub(super) fn write_trait_frame(
        &self,
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
        writes: &SharedEntity,
    ) {
        let split = self.split_intrinsic(entity_type, writes);
        let (shared_writes, own_writes) = match &split {
            Some((shared, own)) => (shared, Some(own)),
            None => (writes, None),
        };
        let key = self.frame_key_for(trait_name, entity_type);
        self.stamp_new_instance(&key, entity_type, entity_id);
        // A client's local write is a prediction of the dispatch running now, or acknowledged at once (EXEC-DIST-7a).
        let track = self.inbound_views.tracking();
        let mut noted: Vec<((String, String), Option<SharedEntity>, SharedEntity)> = Vec::new();
        self.with_frames_mut(|frames| {
            if shared_writes.fields().is_some_and(|f| !f.is_empty()) || own_writes.is_none() {
                let before = frames.get_at(&key, entity_id).cloned();
                if track {
                    noted.push(((key.to_string(), entity_id.to_string()), before.clone(), shared_writes.clone()));
                }
                let merged = before.unwrap_or_default().merged(shared_writes);
                frames.insert_at(&key, entity_id, merged);
            }
            if let Some(own_writes) = own_writes.filter(|own| own.fields().is_some_and(|f| !f.is_empty())) {
                let before = frames.get_at(trait_name, entity_id).cloned();
                if track {
                    noted.push(((trait_name.to_string(), entity_id.to_string()), before.clone(), own_writes.clone()));
                }
                let merged = before.unwrap_or_default().merged(own_writes);
                frames.insert_at(trait_name, entity_id, merged);
            }
        });
        let fields = |entity: &SharedEntity| entity.to_value().as_object().cloned();
        for (slot, before, written) in noted {
            self.inbound_views.note_write(self.client_frame_key(&slot), before.as_ref().and_then(fields), fields(&written).unwrap_or_default());
        }
    }

    /// Capture a trait instance's current state + entity frame, for
    /// `RuntimeOptimistic` rollback (`restore_trait`) when a caller's
    /// optimistic local commit disagrees with (or errors against) the
    /// server's response.
    ///
    /// Lock order (documented once, honored by every kernel method that reads
    /// more than one of these): **a process's record before the registry
    /// (`trait_definitions`) before `entity_source`**, and at most one record at
    /// a time (`process_event` holds a record only to read the instance's
    /// state and to commit the chosen state, and evaluates its guards with
    /// none held). `snapshot_trait`/`restore_trait` never hold more than one
    /// of these at a time (each `.read()`/`.write()` call is a temporary,
    /// dropped before the next is taken), so they trivially satisfy the order
    /// and can never deadlock against a concurrent `dispatch`/`process_event`.
    pub fn snapshot_trait(&self, trait_name: &str, entity_id: Option<&str>) -> TraitSnapshot {
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let state = self.with_held_state(trait_name, eid, |state| state.current_state.clone()).unwrap_or_default();
        let entity_type = self
            .registry.trait_definitions
            .read()
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string());
        let key = self.frame_key_for(trait_name, &entity_type);
        let intrinsic = self.shared_intrinsic_fields(&entity_type).is_some();
        let entity = self.with_frames(|frames| {
            let shared = frames.get_at(&key, eid);
            let own = intrinsic.then(|| frames.get_at(trait_name, eid)).flatten();
            match (shared, own) {
                (None, None) => Value::Null,
                (Some(shared), None) => shared.to_value(),
                (None, Some(own)) => own.to_value(),
                (Some(shared), Some(own)) => shared.merged(own).to_value(),
            }
        });
        TraitSnapshot { state, entity }
    }

    /// Restore a trait instance to a prior [`TraitSnapshot`] — the
    /// `RuntimeOptimistic` rollback path. Write-through in the SAME lock order
    /// `snapshot_trait` reads them (the record then `entity_source`,
    /// the registry read only to resolve the entity type). A REPLACE of
    /// the entity, not the usual merge `EntitySource::write` performs — the
    /// optimistic commit may have ADDED fields since the snapshot that the
    /// rollback must remove, which a merge would silently keep.
    ///
    /// A bound trait's render of the rolled-back entity is stale from here: the next
    /// [`Self::rerender_stale`] repaints it (the web repaints from the restored store snapshot).
    /// Restore itself consumes nothing, so a caller with no response to carry it loses no repaint.
    pub fn restore_trait(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        snapshot: TraitSnapshot,
    ) {
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
        if !snapshot.state.is_empty() {
            let now_ms = self.entry_ms();
            let _ = self.create_instance_then(trait_name, eid, now_ms, |state| state.transition_to(&snapshot.state, now_ms));
        }
        let entity_type = self
            .registry.trait_definitions
            .read()
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string());
        // REPLACE the frame, never merge: the optimistic commit may have added
        // fields a merge would keep. A `Null` snapshot means there was no frame.
        let key = self.frame_key_for(trait_name, &entity_type);
        let restored = SharedEntity::from_value(snapshot.entity);
        let split = self.split_intrinsic(&entity_type, &restored).or_else(|| {
            (restored.is_null() && self.shared_intrinsic_fields(&entity_type).is_some())
                .then(|| (SharedEntity::empty_object(), SharedEntity::empty_object()))
        });
        self.with_frames_mut(|frames| {
            if let Some((shared, own)) = split {
                for (key, part) in [(&*key, shared), (trait_name, own)] {
                    if part.fields().is_some_and(|f| !f.is_empty()) {
                        frames.insert_at(key, eid, part);
                    } else {
                        frames.remove_at(key, eid);
                    }
                }
            } else if restored.is_null() {
                frames.remove_at(&key, eid);
            } else {
                frames.insert_at(&key, eid, restored);
            }
        });
    }

    /// Every registered trait's state (its initial one while untouched) and derived dispatch mode.
    pub fn trait_snapshot(
        &self,
        entity_id: Option<&str>,
    ) -> BTreeMap<String, (String, DispatchMode)> {
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let defs: Vec<Arc<TraitDefinition>> =
            self.registry.trait_definitions.read().values().cloned().collect();
        defs.iter()
            .map(|def| {
                let state = self.current_state_name(&def.name, Some(eid));
                (def.name.clone(), (state, self.dispatch_mode_of(def)))
            })
            .collect()
    }

    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> Option<TraitState> {
        self.held_state(trait_name, entity_id.unwrap_or(RUNTIME_SINGLETON))
    }

    /// The instant a state is entered at: the in-flight dispatch's stamp, else the kernel clock, so every entry (a seed,
    /// a restore, a client adoption, a reset) reads the clock the ticks that bound the state read (EXEC-TICK-8).
    pub(super) fn entry_ms(&self) -> i64 {
        self.stamp_now() as i64
    }

    /// The in-flight dispatch's `now` stamp, else the kernel clock.
    pub(super) fn stamp_now(&self) -> f64 {
        self.scratch().dispatch_now.read().unwrap_or_else(|| self.clock_now())
    }

    /// Reset a trait instance to its initial state.
    pub fn reset_state(&self, trait_name: &str, entity_id: Option<&str>) {
        let row = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let now_ms = self.entry_ms();
        let Some(trait_def) = self.registry.trait_definitions.read().get(trait_name).cloned() else {
            return;
        };
        let _ = self.with_row_process(trait_name, row, |process| {
            self.records.write_existing(process, |record| record.states.reset_trait(&trait_def, Some(row), now_ms))
        });
    }

    /// The state a trait instance is in now, or the one it will be created in; empty for an unknown trait.
    pub(super) fn current_state_name(&self, trait_name: &str, entity_id: Option<&str>) -> String {
        if let Some(state) = self.with_held_state(trait_name, entity_id.unwrap_or(RUNTIME_SINGLETON), |state| state.current_state.clone()) {
            return state;
        }
        self.registry.trait_definitions
            .read()
            .get(trait_name)
            .and_then(|d| {
                orbital_core_eval::state_machine::core::StateMachineCore::get_trait_initial_state(d)
            })
            .map(str::to_string)
            .unwrap_or_default()
    }
}

/// The one rule of a frame slot (Runtime Spec Clause 2.3): the `[shared]` entity's group key or the trait's own name, and
/// the entity's own id. Written into `slot`'s own buffers, so a caller that reuses them builds no key.
pub(super) fn frame_slot_into(slot: &mut (String, String), trait_name: &str, entity_type: &str, entity_id: &str, shared: bool) {
    let (key, eid) = slot;
    key.clear();
    if shared {
        key.push_str(SHARED_FRAME_PREFIX);
        key.push_str(entity_type);
    } else {
        key.push_str(trait_name);
    }
    eid.clear();
    eid.push_str(entity_id);
}

const SHARED_FRAME_PREFIX: &str = "$shared::";

fn session_eid_len(entity_id: &str, session: Option<&str>) -> usize {
    entity_id.len() + session.map_or(0, |session| SESSION_SEPARATOR.len_utf8() + session.len())
}

/// `entity_id` as `session`'s frames key it, appended to `eid`: unchanged in the program session.
fn push_session_eid(eid: &mut String, entity_id: &str, session: Option<&str>) {
    push_key_part(eid, entity_id);
    if let Some(session) = session {
        eid.push(SESSION_SEPARATOR);
        push_key_part(eid, session);
    }
}
