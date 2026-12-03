//! Deadline ticks (EXEC-TICK-9): each armed row of a deadline tick holds the instant it is due, read again when a
//! dispatch that stepped the row ends, so the host runs the tick only once a row's instant has come and never polls.
//! A bounded state's tick (`afterEntryMs`, EXEC-TICK-8) is due at its row's entry plus the bound.

use super::*;
use super::resumable::DispatchOutcomes;

/// An armed row: the session that owns it (`None` for the program session), its state entity and its entity id.
pub(super) type ArmedRow = (Option<Arc<str>>, String, String);

/// How many times a deadline tick's `at` failed to evaluate; the armed rows are in each process's record.
#[derive(Default)]
pub(crate) struct Deadlines {
    instants_failed: std::sync::atomic::AtomicUsize,
}

impl Deadlines {
    pub(super) fn note_instant_failed(&self) {
        self.instants_failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl RuntimeKernel {
    pub(super) fn rearm_deadlines(&self, outcomes: &DispatchOutcomes) {
        self.turn_here().rearm_deadlines(outcomes)
    }

    fn row_deadline(
        &self,
        def: &TraitDefinition,
        tick: &orbital_core_base::schema::types::TickDefinition,
        state_entity: &str,
        entity_id: &str,
        now: f64,
    ) -> Option<f64> {
        self.turn_here().row_deadline(def, tick, state_entity, entity_id, now)
    }

    pub(super) fn fired_rows(&self) -> usize {
        self.records.fired_rows()
    }

    pub(super) fn failed_instants(&self) -> usize {
        self.deadlines.instants_failed.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn armed_rows(&self) -> usize {
        self.records.armed_rows()
    }

    /// Take the rows of `tick` whose instant has come off the table as the tick is dispatched: each fires once at its
    /// instant, and a step re-arms it only for another instant.
    /// Answers the rows taken, each with the session that owns it, in row order.
    pub(super) fn take_due_rows(&self, trait_name: &str, tick_name: &str) -> Vec<ArmedRow> {
        let mut taken: Vec<ArmedRow> = self
            .records
            .take_due_deadlines(trait_name, tick_name, self.clock_now())
            .into_iter()
            .map(|(session, (state_entity, entity_id))| (session.viewer_arc().cloned(), state_entity, entity_id))
            .collect();
        taken.sort();
        taken
    }

    /// The deadline ticks with a row whose instant has come, by the kernel's clock: a host's tick pass runs each as it
    /// runs an interval tick that is due, and the tick steps only its due rows.
    pub fn due_deadline_ticks(&self) -> Vec<(String, String)> {
        self.records.due_deadline_ticks(self.clock_now()).into_iter().collect()
    }

    /// The earliest instant any armed row is due, epoch milliseconds: how long a host's tick driver may sleep.
    pub fn next_deadline_ms(&self) -> Option<f64> {
        self.records.next_deadline()
    }
}

impl crate::kernel::Turn<'_> {
    /// Read again the deadlines of every row `outcomes` stepped, for each deadline tick of its trait, each in the session
    /// that owns the row: the session this dispatch stepped in, or the program session for a program-wide trait.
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
        let stepped_in = self.thread_session();
        let now = self.clock_now();
        for (def, state_entity, entity_id) in touched {
            let session = match self.owner_class(&def.name) {
                super::owners::OwnerClass::Shared => None,
                _ if self.program_wide(&def.name) => None,
                _ => stepped_in.clone(),
            };
            let _owner = match &session {
                Some(session) => self.enter_session(session),
                None => self.enter_program_session(),
            };
            let Some(key) = table_key(session.as_deref()) else { continue };
            for tick in def.ticks.iter().flatten().filter(|tick| tick.is_deadline()) {
                let due = self.row_deadline(&def, tick, &state_entity, &entity_id, now);
                self.records.rearm_deadline(&key, &def.name, &tick.name, (state_entity.clone(), entity_id.clone()), due);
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
        let (current_state, entered_at) = self.with_held_state(&def.name, state_entity, |state| (state.current_state.clone(), state.entered_at))?;
        if tick.applies_to.as_ref().is_some_and(|states| !states.is_empty() && !states.contains(&current_state)) {
            return None;
        }
        let entered = tick.after_entry_ms.map(|bound| (entered_at + bound as i64) as f64);
        let at = match &tick.at {
            Some(at) => {
                let (ctx, _) = self.tick_context(def, &current_state, entity_id, now).ok()?;
                Some(self.instant_of(&def.name, &tick.name, at, &ctx)?)
            }
            None => None,
        };
        match (entered, at) {
            (Some(entered), Some(at)) => Some(entered.max(at)),
            (one, other) => one.or(other),
        }
    }
}
