use crate::json_value::from_json_value;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;
use crate::value::Value;
use serde::Deserialize;
use serde::Serialize;
use std::cmp::Ordering;
use std::sync::Arc;

/// The comparison operators of a `compare` leaf.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowCompareOp {
    #[serde(rename = "==")]
    #[cfg_attr(feature = "ts-export", ts(rename = "=="))]
    Eq,
    #[serde(rename = "!=")]
    #[cfg_attr(feature = "ts-export", ts(rename = "!="))]
    Ne,
    #[serde(rename = "<")]
    #[cfg_attr(feature = "ts-export", ts(rename = "<"))]
    Lt,
    #[serde(rename = "<=")]
    #[cfg_attr(feature = "ts-export", ts(rename = "<="))]
    Le,
    #[serde(rename = ">")]
    #[cfg_attr(feature = "ts-export", ts(rename = ">"))]
    Gt,
    #[serde(rename = ">=")]
    #[cfg_attr(feature = "ts-export", ts(rename = ">="))]
    Ge,
}

impl RowCompareOp {
    pub fn flipped(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
            other => other,
        }
    }
}

/// A row predicate with two-valued logic. Its TypeScript form is declared by hand in `embed::wire::ts_export`
/// (a self-referential type).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RowPredicate {
    Compare {
        field: String,
        op: RowCompareOp,
        value: Value,
    },
    Member {
        field: String,
        values: Vec<Value>,
    },
    HasElement {
        field: String,
        value: Value,
    },
    Contains {
        field: String,
        text: String,
        case_sensitive: bool,
    },
    IsNull {
        field: String,
        is_null: bool,
    },
    All {
        of: Vec<RowPredicate>,
    },
    Any {
        of: Vec<RowPredicate>,
    },
    Not {
        of: Box<RowPredicate>,
    },
    Const {
        value: bool,
    },
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RowDirection {
    Asc,
    Desc,
}

/// One sort key. Missing and null values sort last in both directions; ties break by `id` ascending.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowOrder {
    pub field: String,
    pub direction: RowDirection,
}

/// Whether `total` counts every match or the store may skip the count.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RowTotalMode {
    Exact,
    None,
}

/// A pushed-down query: rows matching `policy` AND `filter`, ordered, then windowed. With no `order` the rows are
/// ordered by `createdAt` ascending, then `id` (EXEC-FETCH-1).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RowQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<RowPredicate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<RowPredicate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<RowOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<RowTotalMode>,
    /// The nearest `k` rows by cosine similarity among those `policy` and `filter` admit (EXEC-FETCH-2). Excludes
    /// `order`, `offset` and `limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nearest: Option<Box<RowNearest>>,
}

/// A vector-similarity query: up to `k` rows ordered by descending cosine similarity of `field` to `vector`.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowNearest {
    pub field: String,
    pub vector: Vec<f64>,
    pub k: std::num::NonZeroUsize,
}

/// A fetched page by reference; `query` re-counts `total` at resolve time (order and window ignored).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowSetRef {
    pub entity_type: String,
    pub ids: Vec<String>,
    pub total: usize,
    pub query: RowQuery,
}

/// Tag key of a [`RowSetRef`] carried as a render prop value (core's `ROW_SET_MARKER`).
pub const ROW_SET_MARKER: &str = "$rowSet";

/// The render-prop leaf that carries `reference` (core's `RowSetMarker`): `{ "$rowSet": true, "ref": … }`.
pub fn row_set_marker(reference: &RowSetRef) -> Result<Value, String> {
    let carried = serde_json::to_value(reference)
        .and_then(|json| from_json_value::<Value>(&json))
        .map_err(|e| format!("{}: a row-set reference is not a value: {e}", reference.entity_type))?;
    let mut leaf = crate::value::ValueMap::default();
    leaf.insert(ROW_SET_MARKER.to_string().into(), Value::Bool(true));
    leaf.insert("ref".into(), carried);
    Ok(Value::object(leaf))
}

// ----- predicate evaluation -------------------------------------------------------------------

pub fn row_field<'a>(row: &'a Value, field: &str) -> Option<std::borrow::Cow<'a, Value>> {
    row.get_path(field)
}

pub fn is_missing(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null))
}

/// Equality of two present values: scalars of one kind that are equal. An array or object is never equal.
pub fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_) | Value::Int(_), Value::Number(_) | Value::Int(_)) => a == b,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Bytes(x), Value::Bytes(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Null, Value::Null) => true,
        _ => false,
    }
}

/// Order of two present values of one kind; `None` when the kinds differ or a value is not scalar.
pub fn order_values(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::String(x), Value::String(y)) => Some(x.as_str().cmp(y.as_str())),
        (Value::Number(_) | Value::Int(_), Value::Number(_) | Value::Int(_)) => a.compare(b).ok(),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

