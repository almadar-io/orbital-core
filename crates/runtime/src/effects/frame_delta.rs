//! The frame delta a response carries (K5, EXEC-DIST-7): `(session, epoch, from, to, ops)` against the kernel's client
//! view record. Ops are absolute and idempotent, so a repeat changes nothing; a delta is the net change from `from` to
//! `to` of the record of that epoch.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::value::{Value, ValueMap};
use serde::de::{self, SeqAccess, Visitor};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// One absolute change to a client's frames. On the wire an array headed by its name:
/// `["put", frame, {fields}]`, `["set", frame, field, value]`, `["del", frame]`, `["clear"]`.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameOp {
    /// A frame the client does not hold yet, whole.
    Put {
        frame: String,
        fields: ValueMap,
    },
    /// These fields of these frames, absolute; a frame's other fields stay, and a frame never seen is made.
    Set { frames: Vec<(String, ValueMap)> },
    Del {
        frame: String,
    },
    /// Forget every frame (a snapshot starts with it).
    Clear,
    /// A server-run trait instance (`Trait` or `Trait#row`) is in `state`: sent only to a client of frame protocol 2,
    /// so the state moves with its frame under one version (EXEC-DIST-4).
    State {
        frame: String,
        state: String,
    },
}

/// The trait whose instance frame `frame` names (`Trait`, `Trait#row`, or either with a trailing separator).
pub(crate) fn frame_trait(frame: &str) -> &str {
    frame.split(['#', '\u{1e}']).next().unwrap_or(frame)
}

impl FrameOp {
    /// The frames this op writes; none for a `Clear`.
    pub(crate) fn frames(&self) -> impl Iterator<Item = &str> {
        let (one, many) = match self {
            FrameOp::Put { frame, .. } | FrameOp::Del { frame } | FrameOp::State { frame, .. } => (Some(frame.as_str()), &[][..]),
            FrameOp::Set { frames } => (None, frames.as_slice()),
            FrameOp::Clear => (None, &[][..]),
        };
        one.into_iter().chain(many.iter().map(|(frame, _)| frame.as_str()))
    }
}

/// The change a response makes to the frames its client holds. `session` names the record the versions belong to;
/// `None` is an unversioned delta (a request served by a session that keeps no record), applied wherever it lands.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The incarnation of `session`'s record the versions count in; `None` with no `session`. A client that holds
    /// another epoch's versions takes only a snapshot from this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<Box<FrameEpoch>>,
    pub from: u64,
    pub to: u64,
    pub ops: Vec<FrameOp>,
    /// The session's bound identity (EXEC-IDENTITY-4), present when it changed since the last delta of this record (a
    /// snapshot always carries it); absent leaves the client's mirror as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<FrameIdentity>,
    /// The session's bound theme (G-CROSS-395), present when it changed since the last delta of this record (a snapshot
    /// always carries it); absent leaves the client's mirror as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<FrameTheme>,
    /// The session's bound locale (G-CROSS-941), present when it changed since the last delta of this record (a
    /// snapshot always carries it); absent leaves the client's mirror as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<FrameLocale>,
}

impl FrameDelta {
    /// Which versions of which session this delta carries, without what they hold.
    pub fn versions(&self) -> Self {
        Self { session: self.session.clone(), epoch: self.epoch.clone(), from: self.from, to: self.to, ..Default::default() }
    }
}

/// The locale a session is bound to by `locale/set`: absent when none is bound and the request's locale applies.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameLocale {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// One incarnation of a session's view record: the boot of the kernel that keeps it (`boot`, the host's declared boot
/// id, else the kernel's clock in ms when it made its first record) and the record's number among that kernel's
/// records (`life`). A revived session or a restarted server starts a new epoch, so versions of two incarnations never
/// compare. Sent only to a client of frame protocol 2.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameEpoch {
    pub boot: u64,
    pub life: u32,
}

/// The theme key a session is bound to by `theme/set`: absent when none is bound and the declared themes apply.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameTheme {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// The `[identity]` row a session is bound to: `user` is its `@user`, absent for the anonymous viewer.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue"))]
    pub user: Option<Value>,
}

impl FrameDelta {
    /// An unversioned delta setting these frames' fields.
    pub fn absolute(frames: impl IntoIterator<Item = (String, ValueMap)>) -> Self {
        let ops: Vec<FrameOp> = frames
            .into_iter()
            .fold(Vec::new(), |mut ops, (frame, fields)| {
                FrameOp::push_set(&mut ops, frame, fields);
                ops
            });
        Self {
            session: None,
            epoch: None,
            from: 0,
            to: 0,
            ops,
            identity: None,
            theme: None,
            locale: None,
        }
    }

