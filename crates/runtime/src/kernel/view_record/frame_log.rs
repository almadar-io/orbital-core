//! A view record's log (K5, EXEC-DIST-7): its last deltas, bounded, so a client a few versions behind is sent what it
//! missed, merged into one net delta, rather than a snapshot. Entries hold the ops the record sent; their values are
//! the same shared allocations the response and the record hold.

use crate::effects::frame_delta::{FrameIdentity, FrameLocale, FrameOp, FrameTheme};
use orbital_core_base::collections::IndexMap;
use orbital_core_base::held::HeldBytes;
use orbital_core_base::value::ValueMap;
use std::collections::VecDeque;

/// The most deltas a record's log keeps.
pub(super) const LOG_DELTAS: usize = 64;

struct Entry {
    ops: Vec<FrameOp>,
    identity: Option<FrameIdentity>,
    theme: Option<FrameTheme>,
    locale: Option<FrameLocale>,
    bytes: u64,
}

/// The deltas from version `from` on, one per version, up to the record's version.
#[derive(Default)]
pub(super) struct FrameLog {
    from: u64,
    entries: VecDeque<Entry>,
    bytes: u64,
}

/// The log merged from a version: the net ops to the record's version, and the last identity, theme and locale it
/// carried.
pub(super) struct Merged {
    pub(super) ops: Vec<FrameOp>,
    pub(super) identity: Option<FrameIdentity>,
    pub(super) theme: Option<FrameTheme>,
    pub(super) locale: Option<FrameLocale>,
}

impl FrameLog {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn bytes(&self) -> u64 {
        self.bytes
    }

    fn end(&self) -> u64 {
        self.from + self.entries.len() as u64
    }

    /// Keep the delta from `from` to `from + 1`, then drop the oldest while more than [`LOG_DELTAS`] are kept or they
    /// hold more than `bound` bytes, the record's own snapshot.
    pub(super) fn push(
        &mut self,
        from: u64,
        ops: &[FrameOp],
        identity: Option<&FrameIdentity>,
        theme: Option<&FrameTheme>,
        locale: Option<&FrameLocale>,
        bound: u64,
    ) {
        if from != self.end() {
            self.entries.clear();
            self.bytes = 0;
            self.from = from;
        }
        let bytes = ops_bytes(ops);
        self.entries.push_back(Entry { ops: ops.to_vec(), identity: identity.cloned(), theme: theme.cloned(), locale: locale.cloned(), bytes });
        self.bytes += bytes;
        while self.entries.len() > LOG_DELTAS || (self.bytes > bound && !self.entries.is_empty()) {
            if let Some(gone) = self.entries.pop_front() {
                self.bytes -= gone.bytes;
                self.from += 1;
            }
        }
    }

    /// The deltas from `since` to `version` merged, when the log holds every one of them.
    pub(super) fn merged_since(&self, since: u64, version: u64) -> Option<Merged> {
        if since < self.from || since > version || self.end() != version {
            return None;
        }
        let skip = usize::try_from(since - self.from).ok()?;
        Some(merge(self.entries.iter().skip(skip)))
    }
}

fn fields_of(held: &mut HeldBytes, frame: &str, fields: &ValueMap) {
    held.raw(frame.len() as u64);
    for (field, value) in fields {
        held.string(field);
        held.value(value);
    }
}

fn ops_bytes(ops: &[FrameOp]) -> u64 {
    let mut held = HeldBytes::default();
    for op in ops {
        match op {
            FrameOp::Put { frame, fields } => fields_of(&mut held, frame, fields),
            FrameOp::Set { frames } => {
                for (frame, fields) in frames {
                    fields_of(&mut held, frame, fields);
                }
            }
            FrameOp::Del { frame } => held.raw(frame.len() as u64),
            FrameOp::Clear => {}
            FrameOp::State { frame, state } => held.raw((frame.len() + state.len()) as u64),
        }
    }
    held.bytes()
}

/// What a frame is at the end of the merged deltas.
enum Now {
    /// Gone.
    Absent,
    /// As the client held it at the start, with these fields written since.
    Fields(ValueMap),
    /// These fields and no others.
    Whole(ValueMap),
}

