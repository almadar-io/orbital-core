    use super::seed_guest_rows;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::row_query::{RowWriteBatch, RowWriteOutcome};
    use super::{KernelConfig, RuntimeEnvironment, RuntimeKernel};
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use std::sync::Arc;

    /// A server host's rows: `write` updates an existing row only (`PersistenceEntitySource`), a batch is the store's.
    struct UpdateOnly(InMemoryEntityCache);

    impl EntitySource for UpdateOnly {
        fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
            self.0.find(entity_type, id)
        }
        fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            if self.0.find(entity_type, id)?.is_none() {
                return Err(format!("Entity not found: {entity_type}:{id}"));
            }
            self.0.write(entity_type, id, data)
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.0.create(entity_type, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn clear(&self) -> Result<(), String> {
            self.0.clear()
        }
        fn count(&self) -> Result<usize, String> {
            self.0.count()
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
            self.0.list(entity_type)
        }
        fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
            self.0.write_batch(batch)
        }
    }

    fn guest_over(source: Arc<dyn EntitySource>) -> Arc<RuntimeKernel> {
        let program = serde_json::json!(["=", "@user.program", true]);
        guest_stating(source, Some(program.clone()), Some(program))
    }

    fn guest_stating(source: Arc<dyn EntitySource>, create: Option<serde_json::Value>, update: Option<serde_json::Value>) -> Arc<RuntimeKernel> {
        let guest = RuntimeKernel::new(RuntimeEnvironment::Server, source, KernelConfig::new(crate::support::SCHEDULER));
        let mut program = serde_json::json!({ "name": "g", "typeContractVersion": 1, "orbitals": [{
            "name": "Notes",
            "entity": { "name": "DiaryNote", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
            "traits": [], "pages": []
        }] });
        if let Some(create) = create {
            program["orbitals"][0]["entity"]["create_policy"] = create;
        }
        if let Some(update) = update {
            program["orbitals"][0]["entity"]["update_policy"] = update;
        }
        let schema = from_json_value(&program).expect("schema");
        guest.register_schema(schema).expect("registered");
        guest
    }

    fn rows() -> Value {
        from_json_value(&serde_json::json!([{ "entity": "DiaryNote", "rows": [{ "id": "n1", "text": "Seeded note" }] }])).unwrap()
    }

    /// The same store answering no batches: the seed creates what is missing and writes what is there.
    struct NoBatches(UpdateOnly);

    impl EntitySource for NoBatches {
        fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
            self.0.find(entity_type, id)
        }
        fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.write(entity_type, id, data)
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.0.create(entity_type, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn clear(&self) -> Result<(), String> {
            self.0.clear()
        }
        fn count(&self) -> Result<usize, String> {
            self.0.count()
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
            self.0.list(entity_type)
        }
    }

    #[test]
    fn a_seed_into_an_entity_stating_no_create_rule_stores_nothing() {
        let store = Arc::new(UpdateOnly(InMemoryEntityCache::new()));
        let guest = guest_stating(store.clone(), None, None);
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_err(), "deny by default");
        assert!(store.find("DiaryNote", "n1").expect("found").is_none());
    }

    #[test]
    fn a_guest_seeded_into_a_store_with_no_batches_creates_then_writes() {
        let store = Arc::new(NoBatches(UpdateOnly(InMemoryEntityCache::new())));
        let guest = guest_over(store.clone());
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "a missing row is created");
        assert_eq!(store.read("DiaryNote", "n1").expect("stored").get("text").and_then(Value::as_str), Some("Seeded note"));
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "a present row is written");
    }

    #[test]
    fn a_guest_seeded_into_a_store_whose_write_only_updates_gets_its_new_rows() {
        let store = Arc::new(UpdateOnly(InMemoryEntityCache::new()));
        let guest = guest_over(store.clone());
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "a new seeded row is created");
        let row = store.read("DiaryNote", "n1").expect("the seeded row is stored");
        assert_eq!(row.get("text").and_then(Value::as_str), Some("Seeded note"));
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "seeding the same row again replaces it");
    }

    #[test]
    fn a_seed_over_a_taken_id_is_refused_where_update_does_not_admit_the_program() {
        let store = Arc::new(UpdateOnly(InMemoryEntityCache::new()));
        let guest = guest_stating(store.clone(), Some(serde_json::json!(["=", "@user.program", true])), None);
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "control: a free id is created");
        let over = from_json_value(&serde_json::json!([{ "entity": "DiaryNote", "rows": [{ "id": "n1", "text": "Overwritten" }] }])).unwrap();
        let refused = seed_guest_rows(&guest, &over, "program/open").expect_err("no @update rule admits the program");
        assert!(refused.error.contains("@Update denied"), "{}", refused.error);
        assert_eq!(store.read("DiaryNote", "n1").expect("stored").get("text").and_then(Value::as_str), Some("Seeded note"));
    }
