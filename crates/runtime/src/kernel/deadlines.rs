//! Deadline ticks (EXEC-TICK-9): each armed row of a deadline tick holds the instant it is due, read again when a
//! dispatch that stepped the row ends, so the host runs the tick only once a row's instant has come and never polls.
//! A bounded state's tick (`afterEntryMs`, EXEC-TICK-8) is due at its row's entry plus the bound.

use super::*;
use orbital_core_base::sync::Mutex;
use std::collections::BTreeMap;

/// One armed row: the session its state lives in (`None` for the program session), its state entity and entity id.
pub(crate) type ArmedRow = (Option<Arc<str>>, String, String);

/// One armed row of one trait.
type TraitRow = (String, ArmedRow);

/// The armed rows of every deadline tick: `(trait, tick)` to each row and its due instant.
#[derive(Default)]
pub(crate) struct Deadlines {
    rows: Mutex<HashMap<(String, String), BTreeMap<ArmedRow, f64>>>,
    /// The instant each row last fired at: a row fires once per instant, so it re-arms only for another one.
    fired: Mutex<HashMap<(String, String, ArmedRow), f64>>,
    /// The viewer the last step of a program-session row worked for (EXEC-FIELD-3), taken when the row is read again.
    stepped_for: Mutex<HashMap<TraitRow, Option<Arc<str>>>>,
    /// The viewer a program-session row was armed for: its tick fires working for that viewer, as a completion does.
    armed_for: Mutex<HashMap<TraitRow, Arc<str>>>,
    /// Due rows taken off the table, `(trait, state entity, entity id)`, to the viewer their tick's seed works for.
    firing_for: Mutex<HashMap<(String, String, String), Arc<str>>>,
}

impl Deadlines {
    /// Drop every row armed in `session`: a freed session's rows never fire (EXEC-DIST-9).
    pub(crate) fn drop_session(&self, session: &str) {
        let of = |row: &ArmedRow| row.0.as_deref() == Some(session);
        self.rows.lock().values_mut().for_each(|armed| armed.retain(|row, _| !of(row)));
        self.fired.lock().retain(|(_, _, row), _| !of(row));
    }
}

impl RuntimeKernel {
    /// Note the viewer a program-session step of a deadline tick's row works for: a tick that row arms fires for it.
    pub(super) fn note_deadline_step(&self, trait_name: &str, state_entity: &str, entity_id: &str) {
        let has_deadline = self.registry.trait_definitions.read().get(trait_name).is_some_and(|def| def.ticks.iter().flatten().any(|tick| tick.is_deadline()));
        if has_deadline {
            let row: ArmedRow = (None, state_entity.to_string(), entity_id.to_string());
            self.deadlines.stepped_for.lock().insert((trait_name.to_string(), row), self.thread_asker());
        }
    }

    /// The viewer a deadline tick's due program-session row fires for: the one its arming step worked for, while that
    /// viewer's session lives.
    pub(super) fn deadline_fires_for(&self, trait_name: &str, state_entity: &str, entity_id: &str) -> Option<Arc<str>> {
        let key = (trait_name.to_string(), state_entity.to_string(), entity_id.to_string());
        self.deadlines.firing_for.lock().remove(&key).filter(|asker| !self.session_ended(asker))
    }

