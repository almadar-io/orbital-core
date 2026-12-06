//! EXEC-STORE-4 mapping: a row ask on a store-bound entity becomes one typed verb event for its driver
//! orbital (`spec/store/row-store.lolo`), and the driver's keyed reply becomes the same [`IoAnswer`] a host
//! would have given. Mapping only: parking and resuming the asking run is the kernel's.
use orbital_core_base::json_value::from_json_value;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::resumable::{IoAnswer, IoRequest};
use crate::row_query::{RowIdPage, RowPage, RowProjection, RowWriteBatch, RowWriteOutcome};
use orbital_core_base::row_set::RowQuery;
use orbital_core_base::schema::types::{EntityDefinition, EntityIndex, FieldType};
use orbital_core_base::value::Value;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const ROW_READ: &str = "ROW_READ";
pub const ROW_LIST: &str = "ROW_LIST";
pub const ROWS_QUERY: &str = "ROWS_QUERY";
pub const ROWS_WRITE: &str = "ROWS_WRITE";
pub const ROWS_ENSURE_INDEXES: &str = "ROWS_ENSURE_INDEXES";

pub const ROW_FOUND: &str = "ROW_FOUND";
pub const ROWS_LISTED: &str = "ROWS_LISTED";
pub const ROWS_PAGE: &str = "ROWS_PAGE";
pub const ROWS_IDS: &str = "ROWS_IDS";
pub const ROWS_WRITTEN: &str = "ROWS_WRITTEN";
pub const ROWS_INDEXES_ENSURED: &str = "ROWS_INDEXES_ENSURED";
pub const STORE_UNSUPPORTED: &str = "STORE_UNSUPPORTED";
pub const STORE_FAILED: &str = "STORE_FAILED";
/// Every event that answers a store ask: the row replies, a refusal and an ensure's confirmation.
pub const REPLY_EVENTS: [&str; 8] = [ROW_FOUND, ROWS_LISTED, ROWS_PAGE, ROWS_IDS, ROWS_WRITTEN, ROWS_INDEXES_ENSURED, STORE_UNSUPPORTED, STORE_FAILED];

/// The verb event a driver orbital receives for one row ask.
#[derive(Debug, Clone, PartialEq)]
pub struct DriverVerb {
    pub event: &'static str,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ReplyError {
    #[error("the driver replied {event} to a {verb} ask")]
    Mismatch { verb: &'static str, event: String },
    #[error("the driver's {event} reply is malformed: {message}")]
    Malformed { event: String, message: String },
    #[error("the ask is not a row ask a store driver answers")]
    NotARowAsk,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadVerb<'a> {
    key: &'a str,
    entity_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
    id: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListVerb<'a> {
    key: &'a str,
    entity_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryVerb<'a> {
    key: &'a str,
    entity_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
    query: &'a RowQuery,
    project: RowProjection,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    indexes: Vec<EntityIndex>,
}

#[derive(Serialize)]
struct WriteVerb<'a> {
    key: &'a str,
    batch: &'a RowWriteBatch,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    collections: BTreeMap<&'a str, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    indexes: BTreeMap<&'a str, Vec<EntityIndex>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EnsureVerb<'a> {
    key: &'a str,
    entity_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
    indexes: &'a [EntityIndex],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    fields: &'a [StoredColumn],
}

/// One stored field of an entity as a schema-keeping driver is sent it: its declared type, and `many` for a to-many
/// relation, whose value at rest is a list of ids.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: FieldType,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub many: bool,
    /// A to-one relation whose target the same store keeps: the row it names, which the driver enforces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub references: Option<StoredReference>,
}

/// The target of a to-one relation kept by the same store (EXEC-STORE-6): its entity, its declared collection, and
/// what deleting a target row does to the rows naming it (undeclared is `restrict`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredReference {
    #[serde(rename = "entityType")]
    pub entity_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    #[serde(rename = "onDelete")]
    pub on_delete: orbital_core_base::schema::types::OnDelete,
}

