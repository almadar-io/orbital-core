//! The armed deadline rows of every process, held beside the clock and not in the process's state.

use orbital_core_base::collections::HashMap;
use orbital_core_base::sync::Mutex;

use super::deadlines::{DeadlineKey, DeadlineRow};
use super::process::{ProcessId, ProcessRef};

/// A deadline tick's `(trait, tick)` names, shared with every pass that reads them.
pub(super) type TickKey = (orbital_core_base::value::Shared<String>, DeadlineKey);

/// The deadline ticks a process armed: `(trait, tick)` to each armed [`DeadlineRow`] and its due instant.
#[derive(Default)]
struct ArmedDeadlines {
    /// The life of the record that armed them ([`super::dispatch_scope::ProcessState::life`]).
    life: u64,
    rows: std::collections::BTreeMap<TickKey, std::collections::BTreeMap<DeadlineRow, f64>>,
    /// The instant each row last fired at: a row fires once per instant, so it re-arms only for another one.
    fired: std::collections::BTreeMap<(orbital_core_base::value::Shared<String>, DeadlineKey, DeadlineRow), f64>,
}

#[derive(Default)]
struct Armed {
    of: hashbrown::HashMap<ProcessId, ArmedDeadlines>,
    /// For each deadline tick, the processes holding a row armed on it and the earliest instant each has one due: the
    /// clock reads this and no row.
    by_tick: HashMap<TickKey, hashbrown::HashMap<ProcessId, f64>>,
}

/// The process `process` names publishes what it has armed on `key` after disarming: its earliest instant, or nothing.
fn publish(by_tick: &mut HashMap<TickKey, hashbrown::HashMap<ProcessId, f64>>, process: &ProcessRef<'_>, key: &TickKey, rows: &std::collections::BTreeMap<DeadlineRow, f64>) {
    let Some(processes) = by_tick.get_mut(key) else { return };
    match rows.values().copied().reduce(f64::min) {
        Some(soonest) => {
            if let Some(at) = processes.get_mut(process) {
                *at = soonest;
            }
        }
        None => {
            processes.remove(process);
        }
    }
}

/// Takes `row` out of `rows`, publishing only when it was the earliest.
fn remove_published(
    by_tick: &mut HashMap<TickKey, hashbrown::HashMap<ProcessId, f64>>,
    process: &ProcessRef<'_>,
    key: &TickKey,
    rows: &mut std::collections::BTreeMap<DeadlineRow, f64>,
    row: &DeadlineRow,
) {
    let Some(removed) = rows.remove(row) else { return };
    if by_tick.get(key).and_then(|processes| processes.get(process)) == Some(&removed) {
        publish(by_tick, process, key, rows);
    }
}

/// Drops what `process` armed in a life before `life`: a process of the same name may have armed its own since.
fn forget_before(armed: &mut Armed, process: &ProcessRef<'_>, life: u64) {
    if !armed.of.get(process).is_some_and(|held| held.life < life) {
        return;
    }
    armed.of.remove(process);
    for processes in armed.by_tick.values_mut() {
        processes.remove(process);
    }
}

/// Lock order: a process's record, then this; nothing is locked under it.
#[derive(Default)]
pub(super) struct ArmedTable {
    held: Mutex<Armed>,
    /// How many processes a take visited, for the tests that pin which ones it visits.
    #[cfg(test)]
    pub(super) visits: std::sync::atomic::AtomicUsize,
}

impl ArmedTable {
    /// Arms `row` of `tick` at `due`; a row fires once per instant, so one that already fired at `due` is disarmed.
    pub(super) fn arm(&self, process: ProcessId, life: u64, trait_name: &str, tick: DeadlineKey, row: DeadlineRow, due: f64) {
        let process = process.into_record();
        let mut guard = self.held.lock();
        let armed = &mut *guard;
        let slot: TickKey = (trait_name.into(), tick);
        let fired_key = (slot.0.clone(), slot.1.clone(), row.clone());
        if armed.of.get(&process.borrowed()).is_some_and(|held| held.life > life) {
            return;
        }
        forget_before(armed, &process.borrowed(), life);
        let deadlines = armed.of.entry(process.clone()).or_default();
        deadlines.life = life;
        if deadlines.fired.get(&fired_key).is_some_and(|last| *last == due) {
            if let Some(rows) = deadlines.rows.get_mut(&slot) {
                remove_published(&mut armed.by_tick, &process.borrowed(), &slot, rows, &row);
            }
            return;
        }
        deadlines.fired.remove(&fired_key);
        let rows = deadlines.rows.entry(slot.clone()).or_default();
        let before = rows.insert(row, due);
        let soonest = || rows.values().copied().fold(due, f64::min);
        let processes = armed.by_tick.entry(slot).or_default();
        match processes.get_mut(&process.borrowed()) {
            Some(at) if due <= *at => *at = due,
            // Only moving the earliest row later needs the others read.
            Some(at) if before == Some(*at) => *at = soonest(),
            Some(_) => {}
            None => {
                processes.insert(process, soonest());
            }
        }
    }

    pub(super) fn disarm(&self, process: ProcessRef<'_>, trait_name: &str, tick: DeadlineKey, row: DeadlineRow) {
        let process = process.record();
        let mut guard = self.held.lock();
        let armed = &mut *guard;
        let Some(deadlines) = armed.of.get_mut(&process) else { return };
        let slot: TickKey = (trait_name.into(), tick);
        deadlines.fired.remove(&(slot.0.clone(), slot.1.clone(), row.clone()));
        if let Some(rows) = deadlines.rows.get_mut(&slot) {
            remove_published(&mut armed.by_tick, &process, &slot, rows, &row);
        }
    }