    /// The frames a client holds after applying these ops to `frames`, version aside.
    pub fn fold_into(&self, frames: &mut std::collections::BTreeMap<String, ValueMap>) {
        for op in &self.ops {
            match op {
                FrameOp::Clear => frames.clear(),
                FrameOp::Del { frame } => {
                    frames.remove(frame);
                }
                FrameOp::Put { frame, fields } => {
                    frames.insert(frame.clone(), fields.clone());
                }
                FrameOp::Set { frames: sets } => {
                    for (frame, fields) in sets {
                        frames.entry(frame.clone()).or_default().extend(fields.clone());
                    }
                }
                FrameOp::State { .. } => {}
            }
        }
    }

    /// Whether this delta starts from nothing: a snapshot (`from` 0 and a leading `clear`).
    pub fn is_snapshot(&self) -> bool {
        self.from == 0 && matches!(self.ops.first(), Some(FrameOp::Clear))
    }
}

struct SetFrames<'a>(&'a [(String, ValueMap)]);

impl Serialize for SetFrames<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (frame, fields) in self.0 {
            orbital_core_base::held_values::in_held_region(|| map.serialize_entry(frame, fields))?;
        }
        map.end()
    }
}

impl FrameOp {
    /// Add `fields` of `frame` to the `set` that ends `ops`, or start one.
    pub fn push_set(ops: &mut Vec<FrameOp>, frame: String, fields: ValueMap) {
        if fields.is_empty() {
            return;
        }
        if let Some(FrameOp::Set { frames }) = ops.last_mut() {
            match frames.iter_mut().find(|(held, _)| *held == frame) {
                Some((_, held)) => held.extend(fields),
                None => frames.push((frame, fields)),
            }
        } else {
            ops.push(FrameOp::Set { frames: vec![(frame, fields)] });
        }
    }
}

impl Serialize for FrameOp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            FrameOp::Put { frame, fields } => {
                let mut seq = serializer.serialize_seq(Some(3))?;
                seq.serialize_element("put")?;
                seq.serialize_element(frame)?;
                orbital_core_base::held_values::in_held_region(|| seq.serialize_element(fields))?;
                seq.end()
            }
            FrameOp::Set { frames } => {
                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element("set")?;
                seq.serialize_element(&SetFrames(frames))?;
                seq.end()
            }
            FrameOp::Del { frame } => {
                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element("del")?;
                seq.serialize_element(frame)?;
                seq.end()
            }
            FrameOp::Clear => {
                let mut seq = serializer.serialize_seq(Some(1))?;
                seq.serialize_element("clear")?;
                seq.end()
            }
            FrameOp::State { frame, state } => {
                let mut seq = serializer.serialize_seq(Some(3))?;
                seq.serialize_element("state")?;
                seq.serialize_element(frame)?;
                seq.serialize_element(state)?;
                seq.end()
            }
        }
    }
}

struct FrameOpVisitor;

impl<'de> Visitor<'de> for FrameOpVisitor {
    type Value = FrameOp;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a frame op: [\"put\", frame, fields], [\"set\", frame, field, value], [\"del\", frame], [\"clear\"] or [\"state\", frame, state]")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<FrameOp, A::Error> {
        fn next<'de, T: Deserialize<'de>, A: SeqAccess<'de>>(
            seq: &mut A,
            what: &str,
        ) -> Result<T, A::Error> {
            seq.next_element()?
                .ok_or_else(|| de::Error::custom(format!("frame op is missing its {what}")))
        }
        let name: String = next(&mut seq, "name")?;
        let op = match name.as_str() {
            "put" => FrameOp::Put {
                frame: next(&mut seq, "frame")?,
                fields: next(&mut seq, "fields")?,
            },
            "set" => FrameOp::Set {
                frames: next::<std::collections::BTreeMap<String, ValueMap>, A>(&mut seq, "frames")?.into_iter().collect(),
            },
            "del" => FrameOp::Del {
                frame: next(&mut seq, "frame")?,
            },
            "clear" => FrameOp::Clear,
            "state" => FrameOp::State {
                frame: next(&mut seq, "frame")?,
                state: next(&mut seq, "state")?,
            },
            other => return Err(de::Error::custom(format!("unknown frame op `{other}`"))),
        };
        if seq.next_element::<de::IgnoredAny>()?.is_some() {
            return Err(de::Error::custom(format!(
                "frame op `{name}` has extra elements"
            )));
        }
        Ok(op)
    }
}

impl<'de> Deserialize<'de> for FrameOp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(FrameOpVisitor)
    }
}