/// The fields a row of `def` stores: every declared field but the `@intrinsic` ones (a `@derived` field's value is kept). `same_store`
/// answers, for a relation's target entity the same store keeps, its declared collection (`Some(None)` for none).
pub fn stored_columns(def: &EntityDefinition, same_store: &dyn Fn(&str) -> Option<Option<String>>) -> Vec<StoredColumn> {
    def.fields
        .iter()
        .filter(|f| f.intrinsic != Some(true))
        .filter_map(|f| {
            let many = f.relation.as_ref().is_some_and(|r| r.is_to_many());
            let references = f.relation.as_ref().filter(|_| !many).and_then(|r| {
                same_store(&r.entity).map(|collection| StoredReference {
                    entity_type: r.entity.clone(),
                    collection,
                    on_delete: r.on_delete.unwrap_or(orbital_core_base::schema::types::OnDelete::Restrict),
                })
            });
            Some(StoredColumn { name: f.name.clone()?, field_type: f.field_type.clone(), many, references })
        })
        .collect()
}

#[derive(Deserialize)]
struct FoundReply {
    #[serde(default)]
    row: Option<Value>,
}

#[derive(Deserialize)]
struct ListedReply {
    rows: Vec<Value>,
}

#[derive(Deserialize)]
struct WrittenReply {
    outcomes: Vec<RowWriteOutcome>,
}

#[derive(Deserialize)]
struct UnsupportedReply {
    reason: String,
}

#[derive(Deserialize)]
struct FailedReply {
    message: String,
}

fn to_value<T: Serialize>(record: &T) -> Value {
    from_json_value(&serde_json::to_value(record).expect("verb records serialize"))
        .expect("serialized verb records are values")
}

/// The verb for `request`, tagged with `key`; `None` for an ask a store driver does not answer. A single-row
/// write reaches a driver as a one-op `WriteRows` batch, never as `CreateRow`/`WriteRow`/`DeleteRow`.
/// `collection_of` gives the `[persistent: tbl]` collection an entity declares: the read, list and query verbs
/// carry it as `collection`, a write verb as `collections` (entity type -> collection) for the entities of its
/// ops that declare one; both are absent when none is declared. `indexes_of` gives an entity's declared `@index`
/// paths: a query verb carries its entity's as `indexes`, a write verb `indexes` (entity type -> paths) for the
/// entities of its ops that declare any, since a driver ask runs on a fresh driver row and keeps nothing between
/// asks (EXEC-STORE-4, EXEC-STORE-6).
pub fn verb_for(
    request: &IoRequest,
    key: &str,
    collection_of: &dyn Fn(&str) -> Option<String>,
    indexes_of: &dyn Fn(&str) -> Vec<EntityIndex>,
) -> Option<DriverVerb> {
    let (event, payload) = match request {
        IoRequest::ReadRow { entity_type, id, .. } => (
            ROW_READ,
            to_value(&ReadVerb {
                key,
                entity_type,
                collection: collection_of(entity_type),
                id,
            }),
        ),
        IoRequest::ListRows { entity_type, .. } => (
            ROW_LIST,
            to_value(&ListVerb {
                key,
                entity_type,
                collection: collection_of(entity_type),
            }),
        ),
        IoRequest::QueryRows {
            entity_type,
            query,
            project,
            ..
        } => (
            ROWS_QUERY,
            to_value(&QueryVerb {
                key,
                entity_type,
                collection: collection_of(entity_type),
                query,
                project: *project,
                indexes: indexes_of(entity_type),
            }),
        ),
        IoRequest::WriteRows { batch, .. } => {
            let collections = batch
                .ops
                .iter()
                .filter_map(|op| {
                    let entity = op.entity_type();
                    collection_of(entity).map(|collection| (entity, collection))
                })
                .collect();
            let indexes = batch
                .ops
                .iter()
                .map(|op| op.entity_type())
                .filter_map(|entity| Some((entity, indexes_of(entity))).filter(|(_, paths)| !paths.is_empty()))
                .collect();
            (ROWS_WRITE, to_value(&WriteVerb { key, batch, collections, indexes }))
        }
        _ => return None,
    };
    Some(DriverVerb { event, payload })
}