    /// Read again the deadlines of every row `outcomes` stepped, for each deadline tick of its trait.
    pub(super) fn rearm_deadlines<'a>(&self, outcomes: impl IntoIterator<Item = (&'a str, &'a ProcessEventResult)>, program: bool) {
        let defs = self.registry.trait_definitions.read();
        let session = if program { None } else { self.thread_session() };
        let mut touched: Vec<(Arc<TraitDefinition>, ArmedRow)> = Vec::new();
        for (trait_name, result) in outcomes {
            let Some(def) = defs.get(trait_name) else { continue };
            if !def.ticks.iter().flatten().any(|tick| tick.is_deadline()) {
                continue;
            }
            // A boot trait's one instance lives in the program session whichever session stepped it (EXEC-DIST-9).
            let held_in = if self.program_wide(trait_name) { None } else { session.clone() };
            let row = (held_in, result.state_entity_id.clone(), result.entity_id.clone());
            if !touched.iter().any(|(d, r)| d.name == def.name && *r == row) {
                touched.push((Arc::clone(def), row));
            }
        }
        drop(defs);
        if touched.is_empty() {
            return;
        }
        let now = self.clock_now();
        for (def, row) in touched {
            let _held_in = match &row.0 {
                Some(session) => self.enter_session(session),
                None => self.enter_program_session(),
            };
            for tick in def.ticks.iter().flatten().filter(|tick| tick.is_deadline()) {
                let mut due = self.row_deadline(&def, tick, &row.1, &row.2, now);
                let fired_key = (def.name.clone(), tick.name.clone(), row.clone());
                {
                    let mut fired = self.deadlines.fired.lock();
                    match (due, fired.get(&fired_key).copied()) {
                        (Some(at), Some(last)) if at == last => due = None,
                        _ => {
                            fired.remove(&fired_key);
                        }
                    }
                }
                tracing::debug!(
                    trait_name = %def.name,
                    tick = %tick.name,
                    session = ?row.0,
                    state_entity = %row.1,
                    entity_id = %row.2,
                    due = ?due,
                    owner = ?self.owner_index,
                    "deadline:read",
                );
                let mut rows = self.deadlines.rows.lock();
                let armed = rows.entry((def.name.clone(), tick.name.clone())).or_default();
                match due {
                    Some(due) => {
                        armed.insert(row.clone(), due);
                    }
                    None => {
                        armed.remove(&row);
                    }
                }
            }
            if row.0.is_none() {
                let key = (def.name.clone(), row.clone());
                let stepped = self.deadlines.stepped_for.lock().remove(&key);
                let still_armed = {
                    let rows = self.deadlines.rows.lock();
                    def.ticks.iter().flatten().filter(|tick| tick.is_deadline()).any(|tick| rows.get(&(def.name.clone(), tick.name.clone())).is_some_and(|armed| armed.contains_key(&row)))
                };
                let mut armed_for = self.deadlines.armed_for.lock();
                match (still_armed, stepped) {
                    (true, Some(Some(asker))) => {
                        armed_for.insert(key, asker);
                    }
                    (true, None) => {}
                    _ => {
                        armed_for.remove(&key);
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
            let Some(state) = states.get_state(&def.name, key.as_deref()) else {
                tracing::debug!(trait_name = %def.name, state_entity, key = ?key, session = ?self.thread_session(), "deadline:no-state");
                return None;
            };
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

    /// Take the rows of `tick` whose instant has come, of one session (the earliest in row order), off the table as the
    /// tick is dispatched: each fires once at its instant, and a step re-arms it only for another instant. A session's
    /// rows left due fire on the host's next pass, which [`RuntimeKernel::next_deadline_ms`] calls for at once.
    /// Answers the session and the rows taken, `(state entity, entity id)`, in row order.
    pub(super) fn take_due_rows(&self, trait_name: &str, tick_name: &str) -> (Option<Arc<str>>, Vec<(String, String)>) {
        let now = self.clock_now();
        let key = (trait_name.to_string(), tick_name.to_string());
        let mut rows = self.deadlines.rows.lock();
        let Some(armed) = rows.get_mut(&key) else { return (None, Vec::new()) };
        let Some(session) = armed.iter().find(|(_, at)| **at <= now).map(|(row, _)| row.0.clone()) else { return (None, Vec::new()) };
        let due: Vec<(ArmedRow, f64)> =
            armed.iter().filter(|(row, at)| row.0 == session && **at <= now).map(|(row, at)| (row.clone(), *at)).collect();
        let mut fired = self.deadlines.fired.lock();
        let mut armed_for = self.deadlines.armed_for.lock();
        let mut firing_for = self.deadlines.firing_for.lock();
        let mut taken = Vec::with_capacity(due.len());
        for (row, at) in due {
            armed.remove(&row);
            if let Some(asker) = armed_for.remove(&(key.0.clone(), row.clone())) {
                firing_for.insert((key.0.clone(), row.1.clone(), row.2.clone()), asker);
            }
            fired.insert((key.0.clone(), key.1.clone(), row.clone()), at);
            taken.push((row.1, row.2));
        }
        tracing::debug!(trait_name, tick_name, session = ?session, rows = taken.len(), "deadline:taken");
        (session, taken)
    }

    /// The deadline ticks with a row whose instant has come, by the kernel's clock: a host's tick pass runs each as it
    /// runs an interval tick that is due, and the tick steps only its due rows.
    pub fn due_deadline_ticks(&self) -> Vec<(String, String)> {
        let now = self.clock_now();
        let rows = self.deadlines.rows.lock();
        let mut due: Vec<(String, String)> = rows
            .iter()
            .filter(|(_, armed): &(&(String, String), &BTreeMap<ArmedRow, f64>)| armed.values().any(|at| *at <= now))
            .map(|(key, _)| key.clone())
            .collect();
        due.sort();
        due
    }

    /// The earliest instant any armed row is due, epoch milliseconds: how long a host's tick driver may sleep.
    pub fn next_deadline_ms(&self) -> Option<f64> {
        let rows = self.deadlines.rows.lock();
        rows.values().flat_map(|armed: &BTreeMap<ArmedRow, f64>| armed.values().copied()).reduce(f64::min)
    }
}
