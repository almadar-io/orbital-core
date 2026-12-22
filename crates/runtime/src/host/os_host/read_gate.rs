//! One reader per handle (EXEC-QUEUE-10): a read waits its turn behind every earlier read of the same handle, so a
//! cancelled read still blocked in its syscall finishes and keeps its bytes before the next read looks at the stream.

use super::workers::{Job, Workers};
use parking_lot::{Condvar, Mutex};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

#[derive(Default)]
struct Line {
    next: u64,
    serving: u64,
    retired: BTreeSet<u64>,
    /// Pool jobs of reads not yet at their turn: each is submitted when its place is served, so no worker waits on an
    /// earlier read (EXEC-CONC-3: no job waits on another job).
    parked: HashMap<u64, (usize, Job)>,
}

#[derive(Default)]
struct Gate {
    lines: Mutex<HashMap<i64, Line>>,
    turn: Condvar,
}

/// Bytes an earlier cancelled read of a handle had already consumed, in stream order, handed to its next read.
#[derive(Clone, Default)]
pub(super) struct KeptBytes(Arc<Mutex<HashMap<i64, Vec<u8>>>>);

impl KeptBytes {
    pub(super) fn keep(&self, handle: i64, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.0.lock().entry(handle).or_default().splice(0..0, bytes);
    }

    pub(super) fn take(&self, handle: i64, want: usize) -> Option<Vec<u8>> {
        let mut kept = self.0.lock();
        let held = kept.get_mut(&handle)?;
        let take = want.min(held.len());
        let taken: Vec<u8> = held.drain(..take).collect();
        if held.is_empty() {
            kept.remove(&handle);
        }
        Some(taken)
    }

    pub(super) fn holds(&self, handle: i64) -> bool {
        self.0.lock().contains_key(&handle)
    }

    pub(super) fn remove(&self, handle: i64) {
        self.0.lock().remove(&handle);
    }

    pub(super) fn clear(&self) {
        self.0.lock().clear();
    }
}

/// The reads of each handle, in the order their asks were made.
#[derive(Clone, Default)]
pub(super) struct ReadGate(Arc<Gate>);

impl ReadGate {
    /// Takes the next place in `handle`'s line; the place is given up when the ticket drops.
    pub(super) fn ticket(&self, handle: i64) -> ReadTicket {
        self.ticket_behind(handle).0
    }

    /// [`Self::ticket`], and whether an earlier read of `handle` had not yet finished when the place was taken.
    pub(super) fn ticket_behind(&self, handle: i64) -> (ReadTicket, bool) {
        let mut lines = self.0.lines.lock();
        let behind = lines.contains_key(&handle);
        let line = lines.entry(handle).or_default();
        let place = line.next;
        line.next += 1;
        (ReadTicket { gate: self.0.clone(), handle, place }, behind)
    }
}

pub(super) struct ReadTicket {
    gate: Arc<Gate>,
    handle: i64,
    place: u64,
}

/// Where a ticket stands in its handle's line, kept apart from the ticket so its job can be started in turn.
pub(super) struct TurnStart {
    gate: Arc<Gate>,
    handle: i64,
    place: u64,
    owner: usize,
}

impl TurnStart {
    /// Submit `job` to the host's workers now if every earlier read of the handle has finished, else when the last of
    /// them finishes.
    pub(super) fn submit(self, job: Job) -> std::io::Result<()> {
        let mut lines = self.gate.lines.lock();
        match lines.get_mut(&self.handle) {
            Some(line) if line.serving != self.place => {
                line.parked.insert(self.place, (self.owner, job));
                Ok(())
            }
            _ => {
                drop(lines);
                Workers::shared().submit_job(self.owner, job)
            }
        }
    }
}

impl ReadTicket {
    pub(super) fn start(&self) -> TurnStart {
        self.start_for(0)
    }

    /// [`Self::start`] for a job of `owner`'s share of the workers.
    pub(super) fn start_for(&self, owner: usize) -> TurnStart {
        TurnStart { gate: self.gate.clone(), handle: self.handle, place: self.place, owner }
    }

    /// Blocks until every earlier read of the handle has finished and kept what it consumed.
    pub(super) fn block_for_turn(&self) {
        let mut lines = self.gate.lines.lock();
        while lines.get(&self.handle).is_some_and(|line| line.serving != self.place) {
            self.gate.turn.wait(&mut lines);
        }
    }
}

impl Drop for ReadTicket {
    fn drop(&mut self) {
        let mut lines = self.gate.lines.lock();
        let mut due = None;
        if let Some(line) = lines.get_mut(&self.handle) {
            line.retired.insert(self.place);
            while line.retired.remove(&line.serving) {
                line.serving += 1;
            }
            if line.serving == line.next {
                lines.remove(&self.handle);
            } else {
                due = line.parked.remove(&line.serving);
            }
        }
        self.gate.turn.notify_all();
        drop(lines);
        if let Some((owner, job)) = due {
            if let Err(error) = Workers::shared().submit_job(owner, job) {
                tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, handle = self.handle, %error, "read-gate:submit-failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::workers::job;
    use super::{KeptBytes, ReadGate};
    use std::time::Duration;

    #[test]
    fn kept_bytes_splice_at_front_and_drain_prefix() {
        let kept = KeptBytes::default();
        kept.keep(7, b"lo".to_vec());
        kept.keep(7, b"hel".to_vec());
        kept.keep(8, Vec::new());
        assert!(!kept.holds(8), "nothing consumed, nothing kept");
        assert_eq!(kept.take(7, 4), Some(b"hell".to_vec()), "the later keep goes in front");
        assert!(kept.holds(7));
        assert_eq!(kept.take(7, 16), Some(b"o".to_vec()));
        assert!(!kept.holds(7), "a drained handle holds nothing");
        assert_eq!(kept.take(7, 16), None);
    }

    #[test]
    fn the_first_ticket_of_a_line_is_not_behind_and_the_second_is() {
        let gate = ReadGate::default();
        let (first, first_behind) = gate.ticket_behind(7);
        let (second, second_behind) = gate.ticket_behind(7);
        assert!(!first_behind);
        assert!(second_behind);
        drop((first, second));
        assert!(!gate.ticket_behind(7).1, "control: a finished line leaves nothing to be behind");

        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let askers: Vec<_> = (0..2)
            .map(|_| {
                let (gate, start) = (gate.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    gate.ticket_behind(8)
                })
            })
            .collect();
        let taken: Vec<_> = askers.into_iter().map(|asker| asker.join().expect("asker")).collect();
        assert_eq!(taken.iter().filter(|(_, behind)| !behind).count(), 1, "two tickets on one handle: exactly one is first");
    }

    #[test]
    fn a_read_behind_another_holds_no_worker_until_the_earlier_read_ends() {
        let gate = ReadGate::default();
        let (first, second) = (gate.ticket(7), gate.ticket(7));
        let (tx, rx) = std::sync::mpsc::channel();
        let held = second.start();
        held.submit(job(move || {
            drop(second);
            let _ = tx.send("second");
        }))
        .expect("parked");
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err(), "the later read waits in the gate, not on a worker");
        drop(first);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("second"), "the earlier read's end submits the later one");
        let (tx, rx) = std::sync::mpsc::channel();
        let only = gate.ticket(8);
        only.start().submit(job(move || {
            drop(only);
            let _ = tx.send("first");
        }))
        .expect("submitted");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("first"), "control: a read at its turn runs at once");
    }
}
