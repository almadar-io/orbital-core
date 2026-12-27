//! The client's one fold of a host's frames (EXEC-DIST-7): pure over what the client acknowledged of a session's record
//! (at its version) and one delta. A frame the host writes is painted as received; a field or state only the client
//! keeps is never overwritten. The kernel paints what the fold answers and the `.lolo` client twin mirrors it.

use crate::effects::frame_delta::{FrameDelta, FrameEpoch, FrameOp};
use orbital_core_base::value::ValueMap;
use std::collections::{BTreeSet, VecDeque};

/// The most deltas a client holds ahead of a gap; past it the oldest goes, and the resync fills it.
pub const HELD_DELTAS: usize = 32;

/// What a client acknowledged of one session's record: the version and epoch it is at, the frames the record holds, and
/// the deltas waiting behind a gap.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Confirmed {
    pub version: u64,
    /// The epoch `version` counts in; `None` until a host named one.
    pub epoch: Option<FrameEpoch>,
    pub known: BTreeSet<String>,
    pub held: VecDeque<FrameDelta>,
    /// The version a resync was handed out from (EXEC-DIST-7); a newly held delta clears it, so a failed resync is asked again.
    pub asked: Option<u64>,
}

/// Who owns a field or a state: the client keeps its own `[client]` traits' and nothing else.
pub struct Owners<'a> {
    /// The client owns this field of this frame: a host's write to it is not applied.
    pub here: &'a dyn Fn(&str, &str) -> bool,
    /// The client owns this trait instance's state: a host's `state` op for it is not applied.
    pub state_here: &'a dyn Fn(&str) -> bool,
}

/// What the kernel paints for one frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Paint {
    /// These fields, over the frame painted now.
    Merge(ValueMap),
    /// The frame goes, keeping the fields the client owns.
    Remove,
}

/// One fold's result: the new acknowledged record, the resync owed, the paints, the state each trait instance the delta
/// moved is now shown in, and the deltas applied in version order (their identity, theme and locale are the kernel's to adopt).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Folded {
    pub confirmed: Confirmed,
    /// The version to ask `framesSince` from while a delta waits behind a gap; 0 for a delta of another epoch.
    pub resync: Option<u64>,
    pub paint: Vec<(String, Paint)>,
    /// The state each trait instance this fold moved is shown in, keyed `Trait` or `Trait#row`.
    pub states: Vec<(String, String)>,
    pub applied: Vec<FrameDelta>,
}

/// `fold(confirmed@v, delta) -> (confirmed@v', resync?)` (EXEC-DIST-7): a delta applies by its range (`from <= v < to` in
/// the epoch held; `to <= v` is ignored; past `v` it is held; an older epoch's is ignored, a newer one's applies only as a
/// snapshot), never to a field the client owns; its `state` op of an instance the client does not own is the host's word.
pub fn fold(confirmed: Confirmed, delta: Option<&FrameDelta>, owners: &Owners<'_>) -> Folded {
    let mut folded = Folded { confirmed, ..Folded::default() };
    if let Some(delta) = delta {
        folded.receive(delta, owners);
    }
    folded
}

/// Incarnations in the order they were made: a host's boot ids grow with its restarts, and its records' lives within a
/// boot.
fn epoch_order(epoch: &FrameEpoch) -> (u64, u32) {
    (epoch.boot, epoch.life)
}

enum Admit {
    Apply,
    Skip,
    Hold,
    Foreign,
}

fn admit(held: &Confirmed, delta: &FrameDelta) -> Admit {
    let theirs = delta.epoch.as_deref().copied();
    if let (Some(theirs), Some(held)) = (theirs, held.epoch) {
        if theirs != held {
            // A late delta of an incarnation older than the one held is history; a newer one's versions never compare.
            return if epoch_order(&theirs) < epoch_order(&held) {
                Admit::Skip
            } else if delta.is_snapshot() {
                Admit::Apply
            } else {
                Admit::Foreign
            };
        }
    }
    // A protocol 1 snapshot always applies: a revived protocol 1 record restarts its versions.
    if theirs.is_none() && delta.is_snapshot() {
        return Admit::Apply;
    }
    if delta.to <= held.version && !(delta.from == held.version && delta.ops.is_empty()) {
        return Admit::Skip;
    }
    if delta.from <= held.version {
        Admit::Apply
    } else {
        Admit::Hold
    }
}

/// The version of one session's record a painter of this kernel's frames holds.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Painted {
    #[serde(default)]
    pub session: Option<String>,
    pub version: u64,
    #[serde(default)]
    pub epoch: Option<FrameEpoch>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintAdmission {
    Applied,
    Stale,
    /// The delta starts past what is painted: the painter asks for `framesSince` its version.
    Gap,
}

impl PaintAdmission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Stale => "stale",
            Self::Gap => "gap",
        }
    }
}