/// The verb that sends a driver the access paths an entity declares, and to a schema-keeping driver its stored
/// fields (EXEC-STORE-6), naming the entity's declared `collection` beside its `entityType` like every row verb
/// (EXEC-STORE-4).
pub fn ensure_verb(
    entity_type: &str,
    indexes: &[EntityIndex],
    fields: &[StoredColumn],
    key: &str,
    collection: Option<String>,
) -> DriverVerb {
    DriverVerb {
        event: ROWS_ENSURE_INDEXES,
        payload: to_value(&EnsureVerb { key, entity_type, collection, indexes, fields }),
    }
}

/// The `key` a driver reply carries.
pub fn reply_key(payload: &Value) -> Option<&str> {
    payload.as_object()?.get("key")?.as_str()
}

fn decode<T: for<'de> Deserialize<'de>>(event: &str, payload: &Value) -> Result<T, ReplyError> {
    orbital_core_base::value_deserialize::from_value(payload).map_err(|e| ReplyError::Malformed {
        event: event.to_string(),
        message: e.to_string(),
    })
}

/// The [`IoAnswer`] the driver's reply `event`/`payload` gives `request`: exactly the variant a host would
/// have answered with, so the asking step replays unchanged (EXEC-QUEUE-8/11).
pub fn answer_for(
    request: &IoRequest,
    event: &str,
    payload: &Value,
) -> Result<IoAnswer, ReplyError> {
    let verb = verb_for(request, "", &|_| None, &|_| Vec::new()).ok_or(ReplyError::NotARowAsk)?.event;
    let failed = || decode::<FailedReply>(event, payload).map(|r| r.message);
    let mismatch = || ReplyError::Mismatch {
        verb,
        event: event.to_string(),
    };
    match (request, event) {
        (_, STORE_FAILED) => {
            let message = failed()?;
            failed_answer(request, message).ok_or(ReplyError::NotARowAsk)
        }
        (IoRequest::QueryRows { .. }, STORE_UNSUPPORTED) => Ok(IoAnswer::QueryUnsupported(
            decode::<UnsupportedReply>(event, payload)?.reason,
        )),
        (IoRequest::WriteRows { .. }, STORE_UNSUPPORTED) => Ok(IoAnswer::WriteUnsupported(
            decode::<UnsupportedReply>(event, payload)?.reason,
        )),
        (IoRequest::ReadRow { .. }, ROW_FOUND) => {
            Ok(IoAnswer::Row(Ok(decode::<FoundReply>(event, payload)?
                .row
                .unwrap_or(Value::Null))))
        }
        (IoRequest::ListRows { .. }, ROWS_LISTED) => {
            Ok(IoAnswer::Rows(Ok(decode::<ListedReply>(event, payload)?
                .rows
                .into_iter()
                .map(Arc::new)
                .collect())))
        }
        (
            IoRequest::QueryRows {
                project: RowProjection::Rows,
                ..
            },
            ROWS_PAGE,
        ) => Ok(IoAnswer::Page(Ok(decode::<RowPage>(event, payload)?))),
        (
            IoRequest::QueryRows {
                project: RowProjection::Ids,
                ..
            },
            ROWS_IDS,
        ) => Ok(IoAnswer::IdPage(Ok(decode::<RowIdPage>(event, payload)?))),
        (IoRequest::WriteRows { .. }, ROWS_WRITTEN) => {
            Ok(IoAnswer::Wrote(Ok(
                decode::<WrittenReply>(event, payload)?.outcomes
            )))
        }
        _ => Err(mismatch()),
    }
}

