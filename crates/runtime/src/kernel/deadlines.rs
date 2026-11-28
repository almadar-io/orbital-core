//! Deadline ticks (EXEC-TICK-9): each armed row of a deadline tick holds the instant it is due, read again when a
//! dispatch that stepped the row ends, so the host runs the tick only once a row's instant has come and never polls.
//! A bounded state's tick (`afterEntryMs`, EXEC-TICK-8) is due at its row's entry plus the bound.

use super::*;
use super::resumable::DispatchOutcomes;
use orbital_core_base::sync::Mutex;
use std::collections::BTreeMap;

/// The armed rows of every deadline tick: `(trait, tick)` to each row's `(state entity, entity id)` and its due instant.
#[derive(Default)]
pub(crate) struct Deadlines {
    rows: Mutex<HashMap<(String, String), BTreeMap<(String, String), f64>>>,
    /// The instant each row last fired at: a row fires once per instant, so it re-arms only for another one.
    fired: Mutex<HashMap<(String, String, String, String), f64>>,
}

impl RuntimeKernel {
    /// Read again the deadlines of every row `outcomes` stepped, for each deadline tick of its trait.
    pub(super) fn rearm_deadlines(&self, outcomes: &DispatchOutcomes) {
        let defs = self.registry.trait_definitions.read();
        let mut touched: Vec<(Arc<TraitDefinition>, String, String)> = Vec::new();
        for (trait_name, result) in outcomes {
            let Some(def) = defs.get(trait_name) else { continue };
            if !def.ticks.iter().flatten().any(|tick| tick.is_deadline()) {
                continue;
            }
            let row = (result.state_entity_id.clone(), result.entity_id.clone());
            if !touched.iter().any(|(d, s, e)| d.name == def.name && (s, e) == (&row.0, &row.1)) {
                touched.push((Arc::clone(def), row.0, row.1));
            }
        }
        drop(defs);
        if touched.is_empty() {
            return;
        }
        let _program = self.enter_program_session();
        let now = self.clock_now();
        for (def, state_entity, entity_id) in touched {
            for tick in def.ticks.iter().flatten().filter(|tick| tick.is_deadline()) {
                let mut due = self.row_deadline(&def, tick, &state_entity, &entity_id, now);
                let fired_key = (def.name.clone(), tick.name.clone(), state_entity.clone(), entity_id.clone());
                {
                    let mut fired = self.deadlines.fired.lock();
                    match (due, fired.get(&fired_key).copied()) {
                        (Some(at), Some(last)) if at == last => due = None,
                        _ => {
                            fired.remove(&fired_key);
                        }
                    }
                }
                let mut rows = self.deadlines.rows.lock();
                let armed = rows.entry((def.name.clone(), tick.name.clone())).or_default();
                match due {
                    Some(due) => {
                        armed.insert((state_entity.clone(), entity_id.clone()), due);
                    }
                    None => {
                        armed.remove(&(state_entity.clone(), entity_id.clone()));
                    }
                }
            }
        }
    }

    /// The instant `tick` is due on a row, or `None` when the row is not armed: its trait is outside the tick's states,
    /// the row holds no state, or its `at` names no instant.
    fn row_deadline(
        &self,
        def: &TraitDefinition,
        tick: &orbital_core_base::schema::types::TickDefinition,
        state_entity: &str,
        entity_id: &str,
        now: f64,
    ) -> Option<f64> {
        let (current_state, entered_at) = {
            let states = self.state_manager.read();
            let key = self.state_key(Some(state_entity));
            let state = states.get_state(&def.name, key.as_deref())?;
            (state.current_state.clone(), state.entered_at)
        };
        if tick.applies_to.as_ref().is_some_and(|states| !states.is_empty() && !states.contains(&current_state)) {
            return None;
        }
        let entered = tick.after_entry_ms.map(|bound| (entered_at + bound as i64) as f64);
        let at = match &tick.at {
            Some(at) => {
                let (ctx, _) = self.tick_context(def, &current_state, entity_id, now).ok()?;
                Some(Self::instant_of(at, &ctx)?)
            }
            None => None,
        };
        match (entered, at) {
            (Some(entered), Some(at)) => Some(entered.max(at)),
            (one, other) => one.or(other),
        }
    }

    /// Take the rows of `tick` whose instant has come off the table as the tick is dispatched: each fires once at its
    /// instant, and a step re-arms it only for another instant.
    /// Answers the rows taken, `(state entity, entity id)`, in row order.
    pub(super) fn take_due_rows(&self, trait_name: &str, tick_name: &str) -> Vec<(String, String)> {
        let now = self.clock_now();
        let key = (trait_name.to_string(), tick_name.to_string());
        let mut rows = self.deadlines.rows.lock();
        let Some(armed) = rows.get_mut(&key) else { return Vec::new() };
        let due: Vec<((String, String), f64)> = armed.iter().filter(|(_, at)| **at <= now).map(|(row, at)| (row.clone(), *at)).collect();
        let mut fired = self.deadlines.fired.lock();
        let mut taken = Vec::with_capacity(due.len());
        for ((state_entity, entity_id), at) in due {
            armed.remove(&(state_entity.clone(), entity_id.clone()));
            fired.insert((key.0.clone(), key.1.clone(), state_entity.clone(), entity_id.clone()), at);
            taken.push((state_entity, entity_id));
        }
        taken
    }

    /// The deadline ticks with a row whose instant has come, by the kernel's clock: a host's tick pass runs each as it
    /// runs an interval tick that is due, and the tick steps only its due rows.
    pub fn due_deadline_ticks(&self) -> Vec<(String, String)> {
        let now = self.clock_now();
        let rows = self.deadlines.rows.lock();
        let mut due: Vec<(String, String)> = rows
            .iter()
            .filter(|(_, armed): &(&(String, String), &BTreeMap<(String, String), f64>)| armed.values().any(|at| *at <= now))
            .map(|(key, _)| key.clone())
            .collect();
        due.sort();
        due
    }

    /// The earliest instant any armed row is due, epoch milliseconds: how long a host's tick driver may sleep.
    pub fn next_deadline_ms(&self) -> Option<f64> {
        let rows = self.deadlines.rows.lock();
        rows.values().flat_map(|armed: &BTreeMap<(String, String), f64>| armed.values().copied()).reduce(f64::min)
    }
}