/// What a painter at `painted` does with `delta` of its own kernel's frames (EXEC-DIST-7): [`fold`]'s range rule, except
/// that a painter holds nothing behind a gap, takes another session only as a snapshot, and never takes a snapshot
/// older than what it painted. Only the first op of `delta` is read.
pub fn paint_admits(painted: &Painted, delta: &FrameDelta) -> PaintAdmission {
    let Some(session) = delta.session.as_deref() else { return PaintAdmission::Applied };
    if painted.session.as_deref().is_some_and(|held| held != session) {
        return if delta.is_snapshot() { PaintAdmission::Applied } else { PaintAdmission::Gap };
    }
    // Versions of two incarnations never compare: only a snapshot of the painted one is stale by its version.
    let same_epoch = delta.epoch.as_deref().copied().zip(painted.epoch).is_none_or(|(theirs, held)| theirs == held);
    if painted.session.is_some() && same_epoch && delta.is_snapshot() && delta.to < painted.version {
        return PaintAdmission::Stale;
    }
    match admit(&Confirmed { version: painted.version, epoch: painted.epoch, ..Confirmed::default() }, delta) {
        Admit::Apply => PaintAdmission::Applied,
        Admit::Skip => PaintAdmission::Stale,
        Admit::Hold | Admit::Foreign => PaintAdmission::Gap,
    }
}

impl Folded {
    fn receive(&mut self, delta: &FrameDelta, owners: &Owners<'_>) {
        if delta.session.is_none() {
            self.apply(delta, owners);
            return;
        }
        match admit(&self.confirmed, delta) {
            Admit::Apply => {
                self.apply(delta, owners);
                while let Some(next) = self.take_ready() {
                    self.apply(&next, owners);
                }
            }
            Admit::Skip => {}
            Admit::Hold => self.hold(delta),
            Admit::Foreign => {
                // A newer incarnation's delta waits for that incarnation's snapshot, which the resync fetches.
                self.hold(delta);
                self.resync = Some(0);
                return;
            }
        }
        if !self.confirmed.held.is_empty() {
            self.resync = Some(self.confirmed.version);
        }
    }

    fn hold(&mut self, delta: &FrameDelta) {
        if self.confirmed.held.len() >= HELD_DELTAS {
            self.confirmed.held.pop_front();
        }
        self.confirmed.held.push_back(delta.clone());
        self.confirmed.asked = None;
    }

    /// The held delta that applies now, taken; held deltas already passed, or of an older epoch, are dropped, and a newer
    /// epoch's keep waiting for its snapshot.
    fn take_ready(&mut self) -> Option<FrameDelta> {
        let (version, epoch) = (self.confirmed.version, self.confirmed.epoch);
        self.confirmed.held.retain(|held| match (held.epoch.as_deref().copied(), epoch) {
            (Some(theirs), Some(ours)) if theirs != ours => epoch_order(&theirs) > epoch_order(&ours),
            _ => held.to > version,
        });
        let at = self
            .confirmed
            .held
            .iter()
            .position(|held| held.from <= version && held.epoch.as_deref().copied().is_none_or(|theirs| Some(theirs) == epoch))?;
        self.confirmed.held.remove(at)
    }

    fn apply(&mut self, delta: &FrameDelta, owners: &Owners<'_>) {
        for op in &delta.ops {
            match op {
                FrameOp::Clear => {
                    for frame in std::mem::take(&mut self.confirmed.known) {
                        self.paint.push((frame, Paint::Remove));
                    }
                }
                FrameOp::Del { frame } => {
                    self.confirmed.known.remove(frame);
                    self.paint.push((frame.clone(), Paint::Remove));
                }
                FrameOp::Put { frame, fields } => {
                    self.confirmed.known.insert(frame.clone());
                    self.merge(frame, fields, owners);
                }
                FrameOp::Set { frames } => {
                    for (frame, fields) in frames {
                        self.confirmed.known.insert(frame.clone());
                        self.merge(frame, fields, owners);
                    }
                }
                FrameOp::State { frame, state } => {
                    if !(owners.state_here)(frame) {
                        self.states.push((frame.clone(), state.clone()));
                    }
                }
            }
        }
        if delta.session.is_some() {
            self.confirmed.version = delta.to;
            if let Some(epoch) = delta.epoch.as_deref() {
                if self.confirmed.epoch != Some(*epoch) {
                    self.confirmed.held.retain(|held| held.epoch.as_deref().is_some_and(|theirs| epoch_order(theirs) >= epoch_order(epoch)));
                }
                self.confirmed.epoch = Some(*epoch);
            }
        }
        self.applied.push(delta.clone());
    }

    fn merge(&mut self, frame: &str, fields: &ValueMap, owners: &Owners<'_>) {
        let hosts: ValueMap = fields
            .iter()
            .filter(|(field, _)| !(owners.here)(frame, field.as_str()))
            .map(|(field, value)| (field.clone(), value.clone()))
            .collect();
        if !hosts.is_empty() {
            self.paint.push((frame.to_string(), Paint::Merge(hosts)));
        }
    }
}