struct Net {
    /// The frame may be held by a client at the start: a frame first named by a `put` was made in the window, and
    /// after a `clear` nothing is held.
    held_at_start: bool,
    now: Now,
}

fn sighted<'n>(net: &'n mut IndexMap<String, Net>, frame: &str, made_here: bool, cleared: bool) -> &'n mut Net {
    net.entry(frame.to_string()).or_insert_with(|| {
        let held = !made_here && !cleared;
        Net { held_at_start: held, now: if held { Now::Fields(ValueMap::default()) } else { Now::Absent } }
    })
}

/// The net delta of `entries`: later writes win, a frame removed and put again comes out as `del` then `put`, a frame
/// made and removed inside the window does not come out, and a `clear` comes first; each instance's last `state` comes
/// after the frames.
fn merge<'e>(entries: impl Iterator<Item = &'e Entry>) -> Merged {
    let (mut cleared, mut identity, mut theme, mut locale) = (false, None, None, None);
    let mut net: IndexMap<String, Net> = IndexMap::default();
    let mut states: IndexMap<String, String> = IndexMap::default();
    for entry in entries {
        for op in &entry.ops {
            match op {
                FrameOp::Clear => {
                    cleared = true;
                    net.clear();
                    states.clear();
                }
                FrameOp::State { frame, state } => {
                    states.insert(frame.clone(), state.clone());
                }
                FrameOp::Del { frame } => sighted(&mut net, frame, false, cleared).now = Now::Absent,
                FrameOp::Put { frame, fields } => sighted(&mut net, frame, true, cleared).now = Now::Whole(fields.clone()),
                FrameOp::Set { frames } => {
                    for (frame, fields) in frames {
                        let held = sighted(&mut net, frame, false, cleared);
                        match &mut held.now {
                            Now::Fields(map) | Now::Whole(map) => {
                                map.extend(fields.iter().map(|(field, value)| (field.clone(), value.clone())))
                            }
                            Now::Absent => held.now = Now::Whole(fields.clone()),
                        }
                    }
                }
            }
        }
        if entry.identity.is_some() {
            identity = entry.identity.clone();
        }
        if entry.theme.is_some() {
            theme = entry.theme.clone();
        }
        if entry.locale.is_some() {
            locale = entry.locale.clone();
        }
    }
    let mut ops = Vec::new();
    if cleared {
        ops.push(FrameOp::Clear);
    }
    for (frame, held) in net {
        match held.now {
            Now::Absent if held.held_at_start => ops.push(FrameOp::Del { frame }),
            Now::Absent => {}
            Now::Fields(fields) => FrameOp::push_set(&mut ops, frame, fields),
            Now::Whole(fields) => {
                if held.held_at_start {
                    ops.push(FrameOp::Del { frame: frame.clone() });
                }
                ops.push(FrameOp::Put { frame, fields });
            }
        }
    }
    ops.extend(states.into_iter().map(|(frame, state)| FrameOp::State { frame, state }));
    Merged { ops, identity, theme, locale }
}

#[cfg(test)]
mod tests {
    use super::super::{FrameWrite, ViewRecord};
    use super::*;
    use crate::effects::frame_delta::{FrameDelta, FrameEpoch};
    use orbital_core_base::json_value::from_json_value;
    use std::collections::BTreeMap;

    type Held = BTreeMap<String, ValueMap>;

    fn fields(json: serde_json::Value) -> ValueMap {
        from_json_value(&json).unwrap()
    }

    fn set(frame: &str, json: serde_json::Value) -> (String, FrameWrite) {
        (frame.to_string(), FrameWrite::Fields(fields(json)))
    }

    fn replace(frame: &str, json: serde_json::Value) -> (String, FrameWrite) {
        (frame.to_string(), FrameWrite::Replaced(fields(json)))
    }

    fn remove(frame: &str) -> (String, FrameWrite) {
        (frame.to_string(), FrameWrite::Removed)
    }

    fn record() -> ViewRecord {
        let mut record = ViewRecord::new(FrameEpoch { boot: 7, life: 0 });
        record.declare(super::super::FRAMES_PROTOCOL_LOG);
        record
    }

    fn fold(held: &mut Held, ops: Vec<FrameOp>) {
        FrameDelta { ops, ..Default::default() }.fold_into(held);
    }

