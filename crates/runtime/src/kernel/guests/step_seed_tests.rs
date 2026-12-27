    //! `program/dispatch`'s `entity` seed: the addressed guest trait steps from it and keeps it as its frame, for the
    //! guest's opener holding the guest spawn grant, and is refused anywhere else.

    use super::{KernelConfig, OrbitalSchema, RuntimeEnvironment, RuntimeKernel, Value, ValueMap};
    use crate::agent_ports::guest_failure;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::guest_hosting::{GuestDispatch, GuestHost, GuestHosting, GuestIntegrations, GuestLegDone, GuestMount, GuestStepLater, MountDone, SettleDone};
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::os::OsErrorKind;
    use serde_json::json;
    use std::sync::Arc;

    const SHAPE: &str = "`entity` seeds one unkeyed step of a named trait";

    /// A runtime entity whose one trait passes only from a `tag` of `seeded`, and goes on only while it still reads it.
    fn guest_program() -> serde_json::Value {
        json!({ "name": "G", "typeContractVersion": 1, "orbitals": [{
            "name": "G",
            "entity": { "name": "Key", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "tag", "type": "string", "default": "own" }] },
            "traits": [{ "name": "T", "linkedEntity": "Key", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "passed" }, { "name": "again" }],
                "transitions": [
                    { "from": "idle", "to": "passed", "event": "CHECK", "guard": ["=", "@entity.tag", "seeded"] },
                    { "from": "passed", "to": "again", "event": "AGAIN", "guard": ["=", "@entity.tag", "seeded"] }
                ]
            } }],
            "pages": [{ "name": "P", "path": "/p", "traits": [{ "ref": "T" }] }]
        }] })
    }

    /// How the opener opens its guest and dispatches into it.
    struct Setup {
        granted: bool,
        open: serde_json::Value,
        /// Further opener grants, beside guest spawn.
        holds: serde_json::Value,
        hosted: bool,
        key: Option<&'static str>,
    }

    impl Default for Setup {
        fn default() -> Self {
            Setup { granted: true, open: json!({ "integrations": "live" }), holds: json!({}), hosted: false, key: None }
        }
    }

    /// An opener whose `ASK` dispatches `address` with `options`, and whose `BARE_CHECK` and `BARE_AGAIN` dispatch those
    /// events with no seed; its guest already open.
    fn opened_as(setup: Setup, address: serde_json::Value, options: serde_json::Value) -> Arc<RuntimeKernel> {
        let emit = json!({ "success": "ANSWERED", "failure": "REFUSED" });
        let mut asked = options;
        let effect = match setup.key {
            Some(key) => json!(["program/dispatch", address, {}, asked, { "key": key, "emit": emit }]),
            None => {
                asked["emit"] = emit.clone();
                json!(["program/dispatch", address, {}, asked])
            }
        };
        let bare = |event: &str| json!(["program/dispatch", event, {}, { "guest": "@entity.guest", "emit": emit }]);
        let mut opener = json!({ "name": "Playground", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", setup.open, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                { "from": "idle", "to": "idle", "event": "ASK", "effects": [effect] },
                { "from": "idle", "to": "idle", "event": "BARE_CHECK", "effects": [bare("T.CHECK")] },
                { "from": "idle", "to": "idle", "event": "BARE_AGAIN", "effects": [bare("T.AGAIN")] },
                { "from": "idle", "to": "idle", "event": "ANSWERED" },
                { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
            ] } }]
        }] });
        if setup.granted {
            let mut grants = setup.holds;
            grants["kernel"] = json!([{ "target": "guest", "kinds": ["spawn"] }]);
            opener["osGrants"] = grants;
        }
        let kernel = kernel();
        if setup.hosted {
            kernel.set_guest_hosting(Arc::new(IdleHosting(Arc::new(IdleHost(self::kernel())))));
        }
        kernel.register_schema(from_json_value(&opener).expect("opener")).expect("registered");
        let payload = from_json_value(&json!({ "program": guest_program() })).expect("payload");
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", payload).expect("opens");
        kernel
    }

    fn opened(granted: bool, address: &str, options: serde_json::Value) -> Arc<RuntimeKernel> {
        opened_as(Setup { granted, ..Setup::default() }, json!(address), options)
    }

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER))
    }

    /// A host that registers its guest's program on a kernel of its own and runs nothing.
    struct IdleHost(Arc<RuntimeKernel>);

    struct IdleHosting(Arc<IdleHost>);

    impl GuestHosting for IdleHosting {
        fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            Arc::clone(&self.0) as Arc<dyn GuestHost>
        }
    }

    fn unsupported() -> crate::effects::executor::SubstrateFailure {
        guest_failure(OsErrorKind::Unsupported, "an idle host")
    }

    impl GuestHost for IdleHost {
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.0)
        }
        fn environment_of(&self, _: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
            self.0.register_schema(schema).map(|_| ()).map_err(|e| e.to_string())
        }
        fn mount_later(&self, _: GuestMount<'_>, done: MountDone) {
            done(Ok(Default::default()))
        }
        fn dispatch_later(&self, ask: GuestDispatch<'_>) {
            (ask.done)(Ok(Default::default()))
        }
        fn request_later(&self, _: &Value, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn inbound_later(&self, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn step_later(&self, ask: GuestStepLater<'_>) {
            (ask.done)(Err("an idle host".to_string()))
        }
        fn begin_leg_later(&self, _: &Value, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn settle_leg_later(&self, _: &str, done: SettleDone) {
            done(Err("an idle host".to_string()))
        }
        fn tick_pass(&self) -> Result<crate::resumable::DispatchOutcomes, String> {
            Ok(Default::default())
        }
    }

    fn step(kernel: &RuntimeKernel, event: &str) {
        crate::support::door::run(&kernel.program_turn(), "Opener", None, event, Value::Null).expect("the opener steps");
    }

    fn ask(kernel: &RuntimeKernel) {
        step(kernel, "ASK");
    }

    fn guest(kernel: &RuntimeKernel) -> Arc<RuntimeKernel> {
        kernel.guests.read().values().next().map(|session| Arc::clone(&session.kernel)).expect("a guest opened")
    }

    fn guest_state(kernel: &RuntimeKernel) -> String {
        let state = guest(kernel).program_turn().snapshot_trait("T", None).state;
        state
    }

    fn guest_tag(kernel: &RuntimeKernel, trait_name: &str) -> Option<Value> {
        let held = guest(kernel).program_turn().snapshot_trait(trait_name, None).entity;
        held.get("tag").cloned()
    }

    /// What a guest trait that never stepped reports: it holds no state record. A step, even one its guard turns
    /// away, leaves `idle` or `passed`.
    const NEVER_STEPPED: &str = "";

    fn refusal(kernel: &RuntimeKernel) -> serde_json::Value {
        serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).expect("json")["refused"].clone()
    }

    fn assert_refused(kernel: &RuntimeKernel, kind: &str, text: &str) {
        let refused = refusal(kernel);
        assert_eq!(refused["kind"], kind, "{refused}");
        assert!(refused["error"].as_str().is_some_and(|error| error.contains(text)), "{refused}");
    }

    /// `ASK` is refused with `kind` and `text`, and the guest trait holds no step and no seeded field.
    fn assert_ask_refused(kernel: &RuntimeKernel, kind: &str, text: &str) {
        assert_eq!(guest_state(kernel), NEVER_STEPPED);
        ask(kernel);
        assert_refused(kernel, kind, text);
        assert_eq!(guest_state(kernel), NEVER_STEPPED);
        assert_ne!(guest_tag(kernel, "T"), Some(Value::string("seeded")));
    }

    fn seeded() -> serde_json::Value {
        json!({ "guest": "@entity.guest", "entity": { "tag": "seeded" } })
    }

    fn seeded_with(name: &str, value: serde_json::Value) -> serde_json::Value {
        let mut options = seeded();
        options[name] = value;
        options
    }

    fn assert_shape_refused(name: &str, value: serde_json::Value) {
        assert_ask_refused(&opened(true, "T.CHECK", seeded_with(name, value)), "invalid", SHAPE);
    }

    #[test]
    fn a_guest_dispatch_with_an_entity_seed_steps_from_that_entity() {
        let kernel = opened(true, "T.CHECK", seeded());
        ask(&kernel);
        assert_eq!(guest_state(&kernel), "passed", "{}", refusal(&kernel));
    }

    #[test]
    fn control_a_guest_dispatch_without_a_seed_steps_from_its_own_entity() {
        let kernel = opened(true, "T.CHECK", json!({ "guest": "@entity.guest" }));
        ask(&kernel);
        assert_eq!(guest_state(&kernel), "idle");
    }

    #[test]
    fn a_second_unseeded_dispatch_reads_the_seeded_field() {
        let kernel = opened(true, "T.CHECK", seeded());
        ask(&kernel);
        step(&kernel, "BARE_AGAIN");
        assert_eq!(guest_state(&kernel), "again", "{}", refusal(&kernel));
    }

    #[test]
    fn a_seed_stays_when_its_step_does_not_transition() {
        let kernel = opened(true, "T.AGAIN", seeded());
        ask(&kernel);
        assert_eq!(guest_state(&kernel), "idle");
        step(&kernel, "BARE_CHECK");
        assert_eq!(guest_state(&kernel), "passed", "{}", refusal(&kernel));
    }

    #[test]
    fn control_request_false_with_a_seed_is_honoured() {
        let kernel = opened(true, "T.CHECK", seeded_with("request", json!(false)));
        ask(&kernel);
        assert_eq!(guest_state(&kernel), "passed", "{}", refusal(&kernel));
    }

    #[test]
    fn a_seed_for_a_trait_the_guest_does_not_have_writes_no_frame() {
        let kernel = opened(true, "Nope.CHECK", seeded());
        ask(&kernel);
        let refused = refusal(&kernel);
        assert!(refused["error"].as_str().is_some_and(|error| error.contains("Trait not found: Nope")), "{refused}");
        assert_eq!(guest_tag(&kernel, "Nope"), None);
        assert_eq!(guest_state(&kernel), NEVER_STEPPED);
    }

    #[test]
    fn a_dispatch_into_another_sessions_guest_is_refused_before_any_seed() {
        let kernel = opened(true, "T.CHECK", seeded());
        for session in kernel.guests.write().values_mut() {
            session.opener_session = Some("another".into());
        }
        assert_ask_refused(&kernel, "denied", "EXEC-CONC-7");
    }

    #[test]
    fn an_entity_seed_without_the_spawn_grant_is_refused() {
        assert_ask_refused(&opened(false, "T.CHECK", seeded()), "denied", "no kernel guest grant covers it");
    }

    #[test]
    fn an_entity_seed_with_no_guest_target_is_refused() {
        let kernel = opened(true, "Opener.ANSWERED", json!({ "entity": { "tag": "seeded" } }));
        ask(&kernel);
        assert_refused(&kernel, "invalid", "`entity` seeds a step of a guest");
    }

    #[test]
    fn an_entity_seed_on_a_bare_event_is_refused() {
        assert_ask_refused(&opened(true, "CHECK", seeded()), "invalid", SHAPE);
    }

    #[test]
    fn an_entity_seed_on_an_ask_answer_is_refused() {
        let kernel = opened_as(Setup::default(), json!({ "ask": "x", "refuse": "no" }), seeded());
        assert_ask_refused(&kernel, "invalid", SHAPE);
    }

    #[test]
    fn an_entity_seed_on_an_inbound_delivery_is_refused() {
        let kernel = opened_as(Setup::default(), json!({ "inbound": "who", "body": "{}", "headers": {} }), seeded());
        assert_ask_refused(&kernel, "invalid", SHAPE);
    }

    #[test]
    fn an_entity_seed_that_is_no_record_is_refused() {
        let kernel = opened(true, "T.CHECK", json!({ "guest": "@entity.guest", "entity": "@entity.guest" }));
        assert_ask_refused(&kernel, "invalid", "entity");
    }

    #[test]
    fn an_entity_seed_on_a_keyed_dispatch_is_refused() {
        let kernel = opened_as(Setup { key: Some("k1"), ..Setup::default() }, json!("T.CHECK"), seeded());
        assert_ask_refused(&kernel, "invalid", SHAPE);
    }

    #[test]
    fn an_entity_seed_on_a_hosted_guest_is_refused() {
        let kernel = opened_as(Setup { hosted: true, ..Setup::default() }, json!("T.CHECK"), seeded());
        assert_ask_refused(&kernel, "invalid", SHAPE);
    }

    #[test]
    fn an_entity_seed_on_a_guest_with_grants_of_its_own_is_refused() {
        let setup = Setup {
            open: json!({ "integrations": "live", "grants": { "env": ["SEED_TEST"] } }),
            holds: json!({ "env": ["SEED_TEST"] }),
            ..Setup::default()
        };
        assert_ask_refused(&opened_as(setup, json!("T.CHECK"), seeded()), "invalid", SHAPE);
    }

    #[test]
    fn an_entity_seed_on_a_client_role_guest_is_refused() {
        let setup = Setup { open: json!({ "role": "client", "mount": false, "clientId": "tab" }), ..Setup::default() };
        assert_ask_refused(&opened_as(setup, json!("T.CHECK"), seeded()), "invalid", SHAPE);
    }

    #[test]
    fn an_entity_seed_on_a_lolo_leg_is_refused() {
        assert_shape_refused("lolo", json!("begin"));
    }

    #[test]
    fn an_entity_seed_on_an_events_request_is_refused() {
        assert_shape_refused("orbital", json!("G"));
    }

    #[test]
    fn an_entity_seed_beside_a_null_orbital_is_an_events_request_and_refused() {
        assert_shape_refused("orbital", json!(null));
    }

    #[test]
    fn an_entity_seed_in_a_client_session_is_refused() {
        assert_shape_refused("session", json!("s1"));
    }

    #[test]
    fn an_entity_seed_on_a_client_request_is_refused() {
        assert_shape_refused("request", json!(true));
    }
