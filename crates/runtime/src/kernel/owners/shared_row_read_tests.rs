    use super::store_call_tests::served_on;
    use super::*;
    use crate::effects::LiveBroadcastItem;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::FrameWrite;
    use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use serde_json::json;

    /// `Line`, a keyed row of a route page whose entity only its owner reads; `held` adds a field.
    fn schema(held: Option<serde_json::Value>) -> serde_json::Value {
        let mut fields = vec![json!({ "name": "id", "type": "string" }), json!({ "name": "ownerId", "type": "string" }), json!({ "name": "title", "type": "string" })];
        fields.extend(held);
        json!({ "name": "owned", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Doc", "persistence": "runtime", "read_policy": ["=", "@entity.ownerId", "@user.id"], "fields": fields },
            "traits": [
                { "name": "Desk", "linkedEntity": "Doc",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] },
                      { "event": "PINNED", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "pin", "type": "Doc" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] },
                      { "from": "idle", "to": "idle", "event": "PINS", "effects": [["emit", "PINNED", { "key": "@payload.key", "pin": "@payload.pin" }]] }] } },
                { "name": "Line", "linkedEntity": "Doc",
                  "emits": [{ "event": "SAID", "scope": "external", "payloadSchema": [] }],
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } },
                      { "event": "PINNED", "triggers": "SHOW", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WORK" },
                      { "from": "idle", "to": "idle", "event": "LET", "effects": [
                          ["set", "@entity.ownerId", "@payload.owner"],
                          ["set", "@entity.title", "secret"],
                          ["let", [["held", "@entity.title"]],
                              ["let", [["shown", "@held"]],
                                  ["render-ui", "main", { "type": "typography", "content": "@shown" }]]]] },
                      { "from": "idle", "to": "idle", "event": "SAY", "effects": [
                          ["set", "@entity.ownerId", "@payload.owner"],
                          ["render-ui", "main", { "type": "typography", "content": "@payload.say" }]] },
                      { "from": "idle", "to": "idle", "event": "SHOW", "effects": [
                          ["render-ui", "main", { "type": "typography", "content": "@payload.pin.title" }]] },
                      { "from": "idle", "to": "idle", "event": "NAME", "effects": [
                          ["set", "@entity.ownerId", "anonymous"],
                          ["set", "@entity.title", "@payload.title"]] },
                      { "from": "idle", "to": "idle", "event": "PEEK", "effects": [
                          ["render-ui", "main", { "type": "typography", "content": "@entity.title" }],
                          ["emit", "SAID", {}]] },
                      { "from": "idle", "to": "idle", "event": "SAVE", "effects": [
                          ["set", "@entity.ownerId", "@payload.owner"],
                          ["set", "@entity.title", "secret"],
                          ["persist", "update", "Doc", "@entity"],
                          ["emit", "SAID", {}]] },
                      { "from": "idle", "to": "idle", "event": "WRITE", "effects": [
                          ["set", "@entity.ownerId", "@payload.owner"],
                          ["set", "@entity.title", "secret"],
                          ["render-ui", "main", { "type": "typography", "content": "@entity.title" }],
                          ["emit", "SAID", {}]] }] } },
                { "name": "Mirror", "linkedEntity": "Doc",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "LOOK" }] } }],
            "pages": [{ "name": "Front", "path": "/", "traits": [{ "ref": "Desk" }, { "ref": "Line" }, { "ref": "Mirror" }] }] }] })
    }

    fn owned_rows() -> Arc<RuntimeKernel> {
        served_on(true, schema(None))
    }

    /// `program` with `Mirror` a row process of its own, which `LOOK` leaves `open`: not quiet, so its instance lives.
    fn beside(mut program: serde_json::Value) -> serde_json::Value {
        let mirror = &mut program["orbitals"][0]["traits"][2];
        mirror["listens"] = json!([{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }]);
        mirror["stateMachine"]["states"] = json!([{ "name": "idle", "isInitial": true }, { "name": "open" }]);
        mirror["stateMachine"]["transitions"] = json!([{ "from": "idle", "to": "open", "event": "LOOK" }, { "from": "open", "to": "open", "event": "LOOK" },
            { "from": "idle", "to": "idle", "event": "WORK" }, { "from": "open", "to": "open", "event": "WORK" },
            // Its page is sent the fields it reads (EXEC-DIST-8): this arm reads the title.
            { "from": "open", "to": "open", "event": "SEE", "effects": [["render-ui", "main", { "type": "typography", "content": "@entity.title" }]] }]);
        let mut clerk = program["orbitals"][0]["traits"][1].clone();
        clerk["name"] = json!("Clerk");
        clerk.as_object_mut().unwrap().remove("listens");
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(clerk);
        program["orbitals"][0]["pages"][0]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Clerk" }));
        program
    }

    fn store_open_row(kernel: &RuntimeKernel) {
        let row = from_json_value(&json!({ "id": "k1", "ownerId": "anonymous", "title": "open" })).unwrap();
        kernel.entity_source().write("Doc", "k1", &row).unwrap();
    }

    fn save_line(kernel: &RuntimeKernel, owner: &str) {
        save_by(kernel, "Line", owner);
    }

    fn save_by(kernel: &RuntimeKernel, writer: &str, owner: &str) {
        let outcomes = kernel.program_turn().dispatch(writer, Some("k1"), "SAVE", from_json_value(&json!({ "owner": owner })).unwrap()).unwrap();
        assert!(outcomes.iter().any(|(_, result)| result.executed && result.effect_results.iter().all(|effect| !effect.is_failed())), "{outcomes:?}");
    }

    /// Row `k1` stored, `Mirror`, a row process of its own, holding it (`held`) or not.
    fn held_mirror(held: bool) -> Arc<RuntimeKernel> {
        let kernel = served_on(true, beside(schema(None)));
        if held {
            kernel.program_turn().dispatch("Mirror", Some("k1"), "LOOK", Value::Null).unwrap();
            kernel.settle_host_work();
        }
        store_open_row(&kernel);
        kernel
    }

    fn saved_beside(held: bool) -> Arc<RuntimeKernel> {
        let kernel = held_mirror(held);
        save_line(&kernel, "anonymous");
        kernel.settle_host_work();
        kernel
    }

    fn mirror_reads_secret(kernel: &RuntimeKernel) -> bool {
        format!("{:?}", kernel.program_turn().snapshot_trait("Mirror", Some("k1")).entity).contains("secret")
    }

    fn mirror_process(kernel: &RuntimeKernel) -> ProcessId {
        kernel.owner_of_instance("Mirror", "k1", None)
    }

    fn mirror_mail(kernel: &RuntimeKernel) -> usize {
        kernel.owner_pool().procs.with(&mirror_process(kernel), |proc| proc.queue.len()).unwrap_or(0)
    }

    #[test]
    fn a_sibling_mid_step_reads_once_its_row_is_let_go_and_waiting_saves_are_one_notice() {
        let kernel = held_mirror(true);
        let holding = kernel.owner_pool().hold(mirror_process(&kernel));
        save_by(&kernel, "Clerk", "anonymous");
        save_by(&kernel, "Clerk", "anonymous");
        kernel.settle_host_work();
        assert_eq!(mirror_mail(&kernel), 1);
        assert!(!mirror_reads_secret(&kernel), "a held row's frame was written from outside its turn");
        drop(holding);
        kernel.settle_host_work();
        assert_eq!(mirror_mail(&kernel), 0);
        assert!(mirror_reads_secret(&kernel));
        let _holding = kernel.owner_pool().hold(mirror_process(&kernel));
        save_by(&kernel, "Clerk", "anonymous");
        assert_eq!(mirror_mail(&kernel), 1, "control: a save after the read posts a new notice");
    }

    #[test]
    fn a_sibling_whose_row_was_deleted_before_it_read_writes_nothing_and_lets_the_row_go() {
        let kernel = held_mirror(true);
        let holding = kernel.owner_pool().hold(mirror_process(&kernel));
        save_by(&kernel, "Clerk", "anonymous");
        kernel.entity_source().delete("Doc", "k1").unwrap();
        drop(holding);
        kernel.settle_host_work();
        assert!(!mirror_reads_secret(&kernel));
        let outcomes = kernel.program_turn().dispatch("Mirror", Some("k1"), "LOOK", Value::Null).unwrap();
        assert!(outcomes.iter().any(|(_, result)| result.executed), "{outcomes:?}");
        assert_eq!(mirror_mail(&kernel), 0);
    }

    /// What `ana`, with only `Mirror`'s row open, is pushed for a program step saving the row as `owner`'s.
    fn mirror_watched(owner: &str) -> String {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(from_json_value(&beside(schema(None))).unwrap()).unwrap();
        kernel.serve_here();
        kernel.collect_published_live();
        kernel.mount_client("ana", "Work", ["Mirror"]);
        kernel.note_open("ana", "Mirror", "k1");
        kernel.detached_turn().dispatch("Mirror", Some("k1"), "LOOK", Value::Null).unwrap();
        kernel.settle_host_work();
        kernel.take_published_live();
        store_open_row(&kernel);
        save_line(&kernel, owner);
        kernel.settle_host_work();
        format!("{:?}", kernel.take_published_live().iter().filter_map(|item| item.dispatch.as_ref()).collect::<Vec<_>>())
    }

    #[test]
    fn a_sibling_rows_watcher_is_pushed_the_row_it_read_again() {
        let pushed = mirror_watched("anonymous");
        assert!(pushed.contains("secret") && pushed.contains("Mirror"), "{pushed}");
        assert!(!pushed.contains("NoMatchingTransition") && pushed.contains("guard_failed: None"), "a row read again ran no step: {pushed}");
    }

    #[test]
    fn control_a_sibling_rows_watcher_the_read_refuses_is_pushed_no_field() {
        let pushed = mirror_watched("zed");
        assert!(!pushed.contains("secret"), "{pushed}");
    }

    /// The renders held and the render mail left for `ana` and the program right after `ana`'s dispatch returns, where
    /// `Line`'s `WORK` draws (`draws`).
    fn drawn_by_a_call(draws: bool, trait_name: &str, row: Option<&str>, event: &str) -> (usize, usize) {
        let mut program = schema(None);
        if draws {
            program["orbitals"][0]["traits"][1]["stateMachine"]["transitions"][0]["effects"] = json!([["render-ui", "main", { "type": "typography", "content": "@entity.id" }]]);
        }
        let kernel = served_on(true, program);
        kernel.host_turn(Some("ana")).dispatch(trait_name, row, event, from_json_value(&json!({ "key": "k1" })).unwrap()).unwrap();
        let owners = [orbital_core_base::session_key::SessionKey::viewer("ana").unwrap(), orbital_core_base::session_key::SessionKey::Program];
        (
            owners.iter().map(|owner| kernel.renders.held_for(owner)).sum(),
            owners.iter().map(|owner| kernel.records.read(owner, |record| record.render_mail.len()).unwrap_or(0)).sum(),
        )
    }

    #[test]
    fn a_caller_holds_its_called_seeds_render_when_it_answers() {
        assert_eq!(drawn_by_a_call(true, "Line", Some("k1"), "WORK"), (1, 0));
    }

    #[test]
    fn a_caller_holds_its_cascades_called_render_when_it_answers() {
        assert_eq!(drawn_by_a_call(true, "Desk", None, "GO"), (1, 0));
    }

    #[test]
    fn control_a_called_step_that_draws_nothing_leaves_no_render_and_no_mail() {
        assert_eq!(drawn_by_a_call(false, "Desk", None, "GO"), (0, 0));
    }

    #[test]
    fn a_saved_rows_sibling_process_reads_it_in_its_own_turn() {
        let kernel = saved_beside(true);
        let frame = format!("{:?}", kernel.program_turn().snapshot_trait("Mirror", Some("k1")).entity);
        assert!(frame.contains("secret"), "{frame}");
    }

    #[test]
    fn control_a_save_tells_no_sibling_row_that_holds_no_instance() {
        let kernel = saved_beside(false);
        assert_eq!(mirror_mail(&kernel), 0);
        assert!(kernel.program_turn().get_state("Mirror", Some("k1")).is_none());
    }

    /// A kernel whose published live items the test takes.
    fn heard(held: Option<serde_json::Value>) -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(from_json_value(&schema(held)).unwrap()).unwrap();
        kernel.serve_here();
        kernel.collect_published_live();
        kernel.mount_client("ana", "Work", ["Line"]);
        kernel.note_open("ana", "Line", "k1");
        kernel
    }

    fn write(turn: &crate::kernel::Turn<'_>, owner: &str) -> Vec<(String, ProcessEventResult)> {
        turn.dispatch("Line", Some("k1"), "WRITE", from_json_value(&json!({ "owner": owner })).unwrap()).unwrap()
    }

    /// A stored row `owner` owns that no frame holds, and a step on it that writes nothing.
    fn peek(kernel: &RuntimeKernel, turn: &crate::kernel::Turn<'_>, owner: &str) -> Vec<(String, ProcessEventResult)> {
        let row = from_json_value(&json!({ "id": "k1", "ownerId": owner, "title": "secret" })).unwrap();
        kernel.entity_source().write("Doc", "k1", &row).unwrap();
        turn.dispatch("Line", Some("k1"), "PEEK", Value::Null).unwrap()
    }

    fn sends_title(writes: &[(String, FrameWrite)]) -> bool {
        writes.iter().any(|(_, write)| matches!(write, FrameWrite::Fields(fields) if fields.get("title").is_some()))
    }

    fn paints(outcomes: &[(String, ProcessEventResult)]) -> bool {
        outcomes.iter().flat_map(|(_, result)| &result.effect_results).any(|result| matches!(&result.effect, Effect::RenderUi { content, .. } if !content.is_null()))
    }

    /// What `bo`, signed out, is sealed and painted by its own step on a row `owner` owns.
    fn asked(owner: &str, whole: bool) -> (bool, bool) {
        let kernel = owned_rows();
        let turn = kernel.host_turn(Some("bo"));
        let outcomes = write(&turn, owner);
        (sends_title(&turn.frame_writes(&outcomes, Some("k1"), whole)), paints(&outcomes))
    }

    #[test]
    fn a_viewer_the_rows_read_refuses_gets_no_frame_of_it() {
        assert!(!asked("zed", false).0);
    }

    #[test]
    fn a_viewer_the_rows_read_refuses_gets_no_frame_of_it_on_a_mount() {
        assert!(!asked("zed", true).0);
    }

    #[test]
    fn a_viewer_the_rows_read_refuses_gets_no_paint_of_it() {
        assert!(!asked("zed", false).1);
    }

    #[test]
    fn control_a_viewer_who_may_read_the_row_gets_its_frame_and_paint() {
        assert_eq!(asked("anonymous", false), (true, true));
        assert!(asked("anonymous", true).0);
    }

    /// The paints, `SAID` emits and frame ops naming the title in what `items` push.
    fn counted(items: &[LiveBroadcastItem]) -> (usize, usize, bool) {
        items.iter().filter_map(|item| item.dispatch.as_ref()).fold((0, 0, false), |(effects, said, title), dispatch| {
            (
                effects + dispatch.response.client_effects().len(),
                said + dispatch.response.emitted_events.iter().filter(|emitted| emitted.event == "SAID").count(),
                title || format!("{:?}", dispatch.response.frames).contains("secret"),
            )
        })
    }

    /// What `ana`, with the row open, is pushed for a program step on a row `owner` owns.
    fn pushed(owner: &str, held: Option<serde_json::Value>) -> (usize, usize, bool) {
        let kernel = heard(held);
        write(&kernel.detached_turn(), owner);
        kernel.settle_host_work();
        counted(&kernel.take_published_live())
    }

    #[test]
    fn a_watcher_the_rows_read_refuses_is_pushed_no_paint_emit_or_field() {
        assert_eq!(pushed("zed", None), (0, 0, false));
    }

    #[test]
    fn a_watcher_the_rows_read_refuses_is_not_told_the_step_ran() {
        let kernel = heard(None);
        write(&kernel.detached_turn(), "zed");
        kernel.settle_host_work();
        assert!(kernel.take_published_live().iter().all(|item| item.dispatch.is_none()));
    }

    #[test]
    fn control_a_watcher_who_may_read_the_row_is_pushed_all_three() {
        assert_eq!(pushed("anonymous", None), (1, 1, true));
    }

    /// A field that makes `Line`'s entity hold rows, so a watcher draws for itself.
    fn rows_field() -> serde_json::Value {
        json!({ "name": "pinned", "type": "relation", "relation": { "entity": "Doc" }, "intrinsic": true })
    }

    /// Whether a paint pushed to `ana` after a timer's step on a row `owner` owns shows the value it wrote; `open` is
    /// whether her page has the row open.
    fn redrawn(owner: &str, open: bool) -> (usize, bool) {
        let kernel = heard(Some(rows_field()));
        if !open {
            kernel.forget_open(&orbital_core_base::session_key::SessionKey::viewer("ana").unwrap());
        }
        write(&kernel.detached_turn(), owner);
        kernel.settle_host_work();
        let items = kernel.take_published_live();
        let shown = items.iter().filter_map(|item| item.dispatch.as_ref()).any(|dispatch| format!("{:?}", dispatch.response.client_effects()).contains("secret"));
        (counted(&items).0, shown)
    }

    #[test]
    fn a_watcher_of_a_trait_holding_rows_is_redrawn_the_rows_new_value() {
        assert_eq!(redrawn("anonymous", true), (1, true));
    }

    #[test]
    fn a_watcher_the_rows_read_refuses_is_redrawn_nothing() {
        assert_eq!(redrawn("zed", true), (0, false));
    }

    #[test]
    fn control_a_page_without_the_row_open_is_redrawn_nothing() {
        assert_eq!(redrawn("anonymous", false), (0, false));
    }

    /// Whether what `ana`, with the row open, is redrawn after a program's `event` on it, given `owner`, shows `secret`.
    fn redrawn_shows(event: &str, owner: &str) -> bool {
        let kernel = heard(Some(rows_field()));
        kernel.detached_turn().dispatch("Line", Some("k1"), event, from_json_value(&json!({ "owner": owner, "say": "secret" })).unwrap()).unwrap();
        kernel.settle_host_work();
        kernel.take_published_live().iter().filter_map(|item| item.dispatch.as_ref()).any(|dispatch| format!("{:?}", dispatch.response.client_effects()).contains("secret"))
    }

    #[test]
    fn a_watcher_is_redrawn_a_render_inside_lets() {
        assert!(redrawn_shows("LET", "anonymous"));
    }

    #[test]
    fn a_watcher_the_rows_read_refuses_is_redrawn_nothing_inside_lets() {
        assert!(!redrawn_shows("LET", "zed"));
    }

    #[test]
    fn a_watcher_is_redrawn_a_render_that_reads_the_payload() {
        assert!(redrawn_shows("SAY", "anonymous"));
    }

    /// Whether anything pushed to `ana`, who may read the row, carries the title of the row the step's payload holds,
    /// which `owner` owns.
    fn pushed_pin(owner: &str) -> bool {
        let kernel = heard(None);
        let row = from_json_value(&json!({ "id": "k1", "ownerId": "anonymous", "title": "open" })).unwrap();
        kernel.entity_source().write("Doc", "k1", &row).unwrap();
        let pin = json!({ "key": "k1", "pin": { "id": "k2", "ownerId": owner, "title": "pinned-title" } });
        kernel.detached_turn().dispatch("Desk", None, "PINS", from_json_value(&pin).unwrap()).unwrap();
        kernel.settle_host_work();
        let items = kernel.take_published_live();
        format!("{:?}", items.iter().filter(|item| item.dispatch.is_some()).collect::<Vec<_>>()).contains("pinned-title")
    }

    #[test]
    fn a_watcher_is_pushed_nothing_of_a_payload_row_its_read_refuses() {
        assert!(!pushed_pin("zed"));
    }

    #[test]
    fn control_a_watcher_is_redrawn_a_payload_row_it_may_read() {
        assert!(pushed_pin("anonymous"));
    }

    /// Whether the push of a step that wrote nothing on a stored row `owner` owns reaches `ana` with anything of it.
    fn pushed_quiet(owner: &str) -> (usize, usize) {
        let kernel = heard(None);
        peek(&kernel, &kernel.detached_turn(), owner);
        kernel.settle_host_work();
        let (effects, said, _) = counted(&kernel.take_published_live());
        (effects, said)
    }

    #[test]
    fn a_dropped_row_is_not_pushed_to_a_viewer_its_read_refuses() {
        assert_eq!(pushed_quiet("zed"), (0, 0));
    }

    #[test]
    fn control_a_dropped_row_is_pushed_to_a_viewer_who_may_read_it() {
        assert_eq!(pushed_quiet("anonymous"), (1, 1));
    }

    fn sealed_quiet(owner: &str) -> bool {
        let kernel = owned_rows();
        let turn = kernel.host_turn(Some("bo"));
        let outcomes = peek(&kernel, &turn, owner);
        sends_title(&turn.frame_writes(&outcomes, Some("k1"), true))
    }

    #[test]
    fn a_dropped_row_is_not_sealed_for_a_viewer_its_read_refuses() {
        assert!(!sealed_quiet("zed"));
    }

    #[test]
    fn control_a_dropped_row_is_sealed_for_a_viewer_who_may_read_it() {
        assert!(sealed_quiet("anonymous"));
    }

    /// The viewer of `turn` holds `Mirror`, a session trait over the row, while it may still read the row.
    fn mirrors(kernel: &RuntimeKernel, turn: &crate::kernel::Turn<'_>) {
        let row = from_json_value(&json!({ "id": "k1", "ownerId": "anonymous", "title": "open" })).unwrap();
        kernel.entity_source().write("Doc", "k1", &row).unwrap();
        turn.dispatch("Mirror", Some("k1"), "LOOK", Value::Null).unwrap();
    }

    fn save(turn: &crate::kernel::Turn<'_>, owner: &str) -> Vec<(String, ProcessEventResult)> {
        turn.dispatch("Line", Some("k1"), "SAVE", from_json_value(&json!({ "owner": owner })).unwrap()).unwrap()
    }

    /// Whether a later whole snapshot of `turn`'s session sends the saved title.
    fn snapshot_sends(turn: &crate::kernel::Turn<'_>) -> bool {
        format!("{:?}", turn.frame_writes(&[], Some("k1"), true)).contains("secret")
    }

    /// What `bo`, holding the mirror, gets of its own request saving the row as `owner`'s: the title in the answer's
    /// frames, the `SAID` emits, the row's state, and the title in a later snapshot.
    fn answered_beside(owner: &str) -> (bool, usize, bool, bool) {
        let kernel = owned_rows();
        let turn = kernel.host_turn(Some("bo"));
        mirrors(&kernel, &turn);
        let outcomes = save(&turn, owner);
        let response = turn.response_for(&outcomes, "Line", "SAVE");
        let said = response.emitted_events.iter().filter(|emitted| emitted.event == "SAID").count();
        (format!("{:?}", response.frames).contains("secret"), said, response.states.contains_key("Line"), snapshot_sends(&turn))
    }

    #[test]
    fn a_session_trait_beside_a_refused_row_gets_nothing_of_it_from_its_own_request() {
        assert_eq!(answered_beside("zed"), (false, 0, false, false));
    }

    #[test]
    fn control_a_session_trait_beside_a_readable_row_gets_it_from_its_own_request() {
        assert_eq!(answered_beside("anonymous"), (true, 1, true, true));
    }

    /// What `ana`, holding the mirror with the row open, gets of a program step saving the row as `owner`'s: the title in
    /// the push, and in a later snapshot.
    fn pushed_beside(owner: &str) -> (bool, bool) {
        let kernel = heard(None);
        kernel.mount_client("ana", "Work", ["Line", "Mirror"]);
        mirrors(&kernel, &kernel.host_turn(Some("ana")));
        kernel.settle_host_work();
        kernel.take_published_live();
        save(&kernel.detached_turn(), owner);
        kernel.settle_host_work();
        let (_, _, title) = counted(&kernel.take_published_live());
        (title, snapshot_sends(&kernel.host_turn(Some("ana"))))
    }

    #[test]
    fn a_session_trait_beside_a_refused_row_gets_nothing_of_it_from_a_push() {
        assert_eq!(pushed_beside("zed"), (false, false));
    }

    #[test]
    fn control_a_session_trait_beside_a_readable_row_gets_it_from_a_push() {
        assert_eq!(pushed_beside("anonymous"), (true, true));
    }

    /// Whether the hops of `bo`'s own answer on a row `owner` owns name the row's trait.
    fn answer_hops_name_the_row(owner: &str) -> bool {
        let kernel = owned_rows();
        let turn = kernel.host_turn(Some("bo"));
        let outcomes = write(&turn, owner);
        let mut response = turn.response_for(&outcomes, "Line", "WRITE");
        kernel.stamp_hops(&mut response, &outcomes);
        turn.withhold_hidden(&mut response, &outcomes, Some("k1"));
        response.transitions.iter().flatten().any(|hop| hop.trait_name == "Line")
    }

    /// The `SAID` emits and the state `bo` is answered for its step on the row as `first`'s, once a later program step
    /// made the row `later`'s.
    fn answered_after_a_later_step(first: &str, later: &str) -> (usize, bool) {
        let kernel = heard(None);
        let turn = kernel.host_turn(Some("bo"));
        let outcomes = write(&turn, first);
        write(&kernel.detached_turn(), later);
        kernel.settle_host_work();
        let response = turn.response_for(&outcomes, "Line", "WRITE");
        (response.emitted_events.iter().filter(|emitted| emitted.event == "SAID").count(), response.states.contains_key("Line"))
    }

    #[test]
    fn a_refused_step_stays_withheld_when_a_later_step_makes_the_row_readable() {
        assert_eq!(answered_after_a_later_step("zed", "anonymous"), (0, false));
    }

    #[test]
    fn a_readable_step_is_answered_when_a_later_step_makes_the_row_unreadable() {
        assert_eq!(answered_after_a_later_step("anonymous", "zed"), (1, true));
    }

    #[test]
    fn control_a_step_on_a_row_that_stays_readable_is_answered() {
        assert_eq!(answered_after_a_later_step("anonymous", "anonymous"), (1, true));
    }

    #[test]
    fn a_viewer_the_rows_read_refuses_gets_no_hop_of_it() {
        assert!(!answer_hops_name_the_row("zed"));
    }

    /// Whether `bo` is told the emit of its step on a row `first` owns, once another step has left the row to `then`.
    fn answer_emits_after(first: &str, then: &str) -> bool {
        let kernel = owned_rows();
        let turn = kernel.host_turn(Some("bo"));
        let outcomes = write(&turn, first);
        write(&kernel.host_turn(Some("cy")), then);
        let mut response = crate::effects::EventResponse::from_process_results(&outcomes, "Line", "WRITE");
        kernel.stamp_emitted_sources(&mut response);
        turn.withhold_hidden(&mut response, &outcomes, None);
        response.emitted_events.iter().any(|emitted| emitted.event == "SAID")
    }

    #[test]
    fn a_later_step_that_opens_the_row_does_not_release_an_earlier_refused_steps_emit() {
        assert!(!answer_emits_after("zed", "anonymous"));
    }

    #[test]
    fn control_a_readable_steps_emit_is_told_whatever_a_later_step_leaves() {
        assert!(answer_emits_after("anonymous", "zed"));
    }

    #[test]
    fn control_a_viewer_who_may_read_the_row_gets_its_hop() {
        assert!(answer_hops_name_the_row("anonymous"));
    }

    /// Whether what `ana` is pushed for a program step on a row `owner` owns carries the step's states or payload.
    fn push_carries_the_step(owner: &str) -> (bool, bool) {
        let kernel = heard(None);
        write(&kernel.detached_turn(), owner);
        kernel.settle_host_work();
        let items = kernel.take_published_live();
        let pushed = format!("{:?}", items.iter().filter_map(|item| item.dispatch.as_ref()).collect::<Vec<_>>());
        let hops = items.iter().filter_map(|item| item.dispatch.as_ref()).any(|dispatch| dispatch.response.transitions.is_some());
        (hops, pushed.contains(&format!("{:?}", { let owner: Value = from_json_value(&json!(owner)).unwrap(); owner })))
    }

    #[test]
    fn a_watcher_the_rows_read_refuses_is_pushed_no_hop_or_payload() {
        assert_eq!(push_carries_the_step("zed"), (false, false));
    }

    #[test]
    fn control_a_watcher_who_may_read_the_row_is_pushed_its_hop() {
        assert!(push_carries_the_step("anonymous").0);
    }

    #[test]
    fn a_rows_steps_reach_its_watcher_in_the_order_the_row_committed_them() {
        let kernel = heard(None);
        let turn = kernel.detached_turn();
        for title in ["first", "second"] {
            turn.dispatch("Line", Some("k1"), "NAME", from_json_value(&json!({ "title": title })).unwrap()).unwrap();
        }
        kernel.settle_host_work();
        let heard: Vec<String> = kernel.take_published_live().iter().filter_map(|item| item.dispatch.as_ref()).map(|dispatch| format!("{:?}", dispatch.response.frames)).collect();
        assert_eq!(heard.len(), 2, "each step pushes as it commits, with no answer composed: {heard:?}");
        assert!(heard[0].contains("first") && heard[1].contains("second"), "{heard:?}");
    }

    #[test]
    fn control_a_step_a_session_asked_for_pushes_no_watcher() {
        let kernel = heard(None);
        write(&kernel.host_turn(Some("bo")), "anonymous");
        kernel.settle_host_work();
        assert!(kernel.take_published_live().is_empty());
    }

    #[test]
    fn a_push_writes_nothing_of_a_watcher_until_the_watchers_own_turn_runs() {
        let kernel = heard(None);
        let woken = Arc::new(AtomicUsize::new(0));
        let wake = Arc::clone(&woken);
        kernel.on_landed(Arc::new(move || {
            wake.fetch_add(1, Ordering::SeqCst);
        }));
        let ana = orbital_core_base::session_key::SessionKey::viewer("ana").unwrap();
        let before = kernel.records.view_held_for(&ana);
        write(&kernel.detached_turn(), "anonymous");
        assert!(woken.load(Ordering::SeqCst) > 0, "the host of a lane it drives was not told of the mail");
        assert!(kernel.take_published_live().is_empty(), "the push was composed outside the watcher's turn");
        assert_eq!(kernel.records.view_held_for(&ana), before, "the watcher's record was written outside its turn");
        kernel.settle_host_work();
        assert_eq!(kernel.take_published_live().len(), 1);
    }

    #[test]
    fn a_push_replaces_the_render_the_watcher_had_kept_of_the_slot() {
        let kernel = heard(None);
        let held_under = {
            let turn = kernel.host_turn(Some("ana"));
            // A shared row's step keeps its drawing with the row; what `ana`'s session keeps is what it drew itself.
            let content: Value = from_json_value(&json!({ "type": "typography", "content": "before" })).unwrap();
            let mut resolved = [crate::kernel::EffectResult::executed(Effect::RenderUi { slot: "main".to_string(), content: content.clone() })];
            turn.record_renders("Line", "k1", vec![("main".to_string(), content, None)], &mut resolved, &Default::default(), None);
            turn.session_eid("k1")
        };
        assert!(kernel.renders.kept("Line", &held_under, "main").is_some(), "control: ana's session holds a render of the slot");
        write(&kernel.detached_turn(), "anonymous");
        kernel.settle_host_work();
        assert!(kernel.renders.kept("Line", &held_under, "main").is_none(), "a repaint could bring back what the push replaced");
    }
