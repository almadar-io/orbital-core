//! Render bookkeeping: a state's render effects, recording paints, and repainting stale traits.

use super::*;
use crate::render_store::{Judged, RenderWrite};

impl RuntimeKernel {
    /// Get render-ui effects for a state to show UI when no transition happens.
    pub(super) fn get_state_render_effects(
        &self,
        trait_def: &TraitDefinition,
        state_name: &str,
        ctx: &BindingContext,
        _entity_data: &SharedEntity,
    ) -> Result<Vec<EffectResult>, KernelError> {
        // Resolve every binding through the one canonical walker
        // (`ctx.entity` already carries the current entity here).
        Ok(state_render_sources(trait_def, state_name)?
            .into_iter()
            .map(|(slot, content)| {
                resolve_effect_result(
                    EffectResult::executed(Effect::RenderUi { slot, content }),
                    ctx,
                )
            })
            .collect())
    }

}

impl crate::kernel::Turn<'_> {
    /// `result` with its bindings resolved; a `render-ui` resolves under what its slot kept from its last render's
    /// maps (EXEC-RENDER-9).
    pub(super) fn resolve_render_result(
        &self,
        trait_name: &str,
        event_name: &str,
        entity_id: &str,
        mut result: EffectResult,
        ctx: &BindingContext,
        sources: &mut std::slice::IterMut<'_, RenderSource>,
    ) -> EffectResult {
        let _steps = self.enter_unit_steps(trait_name, "render-ui", entity_id);
        if let Effect::RenderUi { slot, content } = &mut result.effect {
            if let Ok(slot) = resolve_render_slot(slot.clone(), ctx) {
                let mut kept = ctx.clone();
                {
                    let held_under = self.session_eid(entity_id);
                    *content = self.kernel().renders.share_source_with_previous(trait_name, &held_under, &slot, std::mem::take(content));
                    if let Some(source) = sources.next() {
                        source.1 = content.clone();
                    }
                    kept.set_map_memo(self.render_memo(trait_name, &held_under, &slot));
                }
                return Self::named_render_failure(trait_name, event_name, entity_id, ctx, resolve_effect_result(result, &kept));
            }
            sources.next();
        }
        Self::named_render_failure(trait_name, event_name, entity_id, ctx, resolve_effect_result(result, ctx))
    }

    /// The memo a slot resolves under: the slot's own in the process that owns its renders, else one nothing keeps.
    pub(super) fn render_memo(&self, trait_name: &str, held_under: &str, slot: &str) -> orbital_core_eval::evaluator::map_memo::SharedMapMemo {
        match crate::render_store::owner_of(held_under) {
            Some(owner) if !self.owns_renders(&owner) => self.kernel().renders.unkept_memo(trait_name, slot),
            owner => self.kernel().renders.map_memo(owner.as_ref(), trait_name, held_under, slot),
        }
    }

    fn named_render_failure(trait_name: &str, event_name: &str, entity_id: &str, ctx: &BindingContext, result: EffectResult) -> EffectResult {
        if result.is_failed() {
            if let Effect::RenderUi { slot, .. } = &result.effect {
                tracing::warn!(target: "almadar::kernel", trait_name = %trait_name, event = %event_name, from = ctx.from_state.as_deref().unwrap_or_default(), to = ctx.to_state.as_deref().unwrap_or_default(), entity = %entity_id, slot = %slot, reason = result.error.as_deref().unwrap_or_default(), "kernel.render-ui.resolve-failed");
            }
        }
        result
    }

    /// Keep a trait's just-run `render-ui` effects (`sources`: unresolved, in run order;
    /// `resolved`: the same effects after binding resolution) so [`Self::rerender_stale`] can
    /// repaint them when the entity they read changes.
    pub(super) fn record_renders(
        &self,
        trait_name: &str,
        entity_id: &str,
        sources: Vec<RenderSource>,
        resolved: &mut [EffectResult],
        ctx: &BindingContext,
        drawing: Option<&super::drawing::Drawing>,
    ) {
        if sources.is_empty() {
            return;
        }
        self.kernel().flush_row_writes();
        // A session's renders are its own (state and frames are held under the same session-folded id).
        let entity_id = &self.session_eid(entity_id);
        {
            for er in resolved.iter_mut() {
                if let Effect::RenderUi { slot, content } = &mut er.effect {
                    *content = self.kernel().renders.share_with_previous(trait_name, entity_id, slot, std::mem::take(content));
                }
            }
        }
        let resolved = resolved.iter().filter_map(|er| match &er.effect {
            Effect::RenderUi { slot, content } => Some((slot.clone(), content.clone())),
            _ => None,
        });
        let renders = sources
            .into_iter()
            .zip(resolved)
            .map(|((_, source, scope), (slot, content))| (slot, source, content, scope))
            .collect();
        self.with_render_viewer(|viewer| {
            if self.owns_renders(viewer) {
                self.kernel().renders.record(viewer, trait_name, entity_id, renders, ctx, drawing.map(super::drawing::Drawing::viewer_id));
                return;
            }
            if renders.is_empty() {
                return;
            }
            let write = RenderWrite::Paint {
                trait_name: trait_name.to_string(),
                entity_id: entity_id.to_string(),
                renders,
                flushed: Box::new(crate::render_store::kept_context(ctx)),
                judged_for: drawing.map(super::drawing::Drawing::viewer_id).cloned(),
                made: self.kernel().renders.made_to_send(),
            };
            self.send_render_write(viewer, write);
        });
    }

    /// Make `write` in `owner`'s renders: now when this turn's process owns them, else in its render mail with a message
    /// to take it in, whether or not anyone takes this step's reply.
    pub(super) fn send_render_write(&self, owner: &orbital_core_base::session_key::SessionKey, write: RenderWrite) {
        if self.owns_renders(owner) {
            self.kernel().renders.drain(owner);
            self.kernel().renders.apply(owner, write);
            return;
        }
        if matches!(owner, orbital_core_base::session_key::SessionKey::Viewer(viewer) if self.kernel().session_ended(viewer.as_str())) {
            return;
        }
        self.mail_render(owner, write);
        self.post_render_write(owner, |turn, owner| turn.kernel().renders.drain(owner));
    }

    pub(super) fn mail_render(&self, owner: &orbital_core_base::session_key::SessionKey, write: RenderWrite) {
        let kernel = self.kernel();
        let ended = || owner.viewer_id().is_some_and(|id| kernel.sessions.ended_sessions.read().contains_key(id) || kernel.session_lives.scratch_dropped(id));
        kernel.renders.mail(owner, write, ended);
    }

    /// A caller takes in what its callee mailed to the renders this turn's process owns, before it goes on.
    pub(super) fn take_in_render_mail(&self) {
        let program = orbital_core_base::session_key::SessionKey::Program;
        if self.owns_renders(&program) {
            self.kernel().renders.drain(&program);
        }
        self.with_render_viewer(|viewer| {
            if *viewer != program && self.owns_renders(viewer) {
                self.kernel().renders.drain(viewer);
            }
        });
    }

    /// Whether this kernel repaints what it rendered: a client's, or one running client traits for a browser.
    pub(super) fn repaints(&self) -> bool {
        self.kernel().effect_executor.environment().is_client() || self.kernel().runs_client_traits()
    }

    /// Repaint every mounted trait whose last `render-ui` reads an entity that has changed since
    /// it was resolved. Which leaves read the entity is declared in the source: a leaf holding
    /// `@entity` and no `@payload` (the web's `RenderBindingMarker`); everything else stays at
    /// the value it was flushed with. Only a client-role kernel, or one running client traits for a browser, repaints, and only for an entity
    /// the client owns (`[runtime]`, `[shared]`, browser-stored or unbound; the web's
    /// `clientResolvesRenderBindings`), since a persistent entity's bindings are server-resolved. A viewer change (the
    /// `@user`, or the locale the session bound) repaints every trait over the entity it was painted with.
    /// A trait changed by several writes appears once; a second call with nothing new is empty.
    pub fn rerender_stale(&self) -> Vec<Rerender> {
        // A kernel that runs client traits for a browser (a hosted guest, EXEC-ENDPOINT-3a) repaints as the client would.
        if !self.repaints() {
            return Vec::new();
        }
        self.kernel().flush_row_writes();
        let _steps = self.enter_unit_steps("repaint", "rerender_stale", "");
        let mine = |held_under: &str| self.session_instance_id(Some(held_under)).flatten();
        let Some(session_key) = self.session_key() else { return Vec::new() };
        let rows_written = self.kernel().renders.take_rows_written(&session_key, mine);
        let user = self.arm_user_value(None, None).ok();
        let reader = self.receiving_viewer().ok();
        // Only a locale the session bound (`locale/set`) repaints; a request's own locale never does (G-CROSS-958).
        let locale = self.session_locale().map(|code| Value::string(&*code));
        let registered = self.program();
        let steps = self.steps();
        let islands = self.islands();
        fn entity_type_of<'a>(program: &'a super::program_snapshot::ProgramSnapshot, trait_name: &'a str) -> &'a str {
            program.trait_definitions.get(trait_name).and_then(|d| d.linked_entity.as_deref()).unwrap_or(trait_name)
        }
        let stale = self.kernel().renders.stale(&session_key, crate::render_store::StaleReads {
            meter: Some(&steps),
            islands: islands.as_ref(),
            mine,
            reads_live: |trait_name: &str| {
                let entity_type = entity_type_of(&registered, trait_name);
                registered.entity_definitions
                    .get(entity_type)
                    .is_none_or(|d| d.shared || d.is_client_resident())
            },
            entity_now: |trait_name: &str, entity_id: &str| {
                let entity_type = entity_type_of(&registered, trait_name);
                let key = self.kernel().frame_key_for(trait_name, entity_type);
                let intrinsic = self.kernel().shared_intrinsic_fields(entity_type).is_some();
                let now = {
                    let (frame, own) = self.with_frames(trait_name, entity_id, |frames| {
                        (frames.version_at(&key, entity_id), intrinsic.then(|| frames.version_at(trait_name, entity_id)).flatten())
                    });
                    Seen {
                        frame,
                        own,
                        epoch: self.kernel().records.frame_epoch(),
                        row: self.instance_row_at(trait_name, &key, entity_type, entity_id),
                    }
                };
                let moved = self.kernel().records.note_repaint_seen(&session_key, trait_name, entity_id, now);
                (moved || rows_written.get(entity_id).is_some_and(|types| types.contains(entity_type)))
                    .then(|| {
                        let entity = self.read_trait_entity(trait_name, entity_type, entity_id);
                        match self.repainted_entity(trait_name, entity, reader.as_ref()) {
                            Ok(entity) => entity.to_value(),
                            Err(fault) => {
                                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, %fault, "repaint: the rows drawn could not be judged");
                                Value::Null
                            }
                        }
                    })
            },
            entity_for_viewer: |trait_name: &str, entity_id: &str| {
                let entity = self.read_trait_entity(trait_name, entity_type_of(&registered, trait_name), entity_id);
                self.repainted_entity(trait_name, entity, reader.as_ref()).map(|entity| entity.to_value()).unwrap_or_else(|fault| {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, %fault, "repaint: the rows drawn could not be judged");
                    Value::Null
                })
            },
            user_now: user.as_ref(),
            locale_now: locale.as_ref(),
            rebind_user: |trait_name: &str, flushed: &BindingContext, user: &Value, judged| {
                let mut ctx = match judged {
                    // What the last viewer was delivered, and every `let` over it, is not the new one's to read.
                    Judged::ForAnother => {
                        let mut ctx = flushed.without_locals();
                        let nothing = Value::object(ValueMap::default());
                        ctx.set_payload(nothing.clone());
                        ctx.set_callsite_payload(nothing);
                        ctx.event = Arc::default();
                        ctx
                    }
                    Judged::ForThem | Judged::No => flushed.clone(),
                };
                ctx.set_user(user.clone());
                let def = registered.trait_definitions.get(trait_name).cloned();
                if let Some(def) = def {
                    ctx.set_config(match judged {
                        Judged::No => self.step_config(&def, user, None),
                        Judged::ForThem | Judged::ForAnother => self.config_for(&def, user, reader.as_ref()),
                    });
                }
                ctx
            },
            rebind_locale: |flushed: &BindingContext, _: &Value| {
                let mut ctx = flushed.clone();
                self.apply_viewer_i18n(&mut ctx);
                ctx
            },
        });
        stale
            .into_iter()
            .filter_map(|(trait_name, entity_id, repaints, faults)| {
                let Some(state) = self.current_state_of(&trait_name, Some(&entity_id)) else {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, "repaint: a rendered trait is not registered");
                    return None;
                };
                Some(Rerender {
                state,
                entity: self.step_entity_view(&trait_name, &entity_id),
                rows_changed: repaints
                    .iter()
                    .filter(|r| r.rows_changed)
                    .map(|r| r.slot.clone())
                    .collect(),
                effects: repaints
                    .into_iter()
                    .map(|r| Effect::RenderUi {
                        slot: r.slot,
                        content: r.content,
                    })
                    .collect(),
                faults,
                trait_name,
                })
            })
            .collect()
    }
}