    /// Seal each dispatch's writes against one record, as the kernel seals them; answers what a client holds at each
    /// version, from 0. Unbounded, the log keeps every delta whatever its bytes, so the merge is tested alone.
    fn sealed_with(record: &mut ViewRecord, dispatches: Vec<Vec<(String, FrameWrite)>>, bounded: bool) -> Vec<Held> {
        let mut at = vec![Held::new()];
        for writes in dispatches {
            let mut ops = record.diff(writes);
            if ops.is_empty() {
                continue;
            }
            if bounded {
                record.advance(&mut ops, None, None, None);
            } else {
                if record.version == 0 {
                    ops.insert(0, FrameOp::Clear);
                }
                record.log.push(record.version, &ops, None, None, None, u64::MAX);
                record.version += 1;
            }
            let mut next = at.last().cloned().unwrap_or_default();
            fold(&mut next, ops);
            at.push(next);
        }
        at
    }

    // P-086 R6: a replaced frame equal to the one held answers no op; one that differs in a value, a missing field or an
    // extra field is replaced.
    #[test]
    fn a_replaced_frame_answers_an_op_only_when_its_fields_differ() {
        let mut record = record();
        assert!(!record.diff(vec![replace("Card", serde_json::json!({ "a": 1, "b": [1, 2] }))]).is_empty());
        assert!(record.diff(vec![replace("Card", serde_json::json!({ "b": [1, 2], "a": 1 }))]).is_empty(), "the same fields answered an op");
        for changed in [serde_json::json!({ "a": 2, "b": [1, 2] }), serde_json::json!({ "a": 1 }), serde_json::json!({ "a": 1, "b": [1, 2], "c": null })] {
            let ops = record.diff(vec![replace("Card", changed.clone())]);
            assert!(matches!(ops.as_slice(), [FrameOp::Del { .. }, FrameOp::Put { .. }]), "control: {changed} is replaced: {ops:?}");
        }
    }

    fn sealed(record: &mut ViewRecord, dispatches: Vec<Vec<(String, FrameWrite)>>) -> Vec<Held> {
        sealed_with(record, dispatches, false)
    }

    fn sequences() -> Vec<(&'static str, Vec<Vec<(String, FrameWrite)>>)> {
        use serde_json::json;
        vec![
            ("sets of one frame", vec![
                vec![set("A", json!({ "v": 1 }))],
                vec![set("A", json!({ "v": 2 }))],
                vec![set("A", json!({ "w": 1 }))],
                vec![set("A", json!({ "v": 3, "w": 2 }))],
            ]),
            ("a frame removed and made again", vec![
                vec![set("A", json!({ "v": 1, "w": 1 }))],
                vec![set("B", json!({ "x": 1 }))],
                vec![remove("A")],
                vec![set("A", json!({ "v": 2 }))],
                vec![set("A", json!({ "w": 3 }))],
            ]),
            ("a frame made and removed inside the window", vec![
                vec![set("A", json!({ "v": 1 }))],
                vec![set("B", json!({ "x": 1 }))],
                vec![remove("B")],
                vec![set("A", json!({ "v": 2 }))],
            ]),
            ("replaced frames", vec![
                vec![set("A", json!({ "v": 1, "w": 1 }))],
                vec![replace("A", json!({ "v": 2 }))],
                vec![set("A", json!({ "w": 5 }))],
                vec![replace("A", json!({ "x": 1 })), set("B", json!({ "y": 1 }))],
                vec![remove("B"), set("A", json!({ "x": 2 }))],
            ]),
            ("several frames in one dispatch", vec![
                vec![set("A", json!({ "v": 1 })), set("B", json!({ "v": 1 })), set("C", json!({ "v": 1 }))],
                vec![set("B", json!({ "v": 2 })), remove("C")],
                vec![set("C", json!({ "v": 3 })), set("A", json!({ "v": 3 }))],
                vec![remove("A"), remove("B"), remove("C")],
                vec![set("A", json!({ "v": 4 }))],
            ]),
        ]
    }

