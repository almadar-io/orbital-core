//! The commands of `sched/submit` and the reads of `sched/queues` on one kernel's owner pool (EXEC-METAL-8, EXEC-CONC-2,
//! EXEC-CONC-9). Each acts through the scheduler's own functions and never keeps a queue of its own: a push is the wake a
//! finished hold or ask gives a mailbox, so the process joins the run queue its place names and the pick rule orders it.

use super::proc_submit::{self, ProcCommand, ProcFailure};
use crate::kernel::scheduler::{self, pick::Queued, Ready, TurnEnd};
use super::*;
use orbital_core_base::operator_options::{SchedSubmitPark, SchedSubmitPush, SchedSubmitRun, SchedSubmitSteal, SchedSubmitTake, SchedSubmitUnpark};
use orbital_core_base::os_grants::SchedKind;

fn record<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

/// A run queue a command names: `here` (the calling-thread queue) or `slot:<n>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueRef {
    Here,
    Slot(usize),
}

impl QueueRef {
    fn parse(text: &str) -> Result<Self, String> {
        match text {
            "here" => Ok(QueueRef::Here),
            other => other.strip_prefix("slot:").and_then(|at| at.parse::<usize>().ok()).map(QueueRef::Slot).ok_or_else(|| format!("`{other}` names no queue; write here or slot:<n>")),
        }
    }

    fn name(self) -> String {
        match self {
            QueueRef::Here => "here".to_string(),
            QueueRef::Slot(at) => format!("slot:{at}"),
        }
    }
}

/// One command of a `sched/submit` list, read and checked.
#[derive(Debug, Clone)]
pub(crate) enum SchedCommand {
    Push { id: ProcessId },
    Take { queue: QueueRef, process: String },
    Run { process: String },
    Steal { from: QueueRef, to: QueueRef, process: String },
    Park { id: ProcessId },
    Unpark { id: ProcessId },
}

impl SchedCommand {
    /// The sched kind the command needs a grant for.
    pub(crate) fn kind(&self) -> SchedKind {
        match self {
            SchedCommand::Push { .. } => SchedKind::Push,
            SchedCommand::Take { .. } => SchedKind::Take,
            SchedCommand::Run { .. } => SchedKind::Run,
            SchedCommand::Steal { .. } => SchedKind::Steal,
            SchedCommand::Park { .. } => SchedKind::Park,
            SchedCommand::Unpark { .. } => SchedKind::Unpark,
        }
    }

    /// The command a list entry names, and the guest it names (`None`: the asking kernel).
    pub(crate) fn read(command: &Value) -> Result<(SchedCommand, Option<String>), String> {
        let (name, body) = command
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.get_index(0))
            .ok_or_else(|| "a command is a record with exactly one key".to_string())?;
        let body = Some(body);
        let refused = |error: orbital_core_base::operator_options::OptionError| error.to_string();
        Ok(match name.as_str() {
            "push" => {
                let read = SchedSubmitPush::read(body).map_err(refused)?;
                (SchedCommand::Push { id: proc_submit::process(&read.id)? }, read.guest)
            }
            "take" => {
                let read = SchedSubmitTake::read(body).map_err(refused)?;
                (SchedCommand::Take { queue: QueueRef::parse(&read.queue)?, process: read.process }, read.guest)
            }
            "run" => {
                let read = SchedSubmitRun::read(body).map_err(refused)?;
                (SchedCommand::Run { process: read.process }, read.guest)
            }
            "steal" => {
                let read = SchedSubmitSteal::read(body).map_err(refused)?;
                (SchedCommand::Steal { from: QueueRef::parse(&read.from)?, to: QueueRef::parse(&read.to)?, process: read.process }, read.guest)
            }
            "park" => {
                let read = SchedSubmitPark::read(body).map_err(refused)?;
                (SchedCommand::Park { id: proc_submit::process(&read.process)? }, read.guest)
            }
            "unpark" => {
                let read = SchedSubmitUnpark::read(body).map_err(refused)?;
                (SchedCommand::Unpark { id: proc_submit::process(&read.process)? }, read.guest)
            }
            other => return Err(format!("`{other}` is not a command; push, take, run, steal, park and unpark are")),
        })
    }
}

fn queue_entry(process: &str, rank: u8, arrival: u64) -> Value {
    // `pick::arrival` counts from 0 by one per queued runnable, so 2^63 is out of reach.
    let arrival = i64::try_from(arrival).expect("an arrival number fits i64");
    record([("process", Value::string(process)), ("rank", Value::Int(i64::from(rank))), ("arrival", Value::Int(arrival))])
}

fn rows_value(rows: Vec<(String, u8, u64)>) -> Value {
    Value::array(rows.into_iter().map(|(process, rank, arrival)| queue_entry(&process, rank, arrival)).collect::<Vec<Value>>())
}

fn no_here_queue() -> ProcFailure {
    ProcFailure::new("not-found", "this kernel has no calling-thread queue")
}

