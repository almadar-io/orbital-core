use orbital_core_base::json_value::{from_json_str, from_json_value};
use super::*;
use orbital_core_base::value::ValueMap;

#[test]
fn persist_prep_stays_pointer_sized() {
    let size = std::mem::size_of::<PersistPrep>();
    let maximum = 3 * std::mem::size_of::<usize>();
    assert!(
        size <= maximum,
        "PersistPrep uses {size} bytes; expected at most {maximum} bytes"
    );
}

#[derive(Default)]
struct RecordingService {
    calls: orbital_core_base::sync::Mutex<Vec<(String, Option<String>)>>,
    cancelled: orbital_core_base::sync::Mutex<Vec<String>>,
}

impl ServiceHandler for RecordingService {
    fn call(
        &self,
        service: &str,
        method: &str,
        _args: &Value,
        key: Option<&str>,
        _caller: Option<&ServiceCaller>,
    ) -> Result<Value, String> {
        self.calls
            .lock()
            .push((format!("{service}.{method}"), key.map(str::to_string)));
        Ok(Value::Null)
    }

    fn cancel(&self, key: &str) -> Result<(), String> {
        self.cancelled.lock().push(key.to_string());
        Ok(())
    }
}

#[derive(Debug)]
struct NoLedger;

impl StepLedgerRef for NoLedger {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct SteppedService(Arc<dyn ServiceHandler>);

impl ServiceHandler for SteppedService {
    fn call(
        &self,
        _service: &str,
        _method: &str,
        _args: &Value,
        _key: Option<&str>,
        _caller: Option<&ServiceCaller>,
    ) -> Result<Value, String> {
        Ok(Value::Null)
    }

    fn cancel(&self, _key: &str) -> Result<(), String> {
        Ok(())
    }