    fn frames_named(ops: &[FrameOp]) -> Vec<String> {
        let mut named = Vec::new();
        for op in ops {
            match op {
                FrameOp::Put { frame, .. } | FrameOp::Del { frame } => named.push(frame.clone()),
                FrameOp::Set { frames } => named.extend(frames.iter().map(|(frame, _)| frame.clone())),
                FrameOp::Clear | FrameOp::State { .. } => {}
            }
        }
        named
    }

    #[test]
    fn the_merged_log_from_any_version_folds_to_the_records_frames() {
        for (case, dispatches) in sequences() {
            let mut record = record();
            let at = sealed(&mut record, dispatches);
            let end = at.last().cloned().unwrap_or_default();
            for since in 0..=record.version {
                let merged = record.log.merged_since(since, record.version).unwrap_or_else(|| panic!("{case}: the log reaches {since}"));
                let mut held = at[usize::try_from(since).unwrap()].clone();
                fold(&mut held, merged.ops.clone());
                assert_eq!(held, end, "{case}: from {since}: {:?}", merged.ops);
                assert_eq!(since == 0, matches!(merged.ops.first(), Some(FrameOp::Clear)), "{case}: from {since}");
            }
        }
    }

    #[test]
    fn the_merged_log_names_each_frame_once_or_as_a_del_then_a_put_and_only_frames_that_changed() {
        for (case, dispatches) in sequences() {
            let mut record = record();
            let at = sealed(&mut record, dispatches);
            let end = at.last().cloned().unwrap_or_default();
            for since in 1..=record.version {
                let merged = record.log.merged_since(since, record.version).unwrap();
                let named = frames_named(&merged.ops);
                let start = &at[usize::try_from(since).unwrap()];
                for frame in &named {
                    let times = named.iter().filter(|n| *n == frame).count();
                    assert!(times == 1 || (times == 2 && merged.ops.iter().any(|op| matches!(op, FrameOp::Del { frame: f } if f == frame))), "{case}: from {since}: {frame} named {times} times: {:?}", merged.ops);
                    assert!(start.get(frame) != end.get(frame) || named.iter().filter(|n| *n == frame).count() == 2, "{case}: from {since}: {frame} did not change: {:?}", merged.ops);
                }
            }
        }
    }

    #[test]
    fn a_frame_removed_and_put_again_merges_to_a_del_then_a_put() {
        use serde_json::json;
        let mut record = record();
        sealed(&mut record, vec![
            vec![set("A", json!({ "v": 1, "w": 1 }))],
            vec![remove("A")],
            vec![set("A", json!({ "v": 2 }))],
        ]);
        let merged = record.log.merged_since(1, record.version).unwrap();
        assert_eq!(merged.ops, vec![FrameOp::Del { frame: "A".into() }, FrameOp::Put { frame: "A".into(), fields: fields(json!({ "v": 2 })) }]);
    }

    #[test]
    fn edge_a_frame_made_and_removed_inside_the_window_is_not_sent() {
        use serde_json::json;
        let mut record = record();
        sealed(&mut record, vec![
            vec![set("A", json!({ "v": 1 }))],
            vec![set("B", json!({ "x": 1 }))],
            vec![remove("B")],
        ]);
        let merged = record.log.merged_since(1, record.version).unwrap();
        assert!(merged.ops.is_empty(), "{:?}", merged.ops);
    }

    #[test]
    fn the_log_keeps_at_most_its_bound_of_deltas_and_a_version_before_it_gets_none() {
        use serde_json::json;
        let mut record = record();
        let dispatches = (0..LOG_DELTAS + 10).map(|n| vec![set("A", json!({ "v": n }))]).collect();
        sealed(&mut record, dispatches);
        assert_eq!(record.log.len(), LOG_DELTAS);
        let oldest = record.version - LOG_DELTAS as u64;
        assert!(record.log.merged_since(oldest, record.version).is_some(), "the oldest version the log reaches");
        assert!(record.log.merged_since(oldest - 1, record.version).is_none(), "one before it is a snapshot");
    }

