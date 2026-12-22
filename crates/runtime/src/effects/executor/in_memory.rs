//! `InMemoryPersistence`: the in-memory persistence and fetch handler.

use super::*;
use crate::row_query::NotExpressible;

type Table = Arc<orbital_core_base::sync::RwLock<orbital_core_base::collections::IndexMap<String, Value>>>;

/// In-memory persistence handler for testing
#[derive(Debug, Default)]
pub struct InMemoryPersistence {
    /// Rows per entity in insertion order, as the JS store's `Map`.
    /// Each table has its own lock; the outer lock is held only to find or add a table.
    pub(super) data: orbital_core_base::sync::RwLock<HashMap<String, Table>>,
    pub(super) next_id: std::sync::atomic::AtomicU64,
    pub(super) entity_policies: Option<Arc<RwLock<Arc<EntityAccessTable>>>>,
}

impl InMemoryPersistence {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_entity_policies(mut self, table: Arc<RwLock<Arc<EntityAccessTable>>>) -> Self {
        self.entity_policies = Some(table);
        self
    }

    fn table(&self, entity_type: &str) -> Option<Table> {
        self.data.read().get(entity_type).cloned()
    }

    fn table_or_create(&self, entity_type: &str) -> Table {
        if let Some(table) = self.table(entity_type) {
            return table;
        }
        self.data.write().entry(entity_type.to_string()).or_default().clone()
    }

    pub(super) fn generate_id(&self) -> String {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("id-{}", id)
    }
}

impl PersistenceHandler for InMemoryPersistence {
    fn bind_held_read<'a>(&self, directives: &[&Value], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
        Ok(crate::entity_access::without_memberships(directives, ctx))
    }

    fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
        let table = self.table_or_create(entity_type);
        let mut collection = table.write();

        let id = if let Some(obj) = data.as_object() {
            obj.get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        } else {
            None
        }
        .unwrap_or_else(|| self.generate_id());

        let mut record = data.clone();
        if let Some(obj) = record.as_object_mut() {
            obj.insert("id".into(), Value::string(id.clone()));
        }

        collection.insert(id.clone(), record.clone());
        Ok(record)
    }

    fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
        self.table(entity_type)
            .and_then(|c| c.read().get(id).cloned())
            .ok_or_else(|| format!("Entity not found: {}:{}", entity_type, id))
    }

    fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
        Ok(self.table(entity_type).and_then(|c| c.read().get(id).cloned()))
    }

    fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
        let table = self
            .table(entity_type)
            .ok_or_else(|| format!("Collection not found: {}", entity_type))?;
        let mut collection = table.write();

        let existing = collection
            .get_mut(id)
            .ok_or_else(|| format!("Entity not found: {}:{}", entity_type, id))?;

        // Merge data
        if let (Some(existing_obj), Some(new_obj)) = (existing.as_object_mut(), data.as_object()) {
            for (k, v) in new_obj {
                existing_obj.insert(k.clone(), v.clone());
            }
        }

        Ok(existing.clone())
    }

    fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
        let table = self
            .table(entity_type)
            .ok_or_else(|| format!("Collection not found: {}", entity_type))?;

        table
            .write()
            .shift_remove(id)
            .ok_or_else(|| format!("Entity not found: {}:{}", entity_type, id))?;

        Ok(())
    }

    fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
        Ok(self
            .table(entity_type)
            .map(|c| c.read().values().cloned().collect())
            .unwrap_or_default())
    }
}

impl FetchHandler for InMemoryPersistence {
    fn fetch(&self, entity_type: &str, query: FetchQuery<'_>, ctx: &BindingContext) -> Result<FetchPage, FetchError> {
        let FetchQuery { id, filter, limit, offset, include: _ } = query;
        let mut entities: Vec<Value> = {
            let collection = self.table(entity_type);
            match id {
                Some(id) => collection
                    .and_then(|c| c.read().get(id).cloned())
                    .into_iter()
                    .collect(),
                None => collection
                    .map(|c| c.read().values().cloned().collect())
                    .unwrap_or_default(),
            }
        };
        let scope = match &self.entity_policies {
            Some(table) => crate::entity_access::read_gate(table.read().get(entity_type), entity_type, crate::entity_access::ReadSite::of(ctx)),
            None => crate::entity_access::ReadScope::Unscoped,
        };
        let policy = match scope {
            crate::entity_access::ReadScope::Refused(message) => return Err(FetchError::Denied(message)),
            crate::entity_access::ReadScope::Scoped(policy) => Some(policy),
            crate::entity_access::ReadScope::Unscoped => None,
        };
        filter_fault(filter, ctx)?;
        let total = scope_fetched_rows(
            &mut entities,
            policy.as_ref(),
            filter,
            limit,
            offset,
            ctx,
            entity_type,
        )
        .map_err(|fault| FetchError::Unevaluated(fault.to_string()))?;
        Ok(FetchPage {
            rows: entities,
            total,
        })
    }
}

/// A `filter` whose row-free part does not evaluate fails the fetch; it never reads as "no row matches".
pub(crate) fn filter_fault(filter: Option<&Value>, ctx: &BindingContext) -> Result<(), FetchError> {
    let compiled = filter.map(|f| compile_predicate(&lower_object_filter(f), ctx, PredicateRole::Filter, &|n| n == "id"));
    match compiled {
        Some(Err(NotExpressible::Fault(m))) => Err(FetchError::Unevaluated(m)),
        _ => Ok(()),
    }
}

/// Interpolate `@entity`/`@entity.*` string leaves in a fetch filter against
/// the ISSUING trait's context; the row-scoped `["object/get", "@entity", …]`
/// form is preserved verbatim (mirrors JS `interpolateFilterTraitRefs`).
pub(super) fn interpolate_filter_trait_refs(value: &Value, ctx: &BindingContext) -> Value {
    match value {
        Value::String(s) => {
            if s == "@entity" || s.starts_with("@entity.") {
                ctx.resolve_binding(s).unwrap_or(Value::Null)
            } else if s.starts_with("@config.") {
                // A knob whose value IS an `@entity` binding (a list-detail pair's `initialFilterValue`)
                // reads the issuing trait's entity, not the candidate row the filter runs over.
                match ctx.resolve_binding(s) {
                    Some(Value::String(inner))
                        if inner == "@entity" || inner.starts_with("@entity.") =>
                    {
                        ctx.resolve_binding(&inner).unwrap_or(Value::Null)
                    }
                    _ => value.clone(),
                }
            } else {
                value.clone()
            }
        }
        Value::Array(arr) => {
            let arr = arr.view();
            if arr.len() >= 2
                && arr.get(0).is_some_and(|v| *v == Value::string("object/get"))
                && arr.get(1).is_some_and(|v| *v == Value::string("@entity"))
            {
                return value.clone();
            }
            Value::Array(
                arr.iter()
                    .map(|v| interpolate_filter_trait_refs(&v, ctx))
                    .collect(),
            )
        }
        _ => value.clone(),
    }
}