    fn in_step(&self, _step: &dyn StepLedgerRef) -> Option<Arc<dyn ServiceHandler>> {
        Some(Arc::clone(&self.0))
    }
}

#[test]
fn in_step_takes_each_handlers_step_view_and_keeps_one_that_has_none() {
    let plain: Arc<dyn ServiceHandler> = Arc::new(RecordingService::default());
    let view: Arc<dyn ServiceHandler> = Arc::new(RecordingService::default());
    let stepped = EffectExecutor::server()
        .with_service_handler(Arc::new(SteppedService(Arc::clone(&view))))
        .with_call_canceller(Arc::clone(&plain))
        .in_step(&NoLedger);
    assert!(stepped.service_handler.is_some_and(|handler| Arc::ptr_eq(&handler, &view)));
    assert!(stepped.call_canceller.is_some_and(|handler| Arc::ptr_eq(&handler, &plain)));
    assert!(stepped.persistence.is_none());
}

#[test]
fn keyed_call_service_hands_its_key_to_the_service_handler() {
    let svc = Arc::new(RecordingService::default());
    let executor = EffectExecutor::server().with_service_handler(svc.clone());
    let effect = Effect::CallService {
        service: "llm".into(),
        method: "classifyMany".into(),
        args: Value::Null,
        key: Some("batch-1".into()),
        emit: None,
    };
    assert!(executor
        .execute(&effect, &BindingContext::new())
        .is_executed());
    assert_eq!(
        *svc.calls.lock(),
        vec![("llm.classifyMany".to_string(), Some("batch-1".to_string()))]
    );
}

#[test]
fn cancel_call_asks_the_service_handler_to_abort_that_key() {
    let svc = Arc::new(RecordingService::default());
    let executor = EffectExecutor::server().with_service_handler(svc.clone());
    let effect = Effect::CancelCall {
        key: "batch-1".into(),
    };
    assert!(executor
        .execute(&effect, &BindingContext::new())
        .is_executed());
    assert_eq!(*svc.cancelled.lock(), vec!["batch-1".to_string()]);
}

#[test]
fn cancel_call_on_a_list_asks_the_service_handler_to_abort_each_key_in_order() {
    let svc = Arc::new(RecordingService::default());
    let executor = EffectExecutor::server().with_service_handler(svc.clone());
    let effect = Effect::CancelCall {
        key: Value::array(vec!["a".into(), "b".into()]),
    };
    assert!(executor.execute(&effect, &BindingContext::new()).is_executed());
    assert_eq!(*svc.cancelled.lock(), vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn cancel_call_on_a_list_with_a_non_string_member_fails_before_cancelling_any() {
    let svc = Arc::new(RecordingService::default());
    let executor = EffectExecutor::server().with_service_handler(svc.clone());
    let effect = Effect::CancelCall {
        key: Value::array(vec!["a".into(), Value::Number(3.0)]),
    };
    let result = executor.execute(&effect, &BindingContext::new());
    assert!(!result.is_executed(), "{result:?}");
    assert!(svc.cancelled.lock().is_empty());
}

#[test]
fn cancel_call_without_a_service_handler_fails_on_a_server() {
    let executor = EffectExecutor::server();
    let effect = Effect::CancelCall { key: "k".into() };
    let result = executor.execute(&effect, &BindingContext::new());
    assert!(result.is_failed(), "{result:?}");
}

#[test]
fn a_client_delegates_cancel_call_instead_of_running_it() {
    let svc = Arc::new(RecordingService::default());
    let executor = EffectExecutor::client().with_service_handler(svc.clone());
    let effect = Effect::CancelCall { key: "k".into() };
    let result = executor.execute(&effect, &BindingContext::new());
    assert!(svc.cancelled.lock().is_empty());
    assert!(!result.is_executed(), "{result:?}");
}

#[test]
fn test_emit_effect_is_the_kernels_to_deliver() {
    let effect = Effect::Emit {
        event: "TEST_EVENT".to_string(),
        payload: Value::Null,
    };

    let result = EffectExecutor::server().execute(&effect, &BindingContext::new());
    assert!(result.is_noop(), "{result:?}");
    assert!(format!("{:?}", result.outcome).contains("kernel's cascade"), "{result:?}");
}

#[test]
fn test_persist_server_only() {
    let persistence = Arc::new(InMemoryPersistence::new());
    let server_executor = EffectExecutor::server().with_persistence(persistence.clone());
    let client_executor = EffectExecutor::client();

    let effect = Effect::Persist {
        operation: PersistOperation::Create,
        entity_type: "User".to_string(),
        data: Value::Object({
            let mut m = ValueMap::default();
            m.insert("name".into(), Value::string("John"));
            m.into()
        }),
        id: None,
        emit: None,
        guard: None,
        before: false,
    };

    // Server executes
    let server_result = server_executor.execute(&effect, &BindingContext::new());
    assert!(server_result.is_executed());

    // Client no-ops
    let client_result = client_executor.execute(&effect, &BindingContext::new());
    assert!(client_result.is_noop());
}

fn row_of(pairs: &[(&str, &str)]) -> Value {
    Value::Object({
        let mut m = ValueMap::default();
        for (k, v) in pairs {
            m.insert((*k).to_string().into(), Value::string((*v).to_string()));
        }
        m.into()
    })
}

fn persist_effect(operation: PersistOperation, data: Value) -> Effect {
    Effect::Persist {
        operation,
        entity_type: "Mix".to_string(),
        data,
        id: None,
        emit: None,
        guard: None,
        before: false,
    }
}

/// EXEC-STEP-8: a create on a taken id fails `duplicate-id` and changes nothing, on a store with no
/// conditional write; a create naming no id is minted one (control).
#[test]
fn test_persist_create_on_a_taken_id_fails_duplicate_id() {
    let persistence = Arc::new(InMemoryPersistence::new());
    let executor = EffectExecutor::server().with_persistence(persistence.clone());
    let ctx = BindingContext::new();
    let first = persist_effect(
        PersistOperation::Create,
        row_of(&[("id", "mix"), ("title", "one")]),
    );
    assert!(executor.execute(&first, &ctx).is_executed());
    let again = persist_effect(
        PersistOperation::Create,
        row_of(&[("id", "mix"), ("title", "two")]),
    );
    let result = executor.execute(&again, &ctx);
    assert!(result.is_failed());
    assert_eq!(result.code, Some(ServerEffectCode::DuplicateId));
    let stored = persistence.read("Mix", "mix").unwrap();
    assert_eq!(stored.as_object().unwrap()["title"], Value::string("one"));
    let minted = persist_effect(PersistOperation::Create, row_of(&[("title", "free")]));
    assert!(executor.execute(&minted, &ctx).is_executed());
    assert!(executor.execute(&minted, &ctx).is_executed());
}

/// EXEC-STEP-8: an upsert creates the row, then replaces it whole keeping the stored `createdAt`.
#[test]
fn test_persist_upsert_creates_then_replaces_the_whole_row() {
    let persistence = Arc::new(InMemoryPersistence::new());
    let executor = EffectExecutor::server().with_persistence(persistence.clone());
    let ctx = BindingContext::new();
    let created = persist_effect(
        PersistOperation::Upsert,
        row_of(&[("id", "mix"), ("title", "one"), ("tone", "warm"), ("createdAt", "2026-01-01")]),
    );
    assert!(executor.execute(&created, &ctx).is_executed());
    let replaced = persist_effect(
        PersistOperation::Upsert,
        row_of(&[("id", "mix"), ("title", "two"), ("createdAt", "2030-01-01")]),
    );
    let result = executor.execute(&replaced, &ctx);
    assert!(result.is_executed(), "{result:?}");
    let stored = persistence.read("Mix", "mix").unwrap();
    let fields = stored.as_object().unwrap();
    assert_eq!(fields["title"], Value::string("two"));
    assert!(!fields.contains_key("tone"), "replaced whole: {fields:?}");
    assert_eq!(fields["createdAt"], Value::string("2026-01-01"));
    let keyless = persist_effect(PersistOperation::Upsert, row_of(&[("title", "x")]));
    let failed = executor.execute(&keyless, &ctx);
    assert!(failed.is_failed());
    assert_eq!(failed.code, Some(ServerEffectCode::NoRowKey), "control: an upsert needs an id");
}

/// C-PERSIST-UPDATE-TRAILING-EMIT-MISPARSED, end to end: `(persist update
/// Entity ?data {emit:{...}})` — no separate id arg, the data carries its
/// own `id` field, and a trailing `{emit:...}` options object rides
/// along. Before the fix, `parse_persist` misread the emit config as
/// `data` and the real data token as `id`; the update landed on a
/// nonexistent row (or silently no-op'd). This proves the real row is
/// found and updated.
#[test]
fn test_persist_update_data_carries_its_own_id_with_trailing_emit_options() {
    let persistence = Arc::new(InMemoryPersistence::new());
    let created = persistence
        .create(
            "Ticket",
            &Value::Object({
                let mut m = ValueMap::default();
                m.insert("subject".into(), Value::string("original"));
                m.into()
            }),
        )
        .unwrap();
    let ticket_id = created
        .as_object()
        .unwrap()
        .get("id")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();

    let executor = EffectExecutor::server().with_persistence(persistence.clone());

    // Simulates the compiled effect array `["persist", "update", "Ticket",
    // "@payload.data", {"emit": {...}}]` after `parse_persist` — id is
    // None (no separate id arg), data carries its own `id` field.
    let effect = Effect::Persist {
        operation: PersistOperation::Update,
        entity_type: "Ticket".to_string(),
        data: Value::Object({
            let mut m = ValueMap::default();
            m.insert("id".into(), Value::string(ticket_id.clone()));
            m.insert("subject".into(), Value::string("edited"));
            m.into()
        }),
        id: None,
        emit: None,
        guard: None,
        before: false,
    };

    let result = executor.execute(&effect, &BindingContext::new());
    assert!(
        result.is_executed(),
        "update must find the real row, not fail: {result:?}"
    );

    let updated = persistence.read("Ticket", &ticket_id).unwrap();
    assert_eq!(
        updated
            .as_object()
            .unwrap()
            .get("subject")
            .unwrap()
            .as_str(),
        Some("edited"),
        "the real row must have been updated, not a nonexistent placeholder id"
    );
}

/// C-PERSIST-DATA-CALL-EXPR-NEVER-EVALUATED: `(persist create Entity
/// (object/merge ?data {field: @user.id}) {...})` — the DOMINANT
/// server-side-enrichment idiom (`TicketReplyPersistor`, both
/// `TicketPersistor`/`ChatMessagePersistor` DO_CREATE arms). `data` here
/// is a CALL expression, not a plain object — `parse_persist` converts it
/// straight from `SExpression` to `Value` (a 3-element array literally
/// `["object/merge", "@payload.data", {field: "@user.id"}]`), and
/// `do_persist` only ran it through `resolve_value_bindings`, which
/// substitutes leaf `@`-sigils but never DISPATCHES a call — so the
/// merge itself never ran and the stored row was the raw call array,
/// not an object. Invisible until something read a field back out of
/// it (an access-policy check is the first thing that ever did).
/// Reproduced via the REAL parser (`parse_effect`), not a hand-built
/// `Effect::Persist{data: Value::Object(...)}` — those bypass the bug
/// entirely since they skip the call-expression shape.
#[test]
fn test_persist_create_data_call_expression_is_evaluated_not_left_literal() {
    let persistence = Arc::new(InMemoryPersistence::new());
    let executor = EffectExecutor::server().with_persistence(persistence.clone());

    let raw = SExpression::Array(vec![
        SExpression::string("persist"),
        SExpression::string("create"),
        SExpression::string("ChatMessage"),
        SExpression::Array(vec![
            SExpression::string("object/merge"),
            SExpression::string("@payload.data"),
            SExpression::object({
                let mut m = orbital_core_base::schema::sexpr::SObject::default();
                m.insert(
                    "sender".into(),
                    SExpression::string("@user.id"),
                );
                m
            }),
        ].into()),
    ].into());
    let effect =
        orbital_core_base::effect_types::parse_effect(&raw).expect("table").expect("parse_persist must recognize this shape");

    let mut payload_data = ValueMap::default();
    payload_data.insert("content".into(), Value::string("hello"));
    let mut payload = ValueMap::default();
    payload.insert("data".into(), Value::object(payload_data));
    let mut user = ValueMap::default();
    user.insert("id".into(), Value::string("user-42"));

    let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
        .payload(Value::object(payload))
        .user(Value::object(user))
        .build();

    let result = executor.execute(&effect, &ctx);
    assert!(result.is_executed(), "create must execute: {result:?}");

    let all = persistence.list("ChatMessage").unwrap();
    assert_eq!(all.len(), 1, "exactly one row must have been created");
    let row = all[0]
        .as_object()
        .expect("the stored row must be a real object, not the raw call array");
    assert_eq!(
        row.get("content").and_then(|v| v.as_str()),
        Some("hello"),
        "the ?data payload's own fields must survive the merge"
    );
    assert_eq!(
        row.get("sender").and_then(|v| v.as_str()),
        Some("user-42"),
        "object/merge's stamped field must actually be evaluated, not left as a literal call array"
    );
}

/// G-CROSS-849: a persist whose data holds an operator call that fails at run time must fail the
/// persist and write nothing. It used to fall back to plain binding substitution, which stored the
/// call itself (`["array/remove", [...], 3]`) as the field's value; every later read of the entity
/// then failed its declaration.
#[test]
fn test_persist_data_that_fails_to_evaluate_fails_the_persist_and_writes_nothing() {
    let persistence = Arc::new(InMemoryPersistence::new());
    let created = persistence
        .create("Plan", &from_json_str(r#"{"steps": [1, 2, 3]}"#).unwrap())
        .unwrap();
    let plan_id = created.as_object().unwrap().get("id").unwrap().as_str().unwrap().to_string();
    let executor = EffectExecutor::server().with_persistence(persistence.clone());
    let update = |index: usize| Effect::Persist {
        operation: PersistOperation::Update,
        entity_type: "Plan".to_string(),
        data: from_json_str(&format!(r#"{{"id": "{plan_id}", "steps": ["array/remove", [1, 2, 3], {index}]}}"#)).unwrap(),
        id: None,
        emit: None,
        guard: None,
        before: false,
    };

    let failed = executor.execute(&update(3), &BindingContext::new());
    assert!(failed.is_failed(), "an index past the end must fail the persist: {failed:?}");
    let row = persistence.read("Plan", &plan_id).unwrap();
    assert_eq!(
        row.as_object().unwrap().get("steps"),
        Some(&from_json_str("[1, 2, 3]").unwrap()),
        "the row must be untouched, never hold the unevaluated call"
    );

    let done = executor.execute(&update(1), &BindingContext::new());
    assert!(done.is_executed(), "control: an index inside the array runs: {done:?}");
    let row = persistence.read("Plan", &plan_id).unwrap();
    assert_eq!(row.as_object().unwrap().get("steps"), Some(&from_json_str("[1, 3]").unwrap()));
}

/// B4-V3 (Rust twin): the JS runtime's persist handler used to fall
/// back to the submitted data when the store denied a write, so a
/// denied delete logged `persist:success` and fired the declared
/// success event for a row the store never touched. `do_persist` here
/// already routes a `check_mutation_access` denial through the SAME
/// `Err` arm as any other persist failure — `EffectResult::failed`, not
/// `executed_with_value` — so there is no row for a caller to
/// mistakenly treat as written. This pins that the kernel never had
/// the JS-side bug: a denied delete/update is `EffectOutcome::Failed`
/// with no `return_value`, never `Executed`.
#[test]
fn test_persist_denied_delete_is_failed_not_executed() {
    let persistence = Arc::new(InMemoryPersistence::new());
    persistence
        .create(
            "Note",
            &Value::Object({
                let mut m = ValueMap::default();
                m.insert("id".into(), Value::string("note-1"));
                m.insert(
                    "authorId".into(),
                    Value::string("author-1"),
                );
                m.into()
            }),
        )
        .unwrap();

    let mut policies = EntityAccessTable::new();
    policies.insert(
        "Note".to_string(),
        crate::entity_access::EntityAccessPolicies {
            delete: Some(crate::entity_access::Policy::new(Value::array(vec![
                Value::String(("=".to_string()).into()),
                Value::String(("@entity.authorId".to_string()).into()),
                Value::String(("@user.id".to_string()).into()),
            ]))),
            ..Default::default()
        },
    );

    let executor = EffectExecutor::server()
        .with_persistence(persistence.clone())
        .with_entity_policies(Arc::new(RwLock::new(Arc::new(policies))));

    // The viewer is NOT the row's author — the declared `@delete`
    // policy must reject this row.
    let viewer = Value::Object({
        let mut m = ValueMap::default();
        m.insert("id".into(), Value::string("someone-else"));
        m.into()
    });
    let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
        .user(viewer)
        .build();

    let effect = Effect::Persist {
        operation: PersistOperation::Delete,
        entity_type: "Note".to_string(),
        data: Value::Null,
        id: Some("note-1".to_string()),
        emit: None,
        guard: None,
        before: false,
    };

    let result = executor.execute(&effect, &ctx);
    assert!(
        result.is_failed(),
        "a denied delete must be Failed, never Executed: {result:?}"
    );
    assert!(result.return_value.is_none());
    assert_eq!(result.code, Some(ServerEffectCode::Denied));

    // The row must genuinely survive — the denial is real, not cosmetic.
    assert!(persistence.read("Note", "note-1").is_ok());
}

#[test]
fn test_render_ui_client_only() {
    let server_executor = EffectExecutor::server();
    let client_executor = EffectExecutor::client();

    let effect = Effect::RenderUi {
        slot: "main".to_string(),
        content: Value::object(ValueMap::default()),
    };

    // Server no-ops
    let server_result = server_executor.execute(&effect, &BindingContext::new());
    assert!(server_result.is_noop());

    // Client would execute if handler configured, otherwise no-ops
    let client_result = client_executor.execute(&effect, &BindingContext::new());
    assert!(client_result.is_noop()); // No handler configured
}

#[test]
fn test_navigate_client_only() {
    let server_executor = EffectExecutor::server();

    let effect = Effect::Navigate {
        path: Value::string("/users"),
        params: None,
        options: None,
    };

    let result = server_executor.execute(&effect, &BindingContext::new());
    assert!(result.is_noop());
}

#[test]
fn test_log_effect() {
    let executor = EffectExecutor::server();

    let effect = Effect::Log {
        level: LogLevel::Info,
        message: Value::string("Test message"),
        data: None,
    };

    let result = executor.execute(&effect, &BindingContext::new());
    assert!(result.is_executed());
}

#[test]
fn test_in_memory_persistence() {
    let persistence = InMemoryPersistence::new();

    // Create
    let data = Value::Object({
        let mut m = ValueMap::default();
        m.insert("name".into(), Value::string("John"));
        m.into()
    });
    let created = persistence.create("User", &data).unwrap();
    let id = created
        .as_object()
        .unwrap()
        .get("id")
        .unwrap()
        .as_str()
        .unwrap();

    // Read
    let read = persistence.read("User", id).unwrap();
    assert_eq!(
        read.as_object().unwrap().get("name").unwrap(),
        &Value::string("John")
    );

    // Update
    let update_data = Value::Object({
        let mut m = ValueMap::default();
        m.insert("name".into(), Value::string("Jane"));
        m.into()
    });
    let updated = persistence.update("User", id, &update_data).unwrap();
    assert_eq!(
        updated.as_object().unwrap().get("name").unwrap(),
        &Value::string("Jane")
    );

    // Delete
    persistence.delete("User", id).unwrap();
    assert!(persistence.read("User", id).is_err());
}

#[test]
fn test_execute_all_from_sexpr() {
    let executor = EffectExecutor::server();

    let effects: Vec<SExpression> = vec![
        from_json_str(r#"["emit", "EVENT_1", null]"#).unwrap(),
        from_json_str(r#"["log", "Test message", "info"]"#).unwrap(),
    ];

    let ctx = BindingContext::new();
    let results = executor.execute_all(&effects, &ctx).expect("table");

    assert_eq!(results.len(), 2);
    assert!(results[0].is_noop());
    assert!(results[1].is_executed());
}

#[test]
fn test_custom_effect() {
    let executor = EffectExecutor::server();

    let effect = Effect::Custom {
        name: "my-custom-effect".to_string(),
        args: vec![Value::Number(42.0)],
        key: None,
        emit: None,
    };

    let result = executor.execute(&effect, &BindingContext::new());
    assert!(result.is_failed());
    assert_eq!(result.error.as_deref(), Some("no executor for effect `my-custom-effect` on this host"));
}

#[test]
fn test_fetch_effect_server() {
    let persistence = Arc::new(InMemoryPersistence::new());

    // Create some test data
    persistence
        .create(
            "User",
            &Value::Object({
                let mut m = ValueMap::default();
                m.insert("id".into(), Value::string("user-1"));
                m.insert("name".into(), Value::string("John"));
                m.into()
            }),
        )
        .unwrap();
    persistence
        .create(
            "User",
            &Value::Object({
                let mut m = ValueMap::default();
                m.insert("id".into(), Value::string("user-2"));
                m.insert("name".into(), Value::string("Jane"));
                m.into()
            }),
        )
        .unwrap();

    let executor = EffectExecutor::server()
        .with_persistence(persistence.clone())
        .with_fetch_handler(persistence);

    // Test fetch all
    let effect = Effect::Fetch {
        entity_type: "User".to_string(),
        entity_name: None,
        id: None,
        filter: None,
        limit: None,
        offset: None,
        order_by: None,
        include: None,
        deliver: FetchDeliver::Rows,
        total: None,
        nearest: None,
        key: None,
        emit: None,
    };

    let result = executor.execute(&effect, &BindingContext::new());
    assert!(result.is_executed());

    // Verify entity_type is tracked
    assert_eq!(result.entity_type, Some("User".to_string()));

    let value = result.return_value.unwrap();
    let arr = value.as_boxed_list().unwrap();
    assert_eq!(arr.len(), 2);
}

#[test]
fn test_fetch_effect_by_id() {
    let persistence = Arc::new(InMemoryPersistence::new());

    persistence
        .create(
            "User",
            &Value::Object({
                let mut m = ValueMap::default();
                m.insert("id".into(), Value::string("user-123"));
                m.insert("name".into(), Value::string("John"));
                m.into()
            }),
        )
        .unwrap();

    let executor = EffectExecutor::server()
        .with_persistence(persistence.clone())
        .with_fetch_handler(persistence);

    // Test fetch by ID
    let effect = Effect::Fetch {
        entity_type: "User".to_string(),
        entity_name: None,
        id: Some(Value::string("user-123")),
        filter: None,
        limit: None,
        offset: None,
        order_by: None,
        include: None,
        deliver: FetchDeliver::Rows,
        total: None,
        nearest: None,
        key: None,
        emit: None,
    };

    let result = executor.execute(&effect, &BindingContext::new());
    assert!(result.is_executed());
    let value = result.return_value.unwrap();
    let arr = value.as_boxed_list().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(
        arr[0].as_object().unwrap().get("name").unwrap(),
        &Value::string("John")
    );
}

#[test]
fn test_fetch_effect_client_noop() {
    let executor = EffectExecutor::client();

    let effect = Effect::Fetch {
        entity_type: "User".to_string(),
        entity_name: None,
        id: None,
        filter: None,
        limit: None,
        offset: None,
        order_by: None,
        include: None,
        deliver: FetchDeliver::Rows,
        total: None,
        nearest: None,
        key: None,
        emit: None,
    };

    let result = executor.execute(&effect, &BindingContext::new());
    assert!(result.is_noop()); // Fetch is server-only
}

#[test]
fn test_fetch_filter_resolves_frame_ref_against_issuing_context() {
    struct RowScopedFetchHandler;
    impl FetchHandler for RowScopedFetchHandler {
        fn fetch(&self, entity_type: &str, query: FetchQuery<'_>, ctx: &BindingContext) -> Result<FetchPage, FetchError> {
            let filter = query.filter;
            let mut rows = vec![
                Value::Object({
                    let mut m = ValueMap::default();
                    m.insert("id".into(), Value::string("r1"));
                    m.insert("channel".into(), Value::string("general"));
                    m.into()
                }),
                Value::Object({
                    let mut m = ValueMap::default();
                    m.insert("id".into(), Value::string("r2"));
                    m.insert("channel".into(), Value::string("random"));
                    m.into()
                }),
            ];
            crate::entity_access::apply_read_access(
                &mut rows,
                None,
                filter,
                ctx,
                entity_type,
            )
            .expect("the read is judged");
            Ok(FetchPage {
                total: rows.len(),
                rows,
            })
        }
    }

    // ["=", ["object/get", "@entity", "channel"], "@entity.activeChannel"] —
    // row-scoped LHS stays verbatim, issuing-frame RHS resolves before the
    // per-row evaluation. Previously both sides re-scoped to the row and
    // this self-comparison never matched.
    let filter = Value::array(vec![
        Value::String(("=".to_string()).into()),
        Value::Array(vec![
            Value::String(("object/get".to_string()).into()),
            Value::String(("@entity".to_string()).into()),
            Value::String(("channel".to_string()).into()),
        ].into()),
        Value::String(("@entity.activeChannel".to_string()).into()),
    ]);

    let issuing_entity = Value::Object({
        let mut m = ValueMap::default();
        m.insert(
            "activeChannel".into(),
            Value::string("general"),
        );
        m.into()
    });
    let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
        .entity(issuing_entity)
        .build();

    let executor = EffectExecutor::server().with_fetch_handler(Arc::new(RowScopedFetchHandler));
    let effect = Effect::Fetch {
        entity_type: "Message".to_string(),
        entity_name: None,
        id: None,
        filter: Some(filter),
        limit: None,
        offset: None,
        order_by: None,
        include: None,
        deliver: FetchDeliver::Rows,
        total: None,
        nearest: None,
        key: None,
        emit: None,
    };

    let result = executor.execute(&effect, &ctx);
    assert!(result.is_executed());
    let arr = result.return_value.unwrap().as_boxed_list().unwrap().to_vec();
    assert_eq!(arr.len(), 1);
    assert_eq!(
        arr[0].get_path("id").as_deref(),
        Some(&Value::string("r1"))
    );
}

#[test]
fn test_fetch_policy_predicate_stays_row_scoped() {
    // A declared @read policy with a bare-string leaf (`@entity.ownerId`)
    // must keep evaluating against each ROW — the frame-ref rewrite in
    // `interpolate_filter_trait_refs` only ever touches the call-site
    // `filter:` passed into `do_fetch`, never the policy predicate a
    // FetchHandler applies internally.
    struct PolicyScopedFetchHandler;
    impl FetchHandler for PolicyScopedFetchHandler {
        fn fetch(&self, entity_type: &str, query: FetchQuery<'_>, ctx: &BindingContext) -> Result<FetchPage, FetchError> {
            let filter = query.filter;
            let mut rows = vec![
                Value::Object({
                    let mut m = ValueMap::default();
                    m.insert("id".into(), Value::string("r1"));
                    m.insert("ownerId".into(), Value::string("user-1"));
                    m.into()
                }),
                Value::Object({
                    let mut m = ValueMap::default();
                    m.insert("id".into(), Value::string("r2"));
                    m.insert("ownerId".into(), Value::string("user-2"));
                    m.into()
                }),
            ];
            let policy = crate::entity_access::Policy::new(Value::array(vec![
                Value::String(("=".to_string()).into()),
                Value::String(("@entity.ownerId".to_string()).into()),
                Value::String(("@user.id".to_string()).into()),
            ]));
            crate::entity_access::apply_read_access(
                &mut rows,
                Some(&policy),
                filter,
                ctx,
                entity_type,
            )
            .expect("the read is judged");
            Ok(FetchPage {
                total: rows.len(),
                rows,
            })
        }
    }

    let viewer = Value::Object({
        let mut m = ValueMap::default();
        m.insert("id".into(), Value::string("user-1"));
        m.into()
    });
    let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
        .user(viewer)
        .build();

    let executor =
        EffectExecutor::server().with_fetch_handler(Arc::new(PolicyScopedFetchHandler));
    let effect = Effect::Fetch {
        entity_type: "Ticket".to_string(),
        entity_name: None,
        id: None,
        filter: None,
        limit: None,
        offset: None,
        order_by: None,
        include: None,
        deliver: FetchDeliver::Rows,
        total: None,
        nearest: None,
        key: None,
        emit: None,
    };

    let result = executor.execute(&effect, &ctx);
    assert!(result.is_executed());
    let arr = result.return_value.unwrap().as_boxed_list().unwrap().to_vec();
    assert_eq!(arr.len(), 1);
    assert_eq!(
        arr[0].get_path("id").as_deref(),
        Some(&Value::string("r1"))
    );
}

/// `@derived` fields: the kernel computes them on every write path, from the row being written, before the
/// policies and the required-column check; an expression that fails fails the write.
mod derived_fields {
    use super::*;
    use crate::entity_access::EntityAccessPolicies;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::row_set::RowQuery;
    use serde_json::json;

    fn v(j: serde_json::Value) -> Value {
        from_json_value(&j).unwrap()
    }

    fn s(j: serde_json::Value) -> SExpression {
        from_json_value(&j).unwrap()
    }

    fn lower_email() -> SExpression {
        s(json!(["str/lower", ["object/get", "@entity", "email"]]))
    }

    fn executor(
        derived: Vec<(&str, SExpression)>,
        create: Option<serde_json::Value>,
        required: &[&str],
    ) -> (EffectExecutor, Arc<InMemoryPersistence>) {
        let persistence = Arc::new(InMemoryPersistence::new());
        let mut table = EntityAccessTable::new();
        table.insert(
            "Person".to_string(),
            EntityAccessPolicies {
                create: create.map(v).map(crate::entity_access::Policy::new),
                required_create_fields: required.iter().map(|r| r.to_string()).collect(),
                derived_fields: derived.into_iter().map(|(n, e)| (n.to_string(), e)).collect(),
                ..Default::default()
            },
        );
        table.insert("Other".to_string(), EntityAccessPolicies::default());
        let executor = EffectExecutor::server()
            .with_persistence(persistence.clone())
            .with_entity_policies(Arc::new(RwLock::new(Arc::new(table))));
        (executor, persistence)
    }

    fn persist(operation: PersistOperation, entity: &str, id: Option<&str>, data: serde_json::Value) -> Effect {
        Effect::Persist {
            operation,
            entity_type: entity.to_string(),
            data: v(data),
            id: id.map(str::to_string),
            emit: None,
            guard: None,
            before: false,
        }
    }

    fn stored(persistence: &InMemoryPersistence, id: &str) -> serde_json::Value {
        serde_json::to_value(persistence.read("Person", id).unwrap()).unwrap()
    }

    #[test]
    fn create_computes_the_derived_field_and_an_entity_without_one_stores_nothing_extra() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        let ctx = BindingContext::new();
        let made = executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": "p1", "email": "A@B.C" })), &ctx);
        assert!(made.is_executed(), "{made:?}");
        assert_eq!(stored(&persistence, "p1")["emailKey"], json!("a@b.c"));
        let plain = executor.execute(&persist(PersistOperation::Create, "Other", None, json!({ "id": "o1", "email": "A@B.C" })), &ctx);
        assert!(plain.is_executed(), "{plain:?}");
        assert!(persistence.read("Other", "o1").unwrap().as_object().unwrap().get("emailKey").is_none(), "control: no derived field, none computed");
    }

    #[test]
    fn a_value_the_caller_supplies_for_a_derived_field_is_replaced_by_the_computed_one() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        let made = executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": "p1", "email": "A@B.C", "emailKey": "forged" })), &BindingContext::new());
        assert!(made.is_executed(), "{made:?}");
        assert_eq!(stored(&persistence, "p1")["emailKey"], json!("a@b.c"));
    }

    #[test]
    fn update_recomputes_from_the_stored_row_with_the_patch_laid_over_it() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        let ctx = BindingContext::new();
        assert!(executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": "p1", "email": "A@B.C", "nick": "a" })), &ctx).is_executed());
        let changed = executor.execute(&persist(PersistOperation::Update, "Person", Some("p1"), json!({ "email": "New@X.Y" })), &ctx);
        assert!(changed.is_executed(), "{changed:?}");
        assert_eq!(stored(&persistence, "p1")["emailKey"], json!("new@x.y"));
        let other = executor.execute(&persist(PersistOperation::Update, "Person", Some("p1"), json!({ "nick": "z" })), &ctx);
        assert!(other.is_executed(), "{other:?}");
        let row = stored(&persistence, "p1");
        assert_eq!((row["emailKey"].clone(), row["nick"].clone()), (json!("new@x.y"), json!("z")), "a patch that leaves email alone recomputes from the stored email");
    }

    #[test]
    fn upsert_computes_on_both_the_create_and_the_replace() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        let ctx = BindingContext::new();
        assert!(executor.execute(&persist(PersistOperation::Upsert, "Person", None, json!({ "id": "p1", "email": "A@B.C" })), &ctx).is_executed());
        assert_eq!(stored(&persistence, "p1")["emailKey"], json!("a@b.c"));
        assert!(executor.execute(&persist(PersistOperation::Upsert, "Person", None, json!({ "id": "p1", "email": "Z@B.C" })), &ctx).is_executed());
        assert_eq!(stored(&persistence, "p1")["emailKey"], json!("z@b.c"));
    }

    #[test]
    fn every_op_of_a_batch_computes_and_a_batch_of_an_entity_without_one_is_unchanged() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        let ctx = BindingContext::new();
        let batch = Effect::PersistBatch {
            ops: v(json!([
                ["create", "Person", { "id": "b1", "email": "ONE@X.Y" }],
                ["create", "Person", { "id": "b2", "email": "TWO@X.Y" }],
                ["update", "Person", "b1", { "email": "Uno@X.Y" }]
            ])),
            emit: None,
            targets: None,
        };
        let result = executor.execute(&batch, &ctx);
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(stored(&persistence, "b2")["emailKey"], json!("two@x.y"));
        assert!(stored(&persistence, "b1").get("email").is_some());
        let plain = Effect::PersistBatch { ops: v(json!([["create", "Other", { "id": "o1", "email": "A@B.C" }]])), emit: None, targets: None };
        assert!(executor.execute(&plain, &ctx).is_executed());
        assert!(persistence.read("Other", "o1").unwrap().as_object().unwrap().get("emailKey").is_none());
    }

    #[test]
    fn a_derived_field_may_read_another_field_and_an_earlier_derived_field() {
        let (executor, persistence) = executor(
            vec![
                ("emailKey", lower_email()),
                ("slug", s(json!(["str/concat", ["object/get", "@entity", "emailKey"], "-", ["object/get", "@entity", "nick"]]))),
            ],
            None,
            &[],
        );
        let made = executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": "p1", "email": "A@B.C", "nick": "x" })), &BindingContext::new());
        assert!(made.is_executed(), "{made:?}");
        assert_eq!(stored(&persistence, "p1")["slug"], json!("a@b.c-x"));
    }

    #[test]
    fn the_create_policy_and_the_required_check_see_the_computed_value() {
        let policy = json!(["=", "@entity.emailKey", "a@b.c"]);
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], Some(policy), &["emailKey"]);
        let ctx = BindingContext::new();
        let allowed = executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": "p1", "email": "A@B.C" })), &ctx);
        assert!(allowed.is_executed(), "required emailKey is not missing and the policy reads the computed key: {allowed:?}");
        let denied = executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": "p2", "email": "Other@B.C" })), &ctx);
        assert!(denied.is_failed());
        assert_eq!(denied.code, Some(ServerEffectCode::Denied));
        assert!(persistence.find("Person", "p2").unwrap().is_none(), "control: the denied row was not stored");
    }

    #[test]
    fn an_expression_that_fails_fails_the_write_by_name_and_stores_nothing() {
        let (executor, persistence) = executor(vec![("emailKey", s(json!(["no/such-operator", "@entity.email"])))], None, &[]);
        let ctx = BindingContext::new();
        for effect in [
            persist(PersistOperation::Create, "Person", None, json!({ "id": "p1", "email": "a" })),
            persist(PersistOperation::Upsert, "Person", None, json!({ "id": "p2", "email": "a" })),
        ] {
            let result = executor.execute(&effect, &ctx);
            assert!(result.is_failed(), "{result:?}");
            let message = result.error.clone().unwrap_or_default();
            assert!(message.contains("derived field `emailKey`"), "named error: {message}");
            assert_eq!(result.code, Some(ServerEffectCode::DerivedFailed), "{message}");
        }
        assert!(persistence.find("Person", "p1").unwrap().is_none() && persistence.find("Person", "p2").unwrap().is_none(), "nothing stored, no null");
        let batch = Effect::PersistBatch { ops: v(json!([["create", "Person", { "id": "p3", "email": "a" }]])), emit: None, targets: None };
        let failed = executor.execute(&batch, &ctx);
        assert!(failed.is_failed(), "{failed:?}");
        assert_eq!(failed.code, Some(ServerEffectCode::DerivedFailed), "a batch op reports the same code");
        assert!(persistence.find("Person", "p3").unwrap().is_none());
    }

    #[test]
    fn control_a_valid_expression_reports_no_code() {
        let (executor, _) = executor(vec![("emailKey", lower_email())], None, &[]);
        let made = executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": "p1", "email": "A@B.C" })), &BindingContext::new());
        assert!(made.is_executed() && made.code.is_none(), "{made:?}");
    }

    fn held_person_a(persistence: &InMemoryPersistence) {
        persistence.create("Person", &v(json!({ "id": "a", "name": "old", "note": "x" }))).unwrap();
    }

    #[test]
    fn a_batch_upsert_creates_an_absent_row_and_replaces_a_held_row_whole() {
        let (executor, persistence) = executor(vec![], None, &[]);
        held_person_a(&persistence);
        let batch = Effect::PersistBatch {
            ops: v(json!([["upsert", "Person", { "id": "a", "name": "new" }], ["upsert", "Person", { "id": "b", "name": "fresh" }]])),
            emit: None,
            targets: None,
        };
        let result = executor.execute(&batch, &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
        let summary = serde_json::to_value(result.return_value.clone().unwrap()).unwrap();
        assert_eq!((summary["completedCount"].clone(), summary["totalCount"].clone()), (json!(2.0), json!(2.0)));
        let a = stored(&persistence, "a");
        assert_eq!(a["name"], json!("new"));
        assert!(a.get("note").is_none(), "the replace is whole: {a}");
        assert_eq!(stored(&persistence, "b")["name"], json!("fresh"));
    }

    #[test]
    fn a_failure_after_batch_upserts_restores_the_replaced_row_and_removes_the_created_one() {
        let (executor, persistence) = executor(vec![], None, &[]);
        held_person_a(&persistence);
        let batch = Effect::PersistBatch {
            ops: v(json!([
                ["upsert", "Person", { "id": "a", "name": "new" }],
                ["upsert", "Person", { "id": "b", "name": "fresh" }],
                ["update", "Person", "missing", { "name": "z" }]
            ])),
            emit: None,
            targets: None,
        };
        let result = executor.execute(&batch, &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        let a = stored(&persistence, "a");
        assert_eq!((a["name"].clone(), a["note"].clone()), (json!("old"), json!("x")));
        assert!(persistence.find("Person", "b").unwrap().is_none(), "the created row is removed");
    }

    #[test]
    fn an_undone_update_leaves_no_field_the_plan_added() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        held_person_a(&persistence);
        let batch = Effect::PersistBatch {
            ops: v(json!([["update", "Person", "a", { "email": "A@B.C" }], ["update", "Person", "missing", { "email": "c@d.e" }]])),
            emit: None,
            targets: None,
        };
        let result = executor.execute(&batch, &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(stored(&persistence, "a"), json!({ "id": "a", "name": "old", "note": "x" }));
    }

    #[test]
    fn control_an_update_that_is_not_undone_keeps_the_field_the_plan_added() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        held_person_a(&persistence);
        let batch = Effect::PersistBatch { ops: v(json!([["update", "Person", "a", { "email": "A@B.C" }]])), emit: None, targets: None };
        assert!(executor.execute(&batch, &BindingContext::new()).is_executed());
        assert_eq!(stored(&persistence, "a")["emailKey"], json!("a@b.c"));
    }

    /// A batch store that stops at the first failure and refuses an update to the email `bad@x.y`.
    struct Stopping(Arc<InMemoryPersistence>);

    impl PersistenceHandler for Stopping {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.0.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.0.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.0.list(entity_type)
        }
        fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
            let mut outcomes = Vec::new();
            for op in &batch.ops {
                let RowWriteOp::Update { entity_type, id, data, .. } = op else {
                    return Some(Err("unsupported by this test store".to_string()));
                };
                if data.as_object().and_then(|o| o.get("email")).and_then(Value::as_str) == Some("bad@x.y") {
                    outcomes.push(RowWriteOutcome::Failed { message: "refused".to_string() });
                    break;
                }
                match self.0.update(entity_type, id, data) {
                    Ok(row) => outcomes.push(RowWriteOutcome::Updated { row, before: None }),
                    Err(message) => return Some(Err(message)),
                }
            }
            Some(Ok(outcomes))
        }
    }

    fn two_updates_of_one_row(first_email: &str) -> (Vec<EffectResult>, serde_json::Value) {
        let store = Arc::new(InMemoryPersistence::new());
        store.create("Person", &v(json!({ "id": "r1", "email": "one@x.y", "emailKey": "one@x.y" }))).unwrap();
        let effects = vec![
            persist(PersistOperation::Update, "Person", Some("r1"), json!({ "email": first_email })),
            persist(PersistOperation::Update, "Person", Some("r1"), json!({ "nick": "m" })),
        ];
        let results = over(Arc::new(Stopping(store.clone()))).execute_persist_run(&effects, &BindingContext::new());
        (results, stored(&store, "r1"))
    }

    #[test]
    fn a_later_write_is_not_planned_over_a_failed_one() {
        let (results, row) = two_updates_of_one_row("bad@x.y");
        assert!(results[0].is_failed() && !results[1].is_failed(), "{results:?}");
        assert_eq!((row["emailKey"].clone(), row["nick"].clone()), (json!("one@x.y"), json!("m")));
    }

    #[test]
    fn control_a_later_write_is_planned_over_a_successful_one() {
        let (results, row) = two_updates_of_one_row("two@x.y");
        assert!(results.iter().all(|r| !r.is_failed()), "{results:?}");
        assert_eq!((row["emailKey"].clone(), row["nick"].clone()), (json!("two@x.y"), json!("m")));
    }

    #[test]
    fn a_batch_upsert_without_an_id_fails_as_the_single_upsert_does() {
        let (executor, persistence) = executor(vec![], None, &[]);
        let ctx = BindingContext::new();
        let batch = Effect::PersistBatch { ops: v(json!([["upsert", "Person", { "name": "no id" }]])), emit: None, targets: None };
        let batched = executor.execute(&batch, &ctx);
        let single = executor.execute(&persist(PersistOperation::Upsert, "Person", None, json!({ "name": "no id" })), &ctx);
        assert!(batched.is_failed() && single.is_failed(), "{batched:?} {single:?}");
        let single_message = single.error.clone().unwrap();
        let batched_message = batched.error.clone().unwrap();
        assert!(batched_message.contains(&single_message), "batch: {batched_message}; single: {single_message}");
        assert!(persistence.list("Person").unwrap().is_empty());
    }

    #[test]
    fn a_batch_writing_an_entity_its_targets_do_not_list_is_refused_and_writes_nothing() {
        let (executor, persistence) = executor(vec![], None, &[]);
        let batch = Effect::PersistBatch {
            ops: v(json!([["create", "Person", { "id": "a", "name": "listed" }], ["create", "Order", { "id": "o1" }]])),
            emit: None,
            targets: Some(vec!["Person".to_string()]),
        };
        let result = executor.execute(&batch, &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert!(result.error.clone().unwrap().contains("persist batch writes Order, which its targets do not list: Person"), "{result:?}");
        assert!(persistence.list("Person").unwrap().is_empty(), "nothing of the batch is written");
    }

    #[test]
    fn control_a_batch_writing_only_its_targets_writes() {
        let (executor, persistence) = executor(vec![], None, &[]);
        let batch = Effect::PersistBatch {
            ops: v(json!([["create", "Person", { "id": "a", "name": "listed" }]])),
            emit: None,
            targets: Some(vec!["Person".to_string(), "Order".to_string()]),
        };
        let result = executor.execute(&batch, &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(stored(&persistence, "a")["name"], json!("listed"));
    }

    #[test]
    fn control_an_unknown_batch_action_is_still_refused() {
        let (executor, _) = executor(vec![], None, &[]);
        let batch = Effect::PersistBatch { ops: v(json!([["rekey", "Person", "a"]])), emit: None, targets: None };
        let result = executor.execute(&batch, &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert!(result.error.clone().unwrap().contains("Unknown batch operation action: rekey"), "{result:?}");
    }

    /// A store that runs conditional batches: the pushed path, where every op is prepared before any lands.
    pub(super) struct Pushing(pub(super) Arc<InMemoryPersistence>);

    impl PersistenceHandler for Pushing {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.0.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.0.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.0.list(entity_type)
        }
        fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
            let outcomes = batch
                .ops
                .iter()
                .map(|op| match op {
                    RowWriteOp::Create { entity_type, data } => match self.0.create(entity_type, data) {
                        Ok(row) => RowWriteOutcome::Created { row },
                        Err(message) => RowWriteOutcome::Failed { message },
                    },
                    RowWriteOp::Update { entity_type, id, data, .. } => match self.0.update(entity_type, id, data) {
                        Ok(row) => RowWriteOutcome::Updated { row, before: None },
                        Err(message) => RowWriteOutcome::Failed { message },
                    },
                    _ => RowWriteOutcome::Failed { message: "unsupported by this test store".to_string() },
                })
                .collect();
            Some(Ok(outcomes))
        }
    }

    fn create_then_update_batch() -> Effect {
        Effect::PersistBatch {
            ops: v(json!([
                ["create", "Person", { "id": "b1", "email": "ONE@X.Y", "nick": "n" }],
                ["update", "Person", "b1", { "nick": "m" }],
                ["update", "Person", "b1", { "email": "Uno@X.Y" }]
            ])),
            emit: None,
            targets: None,
        }
    }

    fn over(persistence: Arc<dyn PersistenceHandler>) -> EffectExecutor {
        let mut table = EntityAccessTable::new();
        table.insert(
            "Person".to_string(),
            EntityAccessPolicies { derived_fields: vec![("emailKey".to_string(), lower_email())], ..Default::default() },
        );
        EffectExecutor::server().with_persistence(persistence).with_entity_policies(Arc::new(RwLock::new(Arc::new(table))))
    }

    #[test]
    fn a_create_then_updates_in_one_pushed_batch_recompute_from_the_batchs_own_rows() {
        let store = Arc::new(InMemoryPersistence::new());
        let result = over(Arc::new(Pushing(store.clone()))).execute(&create_then_update_batch(), &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
        let row = stored(&store, "b1");
        assert_eq!(row["emailKey"], json!("uno@x.y"), "the last update recomputed from the created row with the earlier patches laid over it");
        assert_eq!(row["nick"], json!("m"));
    }

    #[test]
    fn control_the_per_op_path_gives_the_same_rows_as_the_pushed_one() {
        let pushed = Arc::new(InMemoryPersistence::new());
        let per_op = Arc::new(InMemoryPersistence::new());
        let ctx = BindingContext::new();
        assert!(over(Arc::new(Pushing(pushed.clone()))).execute(&create_then_update_batch(), &ctx).is_executed());
        assert!(over(per_op.clone()).execute(&create_then_update_batch(), &ctx).is_executed());
        let (a, b) = (stored(&pushed, "b1"), stored(&per_op, "b1"));
        assert_eq!((a["emailKey"].clone(), a["nick"].clone(), a["email"].clone()), (b["emailKey"].clone(), b["nick"].clone(), b["email"].clone()));
    }

    #[test]
    fn a_run_of_persists_in_one_transition_recomputes_from_its_own_earlier_write() {
        let store = Arc::new(InMemoryPersistence::new());
        let effects = vec![
            persist(PersistOperation::Create, "Person", None, json!({ "id": "r1", "email": "ONE@X.Y" })),
            persist(PersistOperation::Update, "Person", Some("r1"), json!({ "email": "Two@X.Y" })),
        ];
        let results = over(Arc::new(Pushing(store.clone()))).execute_persist_run(&effects, &BindingContext::new());
        assert!(results.iter().all(|r| !r.is_failed()), "{results:?}");
        assert_eq!(stored(&store, "r1")["emailKey"], json!("two@x.y"));
    }

    /// A create, an update whose data does not evaluate, and a second update.
    fn run_with_a_faulting_second(routed: bool) -> (Vec<EffectResult>, serde_json::Value) {
        let store = Arc::new(InMemoryPersistence::new());
        let mut effects = vec![
            persist(PersistOperation::Create, "Person", None, json!({ "id": "r1", "email": "ONE@X.Y", "tags": ["a", "b"] })),
            persist(PersistOperation::Update, "Person", Some("r1"), json!({ "tags": ["array/remove", ["a", "b"], 2] })),
            persist(PersistOperation::Update, "Person", Some("r1"), json!({ "email": "Two@X.Y" })),
        ];
        if let (true, Effect::Persist { emit, .. }) = (routed, &mut effects[1]) {
            *emit = Some(orbital_core_base::effect_types::FetchEmit { failure: Some("SAVE_FAILED".into()), ..Default::default() });
        }
        let results = over(Arc::new(Pushing(store.clone()))).execute_persist_run(&effects, &BindingContext::new());
        (results, stored(&store, "r1"))
    }

    #[test]
    fn a_persist_in_a_run_whose_data_fails_to_evaluate_unrouted_stops_the_run() {
        let (results, row) = run_with_a_faulting_second(false);
        assert!(!results[0].is_failed() && results[1].unevaluated && results[2].is_failed(), "{results:?}");
        assert_eq!(row["tags"], json!(["a", "b"]), "the failed persist wrote nothing");
        assert_eq!(row["emailKey"], json!("one@x.y"), "the write after it never ran");
    }

    #[test]
    fn control_a_routed_data_failure_lets_the_rest_of_the_run_write() {
        let (results, row) = run_with_a_faulting_second(true);
        assert!(!results[0].is_failed() && results[1].is_failed() && !results[2].is_failed(), "{results:?}");
        assert_eq!(row["tags"], json!(["a", "b"]));
        assert_eq!(row["emailKey"], json!("two@x.y"));
    }

    #[test]
    fn a_working_expression_beside_the_failing_one_still_writes_control() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        let made = executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": "p1", "email": "A@B.C" })), &BindingContext::new());
        assert!(made.is_executed() && persistence.read("Person", "p1").is_ok());
    }

    #[test]
    fn an_index_on_a_derived_field_answers_a_covered_query_from_the_stored_values() {
        let (executor, persistence) = executor(vec![("emailKey", lower_email())], None, &[]);
        let ctx = BindingContext::new();
        for (id, email) in [("p1", "A@B.C"), ("p2", "x@y.z"), ("p3", "a@B.c"), ("p4", "q@y.z")] {
            assert!(executor.execute(&persist(PersistOperation::Create, "Person", None, json!({ "id": id, "email": email })), &ctx).is_executed());
        }
        let indexed = InMemoryEntityCache::new();
        let plain = InMemoryEntityCache::new();
        indexed.declare_indexes(
            "Person",
            &[orbital_core_base::schema::types::EntityIndex { fields: vec!["emailKey".to_string()], order_by: None, nearest: None }],
        );
        for id in ["p1", "p2", "p3", "p4"] {
            let row = persistence.read("Person", id).unwrap();
            indexed.write("Person", id, &row).unwrap();
            plain.write("Person", id, &row).unwrap();
        }
        let query: RowQuery = from_json_value(&json!({ "filter": { "kind": "compare", "field": "emailKey", "op": "==", "value": "a@b.c" } })).unwrap();
        let want = plain.query_page("Person", &query).unwrap_rows();
        assert_eq!(plain.rows_visited(), 4, "an undeclared cache scans every row");
        let got = indexed.query_page("Person", &query).unwrap_rows();
        assert_eq!(got, want);
        assert_eq!(want.rows.len(), 2, "the two spellings of one address share the computed key");
        assert_eq!(indexed.rows_visited(), 2, "the index on the derived field named the two candidates");
    }
}

mod in_memory_read_access {
    use super::*;
    use crate::entity_access::EntityAccessPolicies;
    use serde_json::json;

    fn v(j: serde_json::Value) -> Value {
        from_json_value(&j).unwrap()
    }

    fn store(
        rows: &[(&str, &str, &str)],
        read: Option<serde_json::Value>,
    ) -> Arc<InMemoryPersistence> {
        let mut table: EntityAccessTable = HashMap::new();
        table.insert(
            "Note".to_string(),
            EntityAccessPolicies {
                read: read.map(v).map(crate::entity_access::Policy::new),
                ..Default::default()
            },
        );
        let persistence =
            InMemoryPersistence::new().with_entity_policies(Arc::new(RwLock::new(Arc::new(table))));
        for (id, owner, status) in rows {
            persistence
                .create(
                    "Note",
                    &v(json!({ "id": id, "ownerId": owner, "status": status })),
                )
                .unwrap();
        }
        Arc::new(persistence)
    }

    fn owner_only() -> Option<serde_json::Value> {
        Some(json!([
            "=",
            ["object/get", "@entity", "ownerId"],
            "@user.id"
        ]))
    }

    fn viewer(user: Option<serde_json::Value>) -> BindingContext {
        match user {
            Some(u) => orbital_core_eval::evaluator::context::BindingContextBuilder::new()
                .user(v(u))
                .build(),
            None => BindingContext::new(),
        }
    }

    fn run(
        handler: Arc<InMemoryPersistence>,
        id: Option<&str>,
        filter: Option<serde_json::Value>,
        limit: Option<usize>,
        offset: Option<usize>,
        ctx: &BindingContext,
    ) -> EffectResult {
        let executor = EffectExecutor::server().with_fetch_handler(handler);
        let effect = Effect::Fetch {
            entity_type: "Note".to_string(),
            entity_name: None,
            id: id.map(|s| Value::string(s.to_string())),
            filter: filter.map(v),
            limit: limit.map(|n| Value::Number(n as f64)),
            offset: offset.map(|n| Value::Number(n as f64)),
            order_by: None,
            include: None,
            deliver: FetchDeliver::Rows,
            total: None,
            nearest: None,
            key: None,
            emit: None,
        };
        executor.execute(&effect, ctx)
    }

    fn fetch(
        handler: Arc<InMemoryPersistence>,
        id: Option<&str>,
        filter: Option<serde_json::Value>,
        limit: Option<usize>,
        offset: Option<usize>,
        ctx: &BindingContext,
    ) -> Vec<(String, String)> {
        let result = run(handler, id, filter, limit, offset, ctx);
        assert!(
            result.is_executed(),
            "fetch must execute, got {:?}",
            result.outcome
        );
        let rows = result
            .return_value
            .map(|r| serde_json::to_value(r).unwrap());
        let mut out: Vec<(String, String)> = rows
            .and_then(|r| r.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(|r| {
                (
                    r["id"].as_str().unwrap().to_string(),
                    r["ownerId"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        out.sort();
        out
    }

    fn ids(rows: &[(String, String)]) -> Vec<&str> {
        rows.iter().map(|(id, _)| id.as_str()).collect()
    }

    const ROWS: &[(&str, &str, &str)] = &[
        ("a1", "alice", "open"),
        ("a2", "alice", "closed"),
        ("b1", "bob", "open"),
    ];

    #[test]
    fn collection_is_scoped_to_the_viewers_rows() {
        let rows = fetch(
            store(ROWS, owner_only()),
            None,
            None,
            None,
            None,
            &viewer(Some(json!({ "id": "alice" }))),
        );
        assert_eq!(ids(&rows), vec!["a1", "a2"]);
    }

    #[test]
    fn anonymous_viewer_sees_nothing_under_an_owner_policy() {
        assert!(fetch(
            store(ROWS, owner_only()),
            None,
            None,
            None,
            None,
            &viewer(None)
        )
        .is_empty());
    }

    #[test]
    fn by_id_of_an_unreadable_row_fails_as_not_found() {
        let alice = viewer(Some(json!({ "id": "alice" })));
        let r = run(
            store(ROWS, owner_only()),
            Some("b1"),
            None,
            None,
            None,
            &alice,
        );
        assert!(!r.is_executed());
        assert_eq!(r.error.as_deref(), Some("Note b1 not found"));
    }

    #[test]
    fn by_id_of_a_readable_row_is_served() {
        let rows = fetch(
            store(ROWS, owner_only()),
            Some("a1"),
            None,
            None,
            None,
            &viewer(Some(json!({ "id": "alice" }))),
        );
        assert_eq!(ids(&rows), vec!["a1"]);
    }

    #[test]
    fn by_id_of_a_missing_row_fails_exactly_like_a_refused_one() {
        let alice = viewer(Some(json!({ "id": "alice" })));
        let missing = run(
            store(ROWS, owner_only()),
            Some("zz"),
            None,
            None,
            None,
            &alice,
        );
        assert!(!missing.is_executed());
        assert_eq!(missing.error.as_deref(), Some("Note zz not found"));
        let refused = run(
            store(ROWS, owner_only()),
            Some("b1"),
            None,
            None,
            None,
            &alice,
        );
        assert_eq!(
            refused.error.as_deref().map(|e| e.replace("b1", "zz")),
            missing.error,
            "a refused row must be indistinguishable from a missing one"
        );
    }

    #[test]
    fn call_site_filter_narrows_within_the_policy() {
        let filter = json!(["=", ["object/get", "@entity", "status"], "open"]);
        let rows = fetch(
            store(ROWS, owner_only()),
            None,
            Some(filter),
            None,
            None,
            &viewer(Some(json!({ "id": "alice" }))),
        );
        assert_eq!(ids(&rows), vec!["a1"]);
    }

    #[test]
    fn filter_cannot_widen_past_the_policy() {
        let filter = json!(["=", ["object/get", "@entity", "ownerId"], "bob"]);
        let rows = fetch(
            store(ROWS, owner_only()),
            None,
            Some(filter),
            None,
            None,
            &viewer(Some(json!({ "id": "alice" }))),
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn pagination_applies_after_the_policy() {
        let many: Vec<(String, String)> = (0..6)
            .map(|i| {
                (
                    format!("r{i}"),
                    if i % 2 == 0 {
                        "alice".into()
                    } else {
                        "bob".into()
                    },
                )
            })
            .collect();
        let rows_ref: Vec<(&str, &str, &str)> = many
            .iter()
            .map(|(id, o)| (id.as_str(), o.as_str(), "open"))
            .collect();
        let alice = viewer(Some(json!({ "id": "alice" })));
        let page = fetch(
            store(&rows_ref, owner_only()),
            None,
            None,
            Some(2),
            Some(1),
            &alice,
        );
        assert_eq!(page.len(), 2);
        assert!(page.iter().all(|(_, owner)| owner == "alice"));
        let past_end = fetch(
            store(&rows_ref, owner_only()),
            None,
            None,
            None,
            Some(3),
            &alice,
        );
        assert!(past_end.is_empty());
    }

    #[test]
    fn no_read_policy_is_allow_all() {
        let rows = fetch(
            store(ROWS, None),
            None,
            None,
            None,
            None,
            &viewer(Some(json!({ "id": "alice" }))),
        );
        assert_eq!(ids(&rows), vec!["a1", "a2", "b1"]);
    }

    #[test]
    fn no_policy_table_is_allow_all() {
        let persistence = Arc::new(InMemoryPersistence::new());
        for (id, owner, status) in ROWS {
            persistence
                .create(
                    "Note",
                    &v(json!({ "id": id, "ownerId": owner, "status": status })),
                )
                .unwrap();
        }
        let rows = fetch(persistence, None, None, None, None, &viewer(None));
        assert_eq!(ids(&rows), vec!["a1", "a2", "b1"]);
    }

    #[test]
    fn role_or_owner_policy_admits_both_kinds_of_viewer() {
        let policy = Some(json!([
            "or",
            ["=", "@user.role", "admin"],
            ["=", ["object/get", "@entity", "ownerId"], "@user.id"]
        ]));
        let admin = fetch(
            store(ROWS, policy.clone()),
            None,
            None,
            None,
            None,
            &viewer(Some(json!({ "id": "carol", "role": "admin" }))),
        );
        assert_eq!(ids(&admin), vec!["a1", "a2", "b1"]);
        let bob = fetch(
            store(ROWS, policy),
            None,
            None,
            None,
            None,
            &viewer(Some(json!({ "id": "bob", "role": "member" }))),
        );
        assert_eq!(ids(&bob), vec!["b1"]);
    }
}

mod fetch_option_evaluation {
    use super::*;
    use serde_json::json;

    fn v(j: serde_json::Value) -> Value {
        from_json_value(&j).unwrap()
    }

    fn run(
        options: serde_json::Value,
        payload: serde_json::Value,
        entity: serde_json::Value,
    ) -> EffectResult {
        let persistence = Arc::new(InMemoryPersistence::new());
        for i in 0..5 {
            persistence
                .create("Row", &v(json!({ "id": format!("r{i}"), "n": i })))
                .unwrap();
        }
        let executor = EffectExecutor::server().with_fetch_handler(persistence);
        let raw: SExpression =
            from_json_value(&json!(["fetch", "Row", options])).unwrap();
        let effect = orbital_core_base::effect_types::parse_effect(&raw).expect("table").expect("fetch parses");
        let mut ctx = BindingContext::new();
        ctx.payload = Arc::new(v(payload));
        ctx.set_entity(v(entity));
        executor.execute(&effect, &ctx)
    }

    fn count(result: &EffectResult) -> usize {
        assert!(
            result.is_executed(),
            "fetch must execute: {:?}",
            result.error
        );
        result
            .return_value
            .as_ref()
            .and_then(|r| r.as_list())
            .map(|a| a.len())
            .unwrap_or(0)
    }

    #[test]
    fn literal_limit_applies() {
        assert_eq!(count(&run(json!({ "limit": 2 }), json!({}), json!({}))), 2);
    }

    #[test]
    fn payload_bound_limit_and_offset_apply() {
        let r = run(
            json!({ "limit": "@payload.limit", "offset": "@payload.offset" }),
            json!({ "limit": 2, "offset": 4 }),
            json!({}),
        );
        assert_eq!(count(&r), 1);
    }

    #[test]
    fn expression_limit_is_evaluated() {
        let opts = json!({ "limit": ["default", "@payload.limit", 3] });
        assert_eq!(count(&run(opts.clone(), json!({}), json!({}))), 3);
        assert_eq!(count(&run(opts, json!({ "limit": 1 }), json!({}))), 1);
    }

    #[test]
    fn a_limit_or_offset_that_is_not_a_whole_number_fails_the_fetch() {
        for limit in [json!(-1), json!(1.5), json!("abc"), json!("@payload.missing")] {
            let r = run(json!({ "limit": limit }), json!({}), json!({}));
            assert!(!r.is_executed(), "limit {limit} must fail the fetch");
        }
        for offset in [json!(-1), json!(1.5), json!("abc")] {
            let r = run(json!({ "offset": offset }), json!({}), json!({}));
            assert!(!r.is_executed(), "offset {offset} must fail the fetch");
        }
    }

    #[test]
    fn a_limit_is_at_least_one_and_an_offset_may_be_zero() {
        let executor = EffectExecutor::server();
        let ctx = BindingContext::new();
        assert!(executor.resolve_limit(Some(&v(json!(0))), &ctx).is_err());
        assert_eq!(executor.resolve_limit(Some(&v(json!(3))), &ctx), Ok(Some(3)));
        assert_eq!(executor.resolve_limit(None, &ctx), Ok(None));
        assert_eq!(executor.resolve_page_option(Some(&v(json!(0))), &ctx), Ok(None));
        assert_eq!(executor.resolve_page_option(Some(&v(json!(2))), &ctx), Ok(Some(2)));
        assert_eq!(count(&run(json!({ "offset": 0 }), json!({}), json!({}))), 5);
    }

    fn ids(result: &EffectResult) -> Vec<String> {
        result
            .return_value
            .as_ref()
            .and_then(|r| r.as_boxed_list())
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| match row.get_path("id").as_deref() {
                        Some(Value::String(id)) => Some(id.to_string()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn order_by_field_and_direction_applies_before_paging() {
        assert_eq!(
            ids(&run(json!({ "orderBy": "n:desc" }), json!({}), json!({}))),
            ["r4", "r3", "r2", "r1", "r0"]
        );
        assert_eq!(
            ids(&run(
                json!({ "orderBy": "n:desc", "limit": 2 }),
                json!({}),
                json!({})
            )),
            ["r4", "r3"]
        );
    }

    #[test]
    fn a_bare_order_field_is_ascending_and_a_payload_spec_is_evaluated() {
        assert_eq!(
            ids(&run(
                json!({ "orderBy": "@payload.order", "limit": 2 }),
                json!({ "order": "n:desc" }),
                json!({})
            )),
            ["r4", "r3"]
        );
        assert_eq!(
            ids(&run(
                json!({ "orderBy": "n", "offset": 3 }),
                json!({}),
                json!({})
            )),
            ["r3", "r4"]
        );
    }

    #[test]
    fn without_order_by_rows_lacking_created_at_follow_id_order() {
        assert_eq!(
            ids(&run(json!({ "limit": 2 }), json!({}), json!({}))),
            ["r0", "r1"]
        );
    }

    /// EXEC-FETCH-1: an unordered fetch is `createdAt` ascending, a row without one last, ties by id; the
    /// insertion order of the store is not the answer. Twin: `almadar-runtime/test/fetch-default-order.test.ts`.
    #[test]
    fn without_order_by_the_default_order_is_created_at_then_id() {
        let persistence = Arc::new(InMemoryPersistence::new());
        for (id, created) in [
            ("a", Some("2026-03-02T00:00:00.000Z")),
            ("b", None),
            ("c", Some("2026-03-01T00:00:00.000Z")),
            ("d", Some("2026-03-02T00:00:00.000Z")),
        ] {
            let mut row = json!({ "id": id });
            if let Some(created) = created {
                row["createdAt"] = json!(created);
            }
            persistence.create("Row", &v(row)).unwrap();
        }
        let executor = EffectExecutor::server().with_fetch_handler(persistence);
        let fetch = |options: serde_json::Value| {
            let raw: SExpression =
                from_json_value(&json!(["fetch", "Row", options])).unwrap();
            let effect = orbital_core_base::effect_types::parse_effect(&raw).expect("table").expect("fetch parses");
            let mut ctx = BindingContext::new();
            ctx.payload = Arc::new(v(json!({})));
            ctx.set_entity(v(json!({})));
            ids(&executor.execute(&effect, &ctx))
        };
        assert_eq!(fetch(json!({})), ["c", "a", "d", "b"]);
        assert_eq!(fetch(json!({ "offset": 1, "limit": 2 })), ["a", "d"]);
        // control: an authored order replaces the default
        assert_eq!(fetch(json!({ "orderBy": "id:desc" })), ["d", "c", "b", "a"]);
    }

    #[test]
    fn offset_past_the_end_is_empty() {
        assert_eq!(count(&run(json!({ "offset": 9 }), json!({}), json!({}))), 0);
    }

    #[test]
    fn expression_id_fetches_one_row_not_the_collection() {
        let r = run(
            json!({ "id": ["object/get", "@payload", "rowId"] }),
            json!({ "rowId": "r3" }),
            json!({}),
        );
        assert_eq!(count(&r), 1);
        let row = r.return_value.unwrap().as_boxed_list().unwrap()[0].clone();
        assert_eq!(row.get_path("id").as_deref(), Some(&Value::string("r3")));
    }

    #[test]
    fn expression_id_resolving_to_a_non_id_fails_loudly() {
        let r = run(
            json!({ "id": ["object/get", "@payload", "rowId"] }),
            json!({ "rowId": true }),
            json!({}),
        );
        assert!(!r.is_executed());
        assert_eq!(r.code, Some(ServerEffectCode::NoRowKey));
        assert!(r.error.unwrap().contains("not non-empty text"));
    }

    #[test]
    fn a_fetch_by_an_id_that_is_not_non_empty_text_is_refused_as_no_row_key() {
        let expr = json!(["object/get", "@payload", "rowId"]);
        for (id, row) in [
            (json!(""), json!(null)),
            (json!("@payload.rowId"), json!("")),
            (json!("@payload.rowId"), json!(3)),
            (expr.clone(), json!("")),
            (expr, json!(3)),
        ] {
            let r = run(json!({ "id": id }), json!({ "rowId": row }), json!({}));
            assert!(r.is_failed(), "{r:?}");
            assert_eq!(r.code, Some(ServerEffectCode::NoRowKey), "{r:?}");
        }
    }

    #[test]
    fn control_a_text_id_fetches_and_a_bad_limit_keeps_its_own_failure() {
        let found = run(json!({ "id": "@payload.rowId" }), json!({ "rowId": "r3" }), json!({}));
        assert_eq!(count(&found), 1);
        let limited = run(json!({ "id": "r3", "limit": 0 }), json!({}), json!({}));
        assert!(limited.is_failed(), "{limited:?}");
        assert_eq!(limited.code, None, "{limited:?}");
    }

    #[test]
    fn by_id_miss_fails_instead_of_succeeding_empty() {
        let r = run(
            json!({ "id": "@payload.rowId" }),
            json!({ "rowId": "zz" }),
            json!({}),
        );
        assert!(!r.is_executed());
        assert_eq!(r.error.as_deref(), Some("Row zz not found"));
    }

    #[test]
    fn a_filter_whose_row_free_part_does_not_evaluate_is_unevaluated_not_empty() {
        let r = run(json!({ "filter": ["=", "@entity.n", ["/", "a", 1]] }), json!({}), json!({}));
        assert!(r.is_failed() && r.unevaluated, "{r:?}");
    }

    #[test]
    fn control_a_filter_that_evaluates_keeps_its_matching_rows() {
        assert_eq!(count(&run(json!({ "filter": ["=", ["object/get", "@entity", "n"], ["/", 4, 2]] }), json!({}), json!({}))), 1);
    }

    #[test]
    fn unresolved_id_binding_still_fails_loudly() {
        let r = run(json!({ "id": "@payload.nope" }), json!({}), json!({}));
        assert!(!r.is_executed());
    }
}

mod field_updates {
    use super::*;
    use crate::entity_access::EntityAccessPolicies;
    use orbital_core_base::schema::types::FieldUpdate;
    use serde_json::json;

    fn v(j: serde_json::Value) -> Value {
        from_json_value(&j).unwrap()
    }

    fn s(j: serde_json::Value) -> SExpression {
        from_json_value(&j).unwrap()
    }

    fn own_row() -> crate::entity_access::Policy {
        crate::entity_access::Policy::new(v(json!(["=", "@entity.id", "@user.id"])))
    }

    fn executor(with_rules: bool) -> (EffectExecutor, Arc<InMemoryPersistence>) {
        let store = Arc::new(InMemoryPersistence::new());
        store.create("Member", &v(json!({ "id": "u1", "name": "Ada", "teamId": "", "note": "n" }))).unwrap();
        let mut table = EntityAccessTable::new();
        table.insert(
            "Member".to_string(),
            EntityAccessPolicies {
                update: Some(own_row()),
                field_updates: if with_rules {
                    vec![
                        ("teamId".to_string(), FieldUpdate::Server("set by the membership flow".to_string())),
                        ("note".to_string(), FieldUpdate::Policy(s(json!(["=", "@user.role", "admin"])))),
                    ]
                } else {
                    Vec::new()
                },
                ..Default::default()
            },
        );
        (EffectExecutor::server().with_persistence(store.clone()).with_entity_policies(Arc::new(RwLock::new(Arc::new(table)))), store)
    }

    fn viewer(id: &str, role: &str) -> BindingContext {
        orbital_core_eval::evaluator::context::BindingContextBuilder::new().user(v(json!({ "id": id, "role": role }))).build()
    }

    fn role(role: orbital_core_eval::evaluator::context::StepRole) -> BindingContext {
        orbital_core_eval::evaluator::context::BindingContextBuilder::new().step_role(role).build()
    }

    fn program_step() -> BindingContext {
        role(orbital_core_eval::evaluator::context::StepRole { program_step: true, ..Default::default() })
    }

    fn update(patch: serde_json::Value) -> Effect {
        Effect::Persist {
            operation: PersistOperation::Update,
            entity_type: "Member".to_string(),
            data: v(patch),
            id: Some("u1".to_string()),
            emit: None,
            guard: None,
            before: false,
        }
    }

    fn row(store: &InMemoryPersistence) -> serde_json::Value {
        serde_json::to_value(store.read("Member", "u1").unwrap()).unwrap()
    }

    #[test]
    fn a_viewer_changing_a_server_field_of_their_own_row_is_denied_and_the_row_survives() {
        let (executor, store) = executor(true);
        let result = executor.execute(&update(json!({ "id": "u1", "teamId": "t9" })), &viewer("u1", "member"));
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.code, Some(ServerEffectCode::Denied));
        assert!(result.error.clone().unwrap().contains("Member.teamId"), "{result:?}");
        assert_eq!(row(&store)["teamId"], json!(""));
    }

    #[test]
    fn control_a_write_that_leaves_the_server_field_as_it_is_passes() {
        let (executor, store) = executor(true);
        let same = executor.execute(&update(json!({ "id": "u1", "teamId": "", "name": "Ada L" })), &viewer("u1", "member"));
        assert!(same.is_executed(), "{same:?}");
        let other = executor.execute(&update(json!({ "id": "u1", "name": "Ada Lovelace" })), &viewer("u1", "member"));
        assert!(other.is_executed(), "{other:?}");
        assert_eq!(row(&store)["name"], json!("Ada Lovelace"));
    }

    #[test]
    fn a_field_predicate_refuses_a_change_it_rejects_and_admits_one_it_holds_for() {
        let (executor, store) = executor(true);
        let member = executor.execute(&update(json!({ "id": "u1", "note": "x" })), &viewer("u1", "member"));
        assert!(member.is_failed() && member.code == Some(ServerEffectCode::Denied), "{member:?}");
        assert_eq!(row(&store)["note"], json!("n"));
        let unchanged = executor.execute(&update(json!({ "id": "u1", "note": "n" })), &viewer("u1", "member"));
        assert!(unchanged.is_executed(), "control: an unchanged field is not asked: {unchanged:?}");
        let mut admin = viewer("u1", "admin");
        admin.set_user(v(json!({ "id": "u1", "role": "admin" })));
        let admitted = executor.execute(&update(json!({ "id": "u1", "note": "x" })), &admin);
        assert!(admitted.is_executed(), "{admitted:?}");
    }

    fn program_named_executor() -> (EffectExecutor, Arc<InMemoryPersistence>) {
        let store = Arc::new(InMemoryPersistence::new());
        store.create("Member", &v(json!({ "id": "u1", "name": "Ada", "teamId": "", "note": "n" }))).unwrap();
        let mut table = EntityAccessTable::new();
        table.insert(
            "Member".to_string(),
            EntityAccessPolicies {
                update: Some(crate::entity_access::Policy::new(v(json!(["or", ["=", "@user.program", true], ["=", "@entity.id", "@user.id"]])))),
                field_updates: vec![("teamId".to_string(), FieldUpdate::Server("set by the membership flow".to_string()))],
                ..Default::default()
            },
        );
        (EffectExecutor::server().with_persistence(store.clone()).with_entity_policies(Arc::new(RwLock::new(Arc::new(table)))), store)
    }

    #[test]
    fn a_program_step_meets_the_entity_update_for_a_server_field_write_and_a_mixed_one() {
        let (executor, store) = executor(true);
        for patch in [json!({ "id": "u1", "teamId": "t9" }), json!({ "id": "u1", "teamId": "t10", "name": "Mallory" })] {
            let refused = executor.execute(&update(patch), &program_step());
            assert!(refused.is_failed() && refused.code == Some(ServerEffectCode::Denied), "{refused:?}");
        }
        assert_eq!(row(&store)["teamId"], json!(""));
        let (named, store) = program_named_executor();
        for patch in [json!({ "id": "u1", "teamId": "t9" }), json!({ "id": "u1", "teamId": "t10", "name": "Grace" })] {
            let admitted = named.execute(&update(patch), &program_step());
            assert!(admitted.is_executed(), "control: a policy naming the program: {admitted:?}");
        }
        assert_eq!(row(&store)["teamId"], json!("t10"));
    }

    #[test]
    fn a_program_step_write_that_changes_nothing_still_meets_the_entity_update() {
        let (executor, _store) = executor(true);
        let refused = executor.execute(&update(json!({ "id": "u1", "teamId": "" })), &program_step());
        assert!(refused.is_failed() && refused.code == Some(ServerEffectCode::Denied), "{refused:?}");
        let (named, store) = program_named_executor();
        let same = named.execute(&update(json!({ "id": "u1", "teamId": "" })), &program_step());
        assert!(same.is_executed(), "control: {same:?}");
        assert_eq!(row(&store)["teamId"], json!(""));
    }

    #[test]
    fn control_a_viewer_write_that_changes_nothing_still_meets_the_entity_update() {
        let (executor, _store) = executor(true);
        let stranger = executor.execute(&update(json!({ "id": "u1", "teamId": "" })), &viewer("u2", "member"));
        assert!(stranger.is_failed(), "a stranger outside a program step is refused even for a no-op: {stranger:?}");
    }

    #[test]
    fn control_a_viewer_session_after_a_program_step_is_denied_again_and_an_entity_without_rules_is_unchanged() {
        let (executor, _store) = executor(true);
        let after = executor.execute(&update(json!({ "id": "u1", "teamId": "t9" })), &viewer("u1", "member"));
        assert!(after.is_failed(), "{after:?}");
        let (plain, store) = executor_without();
        let own = plain.execute(&update(json!({ "id": "u1", "teamId": "t9" })), &viewer("u1", "member"));
        assert!(own.is_executed(), "{own:?}");
        assert_eq!(row(&store)["teamId"], json!("t9"));
        let other = plain.execute(&update(json!({ "id": "u1", "teamId": "t8" })), &viewer("u2", "member"));
        assert!(other.is_failed(), "control: the entity @update still refuses a stranger: {other:?}");
    }

    fn executor_without() -> (EffectExecutor, Arc<InMemoryPersistence>) {
        executor(false)
    }

    #[test]
    fn an_upsert_and_a_batch_op_that_change_a_server_field_are_denied() {
        let (executor, store) = executor(true);
        let upsert = Effect::Persist {
            operation: PersistOperation::Upsert,
            entity_type: "Member".to_string(),
            data: v(json!({ "id": "u1", "name": "Ada", "teamId": "t9", "note": "n" })),
            id: None,
            emit: None,
            guard: None,
            before: false,
        };
        let refused = executor.execute(&upsert, &viewer("u1", "member"));
        assert!(refused.is_failed() && refused.code == Some(ServerEffectCode::Denied), "{refused:?}");
        let batch = Effect::PersistBatch { ops: v(json!([["update", "Member", "u1", { "teamId": "t9" }]])), emit: None, targets: None };
        let denied = executor.execute(&batch, &viewer("u1", "member"));
        assert!(denied.is_failed(), "{denied:?}");
        assert_eq!(row(&store)["teamId"], json!(""));
        let same = Effect::Persist {
            operation: PersistOperation::Upsert,
            entity_type: "Member".to_string(),
            data: v(json!({ "id": "u1", "name": "Ada", "teamId": "", "note": "n" })),
            id: None,
            emit: None,
            guard: None,
            before: false,
        };
        assert!(executor.execute(&same, &viewer("u1", "member")).is_executed(), "control: an upsert that keeps every ruled field passes");
    }

    fn invite_executor(create_server: bool) -> (EffectExecutor, Arc<InMemoryPersistence>) {
        let store = Arc::new(InMemoryPersistence::new());
        let mut table = EntityAccessTable::new();
        table.insert(
            "Invite".to_string(),
            EntityAccessPolicies {
                create_server: create_server.then(|| "created when an invite is accepted".to_string()),
                ..Default::default()
            },
        );
        (EffectExecutor::server().with_persistence(store.clone()).with_entity_policies(Arc::new(RwLock::new(Arc::new(table)))), store)
    }

    fn create_invite(id: &str) -> Effect {
        Effect::Persist {
            operation: PersistOperation::Create,
            entity_type: "Invite".to_string(),
            data: v(json!({ "id": id, "name": "Ada" })),
            id: None,
            emit: None,
            guard: None,
            before: false,
        }
    }

    #[test]
    fn a_viewer_session_cannot_create_a_server_created_row_and_a_program_step_can() {
        let (executor, store) = invite_executor(true);
        let denied = executor.execute(&create_invite("i1"), &viewer("u1", "admin"));
        assert!(denied.is_failed() && denied.code == Some(ServerEffectCode::Denied), "{denied:?}");
        assert!(format!("{denied:?}").contains("@Create denied"), "{denied:?}");
        assert!(store.find("Invite", "i1").unwrap().is_none());
        let upsert = Effect::Persist {
            operation: PersistOperation::Upsert,
            entity_type: "Invite".to_string(),
            data: v(json!({ "id": "i2", "name": "Ada" })),
            id: None,
            emit: None,
            guard: None,
            before: false,
        };
        let refused = executor.execute(&upsert, &viewer("u1", "admin"));
        assert!(refused.is_failed() && refused.code == Some(ServerEffectCode::Denied), "{refused:?}");
        assert!(format!("{refused:?}").contains("@Create denied"), "{refused:?}");
        let batch = Effect::PersistBatch { ops: v(json!([["create", "Invite", { "id": "i3", "name": "Ada" }]])), emit: None, targets: None };
        let batched = executor.execute(&batch, &viewer("u1", "admin"));
        assert!(batched.is_failed(), "{batched:?}");
        assert!(store.find("Invite", "i2").unwrap().is_none() && store.find("Invite", "i3").unwrap().is_none());
        let created = executor.execute(&create_invite("i1"), &program_step());
        assert!(created.is_executed(), "{created:?}");
        assert!(store.find("Invite", "i1").unwrap().is_some());
    }

    #[test]
    fn a_program_step_is_judged_by_a_server_creates_predicate_even_when_it_reads_held() {
        let store = Arc::new(InMemoryPersistence::new());
        let mut table = EntityAccessTable::new();
        table.insert(
            "Invite".to_string(),
            EntityAccessPolicies {
                create_server: Some("created when an invite is accepted".to_string()),
                create: Some(crate::entity_access::Policy::new(v(json!(["array/includes", "@held.Membership.doc", "@user.id"])))),
                ..Default::default()
            },
        );
        let executor = EffectExecutor::server().with_persistence(store.clone()).with_entity_policies(Arc::new(RwLock::new(Arc::new(table))));
        let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
            .user(v(json!({ "id": "u1" })))
            .step_role(orbital_core_eval::evaluator::context::StepRole { program_step: true, ..Default::default() })
            .build();
        let program = executor.execute(&create_invite("i1"), &ctx);
        assert!(program.is_failed() && program.unevaluated && program.code.is_none(), "{program:?}");
        let refused = executor.execute(&create_invite("i2"), &viewer("u1", "member"));
        assert!(refused.is_failed() && refused.code == Some(ServerEffectCode::Denied), "control: `server` refuses a viewer before the predicate: {refused:?}");
        assert!(store.find("Invite", "i1").unwrap().is_none() && store.find("Invite", "i2").unwrap().is_none());
    }

    /// A program step's server-field update under an `@update` naming the program, on a handler that cannot read
    /// memberships.
    fn server_only_update_under_a_fault(derived: serde_json::Value, guard: serde_json::Value) -> EffectResult {
        let store = Arc::new(InMemoryPersistence::new());
        store.create("Member", &v(json!({ "id": "u1", "teamId": "" }))).unwrap();
        let mut table = EntityAccessTable::new();
        table.insert(
            "Member".to_string(),
            EntityAccessPolicies {
                update: Some(crate::entity_access::Policy::new(v(json!(["=", "@user.program", true])))),
                field_updates: vec![("teamId".to_string(), FieldUpdate::Server("set by the membership flow".to_string()))],
                derived_fields: vec![("seen".to_string(), from_json_value(&derived).unwrap())],
                ..Default::default()
            },
        );
        let executor = EffectExecutor::server().with_persistence(store).with_entity_policies(Arc::new(RwLock::new(Arc::new(table))));
        let effect = Effect::Persist {
            operation: PersistOperation::Update,
            entity_type: "Member".to_string(),
            data: v(json!({ "teamId": "t1" })),
            id: Some("u1".to_string()),
            emit: None,
            guard: Some(v(guard)),
            before: false,
        };
        executor.execute(&effect, &program_step())
    }

    fn assert_unjudged(result: EffectResult) {
        assert!(result.is_failed() && result.unevaluated && result.code.is_none(), "{result:?}");
        assert_eq!(result.error.as_deref().unwrap_or_default().matches("could not be judged").count(), 1, "{result:?}");
    }

    #[test]
    fn a_where_guard_that_reads_held_is_unjudged_when_the_memberships_cannot_be_read() {
        let held = json!(["fn", "row", ["array/includes", ["default", "@held.Membership.doc", []], "@row.id"]]);
        assert_unjudged(server_only_update_under_a_fault(json!("seen"), held));
        let read_none = server_only_update_under_a_fault(json!("seen"), json!(["fn", "row", ["=", "@row.id", "u1"]]));
        assert!(read_none.is_executed(), "control: {read_none:?}");
    }

    #[test]
    fn a_derived_field_that_reads_held_is_unjudged_when_the_memberships_cannot_be_read() {
        let guard = json!(["fn", "row", ["=", "@row.id", "u1"]]);
        assert_unjudged(server_only_update_under_a_fault(json!(["default", "@held.Membership.doc", []]), guard.clone()));
        let read_none = server_only_update_under_a_fault(json!(["object/get", "@entity", "id"]), guard);
        assert!(read_none.is_executed(), "control: {read_none:?}");
    }

    #[test]
    fn a_seed_write_is_held_to_create_server_like_any_step() {
        let (executor, store) = invite_executor(true);
        let seed = role(orbital_core_eval::evaluator::context::StepRole::default());
        let refused = executor.execute(&create_invite("i1"), &seed);
        assert!(refused.is_failed() && refused.code == Some(ServerEffectCode::Denied), "{refused:?}");
        assert!(store.find("Invite", "i1").unwrap().is_none());
        let program = role(orbital_core_eval::evaluator::context::StepRole { program_step: true, ..Default::default() });
        let created = executor.execute(&create_invite("i1"), &program);
        assert!(created.is_executed(), "control: {created:?}");
    }

    fn owner_or_program_invites(create_server: bool) -> (EffectExecutor, Arc<InMemoryPersistence>) {
        let store = Arc::new(InMemoryPersistence::new());
        let mut table = EntityAccessTable::new();
        table.insert(
            "Invite".to_string(),
            EntityAccessPolicies {
                create_server: create_server.then(|| "the sign-in binder writes a first row".to_string()),
                create: Some(crate::entity_access::Policy::new(v(json!(["or", ["=", "@user.program", true], ["=", "@user.role", "owner"]])))),
                ..Default::default()
            },
        );
        (EffectExecutor::server().with_persistence(store.clone()).with_entity_policies(Arc::new(RwLock::new(Arc::new(table)))), store)
    }

    #[test]
    fn a_server_create_beside_a_predicate_refuses_a_viewer_the_predicate_admits() {
        let (executor, store) = owner_or_program_invites(true);
        for (id, role) in [("member-made", "member"), ("owner-made", "owner")] {
            let refused = executor.execute(&create_invite(id), &viewer("u1", role));
            assert!(refused.is_failed() && refused.code == Some(ServerEffectCode::Denied), "{refused:?}");
            assert!(store.find("Invite", id).unwrap().is_none());
        }
        assert!(executor.execute(&create_invite("sign-in-made"), &program_step()).is_executed());
        assert!(store.find("Invite", "sign-in-made").unwrap().is_some());
    }

    #[test]
    fn control_a_predicate_without_server_admits_the_viewer_it_names_and_the_program() {
        let (executor, store) = owner_or_program_invites(false);
        let refused = executor.execute(&create_invite("member-made"), &viewer("u1", "member"));
        assert!(refused.is_failed() && refused.code == Some(ServerEffectCode::Denied), "{refused:?}");
        assert!(store.find("Invite", "member-made").unwrap().is_none());
        assert!(executor.execute(&create_invite("owner-made"), &viewer("u2", "owner")).is_executed());
        assert!(executor.execute(&create_invite("sign-in-made"), &program_step()).is_executed());
    }

    #[test]
    fn control_an_entity_without_create_server_is_created_by_a_viewer() {
        let (executor, store) = invite_executor(false);
        let created = executor.execute(&create_invite("i1"), &viewer("u1", "member"));
        assert!(created.is_executed(), "{created:?}");
        assert!(store.find("Invite", "i1").unwrap().is_some());
    }

    #[test]
    fn a_pushed_batch_reads_the_row_first_when_an_op_names_a_ruled_field() {
        let (_, store) = executor(true);
        let mut table = EntityAccessTable::new();
        table.insert(
            "Member".to_string(),
            EntityAccessPolicies {
                field_updates: vec![("teamId".to_string(), FieldUpdate::Server("set by the membership flow".to_string()))],
                ..Default::default()
            },
        );
        let pushed = EffectExecutor::server()
            .with_persistence(Arc::new(super::derived_fields::Pushing(store.clone())))
            .with_entity_policies(Arc::new(RwLock::new(Arc::new(table))));
        let batch = Effect::PersistBatch { ops: v(json!([["update", "Member", "u1", { "teamId": "t9" }]])), emit: None, targets: None };
        let denied = pushed.execute(&batch, &viewer("u1", "member"));
        assert!(denied.is_failed(), "{denied:?}");
        assert_eq!(row(&store)["teamId"], json!(""));
        let other = Effect::PersistBatch { ops: v(json!([["update", "Member", "u1", { "name": "Ada L" }]])), emit: None, targets: None };
        assert!(pushed.execute(&other, &viewer("u1", "member")).is_executed(), "control: a batch op that names no ruled field is pushed as before");
    }
}

/// A create stores the entity's declared defaults for the fields it does not pass (owner ruling 2026-11-24):
/// std-hr-portal's time-off create named no status, so the request was stored with none and showed none.
mod declared_defaults {
    use super::*;
    use crate::entity_access::EntityAccessPolicies;
    use serde_json::json;

    fn v(j: serde_json::Value) -> Value {
        from_json_value(&j).unwrap()
    }

    fn executor(persistence: Arc<dyn PersistenceHandler>) -> EffectExecutor {
        let mut table = EntityAccessTable::new();
        table.insert(
            "Leave".to_string(),
            EntityAccessPolicies {
                declared_defaults: vec![("status".to_string(), v(json!("pending"))), ("days".to_string(), v(json!(1)))],
                ..Default::default()
            },
        );
        table.insert("Other".to_string(), EntityAccessPolicies::default());
        EffectExecutor::server().with_persistence(persistence).with_entity_policies(Arc::new(RwLock::new(Arc::new(table))))
    }

    fn persist(operation: PersistOperation, entity: &str, id: Option<&str>, data: serde_json::Value) -> Effect {
        Effect::Persist { operation, entity_type: entity.to_string(), data: v(data), id: id.map(str::to_string), emit: None, guard: None, before: false }
    }

    fn stored(persistence: &InMemoryPersistence, entity: &str, id: &str) -> serde_json::Value {
        serde_json::to_value(persistence.read(entity, id).unwrap()).unwrap()
    }

    #[test]
    fn a_create_that_omits_a_field_stores_its_declared_default() {
        let store = Arc::new(InMemoryPersistence::new());
        let made = executor(store.clone()).execute(&persist(PersistOperation::Create, "Leave", None, json!({ "id": "l1", "reason": "trip" })), &BindingContext::new());
        assert!(made.is_executed(), "{made:?}");
        let row = stored(&store, "Leave", "l1");
        assert_eq!((row["status"].clone(), row["days"].clone()), (json!("pending"), json!(1)));
    }

    #[test]
    fn the_pushed_path_stores_the_same_defaults() {
        let store = Arc::new(InMemoryPersistence::new());
        let made = executor(Arc::new(super::derived_fields::Pushing(store.clone())))
            .execute(&persist(PersistOperation::Create, "Leave", None, json!({ "id": "l1" })), &BindingContext::new());
        assert!(made.is_executed(), "{made:?}");
        assert_eq!(stored(&store, "Leave", "l1")["status"], json!("pending"));
    }

    #[test]
    fn every_create_of_a_batch_stores_the_defaults() {
        let store = Arc::new(InMemoryPersistence::new());
        let batch = Effect::PersistBatch { ops: v(json!([["create", "Leave", { "id": "b1" }], ["create", "Leave", { "id": "b2", "status": "approved" }]])), emit: None, targets: None };
        let result = executor(store.clone()).execute(&batch, &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
        assert_eq!((stored(&store, "Leave", "b1")["status"].clone(), stored(&store, "Leave", "b2")["status"].clone()), (json!("pending"), json!("approved")));
    }

    #[test]
    fn control_a_value_the_create_passes_is_kept() {
        let store = Arc::new(InMemoryPersistence::new());
        assert!(executor(store.clone()).execute(&persist(PersistOperation::Create, "Leave", None, json!({ "id": "l1", "status": "approved", "days": 3 })), &BindingContext::new()).is_executed());
        let row = stored(&store, "Leave", "l1");
        assert_eq!((row["status"].clone(), row["days"].clone()), (json!("approved"), json!(3)));
    }

    #[test]
    fn edge_a_null_the_create_passes_is_filled_like_an_omitted_field() {
        let store = Arc::new(InMemoryPersistence::new());
        assert!(executor(store.clone()).execute(&persist(PersistOperation::Create, "Leave", None, json!({ "id": "l1", "status": null })), &BindingContext::new()).is_executed());
        assert_eq!(stored(&store, "Leave", "l1")["status"], json!("pending"));
    }

    #[test]
    fn control_an_update_never_fills_a_default() {
        let store = Arc::new(InMemoryPersistence::new());
        let exec = executor(store.clone());
        let ctx = BindingContext::new();
        assert!(exec.execute(&persist(PersistOperation::Create, "Leave", None, json!({ "id": "l1", "status": "approved" })), &ctx).is_executed());
        assert!(exec.execute(&persist(PersistOperation::Update, "Leave", Some("l1"), json!({ "reason": "moved" })), &ctx).is_executed());
        assert_eq!(stored(&store, "Leave", "l1")["status"], json!("approved"));
    }

    #[test]
    fn control_an_entity_that_declares_no_defaults_stores_only_what_it_was_given() {
        let store = Arc::new(InMemoryPersistence::new());
        assert!(executor(store.clone()).execute(&persist(PersistOperation::Create, "Other", None, json!({ "id": "o1" })), &BindingContext::new()).is_executed());
        assert!(stored(&store, "Other", "o1").get("status").is_none());
    }
}


/// A write stamps the row's declared `createdAt` and `updatedAt` (EXEC-STEP-8, EXEC-FETCH-1): an upsert never stamped,
/// so an entity that declares `createdAt` held upserted rows no ordered fetch returned (Project Friday 1.2 notification
/// settings were never read by the delivery gate; G-ORB-675).
mod stamps {
    use super::*;
    use crate::entity_access::{EntityAccessPolicies, StampShape};
    use serde_json::json;

    const NOW: f64 = 1_764_500_000_000.0;

    fn v(j: serde_json::Value) -> Value {
        from_json_value(&j).unwrap()
    }

    fn executor(persistence: Arc<dyn PersistenceHandler>, stamps: Vec<(String, StampShape)>, defaults: Vec<(String, Value)>) -> EffectExecutor {
        let mut table = EntityAccessTable::new();
        table.insert("Pref".to_string(), EntityAccessPolicies { stamps, declared_defaults: defaults, declares_created_at: true, ..Default::default() });
        EffectExecutor::server().with_persistence(persistence).with_entity_policies(Arc::new(RwLock::new(Arc::new(table))))
    }

    fn both_millis() -> Vec<(String, StampShape)> {
        vec![("createdAt".to_string(), StampShape::Millis), ("updatedAt".to_string(), StampShape::Millis)]
    }

    fn ctx_at(ms: f64) -> BindingContext {
        let mut ctx = BindingContext::new();
        ctx.now = Some(ms);
        ctx
    }

    fn persist(operation: PersistOperation, id: Option<&str>, data: serde_json::Value) -> Effect {
        Effect::Persist { operation, entity_type: "Pref".to_string(), data: v(data), id: id.map(str::to_string), emit: None, guard: None, before: false }
    }

    fn stored(persistence: &InMemoryPersistence, id: &str) -> serde_json::Value {
        serde_json::to_value(persistence.read("Pref", id).unwrap()).unwrap()
    }

    #[test]
    fn an_upsert_of_a_new_row_stamps_both() {
        let store = Arc::new(InMemoryPersistence::new());
        let made = executor(store.clone(), both_millis(), vec![]).execute(&persist(PersistOperation::Upsert, None, json!({ "id": "u1:all", "level": "nothing" })), &ctx_at(NOW));
        assert!(made.is_executed(), "{made:?}");
        let row = stored(&store, "u1:all");
        assert_eq!((row["createdAt"].clone(), row["updatedAt"].clone()), (json!(NOW), json!(NOW)));
    }

    #[test]
    fn an_upsert_over_a_held_row_keeps_its_creation_stamp_and_refreshes_the_update_stamp() {
        let store = Arc::new(InMemoryPersistence::new());
        let exec = executor(store.clone(), both_millis(), vec![]);
        assert!(exec.execute(&persist(PersistOperation::Upsert, None, json!({ "id": "u1:all", "level": "all" })), &ctx_at(NOW)).is_executed());
        assert!(exec.execute(&persist(PersistOperation::Upsert, None, json!({ "id": "u1:all", "level": "nothing" })), &ctx_at(NOW + 5000.0)).is_executed());
        let row = stored(&store, "u1:all");
        assert_eq!((row["createdAt"].clone(), row["updatedAt"].clone(), row["level"].clone()), (json!(NOW), json!(NOW + 5000.0), json!("nothing")));
    }

    #[test]
    fn a_create_stamps_both() {
        let store = Arc::new(InMemoryPersistence::new());
        assert!(executor(store.clone(), both_millis(), vec![]).execute(&persist(PersistOperation::Create, None, json!({ "id": "p1" })), &ctx_at(NOW)).is_executed());
        assert_eq!(stored(&store, "p1")["createdAt"], json!(NOW));
    }

    #[test]
    fn edge_the_stamp_wins_over_a_declared_default_of_the_stamp_field() {
        let store = Arc::new(InMemoryPersistence::new());
        let defaults = vec![("createdAt".to_string(), v(json!(0))), ("updatedAt".to_string(), v(json!(0)))];
        assert!(executor(store.clone(), both_millis(), defaults).execute(&persist(PersistOperation::Create, None, json!({ "id": "p1" })), &ctx_at(NOW)).is_executed());
        assert_eq!(stored(&store, "p1")["createdAt"], json!(NOW));
    }

    #[test]
    fn control_a_stamp_the_write_passes_is_kept() {
        let store = Arc::new(InMemoryPersistence::new());
        assert!(executor(store.clone(), both_millis(), vec![]).execute(&persist(PersistOperation::Create, None, json!({ "id": "p1", "createdAt": 42 })), &ctx_at(NOW)).is_executed());
        assert_eq!(stored(&store, "p1")["createdAt"], json!(42));
    }

    #[test]
    fn control_an_entity_that_declares_no_stamp_gets_none() {
        let store = Arc::new(InMemoryPersistence::new());
        assert!(executor(store.clone(), vec![], vec![]).execute(&persist(PersistOperation::Upsert, None, json!({ "id": "p1" })), &ctx_at(NOW)).is_executed());
        let row = stored(&store, "p1");
        assert!(row.get("createdAt").is_none() && row.get("updatedAt").is_none(), "{row}");
    }

    #[test]
    fn an_update_refreshes_only_the_update_stamp() {
        let store = Arc::new(InMemoryPersistence::new());
        let exec = executor(store.clone(), both_millis(), vec![]);
        assert!(exec.execute(&persist(PersistOperation::Create, None, json!({ "id": "p1", "level": "all" })), &ctx_at(NOW)).is_executed());
        assert!(exec.execute(&persist(PersistOperation::Update, Some("p1"), json!({ "level": "direct" })), &ctx_at(NOW + 9000.0)).is_executed());
        let row = stored(&store, "p1");
        assert_eq!((row["createdAt"].clone(), row["updatedAt"].clone()), (json!(NOW), json!(NOW + 9000.0)));
    }

    #[test]
    fn a_datetime_stamp_is_an_iso_string() {
        let store = Arc::new(InMemoryPersistence::new());
        let shapes = vec![("createdAt".to_string(), StampShape::Iso)];
        assert!(executor(store.clone(), shapes, vec![]).execute(&persist(PersistOperation::Upsert, None, json!({ "id": "p1" })), &ctx_at(NOW)).is_executed());
        assert_eq!(stored(&store, "p1")["createdAt"], json!(crate::mock_random::iso_from_ms(NOW)));
    }

    #[test]
    fn every_create_and_upsert_of_a_batch_is_stamped() {
        let store = Arc::new(InMemoryPersistence::new());
        let batch = Effect::PersistBatch { ops: v(json!([["create", "Pref", { "id": "b1" }], ["upsert", "Pref", { "id": "b2" }]])), emit: None, targets: None };
        assert!(executor(store.clone(), both_millis(), vec![]).execute(&batch, &ctx_at(NOW)).is_executed());
        assert_eq!((stored(&store, "b1")["createdAt"].clone(), stored(&store, "b2")["createdAt"].clone()), (json!(NOW), json!(NOW)));
    }
}

/// G-CROSS-1014: a write to an entity the program does not declare fails, coded, and writes nothing.
mod undeclared_entity {
    use super::*;
    use crate::entity_access::EntityAccessPolicies;

    fn declaring(entities: &[&str]) -> (EffectExecutor, Arc<InMemoryPersistence>) {
        let persistence = Arc::new(InMemoryPersistence::new());
        let mut table = EntityAccessTable::new();
        for entity in entities {
            table.insert((*entity).to_string(), EntityAccessPolicies::default());
        }
        let executor = EffectExecutor::server()
            .with_persistence(persistence.clone())
            .with_entity_policies(Arc::new(RwLock::new(Arc::new(table))));
        (executor, persistence)
    }

    fn create(entity: &str) -> Effect {
        Effect::Persist {
            operation: PersistOperation::Create,
            entity_type: entity.to_string(),
            data: from_json_value(&serde_json::json!({ "id": "r1" })).unwrap(),
            id: None,
            emit: None,
            guard: None,
            before: false,
        }
    }

    #[test]
    fn a_write_to_an_undeclared_entity_fails_naming_it_and_writes_nothing() {
        let (executor, persistence) = declaring(&["Note"]);
        let result = executor.execute(&create("NoSuchEntity"), &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        let message = result.error.clone().unwrap();
        assert!(message.contains("`NoSuchEntity`"), "{message}");
        assert_eq!(result.code, Some(ServerEffectCode::UndeclaredEntity));
        assert!(persistence.list("NoSuchEntity").unwrap().is_empty());
        let batch = Effect::PersistBatch {
            ops: from_json_value(&serde_json::json!([["create", "NoSuchEntity", { "id": "r2" }]])).unwrap(),
            emit: None,
            targets: None,
        };
        assert!(executor.execute(&batch, &BindingContext::new()).is_failed(), "a batch op is refused as the single write is");
    }

    #[test]
    fn control_a_write_to_a_declared_entity_succeeds() {
        let (executor, persistence) = declaring(&["Note"]);
        let result = executor.execute(&create("Note"), &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(persistence.list("Note").unwrap().len(), 1);
    }
}

mod unreadable_pre_image {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    const STORE_ERROR: &str = "the store is unreachable";

    /// A store whose first read of the row `key` fails; every later read answers.
    struct FailsOneRead {
        rows: InMemoryPersistence,
        key: &'static str,
        failed: AtomicBool,
    }

    impl FailsOneRead {
        fn gate(&self, id: &str) -> Result<(), String> {
            if id == self.key && !self.failed.swap(true, Ordering::SeqCst) {
                return Err(STORE_ERROR.to_string());
            }
            Ok(())
        }
    }

    impl PersistenceHandler for FailsOneRead {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.rows.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.gate(id)?;
            self.rows.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.gate(id)?;
            self.rows.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.rows.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.rows.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.rows.list(entity_type)
        }
    }

    fn value(json: serde_json::Value) -> Value {
        from_json_value(&json).unwrap()
    }

    /// Rows `a` and `taken` stored; the first read of `unreadable` fails.
    fn store(unreadable: &'static str) -> Arc<FailsOneRead> {
        let rows = InMemoryPersistence::new();
        rows.create("Note", &value(serde_json::json!({ "id": "a", "title": "old" }))).unwrap();
        rows.create("Note", &value(serde_json::json!({ "id": "taken" }))).unwrap();
        Arc::new(FailsOneRead { rows, key: unreadable, failed: AtomicBool::new(false) })
    }

    fn run(store: &Arc<FailsOneRead>, effect: Effect) -> EffectResult {
        EffectExecutor::server().with_persistence(store.clone()).execute(&effect, &BindingContext::new())
    }

    fn batch(ops: serde_json::Value) -> Effect {
        Effect::PersistBatch { ops: value(ops), emit: None, targets: None }
    }

    fn title(store: &FailsOneRead, id: &str) -> Option<String> {
        let row = store.rows.find("Note", id).unwrap()?;
        row.as_object().and_then(|o| o.get("title")).and_then(Value::as_str).map(str::to_string)
    }

    fn held(store: &FailsOneRead, id: &str) -> bool {
        store.rows.find("Note", id).unwrap().is_some()
    }

    #[test]
    fn a_failed_pre_image_read_fails_the_batch_and_writes_nothing() {
        let store = store("a");
        let result = run(&store, batch(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["upsert", "Note", { "id": "a", "title": "new" }]
        ])));
        assert!(result.is_failed(), "{result:?}");
        assert!(result.error.clone().unwrap().contains(STORE_ERROR), "{result:?}");
        assert_eq!(title(&store, "a").as_deref(), Some("old"));
        assert!(!held(&store, "n"), "the op applied before the failed read is undone");
    }

    #[test]
    fn a_failed_pre_image_read_never_deletes_an_existing_row_on_compensation() {
        let store = store("a");
        let result = run(&store, batch(serde_json::json!([
            ["upsert", "Note", { "id": "a", "title": "new" }],
            ["create", "Note", { "id": "taken" }]
        ])));
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(title(&store, "a").as_deref(), Some("old"));
    }

    #[test]
    fn an_upsert_of_a_row_that_did_not_exist_is_removed_on_compensation() {
        let store = store("none");
        let result = run(&store, batch(serde_json::json!([
            ["upsert", "Note", { "id": "fresh", "title": "new" }],
            ["create", "Note", { "id": "taken" }]
        ])));
        assert!(result.is_failed(), "{result:?}");
        assert!(!held(&store, "fresh"));
    }

    #[test]
    fn an_update_keyed_by_its_data_is_restored_on_compensation() {
        let store = store("none");
        let result = run(&store, batch(serde_json::json!([
            ["update", "Note", null, { "id": "a", "title": "new" }],
            ["create", "Note", { "id": "taken" }]
        ])));
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(title(&store, "a").as_deref(), Some("old"));
    }

    fn upsert_before(id: &str) -> Effect {
        Effect::Persist {
            operation: PersistOperation::Upsert,
            entity_type: "Note".to_string(),
            data: value(serde_json::json!({ "id": id, "title": "new" })),
            id: None,
            emit: None,
            guard: None,
            before: true,
        }
    }

    #[test]
    fn a_before_persist_whose_row_cannot_be_read_fails_and_writes_nothing() {
        let store = store("a");
        let result = run(&store, upsert_before("a"));
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.error.as_deref(), Some(STORE_ERROR));
        assert_eq!(title(&store, "a").as_deref(), Some("old"));
    }

    #[test]
    fn control_a_before_persist_of_an_absent_row_succeeds_with_no_before() {
        let store = store("none");
        let result = run(&store, upsert_before("fresh"));
        assert!(result.is_executed(), "{result:?}");
        let value = result.return_value.clone().unwrap();
        assert!(value.as_object().is_some_and(|o| !o.contains_key("before")), "{value:?}");
    }

    use super::derived_fields::Pushing;

    fn run_one(executor: &EffectExecutor, effect: Effect) -> EffectResult {
        executor.execute_persist_run(&[effect], &BindingContext::new()).remove(0)
    }

    fn update_a(before: bool) -> Effect {
        Effect::Persist {
            operation: PersistOperation::Update,
            entity_type: "Note".to_string(),
            data: value(serde_json::json!({ "id": "a", "title": "new" })),
            id: None,
            emit: None,
            guard: None,
            before,
        }
    }

    fn pushing_with_a() -> EffectExecutor {
        let rows = Arc::new(InMemoryPersistence::new());
        rows.create("Note", &value(serde_json::json!({ "id": "a", "title": "old" }))).unwrap();
        EffectExecutor::server().with_persistence(Arc::new(Pushing(rows)))
    }

    #[test]
    fn a_before_persist_on_a_batch_capable_store_answers_data_and_before() {
        let result = run_one(&pushing_with_a(), update_a(true));
        assert!(result.is_executed(), "{result:?}");
        let out = result.return_value.clone().unwrap();
        let title = |key: &str| {
            let row = out.as_object().and_then(|o| o.get(key))?.as_object()?;
            row.get("title").and_then(Value::as_str).map(str::to_string)
        };
        assert_eq!(title("data").as_deref(), Some("new"), "{out:?}");
        assert_eq!(title("before").as_deref(), Some("old"), "{out:?}");
    }

    #[test]
    fn control_a_persist_without_before_on_a_batch_capable_store_answers_the_row() {
        let result = run_one(&pushing_with_a(), update_a(false));
        assert!(result.is_executed(), "{result:?}");
        let out = result.return_value.clone().unwrap();
        assert_eq!(out.as_object().and_then(|o| o.get("title")).and_then(Value::as_str), Some("new"), "{out:?}");
    }

    fn store_with_five() -> Arc<FailsOneRead> {
        let store = store("none");
        store.rows.create("Note", &value(serde_json::json!({ "id": "5", "title": "old" }))).unwrap();
        store
    }

    fn assert_no_row_key(result: &EffectResult, store: &FailsOneRead) {
        assert_eq!(result.code, Some(ServerEffectCode::NoRowKey), "{result:?}");
        assert!(result.unevaluated, "{result:?}");
        assert_eq!(title(store, "5").as_deref(), Some("old"));
    }

    #[test]
    fn a_numeric_batch_id_is_refused_as_no_row_key() {
        for ops in [
            serde_json::json!([["delete", "Note", 5]]),
            serde_json::json!([["update", "Note", 5, { "title": "new" }]]),
            serde_json::json!([["update", "Note", 5, { "id": "a", "title": "new" }]]),
            serde_json::json!([["update", "Note", "", { "id": "a", "title": "new" }]]),
            serde_json::json!([["delete", "Note", ""]]),
        ] {
            let store = store_with_five();
            let result = run(&store, batch(ops));
            assert_no_row_key(&result, &store);
            assert_eq!(title(&store, "a").as_deref(), Some("old"));
        }
    }

    #[test]
    fn control_a_text_batch_id_addresses_the_row() {
        let store = store_with_five();
        let result = run(&store, batch(serde_json::json!([["delete", "Note", "5"]])));
        assert!(result.is_executed(), "{result:?}");
        assert!(!held(&store, "5"));
    }

    fn write_of(operation: PersistOperation, id: Option<&str>, data: serde_json::Value) -> Effect {
        Effect::Persist {
            operation,
            entity_type: "Note".to_string(),
            data: value(data),
            id: id.map(str::to_string),
            emit: None,
            guard: None,
            before: false,
        }
    }

    fn run_with_key(store: &Arc<FailsOneRead>, key: serde_json::Value, effect: Effect) -> EffectResult {
        let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
            .payload(value(serde_json::json!({ "key": key })))
            .build();
        EffectExecutor::server().with_persistence(store.clone()).execute(&effect, &ctx)
    }

    #[test]
    fn a_numeric_or_empty_id_binding_is_refused_as_no_row_key() {
        for operation in [PersistOperation::Update, PersistOperation::Delete, PersistOperation::Read] {
            for key in [serde_json::json!(5), serde_json::json!("")] {
                let store = store_with_five();
                let effect = write_of(operation, Some("@payload.key"), serde_json::json!({ "title": "new" }));
                assert_no_row_key(&run_with_key(&store, key, effect), &store);
                assert!(held(&store, "5"));
            }
        }
    }

    #[test]
    fn control_a_text_id_binding_addresses_the_row() {
        let store = store_with_five();
        let update = write_of(PersistOperation::Update, Some("@payload.key"), serde_json::json!({ "title": "new" }));
        let result = run_with_key(&store, serde_json::json!("5"), update);
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(title(&store, "5").as_deref(), Some("new"));
        let delete = write_of(PersistOperation::Delete, Some("@payload.key"), serde_json::json!(null));
        let result = run_with_key(&store, serde_json::json!("5"), delete);
        assert!(result.is_executed(), "{result:?}");
        assert!(!held(&store, "5"));
    }

    #[test]
    fn an_id_binding_that_is_no_id_is_refused_as_no_row_key() {
        let store = store_with_five();
        let update = write_of(PersistOperation::Update, Some("@payload.key"), serde_json::json!({ "title": "new" }));
        let result = run_with_key(&store, serde_json::json!(true), update);
        assert_no_row_key(&result, &store);
    }

    #[test]
    fn a_data_id_that_is_no_row_id_is_refused_on_every_write() {
        for (operation, arg) in [
            (PersistOperation::Create, None),
            (PersistOperation::Upsert, None),
            (PersistOperation::Update, None),
            (PersistOperation::Update, Some("5")),
        ] {
            for id in [serde_json::json!(5), serde_json::json!("")] {
                let store = store_with_five();
                let rows = store.rows.list("Note").unwrap().len();
                let effect = write_of(operation, arg, serde_json::json!({ "id": id, "title": "new" }));
                assert_no_row_key(&run(&store, effect), &store);
                assert_eq!(store.rows.list("Note").unwrap().len(), rows);
            }
        }
    }

    #[test]
    fn control_a_text_data_id_and_a_create_without_an_id_are_written() {
        let store = store_with_five();
        let effect = write_of(PersistOperation::Update, Some("5"), serde_json::json!({ "id": "5", "title": "new" }));
        assert!(run(&store, effect).is_executed());
        assert_eq!(title(&store, "5").as_deref(), Some("new"));
        let rows = store.rows.list("Note").unwrap().len();
        for data in [serde_json::json!({ "title": "made" }), serde_json::json!({ "id": null, "title": "made" })] {
            let result = run(&store, write_of(PersistOperation::Create, None, data));
            assert!(result.is_executed(), "{result:?}");
        }
        assert_eq!(store.rows.list("Note").unwrap().len(), rows + 2);
    }

    #[test]
    fn an_empty_id_argument_is_refused_and_the_data_id_is_not_used_instead() {
        for operation in [PersistOperation::Update, PersistOperation::Delete] {
            let store = store_with_five();
            let effect = write_of(operation, Some(""), serde_json::json!({ "id": "5", "title": "new" }));
            assert_no_row_key(&run(&store, effect), &store);
        }
    }

    #[test]
    fn a_batch_create_or_upsert_with_a_numeric_data_id_fails_the_batch() {
        for action in ["create", "upsert"] {
            let store = store_with_five();
            let result = run(&store, batch(serde_json::json!([[action, "Note", { "id": 5, "title": "new" }]])));
            assert_no_row_key(&result, &store);
        }
    }

    #[test]
    fn control_a_batch_create_with_a_text_data_id_is_written() {
        let store = store_with_five();
        let result = run(&store, batch(serde_json::json!([["create", "Note", { "id": "6", "title": "new" }]])));
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(title(&store, "6").as_deref(), Some("new"));
    }

    #[test]
    fn a_where_on_a_create_or_upsert_is_refused_and_writes_nothing() {
        for operation in [PersistOperation::Create, PersistOperation::Upsert] {
            let store = store("none");
            let mut effect = write_of(operation, None, serde_json::json!({ "id": "n", "title": "new" }));
            if let Effect::Persist { guard, .. } = &mut effect {
                *guard = Some(value(serde_json::json!(["fn", "row", ["=", "@row.id", "n"]])));
            }
            let result = run(&store, effect);
            assert!(result.is_failed() && result.unevaluated, "{result:?}");
            assert!(result.error.clone().unwrap().contains("applies to update and delete"), "{result:?}");
            assert!(!held(&store, "n"));
        }
    }

    #[test]
    fn control_a_where_on_an_update_is_applied() {
        let store = store("none");
        let mut effect = write_of(PersistOperation::Update, Some("a"), serde_json::json!({ "title": "new" }));
        if let Effect::Persist { guard, .. } = &mut effect {
            *guard = Some(value(serde_json::json!(["fn", "row", ["=", "@row.id", "a"]])));
        }
        let result = run(&store, effect);
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(title(&store, "a").as_deref(), Some("new"));
    }

    #[test]
    fn a_where_that_does_not_evaluate_is_unevaluated_and_writes_nothing() {
        let store = store("none");
        let mut effect = write_of(PersistOperation::Update, Some("a"), serde_json::json!({ "title": "new" }));
        if let Effect::Persist { guard, .. } = &mut effect {
            let fault = serde_json::json!(["array/remove", ["a", "b"], 2]);
            *guard = Some(value(serde_json::json!(["fn", "row", ["=", "@row.id", fault]])));
        }
        let result = run(&store, effect);
        assert!(result.is_failed() && result.unevaluated, "{result:?}");
        assert_eq!(title(&store, "a").as_deref(), Some("old"));
    }

    #[test]
    fn batch_operations_that_give_nothing_to_use_are_unevaluated() {
        for ops in [
            serde_json::json!(["array/remove", ["a", "b"], 2]),
            serde_json::json!([]),
            serde_json::json!("ops"),
            serde_json::json!([["rekey", "Note", "a"]]),
        ] {
            let store = store("none");
            let result = run(&store, batch(ops));
            assert!(result.is_failed() && result.unevaluated, "{result:?}");
        }
    }

    #[test]
    fn control_a_batch_the_store_fails_is_not_unevaluated() {
        let store = store("none");
        let result = run(&store, batch(serde_json::json!([["create", "Note", { "id": "taken" }]])));
        assert!(result.is_failed() && !result.unevaluated, "{result:?}");
    }

    /// A store that refuses to create over a held id, and whose first create of a row titled `new` lands and errors.
    struct LandsThenErrors {
        rows: InMemoryPersistence,
        landed: AtomicBool,
    }

    impl PersistenceHandler for LandsThenErrors {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            let id = data.as_object().and_then(|o| o.get("id")).and_then(Value::as_str).unwrap_or("");
            if self.rows.find(entity_type, id)?.is_some() {
                return Err("already exists".to_string());
            }
            let row = self.rows.create(entity_type, data)?;
            let new = data.as_object().and_then(|o| o.get("title")).and_then(Value::as_str) == Some("new");
            if new && !self.landed.swap(true, Ordering::SeqCst) {
                return Err("connection reset".to_string());
            }
            Ok(row)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.rows.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.rows.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.rows.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.rows.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.rows.list(entity_type)
        }
    }

    #[test]
    fn a_replacement_that_landed_is_not_named_lost() {
        let rows = InMemoryPersistence::new();
        rows.create("Note", &value(serde_json::json!({ "id": "a", "title": "old" }))).unwrap();
        let store = Arc::new(LandsThenErrors { rows, landed: AtomicBool::new(false) });
        let effect = write_of(PersistOperation::Upsert, None, serde_json::json!({ "id": "a", "title": "new" }));
        let result = EffectExecutor::server().with_persistence(store.clone()).execute(&effect, &BindingContext::new());
        let error = result.error.clone().unwrap();
        assert!(error.contains("written, not undoable: Note a") && !error.contains("lost:"), "{error}");
        assert_eq!(title_of(&store.rows, "a").as_deref(), Some("new"));
    }

    #[test]
    fn a_batch_id_that_is_no_id_fails_the_op_and_writes_nothing() {
        let store = store("none");
        let result = run(&store, batch(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["update", "Note", true, { "id": "a", "title": "new" }]
        ])));
        assert!(result.is_failed(), "{result:?}");
        assert!(result.error.clone().unwrap().contains("invalid id"), "{result:?}");
        assert_eq!(result.code, Some(ServerEffectCode::NoRowKey));
        assert_eq!(title(&store, "a").as_deref(), Some("old"));
        assert!(!held(&store, "n"));
    }

    /// A store that cannot delete, and that answers a create of a row titled `anon` without its id.
    struct Faulty(InMemoryPersistence);

    impl PersistenceHandler for Faulty {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            let mut row = self.0.create(entity_type, data)?;
            if data.as_object().and_then(|o| o.get("title")).and_then(Value::as_str) == Some("anon") {
                row = value(serde_json::json!({ "title": "anon" }));
            }
            Ok(row)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.0.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.update(entity_type, id, data)
        }
        fn delete(&self, _entity_type: &str, _id: &str) -> Result<(), String> {
            Err("the store refuses deletes".to_string())
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.0.list(entity_type)
        }
    }

    fn run_faulty(ops: serde_json::Value) -> EffectResult {
        let store = Arc::new(Faulty(InMemoryPersistence::new()));
        store.0.create("Note", &value(serde_json::json!({ "id": "taken" }))).unwrap();
        EffectExecutor::server().with_persistence(store).execute(&batch(ops), &BindingContext::new())
    }

    #[test]
    fn a_failed_restore_is_carried_by_the_batch_failure() {
        let result = run_faulty(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["create", "Note", { "id": "taken" }]
        ]));
        let error = result.error.clone().unwrap();
        assert!(error.contains("already exists"), "{error}");
        assert!(error.contains("not restored: Note n (the store refuses deletes)"), "{error}");
    }

    /// A store whose create of a row titled `new` fails.
    struct FailsNewTitle(InMemoryPersistence);

    impl PersistenceHandler for FailsNewTitle {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            if data.as_object().and_then(|o| o.get("title")).and_then(Value::as_str) == Some("new") {
                return Err("disk full".to_string());
            }
            self.0.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.0.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.0.list(entity_type)
        }
    }

    fn over_failing_create(effect: Effect) -> (EffectResult, Arc<FailsNewTitle>) {
        let store = Arc::new(FailsNewTitle(InMemoryPersistence::new()));
        store.0.create("Note", &value(serde_json::json!({ "id": "a", "title": "old" }))).unwrap();
        let result = EffectExecutor::server().with_persistence(store.clone()).execute(&effect, &BindingContext::new());
        (result, store)
    }

    fn title_of(store: &InMemoryPersistence, id: &str) -> Option<String> {
        let row = store.find("Note", id).unwrap()?;
        row.as_object().and_then(|o| o.get("title")).and_then(Value::as_str).map(str::to_string)
    }

    fn upsert(title: &str) -> Effect {
        Effect::Persist {
            operation: PersistOperation::Upsert,
            entity_type: "Note".to_string(),
            data: value(serde_json::json!({ "id": "a", "title": title })),
            id: None,
            emit: None,
            guard: None,
            before: false,
        }
    }

    #[test]
    fn a_failed_create_after_the_fallback_delete_restores_the_row() {
        let (result, store) = over_failing_create(upsert("new"));
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.error.as_deref(), Some("disk full"));
        assert_eq!(title_of(&store.0, "a").as_deref(), Some("old"));
    }

    #[test]
    fn a_failed_create_after_the_fallback_delete_in_a_batch_restores_the_row_and_undoes_earlier_ops() {
        let (result, store) = over_failing_create(batch(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["upsert", "Note", { "id": "a", "title": "new" }]
        ])));
        assert!(result.is_failed(), "{result:?}");
        assert!(!result.error.clone().unwrap().contains("not restored"), "{result:?}");
        assert_eq!(title_of(&store.0, "a").as_deref(), Some("old"));
        assert!(store.0.find("Note", "n").unwrap().is_none());
    }

    #[test]
    fn control_a_fallback_upsert_whose_create_succeeds_replaces_the_row() {
        let (result, store) = over_failing_create(upsert("fine"));
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(title_of(&store.0, "a").as_deref(), Some("fine"));
    }

    #[test]
    fn a_write_answered_without_an_id_is_named_as_not_undoable() {
        let batched = run_faulty(serde_json::json!([["create", "Note", { "title": "anon" }]]));
        let error = batched.error.clone().unwrap();
        assert!(error.contains("not restored: written, not undoable: Note"), "{error}");
        let single = Effect::Persist {
            operation: PersistOperation::Create,
            entity_type: "Note".to_string(),
            data: value(serde_json::json!({ "title": "anon" })),
            id: None,
            emit: None,
            guard: None,
            before: false,
        };
        let store = Arc::new(Faulty(InMemoryPersistence::new()));
        let result = EffectExecutor::server().with_persistence(store).execute(&single, &BindingContext::new());
        let error = result.error.clone().unwrap();
        assert!(error.contains("written, not undoable: Note"), "{error}");
    }

    #[test]
    fn control_a_refused_write_is_not_named_as_written() {
        let result = run_faulty(serde_json::json!([["create", "Note", { "id": "taken" }]]));
        let error = result.error.clone().unwrap();
        assert!(!error.contains("not undoable"), "{error}");
    }

    /// A store that applies a write of a row titled `lost` and then answers an error, refuses one titled `refused`
    /// before writing, answers a create titled `raced` with an error while another writer's row takes its key, and
    /// counts its reads.
    #[derive(Default)]
    struct WritesThenErrors {
        rows: InMemoryPersistence,
        finds: std::sync::atomic::AtomicUsize,
    }

    fn titled(data: &Value, title: &str) -> bool {
        data.as_object().and_then(|o| o.get("title")).and_then(Value::as_str) == Some(title)
    }

    impl PersistenceHandler for WritesThenErrors {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            if titled(data, "refused") {
                return Err("disk full".to_string());
            }
            if titled(data, "raced") {
                let mut theirs = data.clone();
                if let Some(row) = theirs.as_object_mut() {
                    row.insert("title".into(), Value::string("theirs"));
                }
                self.rows.create(entity_type, &theirs)?;
                return Err("already exists".to_string());
            }
            let row = self.rows.create(entity_type, data)?;
            if titled(data, "lost") {
                return Err("connection reset".to_string());
            }
            Ok(row)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.rows.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.finds.fetch_add(1, Ordering::SeqCst);
            self.rows.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.rows.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.rows.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.rows.list(entity_type)
        }
        fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
            match op {
                RowWriteOp::Upsert { entity_type, data } if titled(data, "lost") => {
                    Some(self.rows.create(entity_type, data).and_then(|_| Err("connection reset".to_string())))
                }
                RowWriteOp::Create { data, .. } if titled(data, "typed") => Some(Err("connection reset".to_string())),
                _ => None,
            }
        }
    }

    fn run_lossy(ops: serde_json::Value) -> (EffectResult, Arc<WritesThenErrors>) {
        let store = Arc::new(WritesThenErrors::default());
        store.rows.create("Note", &value(serde_json::json!({ "id": "a", "title": "old" }))).unwrap();
        let result = EffectExecutor::server().with_persistence(store.clone()).execute(&batch(ops), &BindingContext::new());
        (result, store)
    }

    /// The row `x`, which the store cannot prove this batch wrote, is kept and named; the earlier op is undone.
    fn assert_kept_and_named(result: &EffectResult, store: &WritesThenErrors) {
        assert!(result.is_failed(), "{result:?}");
        let error = result.error.clone().unwrap();
        assert!(error.contains("not restored: present, not proven written by this batch: Note x"), "{error}");
        assert!(store.rows.find("Note", "x").unwrap().is_some(), "{error}");
        assert!(store.rows.find("Note", "n").unwrap().is_none(), "the earlier op is undone");
        assert_eq!(title_of(&store.rows, "a").as_deref(), Some("old"));
    }

    #[test]
    fn an_upsert_of_a_new_row_that_errored_never_deletes_the_row_found_there() {
        let (result, store) = run_lossy(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["upsert", "Note", { "id": "x", "title": "lost" }]
        ]));
        assert_kept_and_named(&result, &store);
    }

    #[test]
    fn a_failed_create_never_deletes_a_row_another_writer_made() {
        // The row found holds exactly what was sent: another writer's identical row reads the same.
        let (result, store) = run_lossy(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["create", "Note", { "id": "x", "title": "lost" }]
        ]));
        assert_kept_and_named(&result, &store);
    }

    #[test]
    fn control_a_create_the_store_refused_before_writing_reads_nothing_extra_on_success_paths() {
        let (result, store) = run_lossy(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["create", "Note", { "id": "x" }]
        ]));
        assert!(result.is_executed(), "{result:?}");
        assert_eq!(store.finds.load(Ordering::SeqCst), 2, "one duplicate check per create");

        let (result, store) = run_lossy(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["create", "Note", { "id": "x", "title": "refused" }]
        ]));
        let error = result.error.clone().unwrap();
        assert!(error.contains("disk full") && !error.contains("not restored"), "{error}");
        assert_eq!(store.finds.load(Ordering::SeqCst), 3, "the failure reads the refused row once");
        assert!(store.rows.find("Note", "n").unwrap().is_none());
    }

    #[test]
    fn an_unconfirmed_row_another_writer_created_is_not_deleted_by_the_undo() {
        let (result, store) = run_lossy(serde_json::json!([
            ["create", "Note", { "id": "n" }],
            ["create", "Note", { "id": "x", "title": "raced" }]
        ]));
        let error = result.error.clone().unwrap();
        assert!(error.contains("not restored: present, not written by this batch: Note x"), "{error}");
        assert_eq!(title_of(&store.rows, "x").as_deref(), Some("theirs"));
        assert!(store.rows.find("Note", "n").unwrap().is_none(), "the earlier op is undone");
    }

    #[test]
    fn control_a_conditional_create_that_errors_never_deletes_the_row_already_there() {
        let (result, store) = run_lossy(serde_json::json!([["create", "Note", { "id": "a", "title": "typed" }]]));
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(title_of(&store.rows, "a").as_deref(), Some("old"));
    }

    /// A store whose replacing write errors: titled `lost` it lands first, otherwise it writes nothing while another
    /// writer retitles the row.
    struct Retitled(InMemoryPersistence);

    impl PersistenceHandler for Retitled {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.0.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.0.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.0.list(entity_type)
        }
        fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
            let RowWriteOp::Upsert { entity_type, data } = op else {
                return None;
            };
            let id = data.as_object().and_then(|o| o.get("id")).and_then(Value::as_str)?;
            let landed = if titled(data, "lost") {
                self.0.delete(entity_type, id).and_then(|()| self.0.create(entity_type, data))
            } else if data.as_object().is_some_and(|o| o.contains_key("title")) {
                return None;
            } else {
                self.0.update(entity_type, id, &value(serde_json::json!({ "title": "theirs" })))
            };
            Some(landed.and_then(|_| Err("connection reset".to_string())))
        }
    }

    fn run_retitled(upsert: serde_json::Value) -> (String, Arc<Retitled>) {
        let store = Arc::new(Retitled(InMemoryPersistence::new()));
        store.0.create("Note", &value(serde_json::json!({ "id": "a", "status": "open", "title": "old" }))).unwrap();
        let effect = batch(serde_json::json!([["upsert", "Note", upsert]]));
        let result = EffectExecutor::server().with_persistence(store.clone()).execute(&effect, &BindingContext::new());
        (result.error.clone().unwrap(), store)
    }

    #[test]
    fn an_errored_upsert_never_restores_over_another_writers_change() {
        let (error, store) = run_retitled(serde_json::json!({ "id": "a", "status": "open" }));
        assert_eq!(title_of(&store.0, "a").as_deref(), Some("theirs"), "{error}");
        assert!(error.contains("not restored: present, not proven written by this batch: Note a"), "{error}");
    }

    #[test]
    fn control_an_errored_upsert_that_landed_as_sent_is_restored() {
        let (error, store) = run_retitled(serde_json::json!({ "id": "a", "title": "lost" }));
        assert_eq!(title_of(&store.0, "a").as_deref(), Some("old"), "{error}");
        assert!(!error.contains("not restored"), "{error}");
    }

    /// Another writer's row appears after the first read of it: the batch read its key absent.
    struct Appears {
        store: LandsThenErrors,
        hidden: AtomicBool,
    }

    impl PersistenceHandler for Appears {
        fn bind_held_read<'a>(
            &self,
            directives: &[&Value],
            ctx: &'a orbital_core_eval::evaluator::context::BindingContext,
        ) -> Result<std::borrow::Cow<'a, orbital_core_eval::evaluator::context::BindingContext>, crate::entity_access::ReadFault> {
            Ok(crate::entity_access::without_memberships(directives, ctx))
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.store.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.store.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            if !self.hidden.swap(true, Ordering::SeqCst) {
                return Ok(None);
            }
            self.store.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.store.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.store.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.store.list(entity_type)
        }
    }

    #[test]
    fn a_failed_upsert_of_a_row_read_absent_never_deletes_the_row_found_later() {
        let rows = InMemoryPersistence::new();
        rows.create("Note", &value(serde_json::json!({ "id": "x", "title": "theirs" }))).unwrap();
        let inner = LandsThenErrors { rows, landed: AtomicBool::new(false) };
        let store = Arc::new(Appears { store: inner, hidden: AtomicBool::new(false) });
        let effect = batch(serde_json::json!([["upsert", "Note", { "id": "x", "title": "new" }]]));
        let result = EffectExecutor::server().with_persistence(store.clone()).execute(&effect, &BindingContext::new());
        let error = result.error.clone().unwrap();
        assert!(error.contains("not restored: present, not proven written by this batch: Note x"), "{error}");
        assert_eq!(title_of(&store.store.rows, "x").as_deref(), Some("new"), "{error}");
    }

    #[test]
    fn a_restore_that_lands_then_errors_over_a_smaller_row_is_restored() {
        let rows = InMemoryPersistence::new();
        rows.create("Note", &value(serde_json::json!({ "id": "x" }))).unwrap();
        let store = LandsThenErrors { rows, landed: AtomicBool::new(false) };
        let restored = EffectExecutor::restore_row(&store, "Note", "x", &value(serde_json::json!({ "id": "x", "title": "new" })));
        assert_eq!(restored, Ok(()));
        assert_eq!(title_of(&store.rows, "x").as_deref(), Some("new"));
    }

    /// A batching store that applies guarded writes, binds `@held.Membership.doc` from the memberships it holds and
    /// counts its batch calls.
    struct Members(InMemoryPersistence, std::sync::atomic::AtomicUsize);

    impl PersistenceHandler for Members {
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.0.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.0.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.0.list(entity_type)
        }
        fn bind_held_read<'a>(&self, directives: &[&Value], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
            if directives.is_empty() {
                return Ok(std::borrow::Cow::Borrowed(ctx));
            }
            let docs: Vec<serde_json::Value> = self
                .0
                .list("Membership")
                .unwrap()
                .iter()
                .filter_map(|row| row.as_object()?.get("doc")?.as_str().map(serde_json::Value::from))
                .collect();
            let mut bound = ctx.clone();
            bound.set_local("held", value(serde_json::json!({ "Membership": { "doc": docs } })));
            Ok(std::borrow::Cow::Owned(bound))
        }
        fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
            self.1.fetch_add(1, Ordering::SeqCst);
            let outcomes = batch.ops.iter().map(|op| -> Result<RowWriteOutcome, String> {
                match op {
                    RowWriteOp::Delete { entity_type, id, .. } => {
                        let before = self.0.find(entity_type, id)?;
                        self.0.delete(entity_type, id)?;
                        Ok(RowWriteOutcome::Deleted { before })
                    }
                    RowWriteOp::Update { entity_type, id, data, guard } => {
                        let before = self.0.find(entity_type, id)?;
                        if guard.as_ref().is_some_and(|g| !before.as_ref().is_some_and(|row| g.matches(row))) {
                            return Ok(RowWriteOutcome::Refused);
                        }
                        self.0.update(entity_type, id, data).map(|row| RowWriteOutcome::Updated { row, before })
                    }
                    _ => Err("unsupported by this test store".to_string()),
                }
            });
            Some(outcomes.collect())
        }
    }

    /// Delete the membership `left`, then update `Doc d1` with `before: true`, as one run of persists.
    fn leave_then_update(left: &str) -> (Vec<EffectResult>, Arc<Members>) {
        let store = Arc::new(Members(InMemoryPersistence::new(), Default::default()));
        for (id, doc) in [("m1", "d1"), ("m2", "d2")] {
            store.0.create("Membership", &value(serde_json::json!({ "id": id, "doc": doc }))).unwrap();
        }
        store.0.create("Doc", &value(serde_json::json!({ "id": "d1", "title": "old" }))).unwrap();
        let mut table = EntityAccessTable::new();
        table.insert("Membership".to_string(), crate::entity_access::EntityAccessPolicies::default());
        let held = value(serde_json::json!(["array/includes", "@held.Membership.doc", "@entity.id"]));
        table.insert(
            "Doc".to_string(),
            crate::entity_access::EntityAccessPolicies {
                update: Some(crate::entity_access::Policy::new(held)),
                ..Default::default()
            },
        );
        let executor = EffectExecutor::server()
            .with_persistence(store.clone())
            .with_entity_policies(Arc::new(orbital_core_base::sync::RwLock::new(Arc::new(table))));
        let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
            .user(value(serde_json::json!({ "id": "u1" })))
            .build();
        let persist = |operation, entity: &str, id: &str, data: serde_json::Value, before| Effect::Persist {
            operation,
            entity_type: entity.to_string(),
            data: value(data),
            id: Some(id.to_string()),
            emit: None,
            guard: None,
            before,
        };
        let effects = [
            persist(PersistOperation::Delete, "Membership", left, serde_json::json!({}), false),
            persist(PersistOperation::Update, "Doc", "d1", serde_json::json!({ "title": "new" }), true),
        ];
        (executor.execute_persist_run(&effects, &ctx), store)
    }

    /// Two updates as one run over memberships `m1` and `m2`, each updatable only while the viewer holds a
    /// membership whose `doc` is its own id: the first moves `m1`'s `doc`, the second writes a note to `second`.
    fn two_updates_under_held(second: &str) -> (Vec<EffectResult>, Arc<Members>) {
        two_updates_under(serde_json::json!(["array/includes", "@held.Membership.doc", "@entity.id"]), second)
    }

    fn two_updates_under(rule: serde_json::Value, second: &str) -> (Vec<EffectResult>, Arc<Members>) {
        let store = Arc::new(Members(InMemoryPersistence::new(), Default::default()));
        for id in ["m1", "m2"] {
            store.0.create("Membership", &value(serde_json::json!({ "id": id, "doc": id }))).unwrap();
        }
        let mut table = EntityAccessTable::new();
        table.insert(
            "Membership".to_string(),
            crate::entity_access::EntityAccessPolicies {
                update: Some(crate::entity_access::Policy::new(value(rule))),
                ..Default::default()
            },
        );
        let executor = EffectExecutor::server()
            .with_persistence(store.clone())
            .with_entity_policies(Arc::new(orbital_core_base::sync::RwLock::new(Arc::new(table))));
        let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
            .user(value(serde_json::json!({ "id": "u1" })))
            .build();
        let update = |id: &str, data: serde_json::Value| Effect::Persist {
            operation: PersistOperation::Update,
            entity_type: "Membership".to_string(),
            data: value(data),
            id: Some(id.to_string()),
            emit: None,
            guard: None,
            before: false,
        };
        let effects = [
            update("m1", serde_json::json!({ "doc": "gone" })),
            update(second, serde_json::json!({ "note": "x" })),
        ];
        (executor.execute_persist_run(&effects, &ctx), store)
    }

    fn note_of(store: &Members, id: &str) -> Option<String> {
        let row = store.0.find("Membership", id).unwrap()?;
        row.as_object()?.get("note")?.as_str().map(str::to_string)
    }

    #[test]
    fn a_second_pushed_write_to_a_row_is_judged_after_the_first_landed() {
        let (results, store) = two_updates_under_held("m1");
        assert!(results[0].is_executed(), "{results:?}");
        assert!(results[1].is_failed() && results[1].code == Some(ServerEffectCode::Denied), "{results:?}");
        assert_eq!(note_of(&store, "m1"), None);
    }

    #[test]
    fn a_write_judged_by_memberships_an_earlier_write_changes_goes_after_it() {
        let (results, store) = two_updates_under_held("m2");
        assert!(results.iter().all(EffectResult::is_executed), "{results:?}");
        assert_eq!(store.1.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn control_two_pushed_writes_to_different_rows_stay_one_batch() {
        let (results, store) = two_updates_under(serde_json::json!(["!=", "@entity.id", "locked"]), "m2");
        assert!(results.iter().all(EffectResult::is_executed), "{results:?}");
        assert_eq!(store.1.load(Ordering::SeqCst), 1);
        assert_eq!(note_of(&store, "m2").as_deref(), Some("x"));
    }

    fn doc_title(value: &Value) -> Option<&str> {
        value.as_object()?.get("title")?.as_str()
    }

    #[test]
    fn a_before_write_is_judged_after_the_runs_earlier_writes_land() {
        let (results, store) = leave_then_update("m1");
        assert!(results[0].is_executed(), "{results:?}");
        assert!(results[1].is_failed() && results[1].code == Some(ServerEffectCode::Denied), "{results:?}");
        let row = store.0.find("Doc", "d1").unwrap().unwrap();
        assert_eq!(doc_title(&row), Some("old"));
    }

    #[test]
    fn control_a_before_write_under_a_kept_membership_answers_before() {
        let (results, _store) = leave_then_update("m2");
        assert!(results[1].is_executed(), "{results:?}");
        let out = results[1].return_value.clone().unwrap();
        let before = out.as_object().and_then(|o| o.get("before")).and_then(doc_title);
        assert_eq!(before, Some("old"), "{out:?}");
    }

    #[test]
    fn a_created_row_without_an_id_fails_its_op() {
        let result = run_faulty(serde_json::json!([["create", "Note", { "title": "anon" }]]));
        assert!(result.is_failed(), "{result:?}");
        assert!(result.error.clone().unwrap().contains("without a string id"), "{result:?}");
    }
}
