//! The client's one fold (K5, EXEC-DIST-7, EXEC-DIST-7a): pure over what the client acknowledged of a session's record
//! (at its version), the open flights' prediction layers, one message and the flight it ends. Reads see the acknowledged
//! frames with the predictions laid on top in flight order; the kernel paints what the fold answers and the `.lolo`
//! client twin mirrors it.

use crate::effects::frame_delta::{FrameDelta, FrameEpoch, FrameOp};
use orbital_core_base::value::ValueMap;
use std::collections::{BTreeMap, BTreeSet};

/// The most deltas a client holds ahead of a gap; past it the oldest goes, and the resync fills it.
pub const HELD_DELTAS: usize = 32;

/// What a client acknowledged of one session's record: the version and epoch it is at, the frames the record holds,
/// the deltas waiting behind a gap, and the acknowledged value of each frame an open prediction covers (`None`: no
/// frame). Every frame no prediction covers is acknowledged as it is painted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Confirmed {
    pub version: u64,
    /// The epoch `version` counts in; `None` until a host named one.
    pub epoch: Option<FrameEpoch>,
    pub known: BTreeSet<String>,
    pub held: Vec<FrameDelta>,
    /// The version a resync was handed out from (EXEC-DIST-7); a newly held delta clears it, so a failed resync is asked again.
    pub asked: Option<u64>,
    pub covered: BTreeMap<String, Option<ValueMap>>,
    /// The acknowledged state of each trait instance an open prediction moved, keyed `Trait` or `Trait#row` as the
    /// `state` op names it. Every other instance is acknowledged in the state it is in.
    pub states: BTreeMap<String, String>,
}

/// One open flight's predictions: the fields its dispatch wrote, by frame, and the state it moved each trait instance to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layer {
    pub flight: u64,
    pub frames: BTreeMap<String, ValueMap>,
    pub states: BTreeMap<String, String>,
}

/// A frame a dispatch wrote: the frame before its first write (`None`: no frame) and the fields written.
pub type Predicted = BTreeMap<String, (Option<ValueMap>, ValueMap)>;

/// A trait instance a dispatch moved: its state before its first step and after its last.
pub type Moved = BTreeMap<String, (String, String)>;

/// What one fold takes in.
#[derive(Debug, Clone, Copy)]
pub enum Message<'a> {
    /// A host's delta (a push, an answer, a `framesSince` answer), or an answer that carried none.
    Delta(Option<&'a FrameDelta>),
    /// What a dispatch of this client wrote.
    Predicted(&'a Predicted),
    /// The trait instances a dispatch of this client moved, or (with no flight) a step outside any dispatch moved.
    Moved(&'a Moved),
    /// The flight's leg failed or was refused.
    Refused,
}

/// The flight a message belongs to: a delta answers it (its layer closes as answered), a prediction opens or extends
/// its layer, a refusal drops it. `None` closes nothing (a push) and acknowledges a prediction at once; `Every` is a host
/// that folds synchronously, whose answer ends every flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldFlight {
    None,
    One(u64),
    Every,
}

/// Who owns a field, from the program alone.
pub struct Owners<'a> {
    /// The client owns this field of this frame: a host's write to it is not applied, and its prediction is
    /// acknowledged when its flight's answer folds.
    pub here: &'a dyn Fn(&str, &str) -> bool,
    /// The fields the program alone gives the client, whatever message carries them: a held delta, whose fields `here`
    /// already judged when it arrived, applies over these only.
    pub program_here: &'a dyn Fn(&str, &str) -> bool,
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
    /// The frame is this, whole (`None`: no frame).
    Replace(Option<ValueMap>),
}

/// One fold's result: the new acknowledged record and layers, the resync owed, the paints, the state each trait instance
/// is now shown in, and the deltas applied in version order (their identity, theme and locale are the kernel's to adopt).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Folded {
    pub confirmed: Confirmed,
    pub layers: Vec<Layer>,
    /// The version to ask `framesSince` from while a delta waits behind a gap; 0 for a delta of another epoch.
    pub resync: Option<u64>,
    pub paint: Vec<(String, Paint)>,
    /// The state each trait instance this fold touched is shown in, keyed as [`Confirmed::states`].
    pub states: Vec<(String, String)>,
    pub applied: Vec<FrameDelta>,
}