/// What one rendered instance's `@entity` was read from at a repaint check.
pub(crate) struct Seen {
    frame: Option<u64>,
    own: Option<u64>,
    epoch: u64,
    row: Option<Arc<Value>>,
}

impl Seen {
    pub(super) fn same(&self, now: &Seen) -> bool {
        let row = match (&self.row, &now.row) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        row && self.frame == now.frame && self.own == now.own && self.epoch == now.epoch
    }
}

#[cfg(test)]
mod session_render_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn page() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "pages", "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Page", "linkedEntity": "View",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }], "transitions": [
                    { "from": "idle", "to": "shown", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": [] }]] }] } }],
            "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn painted(kernel: &RuntimeKernel, session: &str) -> usize {
        let turn = kernel.host_turn(Some(session));
        let session = turn.thread_session();
        kernel.renders.shown(session.as_deref(), "Page", &turn.session_eid(crate::process_result::RUNTIME_SINGLETON), None).len()
    }

    #[test]
    fn a_session_that_painted_nothing_holds_no_render_of_another_sessions_trait() {
        let kernel = page();
        {
            let turn = kernel.host_turn(Some("ana"));
            turn.dispatch("Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
        }
        assert_eq!(painted(&kernel, "ana"), 1, "the session that mounted the page holds its render");
        assert_eq!(painted(&kernel, "ben"), 0, "a session that never mounted the page reads another session's render as its own");
    }

    #[test]
    fn a_freed_session_leaves_no_render_behind() {
        let kernel = page();
        {
            let turn = kernel.host_turn(Some("ana"));
            turn.dispatch("Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
        }
        kernel.free_session("ana");
        assert_eq!(painted(&kernel, "ana"), 0, "a freed session's renders are still held");
    }

    fn held_by(kernel: &RuntimeKernel, session: &str) -> usize {
        let process = orbital_core_base::session_key::SessionKey::viewer(session).unwrap();
        kernel.renders.held_for(&process) + kernel.records.view_held_for(&process) + kernel.mount_ledger.read().held_for(&process)
    }

    fn hold_everything(kernel: &RuntimeKernel, session: &str) {
        let turn = kernel.host_turn(Some(session));
        turn.dispatch("Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
        let process = turn.session_key().unwrap();
        let guest = from_json_value(&json!({ "type": "guest-view" })).unwrap();
        kernel.renders.host_painted(&process, "Page", "side", Some(&guest));
        turn.declare_frames_protocol(2);
        kernel.mount_client(session, "Home", ["Page"]);
    }

    #[test]
    fn a_freed_session_leaves_nothing_of_its_renders_view_or_mounts_behind() {
        let kernel = page();
        hold_everything(&kernel, "ana");
        hold_everything(&kernel, "ben");
        assert!(held_by(&kernel, "ana") >= 5, "control: a live session holds its renders, host paint, guest view, view record and mount");
        let ben = held_by(&kernel, "ben");
        kernel.free_session("ana");
        assert_eq!(held_by(&kernel, "ana"), 0, "a freed session still holds renders, a view record or mounts");
        assert_eq!(held_by(&kernel, "ben"), ben, "control: another session's parts are untouched by the end");
    }

    fn kept(kernel: &RuntimeKernel, session: &str) -> (Value, Value) {
        let turn = kernel.host_turn(Some(session));
        kernel.renders.kept("Page", &turn.session_eid(crate::process_result::RUNTIME_SINGLETON), "main").expect("the session painted the page")
    }

    #[test]
    fn two_sessions_that_painted_the_same_page_hold_one_copy_of_it() {
        let kernel = page();
        for session in ["ana", "ben"] {
            let turn = kernel.host_turn(Some(session));
            turn.dispatch("Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
        }
        let (ana, ben) = (kept(&kernel, "ana"), kept(&kernel, "ben"));
        assert!(ana.0.shares_allocation(&ben.0), "each session holds its own copy of the page's source");
        assert!(ana.1.shares_allocation(&ben.1), "each session holds its own copy of the page's resolved content");
    }

    fn composing_app() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "pages", "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Host", "linkedEntity": "View",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "viewing" }], "transitions": [
                        { "from": "idle", "to": "viewing", "event": "LOADED", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Child"] }]] },
                        { "from": "viewing", "to": "viewing", "event": "LOADED", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Child"] }]] }] } },
                { "name": "Child", "linkedEntity": "View",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "@callsitePayload.who" }]] }] } }
            ] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn composed_of(kernel: &RuntimeKernel, session: &str) -> Option<Value> {
        let key = kernel.host_turn(Some(session)).session_key().expect("a viewer session");
        kernel.records.composed(&key, "Child").map(|composed| composed.payload)
    }

    #[test]
    fn two_sessions_repainting_one_composed_child_each_keep_their_own_composed_payload() {
        let kernel = composing_app();
        for (session, who) in [("ana", "Ana"), ("ben", "Ben")] {
            let turn = kernel.host_turn(Some(session));
            turn.dispatch("Host", None, "LOADED", from_json_value(&json!({ "who": who })).unwrap()).unwrap();
        }
        let who = |session: &str| composed_of(&kernel, session).map(|payload| serde_json::to_value(&payload).unwrap()["who"].clone());
        assert_eq!(who("ana"), Some(json!("Ana")), "ben's composing run overwrote ana's payload");
        assert_eq!(who("ben"), Some(json!("Ben")), "control: ben keeps the payload he composed with");
    }

    fn counter_page() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "pages", "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "View", "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [{ "name": "Page", "linkedEntity": "View",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }], "transitions": [
                    { "from": "idle", "to": "shown", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "@entity.n" }]] }] } }],
            "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.register_schema(schema).unwrap();
        let id = crate::process_result::store_row_id(crate::process_result::RUNTIME_SINGLETON);
        kernel.entity_source().write("View", id, &from_json_value(&json!({ "id": id, "n": 1 })).unwrap()).unwrap();
        kernel
    }

    fn mount(kernel: &RuntimeKernel, session: &str) {
        let turn = kernel.host_turn(Some(session));
        turn.dispatch("Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    }

    fn repaint(kernel: &RuntimeKernel, session: &str) -> Vec<Rerender> {
        let turn = kernel.host_turn(Some(session));
        turn.rerender_stale()
    }

    fn kernel_writes_n(kernel: &RuntimeKernel, n: i64) {
        let id = crate::process_result::store_row_id(crate::process_result::RUNTIME_SINGLETON);
        kernel.entity_source().write("View", id, &from_json_value(&json!({ "id": id, "n": n })).unwrap()).unwrap();
        kernel.rows.note_write("View");
    }

    #[test]
    fn a_row_write_repaints_every_session_that_shows_the_row_not_only_the_first_to_repaint() {
        let kernel = counter_page();
        mount(&kernel, "ana");
        mount(&kernel, "ben");
        kernel.set_runs_client_traits(true);
        assert!(repaint(&kernel, "ana").is_empty(), "control: nothing changed since ana painted");
        assert!(repaint(&kernel, "ben").is_empty(), "control: nothing changed since ben painted");
        kernel_writes_n(&kernel, 2);
        assert_eq!(repaint(&kernel, "ana").len(), 1, "ana's page reads the written row");
        assert_eq!(repaint(&kernel, "ben").len(), 1, "ana's repaint took the write, so ben's page never learns the row changed");
    }

    #[test]
    fn control_one_session_repaints_a_row_write_once() {
        let kernel = counter_page();
        mount(&kernel, "ana");
        kernel.set_runs_client_traits(true);
        assert!(repaint(&kernel, "ana").is_empty());
        kernel_writes_n(&kernel, 2);
        assert_eq!(repaint(&kernel, "ana").len(), 1);
        assert!(repaint(&kernel, "ana").is_empty(), "a second repaint with nothing new is empty");
    }

    fn store_writes_n(kernel: &RuntimeKernel, n: i64) {
        let id = crate::process_result::store_row_id(crate::process_result::RUNTIME_SINGLETON);
        kernel.entity_source().write("View", id, &from_json_value(&json!({ "id": id, "n": n })).unwrap()).unwrap();
    }

    #[test]
    fn a_store_write_repaints_every_session_that_shows_the_instance_not_only_the_first_to_repaint() {
        let kernel = counter_page();
        mount(&kernel, "ana");
        mount(&kernel, "ben");
        kernel.set_runs_client_traits(true);
        assert!(repaint(&kernel, "ana").is_empty());
        assert!(repaint(&kernel, "ben").is_empty());
        store_writes_n(&kernel, 2);
        assert_eq!(repaint(&kernel, "ana").len(), 1, "ana's page reads the replaced row");
        assert_eq!(repaint(&kernel, "ben").len(), 1, "ana's repaint recorded what ben saw, so ben's page never learns the row changed");
    }

    #[test]
    fn control_one_session_repaints_a_store_write_once() {
        let kernel = counter_page();
        mount(&kernel, "ana");
        kernel.set_runs_client_traits(true);
        assert!(repaint(&kernel, "ana").is_empty());
        store_writes_n(&kernel, 2);
        assert_eq!(repaint(&kernel, "ana").len(), 1);
        assert!(repaint(&kernel, "ana").is_empty(), "a second repaint with nothing new is empty");
    }

    #[test]
    fn a_freed_session_leaves_nothing_it_saw_at_a_repaint() {
        let kernel = counter_page();
        mount(&kernel, "ana");
        kernel.set_runs_client_traits(true);
        assert!(repaint(&kernel, "ana").is_empty());
        assert!(kernel.records.count(|record| record.repaint_seen.len()) > 0, "control: the repaint recorded what ana saw");
        kernel.free_session("ana");
        assert!(kernel.records.count(|record| record.repaint_seen.len()) == 0, "a freed session's repaint record is still held");
    }

    #[test]
    fn control_a_session_holds_the_render_it_painted() {
        let kernel = page();
        {
            let turn = kernel.host_turn(Some("ana"));
            turn.dispatch("Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
        }
        assert_eq!(painted(&kernel, "ana"), 1);
    }

    /// EXEC-STEP-5 with EXEC-DIST-9: another session mounting the page forgets only its own render, never `ana`'s.
    #[test]
    fn a_page_mounted_in_one_session_keeps_another_sessions_render_of_it() {
        let kernel = page();
        mount(&kernel, "ana");
        assert_eq!(painted(&kernel, "ana"), 1, "control: ana painted the page");
        {
            let turn = kernel.host_turn(Some("ben"));
            turn.mount_traits(["Page"]);
        }
        assert_eq!(painted(&kernel, "ana"), 1, "ben's mount of the page forgot ana's render of it");
    }

    /// EXEC-STEP-5 with EXEC-DIST-9: another session's page switch clears only its own renders, never `ana`'s.
    #[test]
    fn a_page_remounted_in_one_session_keeps_another_sessions_render() {
        let kernel = page();
        mount(&kernel, "ana");
        assert_eq!(painted(&kernel, "ana"), 1, "control: ana painted the page");
        {
            let turn = kernel.host_turn(Some("ben"));
            turn.remount_traits(["Page"]);
        }
        assert_eq!(painted(&kernel, "ana"), 1, "ben's remount forgot ana's render");
    }

    /// EXEC-STEP-5 with EXEC-DIST-9: another session unmounting the page forgets only its own render, never `ana`'s.
    #[test]
    fn a_page_unmounted_in_one_session_keeps_another_sessions_render() {
        let kernel = page();
        mount(&kernel, "ana");
        mount(&kernel, "ben");
        assert_eq!(painted(&kernel, "ana"), 1, "control: ana painted the page");
        assert_eq!(painted(&kernel, "ben"), 1, "control: ben painted the page");
        {
            let turn = kernel.host_turn(Some("ben"));
            turn.unmount_traits(["Page"]);
        }
        assert_eq!(painted(&kernel, "ben"), 0, "control: ben's unmount forgot ben's own render");
        assert_eq!(painted(&kernel, "ana"), 1, "ben's unmount forgot ana's render");
    }
}
