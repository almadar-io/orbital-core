//! One reader per handle (EXEC-QUEUE-10): a read waits its turn behind every earlier read of the same handle, so a
//! cancelled read still blocked in its syscall finishes and keeps its bytes before the next read looks at the stream.

use parking_lot::{Condvar, Mutex};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

#[derive(Default)]
struct Line {
    next: u64,
    serving: u64,
    retired: BTreeSet<u64>,
}

#[derive(Default)]
struct Gate {
    lines: Mutex<HashMap<i64, Line>>,
    turn: Condvar,
}

/// The reads of each handle, in the order their asks were made.
#[derive(Clone, Default)]
pub(super) struct ReadGate(Arc<Gate>);

impl ReadGate {
    /// Takes the next place in `handle`'s line; the place is given up when the ticket drops.
    pub(super) fn ticket(&self, handle: i64) -> ReadTicket {
        let mut lines = self.0.lines.lock();
        let line = lines.entry(handle).or_default();
        let place = line.next;
        line.next += 1;
        ReadTicket { gate: self.0.clone(), handle, place }
    }

    /// Whether an earlier read of `handle` has not yet finished.
    pub(super) fn busy(&self, handle: i64) -> bool {
        self.0.lines.lock().contains_key(&handle)
    }
}

pub(super) struct ReadTicket {
    gate: Arc<Gate>,
    handle: i64,
    place: u64,
}

impl ReadTicket {
    /// Blocks until every earlier read of the handle has finished and kept what it consumed.
    pub(super) fn wait(&self) {
        let mut lines = self.gate.lines.lock();
        while lines.get(&self.handle).is_some_and(|line| line.serving != self.place) {
            self.gate.turn.wait(&mut lines);
        }
    }
}

impl Drop for ReadTicket {
    fn drop(&mut self) {
        let mut lines = self.gate.lines.lock();
        if let Some(line) = lines.get_mut(&self.handle) {
            line.retired.insert(self.place);
            while line.retired.remove(&line.serving) {
                line.serving += 1;
            }
            if line.serving == line.next {
                lines.remove(&self.handle);
            }
        }
        self.gate.turn.notify_all();
    }
}