impl RuntimeKernel {
    /// Run one `sched/submit` command on this kernel's scheduler. Grants are the caller's to check.
    pub(crate) fn sched_command(&self, command: &SchedCommand) -> Result<Value, ProcFailure> {
        match command {
            SchedCommand::Push { id } => {
                self.proc_missing(id)?;
                Ok(record([("pushed", Value::Bool(self.owners.wake_process(id)))]))
            }
            SchedCommand::Take { queue, process } => {
                self.sched_queue_exists(Some(*queue))?;
                self.sched_queue_exists(None)?;
                let entry = self.sched_remove(*queue, process)?;
                let answer = queue_entry(process, entry.rank, entry.arrival);
                self.owners.with_here_queue(|here| here.keep(entry));
                Ok(answer)
            }
            SchedCommand::Run { process } => {
                let end = self.owners.with_here_queue(|here| here.run_taken(self.owners.id(), process)).ok_or_else(no_here_queue)?;
                let end = end.ok_or_else(|| ProcFailure::new("not-found", format!("run: no runnable of {process} was taken")))?;
                Ok(record([("process", Value::string(process.as_str())), ("more", Value::Bool(end == TurnEnd::More))]))
            }
            SchedCommand::Steal { from, to, process } => {
                if from == to {
                    return Err(ProcFailure::new("invalid", format!("steal: {} is both the queue stolen from and the queue stolen to", from.name())));
                }
                self.sched_queue_exists(Some(*from))?;
                self.sched_queue_exists(Some(*to))?;
                let entry = self.sched_remove(*from, process)?;
                let answer = queue_entry(process, entry.rank, entry.arrival);
                match to {
                    QueueRef::Here => {
                        self.owners.with_here_queue(|here| here.place(entry));
                    }
                    QueueRef::Slot(at) => {
                        if let Err(entry) = scheduler::place_on_slot(*at, entry) {
                            entry.item.abandoned();
                        }
                    }
                }
                Ok(answer)
            }
            SchedCommand::Park { id } => self.proc_command(&ProcCommand::Hold { id: id.clone() }, &ProcessId::Program),
            SchedCommand::Unpark { id } => self.proc_command(&ProcCommand::Release { id: id.clone() }, &ProcessId::Program),
        }
    }

    /// `queue` exists on this kernel's scheduler; `None` asks only that the kernel has a calling-thread queue to keep taken work in.
    fn sched_queue_exists(&self, queue: Option<QueueRef>) -> Result<(), ProcFailure> {
        let missing = |name: String| ProcFailure::new("not-found", format!("no queue {name}"));
        match queue {
            None | Some(QueueRef::Here) => self.owners.with_here_queue(|_| ()).ok_or_else(no_here_queue),
            Some(QueueRef::Slot(at)) if at < scheduler::slot_rows(self.owners.id()).len() => Ok(()),
            Some(slot) => Err(missing(slot.name())),
        }
    }

    /// The runnable of `process` the pick rule takes first from `queue`, removed without running it.
    fn sched_remove(&self, queue: QueueRef, process: &str) -> Result<Queued<Ready>, ProcFailure> {
        let found = match queue {
            QueueRef::Here => self.owners.with_here_queue(|here| here.remove_process(self.owners.id(), process)).flatten(),
            QueueRef::Slot(at) => scheduler::remove_from_slot(at, self.owners.id(), process),
        };
        found.ok_or_else(|| ProcFailure::new("not-found", format!("no runnable of {process} on queue {}", queue.name())))
    }

    /// The run queues this kernel sees, as `sched/queues` answers them: its calling-thread queue when it has one, then each
    /// scheduler slot of the process.
    pub(crate) fn sched_queue_rows(&self) -> Value {
        let mut queues = Vec::new();
        if let Some(rows) = self.owners.with_here_queue(|queue| queue.rows(self.owners.id())) {
            queues.push(record([("queue", Value::string("here")), ("entries", rows_value(rows))]));
        }
        for slot in super::super::scheduler::slot_rows(self.owners.id()) {
            queues.push(record([("queue", Value::string(format!("slot:{}", slot.slot))), ("entries", rows_value(slot.entries))]));
        }
        Value::array(queues)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    fn command(json: serde_json::Value) -> Value {
        from_json_value(&json).unwrap()
    }

    #[test]
    fn sched_commands_refuse_an_unnamed_process_as_proc_commands_do() {
        let refused = ProcCommand::read(&command(serde_json::json!({ "hold": { "id": "nope" } }))).unwrap_err();
        for (name, field) in [("push", "id"), ("park", "process"), ("unpark", "process")] {
            let entry = command(serde_json::json!({ name: { field: "nope" } }));
            assert_eq!(SchedCommand::read(&entry).unwrap_err(), refused, "{name}");
        }
    }

    #[test]
    fn a_queue_row_is_its_process_rank_and_arrival() {
        let expected = command(serde_json::json!([{ "process": "program", "rank": 2, "arrival": 7 }]));
        assert_eq!(rows_value(vec![("program".to_string(), 2, 7)]), expected);
    }
}