    #[test]
    fn the_log_holds_no_more_bytes_than_the_records_snapshot() {
        use serde_json::json;
        let big = "x".repeat(4096);
        let mut record = record();
        let dispatches = (0..8).map(|n| vec![set("A", json!({ "text": format!("{n}{big}") }))]).collect();
        sealed_with(&mut record, dispatches, true);
        assert!(record.log.bytes() <= record.bytes, "{} > {}", record.log.bytes(), record.bytes);
        assert!(record.log.len() < 8, "a record of one large field keeps few of its replaced values: {}", record.log.len());
        assert!(record.log.merged_since(1, record.version).is_none(), "a client behind the log gets one snapshot");
        assert!(record.log.merged_since(record.version - 1, record.version).is_some(), "control: the last delta is kept");
    }

    /// The record and its log count a field alike, so a record of small fields still sends a late client what it missed.
    #[test]
    fn a_record_of_small_fields_keeps_the_deltas_of_a_client_a_step_behind() {
        use serde_json::json;
        let mut record = record();
        let put = vec![set("Desk", json!({ "id": "d", "n": 0, "m": 0, "title": "Desk" }))];
        let mut dispatches = vec![put];
        dispatches.extend((1..=6).map(|n| vec![set("Desk", json!({ "n": n, "m": n }))]));
        sealed_with(&mut record, dispatches, true);
        assert!(record.log.merged_since(record.version - 1, record.version).is_some(), "one step behind is a delta");
        assert_eq!(record.bytes, record.frames.iter().map(|(frame, held)| super::super::HeldFrame::measure(frame, &held.entity)).sum::<u64>());
    }

    #[test]
    fn a_protocol_1_record_keeps_no_log_and_measures_nothing() {
        use serde_json::json;
        let mut record = ViewRecord::new(FrameEpoch { boot: 7, life: 0 });
        sealed_with(&mut record, vec![vec![set("A", json!({ "v": "one" }))], vec![set("A", json!({ "v": "two" }))]], true);
        assert_eq!((record.log.len(), record.log.bytes(), record.bytes), (0, 0, 0));
        assert!(record.wire_epoch().is_none(), "a protocol 1 client is never sent an epoch");
        record.declare(super::super::FRAMES_PROTOCOL_LOG);
        assert!(record.bytes > 0, "declaring protocol 2 measures what the record holds");
        sealed_with(&mut record, vec![vec![set("A", json!({ "v": "three" }))]], true);
        assert_eq!(record.log.len(), 1);
        assert!(record.log.merged_since(record.version - 1, record.version).is_some());
        assert!(record.log.merged_since(record.version - 2, record.version).is_none(), "the log starts where protocol 2 did");
    }

    #[test]
    fn control_a_version_past_the_record_gets_none() {
        use serde_json::json;
        let mut record = record();
        sealed(&mut record, vec![vec![set("A", json!({ "v": 1 }))]]);
        assert!(record.log.merged_since(record.version + 1, record.version).is_none());
    }

    /// P-086 B6 (P-085 phase 3): a field written again as the allocation the record holds is the same value, decided
    /// without reading it (`Value::equals_sharing`); a NaN inside makes `==` call it changed, so the red is observable.
    #[test]
    fn a_field_written_again_as_the_same_allocation_sends_nothing() {
        let mut inner = ValueMap::default();
        inner.insert("n".into(), orbital_core_base::value::literal_number(f64::NAN));
        let shared = orbital_core_base::value::Value::object(inner);
        let write = || {
            let mut fields = ValueMap::default();
            fields.insert("big".into(), shared.clone());
            ("A".to_string(), FrameWrite::Fields(fields))
        };
        let mut record = record();
        assert!(!record.diff(vec![write()]).is_empty(), "the first write is sent");
        assert!(record.diff(vec![write()]).is_empty(), "the same allocation again is no change");
    }

    #[test]
    fn control_an_equal_copy_sends_nothing_and_a_changed_value_is_sent() {
        use serde_json::json;
        let mut record = record();
        assert!(!record.diff(vec![set("A", json!({ "big": { "xs": [1, 2, 3] } }))]).is_empty());
        assert!(record.diff(vec![set("A", json!({ "big": { "xs": [1, 2, 3] } }))]).is_empty(), "an equal copy is no change");
        assert!(!record.diff(vec![set("A", json!({ "big": { "xs": [1, 2, 4] } }))]).is_empty(), "a changed value is sent");
    }
}