/// The failed answer of the variant `request` calls for; `None` for an ask that is not a row ask.
pub fn failed_answer(request: &IoRequest, message: String) -> Option<IoAnswer> {
    Some(match request {
        IoRequest::ReadRow { .. } | IoRequest::CreateRow { .. } | IoRequest::WriteRow { .. } => {
            IoAnswer::Row(Err(message))
        }
        IoRequest::ListRows { .. } => IoAnswer::Rows(Err(message)),
        IoRequest::QueryRows { project: RowProjection::Rows, .. } => IoAnswer::Page(Err(message)),
        IoRequest::QueryRows { project: RowProjection::Ids, .. } => IoAnswer::IdPage(Err(message)),
        IoRequest::WriteRows { .. } => IoAnswer::Wrote(Err(message)),
        IoRequest::CommitRows { .. } => IoAnswer::Committed(Err(message)),
        IoRequest::DeleteRow { .. } => IoAnswer::Deleted(Err(message)),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::value_to_json;
    use crate::row_query::{RowWriteFailureMode, RowWriteOp};

    fn json(v: serde_json::Value) -> Value {
        from_json_value(&v).unwrap()
    }

    fn read() -> IoRequest {
        IoRequest::ReadRow {
            entity_type: "Ticket".into(),
            id: "t1".into(),
            collection: "Ticket".into(),
        }
    }

    fn take(guarded: bool) -> IoRequest {
        let guard = guarded.then(|| {
            from_json_value(&(serde_json::json!({"kind": "compare", "field": "used", "op": "==", "value": false})))
            .unwrap()
        });
        IoRequest::write_rows_in(RowWriteBatch {
                ops: vec![RowWriteOp::Delete {
                    entity_type: "Ticket".into(),
                    id: "t1".into(),
                    guard,
                }],
                on_failure: RowWriteFailureMode::Stop,
            }, str::to_string)
    }

    fn budget_def() -> EntityDefinition {
        serde_json::from_value(serde_json::json!({
            "name": "Budget",
            "fields": [
                {"name": "hours", "type": "number"},
                {"name": "usedPercent", "type": "number", "derived": ["+", 1, 1]},
                {"name": "browsePage", "type": "number", "intrinsic": true}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn a_derived_field_is_a_stored_column_because_the_store_keeps_its_value() {
        let names: Vec<String> = stored_columns(&budget_def(), &|_| None).into_iter().map(|c| c.name).collect();
        assert!(names.contains(&"usedPercent".to_string()), "{names:?}");
        assert!(names.contains(&"hours".to_string()), "{names:?}");
    }

    #[test]
    fn control_an_intrinsic_field_is_never_a_stored_column() {
        let names: Vec<String> = stored_columns(&budget_def(), &|_| None).into_iter().map(|c| c.name).collect();
        assert!(!names.contains(&"browsePage".to_string()), "{names:?}");
    }

    #[test]
    fn a_read_ask_is_a_keyed_row_read_verb() {
        let verb = verb_for(&read(), "k1", &|_| None, &no_paths).unwrap();
        assert_eq!(verb.event, ROW_READ);
        assert_eq!(
            value_to_json(&verb.payload),
            serde_json::json!({"key": "k1", "entityType": "Ticket", "id": "t1"})
        );
    }

    fn no_paths(_: &str) -> Vec<EntityIndex> {
        Vec::new()
    }

    fn declared(entity: &str) -> Option<String> {
        (entity == "Ticket").then(|| "tickets_tbl".to_string())
    }

    #[test]
    fn every_row_verb_names_the_declared_collection_beside_the_entity_type() {
        let read = verb_for(&read(), "k", &declared, &no_paths).unwrap();
        assert_eq!(
            value_to_json(&read.payload),
            serde_json::json!({"key": "k", "entityType": "Ticket", "collection": "tickets_tbl", "id": "t1"})
        );
        let list = verb_for(&IoRequest::ListRows { entity_type: "Ticket".into(), collection: "Ticket".into() }, "k", &declared, &no_paths).unwrap();
        assert_eq!(
            value_to_json(&list.payload),
            serde_json::json!({"key": "k", "entityType": "Ticket", "collection": "tickets_tbl"})
        );
        let query = IoRequest::QueryRows {
            entity_type: "Ticket".into(),
            query: RowQuery::default(),
            project: RowProjection::Ids,
            collection: "Ticket".into(),
        };
        let query = verb_for(&query, "k", &declared, &no_paths).unwrap();
        assert_eq!(value_to_json(&query.payload)["collection"], "tickets_tbl");
        assert_eq!(value_to_json(&query.payload)["entityType"], "Ticket");
        let write = verb_for(&take(false), "k", &declared, &no_paths).unwrap();
        assert_eq!(
            value_to_json(&write.payload)["collections"],
            serde_json::json!({"Ticket": "tickets_tbl"})
        );
    }

    fn paths(entity: &str) -> Vec<EntityIndex> {
        if entity == "Ticket" {
            vec![EntityIndex {
                fields: vec!["kind".to_string()],
                order_by: None,
                nearest: Some(orbital_core_base::schema::types::IndexNearest { field: "embedding".to_string(), dimension: 3 }),
            }]
        } else {
            Vec::new()
        }
    }

    #[test]
    fn the_query_and_write_verbs_carry_the_declared_index_paths_of_their_entities() {
        let query = IoRequest::QueryRows { entity_type: "Ticket".into(), query: RowQuery::default(), project: RowProjection::Rows, collection: "Ticket".into() };
        let expected = serde_json::json!([{ "fields": ["kind"], "nearest": { "field": "embedding", "dimension": 3 } }]);
        let query = verb_for(&query, "k", &declared, &paths).unwrap();
        assert_eq!(value_to_json(&query.payload)["indexes"], expected);
        let write = verb_for(&take(false), "k", &declared, &paths).unwrap();
        assert_eq!(value_to_json(&write.payload)["indexes"], serde_json::json!({ "Ticket": expected }));
    }

    #[test]
    fn control_an_entity_declaring_no_index_paths_carries_no_indexes_field() {
        let query = IoRequest::QueryRows { entity_type: "Ticket".into(), query: RowQuery::default(), project: RowProjection::Rows, collection: "Ticket".into() };
        for verb in [verb_for(&query, "k", &declared, &no_paths).unwrap(), verb_for(&take(false), "k", &declared, &no_paths).unwrap()] {
            let payload = value_to_json(&verb.payload);
            assert!(!payload.as_object().unwrap().contains_key("indexes"), "{payload}");
        }
    }

    #[test]
    fn control_an_entity_declaring_no_collection_carries_no_collection_field() {
        let other = |_: &str| None;
        for verb in [
            verb_for(&read(), "k", &other, &no_paths).unwrap(),
            verb_for(&IoRequest::ListRows { entity_type: "Ticket".into(), collection: "Ticket".into() }, "k", &other, &no_paths).unwrap(),
            verb_for(&take(false), "k", &other, &no_paths).unwrap(),
        ] {
            let payload = value_to_json(&verb.payload);
            let object = payload.as_object().unwrap();
            assert!(!object.contains_key("collection") && !object.contains_key("collections"), "{payload}");
        }
    }

    #[test]
    fn the_ensure_indexes_verb_names_the_declared_collection_beside_the_entity_type() {
        let indexes = [EntityIndex { fields: vec!["status".to_string()], order_by: None, nearest: None }];
        let verb = ensure_verb("Ticket", &indexes, &[], "k", declared("Ticket"));
        assert_eq!(verb.event, ROWS_ENSURE_INDEXES);
        assert_eq!(
            value_to_json(&verb.payload),
            serde_json::json!({"key": "k", "entityType": "Ticket", "collection": "tickets_tbl", "indexes": [{"fields": ["status"]}]})
        );
    }

    #[test]
    fn a_schema_ensure_verb_carries_the_stored_fields_and_marks_a_to_many_relation() {
        let fields = [
            StoredColumn { name: "seenAt".to_string(), field_type: FieldType::Instant, many: false, references: None },
            StoredColumn { name: "watchers".to_string(), field_type: FieldType::Relation, many: true, references: None },
        ];
        let verb = ensure_verb("Ticket", &[], &fields, "k", None);
        assert_eq!(
            value_to_json(&verb.payload),
            serde_json::json!({"key": "k", "entityType": "Ticket", "indexes": [],
                "fields": [{"name": "seenAt", "type": "instant"}, {"name": "watchers", "type": "relation", "many": true}]})
        );
    }

    #[test]
    fn control_an_ensure_indexes_verb_for_an_undeclared_collection_carries_no_collection_field() {
        let indexes = [EntityIndex { fields: vec!["status".to_string()], order_by: None, nearest: None }];
        let verb = ensure_verb("Note", &indexes, &[], "k", declared("Note"));
        let payload = value_to_json(&verb.payload);
        assert!(!payload.as_object().unwrap().contains_key("collection"), "{payload}");
        assert_eq!(payload["entityType"], "Note");
    }

    #[test]
    fn a_guarded_take_reaches_the_driver_as_one_conditional_op() {
        let verb = verb_for(&take(true), "k2", &|_| None, &no_paths).unwrap();
        assert_eq!(verb.event, ROWS_WRITE);
        assert_eq!(
            value_to_json(&verb.payload),
            serde_json::json!({"key": "k2", "batch": {"ops": [{"kind": "delete", "entityType": "Ticket", "id": "t1",
                "guard": {"kind": "compare", "field": "used", "op": "==", "value": false}}], "onFailure": "stop"}})
        );
        assert_eq!(
            reply_key(&json(serde_json::json!({"key": "k2", "outcomes": []}))),
            Some("k2")
        );
    }

    #[test]
    fn non_row_asks_and_single_row_writes_have_no_verb() {
        assert!(verb_for(
            &IoRequest::DeleteRow {
                entity_type: "T".into(),
                id: "1".into(),
                collection: "T".into(),
            },
            "k",
            &|_| None,
            &no_paths
        )
        .is_none());
        assert!(verb_for(&IoRequest::CancelCall { key: "k".into() }, "k", &|_| None, &no_paths).is_none());
    }

    #[test]
    fn replies_become_the_answer_a_host_would_give() {
        let found = answer_for(
            &read(),
            ROW_FOUND,
            &json(serde_json::json!({"key": "k", "row": {"id": "t1"}})),
        )
        .unwrap();
        assert_eq!(
            found,
            IoAnswer::Row(Ok(json(serde_json::json!({"id": "t1"}))))
        );
        let absent =
            answer_for(&read(), ROW_FOUND, &json(serde_json::json!({"key": "k"}))).unwrap();
        assert_eq!(absent, IoAnswer::Row(Ok(Value::Null)));
        let gone = answer_for(
            &take(true),
            ROWS_WRITTEN,
            &json(serde_json::json!({"key": "k", "outcomes": [{"kind": "not-found"}]})),
        )
        .unwrap();
        assert_eq!(gone, IoAnswer::Wrote(Ok(vec![RowWriteOutcome::NotFound])));
        let ids_query = IoRequest::QueryRows {
            entity_type: "T".into(),
            query: RowQuery::default(),
            project: RowProjection::Ids,
            collection: "T".into(),
        };
        let ids = answer_for(
            &ids_query,
            ROWS_IDS,
            &json(serde_json::json!({"key": "k", "ids": ["a"], "total": 3})),
        )
        .unwrap();
        assert_eq!(
            ids,
            IoAnswer::IdPage(Ok(RowIdPage {
                ids: vec!["a".into()],
                total: 3
            }))
        );
    }

    #[test]
    fn unsupported_and_failed_keep_the_host_fallbacks() {
        let q = IoRequest::QueryRows {
            entity_type: "T".into(),
            query: RowQuery::default(),
            project: RowProjection::Rows,
            collection: "T".into(),
        };
        let r = json(serde_json::json!({"key": "k", "reason": "no push-down"}));
        assert_eq!(
            answer_for(&q, STORE_UNSUPPORTED, &r).unwrap(),
            IoAnswer::QueryUnsupported("no push-down".into())
        );
        assert_eq!(
            answer_for(&take(false), STORE_UNSUPPORTED, &r).unwrap(),
            IoAnswer::WriteUnsupported("no push-down".into())
        );
        let f = json(serde_json::json!({"key": "k", "message": "down"}));
        assert_eq!(
            answer_for(&read(), STORE_FAILED, &f).unwrap(),
            IoAnswer::Row(Err("down".into()))
        );
    }

    #[test]
    fn a_reply_for_another_verb_or_a_malformed_one_is_refused() {
        let wrong = answer_for(
            &read(),
            ROWS_LISTED,
            &json(serde_json::json!({"key": "k", "rows": []})),
        );
        assert!(matches!(
            wrong,
            Err(ReplyError::Mismatch { verb: ROW_READ, .. })
        ));
        assert!(matches!(
            answer_for(
                &read(),
                STORE_UNSUPPORTED,
                &json(serde_json::json!({"key": "k", "reason": "x"}))
            ),
            Err(ReplyError::Mismatch { .. })
        ));
        let bad = answer_for(
            &take(false),
            ROWS_WRITTEN,
            &json(serde_json::json!({"key": "k"})),
        );
        assert!(matches!(bad, Err(ReplyError::Malformed { .. })));
    }
}
