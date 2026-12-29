//! Trait frames: how a trait's row is keyed, read, written, snapshotted and restored, and its state.

use super::*;

impl RuntimeKernel {
    /// The key of the frame `trait_name` reads: its own name, or the shared entity's group key.
    pub fn trait_frame_key(&self, trait_name: &str) -> String {
        let program = self.program();
        let entity_type = program.trait_definitions.get(trait_name).and_then(|d| d.linked_entity.as_deref()).unwrap_or(trait_name);
        self.frame_key_for(trait_name, entity_type).into_owned()
    }

    /// The key of the frame `trait_name` reads when it is bound to `entity_type`.
    pub(super) fn frame_key_for<'a>(&self, trait_name: &'a str, entity_type: &str) -> std::borrow::Cow<'a, str> {
        if self.entity_is_shared(entity_type) {
            std::borrow::Cow::Owned(format!("{SHARED_FRAME_PREFIX}{entity_type}"))
        } else {
            std::borrow::Cow::Borrowed(trait_name)
        }
    }

    /// `f` over the key of the frame a trait reads when its entity is `shared`: the `[shared]` key is built on the stack.
    pub(super) fn with_frame_key<R>(trait_name: &str, entity_type: &str, shared: bool, f: impl FnOnce(&str) -> R) -> R {
        if !shared {
            return f(trait_name);
        }
        let mut buf = [0u8; 128];
        let len = SHARED_FRAME_PREFIX.len() + entity_type.len();
        if len <= buf.len() {
            buf[..SHARED_FRAME_PREFIX.len()].copy_from_slice(SHARED_FRAME_PREFIX.as_bytes());
            buf[SHARED_FRAME_PREFIX.len()..len].copy_from_slice(entity_type.as_bytes());
            if let Ok(key) = std::str::from_utf8(&buf[..len]) {
                return f(key);
            }
        }
        f(&format!("{SHARED_FRAME_PREFIX}{entity_type}"))
    }

    /// Whether `trait_name` reads its entity's one `[shared]` frame.
    pub fn reads_shared_frame(&self, trait_name: &str) -> bool {
        let registered = self.program();
        let entity_type = registered
            .trait_definitions
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string());
        registered
            .entity_definitions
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
        self.program().entity_definitions.get(entity_type).is_some_and(|d| d.shared)
    }

    /// The `@intrinsic` field names of `entity_type` when it is `[shared]` and declares any: those fields are each
    /// trait's own frame (G-ORB-540), never the one `$shared::<Entity>` frame.
    pub(super) fn shared_intrinsic_fields(&self, entity_type: &str) -> Option<Vec<String>> {
        let defs = self.program().entity_definitions.clone();
        let def = defs.get(entity_type).filter(|d| d.shared)?;
        let names = crate::entity_access::intrinsic_field_names(def);
        (!names.is_empty()).then_some(names)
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

    /// `entity` as a step in the frame of store ask `entity_id` reads it: with the ask key as its `id` when it has none,
    /// in the step's view only (EXEC-STORE-4).
    pub(super) fn with_store_ask_id(&self, entity: SharedEntity, entity_id: &str) -> SharedEntity {
        if !self.is_store_call_row(entity_id) {
            return entity;
        }
        if entity.fields().is_some_and(|fields| fields.get("id").is_some_and(|id| !id.is_null())) {
            return entity;
        }
        let mut id = SharedEntity::empty_object();
        id.set_field("id".to_string(), Value::string(entity_id));
        entity.merged(&id)
    }

    /// Get the initial state for a trait.
    pub fn get_initial_state(&self, trait_name: &str) -> Option<String> {
        self.program()
            .trait_definitions
            .get(trait_name)
            .and_then(|def| orbital_core_eval::state_machine::core::StateMachineCore::get_trait_initial_state(def))
            .map(str::to_string)
    }

    /// The state `trait_name` is created in. A registered trait marks one (`ORB_LOAD_NO_INITIAL_STATE`), so only an
    /// unknown trait has none.
    pub(crate) fn initial_state_of(&self, trait_name: &str) -> Result<String, KernelError> {
        self.get_initial_state(trait_name).ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))
    }
}