/// `fold(confirmed@v, layers, message, flight) -> (confirmed@v', layers', resync?)` (EXEC-DIST-7a):
/// - a delta applies by its range (`from ≤ v < to` in the epoch held; `to ≤ v` is ignored; past `v` it is held; an older
///   epoch's is ignored, a newer one's applies only as a snapshot), to the acknowledged frames, never to a field the
///   client owns; its `state` op of an instance the client does not own is the host's word, newer than every open
///   prediction of that instance; then the layer of the flight it answers closes: its predictions of fields the client
///   owns become acknowledged, the rest drop, and the states it predicted become acknowledged;
/// - a prediction (frames or states) joins its flight's layer (or, with no flight, is acknowledged at once);
/// - a refusal drops its flight's layer, frames and states: that is the rollback (EXEC-DIST-3).
pub fn fold(confirmed: Confirmed, layers: Vec<Layer>, message: Message<'_>, flight: FoldFlight, owners: &Owners<'_>) -> Folded {
    let mut folded = Folded { confirmed, layers, ..Folded::default() };
    let mut touched = BTreeSet::new();
    let mut restated = BTreeSet::new();
    match message {
        Message::Delta(delta) => {
            if let Some(delta) = delta {
                folded.receive(delta, owners, &mut touched, &mut restated);
            }
            folded.close(flight, true, owners, &mut touched, &mut restated);
        }
        Message::Predicted(writes) => folded.predict(writes, flight),
        Message::Moved(moves) => folded.moved(moves, flight, &mut restated),
        Message::Refused => folded.close(flight, false, owners, &mut touched, &mut restated),
    }
    folded.repaint(touched);
    folded.restate(restated);
    folded
}