    /// Whether the process has a row armed or remembers one it fired.
    pub(super) fn holds(&self, process: &ProcessRef<'_>) -> bool {
        self.held.lock().of.get(&process.record()).is_some_and(|deadlines| !deadlines.fired.is_empty() || deadlines.rows.values().any(|rows| !rows.is_empty()))
    }

    /// The process ends: everything it armed goes.
    pub(super) fn forget(&self, process: &ProcessRef<'_>, life: u64) {
        forget_before(&mut self.held.lock(), &process.record(), life + 1);
    }

    pub(super) fn forget_traits(&self, process: ProcessRef<'_>, traits: &[String]) {
        let process = process.record();
        let mut guard = self.held.lock();
        let armed = &mut *guard;
        let Some(deadlines) = armed.of.get_mut(&process) else { return };
        for (key, rows) in deadlines.rows.iter_mut() {
            if traits.contains(&key.0) {
                rows.clear();
                publish(&mut armed.by_tick, &process, key, rows);
            }
        }
        deadlines.fired.retain(|(trait_name, _, _), _| !traits.contains(trait_name));
    }

    /// Forgets the armed instants and the fired ones of `trait_name`'s `row`.
    pub(super) fn forget_row(&self, process: ProcessRef<'_>, trait_name: &str, row: &str) {
        let process = process.record();
        let mut guard = self.held.lock();
        let armed = &mut *guard;
        let Some(deadlines) = armed.of.get_mut(&process) else { return };
        let of_row = |held: &DeadlineRow| matches!(held, DeadlineRow::Instance(state_entity, entity_id) if state_entity == row || entity_id == row);
        for (key, rows) in deadlines.rows.iter_mut() {
            if &key.0 == trait_name {
                rows.retain(|held, _| !of_row(held));
                publish(&mut armed.by_tick, &process, key, rows);
            }
        }
        deadlines.fired.retain(|(owner, _, held), _| owner != trait_name || !of_row(held));
    }

    /// Every armed row of every process, copied out: its process, tick, row and due instant.
    pub(super) fn table(&self) -> Vec<(ProcessId, TickKey, DeadlineRow, f64)> {
        let armed = self.held.lock();
        let mut table = Vec::new();
        for (key, processes) in &armed.by_tick {
            for process in processes.keys() {
                for (row, at) in armed.of.get(process).and_then(|deadlines| deadlines.rows.get(key)).into_iter().flatten() {
                    table.push((process.clone(), key.clone(), row.clone(), *at));
                }
            }
        }
        table
    }

    /// Takes the rows of `tick` due by `now` that `fires` names off every process's table, each recorded as fired at
    /// its instant.
    pub(super) fn take_due(&self, trait_name: &str, tick: impl Into<DeadlineKey>, now: f64, fires: impl Fn(&DeadlineRow) -> bool) -> Vec<(ProcessId, DeadlineRow)> {
        let mut taken = Vec::new();
        let mut guard = self.held.lock();
        let armed = &mut *guard;
        if armed.by_tick.is_empty() {
            return taken;
        }
        let key: TickKey = (trait_name.into(), tick.into());
        let Some(processes) = armed.by_tick.get_mut(&key) else { return taken };
        let of = &mut armed.of;
        processes.retain(|process, soonest| {
            #[cfg(test)]
            self.visits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let Some(deadlines) = of.get_mut(process) else { return false };
            let Some(rows) = deadlines.rows.get_mut(&key) else { return false };
            let due: Vec<(DeadlineRow, f64)> = rows.iter().filter(|(row, at)| **at <= now && fires(row)).map(|(row, at)| (row.clone(), *at)).collect();
            for (row, at) in due {
                rows.remove(&row);
                deadlines.fired.insert((key.0.clone(), key.1.clone(), row.clone()), at);
                taken.push((process.clone(), row));
            }
            let left = rows.values().copied().reduce(f64::min);
            if let Some(at) = left {
                *soonest = at;
            }
            left.is_some()
        });
        taken
    }

    /// Whether any process may hold an armed deadline row.
    pub(super) fn any(&self) -> bool {
        self.held.lock().by_tick.values().any(|processes| !processes.is_empty())
    }

    /// The deadline ticks some process has a row due for by `now`.
    pub(super) fn due_ticks(&self, now: f64) -> std::collections::BTreeSet<TickKey> {
        self.held.lock().by_tick.iter().filter(|(_, processes)| processes.values().any(|at| *at <= now)).map(|(key, _)| key.clone()).collect()
    }

    /// The earliest instant each deadline tick has a row due, over every process.
    pub(super) fn next(&self) -> std::collections::BTreeMap<TickKey, f64> {
        self.held.lock().by_tick.iter().filter_map(|(key, processes)| processes.values().copied().reduce(f64::min).map(|at| (key.clone(), at))).collect()
    }

    pub(super) fn armed_rows(&self) -> usize {
        self.held.lock().of.values().flat_map(|deadlines| deadlines.rows.values()).map(std::collections::BTreeMap::len).sum()
    }

    pub(super) fn fired_rows(&self) -> usize {
        self.held.lock().of.values().map(|deadlines| deadlines.fired.len()).sum()
    }

    #[cfg(test)]
    pub(super) fn rows_of(&self, process: ProcessRef<'_>) -> usize {
        self.held.lock().of.get(&process).map_or(0, |deadlines| deadlines.rows.values().map(std::collections::BTreeMap::len).sum())
    }
}