impl crate::kernel::Turn<'_> {
    /// `f` over the frame table holding `trait_name`'s instance `row`: an empty one when no record holds it.
    pub(super) fn with_frames<R>(&self, trait_name: &str, row: &str, f: impl FnOnce(&frame_table::FrameTable) -> R) -> R {
        match self.instance_holder(trait_name, row) {
            Some(holder) => self.kernel().records.read_or_empty(holder.at(row), |record| f(&record.frames)),
            None => f(&frame_table::FrameTable::default()),
        }
    }

    /// `f` over the frame table holding `trait_name`'s instance `row`, which it holds the record to write.
    pub(super) fn with_frames_mut<R>(&self, trait_name: &str, row: &str, f: impl FnOnce(&mut frame_table::FrameTable) -> R) -> R {
        match self.instance_holder(trait_name, row) {
            Some(holder) => self.kernel().records.write_frames_with(holder.at(row), f),
            None => f(&mut frame_table::FrameTable::default()),
        }
    }

    /// [`Self::with_frames_mut`], or `None` with nothing written when the record holding them says `stale`.
    pub(super) fn with_frames_unless<R>(&self, trait_name: &str, row: &str, stale: impl FnOnce(&super::dispatch_scope::ProcessState) -> bool, f: impl FnOnce(&mut frame_table::FrameTable) -> R) -> Option<R> {
        match self.instance_holder(trait_name, row) {
            Some(holder) => self.kernel().records.write_frames_unless(holder.at(row), stale, f),
            None => Some(f(&mut frame_table::FrameTable::default())),
        }
    }

    /// `f` over this thread's session's frame table, for a read that names no one instance.
    pub(super) fn with_session_frames<R>(&self, f: impl FnOnce(&frame_table::FrameTable) -> R) -> R {
        self.read_frames_at(self.session_key(), f)
    }

    /// `f` over this thread's session's frame table to write, for a write that names no one instance.
    pub(super) fn with_session_frames_mut<R>(&self, f: impl FnOnce(&mut frame_table::FrameTable) -> R) -> R {
        self.write_frames_at(self.session_key(), f)
    }

    fn read_frames_at<R>(&self, record: Option<SessionKey>, f: impl FnOnce(&frame_table::FrameTable) -> R) -> R {
        match record {
            Some(session) => self.kernel().records.read_or_empty(&session, |record| f(&record.frames)),
            None => f(&frame_table::FrameTable::default()),
        }
    }

    fn write_frames_at<R>(&self, record: Option<SessionKey>, f: impl FnOnce(&mut frame_table::FrameTable) -> R) -> R {
        match record {
            Some(session) => self.kernel().records.write_frames_with(&session, f),
            None => f(&mut frame_table::FrameTable::default()),
        }
    }

    /// The row id a carried row named for `trait_name`'s frame at `(key, row)`, if one did.
    pub(super) fn carried_row(&self, trait_name: &str, key: &str, row: &str) -> Option<String> {
        let holder = self.instance_holder(trait_name, row)?;
        self.kernel().records.read_or_empty(holder.at(row), |record| frame_table::slot_get(&record.carried_rows, key, row).cloned())
    }

    /// Note that `trait_name`'s frame at `slot` reads the row `id` named, or that it reads its own.
    pub(super) fn set_carried_row(&self, trait_name: &str, slot: (String, String), id: Option<String>) {
        if let Some(holder) = self.instance_holder(trait_name, &slot.1) {
            let row = slot.1.clone();
            self.kernel().records.set_carried_row(holder.at(&row), slot, id);
        }
    }

    /// `trait_name`'s instance `row`, copied. It lives in the record of the process that owns the row, keyed by trait and
    /// row alone (see [`Self::row_process`]).
    pub(super) fn held_state(&self, trait_name: &str, row: &str) -> Option<TraitState> {
        self.with_row_process(trait_name, row, |process| self.kernel().records.state_in(process, trait_name, row)).flatten()
    }

    /// `f` over `trait_name`'s instance `row` when it is held.
    pub(super) fn with_held_state<R>(&self, trait_name: &str, row: &str, f: impl FnOnce(&TraitState) -> R) -> Option<R> {
        self.with_row_process(trait_name, row, |process| self.kernel().records.read_at(process, |record| record.states.get_state(trait_name, Some(row)).map(f)))
            .flatten()
            .flatten()
    }

    /// `trait_name`'s instance `row` goes from the record that holds it.
    pub(super) fn remove_instance(&self, trait_name: &str, row: &str) {
        self.with_row_process(trait_name, row, |process| self.kernel().records.remove_state(process, trait_name, row));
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
    pub(crate) fn read_trait_entity(
        &self,
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> SharedEntity {
        self.read_entity_under(&self.kernel().frame_key_for(trait_name, entity_type), trait_name, entity_type, entity_id)
    }

    /// A trait's `@entity` with its frame found under `key`.
    fn read_entity_under(&self, key: &str, trait_name: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        self.stamp_new_instance(key, trait_name, entity_type, entity_id);
        self.held_entity_under(key, trait_name, entity_type, entity_id)
    }

    /// [`Self::read_entity_under`] as held now: a new instance is not stamped, so nothing of it is written.
    pub(super) fn held_entity_under(&self, key: &str, trait_name: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        let frame = self.with_frames(trait_name, entity_id, |frames| frames.get_at(key, entity_id).cloned()).unwrap_or_default();
        let entity = self.unframed_entity_under(key, trait_name, entity_type, entity_id).merged(&frame);
        if self.kernel().shared_intrinsic_fields(entity_type).is_some() {
            let own = self.with_frames(trait_name, entity_id, |frames| frames.get_at(trait_name, entity_id).cloned()).unwrap_or_default();
            return entity.merged(&own);
        }
        entity
    }

    /// A trait's `@entity` before any frame: declared field defaults, then its row.
    pub(super) fn unframed_trait_entity(&self, trait_name: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        self.unframed_entity_under(&self.kernel().frame_key_for(trait_name, entity_type), trait_name, entity_type, entity_id)
    }

    /// The store row `trait_name`'s instance under frame `key` reads under its frame, as the store holds it.
    pub(super) fn instance_row_at(&self, trait_name: &str, key: &str, entity_type: &str, entity_id: &str) -> Option<Arc<Value>> {
        let carried = self.carried_row(trait_name, key, entity_id);
        let row_id = carried.as_deref().unwrap_or(store_row_id(entity_id));
        crate::entity_source::EntitySource::find(&self.step_io(), entity_type, row_id).ok().flatten()
    }

    /// [`Self::unframed_trait_entity`] for the frame found under `key`.
    fn unframed_entity_under(&self, key: &str, trait_name: &str, entity_type: &str, entity_id: &str) -> SharedEntity {
        let defaults = self
            .kernel().program().entity_defaults
            .get(entity_type)
            .cloned()
            .unwrap_or_default();
        let row_id = self.carried_row(trait_name, key, entity_id);
        // `find`, not `read`: an absent row is dropped here, so no error text is built for it.
        let found = crate::entity_source::EntitySource::find(&self.step_io(), entity_type, row_id.as_deref().unwrap_or(store_row_id(entity_id)));
        let Some(row) = found.ok().flatten() else {
            return defaults;
        };
        if let Some(hit) = self.with_frames(trait_name, entity_id, |frames| frames.row_merge_at(key, entity_id, &row, &defaults)) {
            return hit;
        }
        let merged = defaults.merged(&SharedEntity::from_value_ref(&row));
        if self.instance_holder(trait_name, entity_id).is_some() {
            self.with_frames_mut(trait_name, entity_id, |frames| frames.keep_row_merge_at(key, entity_id, row, defaults, merged.clone()));
        }
        merged
    }

    /// A `[runtime]` instance's `@now` defaults its row does not hold, resolved once on the step's clock when its frame
    /// first exists and kept in that frame, so a read before the first write and every later read show one instant. An
    /// `@intrinsic` field of a `[shared]` entity is the trait's own: its default is kept in the trait's own frame.
    fn stamp_new_instance(&self, key: &str, trait_name: &str, entity_type: &str, entity_id: &str) {
        let Some(def) = self.program().entity_definitions.get(entity_type).cloned() else {
            return;
        };
        if def.persistence != Some(orbital_core_base::schema::Persistence::Runtime) {
            return;
        }
        if crate::entity_access::has_runtime_now_defaults(&def) {
            self.stamp_frame(key, trait_name, entity_type, entity_id, crate::entity_access::now_defaults(&def.fields, false));
        }
        if def.shared && crate::entity_access::has_intrinsic_now_defaults(&def) {
            self.stamp_frame(trait_name, trait_name, entity_type, entity_id, crate::entity_access::now_defaults(&def.fields, true));
        }
    }

    /// The `stamps` the row under frame `key` does not hold, resolved on the step's clock into that frame when it does not yet exist.
    fn stamp_frame(&self, key: &str, trait_name: &str, entity_type: &str, entity_id: &str, stamps: Vec<(String, crate::entity_access::StampShape)>) {
        if self.with_frames(trait_name, entity_id, |frames| frames.get_at(key, entity_id).is_some()) {
            return;
        }
        let unframed = self.unframed_entity_under(key, trait_name, entity_type, entity_id);
        let now = self.scratch().dispatch_now.read().unwrap_or_else(|| self.kernel().clock_now());
        let mut stamp = SharedEntity::empty_object();
        for (name, shape) in stamps {
            if unframed.get(&name).is_none_or(|held| held.is_null()) {
                stamp.set_field(name, shape.value(now));
            }
        }
        if stamp.fields().is_none_or(|fields| fields.is_empty()) {
            return;
        }
        self.with_frames_mut(trait_name, entity_id, |frames| {
            if frames.get_at(key, entity_id).is_none() {
                frames.insert_at(key, entity_id, stamp);
            }
        });
    }

    /// The `@entity` a step of `trait_name` would read now, as a value.
    pub(super) fn step_entity_view(&self, trait_name: &str, entity_id: &str) -> Value {
        self.step_frame(trait_name, entity_id).to_value()
    }

    /// The trait's `@entity` as the step about to run reads it, as the kernel holds it.
    pub(super) fn step_frame(&self, trait_name: &str, entity_id: &str) -> SharedEntity {
        let program = self.program();
        let entity_type = program.trait_definitions.get(trait_name).and_then(|d| d.linked_entity.as_deref()).unwrap_or(trait_name);
        self.read_trait_entity(trait_name, entity_type, entity_id)
    }

    /// Every ask [`Self::step_frame`] makes, without laying the frame over the row for a caller that reads neither.
    pub(super) fn ask_step_row(&self, trait_name: &str, entity_id: &str) {
        let program = self.program();
        let entity_type = program.trait_definitions.get(trait_name).and_then(|d| d.linked_entity.as_deref()).unwrap_or(trait_name);
        let key = self.kernel().frame_key_for(trait_name, entity_type);
        self.stamp_new_instance(&key, trait_name, entity_type, entity_id);
        self.unframed_entity_under(&key, trait_name, entity_type, entity_id);
    }

    /// Merge `set` writes into a trait's frame; the row store is never touched.
    pub(super) fn write_trait_frame(
        &self,
        trait_name: &str,
        entity_type: &str,
        entity_id: &str,
        writes: &SharedEntity,
    ) {
        let split = self.kernel().split_intrinsic(entity_type, writes);
        let (shared_writes, own_writes) = match &split {
            Some((shared, own)) => (shared, Some(own)),
            None => (writes, None),
        };
        let key = self.kernel().frame_key_for(trait_name, entity_type);
        self.stamp_new_instance(&key, trait_name, entity_type, entity_id);
        self.with_frames_mut(trait_name, entity_id, |frames| {
            if shared_writes.fields().is_some_and(|f| !f.is_empty()) || own_writes.is_none() {
                let before = frames.get_at(&key, entity_id).cloned();
                let merged = before.unwrap_or_default().merged(shared_writes);
                frames.insert_at(&key, entity_id, merged);
            }
            if let Some(own_writes) = own_writes.filter(|own| own.fields().is_some_and(|f| !f.is_empty())) {
                let before = frames.get_at(trait_name, entity_id).cloned();
                let merged = before.unwrap_or_default().merged(own_writes);
                frames.insert_at(trait_name, entity_id, merged);
            }
        });
    }

    /// Capture a trait instance's current state + entity frame, for [`Self::restore_trait`].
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
        let entity = self.held_frame_entity(trait_name, eid).to_value();
        TraitSnapshot { state, entity }
    }

    /// The entity `trait_name`'s frames hold for `eid`, shared and uncopied; null when no frame holds it.
    pub(super) fn held_frame_entity(&self, trait_name: &str, eid: &str) -> SharedEntity {
        let program = self.program();
        let entity_type = program.trait_definitions.get(trait_name).and_then(|d| d.linked_entity.as_deref()).unwrap_or(trait_name);
        let key = self.kernel().frame_key_for(trait_name, entity_type);
        let intrinsic = self.kernel().shared_intrinsic_fields(entity_type).is_some();
        self.with_frames(trait_name, eid, |frames| {
            let shared = frames.get_at(&key, eid);
            let own = intrinsic.then(|| frames.get_at(trait_name, eid)).flatten();
            match (shared, own) {
                (None, None) => SharedEntity::null(),
                (Some(shared), None) => shared.clone(),
                (None, Some(own)) => own.clone(),
                (Some(shared), Some(own)) => shared.merged(own),
            }
        })
    }

    /// Restore a trait instance to a prior [`TraitSnapshot`]. Write-through in the SAME lock order
    /// `snapshot_trait` reads them (the record then `entity_source`,
    /// the registry read only to resolve the entity type). A REPLACE of
    /// the entity, not the usual merge `EntitySource::write` performs — a
    /// later commit may have ADDED fields since the snapshot that the restore
    /// must remove, which a merge would silently keep.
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
            .kernel().program().trait_definitions
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
            .unwrap_or_else(|| trait_name.to_string());
        // REPLACE the frame, never merge: a later commit may have added fields a merge would keep. A `Null` snapshot means there was no frame.
        let key = self.kernel().frame_key_for(trait_name, &entity_type);
        let restored = SharedEntity::from_value(snapshot.entity);
        let split = self.kernel().split_intrinsic(&entity_type, &restored).or_else(|| {
            (restored.is_null() && self.kernel().shared_intrinsic_fields(&entity_type).is_some())
                .then(|| (SharedEntity::empty_object(), SharedEntity::empty_object()))
        });
        self.with_frames_mut(trait_name, eid, |frames| {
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
            self.program().trait_definitions.values().cloned().collect();
        defs.iter()
            .filter_map(|def| {
                let state = self.current_state_of(&def.name, Some(eid))?;
                Some((def.name.clone(), (state, self.kernel().dispatch_mode_of(def))))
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
        self.scratch().dispatch_now.read().unwrap_or_else(|| self.kernel().clock_now())
    }

    /// Reset a trait instance to its initial state. The owner's turn writes it; any other caller sends the owner a message,
    /// and a host outside any turn runs what is runnable, never waiting on an owner that is parked or held.
    pub fn reset_state(&self, trait_name: &str, entity_id: Option<&str>) -> Result<(), KernelError> {
        let row = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let Some(trait_def) = self.program().trait_definitions.get(trait_name).cloned() else {
            return Ok(());
        };
        let Some(process) = self.row_process(trait_name, row) else { return Ok(()) };
        if self.own_mailbox().is_some() && self.running_process() == process {
            self.kernel().records.reset_trait_in(process.borrowed(), &trait_def, row, self.entry_ms());
            return Ok(());
        }
        let done = Arc::new(super::call::CallSlot::<()>::new("a reset".to_string(), None));
        let told = Told(Arc::clone(&done));
        let (target, row) = (process.clone(), row.to_string());
        self.kernel().post_process_run(process, Box::new(move |turn| {
            let told = told;
            turn.kernel().records.reset_trait_in(target.borrowed(), &trait_def, &row, turn.entry_ms());
            told.0.fill(Ok(()));
        }));
        if !self.may_wait_for_a_turn() {
            return Ok(());
        }
        match super::scheduler::host_wait::run_sent(self.kernel().owner_pool(), &done)? {
            None | Some(Ok(())) => Ok(()),
            Some(Err(down)) => Err(KernelError::Internal(format!("a reset of `{trait_name}` did not run: {down}"))),
        }
    }

    /// The state a trait instance is in now, or the one it will be created in; `None` for an unknown trait.
    pub(super) fn current_state_of(&self, trait_name: &str, entity_id: Option<&str>) -> Option<String> {
        let row = entity_id.unwrap_or(RUNTIME_SINGLETON);
        self.with_row_process(trait_name, row, |process| self.kernel().records.published_state(process, trait_name, row))
            .flatten()
            .or_else(|| self.kernel().get_initial_state(trait_name))
    }
}

/// A posted run's answer: the run fills it, and one dropped unrun says so.
struct Told(Arc<super::call::CallSlot<()>>);

impl Drop for Told {
    fn drop(&mut self) {
        // The first fill stands: this one lands only when the run never filled the slot.
        self.0.fill(Err(super::call::Down::Ended("the run was dropped unrun".to_string())));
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

pub(super) const SHARED_FRAME_PREFIX: &str = "$shared::";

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::OrbitalSchema;

    fn kernel() -> Arc<RuntimeKernel> {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Holder", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [],
                    "transitions": []
                } }]
            }]
        }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.register_schema(schema).unwrap();
        kernel
    }

    #[test]
    fn the_state_of_an_unknown_trait_is_absent_not_empty() {
        let kernel = kernel();
        assert_eq!(kernel.program_turn().current_state_of("Nope", None), None);
    }

    /// Ana's `Holder` instance `r1` in state `gone`, which its machine only enters here.
    fn anas_row_is_gone(kernel: &RuntimeKernel) {
        let trait_def = kernel.program().trait_definitions["Holder"].clone();
        kernel.records.write_instance(&super::super::dispatch_scope::ProcessId::viewer("ana"), "Holder", "r1", |states| {
            states.get_or_create_state(&trait_def, Some("r1"), 0).expect("the instance is made");
            if let Some(held) = states.get_state_mut("Holder", Some("r1")) {
                held.transition_to("gone", 0);
            }
        });
    }

    #[test]
    fn a_state_read_takes_no_record() {
        let kernel = kernel();
        anas_row_is_gone(&kernel);
        let (held, holds) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                kernel.records.write_frames_with(super::super::process::ProcessRef::Session("ana"), |_| {
                    held.send(()).expect("the test waits for it");
                    released.recv().expect("the test releases it");
                });
            })
        };
        holds.recv().expect("the holder holds ana's record");
        let (read, was_read) = std::sync::mpsc::channel();
        let reader = {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                read.send(kernel.host_turn(Some("ana")).current_state_of("Holder", Some("r1"))).expect("the test waits for it");
            })
        };
        let answered = was_read.recv_timeout(std::time::Duration::from_secs(5));
        release.send(()).expect("the holder waits for it");
        holder.join().expect("the holder ends");
        reader.join().expect("the reader ends");
        assert_eq!(answered, Ok(Some("gone".to_string())));
    }

    #[test]
    fn a_hosts_reset_of_a_sessions_instance_is_that_sessions_turn() {
        use crate::kernel::owners::ProcCommand;
        use super::super::dispatch_scope::ProcessId;
        let kernel = kernel();
        kernel.serve_here();
        anas_row_is_gone(&kernel);
        let ana = ProcessId::part("ana", "Holder");
        kernel.proc_command(&ProcCommand::Hold { id: ana.clone() }, &ProcessId::Program).expect("held");
        let (reset, was_reset) = std::sync::mpsc::channel();
        let host = {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                let sent = kernel.host_turn(Some("ana")).reset_state("Holder", Some("r1"));
                reset.send(sent.is_ok()).expect("the test waits for it");
            })
        };
        let sent = was_reset.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(sent, Ok(true), "the reset waited on a held process");
        host.join().expect("the host ends");
        assert_eq!(kernel.host_turn(Some("ana")).current_state_of("Holder", Some("r1")), Some("gone".to_string()), "the reset ran while its process was held");
        assert_eq!(kernel.program_turn().current_state_of("Holder", None), Some("idle".to_string()), "control: an untouched instance");
        kernel.proc_command(&ProcCommand::Release { id: ana }, &ProcessId::Program).expect("released");
        crate::kernel::scheduler::host_wait::drain_here_until(kernel.owner_pool(), || false).expect("drained");
        assert_eq!(kernel.host_turn(Some("ana")).current_state_of("Holder", Some("r1")), Some("idle".to_string()));
    }

    #[test]
    fn a_reset_queued_behind_the_instances_creation_resets_it() {
        use crate::kernel::owners::ProcCommand;
        use super::super::dispatch_scope::ProcessId;
        let kernel = kernel();
        kernel.serve_here();
        anas_row_is_gone(&kernel);
        let ana = ProcessId::part("ana", "Holder");
        kernel.proc_command(&ProcCommand::Hold { id: ana.clone() }, &ProcessId::Program).expect("held");
        for row in ["r2", "r3"] {
            let trait_def = kernel.program().trait_definitions["Holder"].clone();
            kernel.post_process_run(ana.clone(), Box::new(move |turn| {
                turn.kernel().records.write_instance(&ProcessId::viewer("ana"), "Holder", row, |states| {
                    states.get_or_create_state(&trait_def, Some(row), 0).expect("the instance is made");
                    if let Some(held) = states.get_state_mut("Holder", Some(row)) {
                        held.transition_to("gone", 0);
                    }
                });
            }));
        }
        kernel.host_turn(Some("ana")).reset_state("Holder", Some("r2")).expect("sent");
        kernel.proc_command(&ProcCommand::Release { id: ana }, &ProcessId::Program).expect("released");
        crate::kernel::scheduler::host_wait::drain_here_until(kernel.owner_pool(), || false).expect("drained");
        assert_eq!(kernel.host_turn(Some("ana")).current_state_of("Holder", Some("r2")), Some("idle".to_string()), "the queued reset was lost");
        assert_eq!(kernel.host_turn(Some("ana")).current_state_of("Holder", Some("r3")), Some("gone".to_string()), "control: a row not reset");
    }

    #[test]
    fn a_run_dropped_unrun_does_not_answer_ok() {
        let unrun = Arc::new(crate::kernel::call::CallSlot::<()>::new("a reset".to_string(), None));
        drop(Told(Arc::clone(&unrun)));
        assert!(unrun.wait().is_err());
        let ran = Arc::new(crate::kernel::call::CallSlot::<()>::new("a reset".to_string(), None));
        let told = Told(Arc::clone(&ran));
        told.0.fill(Ok(()));
        drop(told);
        assert!(ran.wait().is_ok(), "control: a run that filled its answer keeps it");
    }

    #[test]
    fn control_the_state_of_an_untouched_trait_is_its_initial_one() {
        let kernel = kernel();
        assert_eq!(kernel.program_turn().current_state_of("Holder", None), Some("idle".to_string()));
    }
}