/// A local write no flight holds, to a frame a prediction covers: acknowledged at once, and newer than every open
/// prediction of the fields it wrote, which it replaces.
pub fn acknowledge(covered: &mut BTreeMap<String, Option<ValueMap>>, layers: &mut [Layer], frame: &str, written: &ValueMap) {
    let Some(entry) = covered.get_mut(frame) else { return };
    entry.get_or_insert_with(ValueMap::default).extend(written.iter().map(|(k, v)| (k.clone(), v.clone())));
    for layer in layers.iter_mut() {
        if let Some(predicted) = layer.frames.get_mut(frame) {
            predicted.retain(|field, _| !written.contains_key(field));
        }
    }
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

impl Folded {
    fn receive(&mut self, delta: &FrameDelta, owners: &Owners<'_>, touched: &mut BTreeSet<String>, restated: &mut BTreeSet<String>) {
        if delta.session.is_none() {
            self.apply(delta, owners, touched, restated);
            return;
        }
        match admit(&self.confirmed, delta) {
            Admit::Apply => {
                self.apply(delta, owners, touched, restated);
                let held = Owners { here: owners.program_here, program_here: owners.program_here, state_here: owners.state_here };
                while let Some(next) = self.take_ready() {
                    self.apply(&next, &held, touched, restated);
                }
            }
            Admit::Skip => {}
            Admit::Hold => self.hold(delta, owners),
            Admit::Foreign => {
                // A newer incarnation's delta waits for that incarnation's snapshot, which the resync fetches.
                self.hold(delta, owners);
                self.resync = Some(0);
                return;
            }
        }
        if !self.confirmed.held.is_empty() {
            self.resync = Some(self.confirmed.version);
        }
    }

    /// Held with only the fields its own message gives the host: the message that later applies it judges its own.
    fn hold(&mut self, delta: &FrameDelta, owners: &Owners<'_>) {
        if self.confirmed.held.len() >= HELD_DELTAS {
            self.confirmed.held.remove(0);
        }
        let hosts = |frame: &str, fields: &ValueMap| -> ValueMap {
            fields.iter().filter(|(field, _)| !(owners.here)(frame, field.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        let mut held = delta.clone();
        for op in &mut held.ops {
            match op {
                FrameOp::Put { frame, fields } => *fields = hosts(frame, fields),
                FrameOp::Set { frames } => {
                    for (frame, fields) in frames.iter_mut() {
                        *fields = hosts(frame, fields);
                    }
                }
                FrameOp::State { .. } | FrameOp::Del { .. } | FrameOp::Clear => {}
            }
        }
        self.confirmed.held.push(held);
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
        Some(self.confirmed.held.remove(at))
    }

    fn apply(&mut self, delta: &FrameDelta, owners: &Owners<'_>, touched: &mut BTreeSet<String>, restated: &mut BTreeSet<String>) {
        for op in &delta.ops {
            match op {
                FrameOp::Clear => {
                    for frame in std::mem::take(&mut self.confirmed.known) {
                        self.remove(frame, owners, touched);
                    }
                }
                FrameOp::Del { frame } => {
                    self.confirmed.known.remove(frame);
                    self.remove(frame.clone(), owners, touched);
                }
                FrameOp::Put { frame, fields } => {
                    self.confirmed.known.insert(frame.clone());
                    self.merge(frame, fields, owners, touched);
                }
                FrameOp::Set { frames } => {
                    for (frame, fields) in frames {
                        self.confirmed.known.insert(frame.clone());
                        self.merge(frame, fields, owners, touched);
                    }
                }
                FrameOp::State { frame, state } => {
                    if !(owners.state_here)(frame) && !self.acknowledge_state(frame, state, restated) {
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

    fn remove(&mut self, frame: String, owners: &Owners<'_>, touched: &mut BTreeSet<String>) {
        match self.confirmed.covered.get_mut(&frame) {
            Some(entry) => {
                *entry = entry.take().and_then(|fields| {
                    let kept: ValueMap = fields.into_iter().filter(|(field, _)| (owners.here)(&frame, field.as_str())).collect();
                    (!kept.is_empty()).then_some(kept)
                });
                touched.insert(frame);
            }
            None => self.paint.push((frame, Paint::Remove)),
        }
    }

    fn merge(&mut self, frame: &str, fields: &ValueMap, owners: &Owners<'_>, touched: &mut BTreeSet<String>) {
        let hosts: ValueMap = fields
            .iter()
            .filter(|(field, _)| !(owners.here)(frame, field.as_str()))
            .map(|(field, value)| (field.clone(), value.clone()))
            .collect();
        if hosts.is_empty() {
            return;
        }
        match self.confirmed.covered.get_mut(frame) {
            Some(entry) => {
                entry.get_or_insert_with(ValueMap::default).extend(hosts);
                touched.insert(frame.to_string());
            }
            None => self.paint.push((frame.to_string(), Paint::Merge(hosts))),
        }
    }

    fn predict(&mut self, writes: &Predicted, flight: FoldFlight) {
        let FoldFlight::One(flight) = flight else {
            for (frame, (_, written)) in writes {
                acknowledge(&mut self.confirmed.covered, &mut self.layers, frame, written);
            }
            return;
        };
        if writes.is_empty() {
            return;
        }
        let at = self.layer_at(flight);
        for (frame, (before, written)) in writes {
            self.confirmed.covered.entry(frame.clone()).or_insert_with(|| before.clone());
            self.layers[at]
                .frames
                .entry(frame.clone())
                .or_default()
                .extend(written.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
    }

    /// The open layer of `flight`, opened in flight order when it has none.
    fn layer_at(&mut self, flight: u64) -> usize {
        match self.layers.iter().position(|layer| layer.flight == flight) {
            Some(at) => at,
            None => {
                let at = self.layers.iter().position(|layer| layer.flight > flight).unwrap_or(self.layers.len());
                self.layers.insert(at, Layer { flight, ..Layer::default() });
                at
            }
        }
    }

    fn moved(&mut self, moves: &Moved, flight: FoldFlight, restated: &mut BTreeSet<String>) {
        let FoldFlight::One(flight) = flight else {
            for (instance, (_, after)) in moves {
                self.acknowledge_state(instance, after, restated);
            }
            return;
        };
        if moves.is_empty() {
            return;
        }
        let at = self.layer_at(flight);
        for (instance, (before, after)) in moves {
            self.confirmed.states.entry(instance.clone()).or_insert_with(|| before.clone());
            self.layers[at].states.insert(instance.clone(), after.clone());
        }
    }

    /// A state no prediction holds, of an instance a prediction covers: acknowledged, and newer than every open
    /// prediction of that instance, which it replaces. Whether the instance was covered.
    fn acknowledge_state(&mut self, instance: &str, state: &str, restated: &mut BTreeSet<String>) -> bool {
        let Some(held) = self.confirmed.states.get_mut(instance) else { return false };
        *held = state.to_string();
        for layer in self.layers.iter_mut() {
            layer.states.remove(instance);
        }
        restated.insert(instance.to_string());
        true
    }

    fn close(&mut self, flight: FoldFlight, answered: bool, owners: &Owners<'_>, touched: &mut BTreeSet<String>, restated: &mut BTreeSet<String>) {
        let closing: Vec<Layer> = match flight {
            FoldFlight::None => Vec::new(),
            FoldFlight::One(flight) => match self.layers.iter().position(|layer| layer.flight == flight) {
                Some(at) => vec![self.layers.remove(at)],
                None => Vec::new(),
            },
            FoldFlight::Every => std::mem::take(&mut self.layers),
        };
        for layer in closing {
            for (instance, state) in layer.states {
                if answered {
                    if let Some(held) = self.confirmed.states.get_mut(&instance) {
                        *held = state;
                    }
                }
                restated.insert(instance);
            }
            for (frame, fields) in layer.frames {
                if answered {
                    let owned: ValueMap = fields
                        .into_iter()
                        .filter(|(field, _)| (owners.here)(&frame, field.as_str()))
                        .collect();
                    if !owned.is_empty() {
                        // An older flight still open predicted these fields before this one wrote them: its answer must not undo this write.
                        for older in self.layers.iter_mut().filter(|older| older.flight < layer.flight) {
                            if let Some(predicted) = older.frames.get_mut(&frame) {
                                predicted.retain(|field, _| !owned.contains_key(field));
                            }
                        }
                        if let Some(entry) = self.confirmed.covered.get_mut(&frame) {
                            entry.get_or_insert_with(ValueMap::default).extend(owned);
                        }
                    }
                }
                touched.insert(frame);
            }
        }
    }

    /// Each touched frame a prediction covers is painted as its acknowledged value with the open layers on top; one no
    /// open layer covers any more is acknowledged as painted.
    fn repaint(&mut self, touched: BTreeSet<String>) {
        for frame in touched {
            let Some(entry) = self.confirmed.covered.get(&frame) else { continue };
            let mut visible = entry.clone();
            let mut layered = false;
            for layer in &self.layers {
                if let Some(fields) = layer.frames.get(&frame) {
                    layered = true;
                    visible.get_or_insert_with(ValueMap::default).extend(fields.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
            if !layered {
                self.confirmed.covered.remove(&frame);
            }
            self.paint.push((frame, Paint::Replace(visible)));
        }
    }

    /// Each touched instance a prediction covers is shown in the newest open layer's state, else its acknowledged one;
    /// one no open layer covers any more is acknowledged as shown.
    fn restate(&mut self, restated: BTreeSet<String>) {
        for instance in restated {
            let Some(held) = self.confirmed.states.get(&instance) else { continue };
            let predicted = self.layers.iter().rev().find_map(|layer| layer.states.get(&instance));
            let shown = predicted.unwrap_or(held).clone();
            if predicted.is_none() {
                self.confirmed.states.remove(&instance);
            }
            self.states.push((instance, shown));
        }
    }
}