pub fn compare_leaf(value: Option<&Value>, op: RowCompareOp, target: &Value) -> bool {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return op == RowCompareOp::Ne && !target.is_null();
    };
    match op {
        RowCompareOp::Eq => same_value(value, target),
        RowCompareOp::Ne => !same_value(value, target),
        _ => match order_values(value, target) {
            None => false,
            Some(c) => match op {
                RowCompareOp::Lt => c == Ordering::Less,
                RowCompareOp::Le => c != Ordering::Greater,
                RowCompareOp::Gt => c == Ordering::Greater,
                _ => c != Ordering::Less,
            },
        },
    }
}

/// Full Unicode case folding as `to_uppercase` then `to_lowercase` gives it (the TS mirror's fold).
pub fn fold_case(text: &str) -> String {
    text.to_uppercase().to_lowercase()
}

impl RowPredicate {
    /// Whether `row` satisfies the predicate. Borrows the row; allocates only for the case-folded `contains`.
    pub fn matches(&self, row: &Value) -> bool {
        match self {
            Self::Const { value } => *value,
            Self::All { of } => of.iter().all(|p| p.matches(row)),
            Self::Any { of } => of.iter().any(|p| p.matches(row)),
            Self::Not { of } => !of.matches(row),
            Self::Compare { field, op, value } => compare_leaf(row_field(row, field).as_deref(), *op, value),
            Self::IsNull { field, is_null } => is_missing(row_field(row, field).as_deref()) == *is_null,
            Self::Member { field, values } => match row_field(row, field).as_deref() {
                Some(v) if !v.is_null() => values.iter().any(|t| same_value(t, v)),
                _ => false,
            },
            Self::HasElement { field, value } => match row_field(row, field).as_deref() {
                Some(Value::Array(items)) => items.view().iter().any(|v| same_value(&v, value)),
                _ => false,
            },
            Self::Contains {
                field,
                text,
                case_sensitive,
            } => match row_field(row, field).as_deref() {
                Some(Value::String(s)) => {
                    if *case_sensitive {
                        s.contains(text.as_str())
                    } else {
                        fold_case(s).contains(&fold_case(text))
                    }
                }
                _ => false,
            },
        }
    }
}
/// The row's `id` as text; empty when it has none.
pub fn row_id(row: &Value) -> String {
    match row_field(row, "id").as_deref() {
        Some(Value::String(s)) => s.clone().into_inner(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

/// The one `nearest` selection (EXEC-FETCH-2), run by the kernel and every in-process store: `rows` are already
/// admitted by the policy and filter. Cosine similarity `dot / (|q| * |r|)`, descending, ties by `id` ascending,
/// the first `k`. A row whose field is absent, null or of zero norm is skipped; a stored vector that is not a
/// `[number]` of the query's length, or a zero-norm query fails.
pub fn nearest_rows(
    rows: Vec<Arc<Value>>,
    nearest: &RowNearest,
) -> Result<Vec<Arc<Value>>, String> {
    let query_norm = nearest.vector.iter().map(|x| x * x).sum::<f64>().sqrt();
    if query_norm == 0.0 {
        return Err("nearest: the query vector has zero norm".to_string());
    }
    let mut scored: Vec<(f64, String, Arc<Value>)> = Vec::new();
    for row in rows {
        let field = row_field(&row, &nearest.field);
        let stored = match field.as_deref() {
            None | Some(Value::Null) => continue,
            Some(Value::Array(items)) => items.view(),
            Some(_) => {
                return Err(format!(
                    "nearest: field `{}` of row `{}` is not a [number]",
                    nearest.field,
                    row_id(&row)
                ))
            }
        };
        if stored.len() != nearest.vector.len() {
            return Err(format!(
                "nearest: field `{}` of row `{}` has {} dimensions, the query has {}",
                nearest.field,
                row_id(&row),
                stored.len(),
                nearest.vector.len()
            ));
        }
        let (mut dot, mut sum_squares) = (0.0_f64, 0.0_f64);
        for (item, q) in stored.iter().zip(&nearest.vector) {
            let Some(x) = item.as_number() else {
                return Err(format!(
                    "nearest: field `{}` of row `{}` is not a [number]",
                    nearest.field,
                    row_id(&row)
                ));
            };
            dot += x * q;
            sum_squares += x * x;
        }
        let row_norm = sum_squares.sqrt();
        if row_norm == 0.0 {
            continue;
        }
        let id = row_id(&row);
        scored.push((dot / (query_norm * row_norm), id, row));
    }
    scored.sort_by(|a, b| {
        if a.0 == b.0 {
            a.1.cmp(&b.1)
        } else {
            b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal)
        }
    });
    scored.truncate(nearest.k.get());
    Ok(scored.into_iter().map(|(_, _, row)| row).collect())
}

#[cfg(test)]
mod nearest_tests {
    use super::*;

    #[test]
    fn an_int_equals_and_orders_with_the_number_of_the_same_value_and_bytes_match_only_bytes() {
        assert!(same_value(&Value::Int(3), &Value::Number(3.0)));
        assert!(same_value(&Value::Number(3.0), &Value::Int(3)));
        assert!(!same_value(&Value::Int(3), &Value::Number(3.5)), "control: a different value");
        assert!(!same_value(&Value::Int((1 << 60) + 1), &Value::Number((1u64 << 60) as f64)), "control: no rounding past 2^53");
        assert_eq!(order_values(&Value::Int(2), &Value::Number(2.5)), Some(Ordering::Less));
        assert_eq!(order_values(&Value::Number(1.5), &Value::Int(2)), Some(Ordering::Less));
        assert_eq!(order_values(&Value::Int(2), &Value::string("2".to_string())), None, "control: another kind has no order");
        assert!(same_value(&Value::bytes(vec![1, 2]), &Value::bytes(vec![1, 2])));
        assert!(!same_value(&Value::bytes(vec![1, 2]), &Value::string("AQI=".to_string())), "control: bytes are not their text");
    }

    #[test]
    fn a_row_set_marker_carries_its_reference_under_the_tag() {
        let reference = RowSetRef { entity_type: "Task".into(), ids: vec!["a".into()], total: 1, query: Default::default() };
        let leaf = row_set_marker(&reference).expect("a readable reference");
        assert_eq!(row_field(&leaf, ROW_SET_MARKER).as_deref(), Some(&Value::Bool(true)));
        let carried = row_field(&leaf, "ref").expect("the reference");
        assert_eq!(row_field(&carried, "entityType").as_deref(), Some(&Value::string("Task".to_string())));
    }

    #[test]
    fn a_stored_vector_of_ints_scores_like_the_same_numbers() {
        let ints = Arc::new(Value::object({
            let mut map = crate::value::ValueMap::default();
            map.insert("id".into(), Value::string("a".to_string()));
            map.insert("embedding".into(), Value::Array(vec![Value::Int(1), Value::Int(0)].into()));
            map
        }));
        let query = RowNearest {
            field: "embedding".to_string(),
            vector: vec![1.0, 0.0],
            k: std::num::NonZeroUsize::new(1).expect("a positive k"),
        };
        assert_eq!(nearest_rows(vec![ints], &query).expect("ints are numbers").len(), 1);
    }

    fn row(id: &str, embedding: Option<Value>) -> Arc<Value> {
        let mut map = crate::value::ValueMap::default();
        map.insert("id".into(), Value::string(id.to_string()));
        if let Some(v) = embedding {
            map.insert("embedding".into(), v);
        }
        Arc::new(Value::object(map))
    }

    fn vec_of(xs: &[f64]) -> Value {
        Value::Array(xs.iter().map(|x| Value::Number(*x)).collect())
    }

    fn ask(vector: &[f64], k: usize) -> RowNearest {
        RowNearest {
            field: "embedding".to_string(),
            vector: vector.to_vec(),
            k: std::num::NonZeroUsize::new(k).expect("a positive k"),
        }
    }

    fn ids(rows: &[Arc<Value>]) -> Vec<String> {
        rows.iter().map(|r| row_id(r)).collect()
    }

    #[test]
    fn orders_by_descending_cosine_then_id_and_keeps_k() {
        let rows = vec![
            row("c", Some(vec_of(&[0.0, 1.0]))),
            row("b", Some(vec_of(&[2.0, 0.0]))),
            row("a", Some(vec_of(&[1.0, 0.0]))),
            row("d", Some(vec_of(&[1.0, 1.0]))),
        ];
        let got = nearest_rows(rows.clone(), &ask(&[1.0, 0.0], 3)).unwrap();
        assert_eq!(ids(&got), ["a", "b", "d"]);
        let all = nearest_rows(rows, &ask(&[1.0, 0.0], 10)).unwrap();
        assert_eq!(ids(&all), ["a", "b", "d", "c"]);
    }

    #[test]
    fn skips_absent_null_and_zero_norm_rows() {
        let rows = vec![
            row("a", None),
            row("b", Some(Value::Null)),
            row("z", Some(vec_of(&[0.0, 0.0]))),
            row("ok", Some(vec_of(&[1.0, 1.0]))),
        ];
        let got = nearest_rows(rows, &ask(&[1.0, 0.0], 5)).unwrap();
        assert_eq!(ids(&got), ["ok"]);
    }

    #[test]
    fn fails_on_dimension_mismatch_and_zero_query() {
        let rows = vec![row("a", Some(vec_of(&[1.0, 0.0, 0.0])))];
        assert!(nearest_rows(rows.clone(), &ask(&[1.0, 0.0], 1))
            .unwrap_err()
            .contains("3 dimensions"));
        assert!(nearest_rows(rows.clone(), &ask(&[0.0, 0.0, 0.0], 1))
            .unwrap_err()
            .contains("zero norm"));
        assert!(nearest_rows(rows, &ask(&[1.0, 0.0, 0.0], 1)).is_ok());
    }

    #[test]
    fn a_zero_k_is_refused_at_the_wire_and_a_positive_one_is_read() {
        let wire = |k: u64| serde_json::json!({ "field": "embedding", "vector": [1.0], "k": k });
        assert!(from_json_value::<RowNearest>(&wire(0)).is_err());
        assert_eq!(from_json_value::<RowNearest>(&wire(1)).unwrap().k.get(), 1);
        assert!(from_json_value::<RowNearest>(&(serde_json::json!({ "field": "e", "vector": [1.0], "k": -1 }))).is_err());
    }
}
