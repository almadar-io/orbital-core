//! What an embedded canvas answers its host, as JSON: the shapes a JavaScript shell decodes.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::Serialize;

/// What a pointer release did, for the host to emit.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum PointerRelease {
    // `f64`: the wire has always carried the `f32` position widened.
    Unit { id: String, x: f64, z: f64 },
    Tile { x: i64, z: i64 },
    Select { id: Option<String> },
    Move { id: String, x: i64, y: i64 },
    /// A click on a learning canvas's mesh.
    Shape(ShapeClick),
}

/// A learning pattern's `onShapeClick` payload: `index` is the item's place in its vocabulary list, `-1` when no item
/// carries the id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ShapeClick {
    pub id: String,
    pub index: i64,
}

/// One queued scene event as a host receives it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct QueuedEvent {
    pub event: String,
    #[cfg_attr(feature = "ts-export", ts(type = "EventPayload"))]
    pub payload: serde_json::Value,
}

/// One semantic node as a host receives it. Positions are `f64`: the wire has always carried the `f32` widened.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "camelCase")]
pub struct SemanticEntry<'a> {
    pub id: &'a str,
    pub role: &'a str,
    pub name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    pub disabled: bool,
    pub focused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caret: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_end: Option<usize>,
    pub multiline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub href: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<&'a str>,
    pub order: f64,
    pub rect: SemanticRect,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct SemanticRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// An asset whose fetch completed in failure.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct FailedAsset {
    pub url: String,
    pub reason: String,
}

/// A skinned mesh's vertex bounds as a host receives them.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct VertexBounds {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl From<[f64; 4]> for VertexBounds {
    fn from([min_x, min_y, max_x, max_y]: [f64; 4]) -> Self {
        VertexBounds { min_x, min_y, max_x, max_y }
    }
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct AffineAnswer(pub [f64; 6]);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct PointAnswer(pub [f64; 2]);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct WorldMatrices(pub Vec<[f64; 6]>);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct SkinnedVertices(pub Vec<[f64; 2]>);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct TriangleAffine(pub Option<[f64; 6]>);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct VertexBoundsAnswer(pub Option<VertexBounds>);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct PointerAnswer(pub Option<PointerRelease>);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct QueuedEvents(pub Vec<QueuedEvent>);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct SemanticTree<'a>(pub Vec<SemanticEntry<'a>>);

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct FailedAssets(pub Vec<FailedAsset>);
